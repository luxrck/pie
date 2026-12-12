//! SDK 入口：**`Pie`**（一条任务的会话：配置 + 共享资源 + 历史 + 工具循环）。
//!
//! ```text
//! Pie        配置 / Storage / LlmClient / Cancel / 记账  ← 你只需要建一次
//!  ├ chat    一条对话（可链式：`chat(a).chat(b).then(..).max_turns(n)`）
//!  ├ llm / json / choose / judge    单次调用（无会话）
//!  ├ fork     派生子会话（`children/<名字>/`）—— 扇出的句柄就是它
//!  └ on       跨回合事件订阅（回合/工具/模型变化）
//! ```
//!
//! **扇出（批处理）不在这里**：每条样本自己 `fork`（或 `ephemeral`）拿句柄，
//! 并发、限流、续跑、进度条都是调用方的事（tokio 的 `JoinSet` / asyncio 的 `gather`）。
//!
//! 为什么要有这一层（而不是直接用 [`crate::llm::LlmClient`]）：
//!   - **一句话进、一句话出**：`LlmClient` 吃 `&[Message]`、吐 `LlmResult`，日常用太啰嗦；
//!   - **结构化输出**：`json::<T>()` 自带 `response_format=json_object` + 一次「按报错修复」重试；
//!   - **判定/分类**：`yes()` / `choose()` 把「让模型只回一个字」的脏活收进来；
//!   - **记账**：每次调用（含重试）的 token 都记在 `Pie` 上，`Pie::usage()` 一次看全；
//!   - **可测**：`Pie::tape()` 回放录制，离线跑（单测与 CI 不联网）。
//!
//! `Llm` 不建会话、不落历史、不做上下文压缩 —— 那些是 `Session` 的事；要「带工具的 agent
//! 回合」用 `Pie::agent()`，要「一批样本流过若干阶段」用 `Pie::batch(..)`。

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::attach::Attach;
use crate::cancel::Cancel;
use crate::config::Config;
use crate::llm::{
    LlmClient, LlmError, Message, RequestOptions, ResponseFormat, ToolCall, Usage, UsageTracker,
};
use crate::session::Session;
use crate::sync::LockExt;
use crate::tools::Registry;

/// SDK 的统一错误：调用方只需要认这一种。
#[derive(Debug)]
pub enum Error {
    /// 模型请求失败（传输/协议/服务端）。`LlmError` 里带状态码与可重试判定。
    Llm(LlmError),
    /// 读写文件（录制/回放、评分配置…）失败。
    Io(std::io::Error),
    /// 结构化输出解析失败（`json::<T>()` 两次都没拿到合法 JSON）。
    Json(serde_json::Error),
    /// 回放 tape 时缺这条记录 —— 要么改测试，要么用 `recording()` 重录。
    Tape(String),
    /// 被取消（`Pie::cancel()` 触发）。
    ///
    /// 与「失败」分开：调用方通常要把「用户喊停」和「出错了」区别对待（不重试、不报警）。
    Cancelled,
    /// 调用方给错了东西（空选项、模型没按格式回答…）。
    Args(String),
    /// 这个 `Pie` 的会话正被上一次 `chat(..)` 占着（一个会话同一时刻只能跑一条对话流）。
    ///
    /// 要并行就 `clone()` 出来各用各的，或者先等上一次结束。
    Busy,
    /// 这个 `Pie` 上**还没有会话**（`batch`/`spawn` 内部拿到的运行时视图就是这样）。
    ///
    /// 要继续当前对话用 `&p`（借用），要独立一条用 `fork(Inherit::None)`。
    NoConv,
}

pub type Result<T> = std::result::Result<T, Error>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Llm(e) => write!(f, "{e}"),
            Self::Io(e) => write!(f, "{e}"),
            Self::Json(e) => write!(f, "结构化输出不是合法 JSON：{e}"),
            Self::Tape(e) => write!(f, "{e}"),
            Self::Cancelled => write!(f, "已取消"),
            Self::Args(e) => write!(f, "{e}"),
            Self::Busy => write!(
                f,
                "上一次 chat 还没结束（一条会话同一时刻只能跑一条对话流）"
            ),
            Self::NoConv => write!(
                f,
                "这个 Pie 上没有会话：继续当前对话用 `&p`，独立一条用 `fork(Inherit::None)`"
            ),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Llm(e) => Some(e),
            Self::Io(e) => Some(e),
            Self::Json(e) => Some(e),
            Self::Tape(_) | Self::Args(_) | Self::Cancelled | Self::Busy | Self::NoConv => None,
        }
    }
}

impl From<LlmError> for Error {
    fn from(e: LlmError) -> Self {
        Self::Llm(e)
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Self::Json(e)
    }
}

/// 一次调用的结果（`content` 一定在；其余看后端给了什么）。
#[derive(Debug, Clone)]
pub struct Completion {
    pub content: String,
    pub reasoning: Option<String>,
    pub tool_calls: Vec<ToolCall>,
    pub usage: Usage,
}

/// 提示词的几种写法：一句话 / 带 system / 现成的 messages。
#[derive(Debug, Clone)]
pub enum Prompt {
    Messages(Vec<Message>),
}

impl Prompt {
    /// `system` + `user` 两条。
    pub fn system_user(system: impl Into<String>, user: impl Into<String>) -> Self {
        Self::Messages(vec![Message::system(system), Message::user(user)])
    }

    fn into_messages(self) -> Vec<Message> {
        match self {
            Self::Messages(msgs) => msgs,
        }
    }
}

impl From<&str> for Prompt {
    fn from(s: &str) -> Self {
        Self::Messages(vec![Message::user(s)])
    }
}

impl From<String> for Prompt {
    fn from(s: String) -> Self {
        Self::Messages(vec![Message::user(s)])
    }
}

impl From<&String> for Prompt {
    fn from(s: &String) -> Self {
        Self::Messages(vec![Message::user(s.clone())])
    }
}

impl From<Message> for Prompt {
    fn from(m: Message) -> Self {
        Self::Messages(vec![m])
    }
}

impl From<Vec<Message>> for Prompt {
    fn from(msgs: Vec<Message>) -> Self {
        Self::Messages(msgs)
    }
}

impl From<&[Message]> for Prompt {
    fn from(msgs: &[Message]) -> Self {
        Self::Messages(msgs.to_vec())
    }
}

// ---------------------------------------------------------------- Pie

/// 根对象：一套配置 + 共享资源（客户端 / 取消信号 / 记账 / tape）。
///
/// `Clone` 很便宜（内部全是 `Arc`），跨任务共享没有问题；`Pie::cancel()` 拿到的取消信号
/// 作用于**这个 `Pie` 下的一切**（目前是 `Llm`，将来还有 `Batch`）。
#[derive(Clone)]
pub struct Pie {
    inner: Arc<Inner>,
}

struct Inner {
    config: Config,
    client: Arc<LlmClient>,
    /// 所有调用的累计（含重试前失败的那些**不含**：只记成功的 usage）。
    /// 用量账本：**所有派生 Pie 共享同一份**（与 `hits` 同口径）。
    ///
    /// 以前这里每次派生都 `Mutex::new(self.usage())` 拷一份 → 子会话 / 运行时视图里的调用
    /// 记在自己那份上，根 `Pie` 永远看到 0，`Batch` 的 `Stats.calls/tokens_*` 就恒为 0
    /// （2026-11-24 实测：跑 20 次模型调用，`<Stats … calls=0>`）。
    usage: Arc<Mutex<UsageTracker>>,
    /// 单回合最多几步（`Pie::max_steps` 设；`None` = 不限，跟随 `Session::aturn` 口径）。
    max_steps: Option<usize>,
    /// 同一批 `tool_call` 是否并发（`Pie::parallel_tools` 设；`None` = 跟随配置）。
    parallel_tools: Option<bool>,
    /// 按次采样温度（`Pie::temperature` 设；`None` = 不发这个字段）。
    temperature: Option<f32>,
    /// 按次 `max_tokens`（`Pie::max_tokens` 设；`None` = 用客户端配置的 `reserved_tokens`）。
    max_tokens: Option<i64>,
    /// 会话回合默认**是否流式**（`Pie::stream` 设）。
    ///
    /// **SDK 默认 `true`**（2026-11-22 改）：`timeout_seconds` 是“等不到数据”的上限，流式下
    /// 每来一块就重置；非流式后端“算完才发”，长思考/长输出很容易撞满（而撞了常被
    /// `on_error=keep` 静默丢掉）。侧效果：`content_delta` 事件会有，取消更实时。
    /// 优先级：调用方显式给的 `RequestOptions::stream` > 这里 > 内置默认（`true`）。
    stream: bool,
    /// 这个 `Pie` 的**工具集**（`Pie::tools` 设；`None` = 内置五件）。
    ///
    /// 存在这里而不是每次现造：`chat` / `spawn` / `fork` 都从它派生会话。
    tools: Option<Registry>,
    /// 这个 `Pie` 的**当前会话**（状态住在这里，`Session` 不对外暴露）。

    ///
    /// 用 `Arc<Mutex<Slot>>` 而不是 `Session` 本身，是因为三条要求叠在一起：
    ///   1. `Pie::Clone` 要便宜且**共享同一段对话**（内部 builder / 事件回调 / 另一个任务都会拿一份）；
    ///   2. `chat(..)` 要 `&self`（不能被 `&mut` 独占，否则进不了 `Batch` / 回调）；
    ///   3. 跑回合时要拿走 `Session`，且**不能在 await 期间持锁**（`MutexGuard` 不 `Send`）。
    ///
    /// 所以是「租借 + RAII 归还」（[`Leased`]）：拿走时置 `Busy`，`Drop` 时放回；
    /// 这样 future 被 drop / 中途 panic 也不会永久占住会话。
    session: Arc<Mutex<Slot>>,
    /// **懒建计划**：`Some` = 这条子句柄还没建会话，第一次 `lease()`（= 第一次 `chat`）时按它建。
    ///
    /// 为什么懒：`p.spawn(..)` 给每条 item 一个子句柄，但很多 item 只调 `p.llm(..)`
    /// （一次模型调用，不需要会话）—— 提前 fork 会给它们白造 1000 条空会话（还落盘）。
    pending: Option<ForkPlan>,
    /// **停这一支**的信号（`Pie::cancel()`）：`p.cancel()` 之后
    /// 在飞的回合被打断、本链后续回合不再跑；**下一次 `chat` 从复位状态开始**（不粘滞、无需复位接口）。
    halt: Cancel,
    /// 上游（父）的信号：派生时从父拿一份，**只读**。父停 → 这一支跟着停；这一支停 → 父不动。
    upstream: Option<Cancel>,
    /// `Pie::on` 注册的监听者**在这里长活**：调用方把返回的凭据丢了也不会静默退订
    /// （以前 TUI 得靠一个字段专门“留着它”，就是这个坑）。
    subs: Arc<Mutex<Vec<crate::event::Subscription>>>,
    /// 这条会话的**落盘 id**（`None` = 还没有稳定落点 / 暂存会话）。派生出的子任务用它拼 `<父>/children/<key>`。
    persist_id: Option<String>,
}

/// 会话槽：Empty（还没开始）/ Busy（正被某条对话流跑着）/ Live（可租）。
enum Slot {
    Empty,
    Busy,
    Live(Box<Session>),
}

impl Slot {
    fn empty() -> Arc<Mutex<Self>> {
        Arc::new(Mutex::new(Self::Empty))
    }
}

impl Pie {
    /// 读默认配置（`~/.pie/config.toml`，与 CLI 同一份）。
    pub fn new() -> Result<Self> {
        Self::from_config(Config::load(None).map_err(|e| Error::Args(e.to_string()))?)
    }

