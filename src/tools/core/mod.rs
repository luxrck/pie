//! 工具层：核心工具（read / edit / writ / bash）+ 统一的「Headers\n\nBody」输出格式、
//! 执行上下文（[`Ctx`]）与注册表（[`Registry`]）。
//!
//! 四个工具各自住在子模块里（[`read`] / [`edit`] / [`writ`] / [`bash`]），跨工具共用的
//! 文本处理与 read 快照在 [`text`]。本文件只留“大家都得用”的那些：类型、`Ctx`、`Registry`、
//! `tools_from_spec`。
//!
//! 行为契约：
//!   - 返回文本统一为 `Headers\n\nBody`（headers 一行一个 `[...]`；body 为空则省略空行）；
//!   - 私有参数（下划线开头）不进 schema，由配置按工具名注入；
//!   - read 截断**不落盘**（内容可再生，按 offset 续读）；bash 截断**落盘**（stdout 不可再生）；
//!   - bash 必须独立进程组 + killpg（否则取消/超时会被孙进程持有的管道卡住）。

pub mod bash;
pub mod edit;
pub mod read;
pub mod text;
pub mod writ;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use self::{bash::Bash, edit::Edit, read::Read, writ::Writ};
use crate::state::SessionState;
use crate::tools::hub::Board;

/// 输出上限：工具的私有参数 `_max_lines` / `_max_bytes` 的形状。
///
/// 包一层是因为 `bash` / `exec` 都成对持有它，而 `fit(full, a, b)` 里两个
/// `Option<i64>` 传反了编译器不会报错。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize)]
pub struct Limits {
    #[serde(default)]
    pub lines: Option<i64>,
    #[serde(default)]
    pub bytes: Option<i64>,
}

/// 动态工具（bin / wasm）正文的**兜底上限**：超了就落盘、正文只留头段。
///
/// 为什么要兜底：动态工具不会被注入 `_max_lines`（那是内置 `bash` 的私有参数），
/// 没这个默认它们就永远不落盘 —— 一个打印 10 MB 的工具会把上下文直接冲爆。
/// 工具想自己决定就在出参里写 `limits`（`{"lines": 0}` = 全文落盘、正文空）。
///
/// 数值取「比一次正常工具输出大得多、但小于预算量级」：2000 行 / 128 KB。
pub(crate) const DYNAMIC_LIMITS: Limits = Limits {
    lines: Some(2000),
    bytes: Some(128 * 1024),
};

/// 一次工具调用的**缺省超时**（秒）：参数 `timeout_seconds` 没人给（模型没说、配置也没配）、
/// 工具自己也没自报时用它。
///
/// 四个执行器（`bash` / `exec` / bin / wasm）**共用这一个数**，别再各写一份。
///
/// 为什么不再「不限时」：无 tty 的命令 / 解释器一旦卡在人身上（等输入、等密码），整个回合就永远
/// 挂着，模型既等不到结果、也没机会改写法 —— 把“卡死”变成一条带改法的失败，比硬等有用。
/// 要长跑就显式给：参数 `timeout_seconds`（模型或 `[tools.<name>] timeout_seconds`），
/// **`0` = 不限时**。
pub(crate) const DEFAULT_TIMEOUT_SECS: i64 = 120;

/// 一次工具调用真正生效的超时（`None` = 不限时）。
///
/// 只有两档：`param` = 参数 `timeout_seconds`（模型给的，**或 `[tools.<name>]` 注入的默认值** ——
/// 两者在注入那一步就合流了）、`manifest` = 工具自报的 `timeout_seconds`（bin 的 `--schema` /
/// wasm 的 `manifest`）。`0` / 负数在**两档**都是「不限时」；都没有 → [`DEFAULT_TIMEOUT_SECS`]。
pub(crate) fn effective_timeout(
    param: Option<i64>,
    manifest: Option<u64>,
) -> Option<std::time::Duration> {
    if let Some(secs) = param {
        return (secs > 0).then(|| std::time::Duration::from_secs(secs as u64));
    }
    match manifest {
        Some(secs) => (secs > 0).then(|| std::time::Duration::from_secs(secs)),
        None => Some(std::time::Duration::from_secs(DEFAULT_TIMEOUT_SECS as u64)),
    }
}

/// 给动态工具（bin / wasm）的**模型可见 schema** 加上宿主的 `timeout_seconds` 参数。
///
/// 为什么由宿主加：超时是 executor 的事，不是工具的事 —— 工具只想收到自己的 `args`。所以它
/// 出现在 `parameters` 里（模型可以看到、也可以显式指定），**调用前由宿主从 `args` 里摘掉**
/// （[`take_timeout_param`]），不进工具。`timeout_seconds` 因此是动态工具的**保留参数名**：
/// 工具自己声明同名的会被这层盖掉。
pub(crate) fn with_timeout_param(parameters: &Value) -> Value {
    let mut schema = parameters.clone();
    let Some(map) = schema.as_object_mut() else {
        return schema;
    };
    map.entry("type").or_insert(json!("object"));
    let Some(props) = map.entry("properties").or_insert(json!({})).as_object_mut() else {
        return schema;
    };
    props.insert(
        "timeout_seconds".into(),
        json!({
            "type": "integer",
            "description": format!(
                "超时秒数（可选；缺省 {DEFAULT_TIMEOUT_SECS}，0 = 不限时）"
            ),
        }),
    );
    schema
}

/// 把宿主自己的参数 `timeout_seconds` 从 `args` 里摘下来（工具看不到它）。
///
/// 认整数、认「值是整数的浮点」（模型常把 `30` 发成 `30.0`）、认纯数字字符串；其余一律当没给
/// —— **但会告警**：内置工具的 serde 遇到这种值直接回「参数解析失败」（模型看得见），动态工具
/// 这里没有 serde 兜底，静默退回 120s 比报错更难查。
pub(crate) fn take_timeout_param(args: &mut Value) -> Option<i64> {
    let value = args.as_object_mut()?.remove("timeout_seconds")?;
    let secs = match &value {
        Value::Number(n) => n.as_i64().or_else(|| {
            let f = n.as_f64()?;
            // 浮点 → 整数的 `as` 是饱和转换，所以先夹范围（`-3` = 不限时，保留负号）
            (f.fract() == 0.0 && f.abs() < i64::MAX as f64).then_some(f as i64)
        }),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    };
    if secs.is_none() {
        crate::notice::warn(format!(
            "`timeout_seconds` 不是整数秒（{value}），按缺省处理"
        ));
    }
    secs
}

/// 工具的正文：一段文本 + 「全文太长已落盘」时的指针。
///
/// `content` 永远是**正文本身**（没落盘 = 全文；落盘 = 头段预览）。
/// ⚠ **指向落盘件的行不进这里**：`saved` 键由 [`ToolOutput::to_text`] 从 `spill`
/// 生成 —— 指针只有一个来源（以前是构造点手写、拼进正文，同一件事两处表达）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolBody {
    pub content: String,
    /// 落盘全文的路径（`None` = 这次没落盘：没超限，或超限但落盘失败）
    pub spill: Option<PathBuf>,
}

impl ToolBody {
    /// 超限就落盘、正文只留头段预览；没超限就是全文。
    ///
    /// 判据是**不可再生才落盘**，所以只能由工具自己调 —— 只有它知道这次输出可不可再生
    /// （`bash` 的 stdout 进程一结束就没了；`read` 的内容原文件还在，所以它自己截断、不走这里）。
    /// 落盘失败 → 保留全文、`spill: None`（**不写假指针**去骗模型说「有文件可读」）。
    pub fn fit(ctx: &Ctx, full: &str, limits: Limits) -> ToolBody {
        let Some(head) = head_prefix(full, limits.lines, limits.bytes) else {
            return ToolBody {
                content: full.to_string(),
                spill: None,
            };
        };
        // 前缀 = 工具名（`context/<名字>-<hash>`：直接翻目录时认得出是哪个工具落的）
        let prefix = if ctx.name.is_empty() {
            "tool"
        } else {
            &ctx.name
        };
        let spill = ctx
            .storage
            .store(
                ctx.session_dir.as_deref(),
                crate::config::StoreType::Raw { prefix, body: full },
            )
            .ok();
        // 截断了却没落盘 → 必须说出来（否则模型看到的是一段没有下文的输出，还以为跑完了）。
        // 两种情况：临时会话（根本没给目录）/ 落盘失败（磁盘满…）。
        let mut content = head;
        if spill.is_none() {
            content.push_str(if ctx.session_dir.is_none() {
                "\n…（输出超过上限，已截断；临时会话不落盘，全文不保存）"
            } else {
                "\n…（输出超过上限，已截断；全文落盘失败，内容不可恢复）"
            });
        }
        ToolBody { content, spill }
    }
}

/// 工具产出的一张图（**本地可读文件**）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Attachment {
    /// **送给模型**的一张图：`Session` 走 Files API 上传（或回退内联 base64）→ 挂进那条 tool 消息。
    Image {
        /// 本地文件（`read` 给的是**用户读的源文件**路径，`Session` 再转存内容寻址副本）
        path: PathBuf,
        mime: String,
        /// 字节数：投递前与磁盘对一下，文件被换过就别送
        size: u64,
        /// 像素尺寸（写进给模型的说明文字；读不出来就是 `None`）
        dim: Option<(u64, u64)>,
    },
    /// **送给模型**的一份文档（PDF / Word / PowerPoint / 表格 / 电子书）。
    ///
    /// 与 `Image` 分开而不是共用一个结构体：文档没有 `dim`，却要把 `purpose`（服务端怎么解析）
    /// 带给 `Session` —— 两档要的字段本来就不同。
    ///
    /// ⚠ 文档**没有内联退路**：只能靠 `file_id` 引用（协议不认内联的文档），上传失败就这次不送。
    File {
        path: PathBuf,
        mime: String,
        size: u64,
        /// `text_recognition` / `rich_layout_recognition` / `user_data`
        /// （`read` 结合配置自己算；插件在头区交的文档由 [`crate::session::Session::settle_output`] 算）
        purpose: crate::llm::Purpose,
    },
}

/// 头区：`(键, JSON 值)` 的有序列表（语法见 [`crate::header`]）。
pub type Header = crate::header::Headers;

/// 工具调用的**结局**（结构化事实；[`ToolOutput::to_text`] 会把它镜像进头区的 `status` 键）。
///
/// 取消与超时是一等状态，不再靠「正文是否等于 CANCEL_TEXT」或「退出码是不是 128+n」去猜。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    #[default]
    Success,
    Failed,
    Cancelled,
    /// 超时（`secs` = 本次生效的超时秒数）。
    Timeout {
        secs: i64,
    },
}

/// 工具执行的产出：**头区**（`header! { … }` 块）+ 正文 + 产出的图 + 结局。
///
/// 序列化只有 [`ToolOutput::to_text`] 一个出口（头区 → 落盘指针 → 正文），消息层 / 事件层 /
/// 绑定都走它。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolOutput {
    /// 头区：`(键, JSON 值)` 有序列表（`lines` / `total` / `image` / `saved` …）。
    pub headers: Header,
    pub body: ToolBody,
    /// 产出的图（见 [`Attachment`]）—— 会进请求体（模型看得到）
    ///
    /// 只有**内置工具**造它（`read` / `exec` 在 Rust 侧直接给）。插件（`*.sh` / `*.py`）不碰这个
    /// 类型：它们只会输出文本，所以附件写在头区的 `attachments` 键里，由
    /// [`crate::session::Session::settle_output`] 在投递现场摘出来解析。
    pub attachments: Vec<Attachment>,
    /// 这次调用**怎么结束的**（成功 / 失败 / 取消 / 超时）。
    ///
    /// **只给界面与回放**（不进 API）；头区里的 `status` 是它的镜像，由 `to_text` 自动注入。
    pub status: Status,
}

impl ToolOutput {
    /// 只有正文（没有头区、没有落盘、没有图）—— 绝大多数工具的返回。
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            headers: Header::new(),
            body: ToolBody {
                content: text.into(),
                spill: None,
            },
            attachments: Vec::new(),
            status: Status::Success,
        }
    }

    /// 失败的结果：正文照旧给模型看，`status` 让界面标 ✗。
    pub fn failure(text: impl Into<String>) -> Self {
        Self::text(text).with_status(Status::Failed)
    }

    /// 标成失败（正文已经在手的场合，如超时）。
    pub fn failed(self) -> Self {
        self.with_status(Status::Failed)
    }

    /// 标成取消（Esc）。
    pub fn cancelled(self) -> Self {
        self.with_status(Status::Cancelled)
    }

    pub fn with_status(mut self, status: Status) -> Self {
        self.status = status;
        self
    }

    /// **唯一序列化出口**：头区 → （落盘了才有的）指针行 → 正文。
    ///
    /// `status` 镜像也在这里注入（工具不手写）：
    ///   - `Success` 不写；`Failed` 只在正文为空时写 `status: "failed"`；
    ///   - `Timeout` 写 `status: "timeout"` + `timeout_secs`；`Cancelled` 总是写。
    pub fn to_text(&self) -> String {
        let mut headers = self.headers.clone();
        if !headers.iter().any(|(key, _)| key == "status") {
            match self.status {
                Status::Success => {}
                Status::Failed if self.body.content.is_empty() => {
                    headers.insert(0, ("status".into(), json!("failed")));
                }
                Status::Failed => {}
                Status::Cancelled => {
                    headers.insert(0, ("status".into(), json!("cancelled")));
                }
                Status::Timeout { secs } => {
                    headers.insert(0, ("status".into(), json!("timeout")));
                    if !headers.iter().any(|(key, _)| key == "timeout_secs") {
                        headers.insert(1, ("timeout_secs".into(), json!(secs)));
                    }
                }
            }
        }
        if let Some(path) = &self.body.spill {
            headers.push(("saved".into(), json!(path.display().to_string())));
            if let Ok(meta) = std::fs::metadata(path) {
                headers.push(("bytes".into(), json!(meta.len())));
            }
        }
        let block = crate::header::render(&headers);
        if block.is_empty() {
            self.body.content.clone()
        } else if self.body.content.is_empty() {
            block
        } else {
            format!("{block}\n\n{}", self.body.content)
        }
    }
}

impl std::fmt::Display for ToolOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.to_text())
    }
}

// ---------------------------------------------------------------- 动态工具的出参

/// **动态工具（bin / wasm）交回来的出参**（`docs/tool-contract.md §8`）。
///
/// 两个执行器共用这一份形状（以前 bin 是 `header!` 帧、wasm 是 JSON —— 工具得复刻宿主的帧
/// 渲染，正文还可能被误当头区）：
///
/// ```json
/// { "body": "正文",                                        // 或 {"content": …, "spill": "/路径"}
///   "limits": { "lines": 0 },                              // 可选：让宿主替你落盘（同 bash 的 _max_lines）
///   "state": { … }, "attachments": [ … ],                  // 宿主消费（读走即删，模型看不到）
///   "meta": { "device": "…", "actions": 2 } }              // 自定义头区键（宿主渲染给模型看）
/// ```
///
/// 三个钱的缺口都给一次性补齐：
///   - `spill` = 工具**自己**落的全文（正文只给预览）；它优先于 `limits` —— 不要两处都落。
///   - `limits` = “按这个预算替我落”（缺省 [`DYNAMIC_LIMITS`]）；`{"lines": 0}` = 全落、正文空。
///   - `meta` = 工具自己的元数据键，宿主负责渲染；撞上宿主保留键就**只丢那一键 + 告警**
///     （以前保留键会静默吞掉工具元数据，如 `actions`）。
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Reply {
    #[serde(default)]
    body: Body,
    #[serde(default)]
    limits: Option<Limits>,
    #[serde(default)]
    state: Option<Value>,
    /// 附件：路径字符串、路径数组，或 `{"path":…, "purpose":…}` 对象 —— 三种都认，
    /// 归一（按扩展名定种类）在 `settle_output` 那一步。
    #[serde(default)]
    attachments: Option<Value>,
    #[serde(default)]
    meta: serde_json::Map<String, Value>,
}

/// 正文：一个字符串（大多数情况），或者带 `spill` 的对象。
#[derive(Debug, serde::Deserialize)]
#[serde(untagged)]
enum Body {
    Text(String),
    Parts {
        #[serde(default)]
        content: String,
        #[serde(default)]
        spill: Option<PathBuf>,
    },
}

impl Default for Body {
    fn default() -> Self {
        Body::Text(String::new())
    }
}

/// 这些头区键是**宿主的**：工具写进 `meta` 也不让（否则与 `to_text` 注入的重复 / 与宿主消费键抢）。
const RESERVED_META: [&str; 6] = [
    "state",
    "attachments",
    "saved",
    "bytes",
    "status",
    "timeout_secs",
];

impl Reply {
    /// 编成 [`ToolOutput`]：落盘、头区渲染全走既有那套（`ToolBody::fit` / `header::render`）。
    ///
    /// `extra` = 进程的 stderr（与 `bash` 同口径：**先拼进正文再算落盘**；wasm 传空串）。
    /// `status` 由调用方定（bin = exit code、wasm = 成功）。
    pub(crate) fn into_output(self, ctx: &Ctx, status: Status, extra: &str) -> ToolOutput {
        let (mut content, spill) = match self.body {
            Body::Text(text) => (text, None),
            Body::Parts { content, spill } => (content, spill),
        };
        content.push_str(extra);
        let body = match spill {
            // 工具自己落的：认它的（不再截断、不再落第二份）
            Some(path) => ToolBody {
                content,
                spill: Some(path),
            },
            None => ToolBody::fit(ctx, &content, self.limits.unwrap_or(DYNAMIC_LIMITS)),
        };

        let mut headers = Header::new();
        for (key, value) in self.meta {
            if RESERVED_META.contains(&key.as_str()) {
                crate::notice::warn(format!(
                    "{}: meta 里的 `{key}` 是宿主保留键，已忽略",
                    if ctx.name.is_empty() {
                        "tool"
                    } else {
                        &ctx.name
                    }
                ));
                continue;
            }
            headers.push((key, value));
        }
        // `state` / `attachments` 依旧摆进头区：消费它们的两处（`aturn` / `settle_output`）
        // 走 `header::take`，于是一条路都不改（而且模型看不到它们）。
        if let Some(state) = self.state {
            headers.push(("state".to_string(), state));
        }
        match self.attachments {
            // 空数组等于没给（免得留一个空键）
            Some(Value::Array(items)) if items.is_empty() => {}
            Some(attachments) => headers.push(("attachments".to_string(), attachments)),
            None => {}
        }

        ToolOutput {
            headers,
            body,
            attachments: Vec::new(),
            status,
        }
    }
}

pub type ToolResult = Result<ToolOutput, ToolError>;

/// 工具失败：回给模型看的一句话（不是 panic）。
#[derive(Debug)]
pub struct ToolError(pub String);

