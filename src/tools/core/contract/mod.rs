//! **一次工具调用的契约**：参数上限、执行上下文（[`Ctx`]）、正文与出参（[`ToolBody`] /
//! [`ToolOutput`] / [`Status`] / [`Attachment`]）、失败（[`ToolError`]），以及「一个工具 =
//! 一个结构体」的 [`Tool`] trait 与它的类型擦除产物（[`ToolDef`] / [`CallFn`] / [`ToolHandle`]）。
//!
//! 从 `core/mod.rs` 拆出来（那里只留门面）：注册表在 [`super::registry`]，`--tools` 的
//! spec 解析在 `crate::tools::spec`。这里只留「一次调用要过的东西」——四个工具、注册表、
//! 扩展（bin / wasm）都按它实现。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::registry::{Registry, inject_arg_defaults};
use crate::state::SessionState;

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
pub(crate) fn erased<T: Tool>(args: Value, ctx: Ctx) -> BoxFuture<ToolResult> {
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
pub(crate) fn schema_of<T: schemars::JsonSchema>() -> (String, Value) {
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
// 模块级只留这一件小事（多个工具都以它收尾）。其余辅助逻辑（图片嗅探 / 字节预算 / 头部截断 /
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

// ---------------------------------------------------------------- 类型擦除的产物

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

/// 一个**已注册工具的句柄**（[`crate::session::Session::tool`] 给的）：拿到它就能再把原来的工具调一次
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
    /// 由注册表造（[`Registry::handle`]）：定义 + 该注册项的私有默认值 + 会话的 `ctx`。
    pub(crate) fn new(
        name: String,
        description: String,
        parameters: Value,
        call: CallFn,
        defaults: toml::Table,
        ctx: Ctx,
    ) -> Self {
        Self {
            name,
            description,
            parameters,
            call,
            defaults,
            ctx,
        }
    }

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

#[cfg(test)]
mod tests;
