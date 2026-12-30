//! 模型层：基于 reqwest 的 OpenAI 兼容客户端 —— **不依赖任何 OpenAI SDK**。
//!
//!   - 端点就 4 个：`POST /chat/completions`（普通 + SSE 流式）、`GET /models`、`GET /user/balance`
//!     （查询余额，DeepSeek 扩展）与 Files API；
//!   - 重试自己实现：408/409/429/5xx + 传输层异常可重试，
//!     等待优先服务端 `Retry-After`，否则随机退避 + 1s 下限；
//!   - 流式**只在还没吐出过任何增量时**才重试（吐过了重来会重复内容）。
//!
//! 手写 SSE + 自建错误类型带来的好处：
//!   - 读到 SSE `[DONE]` 直接 break 不会留下挂起的异步生成器，也就没有收尾噪音；
//!   - 一个 `reqwest::Client` 就是一个连接池，不需要额外缓存 client。

use std::collections::BTreeMap;
#[cfg(test)]
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(test)]
use std::time::Duration;

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::Arc;

use crate::config::Config;

mod files;
mod http;
mod message;
pub use files::{FileManager, FileObject, Purpose, TTL_MAX_DAYS};
pub(crate) use files::{INLINE_MAX_BYTES, validate_text};
#[cfg(test)]
use files::{upload_fields, upload_retry};
pub use http::retry_delay;
use http::{HttpClient, Retry, default_retry};
pub use message::*;
// ---------------------------------------------------------------- 结果与用量

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct Usage {
    pub prompt_tokens: Option<i64>,
    pub completion_tokens: Option<i64>,
    pub total_tokens: Option<i64>,
    pub prompt_cache_hit_tokens: Option<i64>,
    pub prompt_cache_miss_tokens: Option<i64>,
    pub completion_tokens_details: Option<CompletionTokensDetails>,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct CompletionTokensDetails {
    pub reasoning_tokens: Option<i64>,
}

impl Usage {
    pub fn reasoning_tokens(&self) -> Option<i64> {
        self.completion_tokens_details
            .as_ref()
            .and_then(|d| d.reasoning_tokens)
    }
}

impl Usage {
    /// 对外的会话用量沿用扁平结构，API 响应保留 completion_tokens_details。
    pub fn snapshot(&self, calls: i64) -> Value {
        let mut v = self.session_fields();
        v["calls"] = calls.into();
        v
    }
    pub(crate) fn session_fields(&self) -> Value {
        serde_json::json!({
            "prompt_tokens": self.prompt_tokens,
            "completion_tokens": self.completion_tokens, "total_tokens": self.total_tokens,
            "prompt_cache_hit_tokens": self.prompt_cache_hit_tokens,
            "prompt_cache_miss_tokens": self.prompt_cache_miss_tokens,
            "reasoning_tokens": self.reasoning_tokens()
        })
    }
}

#[derive(Clone, Debug, Default)]
pub struct LlmResult {
    pub content: Option<String>,
    pub tool_calls: Vec<ToolCall>,
    pub usage: Usage,
    pub reasoning_content: Option<String>,
}

impl LlmResult {
    /// 「空回复」：既没正文也没 `tool_calls`（只有思考内容不算答案）。
    ///
    /// 不能当成功交出去 —— 写进历史后服务端回放会判 `content or tool_calls must be set`（400），
    /// 之后每一轮都失败（同一个判据的另一处见 [`Message::is_empty_assistant`]）。
    pub fn is_empty(&self) -> bool {
        self.content.as_deref().is_none_or(|c| c.trim().is_empty()) && self.tool_calls.is_empty()
    }

    /// 两条响应路径都在组装完毕后检查。工具参数仍由 agent 解析，但缺少配对信息
    /// 的调用不能进入历史，否则下一轮无法把工具结果对应到唯一的调用。
    fn checked(mut self) -> Result<Self, LlmError> {
        if self.is_empty() {
            return Err(LlmError::Incomplete {
                what: format!(
                    "服务端返回了空回复（没有正文也没有工具调用，思考 {} 字）",
                    self.reasoning_content
                        .as_deref()
                        .unwrap_or("")
                        .chars()
                        .count()
                ),
            });
        }
        let mut ids = std::collections::HashSet::new();
        for (i, call) in self.tool_calls.iter_mut().enumerate() {
            if call.id.trim().is_empty() || call.function.name.trim().is_empty() {
                return Err(LlmError::Incomplete {
                    what: format!("第 {} 个工具调用缺少 id 或函数名", i + 1),
                });
            }
            if !ids.insert(&call.id) {
                return Err(LlmError::Incomplete {
                    what: format!("第 {} 个工具调用的 id 重复", i + 1),
                });
            }
            if call.kind.is_empty() {
                call.kind = "function".into();
            }
        }
        Ok(self)
    }
}

/// 流式增量（定义已搬去 [`crate::event`]；这里再导出，`crate::llm::ChunkEvent` 路径不变）。
pub use crate::event::ChunkEvent;

/// 一次模型调用的**中间层**：`Session` 在真正发请求前先问它一次，拿到 `Some` 就直接当回复。
///
/// 谁用它：SDK 的 tape（回放）与 cache（本地缓存）——这样 `Pie` / `Session` 的模型调用也能被
/// 录制/缓存，而不只是 SDK 的 `Llm` 那条路。`None` = 没命中，照常发请求。
pub trait ChatIntercept: Send + Sync + std::fmt::Debug {
    /// 能不能直接给回复（读 tape / 读缓存）。同步：就是一次哈希 + 一次文件读。
    fn lookup(&self, call: &ModelCall<'_>) -> Option<LlmResult>;
    /// 真请求成功后调一次（写缓存 / 追加录制）。默认什么都不做。
    fn record(&self, _call: &ModelCall<'_>, _result: &LlmResult) {}
}

/// 中间层看到的「这次调用是什么」：**算指纹就靠这些字段**（与 SDK 那边同一套输入，
/// 所以 `Llm` 录下来的东西，`Session` 也能回放到）。
pub struct ModelCall<'a> {
    pub model: &'a str,
    /// 生效的思考深度（按次覆盖 > 客户端配置）。
    pub effort: Option<&'a str>,
    pub max_tokens: Option<i64>,
    pub temperature: Option<f32>,
    /// `response_format = json_object` 吗。
    pub json: bool,
    pub messages: &'a [Message],
    /// 这次调用属于哪条**落盘会话**（纯 `Llm` 调用、临时会话 = `None`）。
    ///
    /// 只给会话落盘用（把落盘件放进会话目录；`Cache` 已在 2026-11-29 删掉），
    /// 不进指纹 —— 同一个问题在 A 会话和 B 会话是**同一条缓存**，除非策略把落点分开了。
    pub session: Option<&'a std::path::Path>,
}

// ---------------------------------------------------------------- 错误

#[derive(Debug)]
pub enum LlmError {
    /// 传输层（连接 / 读 body 中断）—— 一律可重试。
    ///
    /// ⚠ reqwest 把**读 body 阶段的任何失败**都归成 `Kind::Decode`，Display 只给一句
    /// 「error decoding response body」——完全看不出是断流还是超时。所以报错时必须带上
    /// `source()` 链（见 `chain`），否则等于没报。
    Transport(reqwest::Error),
    /// 等太久没动静：超时点是我们自己的 `timeout_seconds`（不是服务端给的）。
    ///
    /// 单独一支的理由：流式请求**不能**用「整个请求的总时限」（长回答必被砍）。所以流式按
    /// **静默期**判超时（两个数据块之间，见 `stream_once`），只有那种超时走这一支。
    Timeout { what: &'static str, secs: f64 },
    /// 服务端返回了非 2xx：保留 status + 原文 + `Retry-After`。
    /// 原文必须留着：`is_stale_file_error` 靠它做字符串匹配。
    Api {
        status: u16,
        body: String,
        retry_after: Option<f64>,
    },
    /// 我们自己解析不了（协议错），重试也没用。
    Protocol(String),
    /// 回复**不完整**：流在结束标记之前就断了（对端关连接），或者流里带了错误块。
    ///
    /// 单独一支的理由：这种事**必须当失败**。旧行为把 EOF 当"流正常结束"，于是半个回复
    /// （有时只有一句 thinking）被写进历史——而 assistant 既无 `content` 也无 `tool_calls` 时，
    /// 服务端会拒 `content or tool_calls must be set`（400），**之后每一轮都失败**，整个会话报废。
    ///
    /// `retryable()` 为真：还没吐出过**答复**增量（正文 / `tool_calls`）时重发是安全的
    /// （`stream_once` 的判定闭包会在"已经吐过正文"时直接 `Retry::Give`，不会重复内容；
    /// 只吐过思考不算 —— 思考不进消息流，重来不会重复）。
    ///
    /// **服务端返回了空回复**（思考完就 `finish_reason`、既没正文也没 `tool_calls`）也走这一支：
    /// 两个成功出口都由 `LlmResult::checked` 判它失败，于是进 `with_retry` 的退避重试。
    Incomplete { what: String },
}

impl std::fmt::Display for LlmError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LlmError::Transport(e) => write!(f, "连接失败: {}", chain(e)),
            LlmError::Timeout { what, secs } => {
                write!(f, "超时: 等待{what}超过 {secs:.0} 秒")
            }
            LlmError::Api { status, body, .. } => {
                let body = body.trim();
                let body: String = body.chars().take(500).collect();
                write!(f, "HTTP {status}: {body}")
            }
            LlmError::Protocol(m) => write!(f, "协议错误: {m}"),
            LlmError::Incomplete { what } => write!(f, "回复不完整: {what}"),
        }
    }
}

impl std::error::Error for LlmError {}

/// 仅在远端引用失效时尝试恢复。格式错误时重新上传同一份文档仍会失败。
const STALE_FILE_HINTS: [&str; 6] = [
    "do not exist or are not created",
    "file_ids do not exist",
    "file not found",
    "file has expired",
    "file_expired",
    "file_not_found",
];

/// 「文档太多」（400）：**每个请求最多 20 个文档块**（重复引用同一 `file_id` 也计数）。
/// 文案来自 2026-11-29 实测：`Too many documents: max 20 file parts per request, got 21`。
const FILE_LIMIT_HINTS: [&str; 2] = ["too many documents", "max 20 file parts"];

/// 上下文超限（服务端按「输入 + max_tokens ≤ 窗口」预检）——触发「强制压一次 + 重发」。
///
/// ⚠ 关键词按 OpenAI 兼容端常见文案（比对时先 to_lowercase）；真机撞到别的文案就补这里。
const CONTEXT_OVERFLOW_HINTS: [&str; 4] = [
    "maximum context length",
    "context_length_exceeded",
    "too many tokens",
    "reduce the length",
];

impl LlmError {
    pub fn status(&self) -> Option<u16> {
        match self {
            LlmError::Api { status, .. } => Some(*status),
            _ => None,
        }
    }

    /// 值不值得重试：408/409/429/5xx 与传输层异常；其余 4xx 立刻抛。
    pub fn retryable(&self) -> bool {
        match self {
            // `Incomplete` 也在这里：只要还没吐过增量，重发就是安全的（见该变体的注释）
            LlmError::Transport(_) | LlmError::Timeout { .. } | LlmError::Incomplete { .. } => true,
            LlmError::Api { status, .. } => {
                *status == 408 || *status == 409 || *status == 429 || *status >= 500
            }
            LlmError::Protocol(_) => false,
        }
    }