    /// 用一份现成的配置（测试 / 多环境 / 只改内存不落盘）。
    pub fn from_config(config: Config) -> Result<Self> {
        let client = LlmClient::new(&config)?;
        Ok(Self {
            inner: Arc::new(Inner {
                config,
                client: Arc::new(client),
                usage: Arc::new(Mutex::new(UsageTracker::default())),
                max_steps: None,
                parallel_tools: None,
                // **默认流式**（2026-11-22 改）：`timeout_seconds` 是「等不到数据」的上限，
                // 流式下每来一块就重置（思考/正文增量、慢链路都不会被误杀）；非流式是
                // “算完才发”，长回答只能靠调大 timeout。程序化调用多读一遍 SSE 而已。
                temperature: None,
                max_tokens: None,
                stream: true,
                tools: None,
                session: Slot::empty(),
                pending: None,
                halt: Cancel::default(),
                upstream: None,
                subs: Arc::new(Mutex::new(Vec::new())),
                persist_id: None,
            }),
        })
    }

    /// 这个 `Pie` 的**默认模型**换掉（返回新 `Pie`，原来那个不变）。
    ///
    /// 它影响之后从这个 `Pie` 派生的 `llm()`（将来还有 `batch()` / `agent()`）：
    /// `pie.model("x").llm().text(..)` 全程用 `x`，不必每处再写一次。
    ///
    /// 只改内存，不写回 `config.toml`（与 `/model` 同一个口径）。
    pub fn model(self, id: impl Into<String>) -> Self {
        let id = id.into();
        Self {
            inner: Arc::new(self.inner.with_config_edit(|c| c.model = id)),
        }
    }

    /// 这个 `Pie` 的**默认思考深度**换掉（同 [`Pie::model`]：返回新 `Pie`）。
    ///
    /// 档位见 [`crate::config::THINKING_LEVELS`]；`"none"` / `"off"` = 关掉。
    /// ⚠ 写错的档位在**第一次调用**时返回 [`Error::Args`]（setter 保持可链式）。
    pub fn reasoning_effort(self, level: impl Into<String>) -> Self {
        let level = level.into();
        Self {
            inner: Arc::new(self.inner.with_config_edit(|c| c.reasoning_effort = level)),
        }
    }

    // ---------------------------------------------------------------- 派生

    /// **内置**工具集（`read` / `edit` / `writ` / `bash` / `exec`），私有参数从配置注入。
    ///
    /// 这就是 `session()` / `agent()` 的默认工具集；要裁剪就用 [`Pie::tools`]。
    pub fn builtin_tools(&self) -> Registry {
        Registry::new(self.inner.config.tool_defaults())
    }

    /// **设定**这个 `Pie` 的工具集（之后的 `chat` / `spawn` / `fork` 都用它）。
    ///
    /// 两种输入：
    ///   - `--tools` 那套说明（`"read,ls,grep"` = 内置里挑 read + 只允许 ls/grep 的 shell）——
    ///     ⚠ 只能裁**内置五件**，别的名字被当成 shell 子命令白名单；
    ///   - 一张现成的 [`Registry`]（`Registry::empty().with_tool(..)` / `with_dynamic(..)`）——
    ///     唯一能带**自定义 / 插件**工具的入口。
    ///
    /// 返回新 `Pie`（与 `.model()` 一个口径）。想“同一条对话换套工具”：
    /// `p.clone().tools("read").chat(..)` —— 克隆共享同一个会话槽，历史接着走。
    pub fn tools(self, tools: impl IntoTools) -> Self {
        let reg = tools.into_tools(self.inner.config.tool_defaults());
        let mut inner = self.inner.with_config_edit(|_| {});
        inner.tools = Some(reg);
        Self {
            inner: Arc::new(inner),
        }
    }

    /// 单回合最多几步（调模型/工具的次数）；默认不限。
    pub fn max_steps(self, n: usize) -> Self {
        let mut inner = self.inner.with_config_edit(|_| {});
        inner.max_steps = Some(n);
        Self {
            inner: Arc::new(inner),
        }
    }

    /// 同一批 `tool_call` 是否并发；默认跟随配置。
    pub fn parallel_tools(self, on: bool) -> Self {
        let mut inner = self.inner.with_config_edit(|_| {});
        inner.parallel_tools = Some(on);
        Self {
            inner: Arc::new(inner),
        }
    }

    /// 是否把**记忆**（全局 `<数据根>/memory.md` + 项目 `MEMORY.md`）拼进 system prompt；
    /// 默认跟随配置（`Config::memory`，**默认 `false`**）。
    ///
    /// `p.memory(true)` = 要记忆；不调就默认没有（`AGENTS.md` / `SYSTEM.md` 不受影响）。
    ///
    /// ⚠ 与其它提示词配置一个口径：**提示词在变** —— 已经建好的会话不会跑到一半换掉；
    /// 想看效果就放在建会话之前（`p.memory(true).chat(..)`），或之后 `/clear` 重建。
    pub fn memory(self, on: bool) -> Self {
        let inner = self.inner.with_config_edit(|config| config.memory = on);
        Self {
            inner: Arc::new(inner),
        }
    }

    /// 成话回合默认是否**流式**（**SDK 默认 `true`**，2026-11-22 改）。
    ///
    /// 为什么默认开：`timeout_seconds` 的口径是“**等不到数据**”。流式下服务端每推一块
    /// （思考增量 / 正文 / `tool_calls`）就重置一次静默计时，总时长不限；非流式后端是“算完才发”，
    /// 高思考 + 长输出很容易撞满 60s。另外流式让 `p.cancel()` 打得更断。
    ///
    /// 要“一次性拿全”（不在乎长思考、想省掉 SSE 解析）就 `p.stream(false)`。
    /// 优先级：调用方显式给的 `RequestOptions::stream` > 这里 > 内置默认（`true`）。
    /// TUI / CLI 自己设 `true`（要看增量，流式也让取消更实时）；关掉后 `Esc` 要等整份响应。
    pub fn stream(self, on: bool) -> Self {
        let mut inner = self.inner.with_config_edit(|_| {});
        inner.stream = on;
        Self {
            inner: Arc::new(inner),
        }
    }

    /// 按次采样温度（会话与 `Pie::llm` 都受影响；`LlmOptions.temperature` 仍可覆盖）。
    pub fn temperature(self, t: f32) -> Self {
        let mut inner = self.inner.with_config_edit(|_| {});
        inner.temperature = Some(t);
        Self {
            inner: Arc::new(inner),
        }
    }

    /// 按次 `max_tokens`（覆盖发出去的那个数；输入预算仍按 `config.reserved_tokens` 算 ——
    /// 设小了是**保守**，不会把预算还回来）。
    pub fn max_tokens(self, n: i64) -> Self {
        let mut inner = self.inner.with_config_edit(|_| {});
        inner.max_tokens = Some(n);
        Self {
            inner: Arc::new(inner),
        }
    }

    /// 当前生效的工具集（`Pie::tools` 设过就用它，否则内置五件）。
    pub(crate) fn resolved_tools(&self) -> Registry {
        self.inner
            .tools
            .clone()
            .unwrap_or_else(|| Registry::new(self.inner.config.tool_defaults()))
    }

    pub fn config(&self) -> &Config {
        &self.inner.config
    }

    /// 停**这一支**在飞的工作（`Esc` / `Ctrl-C` 的落点）。
    ///
    /// - **在飞也停**：模型请求 future 被 drop（连接断开 = 省 token）；会话按自己的收尾逻辑
    ///   在历史里留一条终止记录，然后返回 [`Error::Cancelled`]；
    /// - **不粘滞**：本链后续回合不再跑（`Chat::run` 开头复位），但**下一次 `p.chat(..)` 正常**
    ///   —— 所以没有“复位”接口，也不需要；
    /// - **往下传**：这一支派生出的子任务一起停（`spawn`）；**往上不传**（兄弟、父不受影响）。
    ///
    /// 回合跑着时要提前拿一份句柄，直接 `p.clone()` 即可（`Clone` 只是 `Arc` 克隆）。
    pub fn cancel(&self) {
        self.inner.halt.cancel();
    }

    /// 这一支当前是否已被取消（自己的信号 **或** 上游的）——`Batch`/宿主循环判“还要不要继续派活”用。
    pub fn is_cancelled(&self) -> bool {
        self.inner.is_cancelled()
    }

    /// 累计用量（调用次数 / token / 命中缓存的 token）。
    pub fn usage(&self) -> UsageTracker {
        self.inner.usage.lock_ok().clone()
    }

    /// 端点可用模型 id。
    pub async fn models(&self) -> Result<Vec<String>> {
        self.inner.client.list_models().await.map_err(Error::Llm)
    }

    /// 账号余额（DeepSeek 扩展；别的端点可能不支持）。
    pub async fn balance(&self) -> Result<crate::llm::Balance> {
        self.inner.client.fetch_balance().await.map_err(Error::Llm)
    }
}

// ---------------------------------------------------------------- 会话（Pie 自己持有的那份状态）

/// 租出去的一份会话：**`Drop` 时自动放回槽里**。
///
/// 为什么非要 RAII：`chat(..)` 的 future 可能被 drop（`timeout(..)` / 上层 `select!`）或中途 panic，
/// 那些路径不会执行“跑完把会话放回去”这行代码 —— 手写就会把 `Pie` 永久卡在 `Busy`。
struct Leased<'a> {
    slot: &'a Mutex<Slot>,
    sess: Option<Box<Session>>,
}

impl Leased<'_> {
    fn session(&mut self) -> &mut Session {
        self.sess.as_deref_mut().expect("租借期间一定有会话")
    }
}

impl Drop for Leased<'_> {
    fn drop(&mut self) {
        if let Some(s) = self.sess.take() {
            *self.slot.lock_ok() = Slot::Live(s);
        }
    }
}

impl Pie {
    /// 现建一条**暂存**会话（`chat` 遇到空槽时用）：目录在 `.staging/`，`save()` 才提升。
    fn build_staging(&self) -> Session {
        let s = Session::staging(
            &self.inner.config,
            (*self.inner.client).clone(),
            self.resolved_tools(),
        );
        s
    }

    /// 建一条会话（**测试用**：给目录就落盘，`None` 就时间戳目录）。
    ///
    /// 对外只有 [`Pie::open`] / [`Pie::attach`] / [`Pie::fork`]；这里留着是因为一堆用例
    /// 只想“拿一条会话看内部状态”。
    #[cfg(test)]
    fn build_session(&self, config: &Config, dir: Option<&Path>) -> Session {
        Session::new(
            config,
            dir,
            (*self.inner.client).clone(),
            self.resolved_tools(),
        )
    }

