//! SDK 入口：**`Pie`**（配置 + 共享资源的根）、**`Llm`**（单次调用句柄）、
//! **`Pie`**（一条任务的会话）与 **`Batch`**（一批样本流过若干阶段）。
//!
//! ```text
//! Pie        配置 / Storage / LlmClient / Cancel / 记账  ← 你只需要建一次
//!  ├ Llm     一次模型调用：text / chat / json / choose / yes / complete / stream
//!  ├ Pie     一条任务的会话（工具循环 + 历史）
//!  └ Batch   一批样本：源 → 阶段（map/filter/dedup）→ 终端（collect/for_each/write_jsonl）
//! ```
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
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use futures_util::stream::{self, Stream, StreamExt};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};

use crate::attach::Attach;
use crate::cancel::Cancel;
use crate::config::Config;
use crate::llm::{
    LlmClient, LlmError, Message, RequestOptions, ResponseFormat, ToolCall, Usage, UsageTracker,
};
use crate::session::Session;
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
        self.inner
            .usage
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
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
            *self.slot.lock().unwrap_or_else(|e| e.into_inner()) = Slot::Live(s);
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
        let mut slot = self.inner.session.lock().unwrap_or_else(|e| e.into_inner());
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
        let mut slot = self.inner.session.lock().unwrap_or_else(|e| e.into_inner());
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
        let slot = self.inner.session.lock().unwrap_or_else(|e| e.into_inner());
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
        if !matches!(
            &*self.inner.session.lock().unwrap_or_else(|e| e.into_inner()),
            Slot::Empty
        ) {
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

    /// 这条 `Pie` **有没有真建出会话**（懒建但没 chat 过 → `false`）。
    pub(crate) fn has_session(&self) -> bool {
        self.with_session(|_| ()).is_some()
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
                .with_session(|s| s.log.entries.last().map(|e| e.id().to_string()))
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
        session.parent = plan.parent.clone();
        session.log.header.parent = plan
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
                crate::log::warn(format!("brief 快照没写下去（{}）：{e}", path.display()));
            } else {
                session.log.header.brief = Some(crate::entry::BriefRef {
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
            crate::log::warn(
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

    /// 派生（内部版，**懒建**）：先拿空槽 + 计划，第一次 `chat` 才真建。
    ///
    /// `seed` = 父历史快照（`.inherit()`）；`persist` = 要不要落盘（`sessions()`）。
    /// 没 seed 且不落盘 → 调用方应该直接用 [`Pie::ephemeral`]（这里也兼容，但会白造一份计划）。
    fn lazy_child_with(
        &self,
        seed: Option<Arc<Vec<Message>>>,
        brief: Option<String>,
        key: &str,
        persist: bool,
    ) -> Result<Self> {
        let mut plan = self.fork_plan(&OwnedInherit::None, key)?;
        plan.brief = brief;
        if !persist {
            plan.dir = None; // 不落盘：会话是临时的（但有 seed）
        }
        if let Some(seed) = seed {
            plan.seed = seed;
            plan.fork = None; // 快照可能与“父文件最后一条”对不上 → 内联复制
        }
        let mut inner = self.child_inner(&plan);
        inner.session = Slot::empty();
        inner.pending = Some(plan);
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
        self.with_session(|s| s.history()).unwrap_or_default()
    }

    /// 历史快照的**严格版**：没会话 → [`Error::NoConv`]，正忙（回合跑着）→ [`Error::Busy`]。
    pub fn try_history(&self) -> Result<Vec<Message>> {
        let slot = self.inner.session.lock().unwrap_or_else(|e| e.into_inner());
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

    /// **注入一条上下文**（对齐 pi 的 `custom_message`）：见 [`Session::inject_context`]。
    ///
    /// 只在**回合边界**用（别在工具执行中间插）。还没会话 → 报错。
    pub fn inject_context(&self, custom_type: &str, text: &str, display: bool) -> Result<()> {
        self.with_session_mut(|s| s.inject_context(custom_type, text, display))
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
            let id = s.log.header.id.trim();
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
            let slot = self.inner.session.lock().unwrap_or_else(|e| e.into_inner());
            match &*slot {
                Slot::Live(s) => s.on(name, listener),
                _ => return Err(Error::NoConv),
            }
        };
        // 长活：owning 那份存在 `Inner` 里（会话换掉时旧凭据只是空转，无害）
        let handle = owning.keep_alive();
        self.inner
            .subs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(owning);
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
        // 一条链一个进度 key：同一个 key 的 `progress` 会**就地刷新一行**。
        let key = format!("chat-{}", {
            static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        });
        let out = self.run_with(&key).await;
        // 成功**不打链尾那一行**：上一轮自己那行已经把「几 steps、花多久」说完了。
        if let Err(e) = &out {
            crate::log::line(format!("[chat] ✗ {e}"));
        }
        out
    }

    async fn run_with(mut self, key: &str) -> Result<ChatOutcome> {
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
                    let label = preview(&messages_label(&messages), PROGRESS_PREVIEW);
                    let (text, used, delta) = run_one(
                        &pie.inner,
                        lease.session(),
                        messages,
                        max_steps,
                        parallel,
                        key,
                        &label,
                    )
                    .await?;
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
                        let label = preview(&input, PROGRESS_PREVIEW);
                        let (text, used, delta) = run_one(
                            inner,
                            lease.session(),
                            vec![Message::user(input)],
                            max_steps,
                            parallel,
                            key,
                            &label,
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
        let mut u = self.usage.lock().unwrap_or_else(|e| e.into_inner());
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
        self.usage
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .record(usage);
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

// ---------------------------------------------------------------- Batch（一批样本流过若干阶段）

/// 管线里流过的一条样本 **或** 一次扇出的产物 —— 同一个类型（两个方向共用的“行”）。
///
/// 为什么叫 `Sample` 而不是 `Outcome`：`Batch` 的文档与 `Stats` 一直用「一条样本」这个词
/// （“一批样本流过若干阶段”），这里是把它变成类型名；而「跑完的产物」那是
/// [`ChatOutcome`]（一段对话）的事，两者字段完全不同、也不互相流经。
///
/// - **作为管线元素**（[`Batch`]）：`id` 用于去重/断点续跑，`meta` 记来源；
///   后四个字段（`session_dir` / `steps` / `usage` / `brief`）永远是空值。
/// - **作为扇出产物**（`p.spawn(..)` / 会话型批）：`data` = 子任务交回的东西（`map` 的返回值），
///   后四个字段说明“子会话落在哪、花了多少、用哪版经验包”。
///
/// 注意 `data` **一定有值**：解析失败的输入记录根本不会进管线（见 [`ErrorPolicy`]），
/// 阶段里出错的样本也不会变成「半个 sample」——它会进 [`Stats::failures`]。
#[derive(Debug, Clone)]
pub struct Sample<T> {
    /// 稳定标识：jsonl = 该行原文的短哈希；内存源 = `#0` / `#1`…；`Json::field(..)` 可指定。
    pub id: String,
    pub data: T,
    pub meta: Meta,
    /// 子会话落在哪儿（仅 `sessions()` 批；父会话有 id 时是 `<主会话>/children/<id>/`）——
    /// 要细节就去 `read` 它，正文不回传给父上下文。
    pub session_dir: Option<PathBuf>,
    /// 这条子任务一共问了几次模型（仅 `sessions()` 批）。
    pub steps: usize,
    /// 这条子任务花了多少（仅 `sessions()` 批）。
    pub usage: UsageTracker,
    /// 用的是哪版经验包（`Inherit::Brief` 才有，= `brief/<sha8>.md` 的文件名）。
    pub brief: Option<String>,
}

impl<T> Sample<T> {
    /// 造一条只带数据/来源的行（`session_dir` / `steps` / `usage` / `brief` 空值）。
    pub fn new(id: impl Into<String>, data: T) -> Self {
        Self::with_meta(id, data, Meta::default())
    }

    pub fn with_meta(id: impl Into<String>, data: T, meta: Meta) -> Self {
        Self {
            id: id.into(),
            data,
            meta,
            session_dir: None,
            steps: 0,
            usage: UsageTracker::default(),
            brief: None,
        }
    }

    /// 扇出产物：在一条数据外面补上「子会话在哪 / 花了多少 / 哪版经验包」。
    pub fn spawned(
        id: impl Into<String>,
        data: T,
        session_dir: Option<PathBuf>,
        usage: UsageTracker,
        brief: Option<String>,
    ) -> Self {
        Self {
            id: id.into(),
            data,
            meta: Meta::default(),
            session_dir,
            steps: usage.calls.max(0) as usize,
            usage,
            brief,
        }
    }
}

/// 这条样本从哪来（报错定位、人工复核、`resume` 对账都要它）。
#[derive(Debug, Clone, Default)]
pub struct Meta {
    /// 源文件路径（内存源为空）。
    pub source: Option<String>,
    /// 在源文件里的行号（1 起）。
    pub line: Option<usize>,
    /// 你想塞的其它东西（数据版本、采样温度…）。
    pub extra: serde_json::Map<String, Value>,
}

/// 一条样本在某阶段失败（`on_error(Keep)` 时流继续跑，错误记在 [`Stats::failures`]）。
#[derive(Debug)]
pub struct Failure {
    pub id: String,
    pub error: Error,
}

/// 一批跑完的汇总。
#[derive(Debug, Default)]
pub struct Stats {
    /// 流过管线的条数（不含被 `filter`/`dedup` 丢掉的）。
    pub items: usize,
    /// 进到终端的条数。
    pub kept: usize,
    /// `filter` / `dedup` 丢掉的条数。
    pub dropped: usize,
    /// 阶段里出错的条数（`failures` 只留前 [`MAX_FAILURES`] 条）。
    pub failed: usize,
    /// 期间发生的模型调用次数（成功+失败，含重试）。
    pub calls: i64,
    pub tokens_prompt: i64,
    pub tokens_completion: i64,
    pub elapsed: std::time::Duration,
    pub failures: Vec<Failure>,
}

/// `Stats.failures` 最多留几条（跑 10 万条时不能把错误全攒在内存里）。
pub const MAX_FAILURES: usize = 20;

/// 跑一条批时的**公共记账**：失败、进度、usage/hits 增量。
///
/// `collect` 与 `write_jsonl` 共用它 —— 后者是流式的（逐条写盘），不再“先攒齐再写”。
struct Tally {
    pie: Pie,
    /// 批在跑的这段时间里，**孩子的 chat 逐行进度一律静默**（`log::suspend_progress`）：
    /// 同一个 stderr 只有一个活行槽，孩子的「Thought for Xs」会把批的进度条踩掉、
    /// 重定向时更是每秒几百行噪声。聚合信息已经在进度条 / `Stats` 里了。
    /// 拿不到进度条（非 tty）时同样静默 —— 日志里只留每条自己的收尾行。
    _suspend: Option<crate::log::Suspend>,
    u0: UsageTracker,
    started: std::time::Instant,
    dropped: Arc<AtomicUsize>,
    total: Option<u64>,
    sink: Option<Arc<dyn Progress>>,
    kept: u64,
    failed: u64,
    failures: Vec<Failure>,
}

impl Tally {
    fn new(
        pie: &Pie,
        dropped: Arc<AtomicUsize>,
        total: Option<u64>,
        sink: Option<Arc<dyn Progress>>,
    ) -> Self {
        let tally = Self {
            pie: pie.clone(),
            _suspend: Some(crate::log::suspend_progress()),
            u0: pie.usage(),
            started: std::time::Instant::now(),
            dropped,
            total,
            sink,
            kept: 0,
            failed: 0,
            failures: Vec::new(),
        };
        // **先画一帧**再开跑：不然「一条都没跑完」的那几十秒里屏幕上是空的，看着像卡死
        // （大 unit × 高并发时第一条可能要好几分钟）。有 `total` 就是 `0/N 0%`，没有就 `0 条`。
        tally.report();
        tally
    }

    /// 记一条失败（`Keep` 时流会继续，`FailFast` 已在流层截住）。
    fn fail(&mut self, failure: Failure) {
        self.failed += 1;
        if self.failures.len() < MAX_FAILURES {
            self.failures.push(failure);
        }
    }

    /// 报一次进度（每处理完一条一次）。
    fn report(&self) {
        let Some(sink) = &self.sink else {
            return;
        };
        let gone = self.dropped.load(Ordering::Relaxed) as u64;
        sink.update(&ProgressState {
            // 被 filter/dedup 丢掉的也算「处理过」，否则一半被过滤的批永远停在 50%
            done: self.kept + self.failed + gone,
            kept: self.kept,
            dropped: gone,
            failed: self.failed,
            total: self.total,
            elapsed: self.started.elapsed(),
        });
    }

    /// 收尾：补上增量指标 + 关进度条，产出一份 [`Stats`]。
    fn finish(mut self, kept: usize) -> Stats {
        let u1 = self.pie.usage();
        let dropped = self.dropped.load(Ordering::Relaxed);
        let elapsed = self.started.elapsed();
        if let Some(sink) = &self.sink {
            sink.finish(&ProgressState {
                done: (kept as u64) + self.failed + dropped as u64,
                kept: kept as u64,
                dropped: dropped as u64,
                failed: self.failed,
                total: self.total,
                elapsed,
            });
        }
        Stats {
            items: kept + self.failed as usize,
            kept,
            dropped,
            failed: self.failed as usize,
            calls: u1.calls - self.u0.calls,
            tokens_prompt: delta(self.u0.prompt_tokens, u1.prompt_tokens),
            tokens_completion: delta(self.u0.completion_tokens, u1.completion_tokens),
            elapsed,
            failures: std::mem::take(&mut self.failures),
        }
    }
}

/// 一批消息 → 进度行上的标签（取最后一条 user 的正文首行）。
fn messages_label(messages: &[Message]) -> String {
    messages
        .iter()
        .rev()
        .find(|m| m.role == "user")
        .map(Message::content_text)
        .unwrap_or_else(|| {
            messages
                .first()
                .map(Message::content_text)
                .unwrap_or_default()
        })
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
pub(crate) fn tree_root(mut dir: &std::path::Path) -> &std::path::Path {
    while dir
        .parent()
        .and_then(|p| p.file_name())
        .map(|n| n == "children")
        == Some(true)
    {
        let Some(parent) = dir.parent() else { break };
        let Some(root) = parent.parent() else { break };
        dir = root;
    }
    dir
}

/// 跑**一个回合**（含进度行与工具事件的状态区），返回 `(答复, 调用次数, 本轮新增的消息)`。
///
/// `Chat` 的两种步骤（`Send` / `Next`）共用它 —— 回合内的循环在 `Session::aturn_messages`。
#[allow(clippy::too_many_arguments)]
async fn run_one(
    inner: &Inner,
    session: &mut Session,
    messages: Vec<Message>,
    max_steps: Option<usize>,
    parallel_tools: Option<bool>,
    key: &str,
    label: &str,
) -> Result<(String, usize, Vec<Message>)> {
    let len_before = session.messages.len();
    let state = Arc::new(Mutex::new(StepState::default()));
    state.lock().unwrap_or_else(|e| e.into_inner()).think();
    let first = state
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .render(label);
    let live = crate::log::Live::start(key, first);
    let started = std::time::Instant::now();
    // 思考秒数得自己刷：indicatif 只给"整轮计时"，而这一行只报"思考了多久"。
    let ticker = {
        let (st, l, lbl) = (state.clone(), live.clone(), label.to_string());
        Ticker(tokio::spawn(async move {
            let mut every = tokio::time::interval(THOUGHT_TICK);
            loop {
                every.tick().await;
                let text = {
                    let st = st.lock().unwrap_or_else(|e| e.into_inner());
                    if st.thinking.is_none() {
                        continue;
                    }
                    st.render(&lbl)
                };
                l.set(text);
            }
        }))
    };
    // 工具事件 → 状态区（订阅 drop 即退订，所以按轮建、跑完就撤）
    let subs = {
        let (st, l, lbl) = (state.clone(), live.clone(), label.to_string());
        let call = session.on("tool_call", move |ev| {
            if let crate::event::Event::Turn(crate::event::TurnEvent::ToolCall {
                name,
                arguments,
            }) = ev
            {
                let text = {
                    let mut st = st.lock().unwrap_or_else(|e| e.into_inner());
                    st.settle();
                    st.tail = format!(
                        "• {name}({})",
                        preview(&crate::tools::tool_summary(arguments), STATUS_PREVIEW)
                    );
                    st.render(&lbl)
                };
                l.set(text);
            }
            Ok(())
        });
        let (st, l, lbl) = (state.clone(), live.clone(), label.to_string());
        let done = session.on("tool_result", move |ev| {
            if let crate::event::Event::Turn(crate::event::TurnEvent::ToolResult {
                name,
                arguments,
                status,
                ..
            }) = ev
            {
                let text = {
                    let mut st = st.lock().unwrap_or_else(|e| e.into_inner());
                    st.settle();
                    st.tail = format!(
                        "{} {name}({})",
                        match status {
                            crate::tools::Status::Success => "✓",
                            crate::tools::Status::Cancelled => "⏹",
                            crate::tools::Status::Timeout { .. } => "⏱",
                            crate::tools::Status::Failed => "✗",
                        },
                        preview(&crate::tools::tool_summary(arguments), STATUS_PREVIEW)
                    );
                    st.think();
                    st.render(&lbl)
                };
                l.set(text);
            }
            Ok(())
        });
        (call, done)
    };
    let turned = inner
        .turn(session, messages, max_steps, parallel_tools, None)
        .await;
    drop(subs);
    drop(ticker);
    let (text, used) = match turned {
        Ok(v) => v,
        Err(e) => {
            live.abandon();
            return Err(e);
        }
    };
    let turn_secs = started.elapsed().as_secs_f64();
    live.finish(format!("✓ {label} · {turn_secs:.1}s · {used} step(s)"));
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

/// 默认并发度（`:concurrency(n)` 可改）。
pub const DEFAULT_CONCURRENCY: usize = 4;

/// 扇出（[`Pie::spawn`]）的默认并发度：每条子任务是一次会话 + 可能多轮模型调用，
/// 比纯数据变换的那种批要等得久，所以默认比 [`DEFAULT_CONCURRENCY`] 高一点。
pub const SPAWN_CONCURRENCY: usize = 8;

/// 出错怎么办。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ErrorPolicy {
    /// 记进 `Stats.failures`，流继续（默认）。
    #[default]
    Keep,
    /// 第一条失败就停（省 token）；`collect::<Vec<_>>()` 会拿到**部分**结果，
    /// 要严格就用 `collect::<Result<Vec<_>, _>>()`。
    FailFast,
}

/// 进度快照：**只装数字**（某一刻的读数），不掺呈现。
///
/// 口径（重要）：
///   - `total` = **源里的条数**（`Vec`/数组/`take`/`skip` 都会把它调对；jsonl 流式读不知道 → `None`）；
///   - `done` = **已处理完的输入条数**（当前 `map` 是 1→1，所以它同时等于产出条数；将来加了扩增
///     阶段就要靠 `Sample.origin` 数输入，见 `Batch` 文档）；
///   - 被 `filter`/`dedup` 丢掉的**照样计入 `done`**（输入该跑的都跑完了），只是不进 `kept`。
///
/// 由 `Batch` 生成，作为 `&ProgressState` 交给 [`Progress`]（内建条 / 你的闭包）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProgressState {
    /// 已处理完的**输入**条数（含失败与被丢掉的）。
    pub done: u64,
    /// 成功进到终端的。
    pub kept: u64,
    /// `filter` / `dedup` 丢掉的。
    pub dropped: u64,
    /// 阶段里出错的。
    pub failed: u64,
    /// 总条数（源能预先给出时才有，比如 `Vec` / JSON 数组；jsonl 流式读是 `None`）。
    pub total: Option<u64>,
    pub elapsed: std::time::Duration,
}

/// 进度接收方：`Batch` 每处理完一条就喂一次 [`ProgressState`]（内建实现已按 100ms 节流）。
///
/// 两个来源：
///   - **闭包**（`Fn(&Progress)`）：想自己记日志 / 喂 UI / 发事件就用它；
///   - **内建渲染** [`ProgressBar::basic`]：stderr 上一行刷新的文本进度。
///
/// 只**串行**调用（`Batch` 的 drain 循环里），但可能来自不同 worker 线程 ⇒ 需要 `Send + Sync`。
///
/// ```
/// # async fn demo(pie: pie::Pie) -> Result<(), pie::Error> {
/// use pie::ProgressBar;
/// let out: Vec<usize> = pie
///     .batch(vec!["ab", "cde"])
///     .progress(ProgressBar::basic())                 // 内建
///     // .progress(|p| eprintln!("{}/{:?}", p.done, p.total))   // 或自己接
///     .map(|_, it| pie::ok(it.data.len()))
///     .collect()
///     .await;
/// # Ok(()) }
/// ```
///
/// ⚠ 它在 pipeline 的异步任务里被调用，**别在里面做重活**（会拖慢整批）。
pub trait Progress: Send + Sync + 'static {
    fn update(&self, state: &ProgressState);

    /// 上层那行的状态文字（默认什么都不做）：内建进度条把它画在条**上面**一行。
    fn note(&self, _text: &str) {}

    /// 收尾（默认什么都不做）：内建进度条用它把最后一行定格 + 换行。
    fn finish(&self, _state: &ProgressState) {}
}

impl<F> Progress for F
where
    F: Fn(&ProgressState) + Send + Sync + 'static,
{
    fn update(&self, state: &ProgressState) {
        self(state);
    }
}

/// 内建进度条（[`Progress`] 的标准实现）。**默认关**（不调 [`Batch::progress`] 就什么都不画）。
///
/// ```
/// # async fn demo(pie: pie::Pie) -> Result<(), pie::Error> {
/// use pie::ProgressBar;
/// let out: Vec<String> = pie
///     .batch(vec!["a", "b"])
///     .progress(ProgressBar::basic())          // stderr 上一行刷新
///     .map(|_, it| pie::ok(it.data.to_uppercase()))
///     .collect()
///     .await;
/// # Ok(()) }
/// ```
///
/// 三条硬约束（不守就会被骂）：
///   1. **只写 stderr**（stdout 留给数据/管道）；
///   2. **stderr 不是 tty 时自动关**（CI、重定向日志里不会刷一堆 `\r`）；
///   3. **没有 `total` 时只报计数，不画假进度条**。
pub struct ProgressBar {
    /// `None` = 不画（非 tty / `off()`）
    #[cfg(feature = "progress")]
    inner: Option<Widget>,
    /// 没编 `progress` feature：`ProgressBar` 只剩一个空壳（`basic()` == `off()`）
    #[cfg(not(feature = "progress"))]
    _off: (),
}

/// 真正的两行：**上面一行状态**（`{msg}`，随 `note()` 刷新）+ **下面一行进度条**。
///
/// 为什么不是一条：一条里塞不下“当前在干什么 + 总进度”，而把状态打成一行行日志
/// 会把条顶歪（`log::info` 与 indicatif 抢同一行）。`MultiProgress` 正是为这个设计的。
#[cfg(feature = "progress")]
struct Widget {
    status: indicatif::ProgressBar,
    main: indicatif::ProgressBar,
    /// 已经画过第一帧了吗（**不要用 `is_hidden()` 判**：把 bar `add` 进 `MultiProgress`
    /// 之后，那个标志再也反映不出“第一次” —— 踩过，结果 spinner 不走针）。
    started: std::sync::atomic::AtomicBool,
}

/// 纯文本进度条的宽度（`[██████████░░░░░░░░░░]`）。
///
/// 终端上那条不用它：模板里写的是 `{wide_bar}`（撑满宽度，格数随终端）。
const BAR_WIDTH: usize = 20;

impl ProgressBar {
    /// 什么都不画（默认）。
    pub fn off() -> Self {
        #[cfg(feature = "progress")]
        {
            Self { inner: None }
        }
        #[cfg(not(feature = "progress"))]
        {
            Self { _off: () }
        }
    }

    /// stderr 上一行：有 `total` 画条 + 百分比 + ETA，没有就只报计数。
    ///
    /// 非 tty 时**自动退化成 [`ProgressBar::off`]**（自己判，不用调用方操心）。
    /// 内部就是 [`indicatif`]：节流、宽度、行尾收尾都交给它。
    pub fn basic() -> Self {
        #[cfg(not(feature = "progress"))]
        {
            Self::off()
        }
        #[cfg(feature = "progress")]
        {
            use std::io::IsTerminal;
            if !std::io::stderr().is_terminal() {
                return Self::off();
            }
            let mp =
                indicatif::MultiProgress::with_draw_target(indicatif::ProgressDrawTarget::stderr());
            // 上面那行：只有文字，没有条（`{msg}` 由 `note()` 刷新）
            let status = indicatif::ProgressBar::with_draw_target(
                Some(0),
                indicatif::ProgressDrawTarget::stderr(),
            );
            status.set_style(style("   {msg}"));
            status.set_draw_target(indicatif::ProgressDrawTarget::hidden());
            let status = mp.add(status);
            // 下面那行：真正的进度条（第一帧等真有进度才画）
            let main = indicatif::ProgressBar::with_draw_target(
                Some(0),
                indicatif::ProgressDrawTarget::stderr(),
            );
            main.set_style(template(true));
            main.set_draw_target(indicatif::ProgressDrawTarget::hidden());
            let main = mp.add(main);
            Self {
                inner: Some(Widget {
                    status,
                    main,
                    started: std::sync::atomic::AtomicBool::new(false),
                }),
            }
        }
    }

    /// 进度条**开着**吗（非 tty / `off()` → false）。odata 用它决定“打日志还是刷状态行”。
    pub fn is_on(&self) -> bool {
        #[cfg(feature = "progress")]
        {
            self.inner.is_some()
        }
        #[cfg(not(feature = "progress"))]
        {
            false
        }
    }

    /// 刷新**上面那行状态**（`{msg}`）；不画进度条，只换文字。
    ///
    /// 用来放“当前在干什么”（`by-extension__simple +2`）：它随时在变，打成日志会把条顶歪。
    pub fn note(&self, text: impl AsRef<str>) {
        #[cfg(feature = "progress")]
        if let Some(w) = &self.inner {
            let text = text.as_ref();
            w.status.set_message(text.to_string());
            // 让上面那行立刻重画（`MultiProgress` 会在下次绘制时带上它）
            w.status.tick();
        }
        #[cfg(not(feature = "progress"))]
        let _ = text;
    }

    /// 画一条**横向条**（就地刷新；`Batch` 的默认形态）。
    #[cfg(feature = "progress")]
    fn paint(&self, state: &ProgressState) {
        use std::sync::atomic::Ordering;
        let Some(w) = &self.inner else { return };
        let pb = &w.main;
        let first = !w.started.swap(true, Ordering::Relaxed);
        // 总数未知（流式源）→ 用不带长度的模板，别画假进度
        let with_total = matches!(state.total, Some(t) if t > 0);
        let len = if with_total {
            state.total.unwrap_or(0)
        } else {
            0
        };
        if first || pb.length() != Some(len) {
            pb.set_length(len);
            pb.set_style(template(with_total));
        }
        pb.set_message(summary(state));
        pb.set_position(state.done as u64);
        // 第一帧才开走针（`enable_steady_tick` 会立即画一帧；之后由它每 120ms 刷新）
        if first {
            pb.enable_steady_tick(std::time::Duration::from_millis(120));
        }
    }
}

/// 行尾那截统计：只露非零项（`✓ 12 · ✗ 1`），别让 `✗ 0 · ⊘ 0` 白占位置。
fn summary(state: &ProgressState) -> String {
    let mut parts = vec![format!("✓ {}", state.kept)];
    if state.failed > 0 {
        parts.push(format!("✗ {}", state.failed));
    }
    if state.dropped > 0 {
        parts.push(format!("⊘ {}", state.dropped));
    }
    parts.join(" · ")
}

/// 进度条模板（单独拿出来是为了能在测试里 validate 一下：写错了 indicatif 会静默退化）。
///
/// 条用 `{wide_bar}` 撑满剩余宽度；**颜色一律用默认**（不指定 `.cyan` / `.green`）。
/// 「粗细」不在这里定 —— 那是 [`PROGRESS_CHARS`] 的事（`{wide_bar}` 只管长度）。
/// **只报进度与计数，不报时间** —— `{elapsed}` / `剩 {eta}` 对“跑了多久”没多少指导意义
/// （速率差异太大），一排数字反而把进度本身淡了。
#[cfg(feature = "progress")]
fn tpl(with_total: bool) -> String {
    if with_total {
        "{spinner} [{wide_bar}] {pos}/{len} {percent:>3}% · {msg}".to_string()
    } else {
        "{spinner} {pos} 条 · {msg}".to_string()
    }
}

/// 条的**字形**（填充 / 当前 / 未填充）—— 「粗细」只由它决定（终端里每条只有一格高）。
///
/// 用**细线**：填充 `━`（重线）、空 `─`（细线）。去掉颜色之后两者仍一眼分得清，
/// 而且比实心块 `█▓░` 轻得多。
#[cfg(feature = "progress")]
const PROGRESS_CHARS: &str = "━━─";

/// 收尾模板：spinner 换成 `✓`（不换的话最后一行会留个走针字符，看着像没跑完）。
#[cfg(feature = "progress")]
fn done_tpl(with_total: bool) -> String {
    if with_total {
        "✓ [{wide_bar}] {pos}/{len} {percent:>3}% · {msg}".to_string()
    } else {
        "✓ {pos} 条 · {msg}".to_string()
    }
}

/// 走针字符（最后一格是空格：停下时不显眼）。
#[cfg(feature = "progress")]
const TICKS: &str = "⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏ ";

/// 两种模板：有总数就画条 + ETA，没有就只报计数。
#[cfg(feature = "progress")]
fn template(with_total: bool) -> indicatif::ProgressStyle {
    style(&tpl(with_total))
}

/// 收尾样式（`✓` + 同样的细线）。
#[cfg(feature = "progress")]
fn done_style(with_total: bool) -> indicatif::ProgressStyle {
    style(&done_tpl(with_total))
}

#[cfg(feature = "progress")]
fn style(tpl: &str) -> indicatif::ProgressStyle {
    match indicatif::ProgressStyle::with_template(tpl) {
        Ok(style) => style.progress_chars(PROGRESS_CHARS).tick_chars(TICKS),
        // 模板写错了也别让进度条把跑批带崩：退化成默认样式
        Err(_) => indicatif::ProgressStyle::default_bar(),
    }
}

#[cfg(all(test, feature = "progress"))]
mod progress_tpl_tests {
    /// 模板写错 → `with_template` 返回 `Err` → `template()` 会**静默**退化成默认样式（条就没了）。
    #[test]
    fn templates_are_valid() {
        // `{wide_bar}`（撑满宽度）+ 默认色（不写 `:.cyan` / `:.green` 这类着色指令）
        for tpl in [super::tpl(true), super::done_tpl(true)] {
            assert!(tpl.contains("{wide_bar}"), "要撑满宽度：{tpl}");
            assert!(
                !tpl.contains(":.cyan") && !tpl.contains(":.green"),
                "别指定颜色：{tpl}"
            );
        }
        // 「粗细」靠字形：细线（填充 `━` / 空 `─`），不是实心块
        assert_eq!(super::PROGRESS_CHARS, "━━─");
        for with_total in [true, false] {
            for tpl in [super::tpl(with_total), super::done_tpl(with_total)] {
                assert!(
                    indicatif::ProgressStyle::with_template(&tpl).is_ok(),
                    "模板非法：{tpl}"
                );
            }
        }
    }
}

impl Progress for std::sync::Arc<dyn Progress> {
    fn update(&self, state: &ProgressState) {
        (**self).update(state)
    }
    fn note(&self, text: &str) {
        (**self).note(text)
    }
    fn finish(&self, state: &ProgressState) {
        (**self).finish(state)
    }
}

impl Progress for ProgressBar {
    fn note(&self, text: &str) {
        ProgressBar::note(self, text);
    }

    fn update(&self, state: &ProgressState) {
        #[cfg(feature = "progress")]
        self.paint(state);
        #[cfg(not(feature = "progress"))]
        let _ = state;
    }

    /// 收尾：把最后一行**定格**（换成 `✓` 样式、换行、不再刷新）。
    ///
    /// 每个阶段留一条 `✓ [━━━] n/m 100%` 是**记录**（一次 `odata flow` 三个阶段 → 三条），
    /// 只要没有别人来抢那一行就不会多出残条。真会多出来的那种情况（孩子的 chat 收尾行把条
    /// 顶歪）已经在 `log.rs` 里堵掉：**扇出期间 chat 一个字都不写**。
    fn finish(&self, state: &ProgressState) {
        #[cfg(feature = "progress")]
        {
            let Some(w) = &self.inner else { return };
            self.paint(state);
            // 换收尾样式（`✓` + 同样的细线）再定格，并把上面那行状态清掉（只留结论）
            w.main
                .set_style(done_style(state.total.is_some_and(|t| t > 0)));
            w.main.finish();
            w.status.finish_and_clear();
            // indicatif 收尾时把光标留在行尾（指望下一次写入自己换行）→ 自己补一个，
            // 把这条定格住（下一条日志/下一个阶段的条从下一行开始）。
            eprintln!();
        }
        #[cfg(not(feature = "progress"))]
        let _ = state;
    }
}

impl ProgressState {
    /// 一行的文本形态（**纯函数**，便于测：不碰终端）。
    ///
    /// 有 `total`：`[████░░░░] 1234/10000  12% · 剩 59s · ✓ 1200 · ✗ 4 · ⊘ 30 · 8s`
    /// 没 `total`：`1234 条 · ✓ 1200 · ✗ 4 · 8s`
    pub fn line(&self) -> String {
        render_bar(self)
    }

    /// 完成比例（`total` 未知时 `None`）。
    pub fn fraction(&self) -> Option<f64> {
        match self.total {
            Some(t) if t > 0 => Some((self.done as f64 / t as f64).clamp(0.0, 1.0)),
            _ => None,
        }
    }
}

/// 一行进度（纯函数，便于测：不碰终端）。
fn render_bar(p: &ProgressState) -> String {
    let mut s = String::new();
    match p.total {
        Some(total) if total > 0 => {
            let frac = (p.done as f64 / total as f64).clamp(0.0, 1.0);
            let filled = (frac * BAR_WIDTH as f64).round() as usize;
            s.push('[');
            s.push_str(&"█".repeat(filled.min(BAR_WIDTH)));
            s.push_str(&"░".repeat(BAR_WIDTH - filled.min(BAR_WIDTH)));
            s.push_str(&format!(
                "] {}/{}  {:>3}%",
                p.done,
                total,
                (frac * 100.0).round() as u64
            ));
            if p.done > 0 && p.done < total {
                let per = p.elapsed.as_secs_f64() / p.done as f64;
                let eta = per * (total - p.done) as f64;
                s.push_str(&format!(" · 剩 {}", fmt_dur(eta)));
            }
        }
        _ => s.push_str(&format!("{} 条", p.done)),
    }
    s.push_str(&format!(
        " · {} · {}",
        summary(p),
        fmt_dur(p.elapsed.as_secs_f64())
    ));
    s
}

/// 进度行里预览多长（字符数，超了截断加 `…`）。
///
/// 这行还要放状态（`Thought for 3.4s` / `• read(seeds.jsonl)`），80 列终端下
/// 标签占 24 字刚好：再长就会被终端折行、把“一行刷新”的样子毁掉。
const PROGRESS_PREVIEW: usize = 24;

/// 状态区里工具参数摘要的长度：`tool_summary` 最长 240 字（TUI 那边够用），
/// 但这一行还得放下提示词，所以自己再截一刀（超了会被终端折行、把“一行刷新”毁掉）。
const STATUS_PREVIEW: usize = 40;

/// 思考计时的刷屏节奏（只用于“Thought for Xs”那个数字）。
const THOUGHT_TICK: std::time::Duration = std::time::Duration::from_millis(150);

/// 一轮内画在 chat 那行上的状态：就两件事 —— 在想多久 / 最近一次工具。
///
/// 措辞对齐 TUI（lean 模式）：思考是 `Thought for 3.4s`，工具是 `{mark} name(args)`
/// （`•` 在跑 / `✓` `✗` `⏹` `⏱` 是结局）。不报“这一轮跑了多久”——
/// 那是轮末那一行的事。
#[derive(Default)]
struct StepState {
    /// 正在思考的起点（`None` = 当前不在思考，而是在跑工具）
    thinking: Option<std::time::Instant>,
    /// **上一个 step** 的思考时长（那一次模型往返想了多久）——
    /// 不是整轮的累计：一轮里有多个 step（工具调用前后各一次），把它们相加只会得到
    /// 一个和任一次都不一样的大数字。
    thought: std::time::Duration,
    /// 最近一次工具：`• read(seeds.jsonl)` / `✓ read(seeds.jsonl)`
    tail: String,
}

impl StepState {
    /// 开始一段思考（送请求 / 工具返回后模型又要想一想）
    fn think(&mut self) {
        self.thinking = Some(std::time::Instant::now());
    }

    /// 结算这一步的思考（**只记这一步**，不往上一轮里累加）
    fn settle(&mut self) {
        if let Some(at) = self.thinking.take() {
            self.thought = at.elapsed();
        }
    }

    /// 当前这一步的思考时长：还在想就是“到现在为止”，想完了就是那一段
    fn thought_now(&self) -> std::time::Duration {
        match self.thinking {
            Some(at) => at.elapsed(),
            None => self.thought,
        }
    }

    fn render(&self, label: &str) -> String {
        format!("{label} {}", self.status_text())
    }

    fn status_text(&self) -> String {
        if self.thinking.is_some() {
            return format!("• Thought for {:.1}s", self.thought_now().as_secs_f64());
        }
        if self.tail.is_empty() {
            return format!("• Thought for {:.1}s", self.thought_now().as_secs_f64());
        }
        self.tail.clone()
    }
}

/// 一轮结束就停的刷屏任务（`Drop` 即 abort：错误路径、取消也不会把它漏下）。
struct Ticker(tokio::task::JoinHandle<()>);

impl Drop for Ticker {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// 一段文字 → 一行预览（控制字符/空白压成一个空格）——进度行不能自己撑成多行。
fn preview(text: &str, max: usize) -> String {
    let flat = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if flat.chars().count() <= max {
        return flat;
    }
    let cut: String = flat.chars().take(max.saturating_sub(1)).collect();
    format!("{cut}…")
}

/// 秒数 → `8s` / `1m01s` / `1h02m`。
fn fmt_dur(secs: f64) -> String {
    let total = secs.max(0.0).round() as u64;
    match total {
        0..=59 => format!("{total}s"),
        60..=3599 => format!("{}m{:02}s", total / 60, total % 60),
        _ => format!("{}h{:02}m", total / 3600, total % 3600 / 60),
    }
}

/// `collect::<B>()` 能收成什么。
///
/// 严格性由**目标类型**表达（每个 impl 都要 `Stats` 才能建，见各条文档）：
///   - `Vec<T>` / `Collected<T>`：宽松——失败的样本不进来（`stats.failed` 记着）；
///   - `Result<Vec<T>, Error>` / `Result<Collected<T>, Error>`：严格——有一条失败就 `Err`。
pub trait FromBatch<T>: Sized {
    fn from_batch(items: Vec<Sample<T>>, stats: Stats) -> Self;
}

/// `collect::<Collected<_>>()` 的形状：数据 + 汇总 + 每条的 `meta`。
#[derive(Debug)]
pub struct Collected<T> {
    pub items: Vec<Sample<T>>,
    pub stats: Stats,
}

impl<T> FromBatch<T> for Vec<T> {
    /// 只要数据；失败的样本被跳过（要知道失败了几条就看 `Collected`）。
    fn from_batch(items: Vec<Sample<T>>, _stats: Stats) -> Self {
        items.into_iter().map(|i| i.data).collect()
    }
}

impl<T> FromBatch<T> for Collected<T> {
    fn from_batch(items: Vec<Sample<T>>, stats: Stats) -> Self {
        Self { items, stats }
    }
}

impl<T> FromBatch<T> for std::result::Result<Vec<T>, Error> {
    /// 严格：有一条失败就 `Err`（错误是第一条）。
    fn from_batch(items: Vec<Sample<T>>, mut stats: Stats) -> Self {
        match into_first_error(&mut stats) {
            Some(e) => Err(e),
            None => Ok(items.into_iter().map(|i| i.data).collect()),
        }
    }
}

impl<T> FromBatch<T> for std::result::Result<Collected<T>, Error> {
    fn from_batch(items: Vec<Sample<T>>, mut stats: Stats) -> Self {
        match into_first_error(&mut stats) {
            Some(e) => Err(e),
            None => Ok(Collected { items, stats }),
        }
    }
}

/// `stats.failed > 0` 就取出第一条错误（`Stats` 被消耗，所以 `Error` 不必 `Clone`）。
fn into_first_error(stats: &mut Stats) -> Option<Error> {
    if stats.failed == 0 {
        return None;
    }
    stats.failures.drain(..).next().map(|f| f.error)
}

// ---------------------------------------------------------------- 源

/// 管线内部的形状：要么一条样本，要么一条失败。
///
/// 公开是因为它是 [`Source`] / [`Batch`] 签名的一部分，但**不要**在自己的代码里依赖它。
pub type Step<T> = std::result::Result<Sample<T>, Failure>;

/// 一条样本流（惰性、单次消费）。
pub type SampleStream<T> = Pin<Box<dyn Stream<Item = Step<T>> + Send>>;

/// 能当 `Pie::batch` 源的东西。
///
/// 实现：`Vec<T>` / 数组、任意迭代器、`&str` / `String` / `&Path` / `PathBuf`（当**路径**，
/// 按内容自动判别 jsonl 还是 JSON 数组）、以及带选项的 [`Json`]。
pub trait Source<T> {
    fn into_stream(self) -> SampleStream<T>;

    /// 能预先知道的总条数（`Vec` / 数组有；`jsonl` 流式读没有）。只用于进度显示。
    fn total(&self) -> Option<u64> {
        None
    }
}

/// 内存里的集合（id 用序号 `#0` / `#1`…）。
fn memory_stream<T: Send + 'static>(
    it: impl Iterator<Item = T> + Send + 'static,
) -> SampleStream<T> {
    Box::pin(stream::iter(
        it.enumerate()
            .map(|(n, v)| Ok(Sample::new(format!("#{n}"), v))),
    ))
}

impl<T: Send + 'static> Source<T> for Vec<T> {
    fn into_stream(self) -> SampleStream<T> {
        memory_stream(self.into_iter())
    }

    fn total(&self) -> Option<u64> {
        Some(self.len() as u64)
    }
}

impl<T: Send + 'static, const N: usize> Source<T> for [T; N] {
    fn into_stream(self) -> SampleStream<T> {
        memory_stream(self.into_iter())
    }

    fn total(&self) -> Option<u64> {
        Some(N as u64)
    }
}

impl<T: Send + 'static> Source<T> for std::vec::IntoIter<T> {
    fn into_stream(self) -> SampleStream<T> {
        memory_stream(self)
    }

    fn total(&self) -> Option<u64> {
        Some(self.len() as u64)
    }
}

impl<T: DeserializeOwned + Send + 'static> Source<T> for &str {
    fn into_stream(self) -> SampleStream<T> {
        Json::file(self).into_stream()
    }
}

impl<T: DeserializeOwned + Send + 'static> Source<T> for String {
    fn into_stream(self) -> SampleStream<T> {
        Json::file(self).into_stream()
    }
}

impl<T: DeserializeOwned + Send + 'static> Source<T> for &Path {
    fn into_stream(self) -> SampleStream<T> {
        Json::file(self).into_stream()
    }
}