    pub fn is_stale_file_error(&self) -> bool {
        match self {
            LlmError::Api {
                status: 400 | 404,
                body,
                ..
            } => STALE_FILE_HINTS
                .iter()
                .any(|h| body.to_ascii_lowercase().contains(h)),
            _ => false,
        }
    }

    /// 请求里的文档块超过服务端上限（400，每请求最多 20 个）。
    ///
    /// 处置是本地降级最老的文档块再重发（仅改变当前请求），不依赖用户 `/clear`。
    pub fn is_file_limit_error(&self) -> bool {
        match self {
            LlmError::Api {
                status: 400, body, ..
            } => {
                let body = body.to_lowercase();
                FILE_LIMIT_HINTS.iter().any(|h| body.contains(h))
            }
            _ => false,
        }
    }

    /// 上下文超限（400）：调用方可以**无视水位**压一次再重发。
    ///
    /// 水位现在只来自 API 上报：本次会话还没发过请求（没有上报）、或者单条输入本身就把窗口撑满
    /// 时，判据会失手——这一档就是那时的兜底。
    pub fn is_context_overflow(&self) -> bool {
        match self {
            LlmError::Api {
                status: 400, body, ..
            } => {
                let body = body.to_lowercase();
                CONTEXT_OVERFLOW_HINTS.iter().any(|h| body.contains(h))
            }
            _ => false,
        }
    }

    /// 日志里的一行摘要（`[retry] …（异常摘要）`）。
    ///
    /// ⚠ 别再对结果做 `String::truncate(n)`：那是**按字节**切，中文错误正文（服务端报错、
    /// 含中文的路径）会让 n 落在字符中间 → `is_char_boundary` 断言 panic。长度上限已经在
    /// [`one_line`] 里按 **chars** 收过了。
    fn brief(&self) -> String {
        match self {
            LlmError::Transport(e) => format!("{}: {}", type_prefix(e), chain(e)),
            other => one_line(&other.to_string()),
        }
    }
}

/// 错误链：`主消息 ↳ 根因 ↳ 更根的原因`（最多四层 / 300 字）。
///
/// reqwest 的 Display 是**按错误大类**给的固定文案（"error decoding response body" /
/// "error sending request"），真正的原因（连接被对端关掉 / TLS / IO）只在 `source()` 里。
/// 取四层是因为 reqwest → hyper-util → ConnectError → io 正好是这个深度（最里层才是
/// "Connection refused (os error 61)" 这种能直接定位的话）。
fn chain(e: &reqwest::Error) -> String {
    let mut cur: &dyn std::error::Error = e;
    let mut parts: Vec<String> = Vec::new();
    for _ in 0..4 {
        let msg = one_line(&cur.to_string());
        if parts.last() != Some(&msg) {
            parts.push(msg);
        }
        match cur.source() {
            Some(s) => cur = s,
            None => break,
        }
    }
    parts.join(" ↳ ").chars().take(300).collect()
}

fn type_prefix(e: &reqwest::Error) -> &'static str {
    if e.is_timeout() {
        "超时"
    } else if e.is_connect() {
        "连接"
    } else if e.is_decode() {
        "解码"
    } else {
        "传输"
    }
}

fn one_line(s: &str) -> String {
    let joined = s.split_whitespace().collect::<Vec<_>>().join(" ");
    joined.chars().take(240).collect()
}

// ---------------------------------------------------------------- 客户端

/// `response_format`：`Text`（默认，**不发**这个字段——服务端默认就是 text）或 `JsonObject`
/// （要求合法 JSON 输出；⚠ 还得自己在 prompt 里交代，否则模型可能一直吐空白）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ResponseFormat {
    #[default]
    Text,
    JsonObject,
}

impl ResponseFormat {
    /// 解析字符串（`""` / `text` / `json` / `json_object`）——配置与 Python 绑定都用它。
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim() {
            "" | "text" => Some(Self::Text),
            "json" | "json_object" => Some(Self::JsonObject),
            _ => None,
        }
    }

    /// 线上取值：`None` = 不发这个字段。
    fn api_value(self) -> Option<&'static str> {
        match self {
            Self::Text => None,
            Self::JsonObject => Some("json_object"),
        }
    }
}

/// 一次请求的**按次覆盖**（`complete` / `stream` / `Pie::turn` 各收一个）。
///
/// 做成 enum 而不是 struct：请求形状是**按协议**分的 —— 现在只有 chat completions 一种；
/// 将来支持 Responses API（`/v1/responses`，请求体与响应解析都不一样）就是**加一个变体**，
/// 调用点那串参数不用再动。
///
/// ⚠ 没 derive `Eq`：`temperature` 是 `f32`（`PartialEq` 就够，`assert_eq!` 也能用）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RequestOptions<'a> {
    /// `POST /chat/completions`。
    ChatCompletions {
        /// 按次覆盖思考深度：`None` = 用客户端自身的（= 配置值）；空串 / `none` = 关闭思考。
        reasoning_effort: Option<&'a str>,
        /// `Text`（默认）= **不发**这个字段。
        response_format: ResponseFormat,
        /// 是否流式。`None` = 客户端默认（**流式**——所有后端都实现了）。
        /// 只有 [`LlmClient::complete`] 看它：流式则把增量交给它那个 `on_chunk`。
        stream: Option<bool>,
        /// 按次覆盖模型 id（`None` = 客户端自身的，即配置里的）。给了就不发客户端的那个。
        model: Option<&'a str>,
        /// 按次覆盖 `max_tokens`（`None` = 客户端自身的）。
        max_tokens: Option<i64>,
        /// 按次覆盖采样温度（`None` = **不发**这个字段，后端用它的默认）。
        temperature: Option<f32>,
    },
}

impl RequestOptions<'_> {
    /// 是否流式（`None` = 默认流式）。调用点用它决定「有没有增量事件」那套分支。
    ///
    /// `Pie::turn` 优先使用显式设置的值，其次采用 `Pie::stream` 的默认值。
    pub fn stream(&self) -> bool {
        match self {
            RequestOptions::ChatCompletions { stream, .. } => stream.unwrap_or(true),
        }
    }

    /// 只覆盖 `stream`（其余走默认）—— 给「只关心流式开关」的调用点省一段字面量。
    pub fn with_stream(self, stream: Option<bool>) -> Self {
        match self {
            RequestOptions::ChatCompletions {
                reasoning_effort,
                response_format,
                model,
                max_tokens,
                temperature,
                ..
            } => RequestOptions::ChatCompletions {
                reasoning_effort,
                response_format,
                stream,
                model,
                max_tokens,
                temperature,
            },
        }
    }
}

impl<'a> RequestOptions<'a> {
    /// 按次改**模型**：`RequestOptions::default().model("deepseek-chat")`。
    ///
    /// setter 都写成「改完返回自身」，调用点就不用把六个字段列一遍。
    pub fn model(mut self, id: &'a str) -> Self {
        let RequestOptions::ChatCompletions { model, .. } = &mut self;
        *model = Some(id);
        self
    }

    /// 按次改 `max_tokens`。
    pub fn max_tokens(mut self, n: i64) -> Self {
        let RequestOptions::ChatCompletions { max_tokens, .. } = &mut self;
        *max_tokens = Some(n);
        self
    }

    /// 按次改采样温度（`None` = 不发这个字段）。
    pub fn temperature(mut self, t: f32) -> Self {
        let RequestOptions::ChatCompletions { temperature, .. } = &mut self;
        *temperature = Some(t);
        self
    }

    /// 按次改思考深度。
    pub fn effort(mut self, level: &'a str) -> Self {
        let RequestOptions::ChatCompletions {
            reasoning_effort, ..
        } = &mut self;
        *reasoning_effort = Some(level);
        self
    }

    /// 要求合法 JSON（`response_format = json_object`）。
    pub fn json(mut self) -> Self {
        let RequestOptions::ChatCompletions {
            response_format, ..
        } = &mut self;
        *response_format = ResponseFormat::JsonObject;
        self
    }
}