impl std::fmt::Display for ToolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ToolError {}

pub(crate) fn err<T>(msg: impl Into<String>) -> Result<T, ToolError> {
    Err(ToolError(msg.into()))
}

/// 工具分发返回的 future：装箱，好让注册表按名字动态分发。
///
/// 没有借用参数（参数是 `Value`、`self` 按值传）→ 是 `'static`，生命周期一下子简单了。
pub type BoxFuture<T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send>>;

//
// ---------------------------------------------------------------- 工具上下文

///
/// 能力用 `Option` 表达，**不是权限**：比如将来的 `ui` 字段为 `None` 只因为 `-p` 一次性模式没有 TUI。
/// 缺能力时门面方法返回 `Unavailable` 错误，别 panic（panic 会带崩 guest 调用）。
///
/// 按值传（内部都是 `Arc`，`Clone` 便宜）：这样工具 future 仍是 `'static`，注册表里的函数指针不用改生命周期。
#[derive(Clone)]
pub struct Ctx {
    pub cancel: Option<crate::cancel::Cancel>,
    /// 数据目录（bash 全文落盘要用；默认从 `PIE_HOME` 解析）。
    pub storage: crate::config::Storage,
    /// 本会话的**生效配置**（`Arc` 省克隆）：`task spawn` 要把它交给子 agent（继承），
    /// 子 agent 的 frontmatter 再在上面做覆盖。`None` = 没有会话语境（单测）。
    pub config: Option<Arc<crate::config::Config>>,
    /// 本会话的**会话文件**路径（活的 `session.jsonl`，每事件落盘）；临时会话 / 还没写过消息 → `None`。
    /// `exec` 把它交给解释器（`PIE_TRANSCRIPT`），于是 `history()` 能把历史当数据查。
    pub transcript: Option<PathBuf>,
    /// 会话级工具状态槽（有状态的工具用它存长活对象；调用方每轮把它 clone 进 ctx）。
    pub state: Arc<SessionState>,
    /// **这次调用的工具名**（注册名）——落盘文件名前缀（`context/<名字>-<hash>`）取它。
    /// 分发时由 `Session` 填（[`Ctx::named`]）；空串兜底成 `"tool"`。
    pub name: String,
    /// **会话目录**（`<root>/sessions/<id>/`）：工具输出落盘进它下面的 `context/`。
    /// 分发时由 `Session` 填（[`Ctx::in_session`]）。
    ///
    /// `None` = 没有会话语境（单测里 `Ctx::default()`），[`ToolBody::fit`] 就落临时目录
    /// —— 不落盘等于把不可再生的输出**丢掉**，比落到一个没人清理的临时目录更糟。
    pub session_dir: Option<PathBuf>,
    /// 会话的**只读投影**：工具 / 扩展读事实，**不持有 `Session`**。
    ///
    /// 为什么不直接给 `&Session`：跨 wasm 边界只能传值或 `resource` 句柄；in-tree 里 `Session`
    /// 在 `aturn` 期间被 `&mut` 独占借走，也借不出去（见 `docs/wasm-extension.md §3.3`）。
    /// 分发时由 `Session` 填（[`Ctx::with_session`]）；单测里是空的。
    pub session: SessionView,
    /// 扩展「改会话」的动作入口（立即档 / 排队档，见 [`crate::action`]）。
    ///
    /// 内置工具不填（`None`）；扩展调用与会话分发时填（[`Ctx::with_actions`]）。
    pub actions: Option<crate::action::Actions>,
    /// 「调别的工具」的句柄（wasm 扩展的 `host.call-tool` 走它）。
    ///
    /// 每个回合建一份（`Arc`），因为 `Registry` 的克隆要复制工具表；单次调用里各处 clone
    /// 只是 `Arc` 克隆。`None` = 这次调用没有嵌套能力（单测 / 没有会话注册表）。
    pub tools: Option<Arc<ToolInvoker>>,
    /// **嵌套深度**：0 = 模型直接发起的那次调用，`call-tool` 每嵌一层 +1。
    ///
    /// 用来拒绝「工具调自己」的无限递归（`MAX_TOOL_DEPTH`）—— 这是唯一的重入防线：
    /// guest 之间不会共享实例（每次调用一个新 `Store`），所以不存在「重入同一个 store」的问题。
    pub depth: u8,
    /// wasm 的 **epoch 记账**（内置工具用不到，`docs/wasm-extension.md §5.1.2`）。
    pub epoch: Arc<EpochControl>,
}

/// 「这段等待不算超时」的记账（唯一读者是 wasm 的 epoch deadline 回调）。
///
/// 为什么需要它：epoch 心跳（10ms 一格）**不管 wasm 在不在跑都在加**，而 `ask` 会让 guest
/// 停在 host 调用里等用户 —— 用户想几分钟是正常的事。不豁免的话，他一答完 wasm 恢复执行，
/// 第一个 epoch 检查就撞上已经过期的 deadline，那次工作白做。
///
/// 三个字段合起来解决「等完之后怎么续上」这个坑：
/// - 等待期间 wasm 没在跑 → 回调**不会**被调用 → 光靠 `awaiting` 救不了已过期的 deadline；
/// - 所以等完还要把 `rearm` 立起来，让**下一次**检查给一整份新预算（而不是立刻 trap）。
#[derive(Default)]
pub struct EpochControl {
    /// guest 现在正卡在 `ask` 里等用户。
    pub awaiting: std::sync::atomic::AtomicBool,
    /// 刚等完：下一次 deadline 检查该给一份**完整**预算。
    pub rearm: std::sync::atomic::AtomicBool,
    /// 这份预算是多少格（`arm()` 写，回调读）。
    pub budget: std::sync::atomic::AtomicU64,
}

/// 会话的**只读投影**（[`Ctx::session`]）。
///
/// 字段名与 `Session` 的公开投影一致 —— 扩展作者看到的应该就是「在 Session 上做事」的形状，
/// 只是它能跨 wasm 边界（值，不是引用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionView {
    /// 会话 id = 会话目录名（`config::name_of`）。
    pub id: String,
    /// 会话目录（临时会话也有）。
    pub path: PathBuf,
    /// 工具真正的工作目录：`config.cwd`（`Pie::open(dir)` / `attach(dir)` 设的）> 进程 cwd。
    pub cwd: PathBuf,
    /// 当前模型 id。
    pub model: String,
    /// 当前思考档位（`off` / `low` / …）。
    pub effort: String,
    /// 用户消息条数。
    pub turn_count: usize,
    /// 标题 = 首个用户输入的首行；还没有就是空串。
    pub title: String,
}

impl Default for SessionView {
    /// 没有会话语境（单测的 `Ctx::default()`）时 `cwd` 退回**进程 cwd** —— 与加这个字段之前
    /// 的行为一致，测试里的相对路径照旧能解析。
    fn default() -> Self {
        Self {
            id: String::new(),
            path: PathBuf::new(),
            cwd: std::env::current_dir().unwrap_or_default(),
            model: String::new(),
            effort: String::new(),
            turn_count: 0,
            title: String::new(),
        }
    }
}

/// **嵌套调用**的句柄（`Ctx.tools`）：给 wasm 扩展的 `host.call-tool` 用。
///
/// 它只持有**一份 `Registry` 克隆**（每回合建一次、包在 `Arc` 里），真正的重入防线在
/// [`Ctx::depth`]：`call-tool` 每嵌一层 +1，到 [`MAX_TOOL_DEPTH`] 就拒。
///
/// 为什么需要它：没有这道防线，一个 `@tool` 里写 `call-tool("自己", …)` 就是无限递归
/// （每次都是新实例，宿主这边看不出「重入」，只看得到越来越深的调用）。
#[derive(Clone)]
pub struct ToolInvoker {
    registry: Registry,
}

impl ToolInvoker {
    pub fn new(registry: Registry) -> Self {
        Self { registry }
    }

    /// 调一个工具（工具名 / 参数 / 当前的 `Ctx`）。
    ///
    /// 返回**工具输出原文**（`to_text()`）—— 嵌套调用的结果就是给 guest 看的一段文本，
    /// 与模型看到的那份一致（头区 + 正文）。失败一律 `Err(文本)`，不 panic。
    pub async fn call(&self, name: &str, args: Value, ctx: &Ctx) -> Result<String, String> {
        if ctx.depth >= MAX_TOOL_DEPTH {
            return Err(format!(
                "嵌套调用太深（{} 层）：`call-tool` 拒绝继续 —— 是不是有工具在递归调自己？",
                MAX_TOOL_DEPTH
            ));
        }
        if name == ctx.name {
            return Err(format!(
                "`{name}` 就是当前工具自己：`call-tool` 不许直接自调用（会无限递归）"
            ));
        }
        let child = ctx.clone().nested();
        // `Err` 也文本化：嵌套调用的失败对 guest 来说就是「一段文本」，
        // 它自己能决定是把这个错误塞进 body 还是直接抛。
        Ok(match self.registry.dispatch(name, &args, child).await {
            Ok(out) => out.to_text(),
            Err(e) => format!("[工具错误] {e}"),
        })
    }
}

/// `call-tool` 的最大嵌套深度（含第一层）。
pub const MAX_TOOL_DEPTH: u8 = 4;

impl Default for Ctx {
    fn default() -> Self {
        Self {
            cancel: None,
            storage: crate::config::Storage::default(),
            config: None,
            transcript: None,
            state: Arc::new(SessionState::default()),
            name: String::new(),
            session_dir: Some(std::env::temp_dir().join("pie-toolctx")),
            session: SessionView::default(),
            actions: None,
            tools: None,
            depth: 0,
            epoch: Arc::new(EpochControl::default()),
        }
    }
}

/// 相对路径按**会话 cwd**（`ctx.session.cwd`）解析；绝对路径原样。
///
/// 一个口子：`read` / `writ` / `edit` / `bash` 都走它 —— 这样 `Pie::open(dir)` 设的工具目录
/// 才会真的生效（各工具自己 `Path::new(&path)` 等于永远按进程 cwd 解析）。
pub(crate) fn resolve_path(ctx: &Ctx, path: &str) -> std::path::PathBuf {
    let p = std::path::Path::new(path);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        ctx.session.cwd.join(p)
    }
}

impl Ctx {
    pub fn with_cancel(
        cancel: crate::cancel::Cancel,
        storage: crate::config::Storage,
        state: Arc<SessionState>,
    ) -> Self {
        Self {
            cancel: Some(cancel),
            storage,
            config: None,
            transcript: None,
            state,
            name: String::new(),
            session_dir: None,
            session: SessionView::default(),
            actions: None,
            tools: None,
            depth: 0,
            epoch: Arc::new(EpochControl::default()),
        }
    }

    /// 带上**生效配置**（`Session` 分发时调）：子 agent 靠它继承父的配置。
    pub fn with_config(mut self, config: crate::config::Config) -> Self {
        self.config = Some(Arc::new(config));
        self
    }

    /// 带上会话投影（`Session` 分发时调）。
    pub fn with_session(mut self, view: SessionView) -> Self {
        self.session = view;
        self
    }

    /// 带上动作入口（扩展 / 分发时调）。
    pub fn with_actions(mut self, actions: crate::action::Actions) -> Self {
        self.actions = Some(actions);
        self
    }

    /// 带上「调别的工具」的句柄（`Session` 每回合建一份）。
    pub fn with_tools(mut self, tools: Arc<ToolInvoker>) -> Self {
        self.tools = Some(tools);
        self
    }

    /// 嵌套一层（`call-tool` 用）：深度 +1，其它照旧。
    pub fn nested(mut self) -> Self {
        self.depth = self.depth.saturating_add(1);
        self
    }

    /// 带上会话目录（`Session` 分发时调）：`Raw` 落盘进 `<dir>/context/`。
    pub fn in_session(mut self, dir: &Path) -> Self {
        self.session_dir = Some(dir.to_path_buf());
        self
    }

    /// 同上，但目录可能是 `None`（**临时会话**）：那时工具输出超限只能截断，不落盘。
    pub fn in_session_opt(mut self, dir: Option<&Path>) -> Self {
        self.session_dir = dir.map(Path::to_path_buf);
        self
    }

    /// 带上工具名（注册名）——`Session` 分发时调，[`ToolBody::fit`] 拿它当落盘前缀。
    pub fn named(mut self, name: &str) -> Self {
        self.name = name.to_string();
        self
    }

    /// 带上转录快照路径（`exec` 的 `history()` 读它）。
    /// 本会话的**会话文件**（= 转录；`exec` 把它当 `PIE_TRANSCRIPT`）。`None` = 没有（临时会话）。
    pub fn with_transcript(mut self, path: Option<PathBuf>) -> Self {
        self.transcript = path;
        self
    }
}

/// **一个工具 = 一个结构体**：字段就是参数，doc 注释就是参数描述，`required` 由
/// 「非 `Option` 即必填」推导——这些全由 `#[derive(Deserialize, JsonSchema)]` 包办。
///
/// 返回 `impl Future + Send` 而不是写成 `async fn`：trait 里的 `async fn` **表达不出 `Send`**，
/// 而注册表要把工具 future 装箱成 `dyn Future + Send`（TUI 要 spawn 整个回合）。
/// **impl 里仍然可以写 `async fn`**，`Send` 只在 trait 里声明一次。
pub trait Tool: serde::de::DeserializeOwned + schemars::JsonSchema + Send + Sync + 'static {
    fn call(self, ctx: Ctx) -> impl std::future::Future<Output = ToolResult> + Send;
}

/// 泛型适配函数：每个工具实例化一份，取函数指针即完成类型擦除（**不经过 `dyn Tool`**）。
fn erased<T: Tool>(args: Value, ctx: Ctx) -> BoxFuture<ToolResult> {
    Box::pin(async move {
        let args: T =
            serde_json::from_value(args).map_err(|e| ToolError(format!("参数解析失败: {e}")))?;
        args.call(ctx).await
    })
}

/// schemars 的 schema → 精简后的 schema，返回 `(工具描述, parameters)`。
///
/// 要归一化的都是**实测出来的**差异：
///   - `$schema` / `title` 删掉（描述本来就在根上，待会儿提到 `function.description` 去）；
///   - `Option<T>` 不要 `["integer","null"]`（schemars 1.x 没那个开关了 → 在 `strip_schema_noise` 里摘）；
///   - `format: "int64"` 这类装饰字段删掉；
///   - 嵌套类型必须内联（`inline_subschemas = true`），否则出 `$ref` + `definitions`。
fn schema_of<T: schemars::JsonSchema>() -> (String, Value) {
    let mut settings = schemars::generate::SchemaSettings::draft07();
    settings.meta_schema = None;
    settings.inline_subschemas = true;
    let mut schema = schemars::generate::SchemaGenerator::new(settings)
        .root_schema_for::<T>()
        .to_value();
    strip_schema_noise(&mut schema);
    let description = schema
        .get("description")
        .and_then(|d| d.as_str())
        .unwrap_or_default()
        .to_string();
    if let Some(obj) = schema.as_object_mut() {
        obj.remove("description");
        obj.remove("title");
    }
    (description, schema)
}

/// 递归剔掉 schemars 挂上去的多余装饰字段：
///   - `format`（`int64` / `uint` …）；
///   - `minimum`：无符号整数会被自动加上 `minimum: 0`；而 `read` 的 `offset`
///     实际从 1 起（0 会被工具回错），写 0 反而误导；
///   - `type` 里的 `null`：schemars 1.x 把 `Option<T>` 一律写成 `["integer","null"]`
///     （0.8 有 `option_add_null_type` 开关可以关掉）→ 这里手动删掉，单元素数组再塌回标量。
///     可选性本来就由 `required` 表达（`Option` 不进 `required`），所以删了不丢信息。
fn strip_schema_noise(value: &mut Value) {
    match value {
        Value::Object(map) => {
            map.remove("format");
            map.remove("minimum");
            if let Some(Value::Array(types)) = map.get_mut("type") {
                types.retain(|t| t.as_str() != Some("null"));
                if types.len() == 1 {
                    let only = types[0].clone();
                    map.insert("type".to_string(), only);
                } else if types.is_empty() {
                    map.remove("type");
                }
            }
            map.values_mut().for_each(strip_schema_noise);
        }
        Value::Array(items) => items.iter_mut().for_each(strip_schema_noise),
        _ => {}
    }
}

// ---------------------------------------------------------------- 跨工具共用
//
// 模块级只留这一件小事（四个工具都以它收尾）。其余辅助逻辑（图片嗅探 / 字节预算 / 头部截断 /
// 全文落盘 / 命令构造 / edit 诊断）一律并进对应工具的 `call`。

/// 超限只保留**开头**连续段（未超限 → `None`）。
///
/// 取头部而不是尾部：`cat 大文件` / 一大段 `print`，开头才是你要看的那部分；被截掉的尾巴由
/// 头区的 `saved` 键给出。只由 [`ToolBody::fit`] 调（不可再生的输出才走那条）。
///
/// 两个预算各自独立、都从开头算；`0` 一律是「正文空」（与「全文落盘、正文不给」同义）。
/// 字节预算**对第一行也生效**：一行都装不下时就在这一行里切（退到字符边界）—— 单行超长
/// （一次性 dump / base64 / `tr -d '\n'`）不能因为「至少留一行」就整行放过去，否则几百 KB 的
/// 一条长行照样塞进**一条** tool 消息，之后每个请求重发它 → 网关 413，兜底等于没兜。
pub(crate) fn head_prefix(
    out: &str,
    max_lines: Option<i64>,
    max_bytes: Option<i64>,
) -> Option<String> {
    if max_lines.is_none() && max_bytes.is_none() {
        return None;
    }
    let max_lines = max_lines.map_or(usize::MAX, |m| m.max(0) as usize);
    let max_bytes = max_bytes.map_or(usize::MAX, |m| m.max(0) as usize);
    let mut head = String::new();
    let mut lines = 0usize; // 已进 head 的行数（行内切开的也算一行）
    for line in out.split_inclusive('\n') {
        if lines >= max_lines {
            break;
        }
        // 字节按实际长度算：这些行**已含** `\n`（`read` 那边行不含换行，所以它自己算 len+1）
        if head.len() + line.len() <= max_bytes {
            head.push_str(line);
            lines += 1;
            continue;
        }
        // 这一行装不下：只有**一行都还没放进去**时才在行内切（第一行就比预算长的那种），
        // 否则宁可少留一行 —— 把半行接在完整行后面，模型会当成一段完整输出读。
        if lines == 0 {
            let mut end = max_bytes.min(line.len());
            while end > 0 && !line.is_char_boundary(end) {
                end -= 1; // 退到字符边界：中文 / emoji 按字节切出来的是非法 UTF-8
            }
            head.push_str(&line[..end]);
        }
        break;
    }
    (head.len() < out.len()).then_some(head)
}