impl<T: DeserializeOwned + Send + 'static> Source<T> for PathBuf {
    fn into_stream(self) -> SampleStream<T> {
        Json::file(self).into_stream()
    }
}

/// 任意迭代器当源：`pie::iter(1..=3)`。
///
/// `Vec` / 数组已直接支持；其它迭代器要包一层，因为裸的 `impl IntoIterator` 会和
/// `&str` / `String`（它们也是 `IntoIterator`）的 `Source` 实现撞 coherence。
pub struct Iter<I>(I);

/// 把任意迭代器包成 `Source`（id 用序号 `#0` / `#1`…，总数未知 → 进度只报计数）。
pub fn iter<T, I>(items: I) -> Iter<I>
where
    I: Iterator<Item = T> + Send + 'static,
    T: Send + 'static,
{
    Iter(items)
}

impl<T, I> Source<T> for Iter<I>
where
    I: Iterator<Item = T> + Send + 'static,
    T: Send + 'static,
{
    fn into_stream(self) -> SampleStream<T> {
        memory_stream(self.0)
    }
}

/// `Json` 源的选项（`Json::file(..)` 之后再链式设）。
#[derive(Debug, Clone, Default)]
pub struct LoadOptions {
    /// 源里某一条**读不出来**（坏行 / 坏记录）时怎么办，与阶段失败用同一套策略词：
    ///
    /// - [`ErrorPolicy::Keep`]（默认）：静默跳过 —— 一条脏行不该毁掉 10 小时的跑批；
    /// - [`ErrorPolicy::FailFast`]：第一条就报错（数据必须干净的场合）。
    ///
    /// （不叫 `bad_line` 是因为源不一定是“行”：JSON 数组里的一个元素也算一条记录。
    /// 跳过的记录**不进流也不计数** —— 想确认数据干净就开 `FailFast`。）
    pub on_error: ErrorPolicy,
    /// 用哪个 JSON 字段当 `Sample.id`（默认 = 该行原文的短哈希）。
    pub id_field: Option<String>,
    /// 跳过前 n 行（带表头/BOM 的文件）。
    pub skip_lines: usize,
    /// `Some(true)` = 强制按 JSON 数组读；`Some(false)` = 强制 jsonl；`None` = 看首字符自动判。
    pub array: Option<bool>,
}