impl Default for RequestOptions<'_> {
    /// 默认 = chat completions + 所有覆盖项都走默认（`None` / `Text` / 流式）。
    fn default() -> Self {
        RequestOptions::ChatCompletions {
            reasoning_effort: None,
            response_format: ResponseFormat::Text,
            stream: None,
            model: None,
            max_tokens: None,
            temperature: None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct LlmClient {
    http: Arc<HttpClient>,
    pub files: FileManager,
    pub model: String,
    reasoning_effort: Option<String>,
    max_tokens: Option<i64>,
    /// 服务端给的 `max_tokens` 上限（`GET /models` 的 `max_output_tokens`）。`Some` 就夹住，
    /// 免得配置写超了每个请求都 400（实测：`400000 → 400 the valid range of max_tokens is [1, 393216]`）。
    max_output_limit: Option<i64>,
}

impl LlmClient {
    pub fn new(config: &Config) -> Result<Self, LlmError> {
        let http = Arc::new(HttpClient::new(config)?);
        Ok(Self {
            files: FileManager::new(http.clone(), config.files.clone()),
            http,
            model: config.model.clone(),
            reasoning_effort: config.normalized_reasoning_effort().map(str::to_string),
            max_tokens: config.reserved_tokens.map(|n| n as i64),
            max_output_limit: None,
        })
    }

    pub(crate) fn bind_ui(&mut self, ui: crate::ui::Ui) {
        Arc::make_mut(&mut self.http).ui = ui;
        self.files.http = self.http.clone();
    }
    pub(crate) fn ui(&self) -> &crate::ui::Ui {
        &self.http.ui
    }
    /// 换模型 id（SDK 的 `Pie::model()` 用；只改这个客户端实例）。
    pub fn model(&mut self, model: &str) {
        self.model = model.to_string();
    }

    /// 换 `max_tokens`（SDK 的 `Pie::reasoning_effort`/`reserved_tokens` 同步用）。
    pub fn max_tokens(&mut self, n: Option<i64>) {
        self.max_tokens = n;
    }

    /// 记下服务端给的 `max_tokens` 上限（`GET /models` 的 `max_output_tokens`）→ 发请求时夹住。
    pub fn max_output_limit(&mut self, limit: Option<u64>) {
        self.max_output_limit = limit.and_then(|n| i64::try_from(n).ok());
    }

    /// 只修改当前客户端。传入 None、none 或空串关闭思考。
    pub fn reasoning_effort(&mut self, level: Option<&str>) {
        self.reasoning_effort = level
            .and_then(crate::config::normalize_reasoning_effort)
            .map(str::to_string);
    }

    /// 请求体。`request_options` 是**按次**覆盖（见 [`RequestOptions`]）：
    /// 思考深度归一后为 `None` 时改发 `thinking: {type: disabled}`（关闭思考）；
    /// `response_format` 为 `Text` 时不发该字段。
    fn request_body<'m>(
        &self,
        messages: impl IntoIterator<Item = &'m Message>,
        tools: &[Value],
        stream: bool,
        with_usage: bool,
        request_options: RequestOptions<'_>,
    ) -> Value {
        let RequestOptions::ChatCompletions {
            reasoning_effort,
            response_format,
            // `stream` 只决定「走不走 SSE」，请求体形状与它无关（`with_usage` 才是体上的那个开关）
            stream: _,
            // 按次覆盖的模型 / 长度 / 温度（`None` = 用客户端自身的 / 不发）
            model,
            max_tokens,
            temperature,
        } = request_options;
        let mut body = json!({
            "model": model.unwrap_or(&self.model),
            // 只发协议字段：压缩元数据（`compaction`）不能进请求体
            "messages": messages.into_iter().map(Message::to_api).collect::<Vec<_>>(),
        });
        let map = body.as_object_mut().expect("object");
        if !tools.is_empty() {
            map.insert("tools".into(), Value::Array(tools.to_vec()));
        }
        // 思考深度：按次覆盖 > 客户端自身（两者过同一套归一：空 / `none` = 关闭思考）
        let effort = match reasoning_effort {
            Some(level) => crate::config::normalize_reasoning_effort(level),
            None => self.reasoning_effort.as_deref(),
        };
        match effort {
            Some(e) => {
                map.insert("reasoning_effort".into(), json!(e));
            }
            None => {
                map.insert("thinking".into(), json!({"type": "disabled"}));
            }
        }
        if let Some(kind) = response_format.api_value() {
            map.insert("response_format".into(), json!({"type": kind}));
        }
        if let Some(mt) = max_tokens.or(self.max_tokens) {
            // 服务端只认 `[1, max_output_tokens]`（实测 400000 → 400）：超了就夹住，别让
            // 一个写错的配置把每个请求都打成 400（调用方解析到上限时会告警一次）。
            let mt = match self.max_output_limit {
                Some(limit) => mt.min(limit),
                None => mt,
            };
            map.insert("max_tokens".into(), json!(mt));
        }
        // 温度：只在按次给了才发（配置里没有这一项，不猜）
        if let Some(t) = temperature {
            map.insert("temperature".into(), json!(t));
        }
        if stream {
            map.insert("stream".into(), json!(true));
            if with_usage {
                map.insert("stream_options".into(), json!({"include_usage": true}));
            }
        }
        body
    }

    /// **唯一的公开入口**：一次模型调用。
    ///
    /// 流式与否由 `request_options.stream()` 决定（`None` = 客户端默认，**流式**）：流式把增量
    /// 交给 `on_chunk`，非流式则完全不调它（传 `|_| {}` 即可）。调用方不必再自己分流。
    pub async fn complete<'m, F>(
        &self,
        messages: impl IntoIterator<Item = &'m Message>,
        tools: &[Value],
        request_options: RequestOptions<'_>,
        on_chunk: F,
    ) -> Result<LlmResult, LlmError>
    where
        F: FnMut(ChunkEvent) + Send,
    {
        use crate::event::Topic;
        let stream = request_options.stream();
        let messages: Vec<_> = messages.into_iter().collect();
        let mut body = self.request_body(
            messages.iter().copied(),
            tools,
            stream,
            stream,
            request_options,
        );
        let sent = self.files.prepare(&mut body, &messages).await?;
        let mut on_chunk = on_chunk;
        let result = if stream {
            self.stream_once(&mut body, &mut on_chunk).await
        } else {
            self.complete_once(&body).await
        };
        let Err(error) = &result else { return result };
        if !self.files.recover(&mut body, &sent, error).await? {
            return result;
        }
        self.ui().bus.emit(
            Topic::RetryScheduled,
            || json!({"what":"附件恢复","attempt":2,"delay":0}),
        );
        let retry = http::RetryGuard::new(self.ui(), "附件恢复", 2);
        self.ui().bus.emit(
            Topic::RetryStarted,
            || json!({"what":"附件恢复","attempt":2}),
        );
        let result = if stream {
            self.stream_once(&mut body, &mut on_chunk).await
        } else {
            self.complete_once(&body).await
        };
        retry.finish(result.is_ok());
        result
    }

    async fn complete_once(&self, body: &Value) -> Result<LlmResult, LlmError> {
        self.http
            .with_retry(
                "请求",
                || async move {
                    let parsed: ChatResponse = self
                        .http
                        .send_json(
                            self.http
                                .request(reqwest::Method::POST, "chat/completions")
                                .json(body),
                        )
                        .await?;
                    let choice = parsed
                        .choices
                        .into_iter()
                        .next()
                        .ok_or_else(|| LlmError::Protocol("响应里没有 choices".into()))?;
                    let result = LlmResult {
                        content: choice.message.content,
                        tool_calls: choice.message.tool_calls.unwrap_or_default(),
                        usage: parsed.usage.unwrap_or_default(),
                        reasoning_content: choice.message.reasoning_content,
                    };
                    result.checked()
                },
                |attempt, e| default_retry(self.http.max_retries, attempt, e),
            )
            .await
    }

    /// 流式请求：增量交给 `on_chunk`，最终结果作为返回值。
    ///
    /// 两条流式专属规则塞在 `decide` 里（其余走默认判定）：**只在还没吐出过任何增量时**才重试；
    /// 端点以 400 拒 `stream_options` 时摘掉该参数重来一次（不占重试额度）。
    /// SSE 解析（按行切、`[DONE]` 就地收工）就在闭包里的 `async` 块中，不再单开一层 `_once`。
    async fn stream_once<F>(&self, body: &mut Value, on_chunk: F) -> Result<LlmResult, LlmError>
    where
        F: FnMut(ChunkEvent) + Send,
    {
        // 请求闭包与判定闭包都要读写这两个开关；`on_chunk` 还要跨多次尝试复用。
        //
        // ⚠ 这里**不能**用 `Cell` / `RefCell`：`&Cell<T>` / `&RefCell<T>` 都不是 `Send`
        //（它们不是 Sync），一旦这个 future 被 `tokio::spawn`（TUI 就是这么干的）就会
        // “future is not Send”。`AtomicBool`（Sync）+ `Mutex`（Sync）才是能在闭包间共享的。
        let with_usage = AtomicBool::new(true);
        // 「答复增量已吐出过」：只有正文 / `tool_calls` 算 —— 重试会重复的正是它们。
        // 只吐过思考**不算**（思考不进消息流，重来一遂不会重复；空回复正是这种形状）。
        let answered = AtomicBool::new(false);
        let on_chunk = std::sync::Mutex::new(on_chunk);
        self.http
            .with_retry(
                "流式请求",
                || {
                    answered.store(false, Ordering::Relaxed); // 每次尝试一份干净的累积状态
                    let mut state = StreamState::default();
                    if !with_usage.load(Ordering::Relaxed) {
                        body.as_object_mut()
                            .expect("request object")
                            .remove("stream_options");
                    }
                    let request = self
                        .http
                        .request(reqwest::Method::POST, "chat/completions")
                        .json(&body);
                    let (on_chunk, answered) = (&on_chunk, &answered);
                    async move {
                        let resp = self.http.send(request).await?;

                        let mut stream = resp.bytes_stream();
                        let mut buf: Vec<u8> = Vec::new();
                        loop {
                            // **静默期**超时：两个数据块之间（含第一块）太久没动静才断。
                            // 只要数据还在流，长回答就不会因为「总共花了多久」被砍。
                            let item = match tokio::time::timeout(self.http.timeout, stream.next())
                                .await
                            {
                                Ok(item) => item,
                                Err(_) => return Err(self.http.timeout_error("下一个数据块")),
                            };
                            let Some(item) = item else { break };
                            let bytes = item.map_err(LlmError::Transport)?;
                            buf.extend_from_slice(&bytes);
                            // 按行切；最后一段可能是不完整的行，留在 buf 里等下一个 chunk
                            while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                                let mut line: Vec<u8> = buf.drain(..=pos).collect();
                                line.pop(); // '\n'
                                if line.last() == Some(&b'\r') {
                                    line.pop();
                                }
                                let line = String::from_utf8_lossy(&line);
                                let mut on_chunk = on_chunk.lock().unwrap();
                                if feed_sse_line(&line, &mut state, &mut *on_chunk, answered)? {
                                    // 直接 return 是安全的：reqwest 的 body 被 drop 即关连接，
                                    // 不存在挂起的异步生成器收尾问题。
                                    return state.into_result();
                                }
                            }
                        }
                        // 走到这儿 = 对端把连接关了。**先吃掉末尾没有换行的那一行**（有的网关不发结尾\n）。
                        if !buf.is_empty() {
                            let line = String::from_utf8_lossy(&buf);
                            let mut on_chunk = on_chunk.lock().unwrap();
                            if feed_sse_line(&line, &mut state, &mut *on_chunk, answered)? {
                                return state.into_result();
                            }
                        }
                        // **EOF 不是「回复说完了」**：没 `[DONE]`、也没 `finish_reason` → 就是被截断了。
                        // 旧行为在这里把半个回复当成功返回，于是"只有一句 thinking"的 assistant 被写进
                        // 历史，之后每一轮请求都被服务端 400 拒（`content or tool_calls must be set`）。
                        // 注意不能用 `answered` 代替：收到过正文也可能是半句（还没到终态），不算说完。
                        if state.finished {
                            return state.into_result();
                        }
                        Err(state.broken(
                            "连接在结束标记之前就关了（没有 [DONE]、也没有 finish_reason）",
                        ))
                    }
                },
                |attempt, e| {
                    if answered.load(Ordering::Relaxed) {
                        Retry::Give // 已吐过正文 / 工具调用 → 重来会重复内容，原样往上抛
                    } else if with_usage.load(Ordering::Relaxed)
                        && let LlmError::Api {
                            status: 400, body, ..
                        } = e
                        && {
                            let msg = body.to_ascii_lowercase();
                            msg.contains("stream_options") || msg.contains("include_usage")
                        }
                    {
                        with_usage.store(false, Ordering::Relaxed); // 摘掉 stream_options 重来，不占重试额度
                        Retry::Now
                    } else {
                        default_retry(self.http.max_retries, attempt, e)
                    }
                },
            )
            .await
    }

    /// `GET /models` 全量（含能力字段）。
    ///
    /// 一次会话里调用方自己决定要不要缓存（`Pie` 缓存一份给窗口 / 思考档位用）。
    pub async fn models(&self) -> Result<Vec<ModelInfo>, LlmError> {
        self.http
            .with_retry(
                "模型列表请求",
                || async move {
                    let parsed: ModelsResponse = self
                        .http
                        .send_json(self.http.request(reqwest::Method::GET, "models"))
                        .await?;
                    Ok(parsed.data)
                },
                |attempt, e| default_retry(self.http.max_retries, attempt, e),
            )
            .await
    }

    /// 查询账号余额（`GET /user/balance`，DeepSeek 扩展，文档见
    /// <https://api-docs.deepseek.com/zh-cn/api/get-user-balance/>）。
    ///
    /// 返回的是**原样**结构（可能多币种）：要显示成一行是展示层的事（见 `tui::status::balance_text`）。
    /// 非 OpenAI 兼容端点大多没这个接口（一般回 404）——调用方该当成「拿不到」，不当错误报。
    pub async fn balance(&self) -> Result<Balance, LlmError> {
        self.http
            .with_retry(
                "余额查询",
                || async move {
                    self.http
                        .send_json(self.http.request(reqwest::Method::GET, "user/balance"))
                        .await
                },
                |attempt, e| default_retry(self.http.max_retries, attempt, e),
            )
            .await
    }
}
// ---------------------------------------------------------------- 流式状态累积

#[derive(Default)]
struct StreamState {
    content: String,
    reasoning: String,
    usage: Usage,
    /// 按 index 归并 tool_call 增量（BTreeMap 保证顺序 = index 顺序）。
    tool_calls: BTreeMap<usize, ToolCall>,
    /// 见过 `finish_reason`（或者调用方直接把 `[DONE]` 当终态）——**只用来判定**
    /// 「EOF 算不算正常结束」，见 [`StreamState::broken`]。
    finished: bool,
}