    /// 租会话；槽是空的就现建一条**暂存**会话（所以 `p.chat(..)` 不用先落盘）。
    fn lease(&self) -> Result<Leased<'_>> {
        let mut slot = self.inner.session.lock_ok();
        match &*slot {
            Slot::Busy => return Err(Error::Busy),
            Slot::Empty => {
                // 懒建：有计则按计建（`p.spawn` 的每条），否则现建一条暂存会话（视图）
                let session = match self.inner.pending.clone() {
                    Some(plan) => Self::build_child(&self.inner, &plan),
                    None => self.build_staging(),
                };
                *slot = Slot::Live(Box::new(session));
            }
            Slot::Live(_) => {}
        }
        match std::mem::replace(&mut *slot, Slot::Busy) {
            Slot::Live(s) => {
                drop(slot);
                Ok(Leased {
                    slot: &self.inner.session,
                    sess: Some(s),
                })
            }
            _ => unreachable!("上面刚保证过是 Live"),
        }
    }

    /// 租一个**已经存在**的会话（空 → `NoConv`，正忙 → `Busy`）：`compact` / `clear` 用。
    fn lease_existing(&self) -> Result<Leased<'_>> {
        let mut slot = self.inner.session.lock_ok();
        match std::mem::replace(&mut *slot, Slot::Busy) {
            Slot::Live(s) => {
                drop(slot);
                Ok(Leased {
                    slot: &self.inner.session,
                    sess: Some(s),
                })
            }
            Slot::Busy => Err(Error::Busy),
            Slot::Empty => {
                *slot = Slot::Empty;
                Err(Error::NoConv)
            }
        }
    }

    /// 看一眼会话（只读，不租）：槽空或正忙都返回 `None`。
    fn with_session<T>(&self, f: impl FnOnce(&Session) -> T) -> Option<T> {
        let slot = self.inner.session.lock_ok();
        match &*slot {
            Slot::Live(s) => Some(f(s)),
            _ => None,
        }
    }

    /// 借出来**改**（`save` 这类一次性的维护动作）：会话正忙 → `None`（别在回合里调）。
    fn with_session_mut<T>(&self, f: impl FnOnce(&mut Session) -> T) -> Option<T> {
        let mut leased = self.lease_existing().ok()?; // 正忙 → None（别在回合里调）
        let out = f(leased.sess.as_deref_mut()?);
        Some(out)
    }

    /// **打开一条会话**（唯一带身份的入口）：= CLI 的 `-r` / `-s`，外加一个“总是新建”。
    ///
    /// `dir` 是**工具的工作目录**（`bash` / `read` / `writ` / `edit` / `exec` 全按它走）；
    /// **项目根（workspace）从它推导**：按 `project_root_markers`（默认 `.git`）往上找最近的
    /// 一个，找不到就用 `dir` 本身 —— 与 CLI 的 `cd <dir> && pie` 同一条发现规则。
    ///
    /// 两件事分开是因为它们本来就不同：`cwd` 决定“文件真的读写在哪”，`ws` 决定
    /// 「配置 / scope 根（`<ws>/.pie`）/ 会话目录 / 黑板 / 提示词文件」在哪。
    ///
    /// 要改**创建期**旋钮（`memory` / `system_prompt` / `append_system_prompt`）就写进
    /// `<ws>/.pie/config.toml`（跟 CLI 一样）；`model` / `tools` / `stream` / `temperature` /
    /// `max_tokens` 是每回合同步的，开完之后再改也生效。
    pub fn open(dir: &Path, attach: Attach<'_>) -> Result<Self> {
        // `dir` 是"此刻站在哪"；项目根按 `project_root_markers`（默认 `.git`）往上找，
        // 找不到就用 `dir` 本身 —— 与 CLI 同一条发现规则。
        let ws =
            crate::config::project_root_at(dir, &crate::config::default_project_root_markers())
                .unwrap_or_else(|| dir.to_path_buf());
        let config = Config::load_for(&ws).map_err(|e| Error::Args(e.to_string()))?;
        Self::from_config(config)?.attach(dir, attach)
    }

    /// 给**这条** `Pie` 挂上一条会话（用现成配置的场合：嵌入 / 绑定 / 测试）：
    ///
    /// ```ignore
    /// Pie::from_config(cfg)?.attach(&dir, Attach::New)?
    /// ```
    ///
    /// `dir` = **工具的工作目录**（写进 `config.cwd`）；
    /// `workspace` 若**没被显式给过**（`-w` / `Config::load_for`），就从 `dir` 推导并按它重定
    /// scope 根 —— 所以传进来的 `config.storage` 里的 root 会被覆盖。
    ///
    /// 已经有过会话的 `Pie` 不能 attach（要新的一条就 `fork(..)`）。
    pub fn attach(self, dir: &Path, attach: Attach<'_>) -> Result<Self> {
        if !matches!(&*self.inner.session.lock_ok(), Slot::Empty) {
            return Err(Error::Busy);
        }
        let tools = self.resolved_tools();
        // **只变绝对、不解析软链**（`canonicalize` 只看目录存不存在：同一个 `dir` 第一次给
        // “还不在”会拿到 `/var/…`、第二次拿到 `/private/var/…` → 同一个 ws 两条会话）。
        let dir = std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf());
        let mut inner = self.inner.with_config_edit(|c| {
            // `dir` = **工具的工作目录**（`bash` / `read` / `writ` / `edit` / `exec` 都读它），
            // 同时也是提示词里最深的那一层（`[cwd, workspace]`）—— 同一个字段，不再分两份。
            c.cwd = Some(dir.clone());
            // **会话的家**：attach 这一刻从 dir 推导（找不到项目根 → dir 自己就是）；
            // 之后只读 —— `/cd` / `Pie::cwd` 只换工具目录，不搬家（跨项目请另 `open`）。
            c.workspace = Some(
                crate::config::project_root_at(&dir, &c.project_root_markers)
                    .unwrap_or_else(|| dir.clone()),
            );
            c.storage.resync_scope(c.workspace.as_deref());
        });
        let session = crate::attach::resolve(
            &attach.owned(),
            &inner.config,
            (*inner.client).clone(),
            tools,
        )
        .map_err(Error::Args)?;
        inner.persist_id = Some(session.path.display().to_string());
        // ⚠ **不在这里宣告**：`attach` 要保持“懒建”（没写过就一个目录都不建）。
        // 要让账本看见（比如 exec 内核把自己挂成宿主会话的子会话），由调用方**显式**调
        // [`Pie::announce`]。
        inner.session = Arc::new(Mutex::new(Slot::Live(Box::new(session))));
        let (halt, upstream) = inner.fork_halt();
        inner.halt = halt;
        inner.upstream = upstream;
        Ok(Self {
            inner: Arc::new(inner),
        })
    }

    /// 换**这条会话的工作目录**（工具目录 + 提示词最深一层）；**不搬家**。
    ///
    /// - `workspace`（会话的家）**不动**：`session.path` / 数据根 / `Attach::Latest` 的范围都在
    ///   attach 那一刻定了，改它只会让「会话在 ws1、行为按 ws2」这种分裂写得出；
    /// - 跨项目请另开一条：`Pie::open(repo2, Attach::New)`。
    ///
    /// 回合边界（回合跑着 → `Error::Busy`；还没 attach → `Error::NoConv`）。
    ///
    /// ⚠ 这是**会话动作**，只动当前这条会话（`Pie::config().cwd` 不变）：之后 `fork(..)` 出去的
    /// 子会话**不继承**它。要改"未来会话的默认目录"用 `Pie::open(dir)` / `from_config`。
    pub fn cwd(&self, dir: &Path) -> Result<()> {
        let mut leased = self.lease_existing()?;
        let session = leased.sess.as_deref_mut().ok_or(Error::NoConv)?;
        session.set_cwd(dir);
        Ok(())
    }

    /// **显式宣告**“这条会话正在跑”：写 `custom{runtime}`（`inline: true`）+ 持 `.running` 租约。
    ///
    /// 为什么不是自动的：`attach` / `at` 必须保持“懒建”（没写过就一个目录都不建）；而有些
    /// 场景（`exec` 内核 = 宿主会话的子会话）**需要**它在账本里出现 —— 那就自己调一下。
    /// 返回 `false` = 拿不到租约（同目录已有别的进程在跑）/ 没落点（暂存会话）。
    pub fn announce(&self) -> bool {
        self.with_session_mut(|s| s.announce_inline())
            .unwrap_or(false)
    }

    /// 派生**一条独立对话**（子任务用）。
    ///
    /// - `how`：带什么上下文（`Inherit::None` / `Brief(&b)` / `Forked`）；
    /// - `name`：子会话的**名字**（`<父>/children/<名字>/`）—— `Name::Auto` 自动生成，
    ///   `Name::Id("writer")` 留给团队按名字寻址（`send("writer", ..)`）。
    ///
    /// 接收者是 `&self`（**派生**语义：父继续可用）。
    ///
    /// **持久性由父决定**：父有落点 → 子落 `<父>/children/<名字>/`（durable）；父是**暂存会话**
    /// （`.staging/`）→ 子也在里面，父 `save()` 提升时整棵树跟着 `rename` 走。
    ///
    /// 失败面：`Inherit::Forked` + 父会话正忙 → [`Error::Busy`]；`Name::Id` 名字非法 / 已被占用
    /// → [`Error::Args`]（名字即身份，不悄悄覆盖，也不悄悄改名）。
    pub fn fork(&self, how: Inherit<'_>, name: Name<'_>) -> Result<Self> {
        let key = match name {
            Name::Auto => auto_key(),
            Name::Id(id) => {
                let key = crate::pie::sanitize_key(id);
                if key.is_empty() || key.len() > 64 || key != id {
                    return Err(Error::Args(format!(
                        "子会话名字 {id:?} 不合法（只允许 [A-Za-z0-9._-]、1–64 字符）"
                    )));
                }
                if let Some(dir) = self.session_dir() {
                    let child = dir.join("children").join(&key);
                    // 两种“已被占用”：盘上有会话（上次跑过的），或本进程里已有一条活会话（刚 fork
                    // 的还没 `save`，盘上还没有文件 —— 所以必须查路由表）。
                    if child.join(crate::entry::FILE).exists()
                        || crate::inbox::lookup(&child).is_some()
                    {
                        return Err(Error::Args(format!(
                            "children/{key} 已经有会话了；换个名字，或自己去 load 那个目录"
                        )));
                    }
                }
                key
            }
        };
        self.fork_owned(&how.owned(), &key)
    }

    /// 收一条发给自己这条会话的消息（没有就等到 `timeout`），**取走并返回**。
    ///
    /// 给常驻成员用：`while let Some(m) = p.recv(120).await { p.chat(文本).await?; }`。
    /// 取走之后这条消息**不在你的历史里** —— 要留痕就把它交给 [`Pie::chat`]（那就是这一轮的提问）。
    /// 会话内部那条路不同：`aturn` 开头的 `drain_inbox` 会**自动**把收件箱转成 user 消息。
    pub async fn recv(&self, timeout: std::time::Duration) -> Option<crate::inbox::InboxMsg> {
        let inbox = self.with_session(|s| s.inbox_handle())?;
        inbox.wait(timeout).await?;
        inbox.take()
    }

    /// 当前会话**自己**的用量（没会话 → `None`）。
    pub fn session_usage(&self) -> Option<UsageTracker> {
        self.with_session(|s| s.usage.clone())
    }

    /// **给同一棵树里的另一条 agent 递话**（父→子 / 子→父 / 兄弟）。
    ///
    /// `to` 的解析顺序：① 相对当前会话树（`<根>/children/<to>`、自身 `children/<to>`、
    /// 根的目录名或 `"lead"`）② 全局会话目录 `<数据根>/sessions/<to>` ③ 直接当路径。
    ///
    /// `prompt` 只收 `system` / `user`（**最后一条必须是 user**，一次最多 8 条 / 32 KiB）——
    /// `assistant` / `tool` 一律拒（那是伪造对方说过的话 / 远程触发工具）。
    ///
    /// 返回收件箱 id：**受理 ≠ 已生效** —— 生效点是目标的下一个 apply point（每步开头）。
    ///
    /// **跨进程回退**：目标不在本进程里活着（但会话目录存在）时，消息被追加到它的
    /// `<会话目录>/inbox.jsonl`（与 `mail` 工具同一格式，读端是那边的 `drain_inbox_file`）。
    /// 那条路没有内存 id 可返，返回 `0` 表示“已投递、无 id”；且只承载正文
    /// （`system` 会并进同一段文本，落地后一律是 user 消息）。
    pub async fn send(&self, to: &str, prompt: impl Into<Prompt>) -> Result<u64> {
        let messages = prompt.into().into_messages();
        crate::inbox::validate(&messages).map_err(|e| Error::Args(e.to_string()))?;
        let me = self.session_dir().ok_or(Error::NoConv)?;
        let id = self.session_id().ok_or(Error::NoConv)?;
        let got = crate::inbox::send(
            &me,
            to,
            &id,
            &messages,
            Some(&self.inner.config.storage.sessions()),
        )
        .map_err(|e| Error::Args(e.to_string()))?;
        // 内存队列 → 收件箱 id；跨进程文件 → 没有 id 可返（`0` = 已投递）
        Ok(match got {
            crate::inbox::Delivered::Memory(id) => id,
            crate::inbox::Delivered::File(_) => 0,
        })
    }

    /// 从**当前对话**蒸馏一份经验包（`.brief(..)` 的输入）。
    ///
    /// 用的是 `Llm`（不碰会话本身，所以回合跑着时也能调）；对话是空的 → [`Error::NoConv`]。
    /// 产物建议落盘（`brief.md`）供人审 —— 经验该是能 review 的资产。
    pub async fn brief(&self, max_chars: usize) -> Result<Brief> {
        let history = self.history();
        let mut transcript = String::new();
        for m in &history {
            if m.compaction.is_some() || m.tool_calls.is_some() || m.tool_call_id.is_some() {
                continue;
            }
            let text = m.content_text();
            if text.trim().is_empty() {
                continue;
            }
            let clipped: String = text.chars().take(1200).collect();
            transcript.push_str(&format!("[{}] {clipped}\n", m.role));
            if transcript.chars().count() > max_chars.saturating_mul(8) {
                break; // 别把蒸馏的输入撑爆（输出才是要限长的那个）
            }
        }
        if transcript.trim().is_empty() {
            return Err(Error::NoConv);
        }
        let prompt = format!(
            "下面是一段工作过程的原始记录。把它蒸馏成一份**可复用的经验包**，供后续子任务直接照做。\n\
             只输出经验包本身，不要解释、不要复述对话，总长 ≤ {max_chars} 字。格式：\n\
             ## 规则\n（必须遵守的硬约束，每条一行）\n\
             ## 反例\n（明确不要的东西 / 见过的失败）\n\
             ## 步骤\n（照做就能产的流程）\n\n---\n{transcript}"
        );
        Ok(Brief::new(
            self.llm(prompt, LlmOptions::default())
                .await?
                .content
                .trim()
                .to_string(),
        ))
    }

    /// 算「子会话怎么建」——**不做任何 I/O**（eager 与懒建走同一份）。
    fn fork_plan(&self, how: &OwnedInherit, key: &str) -> Result<ForkPlan> {
        let brief = match how {
            OwnedInherit::Brief(t) => Some(t.clone()),
            _ => None,
        };

        // 上下文：只有 `Forked` 复制历史。
        // 父**还没有会话** = 没历史可继承（空，不算错）；父正忙 → 明确报错（不静默退化成空历史）
        let seeded = match how {
            OwnedInherit::Forked => match self.try_history() {
                Ok(h) => h,
                Err(Error::NoConv) => Vec::new(),
                Err(e) => return Err(e),
            },
            _ => Vec::new(),
        };

        // fork-delta：子会话**不复制**父的 entry，只记"我从父的哪个点长出来"。
        // 前提是父真有落盘目录（临时父没文件可指 → 退化成内联复制）。
        let fork_point = match how {
            OwnedInherit::Forked if !seeded.is_empty() && self.session_dir().is_some() => self
                .with_session(|s| s.journal.entries.last().map(|e| e.id().to_string()))
                .flatten()
                .map(|leaf| {
                    (
                        crate::entry::Fork {
                            session: self.session_id().unwrap_or_default(),
                            path: "../..".to_string(), // 子会话固定住在 <父>/children/<key>
                            entry: leaf,
                        },
                        self.session_id(),
                    )
                }),
            _ => None,
        };

        // 落点：父**真有落点**时 → `<父目录>/children/<key>`。临时会话 → 子会话也临时。
        let dir = self
            .session_dir()
            .map(|parent| parent.join("children").join(sanitize_key(key)));

        Ok(ForkPlan {
            dir,
            seed: Arc::new(seeded),
            fork: fork_point,
            parent: self.session_id(),
            parent_sys: self
                .with_session(|s| s.messages.first().map(|m| m.content_text()))
                .flatten(),
            brief,
            forked: matches!(how, OwnedInherit::Forked),
        })
    }

    /// 按计划**真建**一条子会话（写 brief 快照 / `fork_delta` / 前缀一致性检查都在这里）。
    ///
    /// 用的是传进来的 `inner`：它的 `config` 已经把 brief 拼进 `append_system_prompt` 了。
    fn build_child(inner: &Inner, plan: &ForkPlan) -> Session {
        let tools = inner
            .tools
            .clone()
            .unwrap_or_else(|| Registry::new(inner.config.tool_defaults()));
        let mut session = match &plan.dir {
            Some(dir) => Session::new(
                &inner.config,
                Some(dir.as_path()),
                (*inner.client).clone(),
                tools,
            ),
            None => Session::staging(&inner.config, (*inner.client).clone(), tools),
        };
        // 标上父会话：header 的 `parent` 一非空，`pie -r` 就不会把子会话当成“最新的主会话”抢走。
        session.journal.header.parent = plan
            .parent
            .clone()
            .map(|session| crate::entry::Parent { session });
        // 经验包快照：内容寻址 → 同一版 brief 的 N 个子任务天然共享一个文件。
        if let (Some(text), Some(dir)) = (&plan.brief, &plan.dir) {
            let sha = Brief::new(text.clone()).sha().to_string();
            let brief_dir = dir.join("brief");
            let path = brief_dir.join(format!("{sha}.md"));
            if let Err(e) = std::fs::create_dir_all(&brief_dir)
                .and_then(|()| std::fs::write(&path, text.as_bytes()))
            {
                crate::notice::warn(format!("brief 快照没写下去（{}）：{e}", path.display()));
            } else {
                session.journal.header.brief = Some(crate::entry::BriefRef {
                    sha,
                    path: PathBuf::from("brief").join(path.file_name().unwrap_or_default()),
                });
            }
        }
        // 拼上父前缀（fork 点或内联复制——都是 `fork_delta` 的内部两份支）。
        session.fork_delta(&plan.seed, plan.fork.clone());
        // `Forked` 的前缀一致性：子/父 system prompt 必须逐字节相同，否则缓存不命中。
        if plan.forked
            && let Some(parent_sys) = &plan.parent_sys
            && session
                .messages
                .first()
                .map(|m| m.content_text())
                .is_some_and(|child_sys| &child_sys != parent_sys)
        {
            crate::notice::warn(
                "Forked 子会话的 system prompt 与父不一致（前缀缓存会失效）；\
                 检查 fork 前后有没有改过配置（model/effort/tools/append_system_prompt）"
                    .to_string(),
            );
        }
        // **让这个子会话在账本里出现**（2026-12-09）：写 `custom{runtime}` + 持 `.running` 租约。
        // 没有它，`/task`、`/tab`、`/info` 里根本看不到 SDK 建出来的子 agent（`found_of` 的硬判据）。
        // 只有**有落点**的子会话才宣告（暂存会话没目录，宣告也没人扫得到）。
        if plan.dir.is_some() {
            session.announce_inline();
        }
        session
    }

    /// 造子 `Inner`：brief 拼进 `append_system_prompt`，`persist_id` 从 `plan.dir` 推。
    fn child_inner(&self, plan: &ForkPlan) -> Inner {
        let mut inner = self.inner.with_config_edit(|c| {
            if let Some(b) = &plan.brief {
                // 位置正好：`build_system_prompt` 把它插在「记忆之后、运行时状态之前」，
                // 对所有子任务逐字节相同 → 前缀缓存靠它命中
                c.append_system_prompt.push(b.clone());
            }
        });
        inner.persist_id = plan
            .dir
            .as_ref()
            .and_then(|d| d.file_name())
            .map(|n| n.to_string_lossy().into_owned());
        inner
    }

    /// 派生（内部版，**立即**建会话）：[`Pie::fork`] 用。
    fn fork_owned(&self, how: &OwnedInherit, key: &str) -> Result<Self> {
        let plan = self.fork_plan(how, key)?;
        let mut inner = self.child_inner(&plan);
        let session = Self::build_child(&inner, &plan);
        inner.session = Arc::new(Mutex::new(Slot::Live(Box::new(session))));
        let (halt, upstream) = inner.fork_halt();
        inner.halt = halt;
        inner.upstream = upstream;
        Ok(Self {
            inner: Arc::new(inner),
        })
    }

    /// 一条**运行时视图**：同配置、**空会话槽**（第一次 `chat` 才就地建一条临时会话）。
    ///
    /// 给「只算一笔、不要留痕」的场景用（`batch` 的每条 item 拿到的就是它）：
    /// - clone 很便宜（共享 config / client / cache / tape）；各条之间**互不共享会话**；
    /// - 这里 `chat(..)` 能跑（多轮 / `until` 都行），但会话是**暂存**的 —— 目录在 `.staging/`、
    ///   活不过本进程（要留就用 `save()` 提升）；
    /// - 要可复盘的子会话用 [`Pie::spawn`]。
    pub fn ephemeral(&self) -> Self {
        self.detached()
    }

    /// 一条**独立**、**无血缘**的 `Pie`：同配置、空会话槽、不落 children。
    ///
    /// **内部专用**：对外派生只有 [`Pie::fork`]（`fork(Inherit::None)` 就是这件事）。
    /// `batch` 每条样本的执行体用它——那条路径上一律不能建 `children/` 目录。
    pub(crate) fn detached(&self) -> Self {
        let mut inner = self.inner.with_config_edit(|_| {});
        inner.session = Slot::empty();
        inner.pending = None;
        inner.persist_id = None;
        let (halt, upstream) = inner.fork_halt();
        inner.halt = halt;
        inner.upstream = upstream;
        Self {
            inner: Arc::new(inner),
        }
    }

    /// **一次对话**：惰性队列，`run()` 或 `.await` 才真跑。
    ///
    /// 两种写法都支持：
    /// ```
    /// # async fn demo(p: pie::Pie) -> Result<(), pie::Error> {
    /// p.chat("a").chat("b").await?;          // 攒一次跑一次
    /// p.chat("c").await?;                    // 逐次跑
    /// # Ok(()) }
    /// ```
    pub fn chat<'a>(&self, prompt: impl Into<Prompt>) -> Chat<'a> {
        Chat::new(self.clone()).chat(prompt)
    }

    /// 把当前会话写盘（没有会话 → 空操作）。
    pub fn save(&self) -> Result<()> {
        self.with_session_mut(|s| s.save())
            .ok_or(Error::NoConv)?
            .map_err(|e| Error::Args(format!("保存会话失败：{e}")))
    }

    /// 跑一个回合（= `chat(task).await` 的正文）。同一个 `Pie` 连跑会累积历史。
    ///
    /// 这是 `Pie` 当“一条任务”用的最短写法；要链式/收敛/`until` 用 [`Pie::chat`]。
    pub async fn run(&self, task: &str) -> Result<String> {
        Ok(self.chat(task).await?.text)
    }

    /// 这条会话一共问了几次模型（= `Session.usage.calls`）。
    pub fn steps(&self) -> usize {
        self.session_usage()
            .map(|u| u.calls.max(0) as usize)
            .unwrap_or(0)
    }

    /// 历史快照（会话正忙时返回空 —— 回合期间读不到，UI 一律看事件）。
    ///
    /// 要区分“忙”和“根本还没有会话”用 [`Pie::try_history`]。
    /// 懒建的子句柄（`spawn`）上读历史 = **要看这条会话** → 会先把它建出来（之后一直是这条）。
    pub fn history(&self) -> Vec<Message> {
        if self.inner.pending.is_some() && self.with_session(|_| ()).is_none() {
            let _ = self.lease();
        }
        // 走 `history_arc()`（缓存命中时不读盘）；`Vec` 那一步克隆是签名要求的，省不掉
        self.with_session(|s| s.history_arc().to_vec())
            .unwrap_or_default()
    }

    /// 历史快照的**严格版**：没会话 → [`Error::NoConv`]，正忙（回合跑着）→ [`Error::Busy`]。
    pub fn try_history(&self) -> Result<Vec<Message>> {
        let slot = self.inner.session.lock_ok();
        match &*slot {
            Slot::Live(s) => Ok(s.history()),
            Slot::Busy => Err(Error::Busy),
            Slot::Empty => Err(Error::NoConv),
        }
    }

    /// 当前窗口的摘要（会话空/忙 → 空串）。
    pub fn summary(&self) -> String {
        self.with_session(|s| s.summary()).unwrap_or_default()
    }

    /// **注入一条上下文**（对齐 pi 的 `custom_message`）：见 [`Session::inject`]。
    ///
    /// 只在**回合边界**用（别在工具执行中间插）。还没会话 → 报错。
    pub fn inject(&self, custom_type: &str, text: &str, display: bool) -> Result<()> {
        self.with_session_mut(|s| s.inject(custom_type, text, display))
            .ok_or(Error::NoConv)
    }

    /// 当前会话的 system prompt（渲染后，= 发出去的 `messages[0]`）；还没会话 → `""`。
    ///
    /// 对齐 pi 的 `session.systemPrompt`：确认"模型到底看到了什么"看它就行。
    pub fn system_prompt(&self) -> String {
        self.with_session(|s| s.system_prompt()).unwrap_or_default()
    }

    /// 当前 system prompt 的分节（名字 → 正文）；还没会话 → 空。
    pub fn system_sections(&self) -> Vec<(String, String)> {
        self.with_session(|s| s.system_sections())
            .unwrap_or_default()
    }

    /// 手动压缩当前会话（`/compact` 的落点）。
    pub fn compact(
        &self,
        mode: crate::context::CompactMode,
    ) -> Result<crate::context::CompactStats> {
        let mut lease = self.lease_existing()?;
        Ok(lease.session().compact(mode))
    }

    /// 归档当前窗口、开新窗口（`/clear` 的落点），返回归档的条数。
    pub fn clear(&self) -> Result<usize> {
        let mut lease = self.lease_existing()?;
        lease.session().clear_window().map_err(Error::Io)
    }

    /// 当前会话的 id（= 目录名）；还没会话 → `None`。
    ///
    /// 懒建的子句柄（`spawn` 的每条）在**第一次 chat 之前**也能报：它给的是计划里的 id
    /// （`children/<key>` 的 `key`）—— 否则调用方连“我在哪条子会话上”都说不出来。
    pub fn session_id(&self) -> Option<String> {
        if let Some(planned) = self
            .inner
            .pending
            .as_ref()
            .and_then(|p| p.dir.as_ref())
            .and_then(|d| d.file_name())
            .map(|n| n.to_string_lossy().into_owned())
        {
            return Some(planned);
        }
        self.with_session(|s| {
            // header 里那个 id 才是会话的“名字”（= 目录名；暂存/子会话可能有别的 id）。
            let id = s.journal.header.id.trim();
            if !id.is_empty() {
                return id.to_string();
            }
            s.path
                .file_name()
                .map(|x| x.to_string_lossy().into_owned())
                .unwrap_or_default()
        })
    }

    /// 当前会话的目录；**没有落点 → `None`**（还没会话，或者是**还没提升**的暂存会话）。
    ///
    /// “有落点”的定义：由 `.at(ws)` / `.open(ws)` / `.load(ws)` 给的，或派生出的子会话
    /// （`<父>/children/<id>/`），或者暂存会话被 `save()` **提升**之后。
    pub fn session_dir(&self) -> Option<PathBuf> {
        if self.inner.persist_id.is_some() {
            return self.with_session(|s| s.path.clone());
        }
        // 没有预登记的落点（`Pie::new()` / `ephemeral()` 那条路）：
        // **提升了才算有** —— 暂存会话的目录还在 `.staging/` 里，不对外报。
        self.with_session(|s| s.is_durable().then(|| s.path.clone()))
            .flatten()
    }

    /// 订阅会话事件（跨回合、按事件名订；`"*"` = 全部）。
    ///
    /// 返回的 [`crate::event::Subscription`] **丢掉就退订**，所以留着它；
    /// 还没会话时返回 [`Error::NoConv`]（先 `chat` 或 `persist`）。
    pub fn on(
        &self,
        name: &str,
        listener: impl Fn(&crate::event::Event) -> std::result::Result<(), String>
        + Send
        + Sync
        + 'static,
    ) -> Result<crate::event::Subscription> {
        let owning = {
            let slot = self.inner.session.lock_ok();
            match &*slot {
                Slot::Live(s) => s.on(name, listener),
                _ => return Err(Error::NoConv),
            }
        };
        // 长活：owning 那份存在 `Inner` 里（会话换掉时旧凭据只是空转，无害）
        let handle = owning.keep_alive();
        self.inner.subs.lock_ok().push(owning);
        Ok(handle)
    }
}