/// **JSON 源**：一个路径 / reader / stdin，按内容自动判别「jsonl」还是「JSON 数组」。
///
/// ```
/// # use pie::Json;
/// let a = Json::file("data.jsonl");
/// let b = Json::file("data.json").array().id_field("id").skip_lines(1);
/// ```
///
/// 判别只看**首个非空白字节**：`[` → 数组（整份读进内存后逐条吐），否则按 jsonl 逐行流式。
/// 读不出来的记录怎么办见 [`ErrorPolicy`]（[`Json::on_error`]）；扩展名不参与判别
/// （`.json` 里装 jsonl 也能读）。
pub struct Json {
    path: Option<PathBuf>,
    reader: Option<Box<dyn AsyncRead + Send + Unpin>>,
    opts: LoadOptions,
}

impl Json {
    /// 一个文件路径（格式自动判别）。
    pub fn file(p: impl Into<PathBuf>) -> Self {
        Self {
            path: Some(p.into()),
            reader: None,
            opts: LoadOptions::default(),
        }
    }

    /// 任意 reader（`tokio::fs::File` / 解压流…），格式自动判别。
    pub fn reader(r: impl AsyncRead + Send + Unpin + 'static) -> Self {
        Self {
            path: None,
            reader: Some(Box::new(r)),
            opts: LoadOptions::default(),
        }
    }

    /// 标准输入（管道里喂数据）。
    pub fn stdin() -> Self {
        Self::reader(tokio::io::stdin())
    }

    /// 强制按 jsonl（一行一条）读——流式，不整份进内存。
    pub fn jsonl(mut self) -> Self {
        self.opts.array = Some(false);
        self
    }

    /// 强制按 JSON 数组读（整份进内存后逐条吐）。
    pub fn array(mut self) -> Self {
        self.opts.array = Some(true);
        self
    }

    /// 读不出来的记录怎么办（= [`LoadOptions::on_error`]）：`Keep` 跳过、`FailFast` 直接报错。
    ///
    /// 对“行”和“JSON 数组里的一条”是同一个意思 —— 它们都只是源里的一条记录。
    pub fn on_error(mut self, p: ErrorPolicy) -> Self {
        self.opts.on_error = p;
        self
    }

    /// 用这个 JSON 字段当 `Sample.id`（`resume`/去重要稳定 id 时用）。
    pub fn id_field(mut self, name: &str) -> Self {
        self.opts.id_field = Some(name.to_string());
        self
    }

    /// 跳过前 n 行（带表头/BOM 的文件）。
    pub fn skip_lines(mut self, n: usize) -> Self {
        self.opts.skip_lines = n;
        self
    }
}

impl<T: DeserializeOwned + Send + 'static> Source<T> for Json {
    fn into_stream(self) -> SampleStream<T> {
        let src = JsonSource {
            json: self,
            kind: Kind::Unopened,
            line_no: 0,
            source: String::new(),
        };
        Box::pin(stream::unfold(src, |mut st| async move {
            let step = st.next_step().await?;
            Some((step, st))
        }))
    }
}

enum Kind<T> {
    Unopened,
    /// jsonl：逐行读（流式）
    Lines(BufReader<Box<dyn AsyncRead + Send + Unpin>>),
    /// 数组：整份读进内存后逐条吐
    Items(std::vec::IntoIter<Sample<T>>),
    Done,
}

struct JsonSource<T> {
    json: Json,
    kind: Kind<T>,
    line_no: usize,
    source: String,
}

impl<T: DeserializeOwned + Send + 'static> JsonSource<T> {
    /// 打开（一次）：判别数组还是 jsonl。
    async fn open(&mut self) -> Result<()> {
        let reader: Box<dyn AsyncRead + Send + Unpin> = match self.json.reader.take() {
            Some(r) => r,
            None => {
                let path = self
                    .json
                    .path
                    .clone()
                    .ok_or_else(|| Error::Args("Json 源既没有路径也没有 reader".into()))?;
                self.source = path.display().to_string();
                Box::new(tokio::fs::File::open(&path).await?)
            }
        };
        let mut rd = BufReader::new(reader);
        let array = match self.json.opts.array {
            Some(a) => a,
            None => {
                let head = rd.fill_buf().await?;
                head.iter()
                    .copied()
                    .find(|b| !b.is_ascii_whitespace())
                    .is_some_and(|b| b == b'[')
            }
        };
        if array {
            let mut buf = String::new();
            rd.read_to_string(&mut buf).await?;
            let source = self.source.clone();
            let field = self.json.opts.id_field.clone();
            let items: Vec<Sample<T>> = match field {
                Some(field) => {
                    let vs: Vec<Value> = serde_json::from_str(&buf)?;
                    let mut items = Vec::with_capacity(vs.len());
                    for (k, v) in vs.into_iter().enumerate() {
                        let id = v
                            .get(&field)
                            .and_then(Value::as_str)
                            .map(str::to_string)
                            .ok_or_else(|| {
                                Error::Args(format!(
                                    "{source} 数组第 {} 项没有字符串字段 {field:?}（`id_field` 指定用它的）",
                                    k + 1
                                ))
                            })?;
                        let data: T = serde_json::from_value(v)?;
                        items.push(Sample::new(id, data));
                    }
                    items
                }
                None => {
                    let vs: Vec<T> = serde_json::from_str(&buf)?;
                    vs.into_iter()
                        .enumerate()
                        .map(|(k, v)| Sample::new(format!("#{k}"), v))
                        .collect()
                }
            };
            self.kind = Kind::Items(items.into_iter());
        } else {
            self.kind = Kind::Lines(rd);
        }
        Ok(())
    }

    fn fail(&self, error: Error) -> Failure {
        let id = if self.line_no > 0 {
            format!("{}:{}", self.source, self.line_no)
        } else {
            self.source.clone()
        };
        Failure { id, error }
    }

    /// 解析一行 jsonl（解析错误原样返回，由调用方按 [`ErrorPolicy`] 决定跳过还是中止）。
    fn parse_line(&self, raw: &str) -> Result<Sample<T>> {
        let meta = Meta {
            source: Some(self.source.clone()),
            line: Some(self.line_no),
            ..Meta::default()
        };
        if let Some(field) = &self.json.opts.id_field {
            let v: Value = serde_json::from_str(raw)?;
            let id = v
                .get(field)
                .and_then(Value::as_str)
                .map(str::to_string)
                .ok_or_else(|| {
                    Error::Args(format!(
                        "{}:{} 没有字符串字段 {field:?}（`id_field` 指定用它的）",
                        self.source, self.line_no
                    ))
                })?;
            let data: T = serde_json::from_value(v)?;
            return Ok(Sample::with_meta(id, data, meta));
        }
        let data: T = serde_json::from_str(raw)?;
        Ok(Sample::with_meta(
            crate::config::hash_id(raw.as_bytes()),
            data,
            meta,
        ))
    }

    async fn next_step(&mut self) -> Option<Step<T>> {
        loop {
            if matches!(self.kind, Kind::Unopened) {
                if let Err(e) = self.open().await {
                    let failure = self.fail(e);
                    self.kind = Kind::Done;
                    return Some(Err(failure));
                }
                continue;
            }
            let step = match std::mem::replace(&mut self.kind, Kind::Done) {
                Kind::Items(mut it) => {
                    let out = it.next().map(Ok);
                    if out.is_some() {
                        self.kind = Kind::Items(it);
                    }
                    out
                }
                Kind::Lines(mut rd) => {
                    let mut buf = String::new();
                    match rd.read_line(&mut buf).await {
                        // EOF
                        Ok(0) => None,
                        Ok(_) => {
                            self.line_no += 1;
                            let raw = buf
                                .trim_end_matches(['\n', '\r'])
                                .trim_start_matches('\u{feff}');
                            if self.line_no <= self.json.opts.skip_lines || raw.trim().is_empty() {
                                self.kind = Kind::Lines(rd);
                                continue;
                            }
                            match self.parse_line(raw) {
                                Ok(item) => {
                                    self.kind = Kind::Lines(rd);
                                    Some(Ok(item))
                                }
                                Err(_e) if self.json.opts.on_error == ErrorPolicy::Keep => {
                                    self.kind = Kind::Lines(rd);
                                    continue;
                                }
                                Err(e) => Some(Err(self.fail(e))),
                            }
                        }
                        Err(e) => Some(Err(self.fail(Error::Io(e)))),
                    }
                }
                Kind::Unopened => unreachable!("上面已经处理"),
                Kind::Done => None,
            };
            if let Some(step) = step {
                return Some(step);
            }
            if matches!(self.kind, Kind::Done) {
                return None;
            }
        }
    }
}

// ---------------------------------------------------------------- 去重
//
// 实现都在 `crate::dedup`（Exact / Simhash / Minhash + Key + Tokenizer），这里只做转出口。

use crate::dedup::Deduper;

/// 纯变换的糖：把一个值包成「已完成、且成功」的 future。
///
/// 阶段闭包要求返回 `Future<Output = Result<_>>`；没有 `await` 的同步变换就用它，
/// 免得每次都写 `async move { Ok(..) }`：
///
/// ```
/// # async fn demo(pie: pie::Pie) -> Result<(), pie::Error> {
/// let out: Vec<usize> = pie
///     .batch(vec!["ab", "cde"])
///     .map(|_, it| pie::ok(it.data.len()))
///     .collect()
///     .await;
/// assert_eq!(out, [2, 3]);
/// # Ok(()) }
/// ```
pub fn ok<T>(value: T) -> std::future::Ready<Result<T>> {
    std::future::ready(Ok(value))
}

/// 一条批：把源里的样本流过若干阶段，最后由终端收走。
///
/// 三句话：
///   - **惰性**：`map` / `filter` / `dedup` 只登记阶段，一条都不跑；`collect` / `for_each` /
///     `write_jsonl` 才开跑，且只能跑一次（流是单次消费的）。
///   - **并发**：`:concurrency(n)` 是默认值（4），`sequential` / `concurrent(n, ..)` /
///     `unordered(n, ..)` 是单点覆盖；**纯同步闭包不占并发槽**（它就是一次函数调用）。
///   - **保序**：除 `unordered` 外，产出顺序 = 输入顺序（`dedup` 因此在保序流上确定）。
///
/// ```
/// # async fn demo(pie: pie::Pie) -> Result<(), pie::Error> {
/// let n: Vec<String> = pie
///     .batch(vec!["a", "b", "c"])
///     .map(|_cx, it| pie::ok(it.data.to_uppercase()))
///     .collect()
///     .await;
/// assert_eq!(n, ["A", "B", "C"]);
/// # Ok(()) }
/// ```
pub struct Batch<T> {
    pie: Pie,
    cfg: BatchCfg,
    /// 每条 item 的句柄怎么给（视图 / 受管子会话）+ 与会话有关的几条旋钮
    policy: Policy,
    /// `filter`/`dedup` 丢掉的条数（`Stats.dropped`）
    dropped: Arc<AtomicUsize>,
    /// 源能预先给出的总数（`None` = 不知道，进度只报计数）
    total: Option<u64>,
    /// 进度接收方（默认 `None` = 什么都不画）
    sink: Option<Arc<dyn Progress>>,
    /// 断点续跑：`write_jsonl` 里已经有的 id（`resume(..)` 时读出来的）
    resume_ids: Option<Arc<std::collections::HashSet<String>>>,
    /// 续跑的目标文件（只有它才用**追加**，其它路径照旧覆盖）
    resume_path: Option<PathBuf>,
    inner: SampleStream<T>,
}

/// 「每条 item 给什么句柄」——**批级策略**，不是类型参数。
///
/// 两种：
/// - `fork == false`（默认，[`Pie::batch`]）：每条一个**运行时视图**（[`Pie::detached`]）。
///   视图上 `chat(..)` 也能跑，但会话是临时的 —— 不落盘、无回执。
/// - `fork == true`（[`Pie::spawn`]）：每条一条**受管子会话**，**懒建**（第一次 `chat` 才真建），
///   落盘到 `<父会话>/children/<id>/`，跑完把 `session_dir/steps/usage/brief` 写回 `Sample`。
#[derive(Clone, Default)]
pub struct Policy {
    fork: bool,
    /// 经验包正文（`.brief`）：拼进 system prompt；有会话时还会落 `brief/<sha8>.md`
    brief: Option<String>,
    /// 这条批里每条 item 用的工具集（`.tools`）
    tools: Option<Registry>,
    /// 父历史快照（`.inherit()`）：所有 item 共享一份（开批时取一次）
    seed: Option<Arc<Vec<Message>>>,
    /// 每条 item 的步数上限（`.max_steps`）
    max_steps: Option<usize>,
    /// 会话型阶段的序号：同时用于子会话目录名（`children/<id>@<stage>`），
    /// 免得两个会话型 `map` 抢同一个目录。
    stage: u32,
}

impl Policy {
    /// 给这一条 item 造句柄（`fork` 时是**懒建**的子句柄）。
    ///
    /// 三档由这批的策略决定（这是“一条样本拿哪种 `Pie`”的**唯一判定点**）：
    ///
    /// - 不落盘 + 不继承 + 不带 brief → [`Pie::ephemeral`]（暂存视图，不建会话目录、零成本）；
    /// - 否则 → 懒建子会话（`children/<id>/` + 父历史快照 + brief）；
    /// - `tools` / `max_steps` 与有没有会话无关（临时视图也生效）。
    fn open(&self, root: &Pie, id: &str) -> Result<Pie> {
        // 会话型阶段会带序号（`children/<id>@<stage>`），免得两个会话型 `map` 抢同一个目录
        let key = if self.stage == 0 {
            id.to_string()
        } else {
            format!("{id}@{}", self.stage)
        };
        let seed = self.seed.clone();
        let mut child = if !self.fork && seed.is_none() && self.brief.is_none() {
            root.ephemeral()
        } else {
            root.lazy_child_with(seed, self.brief.clone(), &key, self.fork)?
        };
        if let Some(t) = self.tools.clone() {
            child = child.tools(t);
        }
        if let Some(n) = self.max_steps {
            child = child.max_steps(n);
        }
        Ok(child)
    }

    /// 跑完一条：填回执（`steps`/`usage` 不需要落点；`session_dir`/`brief` 才需要）。
    ///
    /// **一条会话都没建**（只调了 `llm`）→ 什么都不做：不建空会话、不落盘、不回执。
    /// 建过（chat 过，或者调用方读过 `history()`）→ 填回执；有落点就存盘。
    fn close<U>(&self, child: &Pie, sample: &mut Sample<U>) -> Result<()> {
        if !child.has_session() {
            return Ok(());
        }
        let usage = child.session_usage().unwrap_or_default();
        sample.steps = usage.calls.max(0) as usize;
        sample.usage = usage;
        if let Some(dir) = child.session_dir() {
            child.save()?;
            sample.session_dir = Some(dir);
            sample.brief = child
                .with_session(|s| s.log.header.brief.clone().map(|b| b.sha))
                .flatten();
        }
        Ok(())
    }

    /// 进下一个阶段（目录名带序号，两个会话型 `map` 不会抢同一个 `children/<id>`）。
    fn next_stage(&self) -> Self {
        Self {
            stage: self.stage + u32::from(self.fork),
            ..self.clone()
        }
    }
}

struct BatchCfg {
    concurrency: usize,
    on_error: ErrorPolicy,
}

/// 单点在飞数之外还要不要保序。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Order {
    Keep,
    Completed,
}