impl StreamState {
    /// 吞一个流式块。
    ///
    /// 流内错误和无法归并的调用都要中止。**流里带了 `{"error": …}` 块**时没有 `choices`，
    /// 不特地认出来就会被"choices 为空 → 忽略"吞掉，最后只剩前面那点增量。
    fn absorb<F>(
        &mut self,
        chunk: StreamChunkWire,
        on_chunk: &mut F,
        answered: &AtomicBool,
    ) -> Result<(), LlmError>
    where
        F: FnMut(ChunkEvent) + ?Sized,
    {
        if let Some(err) = chunk.error {
            return Err(self.broken(&format!("服务端在流里报错: {}", error_text(&err))));
        }
        if let Some(u) = chunk.usage {
            self.usage = u;
        }
        let Some(choice) = chunk.choices.into_iter().next() else {
            return Ok(());
        };
        // 终态只置标志、**不提前返回**：usage 块常在 `finish_reason` 之后
        if choice.finish_reason.is_some_and(|r| !r.is_empty()) {
            self.finished = true;
        }
        let delta = choice.delta;
        if let Some(r) = delta.reasoning_content.filter(|s| !s.is_empty()) {
            self.reasoning.push_str(&r);
            // 思考不算「答复已吐出」：它不进消息流，重发不会重复（空回复就靠这一条才能重试）
            on_chunk(ChunkEvent::ReasoningDelta(r));
        }
        if let Some(c) = delta.content.filter(|s| !s.is_empty()) {
            self.content.push_str(&c);
            // 首段有效正文前的空白留在本次尝试里。重试时丢弃，成功时连同缩进一起发出。
            if answered.load(Ordering::Relaxed) {
                on_chunk(ChunkEvent::ContentDelta(c));
            } else if !c.trim().is_empty() {
                answered.store(true, Ordering::Relaxed);
                on_chunk(ChunkEvent::ContentDelta(self.content.clone()));
            }
        }
        for tc in delta.tool_calls.unwrap_or_default() {
            let index = tc.index.unwrap_or(0);
            let (name, arguments) = match tc.function {
                Some(f) => (f.name.unwrap_or_default(), f.arguments.unwrap_or_default()),
                None => (String::new(), String::new()),
            };
            let slot = self.tool_calls.entry(index).or_default();
            if let Some(id) = tc.id.filter(|s| !s.is_empty()) {
                if !slot.id.is_empty() && slot.id != id {
                    return Err(self.broken(&format!("工具调用 index {index} 对应多个 id")));
                }
                slot.id = id;
            }
            if !name.is_empty() {
                slot.function.name = name;
            }
            slot.function.arguments.push_str(&arguments);
            if !answered.swap(true, Ordering::Relaxed) && !self.content.is_empty() {
                on_chunk(ChunkEvent::ContentDelta(self.content.clone()));
            }
            on_chunk(ChunkEvent::ToolCallDelta {
                index,
                id: slot.id.clone(),
                name: slot.function.name.clone(),
                arguments,
            });
        }
        Ok(())
    }

    /// 「流没走完」的错：把已经收到的量写进文案，方便分辨是对端断流还是我们自己超时。
    fn broken(&self, what: &str) -> LlmError {
        LlmError::Incomplete {
            what: format!(
                "{what}（已收到正文 {} 字 / 思考 {} 字 / 工具调用 {} 个）",
                self.content.chars().count(),
                self.reasoning.chars().count(),
                self.tool_calls.len()
            ),
        }
    }

    /// 收工：**空回复当失败**（`Incomplete` → 可重试），否则组装成 [`LlmResult`]。
    ///
    /// 服务端偶尔「思考完就 `finish_reason`」—— 既没正文也没 `tool_calls` 的 assistant
    /// 写进历史就会被服务端判 400（`content or tool_calls must be set`），所以宁可当失败重发。
    fn into_result(self) -> Result<LlmResult, LlmError> {
        LlmResult {
            content: (!self.content.is_empty()).then_some(self.content),
            reasoning_content: (!self.reasoning.is_empty()).then_some(self.reasoning),
            tool_calls: self.tool_calls.into_values().collect(),
            usage: self.usage,
        }
        .checked()
    }
}

/// 处理一条 SSE 文本：返回 `true` = 收到 `[DONE]`（该收工了）。
///
/// 空行 / `: keepalive` 注释 / 非 `data:` 行都无操作（与 SSE 规范一致）。
/// 见 `finish_reason` **不**在这里收工（它只能证明"说完了"，见 [`StreamState::absorb`]）。
fn feed_sse_line<F>(
    line: &str,
    state: &mut StreamState,
    on_chunk: &mut F,
    answered: &AtomicBool,
) -> Result<bool, LlmError>
where
    F: FnMut(ChunkEvent) + ?Sized,
{
    let line = line.trim();
    if line.is_empty() || line.starts_with(':') {
        return Ok(false);
    }
    let Some(payload) = line.strip_prefix("data:") else {
        return Ok(false);
    };
    let payload = payload.trim();
    if payload == "[DONE]" {
        return Ok(true);
    }
    let chunk: StreamChunkWire = serde_json::from_str(payload)
        .map_err(|e| LlmError::Protocol(format!("流式块解析失败: {e} — {payload}")))?;
    state.absorb(chunk, on_chunk, answered)?;
    Ok(false)
}

/// 从流里的 `{"error": …}` 块里挑一句人话（OpenAI 兼容端大多是 `{message,type,code}`）。
fn error_text(v: &Value) -> String {
    let pick = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
    let text = pick("message")
        .or_else(|| pick("type"))
        .unwrap_or_else(|| v.to_string().chars().take(200).collect());
    one_line(&text)
}

// ---------------------------------------------------------------- 线上结构

#[derive(Deserialize)]
struct ChatResponse {
    #[serde(default)]
    choices: Vec<Choice>,
    #[serde(default)]
    usage: Option<Usage>,
}