// ---------------------------------------------------------------- Chat

/// 策略步算出来的"下一句"：`Some` = 注入这条 user 消息继续跑，`None` = 这一段跑完了。
pub type BoxNext<'a> = Pin<Box<dyn Future<Output = Option<String>> + Send + 'a>>;

/// 队列里的一步（名字不叫 `Step`：那个名字已经是 `Batch` 流水线的公开类型）。
enum ChatStep<'a> {
    /// 原样发出去的一批消息（`chat(..)` 的 `Prompt` 摊平后的结果）。
    Send(Vec<Message>),
    /// **策略**：看一眼上一轮（[`Round`]），算出下一步输入；返回 `None` = 这一段结束。
    Next(Box<dyn Fn(Pie, Round) -> BoxNext<'a> + Send + 'a>),
    /// 换工具集（**从这一步起**生效；不消耗回合）。
    Tools(Registry),
}

/// 一次对话：**惰性**队列。`chat` / `then` 只入队，`run()`（或 `.await`）才真跑。
///
/// 借用的是 `&Pie`（不是 `&mut`），所以“攒一次跑一次”和“逐次跑”两种写法都成立；
/// 同时只有一条对话流能拿到会话（另一条会拿到 [`Error::Busy`]）。
pub struct Chat<'a> {
    /// **持有**一份 `Pie`（克隆很便宜，共享同一个会话槽）——不是借用：
    /// 于是 `p.chat(..)` 之后 `p` 立刻可用，可以接 `p.clone().tools(..).chat(..)` 这种。
    /// `'a` 只约束链上的闭包（`then` / `on_turn` 还能借用局部变量）。
    pie: Pie,
    steps: Vec<ChatStep<'a>>,
    /// `then` 是循环体 → 必须有硬停机；**只有含 `then` 的链才强制要求**。
    max_turns: Option<usize>,
    max_steps: Option<usize>,
    parallel_tools: Option<bool>,
    on_turn: Option<Box<dyn FnMut(&Round) + Send + 'a>>,
    /// 入队时校验失败的原因（`run()` 立刻返回，一次请求也不发）。
    invalid: Option<String>,
}