impl<T: Send + 'static> Batch<T> {
    // ---- 旋钮 ----

    /// 默认并发度（默认 [`DEFAULT_CONCURRENCY`]；`0` 当 1）。
    ///
    /// 只对「会 await 的阶段」生效；纯同步闭包内联执行，不占槽。
    pub fn concurrency(mut self, n: usize) -> Self {
        self.cfg.concurrency = n.max(1);
        self
    }

    /// 进度接收方（默认不显示）。
    ///
    /// 接 [`ProgressBar::basic()`]（内建 / stderr）或任意 `Fn(&Progress)`：
    /// ```ignore
    /// .progress(ProgressBar::basic())
    /// .progress(|p| eprintln!("{}/{:?} kept {}", p.done, p.total, p.kept))
    /// ```
    pub fn progress(mut self, sink: impl Progress) -> Self {
        self.sink = Some(Arc::new(sink));
        self
    }

    /// 出错怎么办（默认 [`ErrorPolicy::Keep`]）。
    ///
    /// 出错怎么办（默认 `Keep`）：`Keep` 记下来继续跑（失败的行不进结果），
    /// `FailFast` **终端遇到第一条失败就停**（严格目标类型再把它抬成 `Err`）。
    ///
    /// ⚠ 自己 `.next()` 消费裸流时策略**不生效** —— 流里本来就带着 `Result`，你自己决定停不停。
    pub fn on_error(mut self, p: ErrorPolicy) -> Self {
        self.cfg.on_error = p;
        self
    }

    // ---- 阶段 ----

    /// 逐条变换（按默认并发度、保序）。闭包返回 `Future<Output = Result<U>>`：
    /// 纯变换用 [`ok`]（`|_, it| ok(..)`），要 await 就写 `|cx, it| async move { .. }`。
    pub fn map<U, F, Fut>(self, f: F) -> Batch<U>
    where
        U: Send + 'static,
        F: Fn(Pie, Sample<T>) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<U>> + Send + 'static,
    {
        let n = self.cfg.concurrency;
        map_stage(self, n, Order::Keep, f)
    }

    /// 这一处**串行**（上一条的副作用影响下一条时用）。
    pub fn sequential<U, F, Fut>(self, f: F) -> Batch<U>
    where
        U: Send + 'static,
        F: Fn(Pie, Sample<T>) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<U>> + Send + 'static,
    {
        map_stage(self, 1, Order::Keep, f)
    }

    /// 这一处并发 `n`、**保序**（第 2 条先完成也会等第 1 条）。
    pub fn concurrent<U, F, Fut>(self, n: usize, f: F) -> Batch<U>
    where
        U: Send + 'static,
        F: Fn(Pie, Sample<T>) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<U>> + Send + 'static,
    {
        map_stage(self, n.max(1), Order::Keep, f)
    }

    /// 这一处并发 `n`、**完成序**（谁先好谁先走）。
    ///
    /// ⚠ 后面别接 `dedup`：去重结果会依赖完成顺序，跑两遍可能不一样。
    pub fn unordered<U, F, Fut>(self, n: usize, f: F) -> Batch<U>
    where
        U: Send + 'static,
        F: Fn(Pie, Sample<T>) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<U>> + Send + 'static,
    {
        map_stage(self, n.max(1), Order::Completed, f)
    }

    /// 过滤（按默认并发度、保序）。闭包拿 `Arc<Sample<T>>`（item 还要往下走，不能交出去），
    /// 返回 `true` 保留。
    ///
    /// ```
    /// # async fn demo(pie: pie::Pie) -> Result<(), pie::Error> {
    /// let out: Vec<&str> = pie.batch(vec!["a", "bb", "ccc"])
    ///     .filter(|_, it| pie::ok(it.data.len() > 1))
    ///     .collect().await;
    /// assert_eq!(out, ["bb", "ccc"]);
    /// # Ok(()) }
    /// ```
    pub fn filter<F, Fut>(self, f: F) -> Batch<T>
    where
        T: Clone + Send + Sync,
        F: Fn(Pie, Arc<Sample<T>>) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<bool>> + Send + 'static,
    {
        let n = self.cfg.concurrency;
        filter_stage(self, n, f)
    }

    /// **一对多**：一条输入产出一批输出（顺序保持，`id` / `meta` 继承给每条）。
    ///
    /// 扩增之后「产出条数」不再等于「输入条数」，所以**进度条的分母作废**（`total` 置 `None`，
    /// 退化成计数模式）。要分母就别扩增；要在扩增后仍按输入算进度，需要 `Sample.origin` 那条路，暂未做。
    ///
    /// ```
    /// # async fn demo(pie: pie::Pie) -> Result<(), pie::Error> {
    /// let out: Vec<String> = pie
    ///     .batch(vec!["a,b", "c"])
    ///     .flat_map(|_, it| {
    ///         let parts = it
    ///             .data
    ///             .split(',')
    ///             .map(|s| s.to_string())
    ///             .collect::<Vec<_>>();
    ///         pie::ok(parts)
    ///     })
    ///     .collect()
    ///     .await;
    /// assert_eq!(out, ["a", "b", "c"]);
    /// # Ok(()) }
    /// ```
    pub fn flat_map<U, F, Fut>(self, f: F) -> Batch<U>
    where
        U: Send + 'static,
        F: Fn(Pie, Sample<T>) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<Vec<U>>> + Send + 'static,
    {
        let n = self.cfg.concurrency;
        let Batch {
            pie,
            cfg,
            dropped,
            sink,
            resume_ids,
            resume_path,

            policy,
            inner,
            ..
        } = self;
        let make = Arc::new(f);
        let pie2 = pie.clone();
        let run = inner.map(move |step| {
            let make = Arc::clone(&make);
            let pie = pie2.clone();
            async move {
                let item = step?;
                let id = item.id.clone();
                let meta = item.meta.clone();
                // ⚠ 给 item 的 Pie 必须是**无会话的运行时视图**：`clone` 会共享会话槽，
                // 那样 8 条并发样本里的 `ctx.pie().chat(..)` 就会写进同一条对话。
                let view = pie.ephemeral();
                match make(view, item).await {
                    Ok(values) => Ok(values
                        .into_iter()
                        .map(|data| Sample::with_meta(id.clone(), data, meta.clone()))
                        .collect::<Vec<_>>()),
                    Err(e) => Err(Failure { id, error: e }),
                }
            }
        });
        type Produced<U> = std::result::Result<Vec<Sample<U>>, Failure>;
        let run: Pin<Box<dyn Stream<Item = Produced<U>> + Send>> = Box::pin(run.buffered(n.max(1)));
        let flat = run.flat_map(|step| {
            let items: Vec<std::result::Result<Sample<U>, Failure>> = match step {
                Ok(v) => v.into_iter().map(Ok).collect(),
                Err(e) => vec![Err(e)],
            };
            stream::iter(items)
        });
        Batch {
            pie,
            cfg,
            dropped,
            // 扩增之后输出条数不可知 → 分母作废
            total: None,
            sink,
            resume_ids,
            resume_path,

            policy,
            inner: Box::pin(flat),
        }
    }

    /// 去重（`ExactDeduper` / `SimhashDeduper` / `MinhashDeduper`，见 [`crate::dedup`]）。
    ///
    /// 去重器**有状态**（自己维护 seen-set / 指纹桶），只用于这一批；key 在 deduper 上
    /// （默认取 JSON 的 `text` 字段）。结果只在**保序**流上确定 => 别接在 `unordered` 后面。
    pub fn dedup<D>(self, mut d: D) -> Batch<T>
    where
        D: Deduper<T> + 'static,
    {
        let Batch {
            pie,
            cfg,
            dropped,
            total,
            sink,
            resume_ids,
            resume_path,

            policy,
            inner,
        } = self;
        let dropped2 = Arc::clone(&dropped);
        let out = inner.filter_map(move |step| {
            let step = match step {
                Err(e) => Some(Err(e)),
                Ok(item) => match d.accept(&item) {
                    Ok(true) => Some(Ok(item)),
                    Ok(false) => {
                        dropped2.fetch_add(1, Ordering::Relaxed);
                        None
                    }
                    Err(e) => Some(Err(Failure {
                        id: item.id.clone(),
                        error: e,
                    })),
                },
            };
            std::future::ready(step)
        });
        Batch {
            pie,
            cfg,
            dropped,
            total,
            sink,
            resume_ids,
            resume_path,

            policy,
            inner: Box::pin(out),
        }
    }

    /// 只取前 `n` 条（惰性 → 后面本来要跑 100 万条，现在只跑 n 条）。
    pub fn take(mut self, n: usize) -> Self {
        let inner = std::mem::replace(&mut self.inner, Box::pin(stream::empty()));
        self.inner = Box::pin(inner.take(n));
        // 进度条的分母跟着收窄，否则永远停在 n/total
        if let Some(total) = self.total.as_mut() {
            *total = (*total).min(n as u64);
        }
        self
    }

    /// 跳过前 `n` 条（在源那一侧跳，不跑阶段）。分母跟着减：被跳过的输入永远不会「处理完」。
    pub fn skip(mut self, n: usize) -> Self {
        let inner = std::mem::replace(&mut self.inner, Box::pin(stream::empty()));
        self.inner = Box::pin(inner.skip(n));
        if let Some(total) = self.total.as_mut() {
            *total = (*total).saturating_sub(n as u64);
        }
        self
    }

    /// **断点续跑**：把 `path` 里已经有的 `id` 全部跳过（不跑阶段、不调模型、不花钱）。
    ///
    /// - 文件格式就是 [`Batch::write_jsonl`] 写出来的那种（每行 `{"id":…,"data":…}`）；
    ///   文件不存在 = 空集（首次跑）。
    /// - 跳过的条数会从进度分母里减掉，所以进度条还能走满。
    /// - ⚠ 越早调越省：它给**当前这条流**加一个过滤阶段；紧跟 `Pie::batch(..)` 调 = 在源头就跳过。
    /// - 配合 `write_jsonl(同一个 path)` 时是**追加**（否则会覆盖掉已有结果）。
    ///
    /// ```ignore
    /// pie.batch("tasks.jsonl")?
    ///    .resume("out.jsonl")?          // 已完成的跳过
    ///    .agents(..).map(..)
    ///    .write_jsonl("out.jsonl")      // 追加
    ///    .await?;
    /// ```
    pub fn resume(mut self, path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let mut ids = std::collections::HashSet::new();
        if path.exists() {
            let text = std::fs::read_to_string(&path)?;
            for line in text.lines() {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                if let Ok(v) = serde_json::from_str::<Value>(line)
                    && let Some(id) = v.get("id").and_then(Value::as_str)
                {
                    ids.insert(id.to_string());
                }
            }
        }
        let skipped = ids.len() as u64;
        let ids = Arc::new(ids);
        let skip = Arc::clone(&ids);
        let inner = std::mem::replace(&mut self.inner, Box::pin(stream::empty()));
        self.inner = Box::pin(inner.filter(move |step: &Step<T>| {
            let keep = match step {
                Ok(item) => !skip.contains(&item.id),
                Err(_) => true,
            };
            std::future::ready(keep)
        }));
        if let Some(total) = self.total.as_mut() {
            *total = total.saturating_sub(skipped);
        }
        self.resume_ids = Some(ids);
        self.resume_path = Some(path);
        Ok(self)
    }

    // ---- 终端 ----

    /// 收走整批。目标类型决定严格性：
    ///
    /// ```ignore
    /// let v: Vec<Out>                        = b.collect().await;   // 宽松（失败的不进来）
    /// let v: Result<Vec<Out>, pie::Error>    = b.collect().await;   // 严格（有一条失败就 Err）
    /// let c: pie::Collected<Out>             = b.collect().await;   // 数据 + Stats + meta
    /// ```
    pub async fn collect<B: FromBatch<T>>(self) -> B {
        let (items, stats) = self.drain().await;
        B::from_batch(items, stats)
    }

    /// 收齐为 **`Vec<Sample<T>>`**（带 id/meta/回执的整行，不是只取 `data`）。
    ///
    /// 为什么单开一个：`collect::<B>()` 的 `B` 得由调用方标注，而扇出的时候你几乎总是要
    /// “每条一行的回执”（`session_dir` / `steps` / `usage`）——直接 `.collect_samples()` 就行。
    /// 失败策略不变：`Keep` 剔掉失败的行，`FailFast` 抬成 Err。
    pub async fn collect_samples(self) -> Result<Vec<Sample<T>>> {
        let on_error = self.cfg.on_error;
        if on_error == ErrorPolicy::FailFast {
            let got: std::result::Result<Collected<T>, Error> = self.collect().await;
            got.map(|c| c.items)
        } else {
            let got: Collected<T> = self.collect().await;
            Ok(got.items)
        }
    }

    /// 自己拉流时要 **`use futures_util::StreamExt`**，然后 `while let Some(step) = batch.next().await`。
    /// 这就是 Rust 的 `async for`（没有那门语法）。
    ///
    /// ```
    /// # async fn demo(p: pie::Pie) -> Result<(), pie::Error> {
    /// use futures_util::StreamExt;
    /// let mut jobs = p.batch(vec!["a", "bb"]).map(|_, s| pie::ok(s.data.len()));
    /// while let Some(step) = jobs.next().await {          // 逐条到、逐条丢（O(并发)）
    ///     if let Ok(sample) = step {
    ///         assert!(sample.data > 0);
    ///     }
    /// }
    /// # Ok(()) }
    /// ```
    ///
    /// 逐条消费（**不累加**：内存只跟并发度有关），返回汇总。回调出错立刻中止。
    pub async fn for_each<F, Fut>(self, f: F) -> Result<Stats>
    where
        F: Fn(Sample<T>) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<()>> + Send + 'static,
    {
        let (pie, dropped, total, sink, inner) = self.parts();
        let mut tally = Tally::new(&pie, dropped, total, sink);
        let mut stream = inner;
        while let Some(step) = stream.next().await {
            match step {
                Ok(item) => {
                    tally.kept += 1;
                    f(item).await?; // 逐条交给调用方，拿完就丢
                }
                Err(failure) => tally.fail(failure),
            }
            tally.report();
        }
        let kept = tally.kept as usize;
        Ok(tally.finish(kept))
    }

    /// 跑完只要汇总（= `for_each(|_| async { Ok(()) })`；Python 侧同名）。
    pub async fn run(self) -> Result<Stats> {
        self.for_each(|_| async { Ok(()) }).await
    }

    /// 落成 jsonl，每行 `{"id": …, "data": …}`，返回汇总。
    ///
    /// **边跑边写**（不是先攒齐再写）：内存只跟并发度有关，Ctrl-C 也不丢已写完的行。
    /// 带上 `id` 是为了**续跑**：`.resume(同一个路径)` 靠它跳过已完成的样本。
    /// 与 `.resume(path)` 用同一个路径时是**追加**，其它情况覆盖写。
    pub async fn write_jsonl(self, path: impl AsRef<Path>) -> Result<Stats>
    where
        T: Serialize,
    {
        let append = self.resume_path.as_deref() == Some(path.as_ref());
        let mut file = if append {
            tokio::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path.as_ref())
                .await?
        } else {
            tokio::fs::File::create(path.as_ref()).await?
        };
        let (pie, dropped, total, sink, inner) = self.parts();
        let mut tally = Tally::new(&pie, dropped, total, sink);
        let mut stream = inner;
        let mut kept = 0usize;
        while let Some(step) = stream.next().await {
            match step {
                Ok(item) => {
                    let mut obj = serde_json::Map::new();
                    obj.insert("id".into(), Value::String(item.id.clone()));
                    obj.insert("data".into(), serde_json::to_value(&item.data)?);
                    let line = serde_json::to_string(&Value::Object(obj))?;
                    file.write_all(line.as_bytes()).await?;
                    file.write_all(b"\n").await?;
                    // 每行 flush：崩了也留得下已完成的（`resume` 靠它）
                    file.flush().await?;
                    kept += 1;
                }
                Err(failure) => tally.fail(failure),
            }
            tally.report();
        }
        file.flush().await?;
        Ok(tally.finish(kept))
    }

    /// 把流跑干，顺便统计（`FailFast` 已经在流层截住，这里只管记账）。
    async fn drain(self) -> (Vec<Sample<T>>, Stats) {
        let (pie, dropped, total, sink, inner) = self.parts();
        let mut tally = Tally::new(&pie, dropped, total, sink);
        let mut items = Vec::new();
        let mut stream = inner;
        while let Some(step) = stream.next().await {
            match step {
                Ok(item) => {
                    tally.kept += 1;
                    items.push(item);
                }
                Err(failure) => tally.fail(failure),
            }
            tally.report();
        }
        let stats = tally.finish(items.len());
        (items, stats)
    }

    /// 拆出「跑流要用到的那几样」（终端用；`inner` 已按 `on_error` 包好）。
    #[allow(clippy::type_complexity)]
    fn parts(
        self,
    ) -> (
        Pie,
        Arc<AtomicUsize>,
        Option<u64>,
        Option<Arc<dyn Progress>>,
        SampleStream<T>,
    ) {
        let Batch {
            pie,
            cfg,
            policy: _,
            dropped,
            total,
            sink,
            resume_ids: _,
            resume_path: _,
            inner,
        } = self;
        // `FailFast` 在这里包上：终端拉流时第一条 `Err` 之后就结束
        let inner: SampleStream<T> = if cfg.on_error == ErrorPolicy::FailFast {
            Box::pin(StopOnFirstError {
                inner,
                stopped: false,
            })
        } else {
            inner
        };
        (pie, dropped, total, sink, inner)
    }
}

/// 两个「可能缺失的累加量」之差（`Pie::usage()` 的 token 字段是 `Option`）。
fn delta(before: Option<i64>, after: Option<i64>) -> i64 {
    match (before, after) {
        (Some(a), Some(b)) => b - a,
        (None, Some(b)) => b,
        _ => 0,
    }
}

/// `map` 系列的实现：`f: Fn(Pie, Sample<T>) -> Fut`。
fn map_stage<T, U, F, Fut>(batch: Batch<T>, n: usize, order: Order, f: F) -> Batch<U>
where
    T: Send + 'static,
    U: Send + 'static,
    F: Fn(Pie, Sample<T>) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = Result<U>> + Send + 'static,
{
    let Batch {
        pie,
        cfg,
        dropped,
        total,
        sink,
        resume_ids,
        resume_path,

        policy,
        inner,
    } = batch;
    let make = Arc::new(f);
    let pie2 = pie.clone();
    // 每一步都要一份策略（闭包是 `Fn`，`Policy` 不是 `Copy`）
    let policy2 = Arc::new(policy.clone());
    let next_policy = policy.next_stage();
    let run = inner.map(move |step| {
        let make = Arc::clone(&make);
        let pie = pie2.clone();
        let policy = Arc::clone(&policy2);
        async move {
            let item = step?;
            let id = item.id.clone();
            // meta 一路继承下去（以前 `Sample::new` 会把 source/line 丢掉）
            let meta = item.meta.clone();
            // 这一条的句柄：`batch` = 运行时视图；`spawn` = 懒建的受管子会话
            let child = match policy.open(&pie, &id) {
                Ok(c) => c,
                Err(e) => return Err(Failure { id, error: e }),
            };
            let data = match make(child.clone(), item).await {
                Ok(v) => v,
                Err(e) => return Err(Failure { id, error: e }),
            };
            let mut out = Sample::with_meta(id.clone(), data, meta);
            // 有落点就存盘 + 回执（临时会话 / 一句没聊 → 什么都不做）
            if let Err(e) = policy.close(&child, &mut out) {
                return Err(Failure { id, error: e });
            }
            Ok(out)
        }
    });
    // 统一走 buffered：`buffered(1)` 就是串行，且避免两个分支把 `run` 的 Sample 类型推断成两个东西
    let n = n.max(1);
    let inner: SampleStream<U> = match order {
        Order::Keep => Box::pin(run.buffered(n)),
        Order::Completed => Box::pin(run.buffer_unordered(n)),
    };
    Batch {
        pie,
        cfg,
        dropped,
        total,
        sink,
        resume_ids,
        resume_path,
        policy: next_policy,
        inner,
    }
}

/// `Batch` **本身**就是一条流：`.next()` / `.chunks(..)` 直接可用（不用先 `collect`）。
///
/// 逐条产出 `Result<Sample<T>, Failure>` —— 失败的行也在流里（由 `on_error` 决定后续），
/// 所以流式消费不会“静默少几条”。
/// 内存只跟并发度有关（`buffered(concurrency)`），跟总条数无关。
impl<T> Stream for Batch<T> {
    type Item = Step<T>;

    fn poll_next(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        self.get_mut().inner.as_mut().poll_next(cx)
    }
}

/// `FailFast` 的流包装：第一条 `Err` 吐出去之后不再拉（`Batch::on_error` 装的）。
struct StopOnFirstError<T> {
    inner: SampleStream<T>,
    stopped: bool,
}

impl<T> Stream for StopOnFirstError<T> {
    type Item = Step<T>;

    fn poll_next(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        let me = self.get_mut();
        if me.stopped {
            return std::task::Poll::Ready(None);
        }
        match me.inner.as_mut().poll_next(cx) {
            std::task::Poll::Ready(Some(Err(e))) => {
                me.stopped = true;
                std::task::Poll::Ready(Some(Err(e)))
            }
            other => other,
        }
    }
}

/// `filter` 的实现：闭包拿 `Arc<Sample<T>>`，`true` 保留。
fn filter_stage<T, F, Fut>(batch: Batch<T>, n: usize, f: F) -> Batch<T>
where
    T: Clone + Send + Sync + 'static,
    F: Fn(Pie, Arc<Sample<T>>) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = Result<bool>> + Send + 'static,
{
    let Batch {
        pie,
        cfg,
        dropped,
        total,
        sink,
        resume_ids,
        resume_path,

        policy,
        inner,
    } = batch;
    let make = Arc::new(f);
    let pie2 = pie.clone();
    let dropped2 = Arc::clone(&dropped);
    let run = inner.map(move |step| {
        let make = Arc::clone(&make);
        let pie = pie2.clone();
        let dropped = Arc::clone(&dropped2);
        async move {
            let item = step?;
            let id = item.id.clone();
            let shared = Arc::new(item);
            // filter 是“决定”不是“干活”：永远给无会话视图（不 fork、不落盘）
            let view = pie.ephemeral();
            match make(view, Arc::clone(&shared)).await {
                Ok(true) => Ok(Some(shared)),
                Ok(false) => {
                    dropped.fetch_add(1, Ordering::Relaxed);
                    Ok(None)
                }
                Err(e) => Err(Failure { id, error: e }),
            }
        }
    });
    type Maybe<T> = std::result::Result<Option<Arc<Sample<T>>>, Failure>;
    let ordered: Pin<Box<dyn Stream<Item = Maybe<T>> + Send>> = Box::pin(run.buffered(n.max(1)));
    let out = ordered.filter_map(|step| {
        std::future::ready(match step {
            Err(e) => Some(Err(e)),
            Ok(None) => None,
            Ok(Some(a)) => Some(Ok(unwrap_item(a))),
        })
    });
    Batch {
        pie,
        cfg,
        dropped,
        total,
        sink,
        resume_ids,
        resume_path,

        policy,
        inner: Box::pin(out),
    }
}

/// 把 `Arc<Sample<T>>` 解回 `Sample<T>`（正常路径上我们是唯一持有者，不复制数据）。
fn unwrap_item<T: Clone>(a: Arc<Sample<T>>) -> Sample<T> {
    Arc::try_unwrap(a).unwrap_or_else(|a| (*a).clone())
}

impl Pie {
    /// 开一条批：`Pie::batch(源)` → 一串阶段 → 终端（`collect` / `for_each` / `write_jsonl`）。
    ///
    /// 模型/思考深度/缓存/tape/取消/记账**全部继承这个 `Pie`**；`Batch` 上只有
    /// 「这一批怎么跑」的旋钮（并发 / 出错策略 / agent 工厂）。
    ///
    /// 源可以是内存集合、迭代器、路径（`.jsonl` / JSON 数组自动判别）或 [`Json`]。
    ///
    /// ```
    /// # async fn demo(pie: pie::Pie) -> Result<(), pie::Error> {
    /// let out: Vec<String> = pie
    ///     .batch(vec!["a", "b"])
    ///     .map(|_, it| pie::ok(it.data.to_uppercase()))
    ///     .collect()
    ///     .await;
    /// assert_eq!(out, ["A", "B"]);
    /// # Ok(()) }
    /// ```
    pub fn batch<T: Send + 'static>(&self, src: impl Source<T>) -> Batch<T> {
        let total = src.total();
        Batch {
            pie: self.clone(),
            cfg: BatchCfg {
                concurrency: DEFAULT_CONCURRENCY,
                on_error: ErrorPolicy::Keep,
            },
            // 默认：每条一个**运行时视图**（无会话、不落盘、无回执）
            policy: Policy::default(),
            dropped: Arc::new(AtomicUsize::new(0)),
            total,
            sink: None,
            resume_ids: None,
            resume_path: None,
            inner: src.into_stream(),
        }
    }

    /// **扇出**：每条 item 一条**受管子会话**（= `batch` + `policy.fork`），默认并发 8。
    ///
    /// 会话是**懒建**的：只调 `p.llm(..)` 的 item 根本不会建会话（不装 system prompt、不落盘）；
    /// 一旦 `chat`，会话落在 `<父会话>/children/<id>/`（父有落点才算），跑完把
    /// `session_dir/steps/usage/brief` 写回 [`Sample`]。
    pub fn spawn<T: Send + 'static>(&self, src: impl Source<T>) -> Batch<T> {
        if self.session_dir().is_none() {
            crate::log::warn(
                "spawn：根 Pie 还没有落点（用 `.open(ws)` / `.at(ws)` 给一条会话），                 子会话将是临时的 → `Sample.session_dir/steps/usage` 里只有 steps/usage，没有目录"
                    .to_string(),
            );
        }
        self.batch(src).concurrency(SPAWN_CONCURRENCY).sessions()
    }
}

/// `Batch` 的会话策略旋钮（`.sessions` / `.brief` / `.tools` / `.max_steps`）。
impl<T> Batch<T> {
    /// 把这条批改成「每条一条受管子会话」（[`Pie::spawn`] 的糖；保留给先 `batch` 再升级的写法）。
    pub fn sessions(mut self) -> Self {
        self.policy.fork = true;
        self
    }
    /// 经验包：拼进**每条** item 的 system prompt（所有 item 前缀相同 → 缓存命中）；
    /// 会话型批里还会落 `brief/<sha8>.md` 快照，`Sample.brief` 报的就是那个 sha。
    pub fn brief(mut self, text: impl Into<String>) -> Self {
        self.policy.brief = Some(text.into());
        self
    }

    /// 这条批里每条 item 用的工具集（`&str` 按 `--tools` 说明裁，或直接给一张 [`Registry`]）。
    pub fn tools(mut self, tools: impl IntoTools) -> Self {
        self.policy.tools = Some(tools.into_tools(self.pie.inner.config.tool_defaults()));
        self
    }

    /// 每条 item 的步数上限（= 这条 item 的 token 上界）。
    pub fn max_steps(mut self, n: usize) -> Self {
        self.policy.max_steps = Some(n);
        self
    }

    /// **继承父会话历史**：开批时取一次快照，所有 item 共享（之后父再聊也不影响它们）。
    ///
    /// 与 `.brief(..)` 正交，可组合：`.brief(exp).inherit()` = 既带经验包、又带父过程。
    /// 不隐含 `sessions()`：`p.batch(..).inherit()` 的每条 item 拿的是**临时**会话（带父历史，但不落盘）。
    pub fn inherit(mut self) -> Self {
        self.policy.seed = Some(Arc::new(self.pie.history()));
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pie() -> Pie {
        let dir = std::env::temp_dir().join(format!("pie-sdk-{}", std::process::id()));
        Pie::from_config(Config {
            storage: crate::config::Storage::at(&dir),
            ..Config::default()
        })
        .expect("建 Pie")
    }

    /// 旧名字的**薄糖**（新 API 是 `attach(ws, Attach::{New,Latest})`）：
    /// 一堆用例写的是 `.at(&ws)`，这里把它接回 `attach(ws, Attach::New)`。
    trait AttachExt {
        /// 新开一条（= 旧 `at`）。
        fn at(self, ws: &Path) -> Result<Pie>;
    }

    impl AttachExt for Pie {
        fn at(self, ws: &Path) -> Result<Pie> {
            self.attach(ws, Attach::New)
        }
    }

    /// 临时文件路径（每个用例一个名字，避免互相踩）。
    fn tmp_jsonl(tag: &str, body: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("pie-batch-{}-{tag}.jsonl", std::process::id()));
        std::fs::write(&p, body).expect("写临时 jsonl");
        p
    }