// ---------------------------------------------------------------- 注册表

/// 动态注册的调用体：内置工具包的是 `erased::<T>`（fn 指针），**插件工具**（Python / shell）包的是
/// 一段回调（绑定侧往 Python 里再叫一次）。两条路共用同一条分发链。
pub type CallFn = std::sync::Arc<dyn Fn(Value, Ctx) -> BoxFuture<ToolResult> + Send + Sync>;

/// 注册表里的一条：名字 + 描述 + schema + 「JSON → 调用」的调用体（类型擦除的产物）。
///
/// `Clone` 是给嵌入方用的（Python 绑定要能拿一份副本建会话，见 `bindings/pie-py`）；
/// `Debug` 手写（`Box<dyn Fn>` 不是 `Debug`，打印成 `<call>` 就够）。
#[derive(Clone)]
pub struct ToolDef {
    /// 工具名（`String`：插件工具的名字是运行时给的，不是 `&'static str`）。
    pub name: String,
    pub description: String,
    pub parameters: Value,
    pub call: CallFn,
}

impl std::fmt::Debug for ToolDef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolDef")
            .field("name", &self.name)
            .field("description", &self.description)
            .field("parameters", &self.parameters)
            .field("call", &"<call>")
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct Registry {
    /// 注册表里的工具（内置 + 动态注册 + 扩展贡献）。
    ///
    /// 名字叫 `tools` 而不是 `plugins`：这里的每一条都是**一个工具**，不再意味着一个插件。
    /// 「归属」（哪个插件/脚本注册的）仍住 `owners`，那层留着 —— 它还有「只声明归属、工具没注册」
    /// 的用法（`hooks` 无工具插件、`Session` 的落盘分组），折进 `ToolDef` 要等扩展实例模型。
    tools: Vec<ToolDef>,
    defaults: HashMap<String, toml::Table>,
    /// 工具 → **归属**（哪个插件/脚本注册的）。写日志时按它分组：一个脚本注册多个工具 → 一份状态。
    /// 没有归属的内置工具不在表里（写日志时回落成工具自己的名字）。
    ///
    /// ⚠ 它**不是** `ToolDef` 的字段：合理用法包括「只声明归属、工具根本没注册」（纯钩子插件的
    /// `hooks` 状态、`Session` 的落盘分组）。wasm 扩展的归属会挂到实例上，那时这张表才会消失。
    owners: HashMap<String, String>,
}

impl Registry {
    /// 空注册表，用 `.with_tool::<T>("名字")` 往里加。
    pub fn empty(defaults: HashMap<String, toml::Table>) -> Self {
        Self {
            tools: Vec::new(),
            defaults,
            owners: HashMap::new(),
        }
    }

    /// 换一套工具、但**保留归属表**。
    ///
    /// `--tools <spec>` 会重建工具集（`tools_from_spec`）—— 那边必须走这个方法，不能用
    /// `Registry::empty`：归属表（工具 → 写日志时的分组）得跟着走，否则 `--tools` 之后
    /// 同属一个 owner 的工具状态会被拆成几份。
    pub fn rebuild_with(&self, defaults: HashMap<String, toml::Table>) -> Registry {
        let mut reg = Registry::empty(defaults);
        reg.owners = self.owners.clone();
        reg
    }

    /// **注册一个工具**：`.with_tool::<Read>("read")`。
    ///
    /// 传的是**类型**而不是值——因为「结构体即参数」，带字段的结构体在 Rust 里根本不是
    /// 一个值表达式（`Read` 这三个字写不出来）。名字得手动给。
    pub fn with_tool<T: Tool>(mut self, name: &str) -> Self {
        assert!(
            !self.tools.iter().any(|p| p.name == name),
            "工具已存在: {name}"
        );
        let (description, parameters) = schema_of::<T>();
        self.tools.push(ToolDef {
            name: name.to_string(),
            description,
            parameters,
            call: std::sync::Arc::new(erased::<T>),
        });
        self
    }
    /// **动态注册**（Python / shell 插件走这条）：名字 / 描述 / schema 都是运行时给的，
    /// 调用体由调用方提供（绑定里就是「往 Python 里叫一次」那段）。
    ///
    /// 与 `with_tool` 同规矩：重名直接 panic（注册期编程错误，不是运行期数据问题）。
    pub fn with_dynamic(
        mut self,
        name: &str,
        description: &str,
        parameters: Value,
        call: CallFn,
    ) -> Self {
        assert!(
            !self.tools.iter().any(|p| p.name == name),
            "工具已存在: {name}"
        );
        self.tools.push(ToolDef {
            name: name.to_string(),
            description: description.to_string(),
            parameters,
            call,
        });
        self
    }

    /// 给一个工具标**归属**（插件/脚本名）：写日志时同属一个 owner 的工具共用一份状态。
    ///
    /// 只影响落盘分组；**运行时**仍按工具名存取（协议不变）。
    pub fn with_owner(mut self, name: &str, owner: &str) -> Self {
        self.owners.insert(name.to_string(), owner.to_string());
        self
    }

    /// 工具 → owner 的映射（`Session` 写日志时用；没标的查不到 → 回落工具名）。
    pub fn owners(&self) -> &HashMap<String, String> {
        &self.owners
    }

    /// **默认**内置工具：`read` / `edit` / `writ` / `bash`。
    ///
    /// `exec`（持久 Python 解释器）**不在这儿**（默认集尽量小：它是长活解释器，不用的人不该在 schema 里
    /// 付这份预算）。要它得**显式点名**：`--tools read,edit,writ,bash,exec` / `p.tools("exec")`。
    pub fn new(defaults: HashMap<String, toml::Table>) -> Self {
        Self::empty(defaults)
            .with_tool::<Read>("read")
            .with_tool::<Edit>("edit")
            .with_tool::<Writ>("writ")
            .with_tool::<Bash>("bash")
    }

    pub fn names(&self) -> Vec<&str> {
        self.tools.iter().map(|p| p.name.as_str()).collect()
    }

    /// 发给模型的 `tools` 数组（OpenAI 线上形状：`{"type": "function", "function": …}`）。
    ///
    /// 形状知识就放在这儿（工具层自己出 `definition`），
    /// llm 层只管把整个数组塞进请求体的 `tools` 键。
    pub fn tool_specs(&self) -> Vec<Value> {
        self.tools
            .iter()
            .map(|e| {
                json!({
                    "type": "function",
                    "function": {
                        "name": e.name,
                        "description": e.description,
                        "parameters": e.parameters,
                    }
                })
            })
            .collect()
    }

    /// 某个工具的 `[tools.<name>]` 配置表（没有就是空表）。
    ///
    /// bin / wasm 工具用它：整张表原样进调用载荷的 `config`（私有参数**不需要** `_` 前缀 ——
    /// stdin 的 JSON 自带命名空间，不会跟模型给的参数撞）。宿主自己也从这儿读 `timeout_seconds`
    /// （以前叫 `_timeout`），那是它唯一自己消费的键。
    pub fn tool_config(&self, name: &str) -> toml::Table {
        self.defaults.get(name).cloned().unwrap_or_default()
    }

    /// 注入**参数默认值**：配置里 `[tools.<name>]` 的键塞进 args（[`inject_arg_defaults`]：
    /// `_` 开头的私有参数一律注入、其余需在 schema 里有这个参数），显式传的参数优先。
    pub fn inject_defaults(&self, name: &str, args: &mut Value) {
        if let (Some(values), Some(def)) = (self.defaults.get(name), self.get(name)) {
            inject_arg_defaults(name, values, &def.parameters, args);
        }
    }

    /// 造一个**可调用的句柄**（[`ToolHandle`]，`Session::tool` 给扩展的入口）：
    /// 定义与私有参数默认值都从这一条注册项里填，调用方只管给 `ctx`。
    pub fn handle(&self, name: &str, ctx: Ctx) -> Option<ToolHandle> {
        let plugin = self.get(name)?;
        Some(ToolHandle {
            name: plugin.name.clone(),
            description: plugin.description.clone(),
            parameters: plugin.parameters.clone(),
            call: Arc::clone(&plugin.call),
            defaults: self.defaults.get(name).cloned().unwrap_or_default(),
            ctx: ctx.named(name),
        })
    }

    /// 按注册名取一条（`None` = 没这个工具）。
    pub fn get(&self, name: &str) -> Option<&ToolDef> {
        self.tools.iter().find(|plugin| plugin.name == name)
    }

    /// 按名字分发（解析 + 调用都在工具自己那边，注册表只管找）。
    pub async fn dispatch(&self, name: &str, args: &Value, ctx: Ctx) -> ToolResult {
        let Some(plugin) = self.tools.iter().find(|p| p.name.as_str() == name) else {
            let names: Vec<&str> = self.tools.iter().map(|p| p.name.as_str()).collect();
            return err(format!("未知工具: {name}（可用: {}）", names.join(", ")));
        };
        let mut args = args.clone();
        if let Some(values) = self.defaults.get(name) {
            inject_arg_defaults(name, values, &plugin.parameters, &mut args);
        }
        (plugin.call)(args, ctx).await
    }
}

/// 注入**参数默认值**：`[tools.<name>]` 里的键 → 模型的 `args`（已经有了的不动）。
///
/// 两档（它们是同一个机制，差别只在要不要进 schema）：
///   - `_` 开头 = **私有参数**：不进 `parameters`（模型看不见），但永远注入 —— 工具用一个
///     `#[schemars(skip)] pub _xxx` 字段接住就完事（`_max_lines` / `_allow_cmds` 都走这条）；
///   - 其余键：**只有 schema 里真有这个参数时才注入** —— 配置里写错键名不该悄悄变成模型参数。
///     动态工具看不到的键仍会随整张表进调用载荷的 `config`（那是另一条路，见 `tool_config`）。
///
/// 两个消费者：[`Registry::dispatch`]（模型发起的调用）与 [`ToolHandle::call`]（扩展里再调一次）——
/// 走同一条注入路，保证「同样的 args 得到同样的行为」。
fn inject_arg_defaults(name: &str, defaults: &toml::Table, schema: &Value, args: &mut Value) {
    let Some(map) = args.as_object_mut() else {
        return;
    };
    let props = schema.get("properties").and_then(Value::as_object);
    for (key, value) in defaults {
        let wanted = key.starts_with('_') || props.is_some_and(|p| p.contains_key(key));
        if wanted && !map.contains_key(key) {
            map.insert(key.clone(), toml_to_json(value));
        }
    }
    // 旧键告警：`_timeout` / `_timeout_seconds` 现在是**公开参数** `timeout_seconds`（`_` 开头
    // 的私有参数）。不静默吞掉：写错了会安静地退回 120s，很难看出来。
    if props.is_some_and(|p| p.contains_key("timeout_seconds"))
        && !defaults.contains_key("timeout_seconds")
        && !map.contains_key("timeout_seconds")
        && ["_timeout", "_timeout_seconds"]
            .iter()
            .any(|k| defaults.contains_key(*k))
    {
        static WARNED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
        if WARNED.set(()).is_ok() {
            crate::notice::warn(format!(
                "{name}: `[tools.{name}] _timeout` / `_timeout_seconds` 不再生效 ——\
                 超时现在是公开参数，写 `timeout_seconds = N`"
            ));
        }
    }
}

/// 一个**已注册工具的句柄**（[`Session::tool`] 给的）：拿到它就能再把原来的工具调一次
/// —— 扩展里「包装 / 增强某个工具」用的就是这条路。
///
/// 句柄自带一份 [`Ctx`]（取消信号 / 数据目录 / 会话级状态 / 转录快照都从会话取）与它那条
/// 注册项的私有参数默认值，所以 [`ToolHandle::call`] 除了参数不要别的上下文。
/// `Clone` 便宜（内部是 `Arc` 与一张小表）。
#[derive(Clone)]
pub struct ToolHandle {
    pub name: String,
    pub description: String,
    pub parameters: Value,
    call: CallFn,
    /// 该工具的私有参数默认值（`[tools.<名字>]` 里 `_` 开头的键）。
    defaults: toml::Table,
    ctx: Ctx,
}

impl ToolHandle {
    /// 调一次这个工具（与 [`Registry::dispatch`] 同一条路：参数默认值先注入，
    /// 结果照旧带截断 / 落盘 / 头区）。
    pub async fn call(&self, args: Value) -> ToolResult {
        let mut args = args;
        inject_arg_defaults(&self.name, &self.defaults, &self.parameters, &mut args);
        (self.call)(args, self.ctx.clone()).await
    }
}

impl std::fmt::Debug for ToolHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolHandle")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

/// 工具调用的一行摘要：从参数 JSON 里抠出最有信息量的那个字段（`read`/`writ`/`edit` 取
/// `path`、`bash` 取 `command`、`exec` 取 `code`）。
///
/// 只有这三个键可达 —— 内置工具的字符串参数就 `path` / `command` / `code` / `content` /
/// `edits`（`content` 是正文、`edits` 是数组，都不适合当摘要），没有哪些工具用 `file_path` /
/// `pattern` / `query` 这类键。以后加新工具再往这里补它的键。
///
/// 两个消费者：TUI 的工具行（`tui::pane`）与 chat 进度行（`Chat` 的状态区）。
/// 住 core 是因为 `tui` 模块带 feature gate，进度行不能依赖它。
pub fn tool_summary(arguments: &str) -> String {
    const KEYS: [&str; 3] = ["path", "command", "code"];
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(arguments) {
        for key in KEYS {
            if let Some(v) = value.get(key).and_then(|v| v.as_str()) {
                return one_line(v, 240);
            }
        }
    }
    one_line(arguments, 240)
}

/// 多行/带控制字符的文字 → 一行（超长截断加 `…`）。
fn one_line(text: &str, max: usize) -> String {
    let flattened: String = text
        .chars()
        .map(|c| {
            if c == '\n' || c == '\r' || c == '\t' {
                ' '
            } else {
                c
            }
        })
        .collect();
    if flattened.chars().count() > max {
        format!("{}…", flattened.chars().take(max).collect::<String>())
    } else {
        flattened
    }
}

/// 工具名得是 `[A-Za-z0-9_-]{1,64}`（OpenAI 兼容端点对 `function.name` 的硬要求）。
///
/// 住这儿是因为它属于**注册表的规矩**（所有外部来的名字都得先过这一道）。
/// `with_dynamic` 撞重名是 panic（Rust 侧的编程错误）。
pub fn valid_tool_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// 按 `--tools` 说明裁剪**已注册的工具集**（无 spec / 空串 → 原样全量）。
///
/// 解析优先级：内置工具名 > 动态工具名（bin tool / wasm 扩展贡献的）> shell 子命令。
///   - 名字 ∈ 内置（read/edit/writ/bash/exec）→ 启用该工具；
///   - 名字 ∈ `registry` 里动态注册的工具 → 启用它；
///   - 其他名字 → 收集成 shell 允许的子命令白名单，并隐式启用**受限 shell**；
///   - 未显式列 shell 且没有任何非内置名 → shell 工具禁用。
///
/// 示例：`"read"` → 仅 read；`"read,bash"` → read + 不限子命令的 bash；
/// `"read,ls,grep"` → read + 只允许 ls/grep 的受限 bash（当 `ls`/`grep` 不是已注册的
/// 动态工具时）；`"ls,grep"` → 仅受限 bash。
///
/// **空与不给是两回事**（2026-11-29 改，之前 `""` 也走全量，反直觉）：
///
/// - `None`（CLI 不带 `--tools`）→ 原样返回 = **全量**；
/// - `Some("")`（显式空串）→ **一个工具都没有**（`Registry::empty`）；
/// - `Some("core")` → 显式全量（核心 + 已加载的动态工具）—— 简称，避免把四个名字抄一遍。
///   注意「全量」= [`Registry::new`] 默认集（`read`/`edit`/`writ`/`bash`，**不含 `exec`**）
///   + 动态工具；想要 `exec` 得在名单里点名，如 `"core"` 换成 `"read,edit,writ,bash,exec"`。
///   （旧名 `"builtin"` 仍认，但会一条 `warn` 并等同 `core`。）
///
/// **`hub` 一组（`board` / `task`）默认不装**（不是每个会话都要协作能力）：
/// `"hub"` 一次装三个；也可以逐个点名（`"core,board,task"`）—— 未点名的不会出现。
/// 两个组名可以混写：`"core,hub"` = 全部（核心 + 协作 + 动态工具）。
///
/// 传进来的 `registry` 是**全量**（内置 + 动态工具）：「一个非内置名字是工具还是 shell 子命令」
/// 得先知道工具都叫什么。
/// 按名字装一个**内置**工具（`tools_from_spec` 的三条路径共用）。
fn with_builtin(reg: Registry, name: &str) -> Registry {
    match name {
        "read" => reg.with_tool::<Read>("read"),
        "edit" => reg.with_tool::<Edit>("edit"),
        "writ" => reg.with_tool::<Writ>("writ"),
        "exec" => reg.with_tool::<crate::exec::Exec>("exec"),
        _ => reg.with_tool::<Bash>("bash"),
    }
}

/// 按名字装一个 hub 工具（`tools_from_spec` 的两条路径共用：`core` 的全量路径与正常重建路径）。
fn with_extra_tool(reg: Registry, name: &str) -> Registry {
    match name {
        "board" => reg.with_tool::<Board>("board"),
        "task" => reg.with_tool::<crate::tools::hub::Task>("task"),
        // 兜底与 `board` 一样：名字对不上时按 board 装（保持“多装一个总比少装好”的老口径）
        _ => reg.with_tool::<Board>("board"),
    }
}