/// 一轮的**只读快照**（`then` 的策略与 `on_turn` 都看它）。
///
/// 字段都是**拥有**的：策略返回的 future 要能跑出 `run` 的局部，借用会逼着整条链都不能装箱。
#[derive(Clone, Debug, Default)]
pub struct Round {
    /// 刚跑完那一轮的编号（**0 起**，与 `on_turn` 同一个口径）。
    ///
    /// `then` 的回调拿到的是"上一轮"的编号；第一个 `then` 调用拿到 `0`（前面那条 `chat` 是第 0 轮）。
    pub index: usize,
    /// **本段**第几轮（**0 起**）—— 想"这一段只跑一次"就 `if r.stage_index > 0 { None }`。
    pub stage_index: usize,
    /// 本轮的答复正文。
    pub answer: String,
    /// **这一轮新增**的消息：assistant 的 `tool_calls` + 各 tool 结果 + 最终 assistant。
    /// 想看"模型刚才干了什么"就看它（全量历史在跑完之后用 `p.history()`）。
    /// `then` 的回调拿到的是**上一轮**的增量（这一轮的还没开始跑）。
    pub messages: Vec<Message>,
}

/// 一条对话跑完的产物（[`Chat::run`] / `.await`）。
///
/// 与管线/扇出里那个「行」([`Sample`]) **不是一类东西**：这里只有「每轮说了什么 + 问了几次」，
/// 没有 id/data/meta，也不流经 `Batch`。
///
/// **不报 token**：全系统只有一个 token 口径（[`UsageTracker`] —— token 字段是**最近一次**上报值，
/// 即“当前上下文大小”，与 TUI 的 `/status` 一致）。一条链上再定义一套“累计”只会和它打架。
#[derive(Debug, Clone)]
pub struct ChatOutcome {
    pub texts: Vec<String>,
    /// 最后一轮的正文（= `texts.last()`；没有轮次时是空串）。
    pub text: String,
    /// 这条链一共问了几次模型。
    pub steps: usize,
}

impl<'a> Chat<'a> {
    fn new(pie: Pie) -> Self {
        Self {
            pie,
            steps: Vec::new(),
            max_turns: None,
            max_steps: None,
            parallel_tools: None,
            on_turn: None,
            invalid: None,
        }
    }

    /// 入队**一步**：一批现成的消息（`&str` / `Message` / `Vec<Message>` 都收）。
    ///
    /// 入队时就校验"这批消息自洽"（`tool` 必须回应紧邻的一组 `tool_calls`、一个 id 只回应一次）。
    /// **尾部挂着未回应的 `tool_calls` 是合法的** —— agent loop 会先把那批工具跑完再继续
    /// （`-r` 断在工具执行中途的会话也靠这条自愈）。
    pub fn chat(mut self, prompt: impl Into<Prompt>) -> Self {
        let messages = prompt.into().into_messages();
        if self.invalid.is_none()
            && let Err(e) = validate_batch(&messages, true)
        {
            self.invalid = Some(e);
        }
        self.steps.push(ChatStep::Send(messages));
        self
    }

    /// 入队**一段策略**：把上一轮（[`Round`]）交给闭包，它返回下一句 user 输入或 `None`。
    ///
    /// - 返回 `Some(s)`：把 `s` 当成一条 user 消息注入，跑一个回合，然后**再问这个闭包**；
    /// - 返回 `None`：这一段结束，走队列里的下一步；
    /// - 这一步是**循环体** —— 含 `then` 的链必须配 `.max_turns(n)`（否则直接 `Error::Args`）。
    ///
    /// 闭包能拿到 `Pie`（跑测试、派生临时会话、调 `p.judge(..)` 都行），所以"扮演用户/评审"
    /// 就写在这一个闭包里，不需要额外的类型。
    pub fn then<F, Fut>(mut self, f: F) -> Self
    where
        F: Fn(Pie, Round) -> Fut + Send + 'a,
        Fut: Future<Output = Option<String>> + Send + 'a,
    {
        let step: Box<dyn Fn(Pie, Round) -> BoxNext<'a> + Send + 'a> =
            Box::new(move |pie, round| {
                let fut = f(pie, round);
                let boxed: BoxNext<'a> = Box::pin(fut);
                boxed
            });
        self.steps.push(ChatStep::Next(step));
        self
    }