    /// `send` 到**不在本进程里活着**的会话：回退成写它的 `inbox.jsonl`
    /// （返回 `0` = 已投递、没有内存 id）。
    #[tokio::test]
    async fn send_falls_back_to_inbox_file_for_other_processes() {
        let dir = std::env::temp_dir().join(format!("pie-send-file-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let storage = crate::config::Storage::at(&dir);
        let ws = dir.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let p = Pie::from_config(Config {
            storage: storage.clone(),
            ..Config::default()
        })
        .unwrap()
        .at(&ws)
        .unwrap();

        let target = dir.join("target-sess");
        std::fs::create_dir_all(&target).unwrap();
        let id = p.send(target.to_str().unwrap(), "补边界").await.unwrap();
        assert_eq!(id, 0, "文件投递没有内存 id");

        let raw = std::fs::read_to_string(target.join("inbox.jsonl")).unwrap();
        let v: serde_json::Value = serde_json::from_str(raw.trim()).unwrap();
        assert_eq!(v["text"], "补边界");
        assert!(
            v["from"].as_str().is_some_and(|s| !s.is_empty()),
            "from 该是发送方的会话 id：{raw}"
        );
    }

    /// 内存源 + 纯变换 + `collect::<Vec<_>>`。
    #[tokio::test]
    async fn batch_maps_in_memory_source_and_collects() {
        let pie = pie();
        let out: Vec<String> = pie
            .batch(vec!["a", "bb"])
            .map(|_, it| ok(it.data.to_uppercase()))
            .collect()
            .await;
        assert_eq!(out, ["A", "BB"]);
    }

    /// jsonl：空行 / 读不出来的行按 `ErrorPolicy::Keep` 跳过，行号与 id 都记下来了。
    #[tokio::test]
    async fn batch_reads_jsonl_skips_bad_lines_and_keeps_line_numbers() {
        let pie = pie();
        let p = tmp_jsonl("skip", "{\"text\":\"a\"}\n\nnot json\n{\"text\":\"b\"}\n");
        let c: Collected<Value> = pie.batch(Json::file(&p)).collect().await;
        assert_eq!(c.items.len(), 2, "坏行与空行都被跳过");
        assert_eq!(c.items[1].data["text"], "b");
        assert_eq!(c.items[1].meta.line, Some(4), "行号是文件里的真实行号");
        assert_eq!(c.stats.failed, 0, "跳过 ≠ 失败");
        assert_eq!(c.items[0].id.len(), 16, "id = 该行原文的短哈希");
    }

    /// `ErrorPolicy::FailFast`：坏行变成一条失败，流停在它那里。
    #[tokio::test]
    async fn batch_on_error_fail_fast_reports_a_failure() {
        let pie = pie();
        let p = tmp_jsonl("fail", "{\"text\":\"a\"}\nnot json\n{\"text\":\"b\"}\n");
        let c: Collected<Value> = pie
            .batch(Json::file(&p).on_error(ErrorPolicy::FailFast))
            .collect()
            .await;
        assert_eq!(c.items.len(), 1);
        assert_eq!(c.stats.failed, 1);
        assert!(c.stats.failures[0].id.contains(":2"), "失败带行号");
    }

    /// 首字符 `[` → 整份数组；`id_field` 能指定稳定 id。
    #[tokio::test]
    async fn batch_reads_json_array_and_honours_id_field() {
        let pie = pie();
        let p = tmp_jsonl(
            "array",
            r#"[{"id":"x1","text":"a"},{"id":"x2","text":"b"}]"#,
        );
        let c: Collected<Value> = pie.batch(Json::file(&p).id_field("id")).collect().await;
        assert_eq!(c.items.len(), 2);
        assert_eq!(c.items[0].id, "x1");
        assert_eq!(c.items[1].id, "x2");
    }

    /// 去重：默认取 JSON 的 `text` 字段，保留第一条，丢掉的计入 `dropped`。
    #[tokio::test]
    async fn batch_dedup_exact_by_text_field() {
        let pie = pie();
        let rows = vec![
            serde_json::json!({"text":"x","n":1}),
            serde_json::json!({"text":"x","n":2}),
            serde_json::json!({"text":"y","n":3}),
        ];
        let c: Collected<Value> = pie
            .batch(rows)
            .dedup(crate::ExactDeduper::new())
            .collect()
            .await;
        assert_eq!(c.items.len(), 2);
        assert_eq!(c.stats.dropped, 1);
        assert_eq!(c.items[0].data["n"], 1, "保留第一条");
    }

    /// 取不到 key 的样本按失败处理（不静默退回整条 JSON）。
    #[tokio::test]
    async fn batch_dedup_reports_missing_key() {
        let pie = pie();
        let rows = vec![serde_json::json!({"body":"没有 text 字段"})];
        let c: Collected<Value> = pie
            .batch(rows)
            .dedup(crate::ExactDeduper::new())
            .collect()
            .await;
        assert_eq!(c.items.len(), 0);
        assert_eq!(c.stats.failed, 1);
        assert!(c.stats.failures[0].error.to_string().contains("text"));
    }

    /// filter：`false` 丢掉并计数。
    #[tokio::test]
    async fn batch_filter_drops_and_counts() {
        let pie = pie();
        let c: Collected<&str> = pie
            .batch(vec!["a", "bb", "ccc"])
            .filter(|_, it| ok(it.data.len() > 1))
            .collect()
            .await;
        assert_eq!(c.items.len(), 2);
        assert_eq!(c.stats.dropped, 1);
    }

    /// `FailFast` 第一条失败就停；严格目标类型把它抬成 `Err`。
    #[tokio::test]
    async fn batch_fail_fast_stops_early_and_strict_collect_reports_it() {
        let pie = pie();
        let c: Collected<i32> = pie
            .batch(vec![1, 2, 3])
            .on_error(ErrorPolicy::FailFast)
            .map(|_, it| async move {
                if it.data == 2 {
                    Err(Error::Args("boom".into()))
                } else {
                    Ok(it.data * 10)
                }
            })
            .collect()
            .await;
        assert_eq!(c.stats.failed, 1);
        assert_eq!(c.items.len(), 1, "第 2 条失败即停，第 3 条没跑");

        let strict: std::result::Result<Vec<i32>, Error> = pie
            .batch(vec![1, 2])
            .map(|_, it| async move {
                if it.data == 2 {
                    Err(Error::Args("boom".into()))
                } else {
                    Ok(it.data)
                }
            })
            .collect()
            .await;
        assert!(strict.is_err(), "Result<Vec<_>> 是严格模式");
    }

    /// `write_jsonl` 每行是 `data` 的 JSON。
    #[tokio::test]
    async fn batch_write_jsonl_writes_one_line_per_item() {
        let pie = pie();
        let out = std::env::temp_dir().join(format!("pie-batch-{}-out.jsonl", std::process::id()));
        let stats = pie
            .batch(vec![serde_json::json!({"a":1}), serde_json::json!({"a":2})])
            .write_jsonl(&out)
            .await
            .expect("写 jsonl");
        assert_eq!(stats.kept, 2);
        let text = std::fs::read_to_string(&out).unwrap();
        assert_eq!(text.lines().count(), 2);
        assert!(text.contains("\"a\":1"), "{text}");
    }

    /// 进度行：有 total 画条 + 百分比 + ETA；没 total 只报计数（不画假条）。
    #[test]
    fn progress_line_has_a_bar_only_when_total_is_known() {
        let with_total = ProgressState {
            done: 1234,
            kept: 1200,
            dropped: 30,
            failed: 4,
            total: Some(10_000),
            elapsed: std::time::Duration::from_secs(8),
        };
        let line = with_total.line();
        assert!(line.starts_with('['), "{line}");
        assert!(line.contains("1234/10000"), "{line}");
        assert!(line.contains("12%"), "{line}");
        assert!(line.contains("剩 "), "{line}");
        assert!(line.contains("✓ 1200"), "{line}");
        assert!(line.contains("✗ 4"), "{line}");
        assert!(line.contains("⊘ 30"), "{line}");
        assert_eq!(with_total.fraction(), Some(0.1234));

        let no_total = ProgressState {
            total: None,
            ..with_total
        };
        let line = no_total.line();
        assert!(!line.contains('['), "没有分母就不画条：{line}");
        assert!(line.starts_with("1234 条"), "{line}");
        assert_eq!(no_total.fraction(), None);
    }

    /// 进度条的收尾也会被调用（`finish` 默认走 `update`；内建条自己覆盖成「定格+换行」）。
    #[tokio::test]
    async fn batch_reports_progress_to_a_closure_sink() {
        use std::sync::Mutex as StdMutex;
        let pie = pie();
        let seen: Arc<StdMutex<Vec<u64>>> = Arc::new(StdMutex::new(Vec::new()));
        let sink_seen = Arc::clone(&seen);
        let out: Vec<i32> = pie
            .batch(vec![1, 2, 3])
            .progress(move |s: &ProgressState| sink_seen.lock().unwrap().push(s.done))
            .map(|_, it| ok(it.data * 2))
            .collect()
            .await;
        assert_eq!(out, [2, 4, 6]);
        let seen = seen.lock().unwrap();
        assert!(!seen.is_empty(), "至少被喂过一次");
        assert_eq!(*seen.last().unwrap(), 3, "最后一条 done = 3");
    }

    /// `take(n)` 会把进度的分母一起收窄（否则永远停在 n/total）。
    #[tokio::test]
    async fn take_narrows_the_progress_total() {
        let pie = pie();
        let last: Arc<std::sync::Mutex<Option<ProgressState>>> =
            Arc::new(std::sync::Mutex::new(None));
        let sink_last = Arc::clone(&last);
        let out: Vec<i32> = pie
            .batch(vec![1, 2, 3, 4, 5])
            .take(2)
            .progress(move |s: &ProgressState| *sink_last.lock().unwrap() = Some(*s))
            .map(|_, it| ok(it.data))
            .collect()
            .await;
        assert_eq!(out, [1, 2]);
        let s = last.lock().unwrap().expect("有进度");
        assert_eq!(s.total, Some(2), "分母跟着 take 收窄");
        assert_eq!(s.done, 2);
    }

    /// `skip(n)` 之后分母跟着减（被跳过的输入永远不会「处理完」）。
    #[tokio::test]
    async fn skip_narrows_the_progress_total_too() {
        let pie = pie();
        let last: Arc<std::sync::Mutex<Option<ProgressState>>> =
            Arc::new(std::sync::Mutex::new(None));
        let sink_last = Arc::clone(&last);
        let out: Vec<i32> = pie
            .batch(vec![1, 2, 3, 4, 5])
            .skip(2)
            .progress(move |s: &ProgressState| *sink_last.lock().unwrap() = Some(*s))
            .map(|_, it| ok(it.data))
            .collect()
            .await;
        assert_eq!(out, [3, 4, 5]);
        let s = last.lock().unwrap().expect("有进度");
        assert_eq!(s.total, Some(3), "5 条跳过 2 条 → 分母 3");
        assert_eq!(s.done, 3, "收尾时应当走满");
    }

    /// `map` 之后 meta 要继承（以前 `Sample::new` 会把 source/line 丢掉）。
    ///
    /// `cx.agent()` 已删除：要“每条样本一个会话”用 `spawn`，别再塞进 `batch`
    /// （见 `spawn_...` 系列用例）。
    #[tokio::test]
    async fn map_keeps_meta() {
        let pie = pie();
        let p = tmp_jsonl("meta", "{\"text\":\"a\"}\n{\"text\":\"b\"}\n");
        let c: Collected<String> = pie
            .batch::<Value>(Json::file(&p).id_field("text"))
            .map(|_cx, it| ok(it.data["text"].as_str().unwrap_or_default().to_string()))
            .collect()
            .await;
        assert_eq!(c.items.len(), 2);
        assert_eq!(c.items[1].meta.line, Some(2), "行号继承下来了");
        assert!(
            c.items[1]
                .meta
                .source
                .as_deref()
                .unwrap_or_default()
                .ends_with("meta.jsonl"),
            "{:?}",
            c.items[1].meta.source
        );
    }

    /// `flat_map`：一对多、顺序保持、同一输入的输出共用 id；分母作废。
    #[tokio::test]
    async fn flat_map_expands_and_drops_the_total() {
        let pie = pie();
        let last = Arc::new(std::sync::Mutex::new(None));
        let sink = Arc::clone(&last);
        let c: Collected<String> = pie
            .batch(vec!["a,b", "c"])
            .flat_map(|_, it| {
                let parts: Vec<String> = it.data.split(',').map(str::to_string).collect();
                ok(parts)
            })
            .progress(move |s: &ProgressState| *sink.lock().unwrap() = Some(*s))
            .collect()
            .await;
        let got: Vec<&str> = c.items.iter().map(|i| i.data.as_str()).collect();
        assert_eq!(got, ["a", "b", "c"]);
        assert_eq!(c.items[0].id, c.items[1].id, "同一输入的输出共用 id");
        assert_eq!(
            last.lock().unwrap().expect("有进度").total,
            None,
            "扩增后分母作废"
        );
    }

    /// 任意迭代器当源。
    #[tokio::test]
    async fn iter_source_takes_any_iterator() {
        let pie = pie();
        let out: Vec<i32> = pie
            .batch(iter(1..=3))
            .map(|_, it| ok(it.data * 2))
            .collect()
            .await;
        assert_eq!(out, [2, 4, 6]);
    }

    /// 续跑：已有的 id 跳过（不跑阶段），产物**追加**而不是覆盖。
    #[tokio::test]
    async fn resume_skips_finished_ids_and_appends() {
        let pie = pie();
        let src = tmp_jsonl(
            "resume-src",
            "{\"id\":\"a\",\"text\":\"A\"}\n{\"id\":\"b\",\"text\":\"B\"}\n{\"id\":\"c\",\"text\":\"C\"}\n",
        );
        let out_path =
            std::env::temp_dir().join(format!("pie-batch-{}-resume-out.jsonl", std::process::id()));
        let _ = std::fs::remove_file(&out_path);

        // 第一轮：只跑前 2 条
        let s1 = pie
            .batch::<Value>(Json::file(&src).id_field("id"))
            .take(2)
            .map(|_, it| ok(it.data["text"].as_str().unwrap_or_default().to_string()))
            .write_jsonl(&out_path)
            .await
            .expect("第一轮");
        assert_eq!(s1.kept, 2);

        // 第二轮：跳过 a/b，只补 c，追加
        let s2 = pie
            .batch::<Value>(Json::file(&src).id_field("id"))
            .resume(&out_path)
            .expect("读续跑集合")
            .map(|_, it| ok(it.data["text"].as_str().unwrap_or_default().to_string()))
            .write_jsonl(&out_path)
            .await
            .expect("第二轮");
        assert_eq!(s2.kept, 1, "只补了 c");

        let text = std::fs::read_to_string(&out_path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3, "追加而不是覆盖：{text}");
        assert!(lines.iter().all(|l| l.contains("\"id\"")), "{text}");
        assert!(lines[2].contains("\"C\""), "{text}");
    }

    /// 并发保序：第 2 条先跑完也要等第 1 条。
    #[tokio::test]
    async fn batch_concurrent_keeps_input_order() {
        let pie = pie();
        let out: Vec<i64> = pie
            .batch(vec![1i64, 2, 3, 4])
            .concurrent(4, |_, it| async move {
                let d = 40 - it.data as u64 * 10; // 越靠前越慢
                tokio::time::sleep(std::time::Duration::from_millis(d)).await;
                Ok(it.data)
            })
            .collect()
            .await;
        assert_eq!(out, [1, 2, 3, 4], "保序（buffered）");
    }

    /// `LlmOptions` 是**按次覆盖**：`None` 跟随 `Pie` 的默认，给了就盖过它。
    #[tokio::test]
    async fn llm_options_are_per_call() {
        let (url, seen) = recording_endpoint();
        let dir = std::env::temp_dir().join(format!("pie-llm-opts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pie = pie_at(&url, &dir);

        pie.llm("hi", LlmOptions::default()).await.expect("跑一次");
        pie.llm(
            "hi",
            LlmOptions {
                model: Some("m2".into()),
                temperature: Some(0.9),
                max_tokens: Some(7),
                reasoning_effort: Some("none".into()),
                ..Default::default()
            },
        )
        .await
        .expect("跑一次");

        let bodies = seen.lock().unwrap_or_else(|e| e.into_inner());
        assert!(
            bodies[0].contains("\"model\":\"deepseek-flash\""),
            "{}",
            bodies[0]
        );
        assert!(
            bodies[0].contains("\"max_tokens\":128000"),
            "默认发 reserved_tokens：{}",
            bodies[0]
        );
        let second = &bodies[1];
        assert!(second.contains("\"model\":\"m2\""), "{second}");
        assert!(
            second.contains("\"temperature\":0.89999"),
            "f32 落成 f64：{second}"
        );
        assert!(second.contains("\"max_tokens\":7"), "{second}");
        assert!(second.contains("disabled"), "none = 关思考：{second}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `Pie` 的默认值（model / reasoning_effort / temperature / max_tokens）会被 `Pie::llm`
    /// 继承；`LlmOptions` 里的同名项盖过它。
    #[tokio::test]
    async fn pie_level_defaults_are_inherited_by_llm() {
        let (url, seen) = recording_endpoint();
        let dir = std::env::temp_dir().join(format!("pie-llm-defaults-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let base = pie_at(&url, &dir);
        let tuned = base
            .clone()
            .model("m-root")
            .reasoning_effort("low")
            .temperature(0.2)
            .max_tokens(9);

        tuned
            .llm("hi", LlmOptions::default())
            .await
            .expect("跑一次");
        let body = seen.lock().unwrap_or_else(|e| e.into_inner())[0].clone();
        assert!(body.contains("\"model\":\"m-root\""), "{body}");
        assert!(body.contains("\"reasoning_effort\":\"low\""), "{body}");
        assert!(body.contains("\"temperature\":0.2"), "{body}");
        assert!(body.contains("\"max_tokens\":9"), "{body}");

        tuned
            .llm(
                "hi",
                LlmOptions {
                    model: Some("m-call".into()),
                    temperature: Some(0.9),
                    ..Default::default()
                },
            )
            .await
            .expect("跑一次");
        let body = seen.lock().unwrap_or_else(|e| e.into_inner())[1].clone();
        assert!(body.contains("\"model\":\"m-call\""), "{body}");
        assert!(
            body.contains("\"temperature\":0.89999"),
            "f32 落成 f64：{body}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 思考深度：**写错档位在调用时报错**（不静默发给服务端），合法的照发。
    #[tokio::test]
    async fn reasoning_effort_is_validated_at_call_time() {
        let (url, _seen) = recording_endpoint();
        let dir = std::env::temp_dir().join(format!("pie-effort-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pie = pie_at(&url, &dir);

        for ok in ["none", "off", "", "low", "high", "max"] {
            pie.llm(
                "hi",
                LlmOptions {
                    reasoning_effort: Some(ok.to_string()),
                    ..Default::default()
                },
            )
            .await
            .unwrap_or_else(|e| panic!("{ok:?} 应当通过校验：{e}"));
        }
        match pie
            .llm(
                "hi",
                LlmOptions {
                    reasoning_effort: Some("hihg".into()),
                    ..Default::default()
                },
            )
            .await
        {
            Err(Error::Args(msg)) => {
                assert!(msg.contains("hihg"), "{msg}");
                assert!(msg.contains("high"), "{msg}");
            }
            other => panic!("应当报未知档位，实际：{other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
    /// `LlmOptions` 是普通结构体：`..Default::default()` 就是"其余跟随默认"。
    #[test]
    fn llm_options_default_is_plain_text() {
        let opts = LlmOptions {
            temperature: Some(0.3),
            ..Default::default()
        };
        assert_eq!(opts.temperature, Some(0.3));
        assert_eq!(opts.model, None);
        assert_eq!(opts.max_tokens, None);
        assert_eq!(opts.reasoning_effort, None);
        assert_eq!(opts.response_format, ResponseFormat::Text);
    }

    /// 会话与 agent 都从 `Pie` 的配置派生（`Session` 本身仍公开，只是 `Pie` 不再向外发它）。
    #[test]
    fn session_and_agent_come_from_pie() {
        let pie = pie();

        // 落盘会话：id 给什么都行，历史里先只有 system prompt
        let session = pie.build_session(
            &pie.inner.config,
            Some(&pie.inner.config.storage.session_dir("sdk-demo")),
        );
        assert!(session.path.ends_with("sdk-demo"), "{:?}", session.path);
        assert_eq!(session.messages.len(), 1);
        assert_eq!(session.messages[0].role, "system");

        // agent = 一条独立会话的 Pie：**惰性**（第一次 chat 才建会话）
        let agent = pie.detached().max_steps(3);
        assert_eq!(agent.steps(), 0);
        assert!(agent.session_usage().is_none(), "还没开会话");
        assert!(agent.session_id().is_none(), "默认不落盘，且还没开会话");
        assert!(agent.history().is_empty());

        // 项目本地版：`attach(ws, Attach::New)` → 会话落 `<ws>/.pie/sessions/chat-<戳>`
        let ws = pie.inner.config.storage.sessions().join("run-1");
        let agent = pie.detached().attach(&ws, Attach::New).expect("落盘");
        let dir = agent.session_dir().expect("落过盘就有目录");
        let id = crate::config::name_of(&dir);
        assert!(id.starts_with("chat-"), "自动名：{id}");
        assert_eq!(agent.session_id().as_deref(), Some(id.as_str()));
    }

    /// **暂存会话**（`Pie::new()` / `fork` 在父无落点时的子会话）先不报落点；
    /// `save()` 就是“提升”：目录搬到 `<sessions>/<id>/`，`session_dir()` 从此有值。
    #[test]
    fn a_staging_session_promotes_into_sessions_on_save() {
        let p = pie();
        let child = p.fork(Inherit::None, Name::Auto).expect("派生一条暂存会话");
        assert!(child.session_dir().is_none(), "没提升前不算有落点");
        let id = child.session_id().expect("有会话就有 id");
        assert!(id.starts_with("chat-"), "id 该是会话目录名：{id}");

        child.save().expect("提升");
        let dir = child.session_dir().expect("提升之后就有落点");
        assert_eq!(
            dir.file_name().map(|n| n.to_string_lossy().into_owned()),
            Some(id.clone()),
            "id 与目录名一致"
        );
        assert!(
            !dir.components()
                .any(|c| c.as_os_str() == crate::session::STAGING_DIR),
            "提升之后不在 `.staging/` 下：{}",
            dir.display()
        );
        assert!(dir.join(crate::entry::FILE).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---------------------------------------------------------------- `Pie::open(ws, Attach)`

    /// 一个指向临时存储的配置（不联网：只建会话、不发请求）。
    ///
    /// ⚠ `open_with` 会 `resync_scope(ws)`，而 `scope_dir` 在 `PIE_HOME` 存在时直接返回全局根 ——
    /// 所以这些用例一律先拿 `ENV_LOCK`（否则并行的环境类用例会把 scope 抢过去）。
    fn env_guard() -> std::sync::MutexGuard<'static, ()> {
        crate::config::ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// 拿 env 锁并**清掉 `PIE_HOME`**：`Storage::scope_dir` 里 `PIE_HOME` 优先，
    /// 不清掉的话 `ws` 就不决定落点了（用例也就验不到“ws 决定 scope”这件事）。
    struct WsEnv {
        _g: std::sync::MutexGuard<'static, ()>,
        old: Option<std::ffi::OsString>,
    }

    impl WsEnv {
        fn new() -> Self {
            let g = env_guard();
            let old = std::env::var_os("PIE_HOME");
            crate::config::unset_env("PIE_HOME");
            Self { _g: g, old }
        }
    }

    impl Drop for WsEnv {
        fn drop(&mut self) {
            match self.old.take() {
                Some(v) => crate::config::set_env("PIE_HOME", v),
                None => crate::config::unset_env("PIE_HOME"),
            }
        }
    }

    fn open_cfg(dir: &std::path::Path) -> Config {
        Config {
            storage: crate::config::Storage::at(dir),
            api_key: "test".to_string(),
            base_url: "http://127.0.0.1:9/".to_string(),
            max_retries: 0,
            ..Config::default()
        }
    }

    /// `Attach::New`：**总是**新开一条落盘会话（`<ws>/.pie/sessions/chat-<戳>`），
    /// 而且 `ws` 同时定了配置/scope 根与 workspace。
    #[test]
    fn open_new_creates_a_durable_session_under_the_workspace() {
        let _env = WsEnv::new();
        let dir = std::env::temp_dir().join(format!("pie-open-new-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ws = dir.join("ws");

        let p = Pie::from_config(open_cfg(&dir))
            .expect("建 Pie")
            .attach(&ws, Attach::New)
            .expect("open");
        let session_dir = p.session_dir().expect("立刻就有会话");
        assert!(
            session_dir.starts_with(ws.join(".pie").join("sessions")),
            "{session_dir:?}"
        );
        let id = crate::config::name_of(&session_dir);
        assert!(id.starts_with("chat-"), "自动名：{id}");
        assert_eq!(p.session_id().as_deref(), Some(id.as_str()));
        // 落盘会话：`durable == true`（暂存会话才是 false）
        assert_eq!(p.with_session(|s| s.is_durable()), Some(true));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `Attach::Id`：作用域根里没有就**新建在作用域根**；下一次同 id 就**载入同一目录**。
    #[test]
    fn open_id_creates_then_loads_the_same_dir() {
        let _env = WsEnv::new();
        let dir = std::env::temp_dir().join(format!("pie-open-id-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ws = dir.join("ws");

        let p = Pie::from_config(open_cfg(&dir))
            .expect("建 Pie")
            .attach(&ws, Attach::Id("c03"))
            .expect("新建");
        let first = p.session_dir().expect("有目录");
        assert_eq!(crate::config::name_of(&first), "c03");
        // 写盘（= 一条真会话）：否则第二次只是“同名新目录”
        p.with_session_mut(|s| s.save())
            .expect("有会话")
            .expect("save");
        drop(p);

        let again = Pie::from_config(open_cfg(&dir))
            .expect("建 Pie")
            .attach(&ws, Attach::Id("c03"))
            .expect("载入");
        assert_eq!(
            again.session_dir().as_deref(),
            Some(first.as_path()),
            "同一个目录"
        );

        // 带路径分隔符的名字 → 明确拒绝（要路径用 Attach::Dir）
        let e = Pie::from_config(open_cfg(&dir))
            .expect("建 Pie")
            .attach(&ws, Attach::Id("a/b"))
            .err()
            .expect("该拒")
            .to_string();
        assert!(e.contains("只接受纯名字"), "{e}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `Attach::Dir`：显式路径照用；旧版 `.jsonl` 文件 → 明确报错（不默默新建同名目录）。
    #[test]
    fn open_dir_uses_the_path_and_rejects_legacy_files() {
        let _env = WsEnv::new();
        let dir = std::env::temp_dir().join(format!("pie-open-dir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ws = dir.join("ws");
        let target = dir.join("somewhere").join("conv");

        let p = Pie::from_config(open_cfg(&dir))
            .expect("建 Pie")
            .attach(&ws, Attach::Dir(&target))
            .expect("按路径开");
        assert_eq!(p.session_dir().as_deref(), Some(target.as_path()));
        drop(p);

        let legacy = dir.join("old.jsonl");
        std::fs::write(&legacy, "{}\n").unwrap();
        let e = Pie::from_config(open_cfg(&dir))
            .expect("建 Pie")
            .attach(&ws, Attach::Dir(&legacy))
            .err()
            .expect("旧格式该拒")
            .to_string();
        assert!(e.contains("旧格式"), "{e}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `Attach::Latest`：同一个 ws 下没历史 → 新开一条；写盘之后再来 → 接上那一条。
    #[test]
    fn open_latest_creates_then_resumes_within_the_workspace() {
        let _env = WsEnv::new();
        let dir = std::env::temp_dir().join(format!("pie-open-latest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ws = dir.join("ws");

        let p = Pie::from_config(open_cfg(&dir))
            .expect("建 Pie")
            .attach(&ws, Attach::Latest)
            .expect("没历史 → 新开");
        let first = p.session_dir().expect("有目录");
        p.with_session_mut(|s| s.save())
            .expect("有会话")
            .expect("save");
        drop(p);

        // `latest_session` 靠 `header.cwd` 匹配 workspace；这里把会话文件里的 cwd 改成 ws，
        // 模拟“这条会话当初就是在 ws 里跑的”（测试进程 cwd 不在临时 ws 下）。
        let log = first.join(crate::entry::FILE);
        let text = std::fs::read_to_string(&log).unwrap();
        let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
        if let Some(head) = lines.first_mut() {
            let mut v: Value = serde_json::from_str(head).unwrap();
            v["cwd"] = Value::String(ws.display().to_string());
            *head = v.to_string();
        }
        std::fs::write(&log, lines.join("\n") + "\n").unwrap();

        let again = Pie::from_config(open_cfg(&dir))
            .expect("建 Pie")
            .attach(&ws, Attach::Latest)
            .expect("接上");
        assert_eq!(
            again.session_dir().as_deref(),
            Some(first.as_path()),
            "接的是同一条"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `cwd(dir)`：只换**工具目录 + 提示词最深一层**，会话的家（ws / `session.path`）一个字不动。
    #[test]
    fn cwd_moves_the_tools_but_not_the_sessions_home() {
        let _env = WsEnv::new();
        let base = std::env::temp_dir().join(format!("pie-cwd-home-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (repo1, other) = (base.join("repo1"), base.join("other"));
        for dir in [&repo1, &other] {
            std::fs::create_dir_all(dir.join(".git")).unwrap();
        }
        std::fs::write(repo1.join("AGENTS.md"), "HOME_RULE\n").unwrap();
        std::fs::write(other.join("AGENTS.md"), "OTHER_RULE\n").unwrap();
        let (repo1, other) = (repo1.canonicalize().unwrap(), other.canonicalize().unwrap());

        let p = Pie::from_config(open_cfg(&base))
            .expect("建 Pie")
            .attach(&repo1, Attach::New)
            .expect("开一条");
        let home = p.session_dir().expect("有落点");
        p.cwd(&other).expect("换目录");

        assert_eq!(
            p.config().workspace.as_deref(),
            Some(repo1.as_path()),
            "家（ws）不该跟着 cwd 走"
        );
        assert_eq!(p.session_dir().unwrap(), home, "会话不搬家");
        let prompt = p.system_prompt();
        assert!(
            prompt.contains("HOME_RULE") && prompt.contains("OTHER_RULE"),
            "提示词层 = [ws, cwd] 两段都得在：{prompt}"
        );
        assert!(
            prompt.contains(other.to_str().unwrap()),
            "运行时状态里的 cwd 也该换成新目录：{prompt}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// `attach(dir)`：`dir` 是**工具的工作目录**；项目根按 `project_root_markers` 往上推导
    /// （`dir` 在 `repo/` 里且 `repo/.git` 在 → ws = repo，会话落 `repo/.pie/`）。
    #[test]
    fn attach_sets_the_tool_cwd_and_derives_the_workspace_from_it() {
        let _env = WsEnv::new();
        let base = std::env::temp_dir().join(format!("pie-attach-cwd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let repo = base.join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let sub = repo.join("deep").join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let (repo, sub) = (repo.canonicalize().unwrap(), sub.canonicalize().unwrap());

        let p = Pie::from_config(open_cfg(&base))
            .expect("建 Pie")
            .attach(&sub, Attach::New)
            .expect("开一条");
        assert_eq!(
            p.config().cwd.as_deref(),
            Some(sub.as_path()),
            "cwd = 给的 dir"
        );
        assert_eq!(
            p.config().workspace.as_deref(),
            Some(repo.as_path()),
            "ws 从 dir 推导"
        );
        assert!(
            p.session_dir()
                .expect("有落点")
                .starts_with(repo.join(".pie")),
            "会话落 ws 的 scope 根"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 取消：① 在飞请求被立刻打断；② 取消后直接 `Cancelled`，不发请求。
    #[tokio::test]
    async fn cancel_stops_llm_and_agent() {
        let url = hanging_endpoint();
        let dir = std::env::temp_dir().join(format!("pie-cancel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pie = pie_at(&url, &dir);

        // ① 在飞：请求发出去了但服务端不回话 → 只有取消能解开
        let inflight = pie.clone();
        let task = tokio::spawn(async move { inflight.llm("hi", LlmOptions::default()).await });
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        pie.cancel();
        let got = tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .expect("取消该立刻生效")
            .expect("任务没 panic");
        assert!(matches!(got, Err(Error::Cancelled)), "{got:?}");

        // ② 已经取消：直接 Cancelled（不发请求）
        assert!(pie.is_cancelled());
        assert!(matches!(
            pie.llm("hi", LlmOptions::default()).await,
            Err(Error::Cancelled)
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `Prompt` 的几种写法都落到「user 一条」或「system+user 两条」。
    #[test]
    fn prompt_shapes() {
        let one = Prompt::from("hi").into_messages();
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].role, "user");
        assert_eq!(one[0].content_text(), "hi");

        let two = Prompt::system_user("sys", "user").into_messages();
        assert_eq!(two.len(), 2);
        assert_eq!(two[0].role, "system");
        assert_eq!(two[1].content_text(), "user");

        // `&String` / `String` 也认
        let s = "x".to_string();
        assert_eq!(Prompt::from(&s).into_messages().len(), 1);
        assert_eq!(Prompt::from(s).into_messages().len(), 1);
    }

    /// `json()` 的解析要容忍 ``` 围栏与前后废话（模型最常见的两种脏输出）。
    #[test]
    fn json_parsing_tolerates_fences_and_chatter() {
        #[derive(serde::Deserialize, PartialEq, Debug)]
        struct L {
            a: i32,
        }
        assert_eq!(parse_json::<L>(r#"{"a":1}"#).unwrap(), L { a: 1 });
        assert_eq!(
            parse_json::<L>("```json\n{\"a\":2}\n```").unwrap(),
            L { a: 2 }
        );
        assert_eq!(
            parse_json::<L>("好的，结果是：{\"a\":3} 以上。").unwrap(),
            L { a: 3 }
        );
        assert!(parse_json::<L>("完全不是 JSON").is_err());
    }

    /// `choose` 的解析：带序号符号 / 中文前缀 / 多余废话都得认出来。
    #[test]
    fn choice_parsing() {
        assert_eq!(parse_choice("2", 3), Some(1));
        assert_eq!(parse_choice("2)", 3), Some(1));
        assert_eq!(parse_choice("选项 2", 3), Some(1));
        assert_eq!(parse_choice("答案是 3。", 3), Some(2));
        assert_eq!(parse_choice("9", 3), None, "超范围");
        assert_eq!(parse_choice("不知道", 3), None);
    }

    /// `Pie::tools(..)` 是**设定**：`&str` 按 `--tools` 说明裁内置，`Registry` 直接用。
    #[test]
    fn tools_are_settable_two_ways() {
        let pie = pie();
        assert_eq!(
            pie.builtin_tools().names(),
            vec!["read", "edit", "writ", "bash"],
            "默认内置集不含 exec（要它得在名单里点名）"
        );
        // ① 说明式：只留 read（`ls` 这种名字是 shell 白名单，不是工具）
        assert_eq!(
            pie.clone().tools("read").resolved_tools().names(),
            vec!["read"]
        );
        // ② 直接给表：可以是一张自己攒的（含自定义工具），不受 spec 约束
        let custom = Registry::empty(HashMap::new()).with_tool::<crate::tools::Read>("read");
        assert_eq!(
            pie.clone().tools(custom).resolved_tools().names(),
            vec!["read"]
        );
        // 设过之后，新建的会话用的就是它（这里用可观测的副作用：`build_session` 里的工具集）
        let one = pie.clone().tools("read");
        assert_eq!(
            one.build_session(&one.inner.config, None).registry.names(),
            vec!["read"]
        );
        // 原来的 `Pie` 不受影响（builder 返回新 Pie）：仍是默认内置四件
        assert_eq!(pie.resolved_tools().names().len(), 4);
    }

    // ------------------------------------------------------------ 会话槽 + Chat

    /// 新 `Pie` 上没有会话：只读入口返回空，要“动”会话的入口报 `NoConv`。
    #[test]
    fn fresh_pie_has_no_session() {
        let pie = pie();
        assert!(pie.history().is_empty());
        assert_eq!(pie.summary(), "");
        assert_eq!(pie.session_id(), None);
        assert_eq!(pie.session_dir(), None);
        assert!(matches!(pie.clear(), Err(Error::NoConv)));
        assert!(matches!(
            pie.compact(crate::context::CompactMode::Auto),
            Err(Error::NoConv)
        ));
        assert!(matches!(pie.on("*", |_| Ok(())), Err(Error::NoConv)));
    }

    /// 租借 / 归还：会话被占着时再租 → `Busy`；**丢掉租约就一定放回**（future 被 drop / panic 同理）。
    #[tokio::test]
    async fn session_lease_is_exclusive_and_auto_returns() {
        let pie = pie();
        {
            let _held = pie.lease().expect("空槽会现建一条");
            assert!(matches!(pie.chat("hi").run().await, Err(Error::Busy)));
        } // ← 租约在这里 drop
        assert!(
            pie.with_session(|s| s.messages.len()).is_some(),
            "drop 之后会话必须放回槽里（不能永久卡在 Busy）"
        );
    }

    /// `p.clone()` = 同一段对话的另一个入口；`persist` 返回的是**另一个** `Pie`（槽是新的）。
    #[tokio::test]
    async fn clone_shares_the_session_and_persist_makes_a_new_one() {
        let dir = std::env::temp_dir().join(format!("pie-chat-share-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let base = Pie::from_config(Config {
            storage: crate::config::Storage::at(&dir),
            ..Config::default()
        })
        .unwrap();

        let ws = dir.join("ws-shared");
        let a = base.clone().at(&ws).expect("落盘会话");
        let id = a.session_id().expect("有 id");
        assert!(id.starts_with("chat-"), "自动名：{id}");
        a.save().expect("写盘");
        let b = a.clone();
        assert_eq!(b.session_id(), Some(id.clone()), "clone 是同一个会话");

        // 再 `attach(New)` → **另一条**（不覆盖别人的历史）
        std::thread::sleep(std::time::Duration::from_millis(2)); // 自动名精度到微秒
        let a2 = base.clone().at(&ws).expect("再来一条");
        assert_ne!(a2.session_dir(), a.session_dir(), "每次 New 都是新目录");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 取消不粘滞（下一次 chat 照常），且**只往下传**（子停 → 父不动）。
    #[tokio::test]
    async fn cancel_is_not_sticky_and_propagates_downward_only() {
        let (url, _seen) = seq_endpoint(&["hello", "again"]);
        let dir = std::env::temp_dir().join(format!("pie-cancel-one-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pie = pie_at(&url, &dir);

        // ① 先取消一次 → 下一次 chat 照常（`Chat` 开头会复位）
        pie.cancel();
        assert!(pie.is_cancelled());
        assert_eq!(
            pie.chat("hi").await.expect("不粘滞：下一次照常").text,
            "hello"
        );
        assert!(!pie.is_cancelled(), "链条跑完就回到未停状态");

        // ② 往上不传：子停 → 父不动
        let child = pie.fork(Inherit::None, Name::Auto).expect("派生");
        child.cancel();
        assert!(child.is_cancelled());
        assert!(!pie.is_cancelled(), "子停不能把父也停了");
        let _ = std::fs::remove_dir_all(&dir);
    }
    /// 带父历史的 fork 能继续跑（历史真的在），且 `at` 之后不能再换落点。
    #[tokio::test]
    async fn persist_after_fork_keeps_the_context() {
        let (url, _seen) = seq_endpoint(&["第一答"]);
        let dir = std::env::temp_dir().join(format!("pie-persist-fork-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pie = pie_at(&url, &dir);
        let out = pie.chat("第一问").await.expect("跑完");
        assert_eq!(out.text, "第一答");

        let child = pie.fork(Inherit::Forked, Name::Auto).expect("fork");
        let texts: Vec<String> = child.history().iter().map(|m| m.content_text()).collect();
        assert!(
            texts.iter().any(|t| t == "第一问") && texts.iter().any(|t| t == "第一答"),
            "fork 带过来的历史不能丢：{texts:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `p.chat("a").chat("b")` 与逐次 `await` **等价**：两种写法都支持，历史都累积。
    #[tokio::test]
    async fn chat_chains_and_steps_are_equivalent() {
        let (url, _seen) = seq_endpoint(&["A", "B", "A", "B"]);
        let dir = std::env::temp_dir().join(format!("pie-chat-chain-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let base = pie_at(&url, &dir);

        // ① 攒一次跑一次
        let out = base.chat("a").chat("b").await.expect("跑完");
        assert_eq!(out.texts, vec!["A", "B"]);
        assert_eq!(out.text, "B");
        assert_eq!(out.steps, 2, "两轮");
        let roles: Vec<String> = base
            .history()
            .iter()
            .map(|m| format!("{}:{}", m.role, m.content_text()))
            .collect();
        assert_eq!(roles.len(), 5, "{roles:?}");
        assert_eq!(roles[3..], ["user:b", "assistant:B"], "{roles:?}");
        assert_eq!(base.usage().calls, 2, "也记到了 Pie 上");

        // ② 逐次跑（另一条会话）→ 同样的结果
        let p2 = pie_at(&url, &dir.join("b"));
        assert_eq!(p2.chat("a").await.unwrap().text, "A");
        assert_eq!(p2.chat("b").await.unwrap().text, "B");
        assert_eq!(p2.history().len(), 5);
        let _ = std::fs::remove_dir_all(&dir);
    }
    /// `then` 是**循环体**：返回 `Some` 就注入一条 user 再跑一轮，`None` 结束这一段。
    #[tokio::test]
    async fn chat_then_stage_loops_until_none() {
        let (url, _seen) = seq_endpoint(&["A", "STOP"]);
        let dir = std::env::temp_dir().join(format!("pie-chat-then-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pie = pie_at(&url, &dir);

        let mut seen = Vec::new();
        let out = pie
            .chat("a")
            .then(|_, r| async move {
                if r.answer == "STOP" {
                    None
                } else {
                    Some(format!("用 {} 接着", r.answer))
                }
            })
            .max_turns(5)
            .on_turn(|r| seen.push((r.index, r.answer.clone())))
            .await
            .expect("跑完");

        assert_eq!(out.texts, vec!["A", "STOP"], "返回 None 后这一段结束");
        assert_eq!(
            seen,
            vec![(0, "A".into()), (1, "STOP".into())],
            "index 0 起"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
    /// 链首不能是 `then`：它拿的是"刚跑完那一轮"的编号与答复，没有过回合时那条是假的。
    #[tokio::test]
    async fn a_chain_must_start_with_chat() {
        let (url, _seen) = seq_endpoint(&["A"]);
        let dir = std::env::temp_dir().join(format!("pie-chat-first-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pie = pie_at(&url, &dir);

        let ok = pie.chat("a").chat("b").max_turns(2).await.expect("正常链");
        assert_eq!(ok.texts.len(), 2, "{:?}", ok.texts);
        // 真·链首是 then
        let err = Chat::new(pie.clone())
            .then(|_, _r| async move { Some("x".to_string()) })
            .max_turns(2)
            .await
            .expect_err("链首不能是 then");
        assert!(
            matches!(err, Error::Args(ref m) if m.contains("第一步必须是")),
            "{err:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `then` 重复同一句（`Some` 里给常量）：每轮都追加一条 user，历史继续累积。
    #[tokio::test]
    async fn then_repeats_until_none() {
        let (url, _seen) = seq_endpoint(&["多 2 个", "多 1 个", "已无新增"]);
        let dir = std::env::temp_dir().join(format!("pie-chat-repeat-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pie = pie_at(&url, &dir);

        let mut rounds = 0;
        let out = pie
            .chat("扩容")
            .then(|_, r| async move {
                if r.answer.contains("已无新增") {
                    None
                } else {
                    Some("扩容".to_string())
                }
            })
            .max_turns(6)
            .on_turn(|_| rounds += 1)
            .await
            .expect("三次回放");
        assert_eq!(out.texts, vec!["多 2 个", "多 1 个", "已无新增"]);
        assert_eq!(out.text, "已无新增");
        assert_eq!(out.steps, 3, "三个回合");
        assert_eq!(pie.history().len(), 7, "system + 3×(user+assistant)");
        assert_eq!(rounds, 3, "on_turn 每回合一次");
        let _ = std::fs::remove_dir_all(&dir);
    }
    // ------------------------------------------------------------ 运行时视图 / 严格读历史

    /// `batch` 给每个 item 的 `Pie` 必须是**无会话**的运行时视图：
    /// 那样 8 条并发样本里的 `p.chat(..)` 才不会写进同一条对话。
    #[tokio::test]
    async fn batch_pie_is_a_runtime_view() {
        let pie = pie();
        let runtime_only = pie
            .batch(vec![1, 2])
            .map(|p, _s| async move {
                assert!(p.session_id().is_none(), "item 拿到的 Pie 不该带会话");
                // 视图上 chat 能跑（临时的），但**不落盘**
                let persisted = p.session_dir();
                Ok::<bool, Error>(persisted.is_some())
            })
            .collect::<Vec<bool>>()
            .await;
        assert_eq!(runtime_only, vec![false, false]);
    }

    /// `history()` 分不清“忙”和“没有会话”，`try_history()` 分得清。
    #[tokio::test]
    async fn try_history_distinguishes_busy_from_empty() {
        let pie = pie();
        assert!(matches!(pie.try_history(), Err(Error::NoConv)));
        assert!(pie.history().is_empty());

        let held = pie.lease().expect("建会话");
        assert!(matches!(pie.try_history(), Err(Error::Busy)));
        assert!(pie.history().is_empty(), "忙时普通版返回空");
        drop(held);
        assert!(pie.try_history().is_ok(), "还回来之后就能读了");
    }

    // ------------------------------------------------------------ spawn / Inherit / Budget

    /// `Chat` 每轮发一条 `tracing` 事件（`target = "pie::chat"`，字段：round/steps/elapsed_ms）。
    ///
    /// 这条用例同时是“别把事件删了”的保险丝：库只发事件、**不装 subscriber**（装是应用的事）。
    ///
    /// ⚠ 必须用 `set_global_default`（进程级）：thread-local 的 `set_default` 救不回“别的用例
    /// 已经在没有 subscriber 时打过这条 callsite、interest 被缓存成 never”的情形 —— 那个坑让
    /// 这个用例单跑绿、全量跑红。
    #[tokio::test]
    async fn chat_emits_tracing_events() {
        use std::io::Write;
        use std::sync::{Arc, Mutex, OnceLock};

        #[derive(Clone, Default)]
        struct Buf(Arc<Mutex<Vec<u8>>>);
        impl Write for Buf {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        /// 进程级：第一个跑到这里的用例装一次，之后大家共用这块 buffer。
        fn sink() -> Arc<Mutex<Vec<u8>>> {
            static BUF: OnceLock<Arc<Mutex<Vec<u8>>>> = OnceLock::new();
            let buf = BUF.get_or_init(|| Arc::new(Mutex::new(Vec::new()))).clone();
            static INIT: std::sync::Once = std::sync::Once::new();
            INIT.call_once(|| {
                let w = buf.clone();
                let sub = tracing_subscriber::fmt()
                    .with_writer(move || Buf(w.clone()))
                    .with_ansi(false)
                    .with_target(true)
                    .with_max_level(tracing::Level::DEBUG) // `pie::chat` 是 debug 级
                    .finish();
                let _ = tracing::subscriber::set_global_default(sub);
            });
            buf
        }

        let buf = sink();
        buf.lock().unwrap().clear();

        // 一条最小对话：tape 里已录好这一问一答
        let dir = std::env::temp_dir().join(format!("pie-trace-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (url, _seen) = seq_endpoint(&["R0"]);
        let pie = pie_at(&url, &dir);

        pie.chat("打个招呼").await.expect("一回合");

        let text = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
        assert!(text.contains("回合完成"), "事件没发出来：\n{text}");
        assert!(text.contains("pie::chat"), "target 不对：\n{text}");
    }

    /// `Batch::progress(..)`（`p.spawn(..)` 也是同一条）：每完成一条喂一次 `ProgressState`。
    #[tokio::test]
    async fn spawn_reports_progress_per_child() {
        let dir = std::env::temp_dir().join(format!("pie-spawn-progress-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let base = Pie::from_config(Config {
            storage: crate::config::Storage::at(&dir),
            ..Config::default()
        })
        .unwrap();
        let pie = base.detached();

        let seen: Arc<Mutex<Vec<u64>>> = Arc::new(Mutex::new(Vec::new()));
        let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (seen2, finished2) = (seen.clone(), finished.clone());

        struct Rec(Arc<Mutex<Vec<u64>>>, Arc<std::sync::atomic::AtomicBool>);
        impl Progress for Rec {
            fn update(&self, state: &ProgressState) {
                self.0.lock().unwrap().push(state.done);
            }
            fn finish(&self, _state: &ProgressState) {
                self.1.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }

        let rows = pie
            .spawn(vec!["a", "b"])
            .map(|_p, it| ok(it.data.to_string()))
            .concurrency(1)
            .progress(Rec(seen2, finished2))
            .collect_samples()
            .await
            .expect("两条都跑完");

        assert_eq!(rows.len(), 2);
        let done = seen.lock().unwrap().clone();
        assert!(!done.is_empty(), "进度至少要喂一次");
        assert_eq!(
            done.first().copied(),
            Some(0u64),
            "开跑先画一帧 0：{done:?}"
        );
        assert_eq!(done.last().copied(), Some(2u64), "最后一条数到 2：{done:?}");
        assert!(
            finished.load(std::sync::atomic::Ordering::SeqCst),
            "收尾要调一次 finish"
        );
    }

    /// 派生 Pie **共享同一本用量账**：批在跑的时候（每条 item 拿到的是派生句柄）调用
    /// 也要记到根上 —— 否则 `Stats.calls/tokens_*` 恒为 0（2026-11-24 实测：跑 20 次调用、
    /// `<Stats … calls=0>`）。
    #[tokio::test]
    async fn derived_pies_share_the_usage_ledger() {
        let pie = pie();
        let before = pie.usage().calls;
        let view = pie.ephemeral();
        // 直接记一笔（不联网）：走的是同一条 `record_usage`
        view.inner.record_usage(&crate::llm::Usage {
            prompt_tokens: Some(7),
            ..Default::default()
        });
        assert_eq!(pie.usage().calls, before + 1, "派生句柄的调用要记到根上");
        assert_eq!(pie.usage().prompt_tokens, Some(7));
    }

    /// **批在跑期间，孩子的 chat 逐行进度是静默的**（`log::suspend_progress`）：
    /// 同一个 stderr 只有一个活行槽，孩子的「Thought for Xs」会把批的进度条踩掉、
    /// 重定向时更是每秒几百行（实测 80 并发 chat × 150ms）。
    #[tokio::test]
    async fn a_running_batch_suspends_per_chat_progress() {
        let pie = pie();
        // 全局计数，别的用例可能同时挂着 —— 只断言“跑完回到跑前那个值”
        let before = crate::log::progress_suspended();
        let seen: Arc<Mutex<Vec<bool>>> = Arc::new(Mutex::new(Vec::new()));
        let seen2 = seen.clone();

        struct Probe(Arc<Mutex<Vec<bool>>>);
        impl Progress for Probe {
            fn update(&self, _state: &ProgressState) {
                self.0
                    .lock()
                    .unwrap()
                    .push(crate::log::progress_suspended());
            }
        }

        let rows = pie
            .batch(vec![1, 2, 3])
            .map(|_p, it| ok(it.data))
            .progress(Probe(seen2))
            .collect_samples()
            .await
            .expect("跑完");
        assert_eq!(rows.len(), 3);
        let got = seen.lock().unwrap().clone();
        assert!(!got.is_empty(), "进度至少要喂一次");
        assert!(got.iter().all(|v| *v), "批在跑期间应当是挂起态：{got:?}");
        // 收尾的“恢复”断言会跟并行用例的挂起计数打架（全局计数器），
        // 这里只钉“跑的时候确实是挂起态”——凭据是 RAII（`Tally` 的字段），跑完自然还。
        let _ = before;
    }

    /// 同一毫秒里连续 `fork` → **各自独立的子会话目录**。
    ///
    /// 回归：`fork` 的 key 以前只有毫秒（`fork-<millis>`），并发扇出（造夹具时
    /// `file_concurrency=5` 一起 fork）常撞进同一个 `children/` 目录 —— 会话文件互相覆盖，
    /// 转录快照（`pie-transcript-<hash>.jsonl`）也争同一个路径，报
    /// 并发扇出（同一毫秒）也不会撞目录。
    ///
    /// 同时钉住 `Name::Auto` 的名字形状：`fork-<毫秒>-<序号>`（`children/` 下一眼看出是派生出来的）。
    #[tokio::test]
    async fn forks_in_the_same_millisecond_get_distinct_dirs() {
        let dir = std::env::temp_dir().join(format!("pie-fork-key-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pie = Pie::from_config(Config {
            storage: crate::config::Storage::at(&dir),
            ..Config::default()
        })
        .unwrap()
        .at(&dir.join("ws"))
        .expect("落点");

        let mut seen = Vec::new();
        for _ in 0..5 {
            let child = pie.fork(Inherit::None, Name::Auto).expect("fork");
            let _ = child.history(); // 懒建：读历史就把会话建出来
            seen.push(child.session_dir());
        }
        let dirs: Vec<_> = seen.into_iter().map(|d| d.expect("有目录")).collect();
        let unique: std::collections::HashSet<_> = dirs.iter().collect();
        assert_eq!(unique.len(), dirs.len(), "撞了：{dirs:?}");
        for dir in &dirs {
            let name = dir.file_name().unwrap().to_string_lossy().into_owned();
            assert!(
                name.starts_with("fork-"),
                "`Name::Auto` 的形状：{name}（{dir:?}）"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `spawn` 每条 item 一条**独立子会话**（含落盘/回执），父会话不动。
    #[tokio::test]
    async fn spawn_prompt_runs_one_session_per_item() {
        let (url, _seen) = seq_endpoint(&["R0", "R1"]);
        let dir = std::env::temp_dir().join(format!("pie-spawn-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pie = pie_at(&url, &dir);

        let rows = pie
            .spawn(vec!["a", "b"])
            .concurrency(2)
            .map(|child, s| async move {
                child
                    .chat(format!("为 {} 做 task", s.id))
                    .await
                    .map(|o| o.text)
            })
            .collect_samples()
            .await
            .expect("两条都跑完");

        assert_eq!(rows.len(), 2);
        let mut keys: Vec<&str> = rows.iter().map(|r| r.id.as_str()).collect();
        keys.sort();
        assert_eq!(keys, vec!["#0", "#1"]);
        for r in &rows {
            assert_eq!(r.steps, 1);
            assert_eq!(r.usage.calls, 1);
        }
        // 父 Pie 上没有会话：spawn 不改父对话
        assert_eq!(pie.session_id(), None);
        assert!(pie.history().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `spawn` 的 `map` 返回值**不限 `String`**（旧 `each` 只能回 String，逼调用方自己 dumps/loads），
    /// 且与 `batch.map` 同口径：产物直接进 `Sample.data`。
    #[tokio::test]
    async fn spawn_map_can_return_any_value() {
        let dir = std::env::temp_dir().join(format!("pie-spawn-map-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let base = Pie::from_config(Config {
            storage: crate::config::Storage::at(&dir),
            ..Config::default()
        })
        .unwrap();
        let pie = base.detached();

        let rows: Vec<Sample<usize>> = pie
            .spawn(vec!["a", "bb"])
            .map(|_p, s| ok(s.id.len()))
            .collect_samples()
            .await
            .expect("跑完");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].data, 2, "`#0` 两个字符");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 失败策略与 `Batch` 同口径：`Keep` 只剔掉失败那条；`FailFast` **抬成 `Err`**
    /// （以前 `Spawn::collect` 用宽松目标 → fail_fast 只是静静少几条，调用方根本不知情；现在没 `Spawn` 了）。
    #[tokio::test]
    async fn spawn_fail_fast_really_errors() {
        let dir = std::env::temp_dir().join(format!("pie-spawn-ff-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let base = Pie::from_config(Config {
            storage: crate::config::Storage::at(&dir),
            ..Config::default()
        })
        .unwrap();
        let pie = base.detached();

        let boom = |_p: Pie, _s: Sample<&'static str>| async move {
            Err::<String, Error>(Error::Args("子任务炸了".to_string()))
        };

        let kept: std::result::Result<Vec<Sample<String>>, Error> =
            pie.spawn(vec!["a", "b"]).map(boom).collect_samples().await;
        assert!(
            kept.expect("Keep 时整批不报错").is_empty(),
            "失败的那条不进结果"
        );

        let got: std::result::Result<Vec<Sample<String>>, Error> = pie
            .clone()
            .spawn(vec!["a", "b"])
            .map(boom)
            .on_error(ErrorPolicy::FailFast)
            .collect_samples()
            .await;
        match got {
            Err(Error::Args(msg)) => assert!(msg.contains("子任务炸了"), "{msg}"),
            other => panic!("FailFast 应当抬成 Err，实际：{other:?}"),
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 子会话目录在**父会话目录**下面：`<父>/children/<key>`。
    #[tokio::test]
    async fn children_live_under_the_parent_session() {
        let (url, _seen) = seq_endpoint(&["R0"]);
        let dir = std::env::temp_dir().join(format!("pie-children-dir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pie = pie_at(&url, &dir)
            .at(&dir.join("ws-parent"))
            .expect("建父会话");

        let rows = pie
            .spawn(vec!["a"])
            .map(|child, s| async move {
                child
                    .chat(format!("为 {} 做 task", s.id))
                    .await
                    .map(|o| o.text)
            })
            .collect_samples()
            .await
            .expect("一条子任务");
        assert_eq!(rows.len(), 1);

        let child_dir = rows[0].session_dir.clone().expect("父落盘 → 子有目录");
        let parent_dir = pie.session_dir().expect("父会话有目录");
        assert_eq!(
            child_dir,
            parent_dir.join("children").join("#0"),
            "子会话必须在**父会话目录**下面：{}",
            child_dir.display()
        );
        assert!(
            child_dir.ends_with("children/#0"),
            "应当落在 <父>/children/<key>：{}",
            child_dir.display()
        );

        // **账本可见性**（2026-12-09）：子会话要写 `custom{runtime}`（带 `inline` 与逻辑全名
        // `parent`）并持 `.running` 租约 —— 否则 `/task`、`/tab`、`/info` 根本看不到它。
        // ⚠ 租约跟着**句柄**走：`Batch` 的 child 在闭包里就被 drop 了，所以这里手动 fork 一个攥着。
        let kid = pie
            .fork(Inherit::None, Name::Id("kid"))
            .expect("fork 一个子会话");
        let kid_dir = kid.session_dir().expect("子会话有目录");
        let found = crate::tools::hub::task::walk(&parent_dir.join("children"))
            .into_iter()
            .find(|f| f.session_dir == kid_dir)
            .expect("子会话该出现在账本里");
        assert!(found.inline, "SDK 建的子会话是**进程内**的");
        assert!(found.alive(), "句柄还攥着 → 租约该 held");
        assert!(
            found.full().ends_with("/kid"),
            "逻辑全名该拼出父前缀：{}",
            found.full()
        );
        // 句柄丢掉 → 租约释放（“跑完了”）
        drop(kid);
        let after = crate::tools::hub::task::walk(&parent_dir.join("children"))
            .into_iter()
            .find(|f| f.session_dir == kid_dir)
            .expect("记录还在（历史可复盘）");
        assert!(!after.alive(), "句柄没了就不该再算‘在跑’");

        // **`/cancel` 护栏**：进程内子会话的 pid 是宿主的 —— `signal()` 必须拒绝，不能 killpg
        let tasks: std::sync::Arc<crate::tools::hub::task::Tasks> = Default::default();
        let err = crate::tools::hub::task::signal(
            "kid",
            &tasks,
            &parent_dir.join("children"),
            crate::cancel::SIGINT,
        )
        .expect_err("进程内子会话不能发信号");
        assert!(err.contains("进程内"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }
    /// `.tools(..)` 是**从这一步起**换工具集，且不消耗回合。
    #[tokio::test]
    async fn chat_tools_switch_from_that_step_on() {
        let (url, _seen) = seq_endpoint(&["A", "B"]);
        let dir = std::env::temp_dir().join(format!("pie-chat-tools-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pie = pie_at(&url, &dir);

        let out = pie
            .chat("一")
            .tools("read")
            .chat("二")
            .await
            .expect("两回合都跑");
        assert_eq!(out.texts, vec!["A", "B"], "Tools 步不消耗回合");
        assert_eq!(out.steps, 2);
        // 换工具**真的落到了这次对话的会话上**
        let names: Vec<String> = pie
            .with_session(|s| s.registry.names().iter().map(|n| n.to_string()).collect())
            .expect("会话还在槽里");
        assert_eq!(names, vec!["read".to_string()], "{names:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
    // ---------------------------------------------------------------- send（agent ↔ agent）

    /// 父 → 子：子在自己的下一个 apply point 看到这句话（落成带 `source` 的 user 消息）。
    #[tokio::test]
    async fn send_reaches_a_child_at_its_next_step() {
        let (url, _seen) = seq_endpoint(&["子回一", "子回二"]);
        let dir = std::env::temp_dir().join(format!("pie-send-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let parent = pie_at(&url, &dir).at(&dir.join("ws")).expect("父会话");
        let child = parent
            .fork(Inherit::None, Name::Auto)
            .expect("fork 立刻建会话");
        let key = child
            .session_dir()
            .and_then(|d| d.file_name().map(|n| n.to_string_lossy().into_owned()))
            .expect("子会话有目录");
        child.chat("先跑一轮").await.expect("子会话建起来");

        let id = parent.send(&key, "父说的话").await.expect("投递");
        assert_eq!(id, 1, "收件箱 id 从 1 起");

        child.chat("再跑一轮").await.expect("第二轮");
        let hist = child.history();
        let got = hist
            .iter()
            .find(|m| m.content_text() == "父说的话")
            .expect("子历史里应当有这句话");
        assert!(
            matches!(&got.source, Some(crate::inbox::Source { .. })),
            "来源要标成 agent：{:?}",
            got.source
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `Name::Id` + `recv`：有名字的子会话；成员自己等活、拿到后当作这一轮的提问。
    #[tokio::test]
    async fn fork_with_a_name_and_recv() {
        let (url, _seen) = seq_endpoint(&["ok"]);
        let dir = std::env::temp_dir().join(format!("pie-team-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let lead = pie_at(&url, &dir).at(&dir.join("ws")).expect("lead");
        let writer = lead
            .fork(Inherit::None, Name::Id("writer"))
            .expect("fork 有名子会话");
        let name = writer
            .session_dir()
            .and_then(|d| d.file_name().map(|n| n.to_string_lossy().into_owned()))
            .expect("子会话目录");
        assert_eq!(name, "writer", "名字就是目录名（团队里按名字寻址）");

        // 名字是身份：再 fork 同一个名字 → 明确报错，不悄悄覆盖
        let e = match lead.fork(Inherit::None, Name::Id("writer")) {
            Ok(_) => panic!("重名要被拒"),
            Err(e) => e.to_string(),
        };
        assert!(e.contains("已经有会话"), "{e}");

        // 成员等活：没消息 → 超时返回 None
        assert!(
            writer
                .recv(std::time::Duration::from_millis(50))
                .await
                .is_none(),
            "空收件箱要超时"
        );
        // 派活 → 成员取走（**消费**），并带回来源
        lead.send("writer", "写开头").await.expect("投递");
        let got = writer
            .recv(std::time::Duration::from_secs(2))
            .await
            .expect("收到");
        assert_eq!(got.messages[0].content_text(), "写开头");
        assert_eq!(
            Some(got.from.session.clone()),
            lead.session_id(),
            "来源是父会话的 id"
        );
        assert!(
            writer
                .recv(std::time::Duration::from_millis(50))
                .await
                .is_none(),
            "取走之后收件箱空了"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 子 → 父（反方向）：父的下一轮能看到，并且**不算用户轮次**（agent 说的话）。
    #[tokio::test]
    async fn a_child_can_send_back_to_the_parent() {
        let (url, _seen) = seq_endpoint(&["父回一", "父回二"]);
        let dir = std::env::temp_dir().join(format!("pie-send-back-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let parent = pie_at(&url, &dir).at(&dir.join("ws")).expect("父会话");
        let child = parent.fork(Inherit::None, Name::Auto).expect("fork");
        parent.chat("先跑一轮").await.expect("父会话建起来");
        child.chat("子先跑一轮").await.expect("子会话建起来");

        let parent_key = parent
            .session_dir()
            .and_then(|d| d.file_name().map(|n| n.to_string_lossy().into_owned()))
            .expect("父会话目录");
        // 子按"根"的路径找父：先把父会话登记进路由（它建会话时已经登记过）
        child
            .send(&parent_key, "子汇报：做完了")
            .await
            .expect("子给父发");

        let before = parent.steps();
        parent.chat("父跑第二轮").await.expect("第二轮");
        assert_eq!(parent.steps(), before + 1, "只多问了一次模型");
        assert!(
            parent
                .history()
                .iter()
                .any(|m| m.content_text().contains("子汇报")),
            "父的历史里应当有子的汇报"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 每次调用的用量落在**那条 assistant 消息**上（对齐 pi 的 `AssistantMessage.usage`）：
    /// 会话级 `UsageTracker` 是"token 只留最近一次"的聚合，答不了"这一轮花了多少"。
    #[tokio::test]
    async fn each_reply_carries_its_own_usage() {
        let (url, _seen) = seq_endpoint(&["答一", "答二"]);
        let dir = std::env::temp_dir().join(format!("pie-msg-usage-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pie = pie_at(&url, &dir).at(&dir.join("ws")).expect("会话");
        pie.chat("问一").await.expect("第一轮");
        pie.chat("问二").await.expect("第二轮");

        let hist = pie.history();
        let replies: Vec<_> = hist.iter().filter(|m| m.role == "assistant").collect();
        assert_eq!(replies.len(), 2, "{hist:?}");
        for r in &replies {
            let usage = r
                .usage
                .as_ref()
                .unwrap_or_else(|| panic!("每条回复都带自己的用量"));
            assert!(usage.prompt_tokens.is_some(), "{usage:?}");
        }
        // 只进会话文件：请求体里没有
        assert!(replies[0].to_api().get("usage").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// system prompt 是**分节**的：`chat(messages)` 的整份覆盖只有 `preamble` 一节，
    /// 正常路径则是 `preamble` / (`project_context` / `memory` / `addendum`) / `runtime`。
    #[tokio::test]
    async fn system_prompt_is_sectioned() {
        let (url, _seen) = seq_endpoint(&["ok"]);
        let dir = std::env::temp_dir().join(format!("pie-prompt-sections-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("ws")).unwrap();
        std::fs::write(dir.join("ws").join("AGENTS.md"), "项目约定").unwrap();

        let pie = pie_at(&url, &dir).at(&dir.join("ws")).expect("会话");
        let names: Vec<String> = pie.system_sections().into_iter().map(|(n, _)| n).collect();
        assert_eq!(
            names,
            vec!["preamble", "project_context", "runtime"],
            "{names:?}"
        );
        let text = pie.system_prompt();
        assert!(text.starts_with("你是 pie"), "{text}");
        assert!(text.contains("<project_instructions path="), "{text}");
        assert!(text.contains("<runtime>"), "{text}");

        // `chat(messages)` 的 system → 整份照抄：只有 preamble，且渲染里没有 tag
        pie.chat(vec![Message::system("你是评审"), Message::user("看这段")])
            .await
            .expect("跑一轮");
        assert_eq!(pie.system_prompt(), "你是评审");
        let names: Vec<String> = pie.system_sections().into_iter().map(|(n, _)| n).collect();
        assert_eq!(names, vec!["preamble"], "{names:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `Pie::memory(true/false)`：记忆那一节进不进提示词（`AGENTS.md` / `SYSTEM.md` 照旧）。
    #[test]
    fn memory_switch_knocks_the_section_out_of_the_prompt() {
        let dir = std::env::temp_dir().join(format!("pie-memory-off-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let ws = dir.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("AGENTS.md"), "项目约定").unwrap();
        std::fs::write(ws.join("MEMORY.md"), "项目记忆").unwrap();
        let storage = crate::config::Storage::at(dir.join("data"));
        storage.ensure_global_memory();

        let build = |on: bool| {
            let pie = Pie::from_config(Config {
                storage: storage.clone(),
                api_key: "test".to_string(),
                ..Config::default()
            })
            .expect("建 Pie")
            .memory(on)
            .at(&ws)
            .expect("会话");
            pie.system_prompt()
        };
        let on = build(true);
        assert!(on.contains("项目记忆"), "打开就有：{on}");
        assert!(on.contains("memory_file"), "{on}");

        let off = build(false);
        assert!(!off.contains("项目记忆"), "记忆那节要整块不见：{off}");
        assert!(!off.contains("memory_file"), "全局记忆也不读：{off}");
        assert!(off.contains("项目约定"), "AGENTS.md 不受影响：{off}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 结构化拒绝：未知目标 / 自己 / 尾巴不是 user / 夹带 assistant。
    #[tokio::test]
    async fn send_rejects_the_dangerous_shapes() {
        let dir = std::env::temp_dir().join(format!("pie-send-bad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pie = Pie::from_config(Config {
            storage: crate::config::Storage::at(&dir),
            ..Config::default()
        })
        .unwrap()
        .at(&dir.join("ws"))
        .expect("会话");

        // 未知目标
        let e = pie
            .send("nobody", "hi")
            .await
            .expect_err("找不到")
            .to_string();
        assert!(e.contains("找不到"), "{e}");

        // 尾巴不是 user
        let e = pie
            .send(
                "nobody",
                vec![Message::user("a"), Message::system("只准说中文")],
            )
            .await
            .expect_err("尾巴必须是 user")
            .to_string();
        assert!(e.contains("最后一条必须是 user"), "{e}");

        // `system` + `user` 是合法形状（过了校验，随后因"找不到目标"失败）
        let e = pie
            .send(
                "nobody",
                vec![Message::system("只准说中文"), Message::user("喵")],
            )
            .await
            .expect_err("目标是编的")
            .to_string();
        assert!(e.contains("找不到"), "{e}");

        // assistant / tool 一律不收
        let e = pie
            .send("nobody", vec![Message::assistant("我改好了")])
            .await
            .expect_err("不收 assistant")
            .to_string();
        assert!(e.contains("只收 system / user"), "{e}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `p.tools(..)` 对**已有**会话也生效（不再只在"新会话"上生效）。
    ///
    /// 会话各自持一份 `Registry`：不同步的话 `p.tools("read").chat(..)` 会被静默忽略
    /// （请求里还是旧的那套），这是 2026-11-29 修掉的坑。
    #[tokio::test]
    async fn pie_tools_apply_to_an_existing_session() {
        let dir = std::env::temp_dir().join(format!("pie-pie-tools-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (url, seen) = recording_endpoint();
        let pie = pie_at(&url, &dir);

        // 第一回合：默认五件套（请求里有 bash）
        pie.clone()
            .stream(false)
            .chat("一")
            .await
            .expect("第一回合");
        // 第二次：`p.tools("read")` 之后同样一条会话
        pie.clone()
            .stream(false)
            .tools("read")
            .chat("二")
            .await
            .expect("第二回合");
        // 第三次：`p.tools("")` = 无工具
        pie.clone()
            .stream(false)
            .tools("")
            .chat("三")
            .await
            .expect("第三回合");

        let bodies = seen.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(bodies.len(), 3, "{bodies:?}");
        assert!(bodies[0].contains("\"name\":\"bash\""), "{}", bodies[0]);
        let second = &bodies[1];
        assert!(second.contains("\"name\":\"read\""), "{second}");
        assert!(
            !second.contains("\"name\":\"bash\""),
            "从 tools(\"read\") 起只剩 read：{second}"
        );
        let third = &bodies[2];
        assert!(
            !third.contains("\"name\":\"read\""),
            "tools(\"\") = 一个工具都没有：{third}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `Batch::tools(..)`：这一批的子任务用指定工具集（父 `Pie` 的工具集不受影响）。
    #[tokio::test]
    async fn spawn_tools_apply_to_children_only() {
        let dir = std::env::temp_dir().join(format!("pie-spawn-tools-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pie = Pie::from_config(Config {
            storage: crate::config::Storage::at(&dir),
            ..Config::default()
        })
        .unwrap();
        let one = Registry::empty(HashMap::new()).with_tool::<crate::tools::Read>("read");

        let kept = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let out = pie
            .clone()
            .spawn(vec!["a", "b"])
            .tools(one)
            .map({
                let kept = std::sync::Arc::clone(&kept);
                move |child, _it| {
                    let kept = std::sync::Arc::clone(&kept);
                    async move {
                        let names: Vec<String> = child
                            .resolved_tools()
                            .names()
                            .iter()
                            .map(|n| n.to_string())
                            .collect();
                        kept.lock().unwrap().extend(names.clone());
                        Ok::<String, Error>(names.join(","))
                    }
                }
            })
            .collect_samples()
            .await
            .expect("两条都跑完");
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].data, "read", "子任务工具集来自 Batch::tools");
        assert_eq!(kept.lock().unwrap().len(), 2, "两条都只看到 read");

        // 父 Pie 不受影响：自己新建的会话仍是默认内置四件
        assert_eq!(pie.resolved_tools().names().len(), 4);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `Inherit::Brief`：经验包被拼进**子会话的 system prompt**（前缀对所有子任务相同）。
    #[test]
    fn fork_with_brief_injects_into_system_prompt() {
        let pie = pie();
        let brief = Brief::new("规则：每条 task 必须有失败模式。");
        let child = pie.fork(Inherit::Brief(&brief), Name::Auto).expect("派生");
        let sys = child
            .history()
            .first()
            .map(|m| m.content_text())
            .unwrap_or_default();
        assert!(
            sys.contains("每条 task 必须有失败模式"),
            "system 里没有 brief"
        );
        // 父的 system 不该被污染（brief 只进子会话）
        assert!(pie.history().is_empty());

        // Forked 与 None 都是空历史起步（父没历史时）
        assert_eq!(
            pie.fork(Inherit::None, Name::Auto).unwrap().history().len(),
            1
        );
        assert_eq!(
            pie.fork(Inherit::Forked, Name::Auto)
                .unwrap()
                .history()
                .len(),
            1
        );
    }

    // ------------------------------------------------------------ 在飞中断 / 并发 / 取消传播 / 前缀一致

    /// 本地“**记录请求体**”的端点：读完整请求，回一条固定的非流式 OpenAI 响应。
    ///
    /// 用它断言“客户端到底发了什么”（`response_format` / `tools` / `temperature`），不联网。
    fn recording_endpoint() -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sink = std::sync::Arc::clone(&seen);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let sink = std::sync::Arc::clone(&sink);
                std::thread::spawn(move || {
                    let mut head = Vec::new();
                    let mut byte = [0u8; 1];
                    while stream.read(&mut byte).unwrap_or(0) == 1 {
                        head.push(byte[0]);
                        if head.ends_with(b"\r\n\r\n") {
                            break;
                        }
                    }
                    let text = String::from_utf8_lossy(&head).to_lowercase();
                    let len: usize = text
                        .split("content-length:")
                        .nth(1)
                        .and_then(|s| s.split("\r\n").next())
                        .and_then(|s| s.trim().parse().ok())
                        .unwrap_or(0);
                    let mut body = vec![0u8; len];
                    let _ = stream.read_exact(&mut body);
                    sink.lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(String::from_utf8_lossy(&body).into_owned());
                    let payload = r#"{"id":"stub","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"{}"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                        payload.len(),
                        payload
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.flush();
                });
            }
        });
        (format!("http://{addr}/"), seen)
    }

    /// 本地端点：**按顺序**回话（第 n 个请求回 `replies[n]`，用完就一直回最后一条）。
    ///
    /// 取代了旧的 tape：`Chat` 的回合是流式的，所以这里直接吐 SSE。
    /// 用例里只关心"第几轮说了什么"，不关心请求体。
    fn seq_endpoint(replies: &[&str]) -> (String, Arc<Mutex<Vec<usize>>>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let replies: Vec<String> = replies.iter().map(|r| (*r).to_string()).collect();
        let replies = Arc::new(replies);
        let count = Arc::new(Mutex::new(Vec::<usize>::new()));
        let count2 = Arc::clone(&count);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let replies = Arc::clone(&replies);
                let count = Arc::clone(&count2);
                std::thread::spawn(move || {
                    // 读干净请求（不读完就 close 会被回 RST）
                    let mut head = Vec::new();
                    let mut byte = [0u8; 1];
                    while stream.read(&mut byte).unwrap_or(0) == 1 {
                        head.push(byte[0]);
                        if head.ends_with(b"\r\n\r\n") {
                            break;
                        }
                    }
                    let text = String::from_utf8_lossy(&head).to_lowercase();
                    let len: usize = text
                        .split("content-length:")
                        .nth(1)
                        .and_then(|s| s.split("\r\n").next())
                        .and_then(|s| s.trim().parse().ok())
                        .unwrap_or(0);
                    let mut body = vec![0u8; len];
                    let _ = stream.read_exact(&mut body);
                    let n = {
                        let mut c = count.lock().unwrap_or_else(|e| e.into_inner());
                        c.push(body.len());
                        c.len() - 1
                    };
                    let reply = replies
                        .get(n)
                        .or_else(|| replies.last())
                        .cloned()
                        .unwrap_or_default();
                    let chunk =
                        serde_json::json!({"choices":[{"index":0,"delta":{"content": reply}}]});
                    let finish = serde_json::json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}],
                                                    "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}});
                    let payload = format!("data: {chunk}\n\ndata: {finish}\n\ndata: [DONE]\n\n");
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                        payload.len(),
                        payload
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.flush();
                });
            }
        });
        (format!("http://{addr}/"), count)
    }

    /// `Pie::llm` 默认不带 `response_format`；`Pie::json::<T>` 才带（两者都是无会话调用）。
    #[tokio::test]
    async fn llm_and_json_send_the_right_response_format() {
        let (url, seen) = recording_endpoint();
        let dir = std::env::temp_dir().join(format!("pie-llm-format-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pie = pie_at(&url, &dir);

        let got = pie
            .llm(
                "列一下",
                LlmOptions {
                    max_tokens: Some(16),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(got.content, "{}");
        assert!(
            !seen.lock().unwrap_or_else(|e| e.into_inner())[0].contains("json_object"),
            "普通调用不该开 JSON 模式"
        );
        assert!(seen.lock().unwrap()[0].contains("\"max_tokens\":16"));

        // `json::<T>`：请求体必须带 `response_format`
        let v: Value = pie
            .json::<Value>("列一下", LlmOptions::default())
            .await
            .unwrap();
        assert_eq!(v, Value::Object(Default::default()));
        assert!(
            seen.lock()
                .unwrap()
                .last()
                .unwrap()
                .contains("\"json_object\""),
            "json::<T> 要带 response_format"
        );

        // 显式 `response_format` 的 `llm` 也一样
        pie.llm(
            "列一下",
            LlmOptions {
                response_format: ResponseFormat::JsonObject,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(
            seen.lock()
                .unwrap()
                .last()
                .unwrap()
                .contains("\"json_object\"")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
    /// 本地“挂住”的端点：把请求读完就**再也不回话**（连接一直开着）。
    ///
    /// 用来测「在飞中断」：客户端会卡在读响应上，只有取消能把它解开；
    /// 同时也测了“取消必须落到会话自己的信号上”这条（不然 `stop()` 只会一直等）。
    fn hanging_endpoint() -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                std::thread::spawn(move || {
                    // 先把整个请求读干净：留着未读入站数据就 close，内核会回 RST
                    let mut head = Vec::new();
                    let mut byte = [0u8; 1];
                    while stream.read(&mut byte).unwrap_or(0) == 1 {
                        head.push(byte[0]);
                        if head.ends_with(b"\r\n\r\n") {
                            break;
                        }
                    }
                    let head = String::from_utf8_lossy(&head).to_lowercase();
                    let len: usize = head
                        .split("content-length:")
                        .nth(1)
                        .and_then(|s| s.split("\r\n").next())
                        .and_then(|s| s.trim().parse().ok())
                        .unwrap_or(0);
                    let mut body = vec![0u8; len];
                    let _ = stream.read_exact(&mut body);
                    let _ = stream.write_all(b""); // 不回任何东西
                    let _ = stream.flush();
                    // 挂着（测试结束时进程退出，线程一起没）
                    std::thread::sleep(std::time::Duration::from_secs(30));
                });
            }
        });
        format!("http://{addr}/")
    }

    /// 指向假端点的 `Pie`（不重试，数据根在临时目录）。
    fn pie_at(base_url: &str, dir: &std::path::Path) -> Pie {
        Pie::from_config(Config {
            storage: crate::config::Storage::at(dir),
            api_key: "test".to_string(),
            base_url: base_url.to_string(),
            max_retries: 0,
            ..Config::default()
        })
        .expect("建 Pie")
    }

    /// 等到会话真的被某条对话流占住（`Busy`），最多等 2 秒。
    async fn wait_until_busy(pie: &Pie) {
        for _ in 0..200 {
            if matches!(pie.try_history(), Err(Error::Busy)) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("2 秒内没进到回合里");
    }

    /// `p.cancel()` 只停**这一支**：在飞的请求被打断 → `Cancelled`，会话归还、下一次 `chat` 照常。
    #[tokio::test]
    async fn stop_interrupts_an_inflight_turn() {
        let dir = std::env::temp_dir().join(format!("pie-stop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = pie_at(&hanging_endpoint(), &dir)
            .at(&dir.join("ws-stop"))
            .unwrap();

        let task = {
            let p = p.clone();
            tokio::spawn(async move { p.chat("卡住的请求").run().await.map(|o| o.text) })
        };
        wait_until_busy(&p).await;
        // 再等一会儿：让它真的进到 HTTP 请求里（假端点不回话 → 会一直卡着）。
        // 这条断言是关键——否则测到的只是「回合开头那次取消检查」，不是**在飞打断**。
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(!task.is_finished(), "请求应当仍卡在端点那里");

        p.cancel();
        let got = tokio::time::timeout(std::time::Duration::from_secs(10), task)
            .await
            .expect("stop() 之后必须很快返回（不然就是取消没落到会话上）")
            .expect("任务不该 panic");
        assert!(matches!(got, Err(Error::Cancelled)), "{got:?}");

        // 会话被归还（RAII），而且下一回合能继续用（`stop` 不是粘滞的）
        assert!(p.try_history().is_ok(), "stop 之后会话要还回来");
        assert!(
            p.is_cancelled(),
            "stop 之后处于“停”的状态（下一次 chat 会把它复位）"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 同一条会话同一时刻只跑一条对话流：第二条立刻 `Busy`（不排队、不静默串行）。
    #[tokio::test]
    async fn second_chat_gets_busy_while_the_first_runs() {
        let dir = std::env::temp_dir().join(format!("pie-busy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = pie_at(&hanging_endpoint(), &dir)
            .at(&dir.join("ws-busy"))
            .unwrap();

        let first = {
            let p = p.clone();
            tokio::spawn(async move { p.chat("第一条").run().await.map(|o| o.text) })
        };
        wait_until_busy(&p).await;
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(!first.is_finished(), "第一条应当还卡在请求里");

        // `p.clone()` 是同一段对话的另一个入口 → 撞上 Busy
        match p.chat("第二条").run().await {
            Err(Error::Busy) => {}
            other => panic!("应当 Busy，实际：{:?}", other.map(|o| o.text)),
        }

        p.cancel();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(10), first).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `p.cancel()` 传得到子任务（子会话共享同一个取消信号）→ 在飞的 spawn 整批收场。
    #[tokio::test]
    async fn cancel_propagates_to_spawned_children() {
        let dir = std::env::temp_dir().join(format!("pie-spawn-cancel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = pie_at(&hanging_endpoint(), &dir);

        let batch = {
            let p = p.clone();
            tokio::spawn(async move {
                p.spawn(vec!["a", "b", "c"])
                    .concurrency(3)
                    .map(|child, s| async move {
                        child
                            .chat(format!("为 {} 干活", s.id))
                            .await
                            .map(|o| o.text)
                    })
                    .collect_samples()
                    .await
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        assert!(!batch.is_finished(), "子任务应当还卡在请求里");

        p.cancel();
        let rows = tokio::time::timeout(std::time::Duration::from_secs(10), batch)
            .await
            .expect("取消后必须很快返回（子任务真的被打断了）")
            .expect("批本身不该 panic")
            .expect("批本身跑完");
        assert!(
            rows.is_empty(),
            "被取消的子任务按 Keep 策略丢掉，实际 {} 条",
            rows.len()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `Inherit::Brief` 的**同前缀**性质：同一份 brief 派出的子任务，system prompt 逐字节相同
    /// （brief 段对所有子任务一致，每条不同的东西只该出现在最后那句 prompt 里）。
    #[test]
    fn brief_children_share_the_same_system_prompt() {
        let pie = pie();
        let brief = Brief::new("## 规则\n每条 task 必须有失败模式。");
        let a = pie.fork(Inherit::Brief(&brief), Name::Auto).expect("a");
        let b = pie.fork(Inherit::Brief(&brief), Name::Auto).expect("b");
        // 比 **addendum 那一节**（brief 就落在那儿），不比整份：整份里还有 `runtime`（cwd），
        // 而别的用例会改进程 cwd —— 那样这条断言会在并行跑时偶发失败。
        let addendum = |p: &Pie| {
            p.system_sections()
                .into_iter()
                .find(|(name, _)| name == crate::config::ADDENDUM)
                .map(|(_, text)| text)
                .unwrap_or_default()
        };
        assert_eq!(
            addendum(&a),
            addendum(&b),
            "同一份 brief → 同一段 addendum（同前缀 → 缓存命中）"
        );
        assert!(addendum(&a).contains("每条 task 必须有失败模式"));
        // 与没有 brief 的会话确实不同（brief 真的进去了），且父会话不受影响
        let plain = pie.build_session(&pie.inner.config, None);
        assert_ne!(
            a.history()[0].content_text(),
            plain.messages[0].content_text()
        );
        assert!(pie.history().is_empty(), "父不该被 fork 影响");
    }

    /// 经验包快照：`<子会话>/brief/<sha8>.md`（内容寻址 → 同版 brief 的子任务共享一个文件），
    /// `Sample.brief` 报出 sha —— 产物因此能回答"是哪版经验生成的"。
    #[tokio::test]
    async fn brief_snapshot_is_written_and_reported() {
        let dir = std::env::temp_dir().join(format!("pie-brief-sha-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let brief = Brief::new("规则：场景必须含失败模式");
        let (url, _seen) = seq_endpoint(&["R0"]);
        let pie = pie_at(&url, &dir)
            .at(&dir.join("ws-brief-p"))
            .expect("建父会话");

        let rows = pie
            .spawn(vec!["a"])
            .brief(brief.text())
            .map(|child, s| async move {
                child
                    .chat(format!("为 {} 做 task", s.id))
                    .await
                    .map(|o| o.text)
            })
            .collect_samples()
            .await
            .expect("一条子任务");
        let row = &rows[0];
        let sha = row.brief.clone().expect("应当报出 brief sha");
        assert_eq!(sha.len(), 8, "{sha}");
        let child_dir = row.session_dir.clone().expect("子会话应当落盘");
        let snap = child_dir.join("brief").join(format!("{sha}.md"));
        assert!(snap.exists(), "缺快照：{}", snap.display());
        assert!(std::fs::read_to_string(&snap).unwrap().contains("失败模式"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `brief()`：没有历史就没有可蒸馏的东西。
    #[tokio::test]
    async fn brief_needs_history() {
        let pie = pie();
        assert!(matches!(pie.brief(500).await, Err(Error::NoConv)));
    }

    /// `then` 收 async 闭包（`|pie, r| async move { … }`），也收"立刻完成"的 future。
    #[tokio::test]
    async fn then_accepts_async_and_ready_closures() {
        let (url, _seen) = seq_endpoint(&["tick", "done"]);
        let dir = std::env::temp_dir().join(format!("pie-then-forms-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pie = pie_at(&url, &dir);
        let out = pie
            .chat("扩")
            .then(|_, r| {
                std::future::ready(if r.answer == "done" {
                    None
                } else {
                    Some("扩".to_string())
                })
            })
            .max_turns(6)
            .await
            .unwrap();
        assert_eq!(out.texts, vec!["tick", "done"]);
        let _ = std::fs::remove_dir_all(&dir);
    }
    /// 含 `then` 的链必须配 `.max_turns(n)`（循环体没有上限就是死循环）——
    /// 这个检查在租会话**之前**，不留下空会话。
    #[tokio::test]
    async fn then_requires_a_turn_cap() {
        let pie = pie();
        match pie
            .chat("再扩")
            .then(|_, r| std::future::ready(Some(format!("{}", r.answer))))
            .run()
            .await
        {
            Err(Error::Args(m)) => assert!(m.contains("max_turns"), "{m}"),
            other => panic!("应当拒掉，实际：{:?}", other.map(|o| o.texts)),
        }
        assert_eq!(pie.session_id(), None);
    }
}
