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
    ChunkEvent, LlmClient, LlmError, LlmResult, Message, RequestOptions, ToolCall, Usage,
    UsageTracker,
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
    /// 被取消（`Pie::cancel()` / `Agent::cancel_handle()` 触发）。
    ///
    /// 与「失败」分开：调用方通常要把「用户喊停」和「出错了」区别对待（不重试、不报警）。
    Cancelled,
    /// 调用方给错了东西（空选项、模型没按格式回答…）。
    Args(String),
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
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Llm(e) => Some(e),
            Self::Io(e) => Some(e),
            Self::Json(e) => Some(e),
            Self::Tape(_) | Self::Args(_) | Self::Cancelled => None,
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
    cancel: Cancel,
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
                cancel: Cancel::default(),
                usage: Mutex::new(UsageTracker::default()),
                tape: None,
                record: None,
                cache: Cache::default(),
                hits: Arc::new(HitsCounter::default()),
            }),
        })
    }

    /// 从**指定路径**读配置。两种形态（见 [`Config::load`]）：
    ///
    ///   - **目录** → 读 `<dir>/config.toml`（缺了就报错），且**数据根 = `dir`**
    ///     （sessions/ · cache/ · files/ 都落在那个目录里）；
    ///   - **文件** → 读它（缺了就报错），数据根仍按 `PIE_HOME` → `<cwd>/.pie` → `~/.pie`。
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        let config = Config::load(Some(path.as_ref())).map_err(|e| Error::Args(e.to_string()))?;
        Self::from_config(config)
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

    /// 一个**落盘会话**（`id = None` → 按时间戳新建目录），工具用 [`Pie::builtin_tools`]。
    ///
    /// 要历史/压缩/工具循环的完整语义就用它；只是想问一句模型用 [`Pie::llm`]。
    pub fn session(&self, id: Option<&str>) -> Session {
        let session = Session::new(
            &self.inner.config,
            id,
            (*self.inner.client).clone(),
            self.builtin_tools(),
        );
        self.attach_intercept(session)
    }

    /// 给会话装上 tape/cache 的中间层（没开就原样返回）。
    fn attach_intercept(&self, session: Session) -> Session {
        match self.inner.interceptor() {
            Some(i) => session.intercept_with(i),
            None => session,
        }
    }

    /// 一个 **agent**（= 一条任务的会话）：默认 ephemeral（不落盘）、工具用
    /// [`Pie::builtin_tools`]（那五件）、模型/思考深度继承这个 `Pie` 的默认值。
    ///
    /// 用法：`pie.agent().max_steps(8).run("…").await?`；要落盘就 `.persist(Some("runs/x"))`。
    pub fn agent(&self) -> Agent {
        Agent::new(Arc::clone(&self.inner), AgentConfig::default())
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

    /// 按 `--tools` 那套说明**裁剪**工具集（`"read,ls,grep"` = read + 只允许 ls/grep 的 shell）。
    ///
    /// 结果可以直接交给 `Batch::tools(..)`，或 `pie.session(None)` 之后 `Session::tools(..)`。
    pub fn tools(&self, spec: &str) -> Registry {
        crate::tools::tools_from_spec(Some(spec), Registry::new(self.inner.config.tool_defaults()))
    }

    pub fn config(&self) -> &Config {
        &self.inner.config
    }

    /// 取消这个 `Pie` 下面的一切在飞调用（`Esc` / `Ctrl-C` 的落点）。
    ///
    /// - **粘滞**：`cancel()` 之后新的调用立刻 `Error::Cancelled`（不联网、不查 tape/缓存），
    ///   要接着用就 `pie.cancel().reset()`；
    /// - **在飞也停**：模型请求 future 被 drop（连接断开 = 省 token），`Agent::run` 会先让
    ///   那条会话按自己的逻辑收尾（历史里留一条终止记录）再返回 `Cancelled`；
    /// - 粒度：一个 `Pie` 一个信号；`Agent::cancel_handle()` 是**每条 agent 自己的**，
    ///   两层互相独立（想只停某一条就用后者）。
    pub fn cancel(&self) -> Cancel {
        self.inner.cancel.clone()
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

impl Inner {
    /// 复制一份 `Inner` 但换掉 tape / record（`Arc` 字段照旧共享 → 取消与记账不断）。
    fn with_tape(&self, tape: Option<Arc<Tape>>) -> Self {
        Self {
            config: self.config.clone(),
            client: Arc::clone(&self.client),
            cancel: self.cancel.clone(),
            usage: Mutex::new(self.usage()),
            tape,
            record: self.record.clone(),
            cache: self.cache.clone(),
            hits: Arc::clone(&self.hits),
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
            cancel: self.cancel.clone(),
            usage: Mutex::new(self.usage()),
            tape: self.tape.clone(),
            record: self.record.clone(),
            cache: self.cache.clone(),
            hits: Arc::clone(&self.hits),
        }
    }

    fn with_record(&self, record: Option<PathBuf>) -> Self {
        Self {
            config: self.config.clone(),
            client: Arc::clone(&self.client),
            cancel: self.cancel.clone(),
            usage: Mutex::new(self.usage()),
            tape: self.tape.clone(),
            record,
            cache: self.cache.clone(),
            hits: Arc::clone(&self.hits),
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

    /// 把一份**累计**（会话/agent 的 `UsageTracker`）并进来：`calls` 与 token 都取「更大者」不现实，
    /// 所以这里按「本次增量」的方式用 —— 调用方传进来的是**这次新增**的用量。
    fn record_usage_total(&self, delta: &UsageTracker) {
        let mut u = self.usage.lock().unwrap_or_else(|e| e.into_inner());
        u.calls += delta.calls;
        fn add(dst: &mut Option<i64>, src: Option<i64>) {
            *dst = Some(dst.unwrap_or(0) + src.unwrap_or(0));
        }
        add(&mut u.prompt_tokens, delta.prompt_tokens);
        add(&mut u.completion_tokens, delta.completion_tokens);
        add(&mut u.total_tokens, delta.total_tokens);
        add(&mut u.reasoning_tokens, delta.reasoning_tokens);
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

// ---------------------------------------------------------------- Agent（一条任务的会话）

/// `Agent` 的可调项（都返回 `Self`，`run` 之前设）。
#[derive(Clone, Default)]
pub struct AgentConfig {
    /// 工具集（`None` = `Pie::tools()` 那五件内置）。
    tools: Option<Registry>,
    /// 单回合最多问几次模型（`None` = 不限，跟随 `Session::aturn` 口径）。
    max_steps: Option<usize>,
    /// 同一批 `tool_call` 是否并发（`None` = 跟随配置 `parallel_tools`）。
    parallel_tools: Option<bool>,
    /// 落盘的会话 id / 目录（`None` = ephemeral，不落盘）。
    session: Option<String>,
}

/// 一条任务的 agent：一个会话 + 一串回合。
///
/// 与 [`Llm`] 的区别：这里有**工具循环**（模型可以调 read/bash/edit… 再接着想）、有**历史**，
/// 也就能跑「写代码 → 跑测试 → 修」这种事；要落盘/续聊就 `.persist(id)`。
pub struct Agent {
    pie: Arc<Inner>,
    cfg: AgentConfig,
    session: Option<Session>,
    /// 累计回合步数（= 这个 agent 一共问了几次模型；从 `Session.usage.calls` 的差值算）
    steps: usize,
    /// 会话是从磁盘**恢复**来的（`resume`）：允许覆盖同 id 的已有会话。
    resumed: bool,
}

impl Agent {
    fn new(pie: Arc<Inner>, cfg: AgentConfig) -> Self {
        let mut me = Self {
            pie,
            cfg,
            session: None,
            steps: 0,
            resumed: false,
        };
        me.rebuild();
        me
    }

    /// 换工具集（默认 `Pie::tools()`）。
    pub fn tools(mut self, tools: Registry) -> Self {
        self.cfg.tools = Some(tools);
        self.rebuild(); // 会话里握着工具集 → 重建
        self
    }

    /// 单回合最多几步（默认不限）。
    pub fn max_steps(mut self, n: usize) -> Self {
        self.cfg.max_steps = Some(n);
        self
    }

    /// 同一批 `tool_call` 是否并发（默认跟随配置）。
    pub fn parallel_tools(mut self, on: bool) -> Self {
        self.cfg.parallel_tools = Some(on);
        self
    }

    /// 落盘：之后历史/用量会写进 `<数据根>/sessions/<id>/`（`None` = ephemeral 不落盘）。
    pub fn persist(mut self, id: Option<&str>) -> Self {
        self.cfg.session = Some(id.unwrap_or_default().to_string());
        self.resumed = false;
        self.rebuild();
        self
    }

    /// **接着一个已有会话跑**（`Session::load` 恢复历史/用量/压缩记录）。
    ///
    /// 与 [`Agent::persist`] 的区别：`persist` 是「用这个 id 开一个**新**会话」（同 id 已有内容
    /// 会报错，见 [`Agent::run`]）；`resume` 是「把旧的接上」。
    pub fn resume(mut self, id: &str) -> Result<Self> {
        let pie = &self.pie;
        let tools = self
            .cfg
            .tools
            .clone()
            .unwrap_or_else(|| Registry::new(pie.config.tool_defaults()));
        let dir = Session::path_for(&pie.config, Some(id));
        let session = Session::load(&dir, &pie.config, (*pie.client).clone(), tools)
            .map_err(|e| Error::Args(format!("恢复会话失败（{}）：{e}", dir.display())))?;
        let session = match self.pie.interceptor() {
            Some(i) => session.intercept_with(i),
            None => session,
        };
        self.session = Some(session);
        self.cfg.session = Some(id.to_string());
        self.resumed = true;
        Ok(self)
    }

    /// 这条 agent **自己的**取消句柄（停这一条，不影响同 `Pie` 下的别的）。
    ///
    /// 用法：`let stop = agent.cancel_handle();` 之后再 `agent.run(..).await`——句柄可以拿在
    /// 另一个任务/线程里，随时 `stop.cancel()`。（`run` 借用 `&mut self`，所以必须先取句柄。）
    pub fn cancel_handle(&self) -> Cancel {
        self.session_ref().cancel_handle()
    }

    /// 跑一个回合（`task` 就是用户那句话），返回模型最终答复。
    ///
    /// 同一个 `Agent` 可以连着跑多次——**历史累积**（第二句能看到第一句），这也是「批任务里
    /// 一条样本分多步」的写法。回合内失败返回 [`Error::Llm`]；被取消返回 [`Error::Cancelled`]
    /// （历史里会留一条终止记录，这是 `Session::aturn` 自己做的）。
    pub async fn run(&mut self, task: &str) -> Result<String> {
        self.check_no_overwrite()?;
        // 两层取消：`.cancel_handle()`（停这一条）+ `Pie::cancel()`（停这个根下面的一切）
        let pie_stop = self.pie.cancel.clone();
        let own_stop = self.cancel_handle();
        if pie_stop.is_cancelled() || own_stop.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let calls_before = self.session_ref().usage.calls;
        // 模型/思考深度继承 Pie 的默认（`RequestOptions` 是**按次**覆盖，这里把它们显式传下去）
        let model = self.pie.config.model.clone();
        let effort = self.pie.config.reasoning_effort.clone();
        let mut ro = RequestOptions::default().model(&model);
        if !effort.trim().is_empty() {
            ro = ro.effort(&effort);
        }
        let (max_steps, parallel_tools) = (self.cfg.max_steps, self.cfg.parallel_tools);

        // 为什么 `select!` 里还要 `run.await`：Pie 级取消时先给**这条会话**发取消，
        // 让它按自己的收尾逻辑写一条终止记录并结束回合（而不是把 future 直接 drop 掉、
        // 历史里留一条没人回答的 user）。
        let outcome = {
            let session = self
                .session
                .as_mut()
                .expect("会话在 Agent::new/rebuild 里一定建过");
            let mut run = std::pin::pin!(session.aturn(task, max_steps, parallel_tools, ro));
            tokio::select! {
                r = &mut run => r,
                _ = pie_stop.cancelled() => {
                    own_stop.cancel();
                    run.await
                }
            }
        };
        let got = outcome?;

        let calls_after = self.session_ref().usage.calls;
        self.steps += calls_after.saturating_sub(calls_before) as usize;
        // 回合的 token 也记到 Pie 上（与 `Llm` 一个口径：`Pie::usage()` 看全）
        let usage = self.session_ref().usage.clone();
        self.pie.record_usage_total(&usage);

        // `aturn` 用「返回 `CANCEL_TEXT`」表示这一轮被取消 → 抬成错误，调用方好分支
        if got == crate::cancel::CANCEL_TEXT {
            return Err(Error::Cancelled);
        }
        Ok(got)
    }

    /// 一共问了几次模型（跨回合累计）。
    pub fn steps(&self) -> usize {
        self.steps
    }

    /// 会话 id（= 目录名）。
    pub fn session_id(&self) -> String {
        self.session_ref()
            .path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    /// 会话目录（ephemeral 时是 `sessions/ephemeral-<时间戳>`，不落盘）。
    pub fn session_path(&self) -> PathBuf {
        self.session_ref().path.clone()
    }

    /// **落盘**目录：`persist(..)` 过的才有，ephemeral 返回 `None`。
    ///
    /// `Batch` 用它把「这条样本的会话在哪」写进 [`Meta::session`]，跑完就能
    /// `pie -r <那个目录>` 进去看。
    pub fn persist_dir(&self) -> Option<PathBuf> {
        self.cfg.session.as_ref().map(|_| self.session_path())
    }

    /// 会话用量（这个 agent 的累计）。
    pub fn usage(&self) -> UsageTracker {
        self.session_ref().usage.clone()
    }

    /// 只读地看一眼会话（查历史/用量）。
    pub fn session(&self) -> &Session {
        self.session_ref()
    }

    /// 落盘（ephemeral 时是空操作）。
    pub fn save(&self) -> Result<()> {
        if self.cfg.session.is_none() {
            return Ok(());
        }
        self.check_no_overwrite()?;
        self.session_ref()
            .save()
            .map_err(|e| Error::Args(format!("保存会话失败：{e}")))
    }

    /// 会话只在构造/`with_*` 里建（那里有 `&mut self`），所以这里可以放心 `expect`。
    fn session_ref(&self) -> &Session {
        self.session
            .as_ref()
            .expect("会话在 Agent::new/rebuild 里一定建过")
    }

    /// 按当前 `cfg` 重建会话（`tools` / `max_steps` 这类 setter 之后调；会丢掉已有历史）。
    fn rebuild(&mut self) {
        let pie = &self.pie;
        let tools = self
            .cfg
            .tools
            .clone()
            .unwrap_or_else(|| Registry::new(pie.config.tool_defaults()));
        let client = (*pie.client).clone();
        let session = match &self.cfg.session {
            None => Session::ephemeral(&pie.config, client, tools),
            Some(id) => {
                let id = (!id.is_empty()).then_some(id.as_str());
                Session::new(&pie.config, id, client, tools)
            }
        };
        let session = match self.pie.interceptor() {
            Some(i) => session.intercept_with(i),
            None => session,
        };
        self.session = Some(session);
    }

    /// 防「用 `persist` 撞到已有会话」：那会把别人的历史**覆盖**掉，必须报错并指路 `resume`。
    fn check_no_overwrite(&self) -> Result<()> {
        if self.resumed {
            return Ok(());
        }
        let Some(id) = self.cfg.session.as_deref().filter(|s| !s.is_empty()) else {
            return Ok(());
        };
        let dir = Session::path_for(&self.pie.config, Some(id));
        if dir.join("messages.jsonl").exists() {
            return Err(Error::Args(format!(
                "会话 {id} 已存在（{}）：要接着跑用 `.resume(\"{id}\")`，要开新的就换个 id",
                dir.display()
            )));
        }
        Ok(())
    }
}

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
        // 取消是**粘滞**的：先 cancel 再调用 → 立刻 Cancelled（要复用就 `cancel().reset()`）
        let stop = self.pie.cancel.clone();
        if stop.is_cancelled() {
            return Err(Error::Cancelled);
        }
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

    /// 流式：逐块吐正文（`Ok(delta)`），最后一块是尾。错误也走这个流（`Err`）。
    pub fn stream(&self, prompt: impl Into<Prompt>) -> impl Stream<Item = Result<String>> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Result<String>>();
        let me = self.clone();
        let messages = prompt.into().into_messages();
        tokio::spawn(async move {
            if let Err(e) = me.stream_into(messages, tx.clone()).await {
                let _ = tx.send(Err(e));
            }
        });
        stream::unfold(
            rx,
            |mut rx| async move { rx.recv().await.map(|it| (it, rx)) },
        )
    }

    /// `stream()` 的驱动部分：把增量塞进 channel。
    async fn stream_into(
        &self,
        messages: Vec<Message>,
        tx: tokio::sync::mpsc::UnboundedSender<Result<String>>,
    ) -> Result<()> {
        let stop = self.pie.cancel.clone();
        if stop.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let model = self.model_id();
        let effort = self.effective_effort(None);
        let max_tokens = self
            .opts
            .max_tokens
            .or_else(|| self.pie.client.max_tokens());
        let temperature = self.opts.temperature;
        check_effort(effort.as_deref())?;
        let key = tape_key(
            &model,
            effort.as_deref(),
            &messages,
            max_tokens,
            temperature,
            false,
        );

        // tape / 缓存命中：整段当一块吐（录制里没有分块信息，与 `Llm::complete` 同一口径）
        match self.pie.lookup_with(&key, &self.cache_of()) {
            Some(hit) => {
                let _ = tx.send(Ok(hit.content));
                return Ok(());
            }
            None if self.pie.tape.is_some() => {
                return Err(Error::Tape(format!("tape 里没有这条记录（key={key}）")));
            }
            None => {}
        }

        let mut ro = RequestOptions::default()
            .model(&model)
            .with_stream(Some(true));
        if let Some(lvl) = &effort {
            ro = ro.effort(lvl);
        }
        if let Some(n) = max_tokens {
            ro = ro.max_tokens(n);
        }
        if let Some(t) = temperature {
            ro = ro.temperature(t);
        }
        let sink = tx.clone();
        let client = Arc::clone(&self.pie.client);
        let got = tokio::select! {
            r = client.complete(&messages, &[], ro, move |chunk| {
                if let ChunkEvent::ContentDelta(delta) = chunk {
                    let _ = sink.send(Ok(delta));
                }
            }) => r?,
            _ = stop.cancelled() => return Err(Error::Cancelled),
        };
        self.pie.record_usage(&got.usage);
        Ok(())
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
fn parse_json<T: DeserializeOwned>(text: &str) -> Result<T> {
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
    /// 这条样本的落盘会话目录（`.agents(..)` 里给了 `persist` 才有）。
    pub session: Option<PathBuf>,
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
    mode: BarMode,
    /// 上次真正渲染的时间（节流：最多 10 Hz）
    last: Mutex<std::time::Instant>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum BarMode {
    #[default]
    Off,
    Basic,
}

/// 进度条最窄画多宽（`[██████░░░░]`）。
const BAR_WIDTH: usize = 10;

/// 两次渲染的最小间隔：回调跑在 pipeline 的任务里，逐条画会拖吞吐。
const BAR_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);

impl ProgressBar {
    /// 什么都不画（默认）。
    pub fn off() -> Self {
        Self {
            mode: BarMode::Off,
            last: Mutex::new(std::time::Instant::now()),
        }
    }

    /// stderr 上一行：有 `total` 画条 + 百分比 + ETA，没有就只报计数。
    ///
    /// 非 tty 时**自动退化成 [`ProgressBar::off`]**（自己判，不用调用方操心）。
    pub fn basic() -> Self {
        use std::io::IsTerminal;
        let mode = if std::io::stderr().is_terminal() {
            BarMode::Basic
        } else {
            BarMode::Off
        };
        Self {
            mode,
            // 让第一次立刻画出来
            last: Mutex::new(
                std::time::Instant::now()
                    .checked_sub(BAR_INTERVAL)
                    .unwrap_or_else(std::time::Instant::now),
            ),
        }
    }

    fn write(&self, text: &str) {
        use std::io::Write;
        let mut err = std::io::stderr().lock();
        let _ = err.write_all(text.as_bytes());
        let _ = err.flush();
    }
}

impl Progress for ProgressBar {
    fn update(&self, progress: &ProgressState) {
        if self.mode == BarMode::Off {
            return;
        }
        {
            // 节流放在这里而不是 `Batch` 里：只有真要渲染的 sink 才付这个代价
            let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
            if last.elapsed() < BAR_INTERVAL {
                return;
            }
            *last = std::time::Instant::now();
        }
        self.write(&format!("\r\x1b[K{}", render_bar(progress)));
    }

    /// 收尾：把最后一行定格并换行（不再刷新）。
    fn finish(&self, progress: &ProgressState) {
        if self.mode == BarMode::Off {
            return;
        }
        self.write(&format!("\r\x1b[K{}\n", render_bar(progress)));
    }
}

impl ProgressState {
    /// 一行的文本形态（**纯函数**，便于测：不碰终端）。
    ///
    /// 有 `total`：`[██████░░░░] 1234/10000  12%  eta 1m01s · kept … dropped … failed … · 8s`
    /// 没 `total`：`1234 条 · kept … dropped … failed … · 8s`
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
                s.push_str(&format!("  eta {}", fmt_dur(eta)));
            }
        }
        _ => s.push_str(&format!("{} 条", p.done)),
    }
    s.push_str(&format!(
        " · kept {} dropped {} failed {} · {}",
        p.kept,
        p.dropped,
        p.failed,
        fmt_dur(p.elapsed.as_secs_f64())
    ));
    s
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
    cfg: BatchCfg<T>,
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

/// 「每条样本的 agent 怎么造」。
type AgentFactory<T> = Arc<dyn Fn(&Item<T>) -> Agent + Send + Sync>;

struct BatchCfg<T> {
    concurrency: usize,
    on_error: ErrorPolicy,
    /// 每条 item 的 agent 怎么造（只在 `cx.agent()` 被调到时才生效）
    agents: Option<AgentFactory<T>>,
}

impl<T> BatchCfg<T> {
    /// 换了 payload 类型：并发/策略跟着走，agent 工厂**失效**（它按旧类型造）。
    fn to<U>(&self) -> BatchCfg<U> {
        BatchCfg {
            concurrency: self.concurrency,
            on_error: self.on_error,
            agents: None,
        }
    }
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

    /// 每条样本的 agent 怎么造（`cx.agent()` 用它；不设就是 `pie.agent()`）。
    ///
    /// 纯 LLM 的批（只用 `cx.llm()`）完全用不到它。注意它和**当前** `T` 绑定：
    /// `.map(..)` 换成新类型后要重设。
    pub fn agents<F>(mut self, make: F) -> Self
    where
        F: Fn(&Item<T>) -> Agent + Send + Sync + 'static,
    {
        self.cfg.agents = Some(Arc::new(make));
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
        let agents = cfg.agents.clone();
        let pie2 = pie.clone();
        let run = inner.map(move |step| {
            let make = Arc::clone(&make);
            let pie = pie2.clone();
            let agents = agents.clone();
            async move {
                let item = step?;
                let id = item.id.clone();
                let agent = agents.as_ref().map(|g| g(&item));
                let mut meta = item.meta.clone();
                meta.session = agent.as_ref().and_then(|a| a.persist_dir());
                let ctx = Ctx::new(pie, agent);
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
            cfg: cfg.to(),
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

    /// 扔进后台跑，立刻拿到 [`Handle`]（`cancel` / `wait` / `is_finished`）。
    ///
    /// 需要 tokio 运行时（`#[tokio::main]` 里直接可用）。用量/缓存照旧并进 `Pie::usage()`。
    pub fn spawn(self) -> Handle {
        let cancel = self.pie.cancel();
        let task = tokio::spawn(async move {
            let (_, stats) = self.drain().await;
            Ok::<Stats, Error>(stats)
        });
        Handle { cancel, task }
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

/// [`Batch::spawn`] 的句柄：后台在跑，随时能看/能停。
pub struct Handle {
    cancel: Cancel,
    task: tokio::task::JoinHandle<Result<Stats>>,
}

impl Handle {
    /// 停：走 `Pie::cancel()` —— 这个 `Pie` 下面的**所有**在飞调用都会停（不只是这一批）。
    ///
    /// 要「只停这一批」得给批一个独立的 `Cancel`（暂未做）。
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    /// 跑完了没（不阻塞）。
    pub fn is_finished(&self) -> bool {
        self.task.is_finished()
    }

    /// 等它跑完，拿汇总。
    pub async fn wait(self) -> Result<Stats> {
        match self.task.await {
            Ok(r) => r,
            Err(e) => Err(Error::Args(format!("批任务被中止：{e}"))),
        }
    }
}

/// 一次 stage 的执行上下文：**这一条样本**能用什么。
///
/// - `llm()`：用这个 `Pie` 的模型/缓存/tape 调一次模型；
/// - `agent()`：这条样本的 agent（会话），由 `Batch::agents(..)` 造；**一条 item 只能取一次**；
/// - `pie()`：拿配置、工具集等。
pub struct Ctx {
    pie: Pie,
    llm: Llm,
    agent: Mutex<AgentSlot>,
}

enum AgentSlot {
    /// 没设工厂：第一次 `agent()` 就 `pie.agent()`
    Lazy,
    Ready(Box<Agent>),
    Taken,
}

impl Ctx {
    fn new(pie: Pie, agent: Option<Agent>) -> Self {
        let llm = pie.llm();
        Self {
            pie,
            llm,
            agent: Mutex::new(match agent {
                Some(a) => AgentSlot::Ready(Box::new(a)),
                None => AgentSlot::Lazy,
            }),
        }
    }

    /// 一次模型调用句柄（默认继承这个 `Pie` 的模型/思考深度）。
    pub fn llm(&self) -> &Llm {
        &self.llm
    }

    /// 这个 `Pie`（想自己取工具集/配置时用）。
    pub fn pie(&self) -> &Pie {
        &self.pie
    }

    /// 这条 item 的 agent（= 一条会话）。
    ///
    /// ⚠ 一条 item 只能取一次——会话不能被两条样本共享；第二次调用会 panic。
    pub fn agent(&self) -> Agent {
        let mut slot = self.agent.lock().unwrap_or_else(|e| e.into_inner());
        match std::mem::replace(&mut *slot, AgentSlot::Taken) {
            AgentSlot::Ready(a) => *a,
            AgentSlot::Lazy => self.pie.agent(),
            AgentSlot::Taken => panic!(
                "一条 item 只能取一个 agent（会话不能共享）：在闭包开头取一次，后面复用同一个变量"
            ),
        }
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
    let agents = cfg.agents.clone();
    let pie2 = pie.clone();
    let run = inner.map(move |step| {
        let make = Arc::clone(&make);
        let pie = pie2.clone();
        let agents = agents.clone();
        async move {
            let item = step?;
            let id = item.id.clone();
            let agent = agents.as_ref().map(|g| g(&item));
            // meta 一路继承下去（以前 `Item::new` 会把 source/line 丢掉）；
            // session 只在真的落了盘才有值（`persist(..)`）
            let mut meta = item.meta.clone();
            meta.session = agent.as_ref().and_then(|a| a.persist_dir());
            let ctx = Ctx::new(pie, agent);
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
        cfg: cfg.to(),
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
    let agents = cfg.agents.clone();
    let pie2 = pie.clone();
    let dropped2 = Arc::clone(&dropped);
    let run = inner.map(move |step| {
        let make = Arc::clone(&make);
        let pie = pie2.clone();
        let agents = agents.clone();
        let dropped = Arc::clone(&dropped2);
        async move {
            let item = step?;
            let id = item.id.clone();
            let agent = agents.as_ref().map(|g| g(&item));
            let session = agent.as_ref().and_then(|a| a.persist_dir());
            let mut item = item;
            item.meta.session = session;
            let shared = Arc::new(item);
            let ctx = Ctx::new(pie, agent);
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
                agents: None,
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
        assert!(line.contains("eta "), "{line}");
        assert!(line.contains("kept 1200 dropped 30 failed 4"), "{line}");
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

    /// `map` 之后 meta 要继承（以前 `Item::new` 会把 source/line 丢掉）；
    /// `.agents(..persist(..))` + `cx.agent()` 之后 `meta.session` 指向那个目录。
    #[tokio::test]
    async fn map_keeps_meta_and_records_the_persisted_session() {
        let pie = pie();
        let p = tmp_jsonl("meta", "{\"text\":\"a\"}\n{\"text\":\"b\"}\n");
        let maker = pie.clone();
        let c: Collected<String> = pie
            .batch::<Value>(Json::file(&p).id_field("text"))
            .agents(move |_| maker.agent().persist(Some("runs/s1")))
            .map(|cx, it| {
                let _ = cx.agent(); // 取一次 agent（为了让它落盘）
                ok(it.data["text"].as_str().unwrap_or_default().to_string())
            })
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
        let dir = c.items[0]
            .meta
            .session
            .as_ref()
            .expect("persist 过就有 session");
        assert!(
            dir.to_string_lossy().contains("runs/s1"),
            "{}",
            dir.display()
        );

        // 没 persist → None（ephemeral 不算落盘）
        let maker2 = pie.clone();
        let c2: Collected<String> = pie
            .batch(vec!["x"])
            .agents(move |_| maker2.agent())
            .map(|cx, it| {
                let _ = cx.agent();
                ok(it.data.to_string())
            })
            .collect()
            .await;
        assert!(c2.items[0].meta.session.is_none());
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

    /// `spawn`：后台跑，`wait` 拿到汇总。
    #[tokio::test]
    async fn spawn_runs_in_the_background() {
        let pie = pie();
        let handle = pie.batch(vec![1, 2, 3]).map(|_, it| ok(it.data)).spawn();
        let stats = handle.wait().await.expect("跑完");
        assert_eq!(stats.kept, 3);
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

    /// `Pie::session` / `Pie::agent`：会话与 agent 都从 `Pie` 的配置派生。
    #[test]
    fn session_and_agent_come_from_pie() {
        let pie = pie();

        // 落盘会话：id 给什么都行，历史里先只有 system prompt
        let session = pie.session(Some("sdk-demo"));
        assert!(session.path.ends_with("sdk-demo"), "{:?}", session.path);
        assert_eq!(session.messages.len(), 1);
        assert_eq!(session.messages[0].role, "system");

        // agent：ephemeral，工具默认内置五件，步数为 0
        let agent = pie.agent().max_steps(3);
        assert_eq!(agent.steps(), 0);
        assert_eq!(agent.usage().calls, 0);
        assert!(
            agent.session_id().starts_with("ephemeral-"),
            "默认不落盘：{}",
            agent.session_id()
        );
        assert_eq!(
            agent.session().messages.len(),
            1,
            "还没跑过 → 只有 system prompt"
        );

        // 落盘版：session_path 指向 <数据根>/sessions/<id>
        let agent = pie.agent().persist(Some("run-1"));
        assert!(
            agent.session_path().ends_with("run-1"),
            "{:?}",
            agent.session_path()
        );
        assert_eq!(agent.session_id(), "run-1");
    }

    /// 取消：`Pie::cancel()` 是**粘滞**的——先停再调 → 立刻 `Error::Cancelled`（不联网、不查 tape）；
    /// `reset()` 之后恢复正常；`Agent` 另有一层自己的句柄。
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
        let stop = pie.cancel();
        stop.cancel();
        let hits_before = pie.hits();
        assert!(matches!(pie.llm().text("hi").await, Err(Error::Cancelled)));
        assert_eq!(pie.hits(), hits_before, "取消后不该走到 tape/cache");

        // ③ 复位 → 恢复正常
        stop.reset();
        assert_eq!(pie.llm().text("hi").await.unwrap(), "来自 tape");

        // ④ Agent 也认 Pie 级取消（入口就挡，不会去联网/建请求）
        stop.cancel();
        let mut agent = pie.agent();
        assert!(matches!(
            agent.run("随便做点什么").await,
            Err(Error::Cancelled)
        ));
        stop.reset();

        // ⑤ Agent 自己的句柄：入口也能挡；复位后能继续用
        let mut agent = pie.agent();
        let own = agent.cancel_handle();
        own.cancel();
        assert!(matches!(agent.run("再来一次").await, Err(Error::Cancelled)));
        own.reset();
        assert!(!own.is_cancelled());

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
        let mut session = pie.session(None);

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

        // 先造一个「已有内容」的会话并落盘
        {
            let mut s = pie.session(Some("taken"));
            // 直接改 `messages`（`push_message` 是核心私有的）：测试只要「盘上有历史」
            s.messages.push(Message::user("旧问题"));
            s.messages.push(Message::assistant("旧答复"));
            s.save().expect("落盘");
        }

        // persist 撞同一个 id → run 直接报错（不静默覆盖）
        let mut agent = pie.agent().persist(Some("taken"));
        match agent.run("新问题").await {
            Err(Error::Args(msg)) => {
                assert!(msg.contains("已存在"), "{msg}");
                assert!(msg.contains("resume"), "{msg}");
            }
            other => panic!("应当拒绝覆盖，实际：{other:?}"),
        }

        // resume → 历史被接上（旧问题/旧答复都在）
        let agent = pie.agent().resume("taken").expect("恢复");
        let roles: Vec<&str> = agent
            .session()
            .messages
            .iter()
            .map(|m| m.role.as_str())
            .collect();
        assert_eq!(roles, vec!["system", "user", "assistant"], "{roles:?}");
        assert_eq!(agent.session().messages[2].content_text(), "旧答复");

        // resume 不存在的 id → 明确报错
        assert!(matches!(
            pie.agent().resume("nope"),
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

    /// 工具集与裁剪：`Pie::builtin_tools()` 是那五件；`Pie::tools(spec)` 能裁成子集。
    #[test]
    fn tools_and_spec() {
        let pie = pie();
        assert_eq!(
            pie.builtin_tools().names(),
            vec!["read", "edit", "writ", "bash", "repl"]
        );
        assert_eq!(pie.tools("read").names(), vec!["read"]);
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
}