    /// **从这一步起**换工具集（不消耗回合）：`p.chat(a).tools("read").chat(b)` ——
    /// `a` 用 `Pie` 的默认，`b` 用 `read`。
    ///
    /// 输入同 [`Pie::tools`]（`&str` 按 `--tools` 说明裁内置，或直接给一张 [`Registry`]）。
    /// 链尾的 `.tools(..)`（后面没有回合步骤）当作**整条链**的工具集。
    pub fn tools(mut self, tools: impl IntoTools) -> Self {
        let reg = tools.into_tools(self.pie.inner.config.tool_defaults());
        self.steps.push(ChatStep::Tools(reg));
        self
    }

    /// 最多跑几个**回合**（全局硬上限，含所有段）。
    ///
    /// 与 [`Chat::max_steps`] 分清：`turns` 是“说几句话”，`steps` 是“一个回合里调几次模型/工具”。
    pub fn max_turns(mut self, n: usize) -> Self {
        self.max_turns = Some(n);
        self
    }

    /// 单回合最多几步（调模型/工具的次数），默认不限。
    pub fn max_steps(mut self, n: usize) -> Self {
        self.max_steps = Some(n);
        self
    }

    /// 同一批 `tool_call` 是否并发，默认跟随配置。
    pub fn parallel_tools(mut self, on: bool) -> Self {
        self.parallel_tools = Some(on);
        self
    }

    /// 每轮结束后的副作用（写笔记 / 打日志 / 查预算）；返回值被忽略。收 [`Round`] 快照。
    pub fn on_turn(mut self, f: impl FnMut(&Round) + Send + 'a) -> Self {
        self.on_turn = Some(Box::new(f));
        self
    }

    /// 真跑（`run()` 与 `.await` 等价）。
    pub async fn run(self) -> Result<ChatOutcome> {
        self.run_with().await
    }

    async fn run_with(mut self) -> Result<ChatOutcome> {
        if let Some(e) = self.invalid.take() {
            return Err(Error::Args(e));
        }
        if self.steps.is_empty() {
            return Err(Error::Args(
                "chat：队列是空的（先 `.chat(..)`）".to_string(),
            ));
        }
        // 第一步必须是 `chat(..)`：`then` 的回调拿的是"**刚跑完**那一轮"的编号与答复，
        // 链首就 `then` 的话那条 round 是假的（index 0、answer 空）—— 一开始就报错，别让它跑起来。
        if !matches!(self.steps.first(), Some(ChatStep::Send(_))) {
            return Err(Error::Args(
                "chat：第一步必须是 `.chat(..)`（`then` 只能接在已经跑过的回合后面）".to_string(),
            ));
        }
        // 链尾的 `.tools(..)`（后面没有回合步骤了）→ **当作整条链的工具集**。
        if matches!(self.steps.last(), Some(ChatStep::Tools(_)))
            && let Some(ChatStep::Tools(reg)) = self.steps.pop()
        {
            self.pie = self.pie.tools(reg);
        }
        // 调度纪律：`then` 是循环体 → 必须有硬停机兜底
        if self.steps.iter().any(|s| matches!(s, ChatStep::Next(_))) && self.max_turns.is_none() {
            return Err(Error::Args(
                "chat: `.then(..)` 是循环体，必须配 `.max_turns(n)`（否则一定跑不完）".to_string(),
            ));
        }
        // 可变持有：`.tools(..)` 那一步要换掉 `Pie` 的默认（`Inner::turn` 每回合会把它同步进会话）
        let mut pie = self.pie.clone();
        // 不粘滞：每次新的 `chat` 都从“未停”开始
        pie.inner.halt.reset();
        if pie.inner.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let inner = &self.pie.inner; // 只用来读步数/并发这些**不随步骤变**的默认

        let mut lease = self.pie.lease()?;
        let before = lease.session().usage.clone();
        let mut texts: Vec<String> = Vec::new();
        let mut last = String::new();
        // 上一轮**新增**的消息：`then` 的回调要能看到"模型刚才干了什么"（`on_turn` 用的是当轮那份）
        let mut last_delta: Vec<Message> = Vec::new();
        let mut steps = 0usize;
        let max_turns = self.max_turns;
        let max_steps = self.max_steps.or(inner.max_steps);
        let parallel = self.parallel_tools.or(inner.parallel_tools);
        let steps_queue = std::mem::take(&mut self.steps);

        'stages: for step in steps_queue {
            match step {
                ChatStep::Tools(reg) => {
                    // 会话与 `Pie` 两处都换：`Inner::turn` 每回合会把 `Pie` 的默认同步进会话，
                    // 只改会话的话「从这一步起」的语义活不过一回合
                    lease.session().tools(reg.clone());
                    pie = pie.clone().tools(reg);
                }
                ChatStep::Send(messages) => {
                    if max_turns.is_some_and(|m| texts.len() >= m) {
                        break 'stages;
                    }
                    let (text, used, delta) =
                        run_one(&pie.inner, lease.session(), messages, max_steps, parallel).await?;
                    steps += used;
                    last = text.clone();
                    texts.push(text);
                    last_delta = delta.clone();
                    let round = Round {
                        index: texts.len() - 1,
                        stage_index: 0,
                        answer: last.clone(),
                        messages: delta,
                    };
                    if let Some(f) = self.on_turn.as_mut() {
                        f(&round);
                    }
                }
                ChatStep::Next(f) => {
                    let mut stage_index = 0usize;
                    loop {
                        if pie.inner.is_cancelled() {
                            return Err(Error::Cancelled);
                        }
                        if max_turns.is_some_and(|m| texts.len() >= m) {
                            break 'stages;
                        }
                        let round = Round {
                            // 与 `on_turn` **同一个口径**：刚跑完那一轮的编号（0 起）。
                            // 第一个 `then` 调用因此拿到 0（前面那条 `chat` 是第 0 轮）。
                            index: texts.len().saturating_sub(1),
                            stage_index,
                            answer: last.clone(),
                            messages: last_delta.clone(),
                        };
                        let Some(input) = f(pie.clone(), round).await else {
                            break; // 这一段跑完了 → 下一步
                        };
                        let (text, used, delta) = run_one(
                            inner,
                            lease.session(),
                            vec![Message::user(input)],
                            max_steps,
                            parallel,
                        )
                        .await?;
                        steps += used;
                        last = text.clone();
                        texts.push(text);
                        last_delta = delta.clone();
                        let round = Round {
                            index: texts.len() - 1,
                            stage_index,
                            answer: last.clone(),
                            messages: delta,
                        };
                        if let Some(f) = self.on_turn.as_mut() {
                            f(&round);
                        }
                        stage_index += 1;
                    }
                }
            }
        }

        let after = &lease.session().usage;
        let calls = inner.turn_calls(before.calls, after.calls);
        inner.record_session_usage(calls, after);
        Ok(ChatOutcome {
            texts,
            text: last,
            steps,
        })
    }
}

impl<'a> std::future::IntoFuture for Chat<'a> {
    type Output = Result<ChatOutcome>;
    type IntoFuture = Pin<Box<dyn std::future::Future<Output = Result<ChatOutcome>> + Send + 'a>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(self.run())
    }
}

impl Inner {
    /// 这一回合的**调用次数**增量（`Session.usage.calls` 的差值）。
    ///
    /// token 不在这里算 —— 全系统只有“最近一次”这一个口径，见 [`ChatOutcome`] 的说明。
    fn turn_calls(&self, before_calls: i64, after_calls: i64) -> i64 {
        (after_calls - before_calls).max(0)
    }

    /// 把会话的用量并进 `Pie`：**token 覆盖**（取最近一次，与 `Session.usage` / TUI 同口径），
    /// `calls` 累加。
    fn record_session_usage(&self, calls: i64, last: &UsageTracker) {
        let mut u = self.usage.lock_ok();
        u.calls += calls;
        fn take(dst: &mut Option<i64>, src: Option<i64>) {
            if src.is_some() {
                *dst = src;
            }
        }
        take(&mut u.prompt_tokens, last.prompt_tokens);
        take(&mut u.completion_tokens, last.completion_tokens);
        take(&mut u.total_tokens, last.total_tokens);
        take(&mut u.prompt_cache_hit_tokens, last.prompt_cache_hit_tokens);
        take(
            &mut u.prompt_cache_miss_tokens,
            last.prompt_cache_miss_tokens,
        );
        take(&mut u.reasoning_tokens, last.reasoning_tokens);
    }
}

impl Inner {
    /// 这一支是否已被要求停（自己的信号 **或** 上游的）。
    fn is_cancelled(&self) -> bool {
        self.halt.is_cancelled() || self.upstream.as_ref().is_some_and(|u| u.is_cancelled())
    }

    /// 派生一条**新的**工作线时用：自己的信号是新的，上游记父的（只读）。
    ///
    /// 这样“父停 → 子停、子停 → 父不动”天然成立，不需要树级注册表。
    fn fork_halt(&self) -> (Cancel, Option<Cancel>) {
        (Cancel::new(), Some(self.halt.clone()))
    }

    /// 跑**一个回合**（含取消 + 优雅收尾），返回 `(答复, 本回合问了几次模型)`。
    ///
    /// 两层取消：`self.cancel`（`Pie::cancel()`，停这个根下的一切）+ `turn_stop`
    /// （`Pie::cancel()`，只停这一条）。`Pie` 级取消时先给这条会话
    /// 发取消，让它按自己的收尾逻辑写一条终止记录 —— 而不是把 future 直接 drop、历史里留一条没人回答的 user。
    async fn turn(
        &self,
        sess: &mut Session,
        messages: Vec<Message>,
        max_steps: Option<usize>,
        parallel_tools: Option<bool>,
        extra_stop: Option<&Cancel>,
    ) -> Result<(String, usize)> {
        if self.is_cancelled() || extra_stop.is_some_and(Cancel::is_cancelled) {
            return Err(Error::Cancelled);
        }
        let calls_before = sess.usage.calls;
        // 模型/思考深度继承 `Pie` 的默认（`RequestOptions` 是按次覆盖，这里显式传下去）
        let model = self.config.model.clone();
        let effort = self.config.reasoning_effort.clone();
        // **把默认模型同步进会话**：`p.model(..)` 换的是 `Pie` 的默认，而会话各自持一份
        // 客户端（`Message.model` 留痕、窗口/输出上限的能力解析都读它）。不同步的话
        // "请求用了 B、历史写成 A、窗口按 A 算"。`Session::model` 会补一条 model_change 事件
        // 并重置能力解析，模型没变时是空操作。
        if sess.config.model != model {
            sess.model(&model);
        }
        // **把默认工具集同步进会话**：`p.tools(..)` 换的是 `Pie` 的默认，而会话各自持一份
        // `Registry`。不同步的话「`p.tools(...)` 之后再 `chat`」会被静默忽略（只在**新**会话上生效）。
        if let Some(reg) = &self.tools {
            sess.tools(reg.clone());
        }
        let mut ro = RequestOptions::default()
            .model(&model)
            .with_stream(Some(self.stream));
        if !effort.trim().is_empty() {
            ro = ro.effort(&effort);
        }
        // 按次旋钮（`p.temperature(..)` / `p.max_tokens(..)`）：会话与 `llm` 两条路一致
        if let Some(t) = self.temperature {
            ro = ro.temperature(t);
        }
        if let Some(n) = self.max_tokens {
            ro = ro.max_tokens(n);
        }
        // 停一条回合必须落到**会话自己的**取消信号上（`Session::cancel()`）：只有它会让
        // `aturn` 里的请求 future 真的被 drop。`halt` 只是“用户想停”的开关。
        // 句柄要在 `run` 借走 `sess` **之前**取（之后拿不到 `&Session`）。
        let sess_stop = sess.cancel_handle();
        // 上游要是“没接”（根本身），这个 future 永远不 ready
        let upstream = async {
            match &self.upstream {
                Some(u) => u.cancelled().await,
                None => std::future::pending::<()>().await,
            }
        };
        let outcome = {
            let mut run =
                std::pin::pin!(sess.aturn_messages(messages, max_steps, parallel_tools, ro));
            tokio::select! {
                r = &mut run => r,
                // 自己这一支被停
                _ = self.halt.cancelled() => {
                    sess_stop.cancel();
                    run.await
                }
                // 父被停 → 落到自己的信号上（这样**我的**子任务也能看见），再收尾
                _ = upstream => {
                    self.halt.cancel();
                    sess_stop.cancel();
                    run.await
                }
            }
        };
        let got = outcome?;
        let used = (sess.usage.calls - calls_before).max(0) as usize;
        // `aturn` 用「返回 `CANCEL_TEXT`」表示这一轮被取消 → 抬成错误，调用方好分支
        if got == crate::cancel::CANCEL_TEXT {
            return Err(Error::Cancelled);
        }
        Ok((got, used))
    }
}