#[derive(Deserialize)]
struct Choice {
    message: ResponseMessage,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ResponseMessage {
    content: Option<String>,
    tool_calls: Option<Vec<ToolCall>>,
    reasoning_content: Option<String>,
}

#[derive(Deserialize)]
struct StreamChunkWire {
    #[serde(default)]
    choices: Vec<StreamChoice>,
    #[serde(default)]
    usage: Option<Usage>,
    /// 有的网关断开前不关连接，而是发一个 `data: {"error":{…}}`（OpenAI 兼容端的约定不统一）。
    /// 不接这个字段就会被当成"choices 为空的块"静默丢掉。
    #[serde(default)]
    error: Option<Value>,
}

#[derive(Deserialize)]
struct StreamChoice {
    #[serde(default)]
    delta: StreamDelta,
    /// `stop` / `length` / `tool_calls` / `content_filter`：**只有它（或 `[DONE]`）能证明回复说完了**。
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct StreamDelta {
    content: Option<String>,
    reasoning_content: Option<String>,
    tool_calls: Option<Vec<StreamToolCall>>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct StreamToolCall {
    index: Option<usize>,
    id: Option<String>,
    function: Option<StreamFunction>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct StreamFunction {
    name: Option<String>,
    arguments: Option<String>,
}

#[derive(Deserialize)]
struct ModelsResponse {
    #[serde(default)]
    data: Vec<ModelInfo>,
}

/// 账号余额（`GET /user/balance` 的原样响应）。
///
/// 服务端把金额写成**字符串**（`"110.00"`，避免浮点误差）——这里也不动它，
/// 要算要说都交给展示层。
#[derive(Debug, Clone, PartialEq, Deserialize, serde::Serialize)]
pub struct Balance {
    /// 当前账户是否有余额可供 API 调用
    #[serde(default)]
    pub is_available: bool,
    #[serde(default)]
    pub balance_infos: Vec<BalanceInfo>,
}

/// 一个币种的余额明细。
#[derive(Debug, Clone, PartialEq, Deserialize, serde::Serialize)]
pub struct BalanceInfo {
    /// `CNY` / `USD`
    pub currency: String,
    /// 总的可用余额（含赠金 + 充值）
    pub total_balance: String,
    /// 未过期的赠金余额
    #[serde(default)]
    pub granted_balance: String,
    /// 充值余额
    #[serde(default)]
    pub topped_up_balance: String,
}

/// `GET /models` 的一条：`id` 一直都有，其余是服务端后加的**能力信息**（缺了就是 `None`）。
///
/// 为什么要它：窗口 / 输出上限 / 输入模态 / 思考档位以前只能写死在代码里（那份模型名白名单
/// 就是这么来的，2026-11-29 删了）。服务端现在给，就照它来 —— 但**永远当"可选信息"**：
/// 老端点、中转站、离线都不能因此失败（`#[serde(default)]` + 调用点回退）。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct ModelInfo {
    pub id: String,
    /// 展示名（`DeepSeek-V4.1-Flash`），只给人看
    pub name: Option<String>,
    /// 上下文窗口（**输入 + 输出一起算**）
    pub context_window: Option<usize>,
    /// 单次输出上限（= `max_tokens` 的合法上限）
    pub max_output_tokens: Option<usize>,
    /// 输入模态：`["text"]` / `["text","image"]`
    pub input_modalities: Vec<String>,
    /// 思考档位：`supported_levels` / `default_level`
    pub effort: Option<ModelEffort>,
}

/// 模型支持的思考档位（`effort.supported_levels`）。**只当提示**：别名（`xhigh` / `minimal`）
/// 服务端照收（2026-11-29 实测 200），所以别拿它拦截 `-t`。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct ModelEffort {
    pub supported_levels: Vec<String>,
    pub default_level: Option<String>,
}

/// 非流式响应不是 JSON 时的人话（带上**证据**，否则只会看到 “expected value at line 1”）。
///
/// 踩过：`base_url` 少写 `/v1` 时，new-api 会把 `POST /chat/completions` 当**网页请求**，
/// 回 200 + `text/html`（它自己的首页）—— 根本猜不到是“地址拼错了”。
fn wrong_json_message(status: u16, ctype: &str, body: &[u8], err: &serde_json::Error) -> String {
    let head = String::from_utf8_lossy(&body[..body.len().min(120)]);
    let looks_html = ctype.contains("html") || head.trim_start().starts_with('<');
    let hint = if looks_html {
        "；这是网页/HTML 响应 —— `base_url` 可能少了 `/v1`（例：`https://host:8081/v1`）"
    } else if body.is_empty() {
        "；响应体是空的（端点没回内容 / 被代理吃掉了）"
    } else {
        ""
    };
    format!(
        "响应不是合法 JSON（http {status}，{ctype}，{}B）：{err}；body 开头：{head}{hint}",
        body.len()
    )
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    // 单线程的测试里用 `Cell` 计数就行（`Send` 约束只对 spawn 出去的 future 有意义）
    use std::cell::Cell;

    /// 本地假装一个 OpenAI 兼容端：按顺序**每个连接**回一段固定响应（列表用完就关监听）。
    /// 不返回 `[DONE]` 就是"被截断的流"。返回 `base_url`。
    ///
    /// 多条是给重试用例的（第一次失败、第二次成功）；`max_retries = 0` 的用例只要一条。
    fn fake_sse_endpoint_seq(bodies: Vec<&'static str>) -> String {
        recording_endpoint(bodies).0
    }

    pub(crate) fn recording_endpoint(
        bodies: Vec<&str>,
    ) -> (String, std::sync::mpsc::Receiver<Value>) {
        let bodies: Vec<_> = bodies.into_iter().map(str::to_owned).collect();
        let (tx, rx) = std::sync::mpsc::channel();
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        std::thread::spawn(move || {
            for body in bodies {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                // 先把**整个请求**（头 + `Content-Length` 字节的 body）读干净：留着未读的入站数据
                // 就 close，内核会回 RST，客户端看到的是"连接被重置"而不是**干净的 EOF**。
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
                let mut body_buf = vec![0u8; len];
                let _ = stream.read_exact(&mut body_buf);
                if let Ok(value) = serde_json::from_slice(&body_buf) {
                    let _ = tx.send(value);
                }
                let _ = stream.write_all(body.as_bytes());
                let _ = stream.flush();
                // 写完就半关：客户端读到 EOF，但不会收到 RST
                let _ = stream.shutdown(std::net::Shutdown::Write);
                let _ = std::io::copy(&mut stream, &mut std::io::sink());
            }
        });
        (format!("http://{addr}"), rx)
    }

    /// 只服务一次：`max_retries = 0` 的用例一次请求一条连接。
    pub(crate) fn fake_sse_endpoint(body: &'static str) -> String {
        fake_sse_endpoint_seq(vec![body])
    }

    fn sse_client(base_url: &str) -> LlmClient {
        let config = Config {
            model: "m".into(),
            base_url: base_url.into(),
            api_key: "k".into(),
            max_retries: 0,
            ..Default::default()
        };
        LlmClient::new(&config).expect("client")
    }

    #[tokio::test]
    async fn stalled_error_body_keeps_http_status() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut buf = [0; 1024];
            assert!(stream.read(&mut buf).unwrap() > 0);
            stream
                .write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 100\r\n\r\n")
                .unwrap();
            // 只回响应头，等客户端自己断开。
            let _ = std::io::copy(&mut stream, &mut std::io::sink());
        });
        let mut client = sse_client(&url);
        Arc::make_mut(&mut client.http).timeout = Duration::from_millis(500);
        let err = client.models().await.unwrap_err();
        assert_eq!(err.status(), Some(401), "{err}");
        assert!(!err.retryable());
    }

    #[tokio::test]
    async fn stream_400_preserves_context_errors() {
        let url = fake_sse_endpoint(
            "HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\ncontext_length_exceeded",
        );
        let err = sse_client(&url)
            .complete(&[], &[], RequestOptions::default(), |_| {})
            .await
            .unwrap_err();
        assert!(err.is_context_overflow(), "{err}");
    }

    #[tokio::test]
    async fn stream_400_unsupported_usage_still_falls_back() {
        let url = fake_sse_endpoint_seq(vec![
            "HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\nUnknown parameter: stream_options",
            concat!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\r\n\r\ndata: [DONE]",
            ),
        ]);
        let out = sse_client(&url)
            .complete(&[], &[], RequestOptions::default(), |_| {})
            .await
            .unwrap();
        assert_eq!(out.content.as_deref(), Some("ok"));
    }

    #[tokio::test]
    async fn incomplete_tool_calls_never_reach_dispatch() {
        let streamed = concat!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"function\":{\"name\":\"read\"}}]}}]}\n\n",
            "data: [DONE]\n\n",
        );
        let plain = concat!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n",
            r#"{"choices":[{"message":{"content":"ok","tool_calls":[{"id":"a","function":{}}]}}]}"#,
        );
        for (stream, response) in [(true, streamed), (false, plain)] {
            let err = sse_client(&fake_sse_endpoint(response))
                .complete(
                    &[],
                    &[],
                    RequestOptions::default().with_stream(Some(stream)),
                    |_| {},
                )
                .await
                .unwrap_err();
            assert!(matches!(err, LlmError::Incomplete { .. }), "{err}");
        }
    }

    /// **本文件里最重要的一条回归**：流在结束标记之前断掉，绝不能当成功。
    ///
    /// 旧行为把 EOF 当"流正常结束"，于是只收到一句 thinking 的半个回复被写进历史；
    /// 那条 assistant 既无 `content` 也无 `tool_calls`，服务端回 `Invalid assistant message:
    /// content or tool_calls must be set`（400）—— 之后每一轮都失败，整个会话报废
    /// （2026-11-03 的 `chat-20261101-214609_271716` 就是这么没的）。
    #[tokio::test]
    async fn a_stream_cut_before_the_terminator_is_an_error() {
        let url = fake_sse_endpoint(concat!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"The\"}}]}\n\n",
        ));
        let err = sse_client(&url)
            .complete(&[], &[], RequestOptions::default(), |_| {})
            .await
            .expect_err("没有 [DONE] / finish_reason 的流不能当成功");
        assert!(matches!(err, LlmError::Incomplete { .. }), "{err}");
        assert!(err.to_string().contains("思考 3 字"), "{err}");
    }

    /// 对照：有 `[DONE]` 的流照旧是成功，内容一点不少。
    #[tokio::test]
    async fn a_stream_with_done_is_accepted() {
        let url = fake_sse_endpoint(concat!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"你好\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        ));
        let out = sse_client(&url)
            .complete(&[], &[], RequestOptions::default(), |_| {})
            .await
            .expect("带 [DONE] 的流该成功");
        assert_eq!(out.content.as_deref(), Some("你好"));
    }

    /// `finish_reason` 也算终态（有端不发 `[DONE]`）：EOF 到这里就算正常结束。
    #[tokio::test]
    async fn a_stream_ending_at_finish_reason_is_accepted() {
        let url = fake_sse_endpoint(concat!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"好了\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        ));
        let out = sse_client(&url)
            .complete(&[], &[], RequestOptions::default(), |_| {})
            .await
            .expect("见了 finish_reason 就算说完");
        assert_eq!(out.content.as_deref(), Some("好了"));
    }

    /// 服务端「思考完就 finish_reason」的空回复：有终态、也没断流，但没正文也没 `tool_calls`。
    ///
    /// 它也必须是**错**（`Incomplete`，且 `retryable()`）—— 既不能当成功交出去（写进历史就 400），
    /// 也要能进 `with_retry` 的退避重试。
    #[tokio::test]
    async fn an_empty_reply_is_an_incomplete_error() {
        let url = fake_sse_endpoint(concat!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"The\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        ));
        let err = sse_client(&url)
            .complete(&[], &[], RequestOptions::default(), |_| {})
            .await
            .expect_err("空回复不能当成功");
        let text = err.to_string();
        assert!(matches!(err, LlmError::Incomplete { .. }), "{text}");
        assert!(text.contains("空回复"), "{text}");
        assert!(text.contains("思考 3 字"), "{text}");
        assert!(err.retryable(), "空回复要能进重试：{text}");
    }

    /// 非流式同一口径：`content` 空且没 `tool_calls` 也算空回复。
    #[tokio::test]
    async fn an_empty_non_stream_reply_is_an_incomplete_error() {
        let json = r#"{"choices":[{"message":{"content":"","reasoning_content":"The"}}]}"#;
        let body: &'static str = Box::leak(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
                json.len()
            )
            .into_boxed_str(),
        );
        let url = fake_sse_endpoint(body);
        let err = sse_client(&url)
            .complete(
                &[],
                &[],
                RequestOptions::default().with_stream(Some(false)),
                |_| {},
            )
            .await
            .expect_err("非流式的空回复也不能当成功");
        let text = err.to_string();
        assert!(matches!(err, LlmError::Incomplete { .. }), "{text}");
        assert!(
            text.contains("空回复") && text.contains("思考 3 字"),
            "{text}"
        );
    }

    /// 空回复进**同一个退避重试**：上一次只吐了思考（不画进消息流），重发安全 → 第二次拿到真答复。
    #[tokio::test]
    async fn an_empty_reply_is_retried() {
        let url = fake_sse_endpoint_seq(vec![
            concat!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"The\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n",
            ),
            concat!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"好了\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n",
            ),
        ]);
        let config = Config {
            model: "m".into(),
            base_url: url,
            api_key: "k".into(),
            max_retries: 1,
            ..Default::default()
        };
        let out = LlmClient::new(&config)
            .expect("client")
            .complete(&[], &[], RequestOptions::default(), |_| {})
            .await
            .expect("空回复该被重试掉");
        assert_eq!(out.content.as_deref(), Some("好了"));
    }

    #[tokio::test]
    async fn audit_whitespace() {
        let url = fake_sse_endpoint_seq(vec![
            concat!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"  \"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n",
            ),
            concat!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"好了\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n",
            ),
        ]);
        let config = Config {
            model: "m".into(),
            base_url: url,
            api_key: "k".into(),
            max_retries: 1,
            ..Default::default()
        };
        let out = LlmClient::new(&config)
            .expect("client")
            .complete(&[], &[], RequestOptions::default(), |_| {})
            .await
            .expect("空回复该被重试掉");
        assert_eq!(out.content.as_deref(), Some("好了"));
    }

    #[tokio::test]
    async fn recheck_whitespace_stream() {
        let url = fake_sse_endpoint_seq(vec![
            concat!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"  \"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n",
            ),
            concat!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"好了\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n",
            ),
        ]);
        let config = Config {
            model: "m".into(),
            base_url: url,
            api_key: "k".into(),
            max_retries: 1,
            ..Default::default()
        };
        let mut emitted = String::new();
        let out = LlmClient::new(&config)
            .expect("client")
            .complete(&[], &[], RequestOptions::default(), |ev| {
                if let ChunkEvent::ContentDelta(text) = ev {
                    emitted.push_str(&text);
                }
            })
            .await
            .expect("空回复该被重试掉");
        assert_eq!(emitted, out.content.unwrap());
    }

    /// 对照：**吐过正文**再断的不能重试（重来会把那半句说两遍）。
    ///
    /// 端点第二次能给出完整答复 —— 真重试了就不会报错，所以 `expect_err` 就是"没重试"的证明。
    #[tokio::test]
    async fn a_cut_stream_after_content_is_not_retried() {
        let url = fake_sse_endpoint_seq(vec![
            concat!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"半句\"}}]}\n\n",
            ),
            concat!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"好了\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n",
            ),
        ]);
        let config = Config {
            model: "m".into(),
            base_url: url,
            api_key: "k".into(),
            max_retries: 1,
            ..Default::default()
        };
        let err = LlmClient::new(&config)
            .expect("client")
            .complete(&[], &[], RequestOptions::default(), |_| {})
            .await
            .expect_err("吐过正文就不能重发");
        assert!(matches!(err, LlmError::Incomplete { .. }), "{err}");
    }

    /// `model` / `effort`：**只进会话文件**，绝不进请求体（服务端不认这两个键）。
    #[test]
    fn model_and_effort_are_recorded_but_never_sent() {
        let mut m = Message::assistant("答");
        m.model = Some("deepseek-v4-pro".into());
        m.effort = Some("high".into());
        let api = m.to_api();
        assert!(api.get("model").is_none(), "{api}");
        assert!(api.get("effort").is_none(), "{api}");
        // 落盘形状：读回来一样（复盘时靠它回答"这条是哪个模型跑的"）
        let json = serde_json::to_string(&m).unwrap();
        assert!(
            json.contains("deepseek-v4-pro") && json.contains("\"effort\":\"high\""),
            "{json}"
        );
        let back: Message = serde_json::from_str(&json).unwrap();
        assert_eq!(back.model.as_deref(), Some("deepseek-v4-pro"));
        assert_eq!(back.effort.as_deref(), Some("high"));
        // 老会话没有这两个键也读得回来
        let old: Message = serde_json::from_str(r#"{"role":"assistant","content":"答"}"#).unwrap();
        assert!(old.model.is_none() && old.effort.is_none());
    }

    /// 「半条回复」的判定：只要没有正文也没有 `tool_calls` 就算（思考内容不算答案）。
    #[test]
    fn empty_assistant_detection_covers_the_degenerate_shapes() {
        let only_thinking = Message {
            role: "assistant".into(),
            reasoning_content: Some("The".into()),
            ..Default::default()
        };
        assert!(only_thinking.is_empty_assistant());
        let blank = Message::assistant("  \n ");
        assert!(blank.is_empty_assistant());
        let empty_calls = Message {
            role: "assistant".into(),
            tool_calls: Some(Vec::new()),
            ..Default::default()
        };
        assert!(empty_calls.is_empty_assistant());
        // 有正文 / 有工具调用 / 不是 assistant 的，一律不算
        assert!(!Message::assistant("答").is_empty_assistant());
        let with_calls = Message {
            role: "assistant".into(),
            tool_calls: Some(vec![ToolCall::default()]),
            ..Default::default()
        };
        assert!(!with_calls.is_empty_assistant());
        assert!(!Message::user("").is_empty_assistant());
    }

    /// 压缩元数据与「落盘」绑死：**工具级一定带原文**（只有轮次级会「已压过但没落盘」）。
    ///
    /// 这是 2026-10-02 那个 bug 的护栏：会话层曾无条件调旧的 `mark_compressed(1, spill)`
    /// （`spill` 为 `None` 也照标）→ 每条 tool 消息一出生就是「级别 1 无指针」→
    /// `compact_tools` 以为都已压过而永远跳过它，工具级压缩静默失效。
    #[test]
    fn compaction_markers_keep_kind_and_path_together() {
        let raw = Path::new("/tmp/raw-ab12");
        let path_of = |m: &Message| {
            m.compaction
                .as_ref()
                .and_then(Compaction::path)
                .map(str::to_string)
        };

        let mut tool = Message::tool_result("c1", "bash", "x");
        tool.compaction = Some(Compaction::tool(raw));
        assert_eq!(path_of(&tool).as_deref(), Some("/tmp/raw-ab12"));

        let mut turn = Message::assistant("摘要");
        turn.compaction = Some(Compaction::turn(Some(raw), Some(12)));
        assert_eq!(path_of(&turn).as_deref(), Some("/tmp/raw-ab12"));
        assert_eq!(
            turn.compaction.as_ref().and_then(Compaction::folded),
            Some(12)
        );
        // 落盘失败：还是轮次级（已压过），只是没有可回查的指针 —— 光看路径区分不出这两件事
        let mut failed = Message::assistant("摘要");
        failed.compaction = Some(Compaction::turn(None, Some(3)));
        assert!(matches!(
            &failed.compaction,
            Some(Compaction::Turn { path: None, .. })
        ));

        let mut window = Message::system("窗口摘要");
        window.compaction = Some(Compaction::session(raw, Some(40)));
        assert_eq!(path_of(&window).as_deref(), Some("/tmp/raw-ab12"));
        assert_eq!(
            window.compaction.as_ref().and_then(Compaction::folded),
            Some(40)
        );

        // 没落盘的原始消息：没有元数据（工具级压缩据此才认得出它还没压过）
        let fresh = Message::tool_result("c2", "read", "x");
        assert!(fresh.compaction.is_none());

        // 落盘形状：变体即级别（`{"kind":"turn",…}`），JSONL 能原样读回
        let json = serde_json::to_string(&turn).unwrap();
        assert!(json.contains(r#""kind":"turn""#), "{json}");
        let back: Message = serde_json::from_str(&json).unwrap();
        assert_eq!(back.compaction, turn.compaction);
        // 落盘失败（`path: None`）也读得回来；连 `path` 键都缺的极简形式也认
        let json = serde_json::to_string(&failed).unwrap();
        let back: Message = serde_json::from_str(&json).unwrap();
        assert_eq!(back.compaction, failed.compaction);
        let bare: Message = serde_json::from_str(
            r#"{"role":"assistant","content":"摘要","compaction":{"kind":"turn"}}"#,
        )
        .unwrap();
        assert!(matches!(
            bare.compaction,
            Some(Compaction::Turn {
                path: None,
                tokens_before: None,
                folded: None
            })
        ));
        // 老会话没有 `folded` 也能读（= 不知道，而不是 0）
        let old: Message = serde_json::from_str(
            r#"{"role":"assistant","content":"摘要","compaction":{"kind":"turn","path":"/tmp/raw-ab12"}}"#,
        )
        .unwrap();
        assert_eq!(old.compaction.as_ref().and_then(Compaction::folded), None);
    }

    /// `thought_ms` 是纯本地元数据：**绝不进 API 请求体**（回放才用它）。
    #[test]
    fn thought_ms_stays_out_of_the_api_payload_and_survives_jsonl() {
        let m = Message {
            role: "assistant".into(),
            content: Some(Content::Text("hi".into())),
            reasoning_content: Some("想过".into()),
            thought_ms: Some(1234),
            ..Default::default()
        };
        let api = m.to_api();
        assert!(api.get("thought_ms").is_none(), "不许进请求体：{api}");
        assert_eq!(api["content"], "hi");
        assert_eq!(api["reasoning_content"], "想过");
        // 落盘（会话 JSONL）要保住它，否则回放还原不出「• Thought for …」
        let back: Message = serde_json::from_str(&serde_json::to_string(&m).unwrap()).unwrap();
        assert_eq!(back.thought_ms, Some(1234));
    }

    /// 带图的 tool 消息（`Content::Parts`）必须**原样**进请求体。
    ///
    /// 上传表单的字段顺序：`purpose` 必须在 `file` 之前（服务端硬要求，写反 400）。
    #[test]
    fn upload_fields_put_purpose_before_the_file_part() {
        let fields = upload_fields(Purpose::TextRecognition, 30);
        assert_eq!(fields[0].0, "purpose", "{fields:?}");
        assert_eq!(fields[0].1, "text_recognition");
        assert_eq!(fields[1].0, "expires_after[anchor]");
        assert_eq!(fields[2].0, "expires_after[seconds]");
        assert_eq!(fields[2].1, (30 * 86_400).to_string());
        // ttl = 0 → 不发 `expires_after`（服务端当永久件）
        let forever = upload_fields(Purpose::UserData, 0);
        assert_eq!(forever.len(), 1, "{forever:?}");
        assert_eq!(forever[0].1, "user_data");
        // 超过服务端上限的天数被夹回 30
        let capped = upload_fields(Purpose::UserData, 99);
        assert_eq!(capped[2].1, (30 * 86_400).to_string());
    }

    /// 文档上传的重试策略：超时 / 504 不重试（否则 5×300s，还会让按页计费的解析重跑）。
    #[test]
    fn upload_retry_gives_up_on_timeout_and_504() {
        let timeout = LlmError::Timeout {
            what: "文档解析",
            secs: 300.0,
        };
        assert_eq!(upload_retry(5, 0, &timeout), Retry::Give);
        let api = |status: u16| LlmError::Api {
            status,
            body: String::new(),
            retry_after: None,
        };
        assert_eq!(upload_retry(5, 0, &api(504)), Retry::Give, "解析超时限");
        assert_eq!(
            upload_retry(5, 0, &api(503)),
            Retry::Backoff,
            "服务忙可重试"
        );
        assert_eq!(upload_retry(0, 0, &api(503)), Retry::Give, "额度用尽");
    }

    /// 配置层 → 协议层：`off` 不映射（"给服务端发 off" 构造不出来）。
    #[test]
    fn doc_purpose_maps_to_protocol_purpose() {
        assert_eq!(Purpose::from_doc(crate::config::DocPurpose::Off), None);
        assert_eq!(
            Purpose::from_doc(crate::config::DocPurpose::Text),
            Some(Purpose::TextRecognition)
        );
        assert_eq!(
            Purpose::from_doc(crate::config::DocPurpose::Rich),
            Some(Purpose::RichLayoutRecognition)
        );
        assert!(Purpose::TextRecognition.is_parsed());
        assert!(!Purpose::UserData.is_parsed());
    }

    /// 发给模型前**剥掉终端样式**（颜色码 / 控制字符 / `\r` 覆盖过的中间态）：历史与事件里存的是
    /// 原文（TUI 要拿它渲染颜色），只有 `to_api` 这一个出口清洗 —— 见 [`crate::text`]。
    #[test]
    fn api_content_is_stripped_of_terminal_styling() {
        let tool = Message::tool_result(
            "call_1",
            "bash",
            "\u{1b}[32m+\u{1b}[0m 新增\n进度 1\r进度 100%",
        );
        assert_eq!(tool.to_api()["content"], "+ 新增\n进度 100%");

        // 用户粘贴的终端输出同样清洗
        assert_eq!(
            Message::user("\u{1b}[31m红\u{1b}[0m").to_api()["content"],
            "红"
        );

        // 多模态：只清洗 `text` 块，附件块一个字节不动
        let with_parts = Message {
            role: "user".into(),
            content: Some(Content::Parts(vec![
                json!({"type": "text", "text": "\u{1b}[1m粗\u{1b}[0m"}).into(),
                json!({"type": "image_url", "image_url": {"url": "data:x"}}).into(),
            ])),
            ..Default::default()
        };
        let api = with_parts.to_api();
        assert_eq!(api["content"][0]["text"], "粗");
        assert_eq!(api["content"][1]["type"], "image_url");
    }

    /// 附件**不挂 tool 消息**（2026-11-29 实测：tool 消息里的 `file` 块服务端只当图片，
    /// 文档会被 400）。图文与文档统一走紧随其后的一条 `synthetic` user 消息；
    /// `to_api` 对它原样透传 parts（只取 `Text` 会把它吞成空串）。
    #[test]
    fn attachments_ride_a_synthetic_user_message_not_the_tool_message() {
        let tool = Message::tool_result("call_1", "read", "已读取文档（内容会随本次请求发送）");
        let api = tool.to_api();
        assert_eq!(api["role"], "tool");
        assert_eq!(api["tool_call_id"], "call_1");
        assert_eq!(api["content"], "已读取文档（内容会随本次请求发送）");

        let file = Attachment::new(Path::new("x.png"), "image/png", 2, Some(Purpose::UserData));
        let user = Message::user_with_attachments("附件", &[file]);
        assert!(user.synthetic);
        assert!(!user.starts_turn());
        assert!(
            matches!(user.content,Some(Content::Parts(ref p)) if matches!(p[1], ContentPart::Attachment(_)))
        );
        assert!(!user.to_api().to_string().contains("x.png"));
        // 没有 content 的 tool 消息仍是空串（不是 null，API 不接受 null）
        let empty = Message {
            role: "tool".into(),
            tool_call_id: Some("call_2".into()),
            ..Default::default()
        };
        assert_eq!(empty.to_api()["content"], "");
    }

    /// `GET /models` 的能力字段：解析出来、缺字段不炸；`max_tokens` 被服务端上限夹住。
    #[test]
    fn models_carry_capabilities_and_clamp_max_tokens() {
        let json = r#"{"object":"list","data":[
            {"id":"m1","name":"M-O1","context_window":1000,"max_output_tokens":200,
             "input_modalities":["text","image"],
             "effort":{"supported_levels":["low","high"],"default_level":"high"}},
            {"id":"m2"}]}"#;
        // 假端点要求把 HTTP 响应的头部一起写进去（带 body 长度，客户端才读得完）
        let body: &'static str = Box::leak(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
                json.len()
            )
            .into_boxed_str(),
        );
        let base = fake_sse_endpoint(body);
        let rt = tokio::runtime::Runtime::new().unwrap();
        let client = sse_client(&base);
        let models = rt.block_on(client.models()).unwrap();
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].id, "m1");
        assert_eq!(models[0].context_window, Some(1000));
        assert_eq!(models[0].max_output_tokens, Some(200));
        assert_eq!(models[0].input_modalities, ["text", "image"]);
        let effort = models[0].effort.as_ref().expect("effort");
        assert_eq!(effort.supported_levels, ["low", "high"]);
        assert_eq!(effort.default_level.as_deref(), Some("high"));
        // 老端点只给 id：其余全是 None / 空，不炸
        assert_eq!(models[1].context_window, None);
        assert!(models[1].effort.is_none());

        // 夹：配置要 500，服务端上限 200 → 发出去的 `max_tokens` 是 200
        let base = fake_sse_endpoint(body);
        let mut client = sse_client(&base);
        client.max_tokens(Some(500));
        client.max_output_limit(Some(200));
        let b = client.request_body(&[], &[], false, false, RequestOptions::default());
        assert_eq!(b["max_tokens"], 200, "{b}");
        // 没设上限就照发（老端点 / 还没解析到）
        client.max_output_limit(None);
        let b = client.request_body(&[], &[], false, false, RequestOptions::default());
        assert_eq!(b["max_tokens"], 500, "{b}");
    }

    /// 超时错误要**说清楚在等什么、等了多久**。
    ///
    /// 以前 reqwest 把「流式响应体阶段超时」归成 `Kind::Decode`，界面上只有一句
    /// "error decoding response body"（看上去像 JSON 坏了）—— 这是 2026-10-17 那次现场报错的根源。
    #[test]
    fn timeout_error_names_what_and_how_long() {
        let e = LlmError::Timeout {
            what: "下一个数据块",
            secs: 60.0,
        };
        let s = e.to_string();
        assert!(s.contains("超时"), "{s}");
        assert!(s.contains("下一个数据块") && s.contains("60"), "{s}");
        assert!(e.retryable(), "超时是外部因素，该重试");
        assert_eq!(e.status(), None);
    }

    #[test]
    fn invalid_time_limits_fail_before_making_requests() {
        for value in [f64::NAN, f64::INFINITY, f64::MAX] {
            let config = Config {
                timeout_seconds: value,
                ..Default::default()
            };
            assert!(matches!(
                LlmClient::new(&config),
                Err(LlmError::Protocol(_))
            ));
            let config = Config {
                max_retry_delay_seconds: value,
                ..Default::default()
            };
            assert!(matches!(
                LlmClient::new(&config),
                Err(LlmError::Protocol(_))
            ));
        }
    }

    #[test]
    fn retry_delay_prefers_retry_after_and_clamps() {
        assert_eq!(retry_delay(3.0, Some(5.0)), 5.0);
        assert_eq!(retry_delay(3.0, Some(0.2)), 1.0); // 下限 1s
        assert_eq!(retry_delay(3.0, Some(600.0)), 60.0); // 上限 60s
        let d = retry_delay(0.0, None);
        assert_eq!(d, 1.0); // 无 Retry-After 时 1s 下限
    }

    /// 400 的分类：`file_id` 失效 / 上下文超限 / 其它——各自走不同的自愈路径。
    #[test]
    fn api_400_error_kinds_are_classified() {
        let api = |body: &str| LlmError::Api {
            status: 400,
            body: body.into(),
            retry_after: None,
        };
        let stale = api("Failed to find file: file_ids do not exist");
        assert!(stale.is_stale_file_error());
        assert!(!stale.is_context_overflow());

        let overflow = api("This model's maximum context length is 65536 tokens");
        assert!(overflow.is_context_overflow(), "文案里大小写不影响判定");
        assert!(!overflow.is_stale_file_error());
        assert!(api("context_length_exceeded").is_context_overflow());
        assert!(!api("invalid temperature").is_context_overflow());
        assert!(!api("invalid temperature").is_stale_file_error());
        assert!(!api("file-1 cannot be used as images").is_stale_file_error());
        // 非 400 不算（500 里恰好包含关键词也不行）
        assert!(
            !LlmError::Api {
                status: 500,
                body: "maximum context length".into(),
                retry_after: None,
            }
            .is_context_overflow()
        );
    }

    #[test]
    fn retryable_semantics_match() {
        let api = |s: u16| LlmError::Api {
            status: s,
            body: String::new(),
            retry_after: None,
        };
        assert!(api(408).retryable());
        assert!(api(409).retryable());
        assert!(api(429).retryable());
        assert!(api(500).retryable());
        assert!(!api(400).retryable());
        assert!(!api(401).retryable());
        assert!(!LlmError::Protocol("x".into()).retryable());
    }

    /// 默认判定：额度 + 可重试性（真正的等待/重试行为在 `retry_driver_*`）。
    #[test]
    fn default_retry_respects_budget_and_retryability() {
        let api = |s: u16| LlmError::Api {
            status: s,
            body: String::new(),
            retry_after: None,
        };
        assert_eq!(default_retry(2, 0, &api(429)), Retry::Backoff);
        assert_eq!(default_retry(2, 1, &api(503)), Retry::Backoff);
        assert_eq!(default_retry(2, 2, &api(429)), Retry::Give); // 额度用尽
        assert_eq!(default_retry(2, 0, &api(401)), Retry::Give); // 不可重试的 4xx
        assert_eq!(default_retry(0, 0, &api(500)), Retry::Give); // 配置成不重试
        assert_eq!(
            default_retry(2, 0, &LlmError::Protocol("x".into())),
            Retry::Give
        );
    }

    /// 驱动器自身：`Retry::Now` 立刻重来（不吃额度、不退避），`Retry::Give` 只尝试一次。
    #[tokio::test]
    async fn retry_driver_honours_now_and_give() {
        let c = LlmClient::new(&Config::default()).unwrap();
        let bad = || LlmError::Api {
            status: 400,
            body: String::new(),
            retry_after: None,
        };

        let calls = Cell::new(0);
        let ok: Result<u32, LlmError> = c
            .http
            .with_retry(
                "请求",
                || {
                    calls.set(calls.get() + 1);
                    async { if calls.get() < 3 { Err(bad()) } else { Ok(7) } }
                },
                |_, _| Retry::Now,
            )
            .await;
        assert_eq!(ok.unwrap(), 7);
        assert_eq!(calls.get(), 3);

        let calls = Cell::new(0);
        let e = c
            .http
            .with_retry(
                "请求",
                || {
                    calls.set(calls.get() + 1);
                    async { Err::<u32, _>(LlmError::Protocol("x".into())) }
                },
                |_, _| Retry::Give,
            )
            .await
            .unwrap_err();
        assert!(matches!(e, LlmError::Protocol(_)));
        assert_eq!(calls.get(), 1);
    }

    /// `GET /user/balance` 的响应形状：直接拿官方文档的例子当基准（金额是**字符串**）。
    #[test]
    fn balance_response_parses_the_documented_example() {
        let body = r#"{
            "is_available": true,
            "balance_infos": [
                {
                    "currency": "CNY",
                    "total_balance": "110.00",
                    "granted_balance": "10.00",
                    "topped_up_balance": "100.00"
                }
            ]
        }"#;
        let parsed: Balance = serde_json::from_str(body).expect("文档例子要能解");
        assert!(parsed.is_available);
        assert_eq!(parsed.balance_infos.len(), 1);
        let info = &parsed.balance_infos[0];
        assert_eq!(info.currency, "CNY");
        assert_eq!(info.total_balance, "110.00");
        assert_eq!(info.granted_balance, "10.00");
        assert_eq!(info.topped_up_balance, "100.00");

        // 字段缺失也不能崩（非 DeepSeek 端点 / 老版本可能少字段）
        let lenient: Balance = serde_json::from_str(
            "{\"balance_infos\":[{\"currency\":\"USD\",\"total_balance\":\"1.00\"}]}",
        )
        .expect("缺字段按默认值");
        assert!(!lenient.is_available);
        assert_eq!(lenient.balance_infos[0].granted_balance, "");
    }

    #[test]
    fn stale_file_error_is_recognized_from_body() {
        let e = LlmError::Api {
            status: 400,
            body: r#"{"error":{"message":"the following file_ids do not exist or are not created under your account"}}"#.into(),
            retry_after: None,
        };
        assert!(e.is_stale_file_error());
        let other = LlmError::Api {
            status: 400,
            body: "bad request".into(),
            retry_after: None,
        };
        assert!(!other.is_stale_file_error());
    }

    #[test]
    fn request_body_shape() {
        let mut config = Config {
            reasoning_effort: "high".into(),
            ..Config::default()
        };
        let c = LlmClient::new(&config).unwrap();
        let b = c.request_body(
            &[Message::user("hi")],
            &[],
            false,
            false,
            RequestOptions::default(),
        );
        assert_eq!(b["reasoning_effort"], "high");
        assert!(b.get("thinking").is_none());
        assert_eq!(b["max_tokens"], 128_000);
        // 默认 `response_format` = text：不发这个字段
        assert!(b.get("response_format").is_none());

        config.reasoning_effort = "none".into();
        let c = LlmClient::new(&config).unwrap();
        let b = c.request_body(
            &[Message::user("hi")],
            &[],
            true,
            true,
            RequestOptions::default(),
        );
        assert!(b.get("reasoning_effort").is_none());
        assert_eq!(b["thinking"]["type"], "disabled");
        assert_eq!(b["stream"], true);
        assert_eq!(b["stream_options"]["include_usage"], true);
    }

    /// 按次覆盖的**模型 / 长度 / 温度**（SDK 的 `Llm` 句柄就落在这几个字段上）。
    #[test]
    fn request_body_per_call_model_and_sampling() {
        let config = Config {
            model: "base-model".into(),
            ..Config::default()
        };
        let c = LlmClient::new(&config).unwrap();
        let body = |ro| c.request_body(&[Message::user("hi")], &[], false, false, ro);

        // 都不给 → 用客户端的
        let b = body(RequestOptions::default());
        assert_eq!(b["model"], "base-model");
        assert!(
            b.get("temperature").is_none(),
            "没给温度就不发这个字段：{b}"
        );

        // 给了 → 覆盖
        let ro = RequestOptions::default()
            .model("other-model")
            .max_tokens(64)
            .temperature(0.3);
        let b = body(ro);
        assert_eq!(b["model"], "other-model");
        assert_eq!(b["max_tokens"], 64);
        // f32 → JSON 会带浮点尾巴（0.30000001192092896）→ 只断言量级
        let t = b["temperature"].as_f64().expect("temperature");
        assert!((t - 0.3).abs() < 1e-6, "{t}");

        // `with_stream` 要保留其余覆盖项（改流式开关不该丢模型）
        let ro = RequestOptions::default()
            .model("m2")
            .with_stream(Some(true));
        let b = c.request_body(&[Message::user("hi")], &[], true, false, ro);
        assert_eq!(b["model"], "m2");
        assert_eq!(b["stream"], true);
    }

    #[test]
    fn request_body_per_call_overrides() {
        // 客户端自身是 `high`，按次覆盖压过它；`JsonObject` 才会发 `response_format`
        let config = Config {
            reasoning_effort: "high".into(),
            ..Config::default()
        };
        let c = LlmClient::new(&config).unwrap();
        let b = c.request_body(
            &[Message::user("hi")],
            &[],
            false,
            false,
            RequestOptions::ChatCompletions {
                reasoning_effort: Some("low"),
                response_format: ResponseFormat::JsonObject,
                stream: None,
                model: None,
                max_tokens: None,
                temperature: None,
            },
        );
        assert_eq!(b["reasoning_effort"], "low");
        assert!(b.get("thinking").is_none());
        assert_eq!(b["response_format"]["type"], "json_object");

        // 按次覆盖成「关闭思考」：`none` / 空串（归一同源）都走 `thinking: disabled`
        for level in ["none", "  "] {
            let b = c.request_body(
                &[Message::user("hi")],
                &[],
                false,
                false,
                RequestOptions::ChatCompletions {
                    reasoning_effort: Some(level),
                    response_format: ResponseFormat::Text,
                    stream: None,
                    model: None,
                    max_tokens: None,
                    temperature: None,
                },
            );
            assert!(b.get("reasoning_effort").is_none(), "{level}");
            assert_eq!(b["thinking"]["type"], "disabled");
        }

        // 字符串解析（Python 绑定走它）：认空串 / text / json_object，其余报错
        assert_eq!(ResponseFormat::from_name(""), Some(ResponseFormat::Text));
        assert_eq!(
            ResponseFormat::from_name("text"),
            Some(ResponseFormat::Text)
        );
        assert_eq!(
            ResponseFormat::from_name(" json_object "),
            Some(ResponseFormat::JsonObject)
        );
        assert_eq!(ResponseFormat::from_name("xml"), None);
    }

    #[test]
    fn usage_parses_deepseek_fields() {
        let u: Usage = serde_json::from_value(json!({
            "prompt_tokens": 10,
            "completion_tokens": 20,
            "total_tokens": 30,
            "prompt_cache_hit_tokens": 5,
            "prompt_cache_miss_tokens": 5,
            "completion_tokens_details": {"reasoning_tokens": 7}
        }))
        .unwrap();
        assert_eq!(u.prompt_tokens, Some(10));
        assert_eq!(u.prompt_cache_hit_tokens, Some(5));
        assert_eq!(u.reasoning_tokens(), Some(7));
    }

    /// 扫一块流：`(state, chunk_json, 收到的增量, answered)`。
    fn absorb_json(
        state: &mut StreamState,
        v: Value,
        seen: &mut Vec<ChunkEvent>,
        answered: &AtomicBool,
    ) -> Result<(), LlmError> {
        let chunk: StreamChunkWire = serde_json::from_value(v).unwrap();
        state.absorb(chunk, &mut |c| seen.push(c), answered)
    }

    #[test]
    fn stream_keeps_indentation_once_the_answer_starts() {
        let mut state = StreamState::default();
        let answered = AtomicBool::new(false);
        let mut seen = Vec::new();
        for part in ["  ", "\n  ", "code", " "] {
            absorb_json(
                &mut state,
                json!({"choices":[{"delta":{"content":part}}]}),
                &mut seen,
                &answered,
            )
            .unwrap();
            if !answered.load(Ordering::Relaxed) {
                assert!(seen.is_empty());
            }
        }
        let emitted: String = seen
            .into_iter()
            .filter_map(|ev| match ev {
                ChunkEvent::ContentDelta(text) => Some(text),
                _ => None,
            })
            .collect();
        assert_eq!(emitted, "  \n  code ");
        assert_eq!(state.into_result().unwrap().content.unwrap(), emitted);
    }

    #[test]
    fn stream_does_not_merge_different_calls_into_one_slot() {
        let mut state = StreamState::default();
        let err = absorb_json(
            &mut state,
            json!({"choices":[{"delta":{"tool_calls":[
                {"id":"a","function":{"name":"read"}},
                {"id":"b","function":{"name":"bash"}}
            ]}}]}),
            &mut Vec::new(),
            &AtomicBool::new(false),
        )
        .unwrap_err();
        assert!(matches!(err, LlmError::Incomplete { .. }));
    }

    #[test]
    fn stream_rejects_duplicate_tool_ids() {
        let mut state = StreamState::default();
        absorb_json(
            &mut state,
            json!({"choices":[{"delta":{"tool_calls":[
                {"index":0,"id":"a","function":{"name":"read"}},
                {"index":1,"id":"a","function":{"name":"bash"}}
            ]}}]}),
            &mut Vec::new(),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(matches!(
            state.into_result(),
            Err(LlmError::Incomplete { .. })
        ));
    }

    #[test]
    fn stream_state_merges_tool_call_deltas_by_index() {
        let mut state = StreamState::default();
        let answered = AtomicBool::new(false);
        let mut seen = Vec::new();
        let mut feed = |v: Value| absorb_json(&mut state, v, &mut seen, &answered);
        feed(
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"read","arguments":"{\"pa"}}]}}]}),
        )
        .expect("正常块不该报错");
        feed(
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"th\":\"a\"}"}}]}}]}),
        )
        .expect("正常块不该报错");
        // usage 块常在 `finish_reason` **之后**：见到终态不能提前收工，否则 token 上报丢掉
        feed(json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]})).expect("正常块");
        feed(json!({"choices":[{"delta":{"content":"done"}}],"usage":{"prompt_tokens":1}}))
            .expect("正常块不该报错");
        assert!(
            state.finished,
            "`finish_reason` 该把终态标志置上（只置标志、不提前收工）"
        );
        let result = state.into_result().unwrap();
        assert_eq!(result.tool_calls.len(), 1);
        assert_eq!(result.tool_calls[0].function.name, "read");
        assert_eq!(result.tool_calls[0].function.arguments, r#"{"path":"a"}"#);
        assert_eq!(result.tool_calls[0].kind, "function");
        assert_eq!(result.content.as_deref(), Some("done"));
        assert_eq!(result.usage.prompt_tokens, Some(1));
        assert!(answered.load(Ordering::Relaxed));
        assert_eq!(seen.len(), 3);
    }

    /// 流里带 `{"error":…}` 块：**必须报错**。不认它就会被"choices 为空 → 忽略"吞掉，
    /// 只剩前面那点增量 → 半个回复当成功（2026-11-03 那次会话报废就是这么来的）。
    #[test]
    fn stream_state_reports_an_inline_error_chunk() {
        let mut state = StreamState::default();
        let answered = AtomicBool::new(false);
        let mut seen = Vec::new();
        absorb_json(
            &mut state,
            json!({"choices":[{"delta":{"reasoning_content":"The"}}]}),
            &mut seen,
            &answered,
        )
        .expect("增量块本身没问题");
        assert!(!state.finished);
        let err = absorb_json(
            &mut state,
            json!({"error":{"message":"upstream closed","type":"server_error"}}),
            &mut seen,
            &answered,
        )
        .expect_err("流里的 error 块该变成错误");
        let text = err.to_string();
        assert!(text.contains("回复不完整"), "{text}");
        assert!(text.contains("upstream closed"), "{text}");
        // 已经收到的量要写进文案（判是断流还是我们的问题）
        assert!(text.contains("思考 3 字"), "{text}");
    }

    /// `feed_sse_line` 的三种"不值得处理"的行 + `[DONE]` 的判定。
    #[test]
    fn sse_lines_ignore_keepalives_and_stop_at_done() {
        let mut state = StreamState::default();
        let answered = AtomicBool::new(false);
        let mut chunks = Vec::new();
        for line in ["", ": keepalive", "event: finish", "data: {\"choices\":[]}"] {
            assert!(
                !feed_sse_line(line, &mut state, &mut |c| chunks.push(c), &answered).unwrap(),
                "{line:?} 不该收工"
            );
        }
        assert!(chunks.is_empty());
        assert!(feed_sse_line("data: [DONE]", &mut state, &mut |_| {}, &answered).unwrap());
    }

    /// `error_text` 是流里 `{"error":…}` 块的**唯一用户可见翻译**：三层优先级
    /// （`message` → `type` → 整个 JSON）+ 一行 + 长度上限，顺序不能变。
    ///
    /// 钉住的是**形状**（不钉具体服务端的措辞）：一旦优先级弄反，用户看到的就从
    /// `upstream closed` 变成 `{"message":…}` 那一坨。
    #[test]
    fn error_text_prefers_message_then_type_then_raw_json() {
        // 1. 优先 `message`（provider 最像人话的一层）
        assert_eq!(
            error_text(&json!({"message":"upstream closed","type":"server_error"})),
            "upstream closed"
        );
        // 2. 没 `message` 就退到 `type`
        assert_eq!(
            error_text(&json!({"type":"server_error","code":"x"})),
            "server_error"
        );
        // 3. 两层都没有：原样的 JSON（自己按 chars 收到 200 字，再见不到字段名就真没法猜了）
        let raw = error_text(&json!({"code":"x","detail":"y"}));
        assert!(raw.starts_with('{') && raw.ends_with('}'), "{raw}");
        assert!(raw.chars().count() <= 200, "{} 字", raw.chars().count());
        // 4. 多行 / 多空白压成一行（消息流里就是一条 `· …`）
        assert_eq!(error_text(&json!({"message":"a\n  b\tc"})), "a b c");
    }

    /// `brief()` 是**重试日志**用的：中文报错正文以前会踩 `String::truncate(240)`（按字节切，
    /// 240 落在字符中间就 panic）。现在长度只在 `one_line` 里按 chars 收，纯中文也必须安全。
    #[test]
    fn error_brief_survives_non_ascii_text() {
        for body in ["中文".repeat(200), "a".repeat(300), "中文abc".repeat(80)] {
            let brief = LlmError::Protocol(body.clone()).brief();
            assert!(!brief.is_empty(), "{body:.10}");
            assert!(brief.chars().count() <= 240, "{}", brief.chars().count());
        }
        // 混合内容也不行：首字节是 ASCII、后面全是 CJK 时 240 不再是字符边界
        let brief = LlmError::Protocol(format!("x{}", "中文".repeat(200))).brief();
        assert!(brief.chars().count() <= 240);
    }
}

