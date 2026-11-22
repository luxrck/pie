//! SDK 入口：**`Pie`**（配置 + 共享资源的根）、**`Llm`**（单次调用句柄）、
//! **`Agent`**（一条任务的会话）与 **`Batch`**（一批样本流过若干阶段）。
//!
//! ```text
//! Pie        配置 / Storage / LlmClient / Cancel / 记账  ← 你只需要建一次
//!  ├ Llm     一次模型调用：text / chat / json / choose / yes / complete / stream
//!  ├ Agent   一条任务的会话（工具循环 + 历史）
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
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};

use crate::cancel::Cancel;
use crate::config::Config;
use crate::llm::{
    LlmClient, LlmError, LlmResult, Message, RequestOptions, ToolCall, Usage, UsageTracker,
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

// ---------------------------------------------------------------- 中间层（给 Session 用）

/// 把 tape / 缓存接进 **`Session`** 的模型调用（`Agent` 与 `Pie::session` 都走这条）。
///
/// 指纹与 `Llm` 那边**同一套**（[`tape_key`]），所以 `pie.llm()` 录下来的东西，`agent` 也能回放。
struct Interceptor {
    inner: Arc<Inner>,
}

impl fmt::Debug for Interceptor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Interceptor")
            .field("tape", &self.inner.tape.is_some())
            .field("cache", &self.inner.cache)
            .finish()
    }
}

impl Interceptor {
    fn key(&self, call: &crate::llm::ModelCall<'_>) -> String {
        tape_key(
            call.model,
            call.effort,
            call.messages,
            call.max_tokens,
            call.temperature,
            call.json,
        )
    }
}

impl crate::llm::ChatIntercept for Interceptor {
    fn lookup(&self, call: &crate::llm::ModelCall<'_>) -> Option<LlmResult> {
        let hit = self.inner.lookup_with(&self.key(call), &self.inner.cache)?;
        Some(LlmResult {
            content: Some(hit.content),
            tool_calls: hit.tool_calls,
            usage: hit.usage,
            reasoning_content: hit.reasoning,
        })
    }

    fn record(&self, call: &crate::llm::ModelCall<'_>, result: &LlmResult) {
        let reply = TapeReply {
            content: result.content.clone().unwrap_or_default(),
            reasoning: result.reasoning_content.clone(),
            tool_calls: result.tool_calls.clone(),
            usage: result.usage.clone(),
        };
        self.inner
            .store_with(&self.key(call), &self.inner.cache, &reply);
    }
}

// ---------------------------------------------------------------- 缓存策略

/// 模型结果的**本地缓存**：同一次调用（模型 + 消息 + 参数全同）第二次起直接读盘。
///
/// 和 tape 的区别：tape 是**测试替身**（缺记录就报错，绝不联网）；缓存是**性能设施**
/// （没命中就真跑，然后把结果写下来）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Cache {
    /// 不读也不写（**默认**——库不该默默用旧答案；批量跑时显式打开）。
    #[default]
    Off,
    /// `<数据根>/cache/llm/<指纹>.json`（与会话、图片共用同一个数据根）。
    Storage,
    /// 自定义目录（测试、或把缓存放到内存盘）。
    Dir(PathBuf),
}

impl Cache {
    fn dir(&self, storage_root: &Path) -> Option<PathBuf> {
        match self {
            Self::Off => None,
            Self::Storage => Some(storage_root.join("cache").join("llm")),
            Self::Dir(p) => Some(p.clone()),
        }
    }
}

/// 命中计数（tape 回放 / 缓存命中各一个）——`usage().calls` 是「总次数」，
/// 这两个是其中的子集，用于回答「这次到底花没花钱」。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Hits {
    pub tape: u64,
    pub cache: u64,
}

// ---------------------------------------------------------------- 一次调用的参数

/// `Llm` 的**按次覆盖**（不改 `Pie` 的默认值）。
///
/// 字段全公开（和 `ChatRequest` 一个风格），同时给链式 setter：
/// ```
/// # use pie::LlmOptions;
/// let o = LlmOptions::new().model("deepseek-chat").temperature(0.2).max_tokens(64);
/// ```
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LlmOptions {
    /// 用哪个模型（`None` = 客户端默认，即配置里的 `model`）。
    pub model: Option<String>,
    /// 采样温度（`None` = 不发这个字段，后端用它自己的默认）。
    pub temperature: Option<f32>,
    /// 输出上限（`None` = 客户端/后端默认）。
    pub max_tokens: Option<i64>,
    /// 思考深度：`None` = 用客户端（配置）的值；`"none"` / `"off"` / 空串 = **关掉思考**。
    /// 可用档位见 [`crate::config::THINKING_LEVELS`]（`low` / `medium` / `high` / `max` …）。
    pub reasoning_effort: Option<String>,
    /// 要求合法 JSON（`json::<T>()` 自己会开，手写 `complete` 时想开就设它）。
    pub json: bool,
    /// 按次覆盖缓存策略（`None` = 跟 `Pie::cache` 的默认；`Some(Cache::Off)` = 这一次别用缓存）。
    pub cache: Option<Cache>,
}

impl LlmOptions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn model(mut self, id: impl Into<String>) -> Self {
        self.model = Some(id.into());
        self
    }

    pub fn temperature(mut self, t: f32) -> Self {
        self.temperature = Some(t);
        self
    }

    pub fn max_tokens(mut self, n: i64) -> Self {
        self.max_tokens = Some(n);
        self
    }

    pub fn reasoning_effort(mut self, level: impl Into<String>) -> Self {
        self.reasoning_effort = Some(level.into());
        self
    }

    pub fn json(mut self) -> Self {
        self.json = true;
        self
    }

    /// 按次改缓存策略（`Cache::Off` = 这一次既不读也不写）。
    pub fn cache(mut self, cache: Cache) -> Self {
        self.cache = Some(cache);
        self
    }
}