impl Inner {
    /// 复制一份 `Inner`（`client` / `cancel` / `usage` / `tape` / `record` 都共享），只改配置。
    fn with_config_edit(&self, f: impl FnOnce(&mut Config)) -> Self {
        let mut config = self.config.clone();
        let _ = &config;
        f(&mut config);
        // workspace 变了 → 作用域根跟着变（有 workspace 就 `<ws>/.pie`，否则按 cwd/全局）。
        // 放在这儿：SDK 的 `at` / `load` 改 workspace 走的是同一条路。
        config.storage.resync_scope(config.workspace.as_deref());
        // 客户端要**跟着配置走**：`model` / `reasoning_effort` / `max_tokens` 都是它的字段，
        // 而 `Session` 直接读客户端 —— 只改 `config` 会让两条路各说各话
        // （`Llm` 显式传参、`Session` 读客户端），指纹还会对不上。
        // `LlmClient` 的 clone 很便宜（共享 reqwest 连接池），所以这里直接克隆再改。
        let mut client = (*self.client).clone();
        client.set_model(&config.model);
        client.set_reasoning_effort(Some(&config.reasoning_effort));
        client.set_max_tokens(config.reserved_tokens.map(|n| n as i64));
        Self {
            config,
            client: Arc::new(client),
            usage: Arc::clone(&self.usage),
            max_steps: self.max_steps,
            parallel_tools: self.parallel_tools,
            temperature: self.temperature,
            max_tokens: self.max_tokens,
            stream: self.stream,
            tools: self.tools.clone(),
            session: Arc::clone(&self.session),
            pending: self.pending.clone(),
            halt: self.halt.clone(),
            upstream: self.upstream.clone(),
            subs: Arc::clone(&self.subs),
            persist_id: self.persist_id.clone(),
        }
    }

    /// 记一次成功调用的用量。
    fn record_usage(&self, usage: &Usage) {
        self.usage.lock_ok().record(usage);
    }

    /// 生效的模型：按次覆盖 > 这个 `Pie` 的默认（`config.model`，可被 `Pie::model` 改）。
    ///
    /// 读 `config` 而不是 `client.model`：`LlmClient` 是按构造时的配置建的，
    /// 根级改默认值不该逼我们重建一个 reqwest client（请求一律显式带 `model`）。
    fn model_of(&self, model: Option<&str>) -> String {
        model
            .map(str::to_string)
            .unwrap_or_else(|| self.config.model.clone())
    }
}

/// [`Pie::tools`] 的输入：一个 `--tools` 风格的说明，或一张现成的 [`Registry`]。
pub trait IntoTools {
    fn into_tools(self, defaults: HashMap<String, toml::Table>) -> Registry;
}

impl IntoTools for &str {
    fn into_tools(self, defaults: HashMap<String, toml::Table>) -> Registry {
        crate::tools::tools_from_spec(Some(self), Registry::new(defaults))
    }
}

impl IntoTools for String {
    fn into_tools(self, defaults: HashMap<String, toml::Table>) -> Registry {
        self.as_str().into_tools(defaults)
    }
}

/// 直接给一张表：唯一能带**自定义 / 插件**工具的入口。
impl IntoTools for Registry {
    fn into_tools(self, _defaults: HashMap<String, toml::Table>) -> Registry {
        self
    }
}

// ---------------------------------------------------------------- 派生：Brief / 子会话

/// 子任务的**上下文从哪来**（`fork` / `spawn` 的唯一策略参数）。
///
/// 三条的差别只有一个：子会话那段**前缀**是什么。而前缀就是 token 成本的单位
/// ——`None` 最便宜、`Brief` 一次蒸馏 N 次复用（子任务之间前缀相同 → 缓存命中）、
/// `Forked` 最保真但付 `N × 父历史`。
///
/// 前缀稳定性：system（+ brief 段）必须对**所有子任务逐字节相同**，每条不同的东西
/// （`{id}` 之类）只能出现在最后那句里——否则缓存全失效，`Forked` 立刻变成真 N 倍。
#[derive(Clone, Debug)]
pub enum Inherit<'a> {
    /// 什么都不继承（默认）：只拿到自己的 prompt。
    None,
    /// 继承一份**蒸馏过的经验包**（拼进 system prompt 的末尾）。
    Brief(&'a Brief),
    /// 复制父对话的历史（去掉 system / 工具消息，只留 user·assistant 文本）。
    Forked,
}

/// [`Pie::fork`] 的子会话**名字**（= `<父>/children/<名字>/` 的目录名，也就是它的会话 id）。
///
/// 与 [`Inherit`] 正交：那个管“带什么上下文”，这个只管“叫什么”——
/// 持久性不在这里（**父有落点 → 子也落；父是暂存会话 → 子也暂存**）。
pub enum Name<'a> {
    /// 自动名：`fork-<本地戳>-<进程内序号>`。
    ///
    /// 为什么不只用毫秒：并发扇出（`file_concurrency=5`、一批 `chat` 同时 fork）常在**同一毫秒**
    /// 派生好几条，撞进同一个目录 → 会话文件互相覆盖、转录快照写同一个 `.tmp`
    ///（表现为 `[转录快照] 写入失败 …: No such file or directory`）。序号让它同一毫秒也不同。
    Auto,
    /// 调用方给的名字：团队里按名字寻址（`send("writer", ..)`）。
    ///
    /// 只允许 `[A-Za-z0-9._-]`、1–64 字符；**不静默改名**（非法就报错）；
    /// `children/<名字>` 已经被占（盘上或本进程路由表里）也报错——名字就是身份。
    Id(&'a str),
}

/// 蒸馏出来的**经验包**：规则 / 反例 / 步骤，一份文本、可落盘、可人工改。
///
/// 由 [`Pie::brief`] 产出；也可以 `Brief::new(include_str!("brief.md"))` 直接读现成的
/// ——“经验”因此是能 review、能进 git 的资产，而不是每次现生成的黑箱。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Brief {
    text: String,
    /// 内容的短哈希（`brief/<sha8>.md` 的文件名 / 产物里的 provenance）。
    sha: String,
}

impl Brief {
    pub fn new(text: impl Into<String>) -> Self {
        let text = text.into();
        let sha = brief_sha(&text);
        Self { text, sha }
    }

    /// 内容的短哈希（8 位）—— 写进子会话 header，回答"这条数据是哪版经验生成的"。
    pub fn sha(&self) -> &str {
        &self.sha
    }

    /// 从文件读（不存在 → 出错；不做兜底，免得“经验悄悄没了”）。
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        Ok(Self::new(std::fs::read_to_string(path.as_ref())?))
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn is_empty(&self) -> bool {
        self.text.trim().is_empty()
    }
}

/// 内容 → 8 位短哈希（经验包的版本号；`brief/<sha8>.md`）。
fn brief_sha(text: &str) -> String {
    // 只用标准库没有 sha256，这里用 FNV-1a 64（8 字节）—— 用途是"版本可区分"，不是安全
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in text.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x1000_0000_01b3);
    }
    format!("{h:016x}")[..8].to_string()
}

/// [`Inherit`] 的**拥有版**（要跨 `.await` / 跨线程用，所以把 brief 拷成 `String`）。
#[derive(Clone, Debug)]
enum OwnedInherit {
    None,
    Brief(String),
    Forked,
}

/// 「子会话怎么建」的全部决定（**不做任何 I/O**）。
///
/// eager（[`Pie::fork_owned`]）与懒建（[`Pie::lazy_child`]）走同一份；
/// 懒建时它就存在 `Inner::pending` 里，等第一次 `chat` 才拿来真建会话。
#[derive(Clone)]
struct ForkPlan {
    /// 会话落在哪（`None` = 临时会话，不落盘）
    dir: Option<PathBuf>,
    /// 父历史快照（`Inherit::Forked` 才有；空 = 空上下文）
    seed: Arc<Vec<Message>>,
    /// fork 点（能指到父会话文件时才有；`None` = 内联复制 `seed`）
    fork: Option<(crate::entry::Fork, Option<String>)>,
    /// 父会话 id（写进 header 的 `parent`，让 `pie -r` 不把子会话抢走）
    parent: Option<String>,
    /// 父会话的 system prompt（`Forked` 的“前缀一致性”检查用）
    parent_sys: Option<String>,
    /// 经验包正文（拼进 system prompt + 落 `brief/<sha8>.md`）
    brief: Option<String>,
    /// 是不是 `Forked`（决定建会话时要不要打前缀一致性警告）
    forked: bool,
}

impl Inherit<'_> {
    fn owned(&self) -> OwnedInherit {
        match self {
            Inherit::None => OwnedInherit::None,
            Inherit::Brief(b) => OwnedInherit::Brief(b.text.clone()),
            Inherit::Forked => OwnedInherit::Forked,
        }
    }
}

/// 目录名消毒（`Sample::id` 可能是哈希/带斜杠的路径）。
fn sanitize_key(key: &str) -> String {
    let s: String = key
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '\0' => '-',
            c if c.is_control() => '-',
            c => c,
        })
        .collect();
    if s.is_empty() { "item".to_string() } else { s }
}

/// [`Name::Auto`] 生成的那个名字：`fork-<毫秒>-<进程内序号>`（并发扇出也不会撞）。
fn auto_key() -> String {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    format!(
        "fork-{millis}-{}",
        N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    )
}

// ---------------------------------------------------------------- 一次调用（无会话）

/// [`Pie::llm`] / [`Pie::json`] / [`Pie::choose`] 的**按次参数**：`None` = 跟随 `Pie` 的默认。
///
/// 不给它链式 setter（那就是"第二个 builder"）：写字面量
/// `LlmOptions { temperature: Some(0.2), ..Default::default() }`。
#[derive(Clone, Debug, Default)]
pub struct LlmOptions {
    pub model: Option<String>,
    pub temperature: Option<f32>,
    pub max_tokens: Option<i64>,
    /// 思考深度：`none` / `off` = 关掉。
    pub reasoning_effort: Option<String>,
    /// `json_object` 时要 [`ResponseFormat::JsonObject`]；默认 `Text`。
    pub response_format: ResponseFormat,
}