pub fn tools_from_spec(spec: Option<&str>, registry: Registry) -> Registry {
    const BUILTINS: [&str; 5] = ["read", "edit", "writ", "bash", "exec"];
    /// **可选组**（不进默认集）：hub 两件；`--tools "hub"` 整组装上。
    const EXTRAS: [&str; 2] = ["board", "task"];

    let Some(spec) = spec.map(str::trim) else {
        return registry;
    };
    if spec.is_empty() {
        return Registry::empty(registry.defaults.clone());
    }

    let plugins: Vec<&str> = registry
        .names()
        .into_iter()
        .filter(|n| !BUILTINS.contains(n) && !EXTRAS.contains(n))
        .collect();
    let mut enabled: Vec<&'static str> = Vec::new();
    let mut enabled_extras: Vec<&'static str> = Vec::new();
    let mut enabled_plugins: Vec<String> = Vec::new();
    let mut allow_cmds: Vec<String> = Vec::new();
    let mut all_core = false;
    let mut all_hub = false;
    for token in spec.split(',').map(str::trim) {
        if token.is_empty() {
            continue;
        }
        // `core`（旧名 `builtin`）= 核心全量。**必须按 token 处理**（不是只匹配整串），
        // 否则 `"core,board"` 里的 `core` 会被当成 shell 子命令，静默变成受限 bash。
        if token == "core" || token == "builtin" {
            if token == "builtin" {
                crate::notice::warn(
                    "[tools] `--tools \"builtin\"` 已改名为 `\"core\"`（这次仍按 core 处理；请改配置）",
                );
            }
            all_core = true;
            continue;
        }
        // `hub` = 协作两件（board / task）。与 `core` 同形的组名。
        if token == "hub" {
            all_hub = true;
            continue;
        }
        if let Some(&name) = BUILTINS.iter().find(|b| **b == token) {
            if !enabled.contains(&name) {
                enabled.push(name);
            }
        } else if let Some(&name) = EXTRAS.iter().find(|h| **h == token) {
            if !enabled_extras.contains(&name) {
                enabled_extras.push(name);
            }
        } else if plugins.contains(&token) {
            if !enabled_plugins.iter().any(|n| n == token) {
                enabled_plugins.push(token.to_string());
            }
        } else if !allow_cmds.iter().any(|c| c == token) {
            allow_cmds.push(token.to_string());
        }
    }

    // 组名：`core` = 核心全量（含动态工具）；`hub` = 协作两件（board/task）。两者可混写。
    // 与 shell 子命令白名单混写时**以白名单为准**（更严），并说明组被忽略。
    if all_core || all_hub {
        if !allow_cmds.is_empty() {
            crate::notice::warn(
                "[tools] `core`/`hub` 与 shell 子命令白名单同时给了：以白名单为准，组被忽略",
            );
        } else {
            let mut reg = if all_core {
                registry
            } else {
                Registry::empty(registry.defaults.clone())
            };
            // `hub` = 整组；否则只装逐点名的那些（`core,board`）。
            let extras: Vec<&str> = if all_hub {
                EXTRAS.to_vec()
            } else {
                enabled_extras.clone()
            };
            for name in extras {
                reg = with_extra_tool(reg, name);
            }
            // **逐点名的内置也要补上**（`core,exec`）：全量里没有 `exec`（长活解释器不进默认集），
            // 而这一支以前直接 `return registry` —— `core,repl` / `core,exec` 会被**静默丢掉**。
            for name in &enabled {
                reg = with_builtin(reg, name);
            }
            return reg;
        }
    }

    // 「五个内置全列且没有插件工具 / 白名单」→ 也走全量（等价于 `core`）。
    // ⚠ 但全量（`registry`）默认**不含 `exec`**：列了 exec 就不能短路，得走下面重建把它装回去。
    if allow_cmds.is_empty()
        && enabled_plugins.is_empty()
        && enabled_extras.is_empty()
        && enabled.len() == BUILTINS.len()
        && !enabled.contains(&"exec")
    {
        return registry;
    }

    let restricted = !allow_cmds.is_empty();
    let mut defaults = registry.defaults.clone();
    if restricted {
        // 白名单走「私有参数注入」这条路：Shell 里有 `_allow_cmds` 字段（→ `#[schemars(skip)]`，不进 schema）
        let mut table = defaults.remove("bash").unwrap_or_default();
        table.insert(
            "_allow_cmds".to_string(),
            toml::Value::Array(
                allow_cmds
                    .iter()
                    .cloned()
                    .map(toml::Value::String)
                    .collect(),
            ),
        );
        defaults.insert("bash".to_string(), table);
    }

    let mut reg = registry.rebuild_with(defaults);
    for name in BUILTINS {
        if !(enabled.contains(&name) || (name == "bash" && restricted)) {
            continue;
        }
        reg = with_builtin(reg, name);
    }
    // hub 三件（默认不装）：点名才加，位置在内置之后、动态工具之前。
    for name in &enabled_extras {
        reg = with_extra_tool(reg, name);
    }
    // 动态注册的工具（插件 / 扩展贡献的）：从全量表里按名字搬过来（定义与调用体一起，别重造）
    for tool in &registry.tools {
        if enabled_plugins.iter().any(|n| n == &tool.name) {
            reg.tools.push(tool.clone());
        }
    }
    if restricted {
        // description 追加白名单，让模型事先知道边界、少试错
        let allow_txt = allow_cmds.join(", ");
        if let Some(tool) = reg.tools.iter_mut().find(|p| p.name == "bash") {
            tool.description
                .push_str(&format!("\n本次运行仅允许以这些命令开头: {allow_txt}"));
        }
    }
    reg
}