/// 一次请求的完整描述（`Llm::complete` 用；日常那几个便捷方法都是它的预设）。
#[derive(Debug, Clone, Default)]
pub struct ChatRequest {
    pub messages: Vec<Message>,
    /// OpenAI 形状的工具定义；给了会拿到 `tool_calls`（**不**跑工具循环 —— 那是 `Agent`）。
    pub tools: Vec<Value>,
    pub temperature: Option<f32>,
    pub max_tokens: Option<i64>,
    /// 同 [`LlmOptions::reasoning_effort`]：`None` = 用句柄的（再退到配置）；`"none"` = 关掉。
    pub reasoning_effort: Option<String>,
    pub json: bool,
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
    usage: Mutex<UsageTracker>,
    /// `Some` = **只回放**，不联网（离线跑批/单测）。
    tape: Option<Arc<Tape>>,
    /// `Some` = 跑完把结果追加到这个文件（配合 `tape` 就是「录一次，之后回放」）。
    record: Option<PathBuf>,
    /// 缓存策略（`Pie::cache()` 设；`Off` = 不读不写）。
    cache: Cache,
    /// 命中计数（tape / cache）——`usage().calls` 的子集。
    hits: Arc<HitsCounter>,
    /// 单回合最多几步（`Pie::max_steps` 设；`None` = 不限，跟随 `Session::aturn` 口径）。
    max_steps: Option<usize>,
    /// 同一批 `tool_call` 是否并发（`Pie::parallel_tools` 设；`None` = 跟随配置）。
    parallel_tools: Option<bool>,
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
    /// **停这一支**的信号（`Pie::cancel()`）：`p.cancel()` 之后
    /// 在飞的回合被打断、本链后续回合不再跑；**下一次 `chat` 从复位状态开始**（不粘滞、无需复位接口）。
    halt: Cancel,
    /// 上游（父）的信号：派生时从父拿一份，**只读**。父停 → 这一支跟着停；这一支停 → 父不动。
    upstream: Option<Cancel>,
    /// `Pie::on` 注册的监听者**在这里长活**：调用方把返回的凭据丢了也不会静默退订
    /// （以前 TUI 得靠一个字段专门“留着它”，就是这个坑）。
    subs: Arc<Mutex<Vec<crate::event::Subscription>>>,
    /// 这条会话的**落盘 id**（`None` = ephemeral）。派生出的子任务用它拼 `<父>/children/<key>`。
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

#[derive(Debug, Default)]
struct HitsCounter {
    tape: std::sync::atomic::AtomicU64,
    cache: std::sync::atomic::AtomicU64,
}

impl HitsCounter {
    fn snapshot(&self) -> Hits {
        use std::sync::atomic::Ordering;
        Hits {
            tape: self.tape.load(Ordering::Relaxed),
            cache: self.cache.load(Ordering::Relaxed),
        }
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
                usage: Mutex::new(UsageTracker::default()),
                tape: None,
                record: None,
                cache: Cache::default(),
                hits: Arc::new(HitsCounter::default()),
                max_steps: None,
                parallel_tools: None,
                // **默认流式**（2026-11-22 改）：`timeout_seconds` 是「等不到数据」的上限，
                // 流式下每来一块就重置（思考/正文增量、慢链路都不会被误杀）；非流式是
                // “算完才发”，长回答只能靠调大 timeout。程序化调用多读一遍 SSE 而已。
                stream: true,
                tools: None,
                session: Slot::empty(),
                halt: Cancel::default(),
                upstream: None,
                subs: Arc::new(Mutex::new(Vec::new())),
                persist_id: None,
            }),
        })
    }

    /// 挂上**回放**：之后所有模型调用**不联网**，按 (模型, 消息, 参数) 的指纹查表。
    ///
    /// 与 [`Pie::recording`] 的区别：录制是「真跑 + 记下来」，回放是「只查表」。
    pub fn tape(self, path: impl AsRef<Path>) -> Result<Self> {
        let tape = Tape::load(path.as_ref())?;
        Ok(Self {
            inner: Arc::new(self.inner.with_tape(Some(Arc::new(tape)))),
        })
    }

    /// 让这个 `Pie` 把每次成功调用追加到 `path`（jsonl）。之后可以拿同一个文件回放。
    pub fn recording(self, path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        Ok(Self {
            inner: Arc::new(self.inner.with_record(Some(path))),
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

    /// 缓存策略（返回新 `Pie`）：`Cache::Storage` 把结果写到 `<数据根>/cache/llm/`。
    ///
    /// 默认 [`Cache::Off`]——库不该默默拿旧答案；批量跑/反复调参时显式打开。
    pub fn cache(self, cache: Cache) -> Self {
        let mut inner = self.inner.with_config_edit(|_| {});
        inner.cache = cache;
        Self {
            inner: Arc::new(inner),
        }
    }

    /// 命中计数：`tape`（回放）/ `cache`（本地缓存）。`usage().calls` 是总次数。
    pub fn hits(&self) -> Hits {
        self.inner.hits.snapshot()
    }

    // ---------------------------------------------------------------- 派生

    /// 给会话装上 tape/cache 的中间层（没开就原样返回）。
    fn attach_intercept(&self, session: Session) -> Session {
        match self.inner.interceptor() {
            Some(i) => session.intercept_with(i),
            None => session,
        }
    }

    /// 一次调用句柄（默认用配置里的模型；可用 `model` / `options` 覆盖）。
    ///
    /// 要换模型/温度/长度，在句柄上盖一层：`pie.llm().model("deepseek-chat")` 或
    /// `pie.llm().options(LlmOptions::new().temperature(0.2))`——**不给 `llm()` 加参数**，
    /// 免得出现 `llm(None)` 这种「`None` 表示默认」的哨兵写法。
    pub fn llm(&self) -> Llm {
        Llm {
            pie: Arc::clone(&self.inner),
            opts: LlmOptions::default(),
        }
    }

    /// **内置**工具集（`read` / `edit` / `writ` / `bash` / `repl`），私有参数从配置注入。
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
    pub fn cancelled(&self) -> bool {
        self.inner.cancelled()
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
    /// 现建一条**不落盘**的会话（`chat` 遇到空槽时用）。
    fn build_ephemeral(&self) -> Session {
        let s = Session::ephemeral(
            &self.inner.config,
            (*self.inner.client).clone(),
            self.resolved_tools(),
        );
        self.attach_intercept(s)
    }

    /// 建一条会话（`dir = None` → 时间戳目录，落盘）。
    ///
    /// `config` 显式给：`at(ws)` 要用**带 workspace 的那份** config 建会话（system prompt 按它拼）；
    /// 其余调用点传 `&self.inner.config` 即可。
    fn build_session(&self, config: &Config, dir: Option<&Path>) -> Session {
        let s = Session::new(
            config,
            dir,
            (*self.inner.client).clone(),
            self.resolved_tools(),
        );
        self.attach_intercept(s)
    }

    /// 租会话；槽是空的就现建一条 ephemeral（所以 `p.chat(..)` 不用先 `persist`）。
    fn lease(&self) -> Result<Leased<'_>> {
        let mut slot = self.inner.session.lock().unwrap_or_else(|e| e.into_inner());
        match &*slot {
            Slot::Busy => return Err(Error::Busy),
            Slot::Empty => *slot = Slot::Live(Box::new(self.build_ephemeral())),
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

    /// **在 workspace `ws` 里开一条新会话**：上下文与落点都归 `ws`。
    ///
    /// - **workspace = `ws`**：`MEMORY.md` / `AGENTS.md` / `SYSTEM.md` 从这儿取（**不往上找**）；
    /// - **会话落 `ws/.pie_session/`**（`session.jsonl` / `children/` / `context/` / `windows/` 都在里面）；
    /// - `ws/.pie_session/` **已经有会话** → 报错（不覆盖别人的历史；要接着跑用 [`Pie::load`]）；
    /// - 这条 `Pie` **已经有会话**（`chat` / `fork` / `load` 过）→ 报错（要新的一条就 `fork(..)`）。
    ///
    /// ⚠ 返回的是**新** `Pie`（会话槽是新的）；原来的 `Pie` 仍指向它自己那条。
    pub fn at(self, ws: &Path) -> Result<Self> {
        let dir = ws.join(SESSION_DIR);
        if dir.join(crate::entry::FILE).exists() || dir.join("messages.jsonl").exists() {
            return Err(Error::Args(format!(
                "{} 里已经有一条会话了（{}）：要接着跑用 `.load(..)`，要开新的就换个 workspace",
                ws.display(),
                dir.display()
            )));
        }
        let mut inner = self
            .inner
            .with_config_edit(|c| c.workspace = Some(ws.to_path_buf()));
        // 槽非空 → `at` 不是“换身份”（那是删掉的 `persist` 的旧行为）：要新的一条就 fork 一个新的 Pie
        {
            let slot = inner.session.lock().unwrap_or_else(|e| e.into_inner());
            match &*slot {
                Slot::Busy => return Err(Error::Busy),
                Slot::Live(_) => {
                    return Err(Error::Args(
                        "这条 Pie 已经有会话了：要另开一条就 `fork(..)`，要接旧的用 `load(..)`"
                            .to_string(),
                    ));
                }
                Slot::Empty => {}
            }
        }
        let mut session = self.build_session(&inner.config, Some(&dir));
        // 会话 id 用 workspace 的目录名：否则所有项目本地会话都叫 `.pie_session`
        // （`p.session_id()` / 子会话的 `header.parent.session` 全靠它）
        session.log.header.id = ws
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| SESSION_DIR.to_string());
        inner.session = Arc::new(Mutex::new(Slot::Live(Box::new(session))));
        inner.persist_id = Some(dir.display().to_string());
        let (halt, upstream) = inner.fork_halt();
        inner.halt = halt;
        inner.upstream = upstream;
        Ok(Self {
            inner: Arc::new(inner),
        })
    }

    /// **接上 `ws` 里那条会话**（历史 / 用量 / 压缩记录都从盘上恢复），workspace = `ws`。
    ///
    /// 会话目录是 `ws/.pie_session/`；不存在 / 读不出来 → `Args` 错（不静默建一条空会话）。
    /// system prompt 按 `ws` 重建（历史里那份会过时）。
    pub fn load(self, ws: &Path) -> Result<Self> {
        let dir = ws.join(SESSION_DIR);
        let mut inner = self
            .inner
            .with_config_edit(|c| c.workspace = Some(ws.to_path_buf()));
        let tools = Registry::new(inner.config.tool_defaults());
        let session = Session::load(&dir, &inner.config, (*inner.client).clone(), tools)
            .map_err(|e| Error::Args(format!("恢复会话失败（{}）：{e}", dir.display())))?;
        let session = match self.inner.interceptor() {
            Some(i) => session.intercept_with(i),
            None => session,
        };
        inner.session = Arc::new(Mutex::new(Slot::Live(Box::new(session))));
        inner.persist_id = Some(dir.display().to_string());
        let (halt, upstream) = inner.fork_halt();
        inner.halt = halt;
        inner.upstream = upstream;
        Ok(Self {
            inner: Arc::new(inner),
        })
    }

    /// **打开 `ws` 的会话**：有就接上（[`Pie::load`]），没有就开一条（[`Pie::at`]）。
    ///
    /// 脚本 / 服务里的日常入口（不关心“是不是第一次”）；要**断言**状态就用
    /// `at`（必须还没有）/ `load`（必须已经有）—— 那两条会把不期望的状态当场报出来。
    pub fn open(self, ws: &Path) -> Result<Self> {
        let dir = ws.join(SESSION_DIR);
        if dir.join(crate::entry::FILE).exists() || dir.join("messages.jsonl").exists() {
            self.load(ws)
        } else {
            self.at(ws)
        }
    }

    /// 扇出一批**子任务**（每条一个独立会话）：`prompt` / `each` 决定每条跑什么，
    /// [`Inherit`] 决定上下文前缀，`budget` 是硬上限。
    ///
    /// 与 [`Pie::batch`] 的分工：`batch` 变换**数据**（无上下文），`spawn` 派生**任务**。
    ///
    /// ```
    /// # async fn demo(p: pie::Pie) -> Result<(), pie::Error> {
    /// let rows = p
    ///     .spawn(vec!["s1", "s2"])
    ///     .prompt("为场景 {id} 合成 3 条 task")
    ///     .concurrency(4)
    ///     .budget(pie::Budget::default().steps_per_child(20))
    ///     .await?;
    /// assert_eq!(rows.len(), 2);
    /// # Ok(()) }
    /// ```
    pub fn spawn<T, S: Source<T> + Send + 'static>(&self, src: S) -> Spawn<'_, T, S> {
        Spawn {
            pie: self,
            src,
            spec: None,
            inherit: Inherit::None,
            concurrency: DEFAULT_CONCURRENCY,
            on_error: ErrorPolicy::Keep,
            budget: Budget::default(),
            tools: None,
            progress: None,
        }
    }

    /// 派生**一条独立对话**（子任务用）：`Inherit` 决定它的上下文前缀。
    ///
    /// - `Inherit::None`：空历史（最便宜，≡ 以前的 `new_session()`）；
    /// - `Inherit::Brief(b)`：把经验包拼进 system prompt 末尾（子任务之间前缀相同 → 缓存命中）；
    /// - `Inherit::Forked`：复制父对话的历史（只留 user/assistant 文本；system 与工具消息不进）。
    ///
    /// 接收者是 `&self`（**派生**语义：父继续可用）；只有 `Forked` 会失败（父会话正忙 → `Busy`）。
    /// 要给它一个身份/落盘目录，接 `.persist(Some(id))` —— 但那会让它变成“子会话”。
    pub fn fork(&self, how: Inherit<'_>) -> Result<Self> {
        let key = format!(
            "fork-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0)
        );
        self.fork_owned(&how.owned(), &key)
    }

    /// 当前会话**自己**的用量（没会话 → `None`）。
    pub fn session_usage(&self) -> Option<UsageTracker> {
        self.with_session(|s| s.usage.clone())
    }

    /// 这条会话是不是落了盘（`persist` / `resume` / 派生出的子会话 → `true`）。
    pub fn has_persisted_session(&self) -> bool {
        self.inner.persist_id.is_some()
    }

    /// 从**当前对话**蒸馏一份经验包（`Inherit::Brief` 的输入）。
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
            self.llm().text(prompt).await?.trim().to_string(),
        ))
    }

    /// 派生（内部版）：`key` 决定子会话目录名。
    fn fork_owned(&self, how: &OwnedInherit, key: &str) -> Result<Self> {
        let brief = match how {
            OwnedInherit::Brief(t) => Some(t.clone()),
            _ => None,
        };
        let mut inner = self.inner.with_config_edit(|c| {
            if let Some(b) = &brief {
                // 位置正好：`build_system_prompt` 把它插在「记忆之后、运行时状态之前」，
                // 对所有子任务逐字节相同 → 前缀缓存靠它命中
                c.append_system_prompt.push(b.clone());
            }
        });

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
        // 前提是父真有落盘目录（ephemeral 的父没文件可指 → 退化成内联复制）。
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

        // 落点：父**真有会话目录**时 → `<父目录>/children/<key>`（作为主会话的附件，不是正式会话）。
        //
        // ⚠ 必须从**父的真实目录**算，不能把路径拼成 `"父/children/key"` 再交给 `Session::new`：
        // 相对路径会落到 cwd（跑出数据根）——踩过一次。
        let dir = self
            .session_dir()
            .map(|parent| parent.join("children").join(sanitize_key(key)));

        let tools = inner
            .tools
            .clone()
            .unwrap_or_else(|| Registry::new(inner.config.tool_defaults()));
        let mut session = match &dir {
            Some(dir) => Session::new(
                &inner.config,
                Some(dir.as_path()),
                (*inner.client).clone(),
                tools,
            ),
            None => Session::ephemeral(&inner.config, (*inner.client).clone(), tools),
        };
        // 标上父会话：header 的 `parent` 一非空，`pie -r` 就不会把子会话当成“最新的主会话”抢走
        // （`session::sessions_by_recency` 里就靠这条过滤）。
        session.parent = self.session_id();
        session.log.header.parent = self
            .session_id()
            .map(|session| crate::entry::Parent { session });
        // 经验包快照：落到子会话目录里一份（内容寻址 → 同一版 brief 的 N 个子任务天然共享一个文件），
        // header 里只留 sha + 相对路径 —— 于是"这条产物是哪版经验生成的"可追溯。
        if let (Some(text), Some(dir)) = (&brief, &dir) {
            let sha = Brief::new(text.clone()).sha().to_string();
            let brief_dir = dir.join("brief");
            let path = brief_dir.join(format!("{sha}.md"));
            if let Err(e) = std::fs::create_dir_all(&brief_dir)
                .and_then(|()| std::fs::write(&path, text.as_bytes()))
            {
                crate::log::warn(format!(
                    "[warn] brief 快照没写下去（{}）：{e}",
                    path.display()
                ));
            } else {
                session.log.header.brief = Some(crate::entry::BriefRef {
                    sha,
                    path: PathBuf::from("brief").join(path.file_name().unwrap_or_default()),
                });
            }
        }
        session = match self.inner.interceptor() {
            Some(i) => session.intercept_with(i),
            None => session,
        };
        // 拼上父前缀（fork 点或内联复制——都是 `fork_delta` 的内部两份支）：
        // 父历史只留在父文件里一份（能指到父文件时）
        session.fork_delta(&seeded, fork_point);
        // `Forked` 的**前缀一致性**（前缀缓存能不能命中的前提）：子会话的 system prompt 必须与父
        // 逐字节相同 —— 否则「复制了父历史」也只付全价。不一致就大声说出来（不 panic：那是成本问题，
        // 不是正确性问题）。
        if matches!(how, OwnedInherit::Forked)
            && let (Some(child_sys), Ok(parent_history)) = (
                session.messages.first().map(|m| m.content_text()),
                self.try_history(),
            )
            && let Some(parent_sys) = parent_history.first().map(|m| m.content_text())
            && child_sys != parent_sys
        {
            crate::log::warn(
                "[warn] Forked 子会话的 system prompt 与父不一致（前缀缓存会失效）；\
                 检查 fork 前后有没有改过配置（model/effort/tools/append_system_prompt）"
                    .to_string(),
            );
        }
        inner.session = Arc::new(Mutex::new(Slot::Live(Box::new(session))));
        inner.persist_id = dir
            .as_ref()
            .and_then(|d| d.file_name())
            .map(|n| n.to_string_lossy().into_owned());
        let (halt, upstream) = inner.fork_halt();
        inner.halt = halt;
        inner.upstream = upstream;
        Ok(Self {
            inner: Arc::new(inner),
        })
    }

    /// 一条**独立**、**无血缘**的 `Pie`：同配置、空会话槽、不落 children。
    ///
    /// **内部专用**：对外派生只有 [`Pie::fork`]（`fork(Inherit::None)` 就是这件事）。
    /// `batch` 每条样本的执行体用它——那条路径上一律不能建 `children/` 目录。
    pub(crate) fn detached(&self) -> Self {
        let mut inner = self.inner.with_config_edit(|_| {});
        inner.session = Slot::empty();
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
    pub fn chat<'a>(&self, text: impl Into<String>) -> Chat<'a> {
        Chat::new(self.clone()).chat(text)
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

    /// 落盘目录（`persist` / `resume` / 派生出的子会话才有）。
    pub fn persist_dir(&self) -> Option<PathBuf> {
        self.has_persisted_session()
            .then(|| self.session_dir())
            .flatten()
    }

    /// 历史快照（会话正忙时返回空 —— 回合期间读不到，UI 一律看事件）。
    ///
    /// 要区分“忙”和“根本还没有会话”用 [`Pie::try_history`]。
    pub fn history(&self) -> Vec<Message> {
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
    pub fn session_id(&self) -> Option<String> {
        self.with_session(|s| {
            // header 里那个 id 才是会话的“名字”：项目本地会话的目录一律叫 `.pie_session`，
            // 拿目录名当 id 会让所有项目都同名（`Pie::at` 建会话时写的是 workspace 的目录名）。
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

    /// 当前会话的目录；还没会话 → `None`。
    pub fn session_dir(&self) -> Option<PathBuf> {
        self.with_session(|s| s.path.clone())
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

/// 一次对话：**惰性**队列。`chat` / `then` 只入队，`run()`（或 `.await`）才真跑。
///
/// 借用的是 `&Pie`（不是 `&mut`），所以“攒一次跑一次”和“逐次跑”两种写法都成立；
/// 同时只有一条对话流能拿到会话（另一条会拿到 [`Error::Busy`]）。
pub struct Chat<'a> {
    /// **持有**一份 `Pie`（克隆很便宜，共享同一个会话槽）——不是借用：
    /// 于是 `p.chat(..)` 之后 `p` 立刻可用，可以接 `p.clone().tools(..).chat(..)` 这种。
    /// `'a` 只约束链上的闭包（`then` / `until` / `on_turn` 还能借用局部变量）。
    pie: Pie,
    steps: Vec<ChatStep<'a>>,
    until: Option<Box<dyn Fn(Round) -> Pin<Box<dyn Future<Output = bool> + Send>> + Send + 'a>>,
    max_turns: Option<usize>,
    max_steps: Option<usize>,
    parallel_tools: Option<bool>,
    on_turn: Option<Box<dyn FnMut(&Round) + Send + 'a>>,
}

/// 队列里的一步（名字不叫 `Step`：那个名字已经是 `Batch` 流水线的公开类型）。
enum ChatStep<'a> {
    /// 原样发出去的一句。
    Text(String),
    /// 用**上一轮答复**算出下一句（同步闭包：不要在里头发起模型调用）。
    Next(Box<dyn Fn(&str) -> String + Send + 'a>),
    /// 换工具集（**从这一步起**生效；不消耗回合）。
    Tools(Registry),
}

/// 一轮的**只读快照**（给 `Chat::until` / `on_turn` 看）。
///
/// 为什么不把 `Chat` 本身交给谓词：它存在 `Chat` 里，自引用 Rust 不允许；而且 `run` 每轮都在
/// 推进游标，把 `Chat` 交出去等于允许谓词**改调度**（`until` 必须配 `max_turns` 这类不变量就没了）。
/// 谓词真正需要的只有三样：第几轮、之前的答复、这一轮的答复。
///
/// 字段是**拥有**的（`String` / `Vec<String>`）：异步谓词返回的 future 要能跑出 `run` 的局部，
/// 借用 `&str` 就连 `Send + 'static` 都不满足。每轮 clone 一次的成本相对一次模型调用可忽略。
#[derive(Clone, Debug, Default)]
pub struct Round {
    /// 第几轮（1 起）。
    pub round: usize,
    /// 到目前为止的答复（含本轮）。
    pub texts: Vec<String>,
    /// 本轮的答复（= `texts.last()`；空队列里是空串）。
    pub last: String,
}

/// `until` 的判据结果：`bool`（同步）或产出 `bool` 的 future（异步）。
///
/// 这样 `until` 只有一个名字：闭包返回 `bool` 就是同步，返回 future 就是异步。
pub trait Verdict: Send + 'static {
    fn verdict(self) -> Pin<Box<dyn Future<Output = bool> + Send>>;
}

impl Verdict for bool {
    fn verdict(self) -> Pin<Box<dyn Future<Output = bool> + Send>> {
        Box::pin(std::future::ready(self))
    }
}

/// 异步谓词需要自己 `Box::pin` 一下（`|r| Box::pin(async move { … })`）。
/// 为什么不 blanket 实现 `F: Future<Output = bool>`：那会和 `impl Verdict for bool` 冲突
/// （Rust 不做“`bool` 不会实现 `Future`”的否定推理），所以只给 `Pin<Box<_>>` 实现。
impl<F> Verdict for Pin<Box<F>>
where
    F: Future<Output = bool> + Send + 'static,
{
    fn verdict(self) -> Pin<Box<dyn Future<Output = bool> + Send>> {
        self
    }
}

/// `until(..)` 能吃的三种：`"子串"` / 同步闭包 / 异步闭包。
pub trait IntoUntil {
    fn into_until(self) -> Box<dyn Fn(Round) -> Pin<Box<dyn Future<Output = bool> + Send>> + Send>;
}

impl IntoUntil for &str {
    fn into_until(self) -> Box<dyn Fn(Round) -> Pin<Box<dyn Future<Output = bool> + Send>> + Send> {
        let needle = self.to_string();
        Box::new(move |r: Round| Box::pin(std::future::ready(r.last.contains(&needle))))
    }
}

impl IntoUntil for String {
    fn into_until(self) -> Box<dyn Fn(Round) -> Pin<Box<dyn Future<Output = bool> + Send>> + Send> {
        Box::new(move |r: Round| Box::pin(std::future::ready(r.last.contains(&self))))
    }
}

impl<F, R> IntoUntil for F
where
    F: Fn(Round) -> R + Send + 'static,
    R: Verdict,
{
    fn into_until(self) -> Box<dyn Fn(Round) -> Pin<Box<dyn Future<Output = bool> + Send>> + Send> {
        Box::new(move |r: Round| self(r).verdict())
    }
}

/// 一条对话跑完的产物。
///
/// **不报 token**：全系统只有一个 token 口径（[`UsageTracker`] —— token 字段是**最近一次**上报值，
/// 即“当前上下文大小”，与 TUI 的 `/status` 一致）。一条链上再定义一套“累计”只会和它打架。
#[derive(Debug, Clone)]
pub struct Outcome {
    /// 每一轮的正文（按顺序）。
    pub texts: Vec<String>,
    /// 最后一轮的正文（= `texts.last()`；没有轮次时是空串）。
    pub text: String,
    /// 这条链一共问了几次模型（含 tape/缓存命中 —— 对调用方就是“问了几次”）。
    ///
    /// 记账口径（扣掉命中的**真实计费**次数、token 的“最近一次”值）一律看 `p.usage()`。
    pub steps: usize,
}

impl<'a> Chat<'a> {
    fn new(pie: Pie) -> Self {        Self {
            pie,
            steps: Vec::new(),
            until: None,
            max_turns: None,
            max_steps: None,
            parallel_tools: None,
            on_turn: None,
        }
    }

    /// 入队一句（原样发）。
    pub fn chat(mut self, text: impl Into<String>) -> Self {
        self.steps.push(ChatStep::Text(text.into()));
        self
    }

    /// 入队一步“**由上一轮答复算出来**”的输入（prompt 动态）。
    ///
    /// 三个真实用途（都是“下一句必须等上一轮产出才能写”）：
    ///
    /// ```
    /// # async fn demo(p: pie::Pie, n: usize) -> Result<(), pie::Error> {
    /// // ① 接住上一轮的原文/结论（截断、拼接）
    /// p.chat("把 seeds.jsonl 里的类别列出来")
    ///  .then(|cats| format!("按你列出的这些类别各生成 2 个场景：\n{cats}"))
    ///  .await?;
    ///
    /// // ② 闭包捕获运行时才知道的值（计数器 / 文件清单 / 配置）——这是它比固定字符串强的地方
    /// p.chat("看看已有场景")
    ///  .then(move |r| format!("再补 {n} 个，别和下面重复：{r}"))
    ///  .await?;
    ///
    /// // ③ 轻量条件分支（只看文本，不查库）
    /// p.chat("把 notes 整理一下")
    ///  .then(|r| if r.chars().count() > 4000 { "太长，压成 200 字" } else { "继续" }.to_string())
    ///  .await?;
    /// # Ok(()) }
    /// ```
    ///
    /// ⚠ 两条约束：
    ///   - 闭包是**同步**的，只该拼字符串。要查 ledger / 调模型 / 改分支 → 写回调用方，逐步 `await`。
    ///   - 它**本身不重复**，但它是“被重复的那一步”：`.then(..).until(..)` 会每轮重新算一次下一句
    ///     （`until` 的语义就是“重复最后一步到成立”）。
    pub fn then(mut self, f: impl Fn(&str) -> String + Send + 'a) -> Self {
        self.steps.push(ChatStep::Next(Box::new(f)));
        self
    }

    /// 每个**回合**结束后判定：真 → 停。语义是“**重复最后一步直到它成立**”（所以必须配 `max_turns`）。
    ///
    /// 谓词拿到的是只读快照 [`Round`]（第几轮 / 到目前为止的答复 / 本轮答复），
    /// 拿不到 `Chat` 本身。
    pub fn until(mut self, cond: impl IntoUntil) -> Self {
        self.until = Some(cond.into_until());
        self
    }

    /// 最多跑几个**回合**（= 发几句话）；队列本身更短时它不生效。
    ///
    /// 与 [`Chat::max_steps`] 分清：`turns` 是“说几句话”，`steps` 是“一个回合里调几次模型/工具”。
    pub fn max_turns(mut self, n: usize) -> Self {
        self.max_turns = Some(n);
        self
    }

    /// **从这一步起**换工具集（不消耗回合）：`p.chat(a).tools("read").chat(b)` ——
    /// `a` 用 `Pie` 的默认，`b` 用 `read`。
    ///
    /// 输入同 [`Pie::tools`]（`&str` 按 `--tools` 说明裁内置，或直接给一张 [`Registry`]）。
    /// 想“整条链都换”就别在这里写，直接用 `p.clone().tools(..).chat(..)`。
    pub fn tools(mut self, tools: impl IntoTools) -> Self {
        let reg = tools.into_tools(self.pie.inner.config.tool_defaults());
        self.steps.push(ChatStep::Tools(reg));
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
    pub async fn run(self) -> Result<Outcome> {
        // 一条链一个进度 key：同一个 key 的 `progress` 会**就地刷新一行**，
        // 链跑完（成功/失败/取消）再 `progress_done` 收掉它。
        let key = format!("chat-{}", {
            static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        });
        let out = self.run_with(&key).await;
        // 成功**不打链尾那一行**：上一轮自己那行已经把「几 steps、花多久、收没收敛」说完了；
        // 只有出错时才需要单独一行（那一行本来就没地方写原因）。
        if let Err(e) = &out {
            crate::log::line(format!("[chat] ✗ {e}"));
        }
        out
    }

    async fn run_with(mut self, key: &str) -> Result<Outcome> {
        if self.steps.is_empty() {
            return Err(Error::Args(
                "chat：队列是空的（先 `.chat(..)` / `.then(..)`）".to_string(),
            ));
        }
        // 调度纪律：`until` 意味着“**重复最后一步**直到它成立” → 必须有停机兑底
        if self.until.is_some() && self.max_turns.is_none() {
            return Err(Error::Args(
                "chat: `.until(..)` 会重复最后一步，必须配 `.max_turns(n)`（否则一定死循环）"
                    .to_string(),
            ));
        }
        // `until` 之后的 `.tools(..)` 永远轮不到（循环不前进）→ 早点吵，别让用户以为生效了
        if self.until.is_some()
            && let Some(at) = self
                .steps
                .iter()
                .rposition(|s| !matches!(s, ChatStep::Tools(_)))
            && self.steps[at + 1..]
                .iter()
                .any(|s| matches!(s, ChatStep::Tools(_)))
        {
            return Err(Error::Args(
                "chat: `.until(..)` 之后不能再 `.tools(..)`（循环里换不了工具集）".to_string(),
            ));
        }
        let inner = &self.pie.inner;
        // 不粘滞：每次新的 `chat` 都从“未停”开始（所以取消之后不需要复位接口）
        inner.halt.reset();
        if inner.cancelled() {
            return Err(Error::Cancelled); // 上游还停着
        }

        let mut lease = self.pie.lease()?;
        let before = lease.session().usage.clone();
        let hits_before = inner.hits.snapshot();
        let mut texts: Vec<String> = Vec::new();
        let mut last = String::new();
        let mut steps = 0usize;
        let mut cursor = 0usize;
        // 最后一个“产生回合”的步骤（`Tools` 不算）：`until` 重复的就是它
        let loop_at = self
            .steps
            .iter()
            .rposition(|s| !matches!(s, ChatStep::Tools(_)));

        loop {
            let repeating = self.until.is_some() && Some(cursor) == loop_at;
            let input = match self.steps.get(cursor) {
                // 换工具集：不消耗回合，也不看 until/max_turns
                Some(ChatStep::Tools(reg)) => {
                    lease.session().tools(reg.clone());
                    cursor += 1;
                    continue;
                }
                Some(ChatStep::Text(t)) => t.clone(),
                Some(ChatStep::Next(f)) => f(&last),
                None => break, // 队列跑完了
            };
            if inner.cancelled() {
                return Err(Error::Cancelled);
            }
            // 每轮一行：`⠹ <提示词首行> · 状态`。
            // 只留一个 `↻` 尾巴（`until` 正在**重跑**同一步时才有）；轮次/上限不上这一行。
            let repeats = repeating && !texts.is_empty();
            let label = format!(
                "{}{}",
                preview(&input, PROGRESS_PREVIEW),
                if repeats { " ↻" } else { "" }
            );
            // 状态区（`Thinking…` / `Thought for 3.4s · ⚙ bash · ls -la`）：回合事件在模型那条
            // 线程上把它换掉，`live` 负责画到那行上（没 tty 就退化成 `\r` 刷新）。
            // 一行一条**轮**：轮末就用本轮耗时定格并换行，所以行尾那个 `{elapsed}` 不会跨轮累计。
            let state = Arc::new(Mutex::new(StepState::default()));
            state.lock().unwrap_or_else(|e| e.into_inner()).think();
            let first = state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .render(&label);
            let live = crate::log::Live::start(key, first);
            let started = std::time::Instant::now();
            // 思考秒数得自己刷：indicatif 只给“整轮计时”，而这一行只报“思考了多久”（`Thought for Xs`）。
            // 工具阶段没有时间数字 → 那个分支里不刷（只由事件换行）。
            let ticker = {
                let (st, l, lbl) = (state.clone(), live.clone(), label.clone());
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
                let (st, l, lbl) = (state.clone(), live.clone(), label.clone());
                let call = lease.session().on("tool_call", move |ev| {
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
                                preview(
                                    &crate::tools::tool_summary(arguments),
                                    STATUS_PREVIEW
                                )
                            );
                            st.render(&lbl)
                        };
                        l.set(text);
                    }
                    Ok(())
                });
                let (st, l, lbl) = (state.clone(), live.clone(), label.clone());
                let done = lease.session().on("tool_result", move |ev| {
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
                            // 与 TUI 同一行格式：`{mark} {name}({args})`（`•` 在跑，结局换成 ✓/✗/⏹/⏱）。
                            // 不靠“把上一个 `•` 换成 ✓” —— 并行工具下结果回来的顺序和调用顺序不一致。
                            st.tail = format!(
                                "{} {name}({})",
                                match status {
                                    crate::tools::Status::Success => "✓",
                                    crate::tools::Status::Cancelled => "⏹",
                                    crate::tools::Status::Timeout { .. } => "⏱",
                                    crate::tools::Status::Failed => "✗",
                                },
                                preview(
                                    &crate::tools::tool_summary(arguments),
                                    STATUS_PREVIEW
                                )
                            );
                            // 工具跑完了 = 模型又要开始想下一轮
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
                .turn(
                    lease.session(),
                    &input,
                    self.max_steps.or(inner.max_steps),
                    self.parallel_tools.or(inner.parallel_tools),
                    None,
                )
                .await;
            drop(subs); // 本轮结束：退订（否则下一轮的旧状态会跟着写）
            drop(ticker); // 同上：刷屏任务也停（否则会继续往那一行写）
            let (text, used) = match turned {
                Ok(v) => v,
                Err(e) => {
                    // 先把这一行抹掉再走：条自带 120ms 的刷屏线程，等 `Drop` 那时
                    // 会多画一帧到错误信息的下面。
                    live.abandon();
                    return Err(e);
                }
            };
            steps += used;
            let turn_secs = started.elapsed().as_secs_f64();
            last = text.clone();
            texts.push(text);
            // 只读快照（谓词与钩子都看它；拿不到 `Chat` 本身）。拥有值 → 异步谓词的 future 能逃出这里
            let snapshot = Round {
                round: texts.len(),
                texts: texts.clone(),
                last: last.clone(),
            };
            if let Some(f) = self.on_turn.as_mut() {
                f(&snapshot);
            }
            // 判据单独计时：它可能读盘 / 调模型（Python 侧就是普通 Python 代码），
            // 慢的话要看得见 —— 不然只看到两轮之间卡了一段。
            let mut verdict = None;
            if let Some(pred) = self.until.as_ref() {
                let judged = std::time::Instant::now();
                let hit = pred(snapshot.clone()).await;
                verdict = Some((hit, judged.elapsed().as_secs_f64()));
            }
            let note = match verdict {
                Some((true, secs)) => format!(" · 收敛（判据 {secs:.2}s）"),
                Some((false, secs)) => format!(" · 未命中（判据 {secs:.2}s）"),
                None => String::new(),
            };
            // 没有了链尾汇总行，所以“停在哪”得写在本轮这一行上：
            // `until` 命中上面已经报了；撞 `max_turns`（也没收敛）也得说一声。
            let capped = matches!(verdict, Some((false, _)))
                && self.max_turns.is_some_and(|m| texts.len() >= m);
            let stop = if capped {
                " · 到 max_turns 仍未收敛"
            } else {
                ""
            };
            // 本轮定格：`✓ 把种子… · 62.2s · 9 step(s) · 收敛（判据 0.01s）`
            live.finish(format!(
                "✓ {label} · {turn_secs:.1}s · {used} step(s){note}{stop}"
            ));
            tracing::debug!(
                target: "pie::chat",
                round = snapshot.round,
                steps = used,
                elapsed_ms = (turn_secs * 1000.0) as u64,
                chars = last.chars().count(),
                converged = verdict.map(|(hit, _)| hit),
                predicate_ms = verdict.map(|(_, secs)| (secs * 1000.0) as u64),
                "回合完成"
            );
            if let Some((true, _)) = verdict {
                break;
            }
            if let Some(max) = self.max_turns
                && texts.len() >= max
            {
                break;
            }
            // `until`：**重复最后一步** → 不前进；其余步骤一律前进
            if !repeating {
                cursor += 1;
            }
        }

        let after = &lease.session().usage;
        let calls = inner.turn_calls(before.calls, after.calls, hits_before);
        inner.record_session_usage(calls, after);
        Ok(Outcome {
            texts,
            text: last,
            steps,
        })
    }
}

impl<'a> std::future::IntoFuture for Chat<'a> {
    type Output = Result<Outcome>;
    type IntoFuture = Pin<Box<dyn std::future::Future<Output = Result<Outcome>> + Send + 'a>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(self.run())
    }
}

impl Inner {
    /// 这一回合的**调用次数**增量（**扣掉 tape/缓存命中**：那几次已在命中路径记过一次）。
    ///
    /// token 不在这里算 —— 全系统只有“最近一次”这一个口径，见 [`Outcome`] 的说明。
    fn turn_calls(&self, before_calls: i64, after_calls: i64, hits_before: Hits) -> i64 {
        let hits_after = self.hits.snapshot();
        let hit_calls = (hits_after.tape.saturating_sub(hits_before.tape)
            + hits_after.cache.saturating_sub(hits_before.cache)) as i64;
        (after_calls - before_calls - hit_calls).max(0)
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
    fn cancelled(&self) -> bool {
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
        task: &str,
        max_steps: Option<usize>,
        parallel_tools: Option<bool>,
        extra_stop: Option<&Cancel>,
    ) -> Result<(String, usize)> {
        if self.cancelled() || extra_stop.is_some_and(Cancel::is_cancelled) {
            return Err(Error::Cancelled);
        }
        let calls_before = sess.usage.calls;
        // 模型/思考深度继承 `Pie` 的默认（`RequestOptions` 是按次覆盖，这里显式传下去）
        let model = self.config.model.clone();
        let effort = self.config.reasoning_effort.clone();
        let mut ro = RequestOptions::default()
            .model(&model)
            .with_stream(Some(self.stream));
        if !effort.trim().is_empty() {
            ro = ro.effort(&effort);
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
            let mut run = std::pin::pin!(sess.aturn(task, max_steps, parallel_tools, ro));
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
    /// 复制一份 `Inner` 但换掉 tape / record（`Arc` 字段照旧共享 → 取消与记账不断）。
    fn with_tape(&self, tape: Option<Arc<Tape>>) -> Self {
        Self {
            config: self.config.clone(),
            client: Arc::clone(&self.client),
            usage: Mutex::new(self.usage()),
            tape,
            record: self.record.clone(),
            cache: self.cache.clone(),
            hits: Arc::clone(&self.hits),
            max_steps: self.max_steps,
            parallel_tools: self.parallel_tools,
            stream: self.stream,
            tools: self.tools.clone(),
            session: Arc::clone(&self.session),
            halt: self.halt.clone(),
            upstream: self.upstream.clone(),
            subs: Arc::clone(&self.subs),
            persist_id: self.persist_id.clone(),
        }
    }

    /// 复制一份 `Inner`（`client` / `cancel` / `usage` / `tape` / `record` 都共享），只改配置。
    fn with_config_edit(&self, f: impl FnOnce(&mut Config)) -> Self {
        let mut config = self.config.clone();
        f(&mut config);
        // 客户端要**跟着配置走**：`model` / `reasoning_effort` / `max_tokens` 都是它的字段，
        // 而 `Session`（= `Agent`）直接读客户端 —— 只改 `config` 会让两条路各说各话
        // （`Llm` 显式传参、`Session` 读客户端），指纹还会对不上。
        // `LlmClient` 的 clone 很便宜（共享 reqwest 连接池），所以这里直接克隆再改。
        let mut client = (*self.client).clone();
        client.set_model(&config.model);
        client.set_reasoning_effort(Some(&config.reasoning_effort));
        client.set_max_tokens(config.reserved_tokens.map(|n| n as i64));
        Self {
            config,
            client: Arc::new(client),
            usage: Mutex::new(self.usage()),
            tape: self.tape.clone(),
            record: self.record.clone(),
            cache: self.cache.clone(),
            hits: Arc::clone(&self.hits),
            max_steps: self.max_steps,
            parallel_tools: self.parallel_tools,
            stream: self.stream,
            tools: self.tools.clone(),
            session: Arc::clone(&self.session),
            halt: self.halt.clone(),
            upstream: self.upstream.clone(),
            subs: Arc::clone(&self.subs),
            persist_id: self.persist_id.clone(),
        }
    }

    fn with_record(&self, record: Option<PathBuf>) -> Self {
        Self {
            config: self.config.clone(),
            client: Arc::clone(&self.client),
            usage: Mutex::new(self.usage()),
            tape: self.tape.clone(),
            record,
            cache: self.cache.clone(),
            hits: Arc::clone(&self.hits),
            parallel_tools: self.parallel_tools,
            stream: self.stream,
            max_steps: self.max_steps,
            tools: self.tools.clone(),
            session: Arc::clone(&self.session),
            halt: self.halt.clone(),
            upstream: self.upstream.clone(),
            subs: Arc::clone(&self.subs),
            persist_id: self.persist_id.clone(),
        }
    }

    fn usage(&self) -> UsageTracker {
        self.usage.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// 记一次成功调用的用量。
    fn record_usage(&self, usage: &Usage) {
        self.usage
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .record(usage);
    }

    /// 查一次结果：**tape > cache**（tape 是测试替身，必须压过缓存）。
    ///
    /// 命中时顺手记 `hits` 与 usage —— 调用方只管用返回值。
    /// 查一次结果：**tape > cache**；缓存策略按调用给（`LlmOptions::cache` 的按次覆盖）。
    fn lookup_with(&self, key: &str, cache: &Cache) -> Option<TapeReply> {
        if let Some(tape) = &self.tape {
            let hit = tape.get(key)?.clone();
            self.hits.tape.fetch_add(1, Ordering::Relaxed);
            self.record_usage(&hit.usage);
            return Some(hit);
        }
        let path = cache
            .dir(&self.config.storage.root)?
            .join(format!("{key}.json"));
        let hit = read_reply(&path)?;
        self.hits.cache.fetch_add(1, Ordering::Relaxed);
        self.record_usage(&hit.usage);
        Some(hit)
    }

    /// 真请求成功后「写下来」：缓存 + 录制（各自可选）。
    /// 真请求成功后「写下来」：缓存 + 录制（各自可选；回放模式下只读不写）。
    fn store_with(&self, key: &str, cache: &Cache, reply: &TapeReply) {
        if self.tape.is_some() {
            return; // 回放模式：只读不写（录制用 `recording()`）
        }
        if let Some(dir) = cache.dir(&self.config.storage.root) {
            let _ = write_reply(&dir.join(format!("{key}.json")), reply);
        }
        if let Some(path) = &self.record {
            let _ = Tape::append(path, key, reply);
        }
    }

    /// 这个 `Pie` 需要中间层吗（tape 或 cache 开着就都要）——给 `Session`/`Agent` 注入用。
    fn interceptor(self: &Arc<Self>) -> Option<Arc<dyn crate::llm::ChatIntercept>> {
        let cache_on = !matches!(self.cache, Cache::Off);
        if !self.tape.is_some() && !cache_on {
            return None;
        }
        Some(Arc::new(Interceptor {
            inner: Arc::clone(self),
        }))
    }

    /// 生效的模型：按次覆盖 > 这个 `Pie` 的默认（`config.model`，可被 `Pie::model` 改）。
    ///
    /// 读 `config` 而不是 `client.model`：`LlmClient` 是按构造时的配置建的，
    /// 根级改默认值不该逼我们重建一个 reqwest client（请求一律显式带 `model`）。
    fn model_of(&self, opts: &LlmOptions) -> String {
        opts.model
            .clone()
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

// ---------------------------------------------------------------- 派生：Inherit / Brief / Budget / Spawn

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

/// 扇出的硬上限（`Spawn::budget`）。
///
/// 只收**能精确判定**的两项：开跑前判条数、每条给步数上限。
/// （不收 token：全系统 token 只有“最近一次”一个口径，凑不出可比的累计值。）
#[derive(Clone, Debug, Default)]
pub struct Budget {
    pub children: Option<usize>,
    pub steps_per_child: Option<usize>,
}

impl Budget {
    pub fn children(mut self, n: usize) -> Self {
        self.children = Some(n);
        self
    }

    pub fn steps_per_child(mut self, n: usize) -> Self {
        self.steps_per_child = Some(n);
        self
    }
}

/// 一条子任务跑完的产物。**正文不回传给父上下文**（只给摘要 + 指针）——
/// 要细节就 `read` 那个 `session_dir`，或者查主会话目录下的 `children/<key>/`。
#[derive(Clone, Debug)]
pub struct ChildOutcome {
    /// 源里那条 item 的 id（= 幂等键的一半）。
    pub key: String,
    /// 子任务最后那句正文。
    pub text: String,
    /// 子会话落在哪儿（父会话有 id 时是 `<主会话>/children/<key>/`；否则 `None`）。
    pub session_dir: Option<PathBuf>,
    /// 这个子任务花了多少。
    pub usage: UsageTracker,
    /// 子任务一共问了几次模型。
    pub steps: usize,
    /// 这个子任务用的是哪版经验包（`Inherit::Brief` 才有，`brief/<sha8>.md` 的文件名）。
    pub brief: Option<String>,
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

impl Inherit<'_> {
    fn owned(&self) -> OwnedInherit {
        match self {
            Inherit::None => OwnedInherit::None,
            Inherit::Brief(b) => OwnedInherit::Brief(b.text.clone()),
            Inherit::Forked => OwnedInherit::Forked,
        }
    }
}

/// 子任务怎么跑：一个模板（= 一句话），或者一个拿到子句柄的闭包（= 一条链）。
enum Spec<T> {
    Template(String),
    Each(std::sync::Arc<dyn Fn(Pie, Item<T>) -> BoxFut + Send + Sync>),
}

impl<T> Clone for Spec<T> {
    fn clone(&self) -> Self {
        match self {
            Spec::Template(t) => Spec::Template(t.clone()),
            Spec::Each(f) => Spec::Each(std::sync::Arc::clone(f)),
        }
    }
}

type BoxFut = Pin<Box<dyn std::future::Future<Output = Result<String>> + Send>>;

/// 一批子任务的调度器（[`Pie::spawn`] 的返回）。
///
/// 与 [`Batch`] 的分工：`Batch` 变换**数据**（无上下文），`Spawn` 派生**任务**（每个子任务一条会话，
/// 上下文由 [`Inherit`] 决定）。调度/并发/失败策略复用 `Batch` 那一套。
pub struct Spawn<'a, T, S> {
    pie: &'a Pie,
    src: S,
    spec: Option<Spec<T>>,
    inherit: Inherit<'a>,
    concurrency: usize,
    on_error: ErrorPolicy,
    budget: Budget,
    /// 子任务的工具集（`Spawn::tools` 设；`None` = 跟着父 `Pie`）
    tools: Option<Registry>,
    /// 进度出口（`Spawn::progress` 设；`None` = 不画）
    progress: Option<std::sync::Arc<dyn Progress>>,
}

impl<'a, T, S> Spawn<'a, T, S> {
    /// 每条子任务发同一句话（模板里只支持 `{id}`；要按 `data` 拼就换 [`Spawn::each`]）。
    pub fn prompt(mut self, template: impl Into<String>) -> Self {
        self.spec = Some(Spec::Template(template.into()));
        self
    }

    /// 每条子任务跑一段**任意代码**：`Fn(子句柄, item) -> impl Future<Output = Result<String>>`。
    ///
    /// 子句柄是一个**独立会话**的 `Pie`（`chat` 都能用）；返回的字符串会进
    /// [`ChildOutcome::text`]，而子会话本身落在 `children/<key>/`。
    pub fn each<F, Fut>(mut self, f: F) -> Self
    where
        F: Fn(Pie, Item<T>) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<String>> + Send + 'static,
    {
        self.spec = Some(Spec::Each(std::sync::Arc::new(move |p, it| {
            Box::pin(f(p, it))
        })));
        self
    }

    /// 上下文策略（默认 [`Inherit::None`]）。
    pub fn inherit(mut self, how: Inherit<'a>) -> Self {
        self.inherit = how;
        self
    }

    /// 同时跑几条（默认 8，与 `Batch` 同）。
    pub fn concurrency(mut self, n: usize) -> Self {
        self.concurrency = n.max(1);
        self
    }

    /// 单条失败怎么办（复用 `Batch` 的 `ErrorPolicy`：`Keep` / `Skip` / `FailFast`）。
    pub fn on_error(mut self, policy: ErrorPolicy) -> Self {
        self.on_error = policy;
        self
    }

    /// 子任务的工具集（`&str` 按 `--tools` 说明裁，或直接给一张 [`Registry`]）。
    pub fn tools(mut self, tools: impl IntoTools) -> Self {
        self.tools = Some(tools.into_tools(self.pie.inner.config.tool_defaults()));
        self
    }

    /// 硬上限（子任务数 / 每条几步）。
    pub fn budget(mut self, budget: Budget) -> Self {
        self.budget = budget;
        self
    }

    /// 进度出口（完成了多少条 / 失败多少条 / ETA）。默认不画；终端里用
    /// [`ProgressBar::basic()`]（非 tty 自动退化成不画）。
    ///
    /// ```
    /// # async fn demo(pie: pie::Pie) -> Result<(), pie::Error> {
    /// let rows = pie
    ///     .spawn(vec!["a", "b"])
    ///     .prompt("处理 {id}")
    ///     .progress(pie::ProgressBar::basic())
    ///     .await?;
    /// # Ok(()) }
    /// ```
    pub fn progress(mut self, sink: impl Progress) -> Self {
        self.progress = Some(std::sync::Arc::new(sink));
        self
    }
}

impl<'a, T, S> Spawn<'a, T, S>
where
    T: Send + 'static,
    S: Source<T> + Send + 'static,
{
    /// 真跑（`.await` 等价于 `.collect()`）。
    pub async fn collect(self) -> Result<Vec<ChildOutcome>> {
        let Spawn {
            pie,
            src,
            spec,
            inherit,
            concurrency,
            on_error,
            budget,
            tools,
            progress,
        } = self;

        // 预算：条数开跑前就能判死
        let src_total = src.total();
        if let (Some(max), Some(total)) = (budget.children, src_total)
            && total > max as u64
        {
            return Err(Error::Args(format!(
                "spawn: 预算只允许 {max} 条子任务，源里有 {total} 条"
            )));
        }

        let spec = spec.ok_or_else(|| {
            Error::Args("spawn: 没说每条跑什么（先 `.prompt(..)` 或 `.each(..)`）".to_string())
        })?;
        let inherit = inherit.owned();
        let root = pie.clone();
        let steps = budget.steps_per_child;

        let mut batch = root.clone().batch(src).concurrency(concurrency);
        // 子任务的 chat 行**一律不显示**（不是“只在有条时才压”）：
        //   - 一屏 8 条子任务同时刷，会互相踩同一行，什么也读不出来；
        //   - “跑到哪了”由父的那条进度条（`.progress(..)`）或 `ChildOutcome` 收口，不需要孩子的流水；
        //   - `.each(..)` 里用户自己的 `chat` 也一并不显示 —— 扇出看的是整体，不是单条。
        // 顺带把子任务的重试提示也压下去（它们只对“单条卡住”有用，而这里问题应该是“整体慢”）。
        let _no_inline = crate::log::suspend_progress();
        if let Some(sink) = &progress {
            batch = batch.progress(sink.clone());
        }
        tracing::info!(
            target: "pie::spawn",
            items = src_total,
            concurrency,
            on_error = ?on_error,
            "扇出开始"
        );
        let out: Vec<ChildOutcome> = batch
            .on_error(on_error)
            .map(move |_ctx, item| {
                let root = root.clone();
                let inherit = inherit.clone();
                let spec = spec.clone();
                let tools = tools.clone();
                async move { run_child(&root, &inherit, spec, item, steps, tools).await }
            })
            .collect()
            .await;
        tracing::info!(target: "pie::spawn", done = out.len(), "扇出结束");
        Ok(out)
    }
}

impl<'a, T, S> std::future::IntoFuture for Spawn<'a, T, S>
where
    T: Send + 'static,
    S: Source<T> + Send + 'static,
{
    type Output = Result<Vec<ChildOutcome>>;
    type IntoFuture = Pin<Box<dyn std::future::Future<Output = Self::Output> + Send + 'a>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(self.collect())
    }
}

/// 跑一条子任务：建子会话 → 跑 → 收集指针/用量。
async fn run_child<T: Send + 'static>(
    root: &Pie,
    inherit: &OwnedInherit,
    spec: Spec<T>,
    item: Item<T>,
    steps: Option<usize>,
    tools: Option<Registry>,
) -> Result<ChildOutcome> {
    let key = item.id.clone();
    let mut child = root.fork_owned(inherit, &key)?;
    if let Some(t) = tools {
        child = child.tools(t);
    }
    // 用量/目录从"同一个会话的另一个入口"读（子句柄可能被闭包消费掉）
    let probe = child.clone();
    let spec_steps = steps;
    let text = match spec {
        Spec::Template(t) => {
            let mut chat = child.chat(render(&t, &key));
            if let Some(n) = spec_steps {
                chat = chat.max_steps(n);
            }
            chat.await?.text
        }
        Spec::Each(f) => f(child, item).await?,
    };
    // 子会话落盘（父会话有 id 时才有目录）：只作为主会话的附件，不是一条正式会话
    let dir = probe
        .session_dir()
        .filter(|_| probe.has_persisted_session());
    if dir.is_some() {
        probe.save()?;
    }
    let usage = probe.session_usage().unwrap_or_default();
    let brief = probe
        .with_session(|s| s.log.header.brief.clone().map(|b| b.sha))
        .flatten();
    tracing::debug!(
        target: "pie::spawn",
        key = %key,
        steps = usage.calls,
        dir = dir.as_ref().map(|d| d.display().to_string()),
        // 子任务只回传摘要：正文本身要看就去读那个 dir
        chars = text.chars().count(),
        "子任务完成"
    );
    Ok(ChildOutcome {
        key,
        text,
        session_dir: dir,
        steps: usage.calls.max(0) as usize,
        usage,
        brief,
    })
}

/// 模板渲染：只认 `{id}`（每条不同的东西只该出现在这里，且只出现在最后那句里）。
fn render(template: &str, key: &str) -> String {
    template.replace("{id}", key)
}

/// 项目本地会话落点的目录名：`<workspace>/.pie_session/`（`Pie::at` / `Pie::load` 用）。
///
/// 为什么不是 `<workspace>/.pie/`：`.pie/` 是**数据根**的约定目录（`pie_dir()` 见到它就把数据根
/// 钉在那儿）→ 会顺手把 sessions/cache/files/plugins/全局 memory 全搬进项目。
pub const SESSION_DIR: &str = ".pie_session";

/// 目录名消毒（`Item::id` 可能是哈希/带斜杠的路径）。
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

// ---------------------------------------------------------------- Agent（= Pie 的别名）

/// 历史名字：`Agent` 就是 [`Pie`]（一条任务的执行体 = 一个 `Pie`）。
///
/// 以前它是独立类型（`pie: Arc<Inner>` + 自己握着 `Session`），现在 `Pie` 自己就持有会话槽，
/// 于是类型合并、只留这个别名（一行迁移：把 `Agent` 换成 `Pie` 也行）。
pub type Agent = Pie;

// ---------------------------------------------------------------- Llm

/// 一次模型调用的句柄（不建会话、不落历史）。
///
/// `Clone` 很便宜；`options()` 返回**新句柄**（不改原句柄，也不改 `Pie`）。
#[derive(Clone)]
pub struct Llm {
    pie: Arc<Inner>,
    opts: LlmOptions,
}

impl Llm {
    /// 生效的思考深度：按次 > 句柄 > 客户端（已归一）。
    ///
    /// ⚠ 必须与 `Session` 那边（`model_call` 里的 `ModelCall`）**同一个口径**，
    /// 否则同一句话经 `Llm` 与经 `Agent` 会算出不同指纹，录了也回放不了。
    fn effective_effort(&self, per_call: Option<String>) -> Option<String> {
        per_call
            .or_else(|| self.opts.reasoning_effort.clone())
            .or_else(|| self.pie.client.reasoning_effort().map(str::to_string))
    }

    /// 这一句柄生效的缓存策略：按次覆盖 > `Pie::cache`。
    fn cache_of(&self) -> Cache {
        self.opts
            .cache
            .clone()
            .unwrap_or_else(|| self.pie.cache.clone())
    }

    /// 这次用的模型 id（`LlmOptions::model` 优先，否则 `Pie` 的默认）。
    pub fn model_id(&self) -> String {
        self.pie.model_of(&self.opts)
    }

    /// 到目前为止的缓存命中次数（判分侧用它判断「这次是不是白拿的」，见 `judge.rs`）。
    pub(crate) fn cache_hits(&self) -> u64 {
        self.pie.hits.snapshot().cache
    }

    /// 盖一层按次参数：`llm.options(LlmOptions::new().temperature(0.2))`。
    pub fn options(&self, opts: LlmOptions) -> Self {
        Self {
            pie: Arc::clone(&self.pie),
            opts,
        }
    }

    /// 只换模型（`options(LlmOptions::new().model(..))` 的糖）。
    pub fn model(&self, id: impl Into<String>) -> Self {
        self.options(LlmOptions::new().model(id))
    }

    /// 只改**思考深度**（`options(LlmOptions::new().reasoning_effort(..))` 的糖）。
    ///
    /// 档位见 [`crate::config::THINKING_LEVELS`]；`"none"` / `"off"` = 关掉思考。写错不会静默：
    /// 调用时返回 [`Error::Args`]（把可用档位列出来）。
    pub fn reasoning_effort(&self, level: impl Into<String>) -> Self {
        self.options(LlmOptions::new().reasoning_effort(level))
    }

    /// 一句话问答 → 正文。
    pub async fn text(&self, prompt: impl Into<Prompt>) -> Result<String> {
        let req = ChatRequest {
            messages: prompt.into().into_messages(),
            ..Default::default()
        };
        Ok(self.complete(req).await?.content)
    }

    /// 多轮（messages 原样透传）→ 正文。
    pub async fn chat(&self, messages: &[Message]) -> Result<String> {
        let req = ChatRequest {
            messages: messages.to_vec(),
            ..Default::default()
        };
        Ok(self.complete(req).await?.content)
    }

    /// 结构化输出：要 `json_object`，解析失败**再发一次**（把错因与原始回答带回去修）。
    ///
    /// 只补这一次——`LlmClient` 自己的传输级重试已在下面兜住，别叠。
    pub async fn json<T: DeserializeOwned>(&self, prompt: impl Into<Prompt>) -> Result<T> {
        let messages = prompt.into().into_messages();
        let first = self
            .complete(ChatRequest {
                messages: messages.clone(),
                json: true,
                ..Default::default()
            })
            .await?;
        match parse_json::<T>(&first.content) {
            Ok(v) => Ok(v),
            Err(e) => {
                let mut retry = messages;
                retry.push(Message::assistant(first.content.clone()));
                retry.push(Message::user(format!(
                    "上面这段不是合法 JSON（{e}）。只输出修正后的 JSON，不要解释、不要代码块围栏。"
                )));
                let second = self
                    .complete(ChatRequest {
                        messages: retry,
                        json: true,
                        ..Default::default()
                    })
                    .await?;
                parse_json::<T>(&second.content)
            }
        }
    }

    /// 多选一（返回**下标**）。比 `json` 便宜、比自由文本稳：让模型只回一个数字。
    pub async fn choose(&self, prompt: impl Into<Prompt>, options: &[&str]) -> Result<usize> {
        if options.is_empty() {
            return Err(Error::Args("choose 的 options 不能为空".to_string()));
        }
        let list = options
            .iter()
            .enumerate()
            .map(|(i, o)| format!("{}. {o}", i + 1))
            .collect::<Vec<_>>()
            .join("\n");
        let ask = format!(
            "{}\n\n选项：\n{list}\n\n只回答一个数字（1-{}），不要解释。",
            self.prompt_text(prompt.into()),
            options.len()
        );
        let answer = self
            .complete(ChatRequest {
                messages: vec![Message::user(ask)],
                temperature: Some(0.0),
                max_tokens: Some(4),
                ..Default::default()
            })
            .await?;
        parse_choice(&answer.content, options.len()).ok_or_else(|| {
            Error::Args(format!(
                "模型没有按格式回答（要 1-{}）：{:?}",
                options.len(),
                answer.content
            ))
        })
    }

    /// 二分类判定（`filter` / `judge` 的常用形态）。
    pub async fn yes(&self, question: &str, ctx: impl fmt::Display) -> Result<bool> {
        let idx = self
            .choose(format!("{question}\n\n---\n{ctx}"), &["是", "否"])
            .await?;
        Ok(idx == 0)
    }

    /// 完整控制（多轮 / 工具 / 温度 / 流式之外的原始字段）。
    pub async fn complete(&self, req: ChatRequest) -> Result<Completion> {
        // 停的信号是**一支一份**的：停着的时候不发起请求（要接着用就开新工作单元，
        // `Chat::run` 会在开头把本支的信号复位）
        if self.pie.cancelled() {
            return Err(Error::Cancelled);
        }
        let stop = self.pie.halt.clone();
        let model = self.model_id();
        let effort = self.effective_effort(req.reasoning_effort.clone());
        let max_tokens = req
            .max_tokens
            .or(self.opts.max_tokens)
            .or_else(|| self.pie.client.max_tokens());
        let temperature = req.temperature.or(self.opts.temperature);
        let json = req.json || self.opts.json;
        check_effort(effort.as_deref())?;

        let key = tape_key(
            &model,
            effort.as_deref(),
            &req.messages,
            max_tokens,
            temperature,
            json,
        );

        // ① tape / 缓存：命中就不联网（tape 缺记录要**明确报错**，不能悄悄联网）
        match self.pie.lookup_with(&key, &self.cache_of()) {
            Some(hit) => {
                return Ok(Completion {
                    content: hit.content,
                    reasoning: hit.reasoning,
                    tool_calls: hit.tool_calls,
                    usage: hit.usage,
                });
            }
            None if self.pie.tape.is_some() => {
                return Err(Error::Tape(format!(
                    "tape 里没有这条记录（key={key}）：先 recording() 重录"
                )));
            }
            None => {}
        }

        tracing::debug!(
            target: "pie::llm",
            model = %model,
            messages = req.messages.len(),
            tools = req.tools.len(),
            json,
            "模型调用"
        );
        // ③ 真跑（不流式：`Llm` 的便捷方法都是一次拿全）
        let mut ro = RequestOptions::default()
            .model(&model)
            .with_stream(Some(false));
        if let Some(lvl) = &effort {
            ro = ro.effort(lvl);
        }
        if let Some(n) = max_tokens {
            ro = ro.max_tokens(n);
        }
        if let Some(t) = temperature {
            ro = ro.temperature(t);
        }
        if json {
            ro = ro.json();
        }
        // 在飞取消：`select!` 一触发就 drop 掉请求 future（连接断开 = 省 token）
        let client = Arc::clone(&self.pie.client);
        let got = tokio::select! {
            r = client.complete(&req.messages, &req.tools, ro, |_| {}) => r?,
            _ = stop.cancelled() => return Err(Error::Cancelled),
        };
        let completion = Completion {
            content: got.content.unwrap_or_default(),
            reasoning: got.reasoning_content,
            tool_calls: got.tool_calls,
            usage: got.usage,
        };
        self.pie.record_usage(&completion.usage);
        // ③ 写缓存 / 录制（各自可选；回放模式下 `store` 不写）
        self.pie
            .store_with(&key, &self.cache_of(), &reply_of(&completion));
        Ok(completion)
    }

    /// 把 `Prompt` 摊平成一段文字（`choose` 要把它塞进一个模板里）。
    fn prompt_text(&self, prompt: Prompt) -> String {
        prompt
            .into_messages()
            .iter()
            .map(Message::content_text)
            .collect::<Vec<_>>()
            .join("\n\n")
    }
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

// ---------------------------------------------------------------- tape（回放/录制）

/// 一条录制：一次模型调用的全部产出。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct TapeReply {
    content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reasoning: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    tool_calls: Vec<ToolCall>,
    #[serde(default)]
    usage: Usage,
}

/// 回放表：`(模型, 消息, 参数) 的指纹 → 那次的产出`。
///
/// 一条一行 jsonl（`{"key": "…", "content": "…", …}`）——和会话文件一个口味，
/// 可以手改、可以 diff、可以只挑几条塞进测试。
struct Tape {
    entries: HashMap<String, TapeReply>,
}

impl Tape {
    fn load(path: &Path) -> Result<Self> {
        let mut entries = HashMap::new();
        if !path.exists() {
            // 还没有录制文件 → 空表（第一次跑会因「缺记录」报错，提示先 recording）
            return Ok(Self { entries });
        }
        for (n, line) in std::fs::read_to_string(path)?.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with("//") {
                continue;
            }
            let row: Value = serde_json::from_str(line).map_err(|e| {
                Error::Tape(format!("{}:{} 不是合法 jsonl：{e}", path.display(), n + 1))
            })?;
            let key = row
                .get("key")
                .and_then(Value::as_str)
                .map(str::to_string)
                .ok_or_else(|| Error::Tape(format!("{}:{} 缺 key", path.display(), n + 1)))?;
            let reply: TapeReply = serde_json::from_value(row)
                .map_err(|e| Error::Tape(format!("{}:{} 形状不对：{e}", path.display(), n + 1)))?;
            entries.insert(key, reply);
        }
        Ok(Self { entries })
    }

    fn get(&self, key: &str) -> Option<&TapeReply> {
        self.entries.get(key)
    }

    fn append(path: &Path, key: &str, reply: &TapeReply) -> Result<()> {
        use std::io::Write;
        let mut row = serde_json::to_value(reply)?;
        row["key"] = Value::String(key.to_string());
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        writeln!(file, "{}", serde_json::to_string(&row)?)?;
        file.flush()?;
        Ok(())
    }
}

/// 把一次调用结果转成「可落盘的一条」（tape 与 cache 共用同一个形状）。
fn reply_of(c: &Completion) -> TapeReply {
    TapeReply {
        content: c.content.clone(),
        reasoning: c.reasoning.clone(),
        tool_calls: c.tool_calls.clone(),
        usage: c.usage.clone(),
    }
}

/// 读一条缓存/录制；不存在或坏了都当「没命中」（缓存是性能设施，坏文件不该炸调用）。
fn read_reply(path: &Path) -> Option<TapeReply> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

/// 写一条缓存（先写临时文件再 `rename`：并发/中断都不会留下半截 JSON）。
fn write_reply(path: &Path, reply: &TapeReply) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec(reply)?)?;
    std::fs::rename(&tmp, path)
}

/// 一次调用的指纹：模型 + 思考深度 + 消息序列 + 长度/温度/JSON 开关。
///
/// 只要其中任何一样变了就是另一条 —— 改了提示词、换了模型，旧录制自然失效（这正是要的：
/// 防止「改了 prompt 还在回放老答案」）。`id` 用短哈希，方便人眼比对。
fn tape_key(
    model: &str,
    effort: Option<&str>,
    messages: &[Message],
    max_tokens: Option<i64>,
    temperature: Option<f32>,
    json: bool,
) -> String {
    let mut s = String::with_capacity(256);
    s.push_str(model);
    s.push('\u{1}');
    s.push_str(effort.unwrap_or(""));
    s.push('\u{1}');
    s.push_str(&format!("{max_tokens:?}/{temperature:?}/{json}"));
    for m in messages {
        s.push('\u{2}');
        s.push_str(&m.role);
        s.push('\u{3}');
        s.push_str(&m.content_text());
    }
    crate::config::hash_id(s.as_bytes())
}

// ---------------------------------------------------------------- Batch（一批样本流过若干阶段）

/// 一条样本在管线里的样子：`id` 用于去重/断点续跑，`meta` 记来源。
///
/// 注意 `data` **一定有值**：解析失败的输入行根本不会进管线（见 [`BadLine`]），
/// 阶段里出错的样本也不会变成「半个 item」——它会进 [`Stats::failures`]。
#[derive(Debug, Clone)]
pub struct Item<T> {
    /// 稳定标识：jsonl = 该行原文的短哈希；内存源 = `#0` / `#1`…；`Json::field(..)` 可指定。
    pub id: String,
    pub data: T,
    pub meta: Meta,
}

impl<T> Item<T> {
    fn new(id: impl Into<String>, data: T) -> Self {
        Self {
            id: id.into(),
            data,
            meta: Meta::default(),
        }
    }

    fn with_meta(id: impl Into<String>, data: T, meta: Meta) -> Self {
        Self {
            id: id.into(),
            data,
            meta,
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
    /// 期间命中的缓存条数 / 回放条数（`calls` 的子集）。
    pub cache_hits: u64,
    pub tape_hits: u64,
    pub elapsed: std::time::Duration,
    pub failures: Vec<Failure>,
}

/// `Stats.failures` 最多留几条（跑 10 万条时不能把错误全攒在内存里）。
pub const MAX_FAILURES: usize = 20;

/// 默认并发度（`:concurrency(n)` 可改）。
pub const DEFAULT_CONCURRENCY: usize = 4;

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
///     阶段就要靠 `Item.origin` 数输入，见 `Batch` 文档）；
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
    inner: Option<indicatif::ProgressBar>,
    /// 没编 `progress` feature：`ProgressBar` 只剩一个空壳（`basic()` == `off()`）
    #[cfg(not(feature = "progress"))]
    _off: (),
}

/// 纯文本进度条的宽度（`[██████████░░░░░░░░░░]`）。
///
/// 终端上那条不用它：走 `{wide_bar}` 自己撑满剩余宽度。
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
            let pb = indicatif::ProgressBar::with_draw_target(
                Some(0),
                // 第一帧等真的有进度再画（见 `paint`）：否则会先闪一下 `0/0 0%`
                indicatif::ProgressDrawTarget::hidden(),
            );
            pb.set_style(template(true));
            Self { inner: Some(pb) }
        }
    }

    /// 画一条**横向条**（就地刷新；`Spawn`/`Batch` 的默认形态）。
    #[cfg(feature = "progress")]
    fn paint(&self, state: &ProgressState) {
        let Some(pb) = &self.inner else { return };
        // 先把这一帧的内容全部就位，再把它挂到 stderr 上：`enable_steady_tick` 会立即画一帧，
        // 顺序反过来的话第一帧就是 `0/26 0% · · 0s`（消息还没设）。
        // 总数未知（流式源）→ 换一条不带长度的模板，别画假进度
        match state.total {
            Some(total) if total > 0 => {
                if pb.length() != Some(total as u64) {
                    pb.set_length(total as u64);
                    pb.set_style(template(true));
                }
            }
            _ if pb.length() != Some(0) => {
                pb.set_length(0);
                pb.set_style(template(false));
            }
            _ => {}
        }
        pb.set_message(summary(state));
        pb.set_position(state.done as u64);
        // 首次绘制才挂到 stderr 并开始走针：条上一旦有 spinner 就会一直重画，
        // 在真正拿到进度之前没必要占那一行。
        if pb.is_hidden() {
            pb.set_draw_target(indicatif::ProgressDrawTarget::stderr());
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
/// 条用 `{wide_bar}` 撑满剩余宽度；**只报进度与计数，不报时间** —— `{elapsed}` / `剩 {eta}`
/// 对“跑了多久”没多少指导意义（速率差异太大），一排数字反而把进度本身淡了。
#[cfg(feature = "progress")]
fn tpl(with_total: bool) -> String {
    if with_total {
        "{spinner:.cyan} [{wide_bar:.cyan/blue}] {pos}/{len} {percent:>3}% · {msg}".to_string()
    } else {
        "{spinner:.cyan} {pos} 条 · {msg}".to_string()
    }
}

/// 收尾模板：spinner 换成 `✓`。
///
/// 不换的话最后一行会留着一个 braille 字符（走针停在哪就是哪个），看着像没跑完。
#[cfg(feature = "progress")]
fn done_tpl(with_total: bool) -> String {
    if with_total {
        "✓ [{wide_bar:.green/green}] {pos}/{len} {percent:>3}% · {msg}".to_string()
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

/// 收尾样式（`✓` + 绿色条）。
#[cfg(feature = "progress")]
fn done_style(with_total: bool) -> indicatif::ProgressStyle {
    style(&done_tpl(with_total))
}

#[cfg(feature = "progress")]
fn style(tpl: &str) -> indicatif::ProgressStyle {
    match indicatif::ProgressStyle::with_template(tpl) {
        Ok(style) => style.progress_chars("█▓░").tick_chars(TICKS),
        // 模板写错了也别让进度条把跑批带崩：退化成默认样式
        Err(_) => indicatif::ProgressStyle::default_bar(),
    }
}

#[cfg(all(test, feature = "progress"))]
mod progress_tpl_tests {
    /// 模板写错 → `with_template` 返回 `Err` → `template()` 会**静默**退化成默认样式（条就没了）。
    #[test]
    fn templates_are_valid() {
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
    fn finish(&self, state: &ProgressState) {
        (**self).finish(state)
    }
}

impl Progress for ProgressBar {
    fn update(&self, state: &ProgressState) {
        #[cfg(feature = "progress")]
        self.paint(state);
        #[cfg(not(feature = "progress"))]
        let _ = state;
    }

    /// 收尾：把最后一行定格（换行、不再刷新）。
    fn finish(&self, state: &ProgressState) {
        #[cfg(feature = "progress")]
        {
            let Some(pb) = &self.inner else { return };
            self.paint(state);
            // 换成收尾样式（`✓` + 绿色条）再定格：否则会留一个走针字符
            pb.set_style(done_style(state.total.is_some_and(|t| t > 0)));
            pb.finish();
            // indicatif 收尾时把光标留在行尾（指望下一次写入自己换行）。
            // 但下一个写 stderr 的很可能是 chat 行（它会 `\r` 回行首擦掉这条）或 shell 提示符
            // → 自己补一个换行，把这条定格住。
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
    /// 本轮已结算的思考总时长
    thought: std::time::Duration,
    /// 最近一次工具：`• read(seeds.jsonl)` / `✓ read(seeds.jsonl)`
    tail: String,
}

impl StepState {
    /// 开始一段思考（送请求 / 工具返回后模型又要想一想）
    fn think(&mut self) {
        self.thinking = Some(std::time::Instant::now());
    }

    /// 结算这段思考（同一轮累加）
    fn settle(&mut self) {
        if let Some(at) = self.thinking.take() {
            self.thought += at.elapsed();
        }
    }

    /// 思考累计到当前（含正在跑的那一段）
    fn thought_now(&self) -> std::time::Duration {
        self.thought + self.thinking.map(|at| at.elapsed()).unwrap_or_default()
    }

    fn render(&self, label: &str) -> String {
        format!("{label} · {}", self.status_text())
    }

    fn status_text(&self) -> String {
        if self.thinking.is_some() {
            return format!("Thought for {:.1}s", self.thought_now().as_secs_f64());
        }
        if self.tail.is_empty() {
            return format!("Thought for {:.1}s", self.thought_now().as_secs_f64());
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
    fn from_batch(items: Vec<Item<T>>, stats: Stats) -> Self;
}

/// `collect::<Collected<_>>()` 的形状：数据 + 汇总 + 每条的 `meta`。
#[derive(Debug)]
pub struct Collected<T> {
    pub items: Vec<Item<T>>,
    pub stats: Stats,
}

impl<T> FromBatch<T> for Vec<T> {
    /// 只要数据；失败的样本被跳过（要知道失败了几条就看 `Collected`）。
    fn from_batch(items: Vec<Item<T>>, _stats: Stats) -> Self {
        items.into_iter().map(|i| i.data).collect()
    }
}

impl<T> FromBatch<T> for Collected<T> {
    fn from_batch(items: Vec<Item<T>>, stats: Stats) -> Self {
        Self { items, stats }
    }
}

impl<T> FromBatch<T> for std::result::Result<Vec<T>, Error> {
    /// 严格：有一条失败就 `Err`（错误是第一条）。
    fn from_batch(items: Vec<Item<T>>, mut stats: Stats) -> Self {
        match into_first_error(&mut stats) {
            Some(e) => Err(e),
            None => Ok(items.into_iter().map(|i| i.data).collect()),
        }
    }
}

impl<T> FromBatch<T> for std::result::Result<Collected<T>, Error> {
    fn from_batch(items: Vec<Item<T>>, mut stats: Stats) -> Self {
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
pub type Step<T> = std::result::Result<Item<T>, Failure>;

/// 一条样本流（惰性、单次消费）。
pub type ItemStream<T> = Pin<Box<dyn Stream<Item = Step<T>> + Send>>;

/// 能当 `Pie::batch` 源的东西。
///
/// 实现：`Vec<T>` / 数组、任意迭代器、`&str` / `String` / `&Path` / `PathBuf`（当**路径**，
/// 按内容自动判别 jsonl 还是 JSON 数组）、以及带选项的 [`Json`]。
pub trait Source<T> {
    fn into_stream(self) -> ItemStream<T>;

    /// 能预先知道的总条数（`Vec` / 数组有；`jsonl` 流式读没有）。只用于进度显示。
    fn total(&self) -> Option<u64> {
        None
    }
}

/// 内存里的集合（id 用序号 `#0` / `#1`…）。
fn memory_stream<T: Send + 'static>(it: impl Iterator<Item = T> + Send + 'static) -> ItemStream<T> {
    Box::pin(stream::iter(
        it.enumerate()
            .map(|(n, v)| Ok(Item::new(format!("#{n}"), v))),
    ))
}

impl<T: Send + 'static> Source<T> for Vec<T> {
    fn into_stream(self) -> ItemStream<T> {
        memory_stream(self.into_iter())
    }

    fn total(&self) -> Option<u64> {
        Some(self.len() as u64)
    }
}

impl<T: Send + 'static, const N: usize> Source<T> for [T; N] {
    fn into_stream(self) -> ItemStream<T> {
        memory_stream(self.into_iter())
    }

    fn total(&self) -> Option<u64> {
        Some(N as u64)
    }
}

impl<T: Send + 'static> Source<T> for std::vec::IntoIter<T> {
    fn into_stream(self) -> ItemStream<T> {
        memory_stream(self)
    }

    fn total(&self) -> Option<u64> {
        Some(self.len() as u64)
    }
}

impl<T: DeserializeOwned + Send + 'static> Source<T> for &str {
    fn into_stream(self) -> ItemStream<T> {
        Json::file(self).into_stream()
    }
}

impl<T: DeserializeOwned + Send + 'static> Source<T> for String {
    fn into_stream(self) -> ItemStream<T> {
        Json::file(self).into_stream()
    }
}

impl<T: DeserializeOwned + Send + 'static> Source<T> for &Path {
    fn into_stream(self) -> ItemStream<T> {
        Json::file(self).into_stream()
    }
}

impl<T: DeserializeOwned + Send + 'static> Source<T> for PathBuf {
    fn into_stream(self) -> ItemStream<T> {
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
    fn into_stream(self) -> ItemStream<T> {
        memory_stream(self.0)
    }
}

/// 坏行怎么办。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BadLine {
    /// 跳过（默认）：一条脏行不该毁掉 10 小时的跑批。
    #[default]
    Skip,
    /// 立刻失败（数据必须干净的场合）。
    Fail,
}

/// `Json` 源的选项（`Json::file(..)` 之后再链式设）。
#[derive(Debug, Clone, Default)]
pub struct LoadOptions {
    pub bad_line: BadLine,
    /// 用哪个 JSON 字段当 `Item.id`（默认 = 该行原文的短哈希）。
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
/// 坏行策略见 [`BadLine`]；扩展名不参与判别（`.json` 里装 jsonl 也能读）。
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

    /// 坏行策略。
    pub fn bad_line(mut self, p: BadLine) -> Self {
        self.opts.bad_line = p;
        self
    }

    /// 用这个 JSON 字段当 `Item.id`（`resume`/去重要稳定 id 时用）。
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
    fn into_stream(self) -> ItemStream<T> {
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
    Items(std::vec::IntoIter<Item<T>>),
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
            let items: Vec<Item<T>> = match field {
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
                        items.push(Item::new(id, data));
                    }
                    items
                }
                None => {
                    let vs: Vec<T> = serde_json::from_str(&buf)?;
                    vs.into_iter()
                        .enumerate()
                        .map(|(k, v)| Item::new(format!("#{k}"), v))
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

    /// 解析一行 jsonl（坏行错误原样返回，由调用方按 [`BadLine`] 决定跳过还是中止）。
    fn parse_line(&self, raw: &str) -> Result<Item<T>> {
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
            return Ok(Item::with_meta(id, data, meta));
        }
        let data: T = serde_json::from_str(raw)?;
        Ok(Item::with_meta(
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
                                Err(_e) if self.json.opts.bad_line == BadLine::Skip => {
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
    inner: ItemStream<T>,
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
        F: Fn(Ctx, Item<T>) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<U>> + Send + 'static,
    {
        let n = self.cfg.concurrency;
        map_stage(self, n, Order::Keep, f)
    }

    /// 这一处**串行**（上一条的副作用影响下一条时用）。
    pub fn sequential<U, F, Fut>(self, f: F) -> Batch<U>
    where
        U: Send + 'static,
        F: Fn(Ctx, Item<T>) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<U>> + Send + 'static,
    {
        map_stage(self, 1, Order::Keep, f)
    }

    /// 这一处并发 `n`、**保序**（第 2 条先完成也会等第 1 条）。
    pub fn concurrent<U, F, Fut>(self, n: usize, f: F) -> Batch<U>
    where
        U: Send + 'static,
        F: Fn(Ctx, Item<T>) -> Fut + Send + Sync + 'static,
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
        F: Fn(Ctx, Item<T>) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<U>> + Send + 'static,
    {
        map_stage(self, n.max(1), Order::Completed, f)
    }

    /// 过滤（按默认并发度、保序）。闭包拿 `Arc<Item<T>>`（item 还要往下走，不能交出去），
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
        F: Fn(Ctx, Arc<Item<T>>) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<bool>> + Send + 'static,
    {
        let n = self.cfg.concurrency;
        filter_stage(self, n, f)
    }

    /// **一对多**：一条输入产出一批输出（顺序保持，`id` / `meta` 继承给每条）。
    ///
    /// 扩增之后「产出条数」不再等于「输入条数」，所以**进度条的分母作废**（`total` 置 `None`，
    /// 退化成计数模式）。要分母就别扩增；要在扩增后仍按输入算进度，需要 `Item.origin` 那条路，暂未做。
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
        F: Fn(Ctx, Item<T>) -> Fut + Send + Sync + 'static,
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
                let ctx = Ctx::new(pie.detached());
                match make(ctx, item).await {
                    Ok(values) => Ok(values
                        .into_iter()
                        .map(|data| Item {
                            id: id.clone(),
                            data,
                            meta: meta.clone(),
                        })
                        .collect::<Vec<_>>()),
                    Err(e) => Err(Failure { id, error: e }),
                }
            }
        });
        type Produced<U> = std::result::Result<Vec<Item<U>>, Failure>;
        let run: Pin<Box<dyn Stream<Item = Produced<U>> + Send>> = Box::pin(run.buffered(n.max(1)));
        let flat = run.flat_map(|step| {
            let items: Vec<std::result::Result<Item<U>, Failure>> = match step {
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

    /// 逐条消费（不带累加），返回汇总。回调出错立刻中止。
    pub async fn for_each<F, Fut>(self, f: F) -> Result<Stats>
    where
        F: Fn(Item<T>) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<()>> + Send + 'static,
    {
        let (items, stats) = self.drain().await;
        for item in items {
            f(item).await?;
        }
        Ok(stats)
    }

    /// 落成 jsonl，每行 `{"id": …, "data": …}`，返回汇总。
    ///
    /// 带上 `id` 是为了**续跑**：`.resume(同一个路径)` 靠它跳过已完成的样本。
    /// 与 `.resume(path)` 用同一个路径时是**追加**，其它情况覆盖写。
    pub async fn write_jsonl(self, path: impl AsRef<Path>) -> Result<Stats>
    where
        T: Serialize,
    {
        let append = self.resume_path.as_deref() == Some(path.as_ref());
        let (items, stats) = self.drain().await;
        let mut file = if append {
            tokio::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path.as_ref())
                .await?
        } else {
            tokio::fs::File::create(path.as_ref()).await?
        };
        for item in &items {
            let mut obj = serde_json::Map::new();
            obj.insert("id".into(), Value::String(item.id.clone()));
            obj.insert("data".into(), serde_json::to_value(&item.data)?);
            let line = serde_json::to_string(&Value::Object(obj))?;
            file.write_all(line.as_bytes()).await?;
            file.write_all(b"\n").await?;
        }
        file.flush().await?;
        Ok(stats)
    }

    /// 把流跑干（`FailFast` 时第一条失败就停），顺便统计。
    async fn drain(self) -> (Vec<Item<T>>, Stats) {
        let Batch {
            pie,
            cfg,
            dropped,
            total,
            sink,
            // 续跑的两个字段只在 `resume` / `write_jsonl` 之间用，drain 不需要
            resume_ids: _,
            resume_path: _,
            inner,
        } = self;
        let u0 = pie.usage();
        let h0 = pie.hits();
        let started = std::time::Instant::now();

        let mut items = Vec::new();
        let mut stats = Stats::default();
        let mut stream = inner;
        let mut kept = 0u64;
        let mut failed = 0u64;
        while let Some(step) = stream.next().await {
            match step {
                Ok(item) => {
                    items.push(item);
                    kept += 1;
                }
                Err(failure) => {
                    stats.failed += 1;
                    failed += 1;
                    if stats.failures.len() < MAX_FAILURES {
                        stats.failures.push(failure);
                    }
                    if cfg.on_error == ErrorPolicy::FailFast {
                        break;
                    }
                }
            }
            if let Some(sink) = &sink {
                let gone = dropped.load(Ordering::Relaxed) as u64;
                sink.update(&ProgressState {
                    // 被 filter/dedup 丢掉的也算「处理过」，否则一半被过滤的批永远停在 50%
                    done: kept + failed + gone,
                    kept,
                    dropped: gone,
                    failed,
                    total,
                    elapsed: started.elapsed(),
                });
            }
        }

        let u1 = pie.usage();
        let h1 = pie.hits();
        stats.items = items.len() + stats.failed;
        stats.kept = items.len();
        stats.dropped = dropped.load(Ordering::Relaxed);
        stats.calls = u1.calls - u0.calls;
        stats.tokens_prompt = delta(u0.prompt_tokens, u1.prompt_tokens);
        stats.tokens_completion = delta(u0.completion_tokens, u1.completion_tokens);
        stats.cache_hits = h1.cache.saturating_sub(h0.cache);
        stats.tape_hits = h1.tape.saturating_sub(h0.tape);
        stats.elapsed = started.elapsed();
        if let Some(sink) = &sink {
            let gone = stats.dropped as u64;
            sink.finish(&ProgressState {
                done: kept + failed + gone,
                kept,
                dropped: gone,
                failed,
                total,
                elapsed: stats.elapsed,
            });
        }
        (items, stats)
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

/// 一次 stage 的执行上下文：**这一条样本**能用什么。
///
/// - `llm()`：用这个 `Pie` 的模型/缓存/tape 调一次模型；
/// - `pie()`：拿配置、工具集等。
pub struct Ctx {
    pie: Pie,
    llm: Llm,
}

impl Ctx {
    fn new(pie: Pie) -> Self {
        let llm = pie.llm();
        Self { pie, llm }
    }

    /// 一次模型调用句柄（默认继承这个 `Pie` 的模型/思考深度）。
    pub fn llm(&self) -> &Llm {
        &self.llm
    }

    /// 这个 `Pie`（想自己取工具集 / 配置时用）。
    ///
    /// ⚠ 它是**运行时视图**（没有会话）：在它上面 `chat(..)` 会报 [`Error::NoConv`]。
    /// 要“每条样本一个会话/工具循环”用 [`Pie::spawn`]（派生任务），不要塞进 `batch`。
    pub fn pie(&self) -> &Pie {
        &self.pie
    }
}

/// `map` 系列的实现：`f: Fn(Ctx, Item<T>) -> Fut`。
fn map_stage<T, U, F, Fut>(batch: Batch<T>, n: usize, order: Order, f: F) -> Batch<U>
where
    T: Send + 'static,
    U: Send + 'static,
    F: Fn(Ctx, Item<T>) -> Fut + Send + Sync + 'static,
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
        inner,
    } = batch;
    let make = Arc::new(f);
    let pie2 = pie.clone();
    let run = inner.map(move |step| {
        let make = Arc::clone(&make);
        let pie = pie2.clone();
        async move {
            let item = step?;
            let id = item.id.clone();
            // meta 一路继承下去（以前 `Item::new` 会把 source/line 丢掉）
            let meta = item.meta.clone();
            // 同上：运行时视图（没有会话），否则会串到父对话
            let ctx = Ctx::new(pie.detached());
            match make(ctx, item).await {
                Ok(v) => Ok(Item { id, data: v, meta }),
                Err(e) => Err(Failure { id, error: e }),
            }
        }
    });
    // 统一走 buffered：`buffered(1)` 就是串行，且避免两个分支把 `run` 的 Item 类型推断成两个东西
    let n = n.max(1);
    let inner: ItemStream<U> = match order {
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
        inner,
    }
}

/// `filter` 的实现：闭包拿 `Arc<Item<T>>`，`true` 保留。
fn filter_stage<T, F, Fut>(batch: Batch<T>, n: usize, f: F) -> Batch<T>
where
    T: Clone + Send + Sync + 'static,
    F: Fn(Ctx, Arc<Item<T>>) -> Fut + Send + Sync + 'static,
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
            // filter 阶段同理：运行时视图，不共享父对话
            let ctx = Ctx::new(pie.detached());
            match make(ctx, Arc::clone(&shared)).await {
                Ok(true) => Ok(Some(shared)),
                Ok(false) => {
                    dropped.fetch_add(1, Ordering::Relaxed);
                    Ok(None)
                }
                Err(e) => Err(Failure { id, error: e }),
            }
        }
    });
    type Maybe<T> = std::result::Result<Option<Arc<Item<T>>>, Failure>;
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
        inner: Box::pin(out),
    }
}

/// 把 `Arc<Item<T>>` 解回 `Item<T>`（正常路径上我们是唯一持有者，不复制数据）。
fn unwrap_item<T: Clone>(a: Arc<Item<T>>) -> Item<T> {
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
            dropped: Arc::new(AtomicUsize::new(0)),
            total,
            sink: None,
            resume_ids: None,
            resume_path: None,
            inner: src.into_stream(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 测试用 `Pie`：数据根指到临时目录（别去碰真实的 `~/.pie`）。
    /// 一条 prompt 在「默认 Pie」下的**真实指纹**（= `Llm`/`Session` 各自会算出的那个）。
    ///
    /// ⚠ 手写 tape / 缓存文件时必须用它：effort 取**客户端归一后的**值、max_tokens 取客户端的兜底值
    /// （`reserved_tokens`）——这两条与 `Llm::effective_effort` / `Session::model_call` 同口径。
    fn key_of(pie: &Pie, msgs: &[Message]) -> String {
        tape_key(
            &pie.config().model,
            pie.inner.client.reasoning_effort(),
            msgs,
            pie.inner.client.max_tokens(),
            None,
            false,
        )
    }

    /// 一条假 usage（缓存/录制的测试里用）。
    fn usage_of(tokens: i64) -> Usage {
        serde_json::from_value(serde_json::json!({
            "prompt_tokens": 1, "completion_tokens": tokens, "total_tokens": 1 + tokens
        }))
        .expect("usage")
    }

    fn pie() -> Pie {
        let dir = std::env::temp_dir().join(format!("pie-sdk-{}", std::process::id()));
        Pie::from_config(Config {
            storage: crate::config::Storage::at(&dir),
            ..Config::default()
        })
        .expect("建 Pie")
    }

    /// 临时文件路径（每个用例一个名字，避免互相踩）。
    fn tmp_jsonl(tag: &str, body: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("pie-batch-{}-{tag}.jsonl", std::process::id()));
        std::fs::write(&p, body).expect("写临时 jsonl");
        p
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

    /// jsonl：空行 / 坏行按 `BadLine::Skip` 跳过，行号与 id 都记下来了。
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

    /// `BadLine::Fail`：坏行变成一条失败，流停在它那里。
    #[tokio::test]
    async fn batch_bad_line_fail_reports_a_failure() {
        let pie = pie();
        let p = tmp_jsonl("fail", "{\"text\":\"a\"}\nnot json\n{\"text\":\"b\"}\n");
        let c: Collected<Value> = pie
            .batch(Json::file(&p).bad_line(BadLine::Fail))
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

    /// `map` 之后 meta 要继承（以前 `Item::new` 会把 source/line 丢掉）。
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

    /// `LlmOptions` 是**按次覆盖**：链式 setter 不改原句柄。
    #[test]
    fn llm_options_chain_and_override() {
        let pie = pie();
        let base = pie.llm();
        assert_eq!(base.model_id(), pie.config().model);

        let hot = base.options(LlmOptions::new().model("m2").temperature(0.9));
        assert_eq!(hot.model_id(), "m2");
        assert_eq!(base.model_id(), pie.config().model, "原句柄不受影响");
        assert_eq!(hot.opts.temperature, Some(0.9));

        // `model` 是「只换模型」的糖
        assert_eq!(base.model("m3").model_id(), "m3");
        assert_eq!(pie.llm().model_id(), pie.config().model);
    }

    /// 根级默认值：`Pie::model` / `Pie::reasoning_effort` 返回**新 `Pie`**，
    /// 影响之后从它派生的 `llm()`；原 `Pie` 不动（共享 client / 取消 / 记账）。
    #[tokio::test]
    async fn pie_level_defaults_are_inherited_by_llm() {
        let base = pie();
        let other = base.clone().model("m-root").reasoning_effort("none");

        // 新 Pie 的默认生效
        assert_eq!(other.config().model, "m-root");
        assert_eq!(other.config().reasoning_effort, "none");
        assert_eq!(other.llm().model_id(), "m-root");
        // 原 Pie 不受影响（各自一份 config）
        assert_eq!(base.llm().model_id(), base.config().model);
        assert_ne!(base.config().reasoning_effort, "none");

        // 句柄上的覆盖 > 根级默认
        assert_eq!(other.llm().model("m-call").model_id(), "m-call");

        // 指纹里能看出根级 effort 变了（同一句话、同一模型 → 不同 key）
        let msgs = vec![Message::user("hi")];
        let k_base = tape_key(
            "m1",
            Some(&base.config().reasoning_effort),
            &msgs,
            None,
            None,
            false,
        );
        let k_none = tape_key("m1", Some("none"), &msgs, None, None, false);
        assert_ne!(k_base, k_none, "思考深度必须进指纹");

        // 根级写错档位 → 第一次调用就报（不静默发出去）
        match base.reasoning_effort("hihg").llm().text("hi").await {
            Err(Error::Args(msg)) => assert!(msg.contains("hihg"), "{msg}"),
            other => panic!("应当报未知档位，实际：{other:?}"),
        }
    }

    /// 思考深度：`reasoning_effort` 是糖；**写错档位在调用时报错**（不静默发给服务端）。
    #[tokio::test]
    async fn reasoning_effort_is_validated_at_call_time() {
        let pie = pie().tape("/tmp/pie-effort-tape.jsonl").expect("空 tape");
        // 合法档位：校验通过 → 去查表 → 缺记录的 Tape 错误（证明“没被 Args 挡住”）
        for ok in ["none", "off", "", "low", "high", "max"] {
            match pie.llm().reasoning_effort(ok).text("hi").await {
                Err(Error::Tape(_)) => {}
                other => panic!("{ok:?} 应当通过校验，实际：{other:?}"),
            }
        }
        // 非法档位：直接 Args，且把可用档位列出来
        match pie.llm().reasoning_effort("hihg").text("hi").await {
            Err(Error::Args(msg)) => {
                assert!(msg.contains("hihg"), "{msg}");
                assert!(msg.contains("high"), "{msg}");
            }
            other => panic!("应当报未知档位，实际：{other:?}"),
        }
        // `ChatRequest` 那条路也校验（不是只挡 LlmOptions）
        let bad = ChatRequest {
            messages: vec![Message::user("hi")],
            reasoning_effort: Some("nope".into()),
            ..Default::default()
        };
        assert!(matches!(pie.llm().complete(bad).await, Err(Error::Args(_))));
    }

    /// 缓存：预置一条 → 命中（不联网）+ `hits().cache == 1`；tape 优先于 cache。
    #[tokio::test]
    async fn cache_hits_offline_and_tape_wins() {
        let dir = std::env::temp_dir().join(format!("pie-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cache_dir = dir.join("cache");
        let tape_path = dir.join("tape.jsonl");

        let msgs = [Message::user("hi")];
        let base = pie();
        let key = key_of(&base, &msgs);
        let reply = |content: &str, tokens: i64| TapeReply {
            content: content.to_string(),
            reasoning: None,
            tool_calls: Vec::new(),
            usage: serde_json::from_value(serde_json::json!({
                "prompt_tokens": 1, "completion_tokens": tokens, "total_tokens": 1 + tokens
            }))
            .unwrap(),
        };

        // 预置缓存文件（等价于「上次跑过、写下了」）
        write_reply(
            &cache_dir.join(format!("{key}.json")),
            &reply("来自缓存", 2),
        )
        .unwrap();

        // ① 只开缓存 → 命中，不联网
        //
        // ⚠ `hits` / `usage` 与调 `cache()` / `model()` 的那个 `Pie` **共享**
        //   （同一个运行时的记账）→ 断言用**增量**，别用绝对值。
        let pie = base.clone().cache(Cache::Dir(cache_dir.clone()));
        let before = pie.hits();
        assert_eq!(pie.llm().text("hi").await.unwrap(), "来自缓存");
        let after = pie.hits();
        assert_eq!(after.cache - before.cache, 1, "缓存命中 1 次");
        assert_eq!(after.tape - before.tape, 0);
        assert_eq!(pie.usage().calls, 1, "缓存命中也算一次「拿到结果」");
        assert_eq!(pie.usage().completion_tokens, Some(2), "用量来自缓存里那条");

        // ② tape 同时存在 → tape 赢（测试替身必须压过缓存），这次不计缓存
        Tape::append(&tape_path, &key, &reply("来自 tape", 9)).unwrap();
        let pie = base.cache(Cache::Dir(cache_dir)).tape(&tape_path).unwrap();
        let before = pie.hits();
        assert_eq!(pie.llm().text("hi").await.unwrap(), "来自 tape");
        let after = pie.hits();
        assert_eq!(after.tape - before.tape, 1, "tape 命中 1 次");
        assert_eq!(after.cache - before.cache, 0, "tape 赢时不去碰缓存");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 默认**不开**缓存（库不该默默拿旧答案）；`Cache::Storage` 落在 `<数据根>/cache/llm/`。
    #[test]
    fn cache_default_off_and_storage_path() {
        assert_eq!(Cache::default(), Cache::Off);
        let pie = pie().cache(Cache::Storage);
        let dir = pie
            .inner
            .cache
            .dir(&pie.config().storage.root)
            .expect("Storage 有目录");
        assert!(dir.ends_with("cache/llm"), "{dir:?}");
        assert!(
            pie.inner
                .cache
                .dir(Path::new("/x"))
                .unwrap()
                .starts_with("/x"),
            "路径跟着数据根走"
        );
    }

    /// 会话与 agent 都从 `Pie` 的配置派生（`Session` 本身仍公开，只是 `Pie` 不再向外发它）。
    #[test]
    fn session_and_agent_come_from_pie() {
        let pie = pie();

        // 落盘会话：id 给什么都行，历史里先只有 system prompt
        let session = pie.build_session(&pie.inner.config, Some(&pie.inner.config.storage.session_dir("sdk-demo")));
        assert!(session.path.ends_with("sdk-demo"), "{:?}", session.path);
        assert_eq!(session.messages.len(), 1);
        assert_eq!(session.messages[0].role, "system");

        // agent = 一条独立会话的 Pie：**惰性**（第一次 chat 才建会话）
        let agent = pie.detached().max_steps(3);
        assert_eq!(agent.steps(), 0);
        assert!(agent.session_usage().is_none(), "还没开会话");
        assert!(agent.session_id().is_none(), "默认不落盘，且还没开会话");
        assert!(agent.history().is_empty());

        // 项目本地版：`at(ws)` → 会话落 `<ws>/.pie_session/`，id = ws 的目录名
        let ws = pie.inner.config.storage.sessions().join("run-1");
        let agent = pie.detached().at(&ws).expect("落盘");
        let dir = agent.session_dir().expect("落过盘就有目录");
        assert!(dir.ends_with(".pie_session"), "{dir:?}");
        assert_eq!(agent.session_id().as_deref(), Some("run-1"));
        assert_eq!(agent.persist_dir(), Some(dir));
    }

    /// 取消：`Pie::cancel()` 之后**不发起新调用**（立刻 `Cancelled`，不联网、不查 tape）；
    /// 复位发生在下一次工作单元（`Chat::run` 开头）；`Agent` 另有一层自己的句柄。
    #[tokio::test]
    async fn cancel_stops_llm_and_agent() {
        let dir = std::env::temp_dir().join(format!("pie-cancel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let tape_path = dir.join("tape.jsonl");

        // 预置一条 tape（证明“取消检查在 tape 之前”：取消了就不该去查表）
        let base = pie();
        let key = key_of(&base, &[Message::user("hi")]);
        Tape::append(
            &tape_path,
            &key,
            &TapeReply {
                content: "来自 tape".into(),
                reasoning: None,
                tool_calls: Vec::new(),
                usage: Usage::default(),
            },
        )
        .unwrap();
        let pie = base.tape(&tape_path).unwrap();

        // ① 没取消 → 命中 tape
        assert_eq!(pie.llm().text("hi").await.unwrap(), "来自 tape");

        // ② 取消 → 立刻 Cancelled（连 tape 都不查），且命中计数不涨
        let handle = pie.clone(); // 提前持一份（`Clone` = 同一支的另一个句柄）
        handle.cancel();
        let hits_before = pie.hits();
        assert!(matches!(pie.llm().text("hi").await, Err(Error::Cancelled)));
        assert_eq!(pie.hits(), hits_before, "取消后不该走到 tape/cache");

        // ③ 恢复：由下一次工作单元自己复位（见 `cancel_is_not_sticky_*` 用例）

        // ④ Agent 也认这一支的取消（入口就挡，不会去联网/建请求）
        pie.cancel();
        let agent = pie.detached();
        assert!(matches!(
            agent.run("随便做点什么").await,
            Err(Error::Cancelled)
        ));

        // ⑤ Agent 自己的句柄：入口也能挡（它拿到的是**会话自己的**信号，粘滞由 `Session` 每轮复位）
        let agent = pie.detached();
        let own = agent.clone();
        own.cancel();
        assert!(matches!(agent.run("再来一次").await, Err(Error::Cancelled)));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **② 的验证**：`cache` / `tape` 现在也管得住 `session`/`agent` 的模型调用
    /// （`Session` 里那层 `ChatIntercept`）。预置一条缓存 → `session.aturn` 不联网就拿到答案。
    #[tokio::test]
    async fn cache_also_covers_session_and_agent() {
        let dir = std::env::temp_dir().join(format!("pie-sess-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cache_dir = dir.join("cache");

        let pie = pie().cache(Cache::Dir(cache_dir.clone()));
        let mut session = pie.build_session(&pie.inner.config, None);

        // 按「Session 会发出去的那串 messages」算指纹（system + 这次 user），预置答案
        let mut msgs = session.messages.clone();
        msgs.push(Message::user("hi"));
        let key = key_of(&pie, &msgs);
        write_reply(
            &cache_dir.join(format!("{key}.json")),
            &TapeReply {
                content: "来自缓存的答复".into(),
                reasoning: None,
                tool_calls: Vec::new(),
                usage: usage_of(7),
            },
        )
        .unwrap();

        let before = pie.hits();
        let answer = session
            .aturn("hi", None, None, RequestOptions::default())
            .await
            .expect("走缓存，不该联网");
        assert_eq!(answer, "来自缓存的答复");
        let after = pie.hits();
        assert_eq!(after.cache - before.cache, 1, "session 也吃缓存");
        assert_eq!(session.usage.calls, 1, "用量照常记进会话");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **②b**：`LlmOptions::cache` 按次覆盖根级默认（这里反过来：根级 `Off`，按次开）。
    #[tokio::test]
    async fn per_call_cache_overrides_root_default() {
        let dir = std::env::temp_dir().join(format!("pie-per-call-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cache_dir = dir.join("cache");

        let pie = pie(); // 根级默认 Cache::Off
        assert_eq!(pie.inner.cache, Cache::Off);
        let key = key_of(&pie, &[Message::user("hi")]);
        write_reply(
            &cache_dir.join(format!("{key}.json")),
            &TapeReply {
                content: "按次开的缓存".into(),
                reasoning: None,
                tool_calls: Vec::new(),
                usage: usage_of(3),
            },
        )
        .unwrap();

        let llm = pie
            .llm()
            .options(LlmOptions::new().cache(Cache::Dir(cache_dir)));
        assert_eq!(llm.text("hi").await.unwrap(), "按次开的缓存");
        assert_eq!(pie.hits().cache, 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **③**：`resume` 接上已有会话；`persist` 撞到已有会话 → 报错（不覆盖别人的历史）。
    #[tokio::test]
    async fn resume_loads_and_persist_refuses_to_overwrite() {
        let dir = std::env::temp_dir().join(format!("pie-resume-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pie = Pie::from_config(Config {
            storage: crate::config::Storage::at(&dir),
            ..Config::default()
        })
        .unwrap();

        // 先造一个「已有内容」的会话并落盘（workspace = `ws`，会话在 `ws/.pie_session/`）
        let ws = dir.join("ws-taken");
        {
            let mut s = pie.build_session(&pie.inner.config, Some(&ws.join(".pie_session")));
            // 直接改 `messages`（`push_message` 是核心私有的）：测试只要「盘上有历史」
            s.messages.push(Message::user("旧问题"));
            s.messages.push(Message::assistant("旧答复"));
            s.save().expect("落盘");
        }

        // 同一个 workspace 再 `at` → **开的时候就报错**（不静默覆盖，也不用等到 run）
        match pie.detached().at(&ws) {
            Err(Error::Args(msg)) => {
                assert!(msg.contains("已经有一条会话"), "{msg}");
                assert!(msg.contains("load"), "{msg}");
            }
            other => panic!("应当拒绝覆盖，实际：{:?}", other.map(|_| ())),
        }

        // load → 历史被接上（旧问题/旧答复都在）
        let agent = pie.detached().load(&ws).expect("恢复");
        let hist = agent.history();
        let roles: Vec<&str> = hist.iter().map(|m| m.role.as_str()).collect();
        assert_eq!(roles, vec!["system", "user", "assistant"], "{roles:?}");
        assert_eq!(hist[2].content_text(), "旧答复");

        // load 一个没有会话的 workspace → 明确报错
        assert!(matches!(
            pie.detached().load(&dir.join("ws-nope")),
            Err(Error::Args(m)) if m.contains("恢复会话失败")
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

    /// tape 回放：不联网，按指纹命中，并把 usage 记到 Pie 上。
    #[tokio::test]
    async fn tape_replays_without_network() {
        let dir = std::env::temp_dir().join(format!("pie-tape-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tape.jsonl");

        // 先按同样的指纹手写一条录制（等价于「昨天 recording 下来的」）。
        // ⚠ effort 一律取「这个 Pie 的默认」（= `config.reasoning_effort`）——它会影响输出，
        //   所以必须进指纹；`None` 只在「完全没设」时出现。
        let key = {
            let p = pie().model("m1");
            key_of(&p, &[Message::user("hi")])
        };
        Tape::append(
            &path,
            &key,
            &TapeReply {
                content: "来自 tape 的回答".to_string(),
                reasoning: None,
                tool_calls: Vec::new(),
                usage: serde_json::from_value(serde_json::json!({
                    "prompt_tokens": 3, "completion_tokens": 5, "total_tokens": 8
                }))
                .unwrap(),
            },
        )
        .unwrap();

        let pie = pie().tape(&path).unwrap();
        let got = pie.llm().model("m1").text("hi").await.unwrap();
        assert_eq!(got, "来自 tape 的回答");

        let usage = pie.usage();
        assert_eq!(usage.calls, 1);
        assert_eq!(usage.total_tokens, Some(8));

        // 指纹变了（换了模型）→ 明确报「tape 里没有这条」
        match pie.llm().model("m2").text("hi").await {
            Err(Error::Tape(msg)) => assert!(msg.contains("tape 里没有这条记录"), "{msg}"),
            other => panic!("应当缺记录，实际：{other:?}"),
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `Pie::tools(..)` 是**设定**：`&str` 按 `--tools` 说明裁内置，`Registry` 直接用。
    #[test]
    fn tools_are_settable_two_ways() {
        let pie = pie();
        assert_eq!(
            pie.builtin_tools().names(),
            vec!["read", "edit", "writ", "bash", "repl"]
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
        assert_eq!(one.build_session(&one.inner.config, None).registry.names(), vec!["read"]);
        // 原来的 `Pie` 不受影响（builder 返回新 Pie）
        assert_eq!(pie.resolved_tools().names().len(), 5);
    }

    /// 指纹要**敏感**：提示词 / 模型 / 温度任一变化都换 key；相同输入必须稳定。
    #[test]
    fn tape_key_is_stable_and_sensitive() {
        let msgs = vec![Message::user("hi")];
        let k = tape_key("m", None, &msgs, None, None, false);
        assert_eq!(k, tape_key("m", None, &msgs, None, None, false), "稳定");
        assert_ne!(k, tape_key("m2", None, &msgs, None, None, false));
        assert_ne!(
            k,
            tape_key("m", None, &[Message::user("hi!")], None, None, false)
        );
        assert_ne!(k, tape_key("m", None, &msgs, None, Some(0.5), false));
        assert_ne!(k, tape_key("m", None, &msgs, Some(10), None, false));
        assert_ne!(k, tape_key("m", None, &msgs, None, None, true));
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
        assert_eq!(a.session_id().as_deref(), Some("ws-shared"));
        a.save()
            .expect("先把历史写盘（下面才测得到“不覆盖”那一条）");
        let b = a.clone();
        assert_eq!(
            b.session_id().as_deref(),
            Some("ws-shared"),
            "clone 是同一个会话"
        );

        // 同一个 workspace 再 `at` → 报错并指路 `load`（不能静默覆盖）
        match base.clone().at(&ws) {
            Err(Error::Args(m)) => {
                assert!(m.contains("已经有一条会话"), "{m}");
                assert!(m.contains("load"), "{m}");
            }
            other => panic!("应当拒绝覆盖，实际：{:?}", other.map(|_| ())),
        }

        // `load` 回来的会话是**新的** Pie（历史一样）
        let r = base.load(&ws).expect("恢复");
        assert_eq!(r.session_id().as_deref(), Some("ws-shared"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **只有一个语义**：`cancel()` ≡ `stop()`（同一个信号、同一套语义）。
    ///
    /// - 之后**能**继续 chat（不粘滞，`Chat::run` 开头复位）；
    /// - 停的时候在飞会立刻中断、本链后续回合不跑；
    /// - 子任务跟着停，父与兄弟不动。
    #[tokio::test]
    async fn cancel_is_not_sticky_and_propagates_downward_only() {
        let dir = std::env::temp_dir().join(format!("pie-cancel-one-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let base = Pie::from_config(Config {
            storage: crate::config::Storage::at(&dir),
            ..Config::default()
        })
        .unwrap();
        let tape_path = dir.join("tape.jsonl");
        chat_tape(&base, &tape_path, &[("hi", "hello"), ("hi", "again")]);
        let pie = base.tape(&tape_path).unwrap();

        // ① 取消 → 下一次也能继续（没有“复位”接口）
        pie.cancel();
        assert!(pie.cancelled());
        assert_eq!(
            pie.chat("hi").await.expect("不粘滞：下一次照常").text,
            "hello"
        );
        assert!(!pie.cancelled(), "链条跑完就回到未停状态");

        // ② stop 与 cancel 是同一个信号
        pie.cancel();
        assert!(pie.cancelled());
        assert_eq!(pie.chat("hi").await.expect("stop 之后也照常").text, "again");

        // ③ 往上不传：子停 → 父不动
        let child = pie.fork(Inherit::None).expect("派生");
        child.cancel();
        assert!(child.cancelled());
        assert!(!pie.cancelled(), "子停不该影响父");

        // ④ 往下传：父停 → 已有子任务停、之后派生的也停
        pie.cancel();
        assert!(child.cancelled(), "父停要连坐已有子任务");
        let later = pie.fork(Inherit::None).expect("父停之后再生一个");
        assert!(later.cancelled(), "父已停 → 新派生的也处于停态");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 一次对话的**指纹表**：`[system, user(a)]` → `A`，`[system, user(a), assistant(A), user(b)]` → `B`。
    /// `fork(..).persist(..)`：**上下文带走、身份落盘**（这是 `fork` 与 `persist` 的分工）。
    #[tokio::test]
    async fn persist_after_fork_keeps_the_context() {
        let dir = std::env::temp_dir().join(format!("pie-persist-fork-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let base = Pie::from_config(Config {
            storage: crate::config::Storage::at(&dir),
            ..Config::default()
        })
        .unwrap();
        let tape_path = dir.join("tape.jsonl");
        chat_tape(&base, &tape_path, &[("第一问", "第一答")]);
        let pie = base.clone().tape(&tape_path).unwrap();
        let out = pie.chat("第一问").await.expect("回放");
        assert_eq!(out.text, "第一答");

        // 派生（带父历史）→ 落身份
        let child = pie.fork(Inherit::Forked).expect("fork");
        let texts: Vec<String> = child.history().iter().map(|m| m.content_text()).collect();
        assert!(
            texts.iter().any(|t| t == "第一问") && texts.iter().any(|t| t == "第一答"),
            "fork 带过来的历史不能丢：{texts:?}"
        );
        // 2026-11-23 起 `at` **只开新会话**（槽非空就报错）：要带着父历史换落点这条路没了，
        // 子会话住 `<父>/children/<key>`，要自定义落点就 `at(ws)` 开一条新的。
        assert!(
            matches!(
                child.at(&dir.join("ws-kid")),
                Err(Error::Args(m)) if m.contains("已经有会话")
            ),
            "fork 之后再 at 应当被拒绝"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    pub(super) fn chat_tape(pie: &Pie, path: &std::path::Path, pairs: &[(&str, &str)]) {
        let sys = pie.build_session(&pie.inner.config, None).messages[0].clone();
        let mut msgs = vec![sys];
        for (input, reply) in pairs {
            msgs.push(Message::user(*input));
            Tape::append(
                path,
                &key_of(pie, &msgs),
                &TapeReply {
                    content: (*reply).to_string(),
                    reasoning: None,
                    tool_calls: Vec::new(),
                    usage: usage_of(2),
                },
            )
            .unwrap();
            msgs.push(Message::assistant(*reply));
        }
    }

    /// `p.chat("a").chat("b")` 与逐次 `await` **等价**：两种写法都支持，历史都累积。
    #[tokio::test]
    async fn chat_chains_and_steps_are_equivalent() {
        let dir = std::env::temp_dir().join(format!("pie-chat-chain-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let base = Pie::from_config(Config {
            storage: crate::config::Storage::at(&dir),
            ..Config::default()
        })
        .unwrap();
        let tape_path = dir.join("tape.jsonl");
        chat_tape(&base, &tape_path, &[("a", "A"), ("b", "B")]);
        let base = base.tape(&tape_path).unwrap();

        // ① 攒一次跑一次
        let out = base.chat("a").chat("b").await.expect("跑完");
        assert_eq!(out.texts, vec!["A", "B"]);
        assert_eq!(out.text, "B");
        assert_eq!(out.steps, 2, "两轮两条会话");
        let roles: Vec<String> = base
            .history()
            .iter()
            .map(|m| format!("{}:{}", m.role, m.content_text()))
            .collect();
        assert_eq!(roles.len(), 5, "{roles:?}");
        assert_eq!(roles[3..], ["user:b", "assistant:B"], "{roles:?}");
        assert_eq!(base.usage().calls, 2, "也记到了 Pie 上");

        // ② 逐次跑（另一个 Pie，同一份 tape）→ 同样的结果
        let base2 = Pie::from_config(Config {
            storage: crate::config::Storage::at(&dir.join("b")),
            ..Config::default()
        })
        .unwrap();
        let tape2 = dir.join("tape2.jsonl");
        chat_tape(&base2, &tape2, &[("a", "A"), ("b", "B")]);
        let p2 = base2.tape(&tape2).unwrap();
        assert_eq!(p2.chat("a").await.unwrap().text, "A");
        assert_eq!(p2.chat("b").await.unwrap().text, "B");
        assert_eq!(p2.history().len(), 5);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 队列语义：`then` 用上一轮答复算下一句；`until` 提前结束；`max_turns` 封顶。
    #[tokio::test]
    async fn chat_then_until_and_max_turns() {
        let dir = std::env::temp_dir().join(format!("pie-chat-until-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let base = Pie::from_config(Config {
            storage: crate::config::Storage::at(&dir),
            ..Config::default()
        })
        .unwrap();
        let tape_path = dir.join("tape.jsonl");
        chat_tape(
            &base,
            &tape_path,
            &[("a", "A"), ("用 A 接着", "STOP"), ("不该跑到", "X")],
        );
        let pie = base.tape(&tape_path).unwrap();

        let mut seen = Vec::new();
        let out = pie
            .chat("a")
            .then(|prev| format!("用 {prev} 接着"))
            .chat("不该跑到")
            .until(|r: Round| r.last == "STOP")
            .max_turns(5)
            .on_turn(|r| seen.push((r.round, r.last.to_string())))
            .await
            .expect("跑完");

        assert_eq!(out.texts, vec!["A", "STOP"], "until 命中后不再跑第三步");
        assert_eq!(seen, vec![(1, "A".into()), (2, "STOP".into())]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `until`：同一句重复发，直到命中；**历史继续累积**（每轮都带着上文的指纹）。
    #[tokio::test]
    async fn until_repeats_the_last_step_until_the_predicate_hits() {
        let dir = std::env::temp_dir().join(format!("pie-chat-repeat-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let base = Pie::from_config(Config {
            storage: crate::config::Storage::at(&dir),
            ..Config::default()
        })
        .unwrap();
        let tape_path = dir.join("tape.jsonl");
        chat_tape(
            &base,
            &tape_path,
            &[
                ("扩容", "多 2 个"),
                ("扩容", "多 1 个"),
                ("扩容", "已无新增"),
            ],
        );
        let pie = base.tape(&tape_path).unwrap();

        // 只有一步：`until` 让它重复到命中
        let mut rounds = 0;
        let out = pie
            .chat("扩容")
            .until(|r: Round| r.last.contains("已无新增"))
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

    /// `batch` 给每个 item 的 `Ctx::pie` 必须是**无会话**的运行时视图：
    /// 那样 8 条并发样本里的 `ctx.pie().chat(..)` 才不会写进同一条对话。
    #[tokio::test]
    async fn batch_ctx_pie_is_a_runtime_view() {
        let pie = pie();
        let runtime_only = pie
            .batch(vec![1, 2])
            .map(|ctx, _it| async move {
                assert!(
                    ctx.pie().session_id().is_none(),
                    "item 拿到的 Pie 不该带会话"
                );
                assert!(matches!(ctx.pie().chat("x").run().await, Err(_)));
                let persisted = ctx.pie().has_persisted_session();
                Ok::<bool, Error>(persisted)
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

    /// 单回合的 tape 条目：`prefix + [user(input)]` → `reply`。
    fn one_turn(pie: &Pie, path: &std::path::Path, prefix: &[Message], input: &str, reply: &str) {
        let mut msgs = prefix.to_vec();
        msgs.push(Message::user(input));
        Tape::append(
            path,
            &key_of(pie, &msgs),
            &TapeReply {
                content: reply.to_string(),
                reasoning: None,
                tool_calls: Vec::new(),
                usage: usage_of(1),
            },
        )
        .unwrap();
    }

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
        let base = Pie::from_config(Config {
            storage: crate::config::Storage::at(&dir),
            ..Config::default()
        })
        .unwrap();
        let tape_path = dir.join("tape.jsonl");
        let sys = base.build_session(&base.inner.config, None).messages[0].clone();
        one_turn(&base, &tape_path, &[sys], "打个招呼", "R0");
        let pie = base.tape(&tape_path).unwrap();

        pie.chat("打个招呼").await.expect("一回合");

        let text = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
        assert!(text.contains("回合完成"), "事件没发出来：\n{text}");
        assert!(text.contains("pie::chat"), "target 不对：\n{text}");
    }

    /// `Spawn::progress(..)`：每完成一条就喂一次 `ProgressState`（`done` 往前走、最后收尾）。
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
            .each(|_p, it| ok(it.data.to_string()))
            .concurrency(1)
            .progress(Rec(seen2, finished2))
            .collect()
            .await
            .expect("两条都跑完");

        assert_eq!(rows.len(), 2);
        let done = seen.lock().unwrap().clone();
        assert!(!done.is_empty(), "进度至少要喂一次");
        assert_eq!(done.last().copied(), Some(2u64), "最后一条数到 2：{done:?}");
        assert!(
            finished.load(std::sync::atomic::Ordering::SeqCst),
            "收尾要调一次 finish"
        );
    }

    /// `spawn(..).prompt(..)`：每条 item 一条**独立**会话，父对话不动。
    #[tokio::test]
    async fn spawn_prompt_runs_one_session_per_item() {
        let dir = std::env::temp_dir().join(format!("pie-spawn-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let base = Pie::from_config(Config {
            storage: crate::config::Storage::at(&dir),
            ..Config::default()
        })
        .unwrap();
        let tape_path = dir.join("tape.jsonl");
        let sys = base.build_session(&base.inner.config, None).messages[0].clone();
        one_turn(&base, &tape_path, &[sys.clone()], "为 #0 做 task", "R0");
        one_turn(&base, &tape_path, &[sys], "为 #1 做 task", "R1");
        let pie = base.tape(&tape_path).unwrap();

        let rows = pie
            .spawn(vec!["a", "b"])
            .prompt("为 {id} 做 task")
            .concurrency(2)
            .collect()
            .await
            .expect("两条都跑完");

        assert_eq!(rows.len(), 2);
        let mut keys: Vec<&str> = rows.iter().map(|r| r.key.as_str()).collect();
        keys.sort();
        assert_eq!(keys, vec!["#0", "#1"]);
        // 顺序不保证（并发），按 key 取
        let r0 = rows.iter().find(|r| r.key == "#0").unwrap();
        assert_eq!(r0.text, "R0");
        assert_eq!(r0.steps, 1);
        assert_eq!(r0.usage.calls, 1);
        // 父 Pie 上没有会话：spawn 不改父对话
        assert_eq!(pie.session_id(), None);
        assert!(pie.history().is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `Inherit::Forked`：子会话**带着父的历史**（但 system 与工具消息不进）。
    #[tokio::test]
    async fn spawn_forked_inherits_parent_history() {
        let dir = std::env::temp_dir().join(format!("pie-spawn-fork-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let base = Pie::from_config(Config {
            storage: crate::config::Storage::at(&dir),
            ..Config::default()
        })
        .unwrap();
        let tape_path = dir.join("tape.jsonl");
        let sys = base.build_session(&base.inner.config, None).messages[0].clone();
        // 父对话一回合
        chat_tape(&base, &tape_path, &[("父任务", "父答复")]);
        // 子任务：前缀里有父的那两轮 → 指纹才能对上
        let parent_hist = vec![
            sys.clone(),
            Message::user("父任务"),
            Message::assistant("父答复"),
        ];
        one_turn(&base, &tape_path, &parent_hist, "接着父的干", "子产出");
        let pie = base.tape(&tape_path).unwrap();

        // 先在主会话里跑出那一段历史
        pie.chat("父任务").await.expect("父回合");
        assert_eq!(pie.history().len(), 3, "system + 父一问一答");

        // None 的子任务拿不到父历史 → tape 里没有这条 → 报缺记录
        let isolated = pie
            .spawn(vec!["x"])
            .each(|child, _it| async move { child.chat("接着父的干").await.map(|o| o.text) })
            .collect()
            .await;
        assert!(
            isolated.expect("批本身跑完").is_empty(),
            "None 子任务缺 tape → 该条按 Keep 策略被丢"
        );

        // Forked 的子任务看得到父历史 → 命中
        let forked = pie
            .clone()
            .spawn(vec!["x"])
            .inherit(Inherit::Forked)
            .each(|child, _it| async move { child.chat("接着父的干").await.map(|o| o.text) })
            .collect()
            .await
            .expect("Forked 子任务");
        assert_eq!(forked.len(), 1);
        assert_eq!(forked[0].text, "子产出");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 子会话落在 `<父会话目录>/children/<key>/`，header 里带 `parent`（否则 `pie -r` 会抢走它）。
    #[tokio::test]
    async fn children_live_under_the_parent_session() {
        let dir = std::env::temp_dir().join(format!("pie-children-dir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let base = Pie::from_config(Config {
            storage: crate::config::Storage::at(&dir),
            ..Config::default()
        })
        .unwrap();
        let tape_path = dir.join("tape.jsonl");
        let sys = base.build_session(&base.inner.config, None).messages[0].clone();
        one_turn(&base, &tape_path, &[sys], "为 #0 做 task", "R0");
        let pie = base
            .tape(&tape_path)
            .unwrap()
            .at(&dir.join("ws-parent"))
            .unwrap();

        let rows = pie
            .spawn(vec!["a"])
            .prompt("为 {id} 做 task")
            .collect()
            .await
            .expect("一条子任务");
        assert_eq!(rows.len(), 1);

        let child_dir = rows[0].session_dir.clone().expect("父落盘 → 子有目录");
        assert!(
            child_dir.starts_with(dir.join("ws-parent").join(SESSION_DIR)),
            "子会话必须在**父会话目录**下面（不能跑到 cwd）：{}",
            child_dir.display()
        );
        assert!(
            child_dir.ends_with("children/#0"),
            "应当落在 <父>/children/<key>：{}",
            child_dir.display()
        );
        assert!(
            child_dir.join(crate::entry::FILE).exists(),
            "子会话应当写盘"
        );

        // 父会话标在 header 里（`meta.json` 已退场，header.parent 是唯一的父引用）
        let header =
            crate::entry::read(&child_dir.join(crate::entry::FILE)).expect("读子会话");
        assert_eq!(
            header.header.parent.as_ref().map(|p| p.session.as_str()),
            Some("ws-parent"),
            "子会话必须在 header 里标 parent"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `Chat::tools(..)` 是**从这一步起**生效（不消耗回合）；整链换则用 `p.clone().tools(..)`。
    #[tokio::test]
    async fn chat_tools_switch_from_that_step_on() {
        let dir = std::env::temp_dir().join(format!("pie-chat-tools-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let base = Pie::from_config(Config {
            storage: crate::config::Storage::at(&dir),
            ..Config::default()
        })
        .unwrap();
        let tape_path = dir.join("tape.jsonl");
        chat_tape(&base, &tape_path, &[("一", "A"), ("二", "B")]);
        let pie = base.tape(&tape_path).unwrap();

        // 先记下每一步实际生效的工具集（用 set_tools 的副作用没法从外面看，改从 on_turn 侧不可得，
        // 所以这里断言的“可观测面”是：换工具不占用回合）
        let out = pie
            .chat("一")
            .tools("read")
            .chat("二")
            .await
            .expect("两回合都跑");
        assert_eq!(out.texts, vec!["A", "B"], "Tools 步不消耗回合");
        assert_eq!(out.steps, 2);
        // 换工具**真的落到了这次对话的会话上**（链跑完后会话回到槽里，能读到）
        assert_eq!(
            pie.with_session(|s| s
                .registry
                .names()
                .iter()
                .map(|n| n.to_string())
                .collect::<Vec<_>>()),
            Some(vec!["read".to_string()]),
            "`.tools(\"read\")` 之后的回合应当用 read"
        );

        // 对照：整链换（`p.clone().tools(..)`）也算在同一段历史上
        let all = pie.clone().tools("read");
        assert_eq!(all.resolved_tools().names(), vec!["read"]);

        // 循环里换不了工具集：`.until(..)` 之后的 `.tools(..)` 是死代码 → 明确报错
        match pie
            .chat("扩")
            .until(|r: Round| r.last == "够")
            .max_turns(2)
            .tools("read")
            .run()
            .await
        {
            Err(Error::Args(m)) => assert!(m.contains("until") || m.contains("循环"), "{m}"),
            other => panic!("应当拒掉，实际：{:?}", other.map(|o| o.texts)),
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `Spawn::tools(..)`：这一批的子任务用指定工具集（父 `Pie` 的工具集不受影响）。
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
            .each({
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
            .collect()
            .await
            .expect("两条都跑完");
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].text, "read", "子任务工具集来自 Spawn::tools");
        assert_eq!(kept.lock().unwrap().len(), 2, "两条都只看到 read");

        // 父 Pie 不受影响：自己新建的会话仍是内置五件
        assert_eq!(pie.resolved_tools().names().len(), 5);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 预算与必备参数：开跑前就拒（不租会话、不发请求）。
    #[tokio::test]
    async fn spawn_rejects_over_budget_and_missing_spec() {
        let pie = pie();

        // 没说每条跑什么
        match pie.spawn(vec!["a"]).collect().await {
            Err(Error::Args(m)) => assert!(m.contains("prompt") || m.contains("each"), "{m}"),
            other => panic!("应当拒掉，实际：{:?}", other.map(|v| v.len())),
        }

        // 条数超预算
        match pie
            .spawn(vec!["a", "b", "c"])
            .prompt("x")
            .budget(Budget::default().children(2))
            .collect()
            .await
        {
            Err(Error::Args(m)) => assert!(m.contains("预算"), "{m}"),
            other => panic!("应当拒掉，实际：{:?}", other.map(|v| v.len())),
        }
        assert_eq!(pie.session_id(), None, "拒掉时不该建会话");
    }

    /// `Inherit::Brief`：经验包被拼进**子会话的 system prompt**（前缀对所有子任务相同）。
    #[test]
    fn fork_with_brief_injects_into_system_prompt() {
        let pie = pie();
        let brief = Brief::new("规则：每条 task 必须有失败模式。");
        let child = pie.fork(Inherit::Brief(&brief)).expect("派生");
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
        assert_eq!(pie.fork(Inherit::None).unwrap().history().len(), 1);
        assert_eq!(pie.fork(Inherit::Forked).unwrap().history().len(), 1);
    }

    // ------------------------------------------------------------ 在飞中断 / 并发 / 取消传播 / 前缀一致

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
            p.cancelled(),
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
                    .prompt("为 {id} 干活")
                    .concurrency(3)
                    .collect()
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

    /// `Inherit::Forked` 的**前缀一致性**：子会话的 system 与父逐字节相同、历史正文与父一致。
    /// （这就是 `Forked` 能靠前缀缓存把“N 倍父历史”折价回来的前提。）
    #[tokio::test]
    async fn forked_child_prefix_matches_the_parent() {
        let dir = std::env::temp_dir().join(format!("pie-forked-prefix-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let base = Pie::from_config(Config {
            storage: crate::config::Storage::at(&dir),
            ..Config::default()
        })
        .unwrap();
        let tape_path = dir.join("tape.jsonl");
        chat_tape(&base, &tape_path, &[("一", "A"), ("二", "B")]);
        let pie = base.tape(&tape_path).unwrap();

        pie.chat("一").chat("二").await.expect("父两回合");
        let parent = pie.history();
        assert_eq!(parent.len(), 5, "system + 2×(user+assistant)");

        let child = pie.fork(Inherit::Forked).expect("派生");
        let seeded = child.history();

        // ① system 完全相同（skill/brief 段若不同，前缀缓存就废了）
        assert_eq!(
            seeded[0].content_text(),
            parent[0].content_text(),
            "子会话的 system 必须与父逐字节相同"
        );
        // ② 历史正文与前缀一致（角色 + 文本，按顺序）
        let pairs = |msgs: &[Message]| -> Vec<(String, String)> {
            msgs.iter()
                .map(|m| (m.role.clone(), m.content_text()))
                .collect()
        };
        assert_eq!(pairs(&seeded)[1..], pairs(&parent)[1..], "历史前缀必须一致");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `Inherit::Brief` 的**同前缀**性质：同一份 brief 派出的子任务，system prompt 逐字节相同
    /// （brief 段对所有子任务一致，每条不同的东西只该出现在最后那句 prompt 里）。
    #[test]
    fn brief_children_share_the_same_system_prompt() {
        let pie = pie();
        let brief = Brief::new("## 规则\n每条 task 必须有失败模式。");
        let a = pie.fork(Inherit::Brief(&brief)).expect("a");
        let b = pie.fork(Inherit::Brief(&brief)).expect("b");
        assert_eq!(
            a.history()[0].content_text(),
            b.history()[0].content_text(),
            "同一份 brief → 同一个 system prompt"
        );
        // 与没有 brief 的会话确实不同（brief 真的进去了），且父会话不受影响
        let plain = pie.build_session(&pie.inner.config, None);
        assert_ne!(
            a.history()[0].content_text(),
            plain.messages[0].content_text()
        );
        assert!(pie.history().is_empty(), "父不该被 fork 影响");
    }

    /// 经验包快照：`<子会话>/brief/<sha8>.md`（内容寻址 → 同版 brief 的子任务共享一个文件），
    /// `ChildOutcome.brief` 报出 sha —— 产物因此能回答"是哪版经验生成的"。
    #[tokio::test]
    async fn brief_snapshot_is_written_and_reported() {
        let dir = std::env::temp_dir().join(format!("pie-brief-sha-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let base = Pie::from_config(Config {
            storage: crate::config::Storage::at(&dir),
            ..Config::default()
        })
        .unwrap();
        let brief = Brief::new("规则：场景必须含失败模式");
        // tape 指纹含 system prompt —— 带 brief 的子会话 system 不同，所以要按它录
        let sys = base
            .clone()
            .fork(Inherit::Brief(&brief))
            .expect("fork")
            .history()[0]
            .clone();
        let tape_path = dir.join("tape.jsonl");
        one_turn(&base, &tape_path, &[sys], "为 #0 做 task", "R0");
        let pie = base
            .tape(&tape_path)
            .unwrap()
            .at(&dir.join("ws-brief-p"))
            .unwrap();

        let rows = pie
            .spawn(vec!["a"])
            .inherit(Inherit::Brief(&brief))
            .prompt("为 {id} 做 task")
            .collect()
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

    /// `until` 的三种写法：子串 / 同步闭包 / **异步闭包**（`Box::pin(async move { … })`）。
    #[tokio::test]
    async fn until_accepts_text_sync_and_async() {
        let dir = std::env::temp_dir().join(format!("pie-until-3forms-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let base = Pie::from_config(Config {
            storage: crate::config::Storage::at(&dir),
            ..Config::default()
        })
        .unwrap();
        let tape_path = dir.join("tape.jsonl");
        chat_tape(
            &base,
            &tape_path,
            &[("扩", "多 2 个"), ("扩", "已无新增")],
        );
        // 异步闭包：判据里可以 `await`（判分模型 / 查远程都是这个形状）
        let pie = base.tape(&tape_path).unwrap();
        let out = pie
            .chat("扩")
            .until(|r: Round| Box::pin(async move { r.last.contains("已无新增") }))
            .max_turns(6)
            .await
            .unwrap();
        assert_eq!(out.texts, vec!["多 2 个", "已无新增"]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `until` 的纪律：它会**重复最后一步**，所以必须有 `.max_turns(n)` 兑底（否则死循环）。
    /// 这个检查在租会话**之前**。
    #[tokio::test]
    async fn until_requires_a_turn_cap() {
        let pie = pie();
        match pie
            .chat("再扩")
            .until(|r: Round| r.last == "够")
            .run()
            .await
        {
            Err(Error::Args(m)) => assert!(m.contains("max_turns"), "{m}"),
            other => panic!("应当拒掉，实际：{:?}", other.map(|o| o.texts)),
        }
        // 这个错误不该顺手把会话建出来
        assert_eq!(pie.session_id(), None);
    }
}