#[cfg(test)]
mod wrong_json_tests {
    use super::wrong_json_message;

    fn err() -> serde_json::Error {
        serde_json::from_str::<serde_json::Value>("<!doctype html>").unwrap_err()
    }

    /// 踩过的现场：`base_url` 少 `/v1` → new-api 回 200 + HTML 首页。
    /// 报错里必须带**证据**（状态码 / content-type / body 开头）**并且**点出 `/v1`。
    #[test]
    fn html_response_points_at_the_missing_v1() {
        let msg = wrong_json_message(
            200,
            "text/html; charset=utf-8",
            b"<!doctype html>\n<html lang=\"en\">",
            &err(),
        );
        assert!(msg.contains("http 200"), "{msg}");
        assert!(msg.contains("text/html"), "{msg}");
        assert!(msg.contains("<!doctype html>"), "{msg}");
        assert!(msg.contains("/v1"), "该提示 base_url 少 /v1：{msg}");
    }

    /// 空 body 单独一句（端点/代理把内容吃掉了），别也甩给 `/v1`。
    #[test]
    fn empty_body_says_so_without_the_v1_hint() {
        let msg = wrong_json_message(200, "application/json", b"", &err());
        assert!(msg.contains("0B"), "{msg}");
        assert!(msg.contains("空的"), "{msg}");
        assert!(!msg.contains("/v1"), "{msg}");
    }

    /// 普通“像 JSON 但坏了”的响应：给证据，但不瞎猜 `/v1`。
    #[test]
    fn plain_bad_json_does_not_blame_the_base_url() {
        let msg = wrong_json_message(200, "application/json", b"{\"choices\": [", &err());
        assert!(msg.contains("{\"choices\""), "{msg}");
        assert!(!msg.contains("/v1"), "{msg}");
    }
}