fn toml_to_json(v: &toml::Value) -> Value {
    match v {
        toml::Value::Integer(i) => json!(i),
        toml::Value::Float(f) => json!(f),
        toml::Value::String(s) => json!(s),
        toml::Value::Boolean(b) => json!(b),
        toml::Value::Array(items) => Value::Array(items.iter().map(toml_to_json).collect()),
        other => json!(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    // 四个核心工具搬进 `core/` 之后，单测仍住在这里（搬测试是另一件事）：
    // 这里只补「跨模块才拿得到」的那些名字（含 edit 的模块级辅助与常量）。
    use super::edit::{MAX_ALL_REPLACEMENTS, merge_compatible, unified_diff};
    use super::text::file_lock;
    use schemars::JsonSchema;

    fn tmp(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("pie-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_file(&p);
        p
    }

    /// `call-tool` 的两条防线：**不许自调用**、**嵌套深度上限**；不存在的工具文本化（不是 `Err`）。
    #[tokio::test]
    async fn tool_invoker_refuses_self_call_and_deep_nesting() {
        let invoker = ToolInvoker::new(builtin());

        let me = Ctx {
            name: "read".to_string(),
            ..Ctx::default()
        };
        let err = invoker
            .call("read", json!({"path": "/x"}), &me)
            .await
            .expect_err("自调用要被拒");
        assert!(err.contains("不许直接自调用"), "{err}");

        let deep = Ctx {
            name: "other".to_string(),
            depth: MAX_TOOL_DEPTH,
            ..Ctx::default()
        };
        let err = invoker
            .call("read", json!({"path": "/x"}), &deep)
            .await
            .expect_err("到顶了要拒");
        assert!(err.contains("嵌套调用太深"), "{err}");

        // 不存在的工具：**不是** `Err` —— 对 guest 来说它只是「一段带 [工具错误] 的文本」。
        let shallow = Ctx {
            name: "other".to_string(),
            ..Ctx::default()
        };
        let out = invoker
            .call("no_such_tool", json!({}), &shallow)
            .await
            .expect("不存在的工具也走 Ok");
        assert!(out.contains("[工具错误]"), "{out}");
    }

    fn builtin() -> Registry {
        Registry::new(HashMap::new())
    }

    /// 解析 `to_text()` 的头区（`read` / `edit` 的断言用）。
    fn headers_of(out: &ToolOutput) -> std::collections::BTreeMap<String, Value> {
        crate::header::split_header_body(&out.to_text())
            .0
            .into_iter()
            .collect()
    }

    /// **零输出失败**时自动注入的那行头（`ToolOutput::to_text` 生成）。
    const SILENT_FAIL: &str = "header! { \"status\": \"failed\" }";

    #[test]
    fn tool_names_must_match_api_rules() {
        assert!(valid_tool_name("echo"));
        assert!(valid_tool_name("word_count-2"));
        assert!(!valid_tool_name(""));
        assert!(!valid_tool_name("有中文"));
        assert!(!valid_tool_name("a.b"));
        assert!(!valid_tool_name(&"x".repeat(65)));
    }

    /// 指针行**只有一个来源**（`body.spill`）：序列化后它的出现次数恒等于 `spill.is_some()`。
    /// 守住这条是为了防哪天有人在 `body.content` 里又拼一遍指针（那就又变成两处事实）。
    #[test]
    fn spill_pointer_comes_only_from_body_spill() {
        let inline = ToolOutput::text("hi");
        assert_eq!(inline.to_text(), "hi");
        assert_eq!(inline.to_text().matches("\"saved\"").count(), 0);

        // 落盘 → 头区多出 `saved`（`/tmp/raw-x` 不存在，所以没有 `bytes`）
        let spilled = ToolOutput {
            headers: vec![("exit".into(), json!(1))],
            body: ToolBody {
                content: "head".into(),
                spill: Some(PathBuf::from("/tmp/raw-x")),
            },
            attachments: Vec::new(),
            status: Status::Success,
        };
        assert_eq!(
            spilled.to_text(),
            "header! {\n    \"exit\": 1,\n    \"saved\": \"/tmp/raw-x\"\n}\n\nhead",
        );
        assert_eq!(spilled.to_text().matches("\"saved\"").count(), 1);

        // 正文里自己写了一个「像指针」的行 → 那只是正文，不构成事实来源
        let fake = ToolOutput::text("[工具输出全文已保存: /nope]");
        assert!(fake.body.spill.is_none());
        assert_eq!(fake.to_text(), "[工具输出全文已保存: /nope]");
    }

    /// `ToolBody::fit`：没超限就是全文、不碰盘；超限落盘（文件名前缀 = `ctx.name`）
    /// 且落盘的是**全文**（不是预览）。
    #[test]
    fn fit_spills_full_text_under_tool_name_prefix() {
        let tmp = tmp("fit");
        let ctx = Ctx {
            storage: crate::config::Storage::at(tmp.join("storage")),
            ..Ctx::default()
        }
        .named("bash");
        let full: String = (1..=50).map(|i| format!("line{i}\n")).collect();

        let plain = ToolBody::fit(&ctx, &full, Limits::default());
        assert_eq!(plain.content, full, "没超限 = 全文");
        assert!(plain.spill.is_none(), "没超限不落盘");

        let cut = ToolBody::fit(
            &ctx,
            &full,
            Limits {
                lines: Some(3),
                bytes: None,
            },
        );
        assert!(
            cut.content.starts_with("line1\nline2\nline3\n"),
            "{}",
            cut.content
        );
        assert!(!cut.content.contains("line50"), "只留开头");
        let path = cut.spill.clone().expect("超限要落盘");
        assert!(
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("bash-"),
            "文件名前缀 = 工具名：{path:?}"
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            full,
            "落盘的是全文，不是预览"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// 临时会话（`ctx.session_dir == None`）：超限只能**截断**，不落盘，但必须把“全文没保存”说出来。
    #[test]
    fn fit_truncates_without_a_session_dir_and_says_so() {
        let ctx = Ctx {
            storage: crate::config::Storage::at(std::env::temp_dir()),
            session_dir: None,
            ..Ctx::default()
        }
        .named("bash");
        // 临时会话的路：`Session` 分发时 `in_session_opt(None)` 就是这个状态
        assert!(ctx.session_dir.is_none());
        let full: String = (1..=50).map(|i| format!("line{i}\n")).collect();
        let cut = ToolBody::fit(
            &ctx,
            &full,
            Limits {
                lines: Some(3),
                bytes: None,
            },
        );
        assert!(cut.spill.is_none(), "没目录就不落盘");
        assert!(!cut.content.contains("line50"), "只留开头");
        assert!(
            cut.content.contains("临时会话不落盘"),
            "截断了就要告诉模型全文不可恢复：{}",
            cut.content
        );
    }

    /// 图片识别走 **read 的公开路径**（原 `probe_image` 已并进 `Read::call`，没有可单测的内部函数了）。
    #[tokio::test]
    async fn read_recognizes_real_image_formats() {
        use image::{ImageFormat, RgbImage};
        // 用 image crate 自己编码出真图（13x7）写进文件再 read —— 过的是真实文件头
        let img = RgbImage::from_pixel(13, 7, image::Rgb([200, 30, 90]));
        let reg = builtin();
        for (format, mime) in [
            (ImageFormat::Png, "image/png"),
            (ImageFormat::Jpeg, "image/jpeg"),
            (ImageFormat::Gif, "image/gif"),
            (ImageFormat::WebP, "image/webp"),
            (ImageFormat::Bmp, "image/bmp"),
        ] {
            let mut bytes = Vec::new();
            img.write_to(&mut std::io::Cursor::new(&mut bytes), format)
                .expect("编码");
            let p = tmp(&format!("image-{format:?}"));
            std::fs::write(&p, &bytes).unwrap();
            let out = reg
                .dispatch(
                    "read",
                    &json!({"path": p.to_str().unwrap()}),
                    Ctx::default(),
                )
                .await
                .unwrap();
            // 头区是契约那套键（`docs/header-protocol.md` §3）：image / mime / size / dim
            let text = out.to_text();
            assert!(text.starts_with("header! {"), "{format:?}: {text}");
            assert!(
                text.contains(&format!("\"image\": {:?}", p.to_str().unwrap())),
                "{format:?}: {text}"
            );
            assert!(
                text.contains(&format!("\"mime\": \"{mime}\"")),
                "{format:?}: {text}"
            );
            assert!(
                text.contains(&format!("\"size\": {}", bytes.len())),
                "{format:?}: {text}"
            );
            assert!(text.contains("\"dim\": \"13x7\""), "{format:?}: {text}");
            // 正文留一句人话（没投递成功时，模型只靠它知道“图被读过”）
            assert!(text.contains("已读取图片"), "{format:?}: {text}");
            // 结构化附件（给模型那条）：与头区**同一份数据**（不用事后嗅探文本）
            let [
                Attachment::Image {
                    path: ap,
                    mime: am,
                    size: asize,
                    dim,
                },
            ] = &out.attachments[..]
            else {
                panic!(
                    "{format:?}：read 的图该是 `Attachment::Image`：{:?}",
                    out.attachments
                )
            };
            assert_eq!(ap, &p);
            assert_eq!(am, mime);
            assert_eq!(*asize, bytes.len() as u64);
            assert_eq!(*dim, Some((13, 7)));
            let _ = std::fs::remove_file(&p);
        }
    }

    /// 非图片、以及魔数认得出但**不在白名单**的格式（TIFF/ICO）仍走文本/二进制分支。
    #[tokio::test]
    async fn read_keeps_off_list_formats_as_plain_files() {
        // TIFF/ICO 的魔数 `guess_format` 认得出（这正是必须显式过白名单的原因），但不当图片
        assert!(
            image::guess_format(b"II*\0\x08\0\0\0").is_ok(),
            "guess_format 认得 TIFF"
        );
        // RIFF 但不是 WEBP（WAV/AVI）
        let mut wav = b"RIFF".to_vec();
        wav.extend_from_slice(&[0u8; 4]);
        wav.extend_from_slice(b"WAVE");

        let reg = builtin();
        // ⚠ TIFF/ICO/WAV 的魔数全在 ASCII + 控制字符范围 → UTF-8 解得出来，**仍当文本读**；
        // 这里要断言的是「不被当成图片」。真正走二进制分支的是解不出 UTF-8 的字节。
        for (name, bytes, marker) in [
            ("text", b"hello world\n".to_vec(), "header! {"),
            ("tiff", b"II*\0\x08\0\0\0".to_vec(), "header! {"),
            ("ico", b"\x00\x00\x01\x00\x01\x00".to_vec(), "header! {"),
            ("wav", wav, "header! {"),
            // 解不出 UTF-8 → 走二进制分支：头区 `bytes` + 正文说原因（不再用方括号包整条）
            (
                "binary",
                vec![0xff, 0xfe, 0x00, 0x01],
                "header! { \"bytes\":",
            ),
        ] {
            let p = tmp(&format!("plain-{name}"));
            std::fs::write(&p, &bytes).unwrap();
            let out = reg
                .dispatch(
                    "read",
                    &json!({"path": p.to_str().unwrap()}),
                    Ctx::default(),
                )
                .await
                .unwrap();
            assert!(!out.to_text().contains("\"image\""), "{name}: {out}");
            assert!(out.to_text().starts_with(marker), "{name}: {out}");
            let _ = std::fs::remove_file(&p);
        }
    }

    /// `read` 认文档：PDF / Office 走解析那两档（由 `[files] purpose` 定），表格 / 电子书走
    /// `user_data`；`off` 或模型不吃 `file` 块 → 不投递。
    ///
    /// 全是**离线**的：`read` 只产出 `Attachment::File`，上传在 `Session::settle_output` 里 ——
    /// 那里才碰网络，这里不碰。
    #[tokio::test]
    async fn read_recognizes_documents_and_picks_purpose() {
        use crate::llm::Purpose;

        let pdf = tmp("doc.pdf");
        std::fs::write(&pdf, b"%PDF-1.7\nhello").unwrap();
        let read = |purpose: &str, files_api: bool| Read {
            path: pdf.to_str().unwrap().into(),
            offset: None,
            limit: None,
            _max_lines: None,
            _max_bytes: None,
            _max_image_bytes: None,
            _files_api: Some(files_api),
            _document_purpose: Some(purpose.into()),
            _max_document_bytes: None,
            _max_data_bytes: None,
        };

        let out = read("text_recognition", true)
            .call(Ctx::default())
            .await
            .unwrap();
        let text = out.to_text();
        // 头区是文档那套键（`docs/header-protocol.md` §3）：file / mime / size / purpose
        assert!(
            text.contains(&format!("\"file\": {:?}", pdf.to_str().unwrap())),
            "{text}"
        );
        assert!(text.contains("\"mime\": \"application/pdf\""), "{text}");
        assert!(text.contains("\"purpose\": \"text_recognition\""), "{text}");
        assert!(text.contains("已读取文档"), "{text}");
        let [
            Attachment::File {
                mime,
                purpose,
                size,
                ..
            },
        ] = &out.attachments[..]
        else {
            panic!("pdf 该是 `Attachment::File`：{:?}", out.attachments);
        };
        assert_eq!(mime, "application/pdf");
        assert_eq!(*purpose, Purpose::TextRecognition);
        assert_eq!(*size, 14);

        // rich 是用户配置说的，工具照做
        let out = read("rich_layout_recognition", true)
            .call(Ctx::default())
            .await
            .unwrap();
        let [Attachment::File { purpose, .. }] = &out.attachments[..] else {
            panic!("{:?}", out.attachments);
        };
        assert_eq!(*purpose, Purpose::RichLayoutRecognition);

        // `off` / 模型不吃 `file` 块 → 不投递（正文说明），但文件信息仍在头区
        for (purpose, api) in [("off", true), ("text_recognition", false)] {
            let out = read(purpose, api).call(Ctx::default()).await.unwrap();
            let text = out.to_text();
            assert!(out.attachments.is_empty(), "{purpose}/{api}: {text}");
            assert!(text.contains("\"purpose\": \"off\""), "{text}");
            assert!(text.contains("已读取文档"), "{text}");
        }

        // 超限（服务端 100 MiB）直接报错，不投递
        let mut too_big = read("text_recognition", true);
        too_big._max_document_bytes = Some(1);
        assert!(too_big.call(Ctx::default()).await.is_err(), "超限该报错");

        // 表格（xlsx）不是"要解析"那档：走 `user_data`（服务端转 md，且上传不计费）
        let xlsx = tmp("doc.xlsx");
        std::fs::write(&xlsx, b"PK\x03\x04fake").unwrap();
        let out = Read {
            path: xlsx.to_str().unwrap().into(),
            ..read("text_recognition", true)
        }
        .call(Ctx::default())
        .await
        .unwrap();
        let [Attachment::File { purpose, .. }] = &out.attachments[..] else {
            panic!("xlsx 该是 `Attachment::File`：{:?}", out.attachments);
        };
        assert_eq!(*purpose, Purpose::UserData);

        // 纯文本不归文档那一档：照旧读全文（能 offset / limit / 被 edit）
        let md = tmp("doc.md");
        std::fs::write(&md, b"# hello\n").unwrap();
        let out = Read {
            path: md.to_str().unwrap().into(),
            ..read("text_recognition", true)
        }
        .call(Ctx::default())
        .await
        .unwrap();
        assert!(out.attachments.is_empty(), "md 不走文档投递");
        assert!(out.to_text().contains("# hello"), "{}", out.to_text());

        for p in [pdf, xlsx, md] {
            let _ = std::fs::remove_file(&p);
        }
    }

    // ---------------------------------------------------------------- 注册与分发

    /// 工具都通过注册表分发（等于把 serde 解析 + `#[schemars(skip)]` 注入 + `call` 整条链路跑一遍）。
    #[tokio::test]
    async fn read_paginates_and_reports_truncation() {
        let p = tmp("read.txt");
        std::fs::write(&p, "a\nb\nc\nd\ne\n").unwrap();
        let reg = builtin();
        let path = p.to_str().unwrap();

        let out = reg
            .dispatch("read", &json!({"path": path, "limit": 2}), Ctx::default())
            .await
            .unwrap();
        assert_eq!(headers_of(&out)["lines"], json!("1-2"), "{out}");
        assert_eq!(headers_of(&out)["total"], json!(5), "{out}");
        assert!(out.to_text().ends_with("a\nb"), "{out}");

        // limit 是模型显式分页（不算截断）；_max_lines（配置注入的私有参数）才给续读提示
        let out = reg
            .dispatch(
                "read",
                &json!({"path": path, "_max_lines": 2}),
                Ctx::default(),
            )
            .await
            .unwrap();
        assert_eq!(headers_of(&out)["next"], json!(3), "{out}");

        // 字节预算：行不含换行 → 每行 "a" 算 2 字节（+1）；5 字节装得下 2 行
        let out = reg
            .dispatch(
                "read",
                &json!({"path": path, "_max_bytes": 5}),
                Ctx::default(),
            )
            .await
            .unwrap();
        assert_eq!(headers_of(&out)["lines"], json!("1-2"), "{out}");
        assert_eq!(headers_of(&out)["next"], json!(3), "{out}");
        let _ = std::fs::remove_file(&p);
    }

    /// **CRLF 文件也能跨行 edit**：`read` 显示的是 LF（`lines()` 吃掉了 `\r`），模型照抄的
    /// `oldText` 里只有 `\n` —— 所以匹配在 LF 文本上做，写回时按**每一行自己的**行尾还原。
    #[tokio::test]
    async fn edit_matches_lf_anchors_in_a_crlf_file_and_keeps_crlf() {
        let reg = builtin();
        let p = tmp("crlf-edit.txt");
        std::fs::write(&p, "alpha\r\nbeta\r\ngamma\r\n").unwrap();

        // 跨行锚点（模型从 `read` 里抄到的就是 LF）
        let out = reg
            .dispatch(
                "edit",
                &json!({"path": p.to_str().unwrap(), "edits": [{"oldText": "alpha\nbeta", "newText": "X"}]}),
                Ctx::default(),
            )
            .await
            .unwrap();
        assert_eq!(headers_of(&out)["replaced"], json!(1), "{out}");
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            "X\r\ngamma\r\n",
            "换行母版必须还是 CRLF"
        );

        // 多行 `newText`：插进去的换行用**匹配处那一行**的行尾
        std::fs::write(&p, "a\r\nb\nc\r\n").unwrap();
        let out = reg
            .dispatch(
                "edit",
                &json!({"path": p.to_str().unwrap(), "edits": [{"oldText": "a\nb", "newText": "A\nB"}]}),
                Ctx::default(),
            )
            .await
            .unwrap();
        assert_eq!(headers_of(&out)["replaced"], json!(1), "{out}");
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            "A\r\nB\nc\r\n",
            "第一行是 CRLF（插进去的也是 CRLF），没动到的第三行保持 CRLF、第二行剩余保持 LF"
        );

        // 硬塞 `\r` 的 oldText 找不到，但要说清楚「这是 CRLF 文件」
        let out = reg
            .dispatch(
                "edit",
                &json!({"path": p.to_str().unwrap(), "edits": [{"oldText": "A\r\nB", "newText": "x"}]}),
                Ctx::default(),
            )
            .await
            .unwrap();
        assert_eq!(headers_of(&out)["applied"], json!(false), "{out}");
        assert!(out.body.content.contains("CRLF"), "{out}");
        let _ = std::fs::remove_file(&p);
    }

    /// **BOM 不能挡住第一行**：匹配前剥掉、写回时原样加回。
    #[tokio::test]
    async fn edit_keeps_the_bom_and_can_touch_the_first_line() {
        let reg = builtin();
        let p = tmp("bom-edit.txt");
        std::fs::write(&p, "\u{feff}alpha\nbeta\n").unwrap();

        let out = reg
            .dispatch(
                "edit",
                &json!({"path": p.to_str().unwrap(), "edits": [{"oldText": "alpha\nbeta", "newText": "ALPHA\nBETA"}]}),
                Ctx::default(),
            )
            .await
            .unwrap();
        assert_eq!(headers_of(&out)["replaced"], json!(1), "{out}");
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            "\u{feff}ALPHA\nBETA\n",
            "BOM 要原样保留（否则文件从 UTF-8 变成另一种编码语义）"
        );
        let _ = std::fs::remove_file(&p);
    }

    /// **流式读必须与「整份进内存」的旧算法逐字等价**：`total`、窗口正文、行内切、`\r` 处理、
    /// 空文件 / 没有收尾换行 / 单行超预算 —— 全都与基准对拍（基准就是旧实现的逻辑）。
    #[tokio::test]
    async fn read_streaming_matches_the_whole_file_algorithm() {
        /// 旧算法（`read_to_string` + `lines()` + 字节预算 + 行内切）算出来的
        /// `(total, 留下几行, 正文前半段)`。
        fn reference(
            content: &str,
            offset: Option<usize>,
            limit: Option<usize>,
            max_lines: usize,
            max_bytes: usize,
        ) -> (usize, usize, String) {
            let lines: Vec<&str> = content.lines().collect();
            let total = lines.len();
            let start = offset.unwrap_or(1) - 1;
            let mut want = total - start;
            if let Some(l) = limit {
                want = want.min(l);
            }
            let mut cap = want.min(max_lines);
            let mut cut = None;
            let mut sz = 0usize;
            let mut whole = 0usize;
            for line in lines.iter().skip(start) {
                if sz + line.len() + 1 > max_bytes {
                    break;
                }
                sz += line.len() + 1;
                whole += 1;
            }
            if whole == 0 && start < total {
                let line = lines[start];
                let mut end = max_bytes.min(line.len());
                while end > 0 && !line.is_char_boundary(end) {
                    end -= 1;
                }
                cut = Some(end);
                whole = 1;
            }
            cap = cap.min(whole);
            let picked = &lines[start..(start + cap).min(lines.len())];
            let head = match cut {
                Some(end) => picked[0][..end].to_string(),
                None => picked.join("\n"),
            };
            (total, picked.len(), head)
        }

        let cases: Vec<String> = vec![
            String::new(),
            "a".into(),
            "a\n".into(),
            "\n".into(),
            "a\n\n".into(),
            "a\n\nb".into(),
            "a\r\nb\r\n".into(),
            "a\r\nb".into(),
            "a\rb\n".into(), // 孤立 `\r`（经典 Mac 行尾）：`lines()` 不切
            "a\r".into(),    // EOF 前孤立 `\r`：`lines()` **不剥**
            "中文\n第二行\n".into(),
            "😀x\n".into(),
            "\n\n\n".into(),
            "x".repeat(300 * 1024), // 单行远超字节预算
        ];
        let reg = builtin();
        for content in cases {
            let p = tmp(&format!("stream-{}.txt", content.len()));
            std::fs::write(&p, &content).unwrap();
            let path = p.to_str().unwrap();
            let total_lines = content.lines().count();
            for (offset, limit, max_lines, max_bytes) in [
                (None, None, 2000usize, 128 * 1024usize),
                (Some(1usize), Some(1usize), 2000, 128 * 1024),
                (Some(2usize), None, 2000, 128 * 1024),
                (None, None, 3, 4), // 极小预算：逼出行内切 / 空窗口
                (None, Some(2usize), 1, 128 * 1024),
            ] {
                if let Some(o) = offset
                    && o > total_lines
                {
                    continue; // 越界的几条由工具报 `offset 无效`，不在这里对拍
                }
                let (total, picked, head) =
                    reference(&content, offset, limit, max_lines, max_bytes);
                let mut args = json!({
                    "path": path,
                    "_max_lines": max_lines,
                    "_max_bytes": max_bytes,
                });
                if let Some(o) = offset {
                    args["offset"] = json!(o);
                }
                if let Some(l) = limit {
                    args["limit"] = json!(l);
                }
                let out = reg.dispatch("read", &args, Ctx::default()).await.unwrap();
                let headers = headers_of(&out);
                assert_eq!(
                    headers["total"],
                    json!(total),
                    "total {content:?} offset={offset:?}"
                );
                assert_eq!(
                    headers["lines"],
                    json!(format!(
                        "{}-{}",
                        offset.unwrap_or(1),
                        offset.unwrap_or(1) + picked - 1
                    )),
                    "lines {content:?} offset={offset:?} limit={limit:?} lines={max_lines} bytes={max_bytes}"
                );
                assert!(
                    out.body.content.starts_with(&head),
                    "正文前半段该与旧算法一致：{content:?} offset={offset:?} lines={max_lines} bytes={max_bytes}\n got={:?}\n want={:?}",
                    out.body.content,
                    head
                );
            }
            let _ = std::fs::remove_file(&p);
        }
    }

    /// 跨块边界的多字节字符（64 KiB 缓冲把它劈成两半）不能把文件误判成二进制。
    #[tokio::test]
    async fn read_survives_a_multibyte_char_split_across_chunks() {
        let p = tmp("split-utf8.txt");
        let content = format!("{}\n中文\n", "a".repeat(64 * 1024 - 1));
        std::fs::write(&p, &content).unwrap();
        let out = builtin()
            .dispatch(
                "read",
                &json!({"path": p.to_str().unwrap()}),
                Ctx::default(),
            )
            .await
            .unwrap();
        assert_eq!(out.body.content, content.trim_end_matches('\n'), "{out}");
        let _ = std::fs::remove_file(&p);

        // 真的是二进制（非法 UTF-8）→ 与以前一样回「二进制文件」
        let bin = tmp("bin.txt");
        std::fs::write(&bin, [0xff, 0xfe, 0x00, 0x41]).unwrap();
        let out = builtin()
            .dispatch(
                "read",
                &json!({"path": bin.to_str().unwrap()}),
                Ctx::default(),
            )
            .await
            .unwrap();
        assert!(out.body.content.contains("二进制文件"), "{out}");
        let _ = std::fs::remove_file(&bin);
    }

    /// `[tools.read]` **没配**时也要有兜底（与 bash 同一类风险：一条 tool 消息把请求体撑到 413）。
    /// 默认 2000 行 / 128 KiB；撞上限零损失 —— 不落盘（内容可再生），`next` 就是续读的 offset。
    #[tokio::test]
    async fn read_has_a_default_output_budget() {
        let reg = builtin();
        let p = tmp("read-budget.txt");
        let lines: Vec<String> = (1..=2100).map(|i| format!("line{i}")).collect();
        std::fs::write(&p, lines.join("\n") + "\n").unwrap();
        let path = p.to_str().unwrap();

        // 行数：2100 行超了 2000 行的兜底 → 只给前 2000 行 + `next` 指向 2001
        let out = reg
            .dispatch("read", &json!({"path": path}), Ctx::default())
            .await
            .unwrap();
        assert_eq!(headers_of(&out)["lines"], json!("1-2000"), "{out}");
        assert_eq!(headers_of(&out)["total"], json!(2100), "{out}");
        assert_eq!(headers_of(&out)["next"], json!(2001), "{out}");
        assert!(out.body.content.ends_with("line2000"), "只给开头");
        assert!(!out.body.content.contains("line2001"), "{out}");
        assert!(out.body.spill.is_none(), "read 可再生 → 不落盘");

        // 配置里显式写的小值仍然优先（兜底只补 `None`）
        let out = reg
            .dispatch(
                "read",
                &json!({"path": path, "_max_lines": 5}),
                Ctx::default(),
            )
            .await
            .unwrap();
        assert_eq!(headers_of(&out)["lines"], json!("1-5"), "{out}");
        assert_eq!(headers_of(&out)["next"], json!(6), "{out}");

        // 小文件照旧整份读回 —— 没截断就不该给 `next`（那会让人以为还有下文）
        let small = tmp("read-budget-small.txt");
        std::fs::write(&small, "a\nb\nc\n").unwrap();
        let out = reg
            .dispatch(
                "read",
                &json!({"path": small.to_str().unwrap()}),
                Ctx::default(),
            )
            .await
            .unwrap();
        assert_eq!(out.body.content, "a\nb\nc", "{out}");
        assert!(!headers_of(&out).contains_key("next"), "{out}");
        let _ = std::fs::remove_file(&small);

        // **单行超长**：400 KB 的一行（minified js/json 那种）以前整行给出去，等于没兜底
        let long = tmp("read-budget-long.txt");
        std::fs::write(&long, "x".repeat(400 * 1024) + "\n").unwrap();
        let out = reg
            .dispatch(
                "read",
                &json!({"path": long.to_str().unwrap()}),
                Ctx::default(),
            )
            .await
            .unwrap();
        assert_eq!(headers_of(&out)["lines"], json!("1-1"), "{out}");
        assert_eq!(headers_of(&out)["total"], json!(1), "{out}");
        let body = &out.body.content;
        let head = body.split('\n').next().unwrap();
        assert_eq!(head.len(), 128 * 1024, "切到字节上限");
        assert!(
            body.contains("第 1 行共 409600 字节"),
            "半行要说出来：{body}"
        );
        assert!(body.contains("head -c"), "要给取法：{body}");
        let _ = std::fs::remove_file(&long);

        // 多字节字符：切点必须退到字符边界（不退就是非法 UTF-8 / 也害 `edit` 抄不对）
        let cjk = tmp("read-budget-cjk.txt");
        std::fs::write(&cjk, "中".repeat(50_000) + "\n").unwrap(); // 单行 150 KB
        let out = reg
            .dispatch(
                "read",
                &json!({"path": cjk.to_str().unwrap()}),
                Ctx::default(),
            )
            .await
            .unwrap();
        let head = out.body.content.split('\n').next().unwrap();
        assert!(head.len() <= 128 * 1024, "预算内：{}", head.len());
        assert_eq!(head, "中".repeat(head.len() / 3), "切在整字上");
        let _ = std::fs::remove_file(&cjk);
        let _ = std::fs::remove_file(&p);
    }

    #[tokio::test]
    async fn read_errors_are_messages_not_panics() {
        let reg = builtin();
        let e = reg
            .dispatch(
                "read",
                &json!({"path": "/definitely/not/here"}),
                Ctx::default(),
            )
            .await
            .unwrap_err();
        assert!(e.0.contains("文件不存在"), "{e}");

        // 缺必填参数：serde 的话直接回给模型
        let e = reg
            .dispatch("read", &json!({}), Ctx::default())
            .await
            .unwrap_err();
        assert!(e.0.contains("参数解析失败"), "{}", e.0);
        assert!(e.0.contains("missing field `path`"), "{}", e.0);
    }

    #[tokio::test]
    async fn edit_is_atomic_when_any_edit_fails() {
        let p = tmp("edit.txt");
        std::fs::write(&p, "alpha\nbeta\n").unwrap();
        let reg = builtin();
        let path = p.to_str().unwrap();

        // 第二条 oldText 找不到 → 整次不写入
        let out = reg
            .dispatch(
                "edit",
                &json!({"path": path, "edits": [
                    {"oldText": "alpha", "newText": "ALPHA"},
                    {"oldText": "nope", "newText": "x"}
                ]}),
                Ctx::default(),
            )
            .await
            .expect("找不到 oldText 不是工具故障：应该回 Ok(applied=false)");
        // 不是 `status: failed`，而是“这次没改”：头区两个字段说清楚，正文首行也直说
        assert_eq!(headers_of(&out)["replaced"], json!(0), "{out}");
        assert_eq!(headers_of(&out)["applied"], json!(false), "{out}");
        assert!(out.to_text().contains("没有写入任何内容"), "{out}");
        assert!(out.to_text().contains("找不到"), "{out}");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "alpha\nbeta\n");

        // 正常替换（多条、按原文一次性应用）
        let out = reg
            .dispatch(
                "edit",
                &json!({"path": path, "edits": [
                    {"oldText": "alpha", "newText": "ALPHA"},
                    {"oldText": "beta", "newText": "BETA"}
                ]}),
                Ctx::default(),
            )
            .await
            .unwrap();
        assert_eq!(headers_of(&out)["replaced"], json!(2), "{out}");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "ALPHA\nBETA\n");

        // 重叠 → **不写入**，回 `applied: false`（不是工具故障）
        let out = reg
            .dispatch(
                "edit",
                &json!({"path": path, "edits": [
                    {"oldText": "ALPHA\nBETA", "newText": "x"},
                    {"oldText": "ALPHA", "newText": "y"}
                ]}),
                Ctx::default(),
            )
            .await
            .expect("重叠冲突也是“这次没改”，不是工具故障");
        assert_eq!(headers_of(&out)["applied"], json!(false), "{out}");
        assert!(out.to_text().contains("重叠"), "{out}");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "ALPHA\nBETA\n");

        // 空 edits
        let e = reg
            .dispatch("edit", &json!({"path": path, "edits": []}), Ctx::default())
            .await
            .unwrap_err();
        assert!(e.0.contains("不能为空"), "{e}");
        let _ = std::fs::remove_file(&p);
    }

    #[tokio::test]
    async fn all_replaces_every_occurrence_and_reports_the_count() {
        let p = tmp("all.txt");
        std::fs::write(&p, "a.model(1)\nb.model(2)\nc.model(3)\nd\n").unwrap();
        let reg = builtin();
        let out = reg
            .dispatch(
                "edit",
                &json!({"path": p.to_str().unwrap(), "edits": [{"oldText": ".model(", "newText": ".with_model(", "all": true}]}),
                Ctx::default(),
            )
            .await
            .unwrap();
        // `replaced` 报的是**实际处数**（不是 edits 条数：这里 1 条 edits、3 处替换）
        assert_eq!(headers_of(&out)["replaced"], json!(3));
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            "a.with_model(1)\nb.with_model(2)\nc.with_model(3)\nd\n"
        );
    }

    /// 环视（回溯引擎）：只看「前面是 `let `」的标识符。
    #[tokio::test]
    async fn regex_supports_lookaround() {
        let p = tmp("fancy.txt");
        std::fs::write(&p, "let a = 1;\nlet b = 2;\nlet c = 3;\n").unwrap();
        let reg = builtin();
        // 「前面是 `let ` 的那个标识符」→ 只改名字，不动别的
        let out = reg
            .dispatch(
                "edit",
                &json!({"path": p.to_str().unwrap(), "edits": [
                    {"oldText": "(?<=\\blet )\\w+", "newText": "x", "regex": true, "all": true}
                ]}),
                Ctx::default(),
            )
            .await
            .unwrap();
        assert_eq!(headers_of(&out)["replaced"], json!(3), "{out}");
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            "let x = 1;\nlet x = 2;\nlet x = 3;\n"
        );
        let _ = std::fs::remove_file(&p);
    }

    /// 反向引用：`(\w+) \1` 命中重复词。
    #[tokio::test]
    async fn regex_supports_backreferences() {
        let p = tmp("fancy_ref.txt");
        std::fs::write(&p, "the the cat\nno repeat here\n").unwrap();
        let reg = builtin();
        let out = reg
            .dispatch(
                "edit",
                &json!({"path": p.to_str().unwrap(), "edits": [
                    {"oldText": "\\b(\\w+) \\1\\b", "newText": "$1", "regex": true}
                ]}),
                Ctx::default(),
            )
            .await
            .unwrap();
        assert_eq!(headers_of(&out)["replaced"], json!(1), "{out}");
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            "the cat\nno repeat here\n"
        );
        let _ = std::fs::remove_file(&p);
    }

    /// `regex: true`：捕获组展开（`$1`）、`all` 全量、`$$` 字面 `$`。
    #[tokio::test]
    async fn regex_edits_expand_capture_groups() {
        let p = tmp("re.txt");
        std::fs::write(&p, "fn foo(&self) {}\nfn bar(&self) {}\n").unwrap();
        let reg = builtin();
        let out = reg
            .dispatch(
                "edit",
                &json!({"path": p.to_str().unwrap(), "edits": [
                    {"oldText": "fn (\\w+)\\(&self\\)", "newText": "fn $1(&no_self)", "regex": true, "all": true}
                ]}),
                Ctx::default(),
            )
            .await
            .unwrap();
        assert_eq!(headers_of(&out)["replaced"], json!(2), "{out}");
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            "fn foo(&no_self) {}\nfn bar(&no_self) {}\n"
        );
        let _ = std::fs::remove_file(&p);
    }

    /// 零宽正则（`x*`）会被拒，且不写文件。
    #[tokio::test]
    async fn regex_zero_width_match_is_rejected() {
        let p = tmp("re0.txt");
        std::fs::write(&p, "abc\n").unwrap();
        let reg = builtin();
        let e = reg
            .dispatch(
                "edit",
                &json!({"path": p.to_str().unwrap(), "edits": [
                    {"oldText": "x*", "newText": "-", "regex": true, "all": true}
                ]}),
                Ctx::default(),
            )
            .await
            .unwrap_err();
        assert!(format!("{e}").contains("零宽"), "{e}");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "abc\n", "不写文件");
        let _ = std::fs::remove_file(&p);
    }

    /// 非法正则 → 逐条报错，不写文件。
    #[tokio::test]
    async fn regex_compile_error_is_reported() {
        let p = tmp("rebad.txt");
        std::fs::write(&p, "abc\n").unwrap();
        let reg = builtin();
        let e = reg
            .dispatch(
                "edit",
                &json!({"path": p.to_str().unwrap(), "edits": [
                    {"oldText": "a(b", "newText": "x", "regex": true}
                ]}),
                Ctx::default(),
            )
            .await
            .unwrap_err();
        assert!(format!("{e}").contains("不是合法正则"), "{e}");
        let _ = std::fs::remove_file(&p);
    }

    #[tokio::test]
    async fn all_with_no_match_reports_zero_and_writes_nothing() {
        let p = tmp("all_none.txt");
        std::fs::write(&p, "hello\n").unwrap();
        let reg = builtin();
        let out = reg
            .dispatch(
                "edit",
                &json!({"path": p.to_str().unwrap(), "edits": [{"oldText": "nothing-here", "newText": "x", "all": true}]}),
                Ctx::default(),
            )
            .await
            .expect("`all` 没命中也是“这次没改”");
        assert_eq!(headers_of(&out)["applied"], json!(false), "{out}");
        assert!(out.to_text().contains("找不到"), "{out}");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "hello\n");
    }

    #[tokio::test]
    async fn all_mixed_with_a_plain_edit_in_one_call() {
        let p = tmp("all_mix.txt");
        std::fs::write(&p, "x = 1\nx = 2\ny = 3\n").unwrap();
        let reg = builtin();
        let out = reg
            .dispatch(
                "edit",
                &json!({"path": p.to_str().unwrap(), "edits": [
                    {"oldText": "x = ", "newText": "X = ", "all": true},
                    {"oldText": "y = 3", "newText": "Y = 3"}
                ]}),
                Ctx::default(),
            )
            .await
            .unwrap();
        assert_eq!(headers_of(&out)["replaced"], json!(3));
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            "X = 1\nX = 2\nY = 3\n"
        );
    }

    #[tokio::test]
    async fn all_overlapping_another_edit_rejects_the_whole_call() {
        let p = tmp("all_overlap.txt");
        std::fs::write(&p, "abc abc\n").unwrap();
        let reg = builtin();
        let out = reg
            .dispatch(
                "edit",
                &json!({"path": p.to_str().unwrap(), "edits": [
                    {"oldText": "abc", "newText": "x", "all": true},
                    {"oldText": "abc abc", "newText": "y"}
                ]}),
                Ctx::default(),
            )
            .await
            .expect("重叠冲突 = 这次没改，不是工具故障");
        assert_eq!(headers_of(&out)["applied"], json!(false), "{out}");
        assert!(out.to_text().contains("重叠"), "{out}");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "abc abc\n");
    }

    #[tokio::test]
    async fn all_is_capped_so_a_wide_anchor_cannot_mangle_a_file() {
        let p = tmp("all_cap.txt");
        // 用两个字母造 501 处不重叠命中（"ab" × 501）
        let body = "ab".repeat(MAX_ALL_REPLACEMENTS + 1);
        std::fs::write(&p, &body).unwrap();
        let reg = builtin();
        let out = reg
            .dispatch(
                "edit",
                &json!({"path": p.to_str().unwrap(), "edits": [{"oldText": "ab", "newText": "AB", "all": true}]}),
                Ctx::default(),
            )
            .await
            .expect("`all` 命中太多 = 锢点太宽，这次没改");
        assert_eq!(headers_of(&out)["applied"], json!(false), "{out}");
        assert!(out.to_text().contains("上限"), "{out}");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), body);
    }

    #[tokio::test]
    async fn edit_reports_non_unique_old_text_and_writes_nothing() {
        let p = tmp("dup.txt");
        std::fs::write(&p, "x\nx\n").unwrap();
        let reg = builtin();
        let out = reg
            .dispatch(
                "edit",
                &json!({"path": p.to_str().unwrap(), "edits": [{"oldText": "x", "newText": "y"}]}),
                Ctx::default(),
            )
            .await
            .expect("命中多处 = 需要更长锢点，这次没改");
        let text = out.to_text();
        assert_eq!(headers_of(&out)["applied"], json!(false), "{out}");
        assert!(text.contains("出现 2 次"), "{text}");
        // 每一处都给行号 + 上下文（不必再 read 一遍就能判断该给哪一处加长）
        assert!(text.contains("出现在 2 处"), "{text}");
        assert!(text.contains("#1 第 1-1 行"), "{text}");
        assert!(text.contains("#2 第 2-2 行"), "{text}");
        assert!(text.contains("▸    1| x"), "{text}");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "x\nx\n", "不写文件");
        let _ = std::fs::remove_file(&p);
    }

    /// `oldText` 找不到时，会话级 read 快照要区分四种情形：没读过 / 读过且内容未变 / 读过但文件已被改 /
    /// **只读过别的行段**。它们的下一步不一样（光看 diff 会去猜缩进，而那是最没用的动作）。
    #[tokio::test]
    async fn edit_tells_you_when_your_copy_is_stale() {
        let p = tmp("stale.txt");
        std::fs::write(&p, "alpha\nbeta\n").unwrap();
        let reg = builtin();
        let ctx = Ctx::default(); // 同一个 ctx = 同一个会话状态（read 记、edit 查）
        let path = p.to_str().unwrap();
        let miss = json!({"path": path, "edits": [{"oldText": "nope", "newText": "x"}]});

        // ① 本会话没（用 `read`）读过这个文件
        let e = reg
            .dispatch("edit", &miss, ctx.clone())
            .await
            .expect("没命中 = applied:false")
            .to_text();
        assert!(e.contains("还没（用 `read`）读过"), "{e}");

        // ② read 过、且文件没变 → 只能是自己凭记忆写的；提示里要带上「你读过的是哪几行」
        reg.dispatch("read", &json!({"path": path}), ctx.clone())
            .await
            .unwrap();
        let out = reg
            .dispatch("edit", &miss, ctx.clone())
            .await
            .expect("没命中 = applied:false");
        let text = out.to_text();
        assert!(text.contains("完全一致"), "{text}");
        assert!(text.contains("那次读到的是第 1-2 行"), "{text}");
        assert!(text.contains("凭记忆"), "{text}");

        // ③ read 之后文件被改过 → 手上那段是旧副本
        std::fs::write(&p, "alpha\nbeta\ngamma\n").unwrap();
        let out = reg
            .dispatch("edit", &miss, ctx.clone())
            .await
            .expect("applied:false");
        let text = out.to_text();
        assert!(text.contains("已被改动"), "{text}");
        assert!(text.contains("旧副本"), "{text}");

        // ④ 只读过一部分（`limit`）：点出「你读到的是第 1 行」—— 这比单说「凭记忆」有用得多
        let ctx3 = Ctx::default();
        std::fs::write(&p, "one\ntwo\nthree\n").unwrap();
        reg.dispatch("read", &json!({"path": path, "limit": 1}), ctx3.clone())
            .await
            .unwrap();
        let out = reg
            .dispatch("edit", &miss, ctx3.clone())
            .await
            .expect("applied:false");
        let text = out.to_text();
        assert!(text.contains("那次读到的是第 1 行"), "{text}");
        assert!(text.contains("从没读过它"), "{text}");

        // 多次局部 read 会把行段拼起来（读 3-4 行后，前面读过的 1-2 行不能丢）
        reg.dispatch("read", &json!({"path": path, "offset": 3}), ctx3.clone())
            .await
            .unwrap();
        let out = reg
            .dispatch("edit", &miss, ctx3)
            .await
            .expect("applied:false");
        assert!(out.to_text().contains("第 1 行、第 3 行"), "{out}");

        // 另一种写法（相对/绝对混用）也要对得上同一个文件：这里用 canonicalize 后的路径读
        let ctx2 = Ctx::default();
        let canon = std::fs::canonicalize(&p).unwrap();
        reg.dispatch(
            "read",
            &json!({"path": canon.to_str().unwrap()}),
            ctx2.clone(),
        )
        .await
        .unwrap();
        std::fs::write(&p, "changed\n").unwrap();
        let out = reg
            .dispatch("edit", &miss, ctx2)
            .await
            .expect("applied:false");
        assert!(out.to_text().contains("已被改动"), "{out}");

        let _ = std::fs::remove_file(&p);
    }

    /// 找不到时给「最接近的位置 + unified diff」（缩进少两个空格的典型场景）。
    #[tokio::test]
    async fn edit_hints_nearest_fragment_with_diff() {
        let p = tmp("nearest.txt");
        std::fs::write(
            &p,
            "fn main() {\n    let a = 1;\n    println!(\"{a}\");\n}\n",
        )
        .unwrap();
        let reg = builtin();
        let e = reg
            .dispatch(
                "edit",
                &json!({"path": p.to_str().unwrap(), "edits": [
                    {"oldText": "  let a = 1;\n  println!(\"{a}\");", "newText": "x"}
                ]}),
                Ctx::default(),
            )
            .await
            .expect("没命中 = applied:false")
            .to_text();
        assert!(e.contains("找不到"), "{e}");
        // 锚行 = oldText 里最长的那行（println 那行）→ 定位到原文第 3 行，窗口从第 2 行起
        assert!(e.contains("原文里最接近的位置在第 2 行"), "{e}");
        assert!(e.contains("相似度 100%"), "{e}");
        assert!(e.contains("--- 你的 oldText"), "{e}");
        assert!(e.contains("+    let a = 1;"), "{e}"); // 原文实际（四个空格）
        let _ = std::fs::remove_file(&p);
    }

    /// 诊断 diff 要与 `git diff` 同形：`@@` 头 + ` `/`-`/`+` 三类行；**不按位置配对** ——
    /// 漏抄 / 多抄一行时，后面本来就相同的行不该跟着变成 `-`/`+`。
    #[test]
    fn unified_diff_is_a_real_diff_not_positional_pairing() {
        // 漏抄了 `c`：只有 `+c`，`d` 仍是上下文（老实现会把 `d` 也报成 -/+/+）
        assert_eq!(
            unified_diff(&["a", "b", "d"], &["a", "b", "c", "d"], 0),
            "--- 你的 oldText\n+++ 原文实际内容\n@@ -1,3 +1,4 @@\n a\n b\n+c\n d"
        );
        // 多抄了 `b`：只有 `-b`
        assert_eq!(
            unified_diff(&["a", "b", "c"], &["a", "c"], 0),
            "--- 你的 oldText\n+++ 原文实际内容\n@@ -1,3 +1,2 @@\n a\n-b\n c"
        );
        // 大文件里的单行改动：只给 ±3 行上下文；`+` 侧报**原文真实行号**（`offset` 也算进去）
        let old: Vec<String> = (1..=20).map(|i| format!("line{i}")).collect();
        let mut content = old.clone();
        content[9] = "CHANGED".into();
        let (o, c): (Vec<&str>, Vec<&str>) = (
            old.iter().map(String::as_str).collect(),
            content.iter().map(String::as_str).collect(),
        );
        assert_eq!(
            unified_diff(&o, &c, 0),
            "--- 你的 oldText\n+++ 原文实际内容\n@@ -7,7 +7,7 @@\n line7\n line8\n line9\n-line10\n+CHANGED\n line11\n line12\n line13"
        );
        assert!(unified_diff(&o, &c, 100).contains("@@ -7,7 +107,7 @@"));

        // 改动比总预算（60 行）还大：也要给开头，不能只剩两行文件头
        let old: Vec<String> = (0..200).map(|i| format!("old{i}")).collect();
        let new: Vec<String> = (0..200).map(|i| format!("new{i}")).collect();
        let (o, n): (Vec<&str>, Vec<&str>) = (
            old.iter().map(String::as_str).collect(),
            new.iter().map(String::as_str).collect(),
        );
        let d = unified_diff(&o, &n, 0);
        assert!(d.contains("diff 已截断"), "{d}");
        assert_eq!(
            d.lines().count(),
            2 + 1 + 60 + 1,
            "头 + @@ + 60 行 + 截断提示：{d}"
        );
        assert!(d.contains("\n@@ -1,60 +0,0 @@\n"), "{d}");
    }

    /// 漏抄一行时要出**真正的 diff**：只有那一行是 `+`，后面的行仍是上下文。
    /// （老实现按位置配对，会把「少了一行」放大成后面全变了。）
    #[tokio::test]
    async fn edit_diff_aligns_lines_instead_of_pairing_by_position() {
        let p = tmp("align-diff.txt");
        std::fs::write(
            &p,
            "fn main() {\n    let a = 1;\n    let b = 2;\n    println!(\"{a} {b}\");\n}\n",
        )
        .unwrap();
        let reg = builtin();
        let e = reg
            .dispatch(
                "edit",
                &json!({"path": p.to_str().unwrap(), "edits": [{
                    "oldText": "fn main() {\n    let a = 1;\n    println!(\"{a} {b}\");\n}",
                    "newText": "x"
                }]}),
                Ctx::default(),
            )
            .await
            .expect("没命中 = applied:false")
            .to_text();
        assert!(e.contains("@@ -1,4 +1,5 @@"), "{e}");
        assert_eq!(
            e.matches("+    let b = 2;").count(),
            1,
            "只有漏抄的行是 +：{e}"
        );
        assert!(
            e.contains("     println!(\"{a} {b}\");"),
            "后面的 println 应是上下文：{e}"
        );
        assert!(
            !e.contains("-    println!") && !e.contains("+    println!"),
            "println 不该进 `-`/`+`：{e}"
        );
        let _ = std::fs::remove_file(&p);
    }

    /// 文件大到 LCS 表装不下时只在锚点附近开窗口：`@@` 的 `+` 侧仍是**原文真实行号**
    /// （模型拿它去 `read` 才对得上）。
    #[tokio::test]
    async fn edit_diff_on_a_huge_file_still_reports_absolute_lines() {
        let p = tmp("huge-diff.txt");
        let lines: Vec<String> = (1..=5000).map(|i| format!("line{i}")).collect();
        std::fs::write(&p, lines.join("\n") + "\n").unwrap();
        // 500 行 × 5000 行 = 250 万格 > `DIFF_MAX_CELLS` → 走窗口分支
        let mut old: Vec<String> = lines[2999..3499].to_vec();
        old[100] = "CHANGED".into();
        let reg = builtin();
        let e = reg
            .dispatch(
                "edit",
                &json!({"path": p.to_str().unwrap(), "edits": [{
                    "oldText": old.join("\n"),
                    "newText": "x"
                }]}),
                Ctx::default(),
            )
            .await
            .expect("没命中 = applied:false")
            .to_text();
        // 改动在原文第 3100 行：hunk 头是 `+3097,7`（±3 行上下文），不是相对窗口的行号
        assert!(e.contains("@@ -98,7 +3097,7 @@"), "{e}");
        assert!(e.contains("-CHANGED") && e.contains("+line3100"), "{e}");
        let _ = std::fs::remove_file(&p);
    }

    /// 默认内置工具的注册名与顺序（`writ` / `bash` 是用户点名改的名，别再改回去）。
    ///
    /// `exec` **不在默认集里**（默认只装四件）：要它得在 `--tools` 名单里点名。
    #[test]
    fn builtin_tool_names() {
        assert_eq!(builtin().names(), vec!["read", "edit", "writ", "bash"]);
    }

    /// `read` 的独有能力（图片走多模态）只写在它自己的 description 里
    /// （`prompts/system.md` 只给工具轮廓，细节以 description 为准 → 这里丢了模型就不知道能读图）。
    #[test]
    fn read_description_mentions_images() {
        let specs = builtin().tool_specs();
        let read = specs
            .iter()
            .find(|s| s["function"]["name"] == "read")
            .expect("read 未注册");
        let desc = read["function"]["description"].as_str().unwrap_or_default();
        assert!(desc.contains("多模态图像"), "{desc}");
        assert!(desc.contains("next"), "{desc}");
        // 文档那条也得说清楚（模型得知道 `read` 一个 pdf 是能拿到内容的）
        assert!(desc.contains("PDF"), "{desc}");
        assert!(desc.contains("Markdown"), "{desc}");
    }

    // 自测工具（非内置）：验证 `.with_tool` 这条公开路径。
    /// 自测工具
    #[derive(Deserialize, JsonSchema)]
    struct Demo {
        /// 要回显的文本
        text: String,
        /// 可选计数
        count: Option<i64>,
        /// 私有参数，不进 schema
        #[schemars(skip)]
        hidden: Option<i64>,
    }

    impl Tool for Demo {
        async fn call(self, _ctx: Ctx) -> ToolResult {
            Ok(ToolOutput::text(format!(
                "{}:{}:{}",
                self.text,
                self.count.unwrap_or(0),
                self.hidden.is_some()
            )))
        }
    }

    #[tokio::test]
    async fn with_tool_registers_and_dispatches() {
        let reg = Registry::empty(HashMap::new()).with_tool::<Demo>("demo");
        assert_eq!(reg.names(), vec!["demo"]);

        let spec = reg.tool_specs().remove(0);
        assert_eq!(spec["function"]["name"], "demo");
        // 结构体 doc 注释 → function.description
        assert_eq!(spec["function"]["description"], "自测工具");
        // 非 Option 即必填
        assert_eq!(spec["function"]["parameters"]["required"], json!(["text"]));
        assert_eq!(
            spec["function"]["parameters"]["properties"]["count"]["type"],
            "integer"
        );
        // 私有参数不进 schema
        assert!(
            spec["function"]["parameters"]["properties"]
                .get("hidden")
                .is_none()
        );

        // 分发：JSON → 结构体 → call
        let out = reg
            .dispatch(
                "demo",
                &json!({"text": "hi", "count": 2, "hidden": 1}),
                Ctx::default(),
            )
            .await
            .unwrap();
        assert_eq!(out.to_text(), "hi:2:true");

        // 未知工具：带上可用列表（对模型有用）
        let e = reg
            .dispatch("nope", &json!({}), Ctx::default())
            .await
            .unwrap_err();
        assert!(e.0.contains("未知工具"), "{}", e.0);
        assert!(e.0.contains("可用: demo"), "{}", e.0);
    }

    /// 重名注册是编程错误 → 直接 panic。
    #[test]
    #[should_panic(expected = "工具已存在")]
    fn with_tool_rejects_duplicate_name() {
        let _ = Registry::empty(HashMap::new())
            .with_tool::<Demo>("demo")
            .with_tool::<Demo>("demo");
    }

    // ---------------------------------------------------------------- --tools

    #[test]
    fn tools_from_spec_selects_and_restricts() {
        // 无 spec → 默认全量（四件；`exec` 不在默认集里）
        let all = tools_from_spec(None, builtin());
        let mut names = all.names();
        names.sort();
        assert_eq!(names, vec!["bash", "edit", "read", "writ"]);

        // 显式空串 → **一个工具都没有**（与「不给」区分开）
        let none = tools_from_spec(Some(""), builtin());
        assert!(none.names().is_empty(), "{:?}", none.names());
        let none = tools_from_spec(Some("   "), builtin());
        assert!(none.names().is_empty(), "空白也算空");

        // `core` → 全量（简称，省得抄四个名字）
        let core_only = tools_from_spec(Some("core"), builtin());
        let mut names = core_only.names();
        names.sort();
        assert_eq!(names, vec!["bash", "edit", "read", "writ"]);

        // 旧名 `builtin` 仍等价（兼容；会打一条 warn）
        let legacy = tools_from_spec(Some("builtin"), builtin());
        let mut legacy_names = legacy.names();
        legacy_names.sort();
        assert_eq!(legacy_names, names, "旧名 builtin 该与 core 等价");

        // `hub` = 整组（board / task），不含核心四件
        let hub_only = tools_from_spec(Some("hub"), builtin());
        let mut hub_names = hub_only.names();
        hub_names.sort();
        assert_eq!(hub_names, vec!["board", "task"]);

        // `core,hub` = 全部
        let both = tools_from_spec(Some("core,hub"), builtin());
        let mut both_names = both.names();
        both_names.sort();
        assert_eq!(
            both_names,
            vec!["bash", "board", "edit", "read", "task", "writ"],
            "core + hub 该是七个"
        );

        // `core` 可以跟 hub 名字混写：**不能**退化成“只允许 core 命令的受限 bash”。
        let mixed = tools_from_spec(Some("core,board"), builtin());
        let mut mixed_names = mixed.names();
        mixed_names.sort();
        assert_eq!(
            mixed_names,
            vec!["bash", "board", "edit", "read", "writ"],
            "core,board = 全量 + board"
        );

        // 五个全列（含 exec）→ **不能短路回全量**（全量没有 exec），得走重建把它装回去。
        let reg = tools_from_spec(Some("read,edit,writ,bash,exec"), builtin());
        assert_eq!(reg.names(), vec!["read", "edit", "writ", "bash", "exec"]);

        // 只点名 exec → 也能装上（默认集里没有它）
        let reg = tools_from_spec(Some("exec"), builtin());
        assert_eq!(reg.names(), vec!["exec"]);

        // 只列老四件 → 不给 exec（没列就不给）
        let reg = tools_from_spec(Some("read,edit,writ,bash"), builtin());
        assert_eq!(reg.names(), vec!["read", "edit", "writ", "bash"]);

        // `core,exec`：组名 + 逐点名 —— exec **不能被静默丢掉**（回归：以前 `all_core` 那支直接
        // `return registry`，而全量里没有 exec）。
        let reg = tools_from_spec(Some("core,exec"), builtin());
        assert!(
            reg.names().contains(&"exec"),
            "`core,exec` 得真装上 exec：{:?}",
            reg.names()
        );
        assert!(
            reg.names().contains(&"bash"),
            "core 那四件照旧：{:?}",
            reg.names()
        );

        // 仅 read → shell 禁用
        let reg = tools_from_spec(Some("read"), builtin());
        assert_eq!(reg.names(), vec!["read"]);

        // 非内置名 → 隐式启用受限 shell；description 追加白名单；私有参数仍不进 schema
        let reg = tools_from_spec(Some("read, echo ,echo"), builtin());
        assert_eq!(reg.names(), vec!["read", "bash"]);
        let shell = reg
            .tool_specs()
            .into_iter()
            .find(|s| s["function"]["name"] == "bash")
            .expect("有 shell");
        let desc = shell["function"]["description"].as_str().unwrap();
        assert!(
            desc.contains("本次运行仅允许以这些命令开头: echo"),
            "{desc}"
        );
        assert!(
            shell["function"]["parameters"]["properties"]
                .get("_allow_cmds")
                .is_none()
        );
    }

    /// 非内置名先跟已注册的插件工具对：对上 = 放行该工具（**不进** shell 白名单），对不上 = shell 子命令。
    #[test]
    fn tools_from_spec_matches_python_tools_before_shell() {
        let call: CallFn = Arc::new(|_, _| Box::pin(async { Ok(ToolOutput::text("ok")) }));
        let seed = builtin().with_dynamic(
            "word_count",
            "数词",
            json!({"type": "object", "properties": {}}),
            call,
        );
        let reg = tools_from_spec(Some("read,word_count,ls"), seed);
        assert_eq!(reg.names(), vec!["read", "bash", "word_count"]);
        // `word_count` 是工具、不是子命令 → 白名单里只有 ls
        let shell = reg
            .tool_specs()
            .into_iter()
            .find(|s| s["function"]["name"] == "bash")
            .expect("有 shell");
        let desc = shell["function"]["description"].as_str().unwrap();
        assert!(desc.contains("本次运行仅允许以这些命令开头: ls"), "{desc}");
    }

    #[tokio::test]
    async fn restricted_shell_rejects_commands_outside_allowlist() {
        let reg = tools_from_spec(Some("echo"), builtin());
        assert_eq!(reg.names(), vec!["bash"]);
        // 白名单内 → 正常执行
        let out = reg
            .dispatch("bash", &json!({"command": "echo hi"}), Ctx::default())
            .await
            .unwrap();
        assert!(out.to_text().contains("hi"), "{out}");
        // 白名单外（含空命令）→ 直接回给模型，不启动进程
        let e = reg
            .dispatch(
                "bash",
                &json!({"command": "rm -rf /tmp/nope"}),
                Ctx::default(),
            )
            .await
            .unwrap_err();
        assert!(e.0.contains("本次仅允许以这些命令开头: echo"), "{e}");
        assert!(e.0.contains("收到: rm"), "{e}");
        let e = reg
            .dispatch("bash", &json!({"command": "  "}), Ctx::default())
            .await
            .unwrap_err();
        assert!(e.0.contains("收到: (空命令)"), "{e}");
    }

    /// 动态工具的 `timeout_seconds` 取参：整数 / `30.0` / `"30"` 都认，别的当没给（但要告警）；
    /// 无论认得认不得，都得从工具的 `args` 里摘干净。
    #[test]
    fn timeout_param_accepts_float_and_string_forms() {
        let take = |v: Value| {
            let mut args = json!({ "timeout_seconds": v, "keep": 1 });
            let got = take_timeout_param(&mut args);
            (got, args)
        };
        assert_eq!(take(json!(5)).0, Some(5));
        assert_eq!(take(json!(5.0)).0, Some(5), "模型常把 30 发成 30.0");
        assert_eq!(take(json!("5")).0, Some(5));
        assert_eq!(take(json!(-3)).0, Some(-3), "负数 = 不限时，原样交给调用方");
        assert_eq!(take(json!(5.5)).0, None, "半秒不猜");
        let (got, rest) = take(json!("soon"));
        assert_eq!(got, None);
        assert_eq!(rest, json!({"keep": 1}), "摘掉了，工具看不到它");
    }

    /// 注入 = **给参数一个默认值**：`[tools.bash] timeout_seconds = 1` 就是给 bash 的公开参数
    /// 一个默认值（端到端：真跑一个 2s 的命令，1s 就被杀）。
    #[tokio::test]
    async fn bash_timeout_seconds_can_come_from_config() {
        let _cwd = crate::config::cwd_guard(); // 子 shell 继承进程 cwd，见 `cwd_guard`
        let mut defaults: HashMap<String, toml::Table> = HashMap::new();
        let mut table = toml::Table::new();
        table.insert("timeout_seconds".into(), toml::Value::Integer(1));
        defaults.insert("bash".into(), table);

        let out = Registry::new(defaults)
            .dispatch("bash", &json!({"command": "sleep 2"}), Ctx::default())
            .await
            .unwrap();
        assert!(
            matches!(out.status, Status::Timeout { secs: 1 }),
            "配置注入的 1s 该生效：{:?} {out}",
            out.status
        );
    }

    /// 注入 = **给参数一个默认值**：`_` 开头的私有参数永远注入（不进 schema），其余只在 schema
    /// 真声明了这个参数时注入；模型显式给的永远优先。
    #[test]
    fn inject_defaults_treats_schema_params_and_private_keys_alike() {
        let mut defaults: HashMap<String, toml::Table> = HashMap::new();
        let mut table = toml::Table::new();
        table.insert("_max_lines".into(), toml::Value::Integer(7)); // 私有参数：不在 schema 里
        table.insert("limit".into(), toml::Value::Integer(99)); // 公开参数：schema 里有
        table.insert("nope".into(), toml::Value::Integer(1)); // 谁都不认识 → 不注入
        defaults.insert("read".into(), table);
        let reg = Registry::new(defaults);

        let mut args = json!({"path": "x"});
        reg.inject_defaults("read", &mut args);
        assert_eq!(args["_max_lines"], 7, "私有参数照样注入");
        assert_eq!(args["limit"], 99, "schema 里的参数也能给默认值");
        assert!(args.get("nope").is_none(), "schema 里没有的键不注入");

        // 模型显式给的优先（两种参数都一样）
        let mut args = json!({"path": "x", "limit": 3, "_max_lines": 5});
        reg.inject_defaults("read", &mut args);
        assert_eq!(args["limit"], 3);
        assert_eq!(args["_max_lines"], 5);

        // 没有配置项的工具：什么都不注入
        let mut args = json!({"path": "x"});
        reg.inject_defaults("bash", &mut args);
        assert_eq!(args, json!({"path": "x"}));
    }

    /// 句柄（`Registry::handle`）把该注册项的私有默认值一起带上、名字错了给 `None`——
    /// `Session::tool` 就给扩展这个东西，`ToolHandle::call` 靠它跟 `dispatch` 对齐。
    #[test]
    fn handle_carries_the_private_defaults_of_its_plugin() {
        let mut defaults: HashMap<String, toml::Table> = HashMap::new();
        let mut table = toml::Table::new();
        table.insert("_max_lines".into(), toml::Value::Integer(7));
        defaults.insert("read".into(), table);
        let reg = Registry::new(defaults);

        let handle = reg.handle("read", Ctx::default()).expect("read 已注册");
        assert_eq!(handle.name, "read");
        assert_eq!(
            handle.defaults.get("_max_lines"),
            Some(&toml::Value::Integer(7))
        );
        assert!(reg.handle("没这个工具", Ctx::default()).is_none());
    }

    // ---------------------------------------------------------------- shell

    #[tokio::test]
    async fn shell_merges_stderr_and_reports_exit() {
        let out = builtin()
            .dispatch(
                "bash",
                &json!({"command": "echo out; echo err 1>&2"}),
                Ctx::default(),
            )
            .await
            .unwrap();
        assert_eq!(
            out.to_text(),
            "out\nerr\n",
            "成功：纯正文、没有退出码头：{out:?}"
        );
        // stderr 已合并到 stdout（顺序稳定：同一个管道）
    }

    /// **会话级 cwd**：`ctx.session.cwd` 决定 `bash` 在哪跑、`read`/`writ`/`edit` 的相对路径
    /// 按哪解析（`Pie::open(dir)` / `Pie::attach(dir)` 设的就是它；以前一律用进程 cwd）。
    #[tokio::test]
    async fn tools_use_the_session_cwd() {
        let dir = std::env::temp_dir().join(format!("pie-cwd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "hello cwd\n").unwrap();
        let dir = dir.canonicalize().unwrap();

        let ctx = || Ctx {
            session: SessionView {
                cwd: dir.clone(),
                ..SessionView::default()
            },
            ..Ctx::default()
        };

        let out = builtin()
            .dispatch("bash", &json!({"command": "pwd"}), ctx())
            .await
            .unwrap();
        assert_eq!(
            out.to_text().trim(),
            dir.display().to_string(),
            "bash 该在会话 cwd 里跑：{out:?}"
        );

        let out = builtin()
            .dispatch("read", &json!({"path": "a.txt"}), ctx())
            .await
            .unwrap();
        assert!(
            out.to_text().contains("hello cwd"),
            "read 的相对路径该按会话 cwd 解析：{out:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 非 0 退出且**零输出**：`to_text` 自动补一行 `status: "failed"`（否则模型只拿到空串）。
    #[tokio::test]
    async fn shell_nonzero_exit_with_no_output_gets_the_status_header() {
        let out = builtin()
            .dispatch("bash", &json!({"command": "exit 3"}), Ctx::default())
            .await
            .unwrap();
        assert_eq!(out.to_text(), SILENT_FAIL, "{out}");
        assert_eq!(out.status, Status::Failed);
    }

    /// 被信号杀掉也是 `Failed`：不再把 `128+n` 编进正文（它与「程序自己 exit 137」不可区分）。
    #[cfg(unix)]
    #[tokio::test]
    async fn signal_killed_command_is_a_failure() {
        let out = builtin()
            .dispatch("bash", &json!({"command": "kill -9 $$"}), Ctx::default())
            .await
            .unwrap();
        assert_eq!(
            out.to_text(),
            SILENT_FAIL,
            "零输出失败：只给自动注入的 status 头"
        );
        assert_eq!(out.status, Status::Failed);
    }

    /// `bash` 跑命令时**没有终端**：stdin 是空的（读到 EOF 就走）、`/dev/tty` 打不开。
    ///
    /// 这是「交互式命令不能抢键盘 / 不会卡死」的根：TUI 的 fd 0 是 raw mode 终端，
    /// 不隔绝的话 `vim` / `git commit` 会把按键吃走。
    #[tokio::test]
    async fn shell_has_no_tty_and_a_closed_stdin() {
        let reg = builtin();
        let out = reg
            .dispatch(
                "bash",
                &json!({"command": "if [ -t 0 ]; then echo tty; else echo notty; fi; read x; echo got:$x"}),
                Ctx::default(),
            )
            .await
            .unwrap();
        assert!(out.to_text().contains("notty"), "{}", out.to_text());
        assert!(
            out.to_text().contains("got:"),
            "stdin 是空的 → read 立刻 EOF：{}",
            out.to_text()
        );

        // 无控制终端：`/dev/tty` 打不开（ENXIO），不是阻塞等输入
        let tty = reg
            .dispatch(
                "bash",
                &json!({"command": "echo hi > /dev/tty"}),
                Ctx::default(),
            )
            .await
            .unwrap();
        assert_eq!(tty.status, Status::Failed, "{}", tty.to_text());
    }

    /// 超时（四个执行器共用一份）：参数 `timeout_seconds`（模型给的 / 配置注入的默认值）>
    /// 工具自报的 `timeout_seconds` > 缺省；**显式 0 / 负数 = 不限时**（两档同义）。
    #[test]
    fn shell_timeout_falls_back_to_a_default() {
        let d = |secs: u64| Some(std::time::Duration::from_secs(secs));
        // 都没给 → 内置缺省（不再“不限时”，否则卡在人身上就永远挂着）
        assert_eq!(
            effective_timeout(None, None),
            d(DEFAULT_TIMEOUT_SECS as u64)
        );
        // 参数优先于工具自报的 `timeout_seconds`（bin / wasm）
        assert_eq!(effective_timeout(Some(5), Some(7)), d(5));
        // 只有工具自报的
        assert_eq!(effective_timeout(None, Some(7)), d(7));
        // 显式 0 / 负数 = 不限时（两档同义）
        assert_eq!(effective_timeout(Some(0), Some(7)), None);
        assert_eq!(effective_timeout(Some(-1), None), None);
        assert_eq!(effective_timeout(None, Some(0)), None);
    }

    /// **只有「失败且没输出」才补 `status` 头**（有输出时原因已在正文里）。
    #[tokio::test]
    async fn shell_status_header_only_when_failure_is_silent() {
        let reg = builtin();
        let ok = reg
            .dispatch("bash", &json!({"command": "echo hi"}), Ctx::default())
            .await
            .unwrap();
        assert_eq!(ok.to_text(), "hi\n", "成功：只有正文");

        let silent = reg
            .dispatch("bash", &json!({"command": "true"}), Ctx::default())
            .await
            .unwrap();
        assert_eq!(
            silent.to_text(),
            "",
            "成功且没输出：结果为空（成功不写 status 头）"
        );

        let want = SILENT_FAIL;
        let bad = reg
            .dispatch("bash", &json!({"command": "exit 3"}), Ctx::default())
            .await
            .unwrap();
        assert_eq!(bad.to_text(), want, "失败且没输出：只给 status 头");

        // 失败但有输出：**一个字都不加**（原因在命令自己的输出里），只把 `status` 置上
        let loud = reg
            .dispatch(
                "bash",
                &json!({"command": "echo boom; exit 3"}),
                Ctx::default(),
            )
            .await
            .unwrap();
        assert_eq!(loud.to_text(), "boom\n", "有输出的失败：正文原样");
        assert_eq!(loud.status, Status::Failed, "界面靠它画 ✗");

        // 成功：`status` 是 Success
        assert_eq!(
            (ok.status, silent.status),
            (Status::Success, Status::Success)
        );
    }

    /// 失败**且没输出**（`grep -q` / `test` / `false` 这类）→ 自动补一行 status。
    #[tokio::test]
    async fn silent_failure_gets_the_status_header() {
        let out = builtin()
            .dispatch("bash", &json!({"command": "false"}), Ctx::default())
            .await
            .unwrap();
        assert_eq!(out.to_text(), SILENT_FAIL);
        assert_eq!(out.status, Status::Failed);
    }

    /// 被信号干掉（`code()` 拿不到）→ 按 **shell 的口径** 记 `128 + 信号号`：
    /// `kill -TERM $$` → 143（在自己终端里 `echo $?` 也是这个数），不是一句 `-1`。
    #[cfg(unix)]
    #[tokio::test]
    async fn killed_shell_is_a_failure() {
        // 子 shell 会**继承进程 cwd**：别的用例把 cwd 改到一个随后被删掉的目录时，
        // `/bin/sh` 一起就报 `getcwd: cannot access parent directories`（假红，见过多次）。
        let _cwd = crate::config::cwd_guard();
        let out = builtin()
            .dispatch("bash", &json!({"command": "kill -TERM $$"}), Ctx::default())
            .await
            .unwrap();
        assert_eq!(out.to_text(), SILENT_FAIL, "{out}");
        assert_eq!(out.status, Status::Failed);
    }

    #[tokio::test]
    async fn shell_truncates_head_and_spills_full_output() {
        let out = builtin()
            .dispatch(
                "bash",
                &json!({"command": "seq 1 200", "_max_lines": 5}),
                Ctx::default(),
            )
            .await
            .unwrap();
        // 超限 → 只留**开头** + 独立的 `saved` 键（shell 的 stdout 不可再生，是唯一该落盘的）
        assert!(out.to_text().contains("\"saved\""), "{out}");
        let full = out.to_text();
        let body = full.split("\n\n").nth(1).expect("有 body");
        assert!(body.starts_with("1\n"), "{body}");
        assert!(body.contains("5\n") && !body.contains("6\n"), "{body}");

        // 但全文仍然落盘（从 `body.spill` 取回）——「取头部」丢的只是可见性，不是信息
        let spill = out.body.spill.clone().expect("落盘 → body.spill 有值");
        let full = std::fs::read_to_string(&spill).expect("落盘文件可读");
        assert!(
            full.starts_with("1\n") && full.contains("200\n"),
            "落盘内容不完整"
        );
    }

    /// 未超限不动原文、也不落盘；字节预算与 `read` 同一套口径。
    /// （原 `head_output` 的用例——它已并进 `Shell::call`，所以从 shell 的公开路径测。）
    #[tokio::test]
    async fn shell_truncation_uses_line_and_byte_budgets() {
        let reg = builtin();
        // 未超限 → 原文照回，没有落盘指针
        let out = reg
            .dispatch(
                "bash",
                &json!({"command": "seq 1 5", "_max_lines": 100}),
                Ctx::default(),
            )
            .await
            .unwrap();
        assert_eq!(
            out.to_text(),
            "1\n2\n3\n4\n5\n",
            "成功且未超限：纯正文，没有头也没有指针"
        );

        // 字节预算：每行 "1\n" 实打实 2 字节 → 6 字节装 3 行
        let out = reg
            .dispatch(
                "bash",
                &json!({"command": "seq 1 100", "_max_bytes": 6}),
                Ctx::default(),
            )
            .await
            .unwrap();
        assert!(out.to_text().contains("\"saved\""), "{out}");
        assert_eq!(
            out.to_text().split("\n\n").nth(1).unwrap(),
            "1\n2\n3\n",
            "{out}"
        );
    }

    /// `[tools.bash]` **没配**时也要有兜底（否则一条几十 MB 的工具结果会把请求体撑到网关 413）。
    /// 默认 1000 行 / 128 KiB，两个旋钮各自生效；显式 `0` 仍是「正文空、全文落盘」。
    #[tokio::test]
    async fn bash_has_a_default_output_budget() {
        // 子 shell 会**继承进程 cwd**，而 `/cd` 类用例会把进程 cwd 改到随后被删的目录
        // （并发的 spawn 用例就报 `getcwd: cannot access parent directories`，见 `cwd_guard`）
        let _cwd = crate::config::cwd_guard();
        let reg = builtin();

        // 行数：1001 行超了 1000 行的兜底 → 只留前 1000 行 + 落盘
        let out = reg
            .dispatch("bash", &json!({"command": "seq 1 1001"}), Ctx::default())
            .await
            .unwrap();
        assert!(out.to_text().contains("\"saved\""), "{out}");
        let text = out.to_text();
        let body = text.split("\n\n").nth(1).expect("有 body");
        assert!(body.starts_with("1\n"), "{body}");
        assert!(body.contains("999\n") && !body.contains("1001\n"), "{body}");
        let spill = out.body.spill.clone().expect("超兜底要落盘");
        let full = std::fs::read_to_string(&spill).expect("落盘件可读");
        assert!(full.contains("1001\n"), "落盘的是全文");

        // 字节：3 行 x 60 KB = 180 KB > 128 KiB → 只留得下 2 行
        let out = reg
            .dispatch(
                "bash",
                &json!({"command": r#"for n in 1 2 3; do head -c 60000 /dev/zero | tr '\0' "$n"; echo; done"#}),
                Ctx::default(),
            )
            .await
            .unwrap();
        assert!(out.to_text().contains("\"saved\""), "{out}");
        let text = out.to_text();
        let body = text.split("\n\n").nth(1).expect("有 body");
        assert_eq!(body.lines().count(), 2, "128 KiB 装得下两行");
        assert!(body.starts_with("111"), "{body}");

        // 未超兜底 → 原文照回，没有落盘指针
        let out = reg
            .dispatch("bash", &json!({"command": "seq 1 5"}), Ctx::default())
            .await
            .unwrap();
        assert_eq!(out.to_text(), "1\n2\n3\n4\n5\n", "{out}");

        // 显式 0 = 「正文空、全文落盘」（不要拿它表示「不限」）
        let out = reg
            .dispatch(
                "bash",
                &json!({"command": "seq 1 5", "_max_lines": 0}),
                Ctx::default(),
            )
            .await
            .unwrap();
        assert!(out.to_text().contains("\"saved\""), "{out}");
        assert_eq!(out.to_text().split("\n\n").nth(1).unwrap_or(""), "");

        // **单行超长**也得受限：320 KB 的一条长行（没有换行）以前整行放过去，等于没兜底
        let out = reg
            .dispatch(
                "bash",
                &json!({"command": r#"head -c 320000 /dev/zero | tr '\0' x"#}),
                Ctx::default(),
            )
            .await
            .unwrap();
        assert!(out.to_text().contains("\"saved\""), "{out}");
        assert!(
            !out.body.content.is_empty() && out.body.content.len() <= 128 * 1024,
            "单行不能整行放过去：正文 {} 字节",
            out.body.content.len()
        );
        let spill = out.body.spill.clone().expect("超兜底要落盘");
        assert_eq!(
            std::fs::read(&spill).expect("落盘件可读").len(),
            320_000,
            "落盘的是全文（一个字都不少）"
        );
    }

    /// 字节预算**对第一行也生效**：一行都装不下时在行内切，且切点落在字符边界。
    ///
    /// 以前「至少保留一行」意味着一条几百 KB 的长行整行过去 —— 一次 `tr -d '\n'` / base64 就能
    /// 把请求体撑到网关 413（实测 400 KB 单行：`spill=None`、正文 400001 字节，两个上限都没生效）。
    #[test]
    fn head_prefix_cuts_inside_an_oversized_first_line() {
        // 单行 320 KB、没有换行 → 正好切到预算，且是原文前缀
        let line = "x".repeat(320 * 1024);
        let head = head_prefix(&line, None, Some(8 * 1024)).expect("超限要切");
        assert_eq!(head.len(), 8 * 1024, "正好切到预算");
        assert!(line.starts_with(&head), "必须是原文前缀");

        // 中文单行：预算落在某个字的中间 → 退到字符边界（不退就是 `&line[..end]` 直接 panic）
        let cjk = "中".repeat(10_000); // 30 KB
        let head = head_prefix(&cjk, None, Some(4096)).expect("超限要切");
        assert!(head.len() <= 4096, "预算内：{}", head.len());
        assert_eq!(head, "中".repeat(head.len() / 3), "切在整字上");

        // 第一行放不下时仍由字节预算说话（行数预算管不着行内）
        assert_eq!(
            head_prefix("pppppppppp\n2\n", Some(5), Some(4)).as_deref(),
            Some("pppp")
        );

        // 行数预算仍是主口径：够行就到此为止；未超限 → `None`（原文照回）
        assert_eq!(head_prefix("a\nb\nc\n", Some(2), None).unwrap(), "a\nb\n");
        assert_eq!(head_prefix("a\nb\n", Some(2), Some(100)), None);
    }

    /// **stderr 必须被读掉**：unix 上它被 dup2 并进了 stdout，Windows 上它是**另一根**管道 ——
    /// 后者不读就会在命令写满管道缓冲（约 64KB）时把自己卡死，而且那些字一个都看不到。
    ///
    /// 带 `timeout` 是为了把「卡死」变成一条失败的断言（而不是挂住整个测试套件）；
    /// 在 unix 上这条主要盯的是「同时读两根流没把原来的合并顺序搞坏」。
    #[tokio::test]
    async fn stderr_is_drained_even_when_it_is_a_separate_pipe() {
        #[cfg(unix)]
        let command = "i=0; while [ $i -lt 30000 ]; do echo err-line-$i 1>&2; i=$((i+1)); done";
        #[cfg(not(unix))]
        let command = "for /L %i in (0,1,30000) do @echo err-line-%i 1>&2";

        let out = builtin()
            .dispatch(
                "bash",
                // 这条瞄的是「stderr 有没有被读干净」，不该被输出上限干扰 → 把预算调到远大于这次输出
                &json!({
                    "command": command,
                    "timeout_seconds": 20,
                    "_max_lines": 100_000,
                    "_max_bytes": 8 * 1024 * 1024
                }),
                Ctx::default(),
            )
            .await
            .unwrap();
        let text = out.to_text();
        assert!(!text.contains("超时"), "stderr 没被读掉 → 卡住了：{text}");
        assert!(
            text.contains("err-line-29999"),
            "尾巴要收全：{}",
            &text[..200.min(text.len())]
        );
        assert_eq!(out.status, Status::Success, "命令本身是成功的");
    }

    #[tokio::test]
    async fn shell_timeout_kills_the_whole_process_group() {
        // 后台子进程持有 stdout 管道写端：只杀 shell 本体的话，等管道 EOF 会卡满 30s。
        // 这条测试断言「超时路径真的没被卡住」。
        let started = std::time::Instant::now();
        let out = builtin()
            .dispatch(
                "bash",
                &json!({"command": "sleep 30 & wait", "timeout_seconds": 1}),
                Ctx::default(),
            )
            .await
            .unwrap();
        assert!(out.to_text().contains("超时"), "{out}");
        assert_eq!(out.status, Status::Timeout { secs: 1 }, "超时是一等状态");
        assert!(
            started.elapsed().as_secs() < 10,
            "超时路径被卡住了: {:?}",
            started.elapsed()
        );
    }

    /// 超时前已经打出来的东西要留着（否则「报错后才卡住」的原因就永远看不到）。
    #[tokio::test]
    async fn timeout_keeps_the_output_already_read() {
        let out = builtin()
            .dispatch(
                "bash",
                &json!({"command": "echo BEFORE; echo EBEFORE 1>&2; sleep 30", "timeout_seconds": 1}),
                Ctx::default(),
            )
            .await
            .unwrap();
        assert_eq!(out.status, Status::Timeout { secs: 1 });
        let text = out.to_text();
        assert!(text.contains("BEFORE"), "{text}");
        assert!(text.contains("EBEFORE"), "stderr 也已并进正文：{text}");
        assert!(text.contains("\"status\": \"timeout\""), "{text}");
        assert!(text.contains("\"timeout_secs\": 1"), "{text}");
    }

    /// 用户给的例子：`bcd`→`b1d` 与 `cdef`→`cdez`（只改 c 与 f）**不冲突** → 合并。
    #[test]
    fn compatible_overlapping_ops_merge() {
        let content = "abcdefg";
        let mut reps = vec![
            (1usize, 4usize, "b1d".to_string()),
            (2, 6, "cdez".to_string()),
        ];
        let mut labels = vec!["edits[0]".to_string(), "edits[1]".to_string()];
        merge_compatible(content, &mut reps, &mut labels);
        assert_eq!(reps.len(), 1, "两条合成一条：{reps:?}");
        let (s, e, text) = &reps[0];
        let merged = format!("{}{}{}", &content[..*s], text, &content[*e..]);
        assert_eq!(merged, "ab1dezg", "两边改动都生效");
    }

    /// 同一个字符被两边改成**不同**的东西 → 仍然冲突（不合并，交给外层报错）。
    #[test]
    fn incompatible_overlap_stays_conflicting() {
        let content = "abc";
        // 两边都把 'b' 换掉，但换成不同字符 → 改动区间相同、内容不同
        let mut reps = vec![
            (0usize, 3usize, "aXc".to_string()),
            (0, 3, "aYc".to_string()),
        ];
        let mut labels = vec!["edits[0]".to_string(), "edits[1]".to_string()];
        merge_compatible(content, &mut reps, &mut labels);
        assert_eq!(reps.len(), 2, "冲突时保持原样，交给外层报错");
    }

    /// `edits` 的两种常见误发：整个字段是 JSON 字符串 / 直接一个对象（不是数组）。
    /// 都该被接受 —— 否则意图明确却白花一次往返。
    #[test]
    fn edits_accepts_a_json_string_or_a_single_object() {
        let one: Edit = serde_json::from_value(json!({
            "path": "a.txt",
            "edits": {"oldText": "x", "newText": "y"}
        }))
        .expect("单个对象该被包成单元素数组");
        assert_eq!(one.edits.len(), 1);
        assert_eq!(one.edits[0].oldText, "x");

        let text: Edit = serde_json::from_value(json!({
            "path": "a.txt",
            "edits": "[{\"oldText\":\"x\",\"newText\":\"y\"}]"
        }))
        .expect("JSON 字符串该被解析");
        assert_eq!(text.edits.len(), 1);

        let bad = match serde_json::from_value::<Edit>(json!({"path": "a.txt", "edits": 7})) {
            Err(e) => e.to_string(),
            Ok(_) => panic!("数字不该被接受"),
        };
        assert!(
            bad.contains("edits 必须是数组"),
            "乱发的形状要给一句人话：{bad}"
        );
    }

    /// 同一文件的两条 edit 必须串行（否则各读一份原文、后写的覆盖先写的），不同文件互不影响。
    /// 测机制本身：真并发能不能撞上看调度，拿它当断言不稳定。
    #[tokio::test]
    async fn the_file_lock_serializes_one_path_only() {
        let dir = std::env::temp_dir().join(format!("pie-test-{}-lock", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.txt");
        let b = dir.join("b.txt");
        std::fs::write(&a, "x").unwrap();
        std::fs::write(&b, "y").unwrap();

        let held = file_lock(&a).lock_owned().await;
        assert!(file_lock(&a).try_lock().is_err(), "同一路径该互斥");
        // `dir/./a.txt` 是同一个文件 —— key 走 canonicalize
        let dotted = dir.join(".").join("a.txt");
        assert!(
            file_lock(&dotted).try_lock().is_err(),
            "同一文件的两种写法该是同一把锁"
        );
        assert!(file_lock(&b).try_lock().is_ok(), "不同文件该并行");
        drop(held);
        assert!(file_lock(&a).try_lock().is_ok(), "放锁之后能拿到");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 并发改同一个文件：两个改动都要落地。回归网（没锁时不一定每次都撞上）。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_edits_to_one_file_both_land() {
        let p = tmp("concurrent.txt");
        std::fs::write(&p, "alpha\nbeta\ngamma\n").unwrap();
        let path = p.to_str().unwrap().to_string();
        let reg = Arc::new(builtin());

        let make = |old: &'static str, new: &'static str| {
            let reg = Arc::clone(&reg);
            let path = path.clone();
            tokio::spawn(async move {
                let args = json!({"path": path, "edits": [{"oldText": old, "newText": new}]});
                reg.dispatch("edit", &args, Ctx::default()).await
            })
        };
        let (a, b) = tokio::join!(make("alpha", "ALPHA"), make("gamma", "GAMMA"));
        a.unwrap().unwrap();
        b.unwrap().unwrap();

        let text = std::fs::read_to_string(&p).unwrap();
        assert!(
            text.contains("ALPHA") && text.contains("GAMMA"),
            "两个改动都该在：{text:?}"
        );
        let _ = std::fs::remove_file(&p);
    }
}