impl Pie {
    /// **一次模型调用**：不建会话、不进历史、不发 system prompt、不跑工具循环。
    ///
    /// 返回 [`Completion`]（正文 + 思考 + `tool_calls` + 用量）。只要正文就取 `.content`；
    /// 要结构化用 [`Pie::json`]，多选一用 [`Pie::choose`]，判分用 [`Pie::judge`]。
    ///
    /// `prompt` 收 `&str` / `Message` / `Vec<Message>` / `&[Message]`（见 [`Prompt`]）。
    pub async fn llm(&self, prompt: impl Into<Prompt>, options: LlmOptions) -> Result<Completion> {
        let messages = prompt.into().into_messages();
        self.complete_messages(&messages, &[], options).await
    }

    /// **结构化输出**：要 `json_object`，解析失败**再发一次**（把错因与原始回答带回去修）。
    ///
    /// 只补这一次 —— `LlmClient` 自己的传输级重试已经在下面兜住，别叠。
    pub async fn json<T: DeserializeOwned>(
        &self,
        prompt: impl Into<Prompt>,
        options: LlmOptions,
    ) -> Result<T> {
        let messages = prompt.into().into_messages();
        let json = LlmOptions {
            response_format: ResponseFormat::JsonObject,
            ..options
        };
        let first = self.complete_messages(&messages, &[], json.clone()).await?;
        match parse_json::<T>(&first.content) {
            Ok(v) => Ok(v),
            Err(e) => {
                let mut retry = messages;
                retry.push(Message::assistant(first.content.clone()));
                retry.push(Message::user(format!(
                    "上面这段不是合法 JSON（{e}）。只输出修正后的 JSON，不要解释、不要代码块围栏。"
                )));
                let second = self.complete_messages(&retry, &[], json).await?;
                parse_json::<T>(&second.content)
            }
        }
    }

    /// **多选一**（返回下标，0 起）。比 `json` 便宜、比自由文本稳：让模型只回一个数字。
    pub async fn choose(
        &self,
        prompt: impl Into<Prompt>,
        options: LlmOptions,
        choices: &[&str],
    ) -> Result<usize> {
        if choices.is_empty() {
            return Err(Error::Args("choose 的 choices 不能为空".to_string()));
        }
        let list = choices
            .iter()
            .enumerate()
            .map(|(i, o)| format!("{}. {o}", i + 1))
            .collect::<Vec<_>>()
            .join("\n");
        let ask = format!(
            "{}\n\n选项：\n{list}\n\n只回答一个数字（1-{}），不要解释。",
            prompt_text(prompt.into()),
            choices.len()
        );
        let answer = self
            .complete_messages(
                &[Message::user(ask)],
                &[],
                LlmOptions {
                    temperature: Some(0.0),
                    max_tokens: Some(4),
                    ..options
                },
            )
            .await?;
        parse_choice(&answer.content, choices.len()).ok_or_else(|| {
            Error::Args(format!(
                "模型没有按格式回答（要 1-{}）：{:?}",
                choices.len(),
                answer.content
            ))
        })
    }

    /// `llm` / `json` / `choose` 共用的那一次往返（**请求体的唯一入口**在 `LlmClient` 里）。
    async fn complete_messages(
        &self,
        messages: &[Message],
        tools: &[Value],
        options: LlmOptions,
    ) -> Result<Completion> {
        // 无状态调用没人替它跑工具 → 尾部悬空 `tool_calls` 直接报错，别等 400
        validate_batch(messages, false).map_err(Error::Args)?;
        if self.inner.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let stop = self.inner.halt.clone();
        let model = self.inner.model_of(options.model.as_deref());
        let effort = options
            .reasoning_effort
            .or_else(|| self.inner.client.reasoning_effort().map(str::to_string));
        check_effort(effort.as_deref())?;
        let mut ro = RequestOptions::default()
            .model(&model)
            .with_stream(Some(false));
        if options.response_format == ResponseFormat::JsonObject {
            ro = ro.json();
        }
        if let Some(level) = &effort {
            ro = ro.effort(level);
        }
        let max_tokens = options
            .max_tokens
            .or(self.inner.max_tokens)
            .or_else(|| self.inner.client.max_tokens());
        if let Some(n) = max_tokens {
            ro = ro.max_tokens(n);
        }
        let temperature = options.temperature.or(self.inner.temperature);
        if let Some(t) = temperature {
            ro = ro.temperature(t);
        }
        let client = Arc::clone(&self.inner.client);
        let got = tokio::select! {
            r = client.complete(messages, tools, ro, |_| {}) => r?,
            _ = stop.cancelled() => Err(Error::Cancelled)?,
        };
        let completion = Completion {
            content: got.content.unwrap_or_default(),
            reasoning: got.reasoning_content,
            tool_calls: got.tool_calls,
            usage: got.usage,
        };
        self.inner.record_usage(&completion.usage);
        Ok(completion)
    }
}

/// 把 `Prompt` 摊平成一段文字（`choose` 要把它塞进一个模板里）。
fn prompt_text(prompt: Prompt) -> String {
    prompt
        .into_messages()
        .iter()
        .map(Message::content_text)
        .collect::<Vec<_>>()
        .join("\n\n")
}

// ---------------------------------------------------------------- 小工具

/// 校验思考深度：认 CLI 那套档位（[`crate::config::THINKING_LEVELS`]），空串也算「关掉」。
///
/// 为什么在**调用时**校验而不是在 setter 里：setter 只能返回 `Self`（链式），
/// 在这里报错既不破坏链式写法，又能把「可用档位」一起列出来。
fn check_effort(level: Option<&str>) -> Result<()> {
    let Some(raw) = level else { return Ok(()) };
    let v = raw.trim();
    if v.is_empty() || crate::config::THINKING_LEVELS.contains(&v) {
        Ok(())
    } else {
        Err(Error::Args(format!(
            "未知的思考深度 {raw:?}（可用：{}；空串 / `none` / `off` = 关掉）",
            crate::config::THINKING_LEVELS.join(" / ")
        )))
    }
}

/// 从模型回答里抠出 JSON：容忍 ``` 围栏、前后废话。
pub(crate) fn parse_json<T: DeserializeOwned>(text: &str) -> Result<T> {
    let trimmed = text.trim();
    let body = strip_code_fence(trimmed).unwrap_or(trimmed);
    let body = slice_json(body).unwrap_or(body);
    Ok(serde_json::from_str::<T>(body)?)
}

fn strip_code_fence(text: &str) -> Option<&str> {
    let rest = text.strip_prefix("```")?;
    // 跳过语言标注那一行
    let rest = rest.split_once('\n').map(|(_, r)| r).unwrap_or(rest);
    Some(rest.trim_end().trim_end_matches("```").trim())
}

/// 从第一处 `{` / `[` 到最后一处配对的 `}` / `]`。
fn slice_json(text: &str) -> Option<&str> {
    let start = text.find(['{', '['])?;
    let end = text.rfind(['}', ']'])?;
    (end > start).then(|| &text[start..=end])
}

/// 从回答里认出一个 1..=len 的下标（模型常带 "2)" / "选项 2" / "答案是 2"）。
fn parse_choice(text: &str, len: usize) -> Option<usize> {
    let mut run = String::new();
    let mut runs: Vec<String> = Vec::new();
    for c in text.chars() {
        if c.is_ascii_digit() {
            run.push(c);
            continue;
        }
        if !run.is_empty() {
            runs.push(std::mem::take(&mut run));
        }
    }
    if !run.is_empty() {
        runs.push(run);
    }
    runs.iter()
        .filter_map(|r| r.parse::<usize>().ok())
        .find(|n| (1..=len).contains(n))
        .map(|n| n - 1)
}

/// **消息列表的合法性**（与 OpenAI 兼容端的校验同口径，2026-11-29 实测）：
///
/// 1. 非空；
/// 2. 每条 `tool` 必须回应"当前那组未完成的 `tool_calls`"里的某个 `id`；
/// 3. 同一个 `id` 只能回应一次；整组回应完，才能出现别的消息（顺序不限）；
/// 4. 结尾仍打开着（还有没被回应的 `tool_calls`）→ 看 `pending_ok`：
///    agent loop 会先把它们跑完（`Chat` → `true`），无状态调用没人替它跑（→ `false`）。
///
/// 其它（`system` 的位置/数量、连续 `user`、`assistant` 开头或结尾）服务端都收，这里不拦。
fn validate_batch(messages: &[Message], pending_ok: bool) -> std::result::Result<(), String> {
    if messages.is_empty() {
        return Err("消息列表不能为空".to_string());
    }
    let mut pending: Vec<String> = Vec::new();
    let mut at = 0usize;
    for (i, m) in messages.iter().enumerate() {
        at = i;
        match m.role.as_str() {
            "tool" => {
                let id = m.tool_call_id.as_deref().unwrap_or_default();
                if pending.is_empty() {
                    return Err(format!(
                        "第 {} 条是 tool 消息（{id}），但前面没有未回应的 tool_calls",
                        i + 1
                    ));
                }
                let Some(pos) = pending.iter().position(|p| p == id) else {
                    return Err(format!(
                        "第 {} 条 tool 消息的 tool_call_id={id} 不是这一组 tool_calls 里的（缺的是 {:?}）",
                        i + 1,
                        pending
                    ));
                };
                pending.remove(pos);
            }
            _ => {
                if !pending.is_empty() {
                    return Err(format!(
                        "第 {} 条是 {} 消息，但上一组 tool_calls 还没回应完（缺 {:?}）",
                        i + 1,
                        m.role,
                        pending
                    ));
                }
                if m.role == "assistant" {
                    pending = m
                        .tool_calls
                        .as_ref()
                        .map(|c| c.iter().map(|c| c.id.clone()).collect())
                        .unwrap_or_default();
                }
            }
        }
    }
    if !pending.is_empty() && !pending_ok {
        return Err(format!(
            "第 {} 条之后还有 {} 个 tool_calls 没被回应（无状态调用不会替你执行它们）：{:?}",
            at + 1,
            pending.len(),
            pending
        ));
    }
    Ok(())
}

/// 会话树的根：把末尾的 `/children/<key>` 一层层剥掉（父子同树判定用它）。
///
/// 实现只有一份：[`crate::tree::root`]（TUI 列树、`/task` 判层级用的是同一个）。
pub(crate) fn tree_root(dir: &std::path::Path) -> &std::path::Path {
    crate::tree::root(dir)
}

/// 跑**一个回合**，返回 `(答复, 调用次数, 本轮新增的消息)`。
///
/// ⚠ **一个字节的 UI 都不写**（2026-12-11）：没有进度行、没有 spinner、没有工具状态区 ——
/// `Chat` 是执行体。要看“现在在干什么”就订阅事件：`Session::on("tool_call" / "tool_result")`
/// 或者 `TurnEvent` 流（TUI 就是这么画消息流的），进度条同理由前端自己维护。
#[allow(clippy::too_many_arguments)]
async fn run_one(
    inner: &Inner,
    session: &mut Session,
    messages: Vec<Message>,
    max_steps: Option<usize>,
    parallel_tools: Option<bool>,
) -> Result<(String, usize, Vec<Message>)> {
    let len_before = session.messages.len();
    let started = std::time::Instant::now();
    let (text, used) = inner
        .turn(session, messages, max_steps, parallel_tools, None)
        .await?;
    let turn_secs = started.elapsed().as_secs_f64();
    tracing::debug!(
        target: "pie::chat",
        steps = used,
        elapsed_ms = (turn_secs * 1000.0) as u64,
        chars = text.chars().count(),
        "回合完成"
    );
    let delta = session
        .messages
        .get(len_before..)
        .map(|s| s.to_vec())
        .unwrap_or_default();
    Ok((text, used, delta))
}

#[cfg(test)]
mod tests;
