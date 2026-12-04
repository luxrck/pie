//! 工具层：内置 read / edit / writ / bash + 统一的「Headers\n\nBody」输出格式。
//!
//! 行为契约：
//!   - 返回文本统一为 `Headers\n\nBody`（headers 一行一个 `[...]`；body 为空则省略空行）；
//!   - 私有参数（下划线开头）不进 schema，由配置按工具名注入；
//!   - read 截断**不落盘**（内容可再生，按 offset 续读）；bash 截断**落盘**（stdout 不可再生）；
//!   - bash 必须独立进程组 + killpg（否则取消/超时会被孙进程持有的管道卡住）。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, OnceLock};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::state::SessionState;

/// 输出上限：工具的私有参数 `_max_lines` / `_max_bytes` 的形状。
///
/// 包一层是因为 `bash` / `repl` 都成对持有它，而 `fit(full, a, b)` 里两个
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
/// 四个执行器（`bash` / `repl` / bin / wasm）**共用这一个数**，别再各写一份。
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
        crate::log::warn(format!(
            "[warn] `timeout_seconds` 不是整数秒（{value}），按缺省处理"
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
///
/// **去向在产出时就定了**（工具最清楚自己这张图是给谁看的），所以用 enum 而不是 `struct + bool`：
/// 两条路要的字段本来就不同（`Canvas` 只要路径，`Model` 还要 mime / size / dim 去上传和写说明），
/// 用 struct 会逼前者填一堆占位值。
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
    /// **只给界面**（TUI 的 REPL 画布）——模型看不到。
    Canvas {
        /// 工具侧已经转存好的内容寻址副本（`files/file-<hash>.png`）
        path: PathBuf,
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
    /// 产出的图（见 [`Attachment`]）—— `Model` 那条会进请求体，`Canvas` 只给界面
    ///
    /// 只有**内置工具**造它（`read` / `repl` 在 Rust 侧直接给）。插件（`*.sh` / `*.py`）不碰这个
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

    /// 给界面的图（`Canvas` 那批）—— `TurnEvent` 只送这些（模型看不到它们）。
    pub fn canvas_images(&self) -> Vec<PathBuf> {
        self.attachments
            .iter()
            .filter_map(|a| match a {
                Attachment::Canvas { path } => Some(path.clone()),
                Attachment::Image { .. } | Attachment::File { .. } => None,
            })
            .collect()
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
                crate::log::warn(format!(
                    "[warn] {}: meta 里的 `{key}` 是宿主保留键，已忽略",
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

fn err<T>(msg: impl Into<String>) -> Result<T, ToolError> {
    Err(ToolError(msg.into()))
}

/// 工具分发返回的 future：装箱，好让注册表按名字动态分发。
///
/// 没有借用参数（参数是 `Value`、`self` 按值传）→ 是 `'static`，生命周期一下子简单了。
pub type BoxFuture<T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send>>;

//
// ---------------------------------------------------------------- 工具上下文

/// 一次（或几次）read 留下的痕迹：整文件内容 hash + **读过的行区间**（1 起、闭区间）。
#[derive(Clone)]
struct ReadMark {
    hash: String,
    /// 读过的行区间（合并过的）。文件一变就清空 —— 旧范围对新内容没意义。
    ranges: Vec<(usize, usize)>,
}

/// 会话级的 **read 快照**：绝对路径 → [`ReadMark`]（只存 hash 与行号，**不存内容**）。
///
/// 只服务一件事：`edit` 在 `oldText` 找不到时区分「你抄错了」与「**你手上那份是旧的**」——
/// 后者工具自己看不出来（它无状态，只认磁盘上的当前内容），而那是 `not_found` 的主要成因。
/// 行区间是后加的：实测失败里 34% 是「本会话压根没读过这个文件」、有 read 的那批里 77% 只
/// **局部读**过 —— 光说「文件变了」不够，得把「你读过的是哪几行」摆出来。
#[derive(Default)]
struct ReadSnapshots(std::sync::Mutex<HashMap<PathBuf, ReadMark>>);

impl ReadSnapshots {
    /// 记一笔：`hash` 是**整文件**内容的 id（流式算的，见 [`TextScan`]），`lines` 是这次实际
    /// 读到的行区间。
    fn record(&self, path: &Path, hash: String, lines: (usize, usize)) {
        let mut map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let mark = map.entry(snapshot_key(path)).or_insert_with(|| ReadMark {
            hash: hash.clone(),
            ranges: Vec::new(),
        });
        if mark.hash != hash {
            // 文件变了：旧的行号对新内容没意义
            mark.hash = hash;
            mark.ranges.clear();
        }
        // 插入并按需合并（相邻 / 重叠都并 —— 多次局部 read 会拼成几段）
        mark.ranges.push(lines);
        mark.ranges.sort_unstable();
        let mut merged: Vec<(usize, usize)> = Vec::with_capacity(mark.ranges.len());
        for &(s, e) in mark.ranges.iter() {
            match merged.last_mut() {
                Some(last) if s <= last.1 + 1 => last.1 = last.1.max(e),
                _ => merged.push((s, e)),
            }
        }
        mark.ranges = merged;
    }

    /// 上次读到的是哪一份？`None` = 本次会话还没读过它。
    fn last(&self, path: &Path) -> Option<ReadMark> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&snapshot_key(path))
            .cloned()
    }
}

/// 快照表的键：尽量用绝对路径 —— 同一个文件被「相对路径 read、绝对路径 edit」提到时也要对得上。
fn snapshot_key(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// 工具 / 扩展的执行上下文。
///
/// 一个类型同时服务**内置工具**与**扩展**（`docs/wasm-extension.md §3`）：不再拆成
/// `ExtensionContext` / `ExtensionToolContext` / `ExtensionCommandContext` 三层 —— wasm 边界
/// 本来就是运行时校验，编译期分层对 guest 没有约束力，反而污染所有签名。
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
    /// 本会话的**会话文件**路径（活的 `session.jsonl`，每事件落盘）；临时会话 / 还没写过消息 → `None`。
    /// `repl` 把它交给解释器（`PIE_TRANSCRIPT`），于是 `history()` 能把历史当数据查。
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
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionView {
    /// 会话 id = 会话目录名（`config::name_of`）。
    pub id: String,
    /// 会话目录（临时会话也有）。
    pub path: PathBuf,
    /// 进程 cwd（`$PWD`；pie 没有 `--cwd`）。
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

impl Ctx {
    pub fn with_cancel(
        cancel: crate::cancel::Cancel,
        storage: crate::config::Storage,
        state: Arc<SessionState>,
    ) -> Self {
        Self {
            cancel: Some(cancel),
            storage,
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

    /// 带上转录快照路径（`repl` 的 `history()` 读它）。
    /// 本会话的**会话文件**（= 转录；`repl` 把它当 `PIE_TRANSCRIPT`）。`None` = 没有（临时会话）。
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
fn head_prefix(out: &str, max_lines: Option<i64>, max_bytes: Option<i64>) -> Option<String> {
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

// ---------------------------------------------------------------- 工具实现
//
// 每个工具**自包含**：只服务它自己的逻辑都写在各自的 `impl Tool` 里，不再往模块级抛小函数。

/// 读取文件内容：文本按 UTF-8 全文或 offset（1 起）/ limit 分页读取。
// 结构体即参数：doc 注释 → 参数描述，非 `Option` 即必填，`#[schemars(skip)]` 的是私有参数。
// ⚠ 结构体 doc 的**首行**就是发给模型的工具描述（schemars 把 doc 挂到 schema 根上），
// 所以额外的说明必须写成普通注释，否则会被拼进 description —— 要写多行描述就用
// `#[schemars(description = …)]` 显式给（它盖掉 doc，见下面的 `Edit`）。
#[derive(Deserialize, JsonSchema)]
#[schemars(
    description = "读取文件内容（UTF-8）：默认整份读回（大文件有兜底上限：2000 行 / 128 KiB）；超限只给开头，并在头区给 `lines` / `total` / `next`（`next` 就是继续读的 offset；内容可再生，不落盘）。\n读取图片（PNG / JPEG / GIF / WebP / BMP）时返回图像引用，图片内容会作为多模态图像消息随对话发送给模型（offset / limit 对图片无效）。\n读取文档（PDF / Word / PowerPoint / Excel / EPUB / MOBI）时内容会先解析或转成 Markdown 再随对话发送给模型（offset / limit 无效；没开文档投递时只报大小）。\n其他二进制只报大小。"
)]
pub struct Read {
    /// Path to the file to read (relative or absolute)
    pub path: String,
    /// Line number to start reading from (1-indexed); text files only, ignored for images
    pub offset: Option<usize>,
    /// Maximum number of lines to read; text files only, ignored for images
    pub limit: Option<usize>,
    /// 私有参数：由配置注入，不进 schema（容量/行号都是非负量 → 直接用 `usize`）
    #[schemars(skip)]
    pub _max_lines: Option<usize>,
    #[schemars(skip)]
    pub _max_bytes: Option<usize>,
    #[schemars(skip)]
    pub _max_image_bytes: Option<usize>,
    /// 能不能真的把附件送到服务端（看 `[files] api`）。
    #[schemars(skip)]
    pub _files_api: Option<bool>,
    /// 文档投不投 / 怎么解析：`off` / `text_recognition` / `rich_layout_recognition`。
    #[schemars(skip)]
    pub _document_purpose: Option<String>,
    /// 要解析的文档（PDF / Office）单文件上限（服务端 100 MiB）。
    #[schemars(skip)]
    pub _max_document_bytes: Option<usize>,
    /// 纯文本以外的数据文档（表格 / 电子书）单文件上限（服务端 32 MiB）。
    #[schemars(skip)]
    pub _max_data_bytes: Option<usize>,
}

impl Read {
    /// 文本正文的**行数兜底上限**：`[tools.read] _max_lines` 没配时用它。
    ///
    /// 为什么要有兜底（原本默认是 `None` = 不设上限）：不设上限时读一个几十 MB 的日志 /
    /// 单行 dump，整份内容就进了**一条** tool 消息，之后每个请求都重发它 → 网关（openresty 的
    /// `client_max_body_size`）直接 413，而且压不动（水位只认 API 上报的 `prompt_tokens`，
    /// 413 没有 usage）。
    ///
    /// 取 [`DYNAMIC_LIMITS`] 那一档（2000 行 / 128 KiB）：整个工具层就一个天花板，只有 `bash`
    /// 更紧（1000 行 —— 它的命令重跑一次就有）。read 撞上限**零损失**：内容可再生、不落盘，
    /// 头区的 `next` 直接就是续读的 offset。
    ///
    /// 兜底写在**工具里**而不是 [`crate::config::Config::tool_defaults`]：它是「一条 tool
    /// 消息不许比这更大」的硬天花板，`Registry`（SDK / wasm 的 `call-tool` / 单测）不经过配置
    /// 也得守着；配置只能在这里**覆盖**它（`0` 在参数校验里就被拒了，所以「关掉」得写个大数）。
    const DEFAULT_MAX_LINES: usize = 2000;

    /// 文本正文的**字节**兜底上限（128 KiB，同 [`DYNAMIC_LIMITS`]）：理由同上。
    /// 单行超长（minified js/json / 一整段 base64）也受限 —— 一行都装不下时行内切到预算处。
    const DEFAULT_MAX_BYTES: usize = 128 * 1024;
}

/// 一次流式扫的结果。
struct Scan {
    total: usize,
    /// 窗口里的行（已剥掉行尾 `\r` / `\n`）
    lines: Vec<String>,
    /// 首行超预算时：`(正文留了几个字节, 这一行本身多少字节)`
    cut: Option<(usize, usize)>,
    /// 整文件内容的 id（流式算的，与 `config::hash_id(全文)` 逐字相同）
    hash: String,
}

/// 流式按行扫一个文件：**内存 O(窗口)**，不是 O(文件)。
///
/// `read` 只要三样东西：从第 `start` 行起的若干行正文、`total` 行数、整文件内容的 hash
/// （`edit` 靠它判断「文件在我读完之后变没变」）。`read_to_string` + `lines()` 会为了这三样把
/// 整份文件拉进内存（一个 500 MB 的日志也一样，还要再叠一份行索引），所以这里逐块读 64 KiB
/// 缓冲区，边扫边分三件事：
///
/// - **窗口外**的行只数字节/行数，一个字节都不留；
/// - **窗口内**整行装得下就整行留；第一行就超预算时按字符边界切出前 `max_bytes` 字节（与
///   `read` 的「行内切」语义一致），之后不再留行 —— 但**仍然扫到 EOF**（`total` 要精确、
///   hash 要覆盖整份）；
/// - 任何一行都**不会整行驻留**：超长行最多存 `max_bytes + 4` 字节（切点一定在预算内）。
///
/// UTF-8 也在这里增量校验（与 `read_to_string` 同口径：任何一处非法 → 整份当二进制）。
/// `total` 保持**精确**是刻意的：多扫一遍顺序 I/O 换掉「整份驻留」，也是 `../pi`
/// （`selectLinesFromStream`）的同一个取舍。
struct TextScan {
    file: std::fs::File,
    start: usize,
    max_lines: usize,
    max_bytes: usize,
    /// 下一行的 0 起下标
    index: usize,
    lines: Vec<String>,
    /// 已留行的字节数（每行算 `len + 1`，与旧口径一致）
    kept: usize,
    /// 窗口已满：后面只数行 / 算 hash
    full: bool,
    cut: Option<(usize, usize)>,
    /// 当前行（只在可能进窗口时装；最多 `max_bytes + 4` 字节）
    line: Vec<u8>,
    /// 当前行累计字节数（含 `\r`，不含 `\n`）
    line_bytes: usize,
    /// 当前行最后一个字节（判行尾 `\r` 用；不装的时候也得知道）
    last: Option<u8>,
    /// 这一行要不要装
    store: bool,
    /// 增量 UTF-8 校验的尾巴：上一块尾部被切断的多字节字符
    tail: Vec<u8>,
    hasher: crate::config::Hasher,
}

impl TextScan {
    /// 打开并扫完。`Ok(None)` = 不是合法 UTF-8（调用方按「二进制文件」回）。
    fn open(
        path: &Path,
        start: usize,
        max_lines: usize,
        max_bytes: usize,
    ) -> std::io::Result<Option<Scan>> {
        let mut scan = Self {
            file: std::fs::File::open(path)?,
            start,
            max_lines,
            max_bytes,
            index: 0,
            lines: Vec::new(),
            kept: 0,
            full: max_lines == 0,
            cut: None,
            line: Vec::new(),
            line_bytes: 0,
            last: None,
            store: false,
            tail: Vec::new(),
            hasher: crate::config::content_hasher(),
        };
        scan.store = scan.want_line();
        scan.run()
    }

    /// 当前这一行要不要装进缓冲（窗口内、窗口还没满）。
    fn want_line(&self) -> bool {
        !self.full
            && self.cut.is_none()
            && self.index >= self.start
            && self.lines.len() < self.max_lines
    }

    fn run(mut self) -> std::io::Result<Option<Scan>> {
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = std::io::Read::read(&mut self.file, &mut buf)?;
            if n == 0 {
                break;
            }
            let chunk = &buf[..n];
            if !self.check_utf8(chunk) {
                return Ok(None);
            }
            sha2::Digest::update(&mut self.hasher, chunk);
            self.feed(chunk);
        }
        // 尾部还挂着半截多字节字符 = 非法 UTF-8（`read_to_string` 同样会失败）
        if !self.tail.is_empty() {
            return Ok(None);
        }
        // 最后一行没有 `\n` 收尾：还没结算
        if self.line_bytes > 0 {
            self.finish_line(false);
        }
        Ok(Some(Scan {
            total: self.index,
            lines: self.lines,
            cut: self.cut,
            hash: crate::config::finish_hash(self.hasher),
        }))
    }

    /// 增量 UTF-8 校验：上一块尾部被切断的多字节字符留到下一块一起验。
    fn check_utf8(&mut self, chunk: &[u8]) -> bool {
        let joined;
        let bytes: &[u8] = if self.tail.is_empty() {
            chunk
        } else {
            joined = [self.tail.as_slice(), chunk].concat();
            &joined
        };
        match std::str::from_utf8(bytes) {
            Ok(_) => {
                self.tail.clear();
                true
            }
            // `error_len() == None` = 只是尾部不完整（多字节字符被块边界切开）→ 留到下一块
            Err(e) if e.error_len().is_none() => {
                self.tail.clear();
                self.tail.extend_from_slice(&bytes[e.valid_up_to()..]);
                true
            }
            Err(_) => false,
        }
    }

    /// 一块字节 → 一行行（末段可能没结束，留给下一块）。
    fn feed(&mut self, chunk: &[u8]) {
        let mut pos = 0usize;
        while pos < chunk.len() {
            match chunk[pos..].iter().position(|&b| b == b'\n') {
                Some(i) => {
                    let at = pos + i;
                    self.seg(&chunk[pos..at], true);
                    pos = at + 1;
                }
                None => {
                    self.seg(&chunk[pos..], false);
                    pos = chunk.len();
                }
            }
        }
    }

    /// 喂一段（同一行内的连续字节）；`terminated` = 这一段的末字节是 `\n`。
    fn seg(&mut self, seg: &[u8], terminated: bool) {
        self.line_bytes += seg.len();
        if let Some(&b) = seg.last() {
            self.last = Some(b);
        }
        if self.store && !seg.is_empty() {
            // 只装到 `max_bytes + 4`：切点一定落在预算以内，再多也用不上
            let cap = self.max_bytes.saturating_add(4);
            if self.line.len() < cap {
                let room = cap - self.line.len();
                let take = room.min(seg.len());
                self.line.extend_from_slice(&seg[..take]);
            }
        }
        if terminated {
            self.finish_line(true);
        }
    }

    /// 一行结束：决定留不留、留多少，然后清掉行状态。
    fn finish_line(&mut self, terminated: bool) {
        // 行尾 `\r`：与 `str::lines()` 一致 —— **只有被 `\n` 终止的**才剥（EOF 的最后一行不剥）
        let strip_cr = terminated && self.line_bytes > 0 && self.last == Some(b'\r');
        let len = self.line_bytes - usize::from(strip_cr);
        if self.store && self.kept + len < self.max_bytes {
            let text = self.decode(len);
            self.lines.push(text);
            self.kept += len + 1;
        } else if self.store && self.lines.is_empty() {
            // 第一行本身就超预算 → 行内切到预算处（退到字符边界）
            let text = self.decode(self.max_bytes.min(len));
            self.cut = Some((text.len(), len));
            self.lines.push(text);
            self.full = true;
        } else if self.store {
            self.full = true; // 装不下且已经有行了：到此为止（后面只数行 / 算 hash）
        }
        if self.lines.len() >= self.max_lines {
            self.full = true;
        }
        self.index += 1;
        self.line.clear();
        self.line_bytes = 0;
        self.last = None;
        self.store = self.want_line();
    }

    /// 取当前行的前 `upto` 字节（整份已验过 UTF-8，这里只需退回字符边界）。
    fn decode(&self, upto: usize) -> String {
        let bytes = &self.line[..upto.min(self.line.len())];
        match std::str::from_utf8(bytes) {
            Ok(s) => s.to_string(),
            Err(e) => String::from_utf8_lossy(&bytes[..e.valid_up_to()]).into_owned(),
        }
    }
}

impl Tool for Read {
    async fn call(self, ctx: Ctx) -> ToolResult {
        // 嗅探只需文件开头这一小段（魔数 + 文件头里的尺寸，不解码全图）
        const READ_HEAD_BYTES: usize = 65_536;

        let Self {
            path,
            offset,
            limit,
            _max_lines,
            _max_bytes,
            _max_image_bytes,
            _files_api,
            _document_purpose,
            _max_document_bytes,
            _max_data_bytes,
        } = self;
        let p = Path::new(&path);
        if !p.exists() {
            return err(format!("文件不存在: {path}"));
        }
        let head = match std::fs::File::open(p).and_then(|mut f| {
            use std::io::Read;
            let mut buf = vec![0u8; READ_HEAD_BYTES];
            let n = f.read(&mut buf)?;
            buf.truncate(n);
            Ok(buf)
        }) {
            Ok(h) => h,
            Err(e) => return err(format!("无法读取 {path}: {e}")),
        };

        // —— 图片识别：魔数嗅探 + 读头部拿尺寸（**不解码全图**）——
        // 就地写在 call 里：只有 read 用得上（原来是模块级的 `probe_image`）。
        // 用 `image` crate 而不是手写解析——PNG/GIF/BMP 的头、JPEG 的 SOF 段扫描、WebP 的
        // VP8X/VP8/VP8L 三个变体，手写一遍就是几十行容易悄悄出错的位运算（progressive JPEG、
        // 带 EXIF 的 JPEG 都是坑）。实测两者在 Pillow 生成的真图上结果完全一致。
        // ⚠ `guess_format` 的魔数表比这里宽：**即使没开 tiff/ico 的 feature，它照样认出
        // TIFF/ICO**（只是解码器不可用）。所以必须过白名单——只有
        // PNG/JPEG/GIF/WebP/BMP 当图片，其余的仍走文本/二进制分支。
        let image_info = image::guess_format(&head).ok().and_then(|format| {
            let mime = match format {
                image::ImageFormat::Png => "image/png",
                image::ImageFormat::Jpeg => "image/jpeg",
                image::ImageFormat::Gif => "image/gif",
                image::ImageFormat::WebP => "image/webp",
                image::ImageFormat::Bmp => "image/bmp",
                _ => return None, // 魔数认得但不在白名单（TIFF/ICO…）→ 当文本/二进制文件
            };
            // 只读头部、不分配整张图；读不出来也只是少个 dim（尺寸仅供描述，不因它报错）
            let dim =
                image::ImageReader::with_format(std::io::Cursor::new(head.as_slice()), format)
                    .into_dimensions()
                    .ok()
                    .map(|(w, h)| (u64::from(w), u64::from(h)));
            Some((mime, dim))
        });
        if let Some((mime, dim)) = image_info {
            let size = p.metadata().map(|m| m.len()).unwrap_or(0);
            if let Some(max) = _max_image_bytes
                && max > 0
                && size > max as u64
            {
                return err(format!(
                    "图片过大（{size} 字节 > {max} 上限），无法内联发送给模型；请先压缩/裁剪该图片再读取"
                ));
            }
            // 头区只放元数据（`docs/header-protocol.md` §3：`image` / `mime` / `size` / `dim`），
            // 正文留一句人话：内联超限、上传失败时**图根本不在请求里**，
            // 模型只能靠这句话知道“有一张图被读过，但这次看不到”。
            let mut headers = Header::new();
            headers.push(("image".into(), json!(path)));
            headers.push(("mime".into(), json!(mime)));
            headers.push(("size".into(), json!(size)));
            if let Some((w, h)) = dim {
                headers.push(("dim".into(), json!(format!("{w}x{h}"))));
            }
            // 元数据与结构化附件用**同一份数据**拼（不用事后从文本里嗅探回来）。
            // 投不投是 `Session::settle_output` 的事（`[files] api` / `image_fallback`）——
            // 这里只说实话：看不到内容，说明那次没能投递。
            let note = "已读取图片（数据会随本次请求一起发送；看不到内容说明这次没能投递）";
            return Ok(ToolOutput {
                headers,
                body: ToolBody {
                    content: note.to_string(),
                    spill: None,
                },
                attachments: vec![Attachment::Image {
                    path: PathBuf::from(&path),
                    mime: mime.to_string(),
                    size,
                    dim,
                }],
                status: Status::Success,
            });
        }

        // —— 文档（PDF / Office / 表格 / 电子书）：交给 Files API 解析或转 Markdown ——
        //
        // 为什么放在图片之后：`%PDF-` 不会被图片魔数认成图，但反过来（一个叫 `.pdf` 的 png）
        // 让图片优先更安全。判定只靠扩展名（pdf 另有魔数兜底），zip 家族不去解包。
        // 文档与图片同档：**不注册 ReadSnapshots**（那是 `edit` 的前提，而文档改不了）。
        let ext = p
            .extension()
            .map(|e| format!(".{}", e.to_string_lossy().to_ascii_lowercase()))
            .unwrap_or_default();
        let doc = match crate::config::doc_kind(&ext) {
            Some(kind) => Some(kind),
            // 扩展名被改过的 pdf：魔数还认得
            None if head.starts_with(b"%PDF-") => Some(crate::config::DocKind::Parsed),
            None => None,
        };
        if let Some(kind) = doc {
            let size = p.metadata().map(|m| m.len()).unwrap_or(0);
            let mime = crate::config::mime_of_ext(&ext).unwrap_or("application/octet-stream");
            let mut headers = Header::new();
            headers.push(("file".into(), json!(path)));
            headers.push(("mime".into(), json!(mime)));
            headers.push(("size".into(), json!(size)));
            // 服务端硬限制：要解析的 100 MiB，表格/电子书 32 MiB（文档页 1000 页 / 解析 120s 客户端预判不了，靠服务端报错）
            let cap = match kind {
                crate::config::DocKind::Parsed => _max_document_bytes,
                crate::config::DocKind::Data => _max_data_bytes,
            };
            if let Some(max) = cap
                && max > 0
                && size > max as u64
            {
                return err(format!(
                    "文档过大（{size} 字节 > {max} 上限），服务端不会接"
                ));
            }
            // 投不投：能上报件（api + 模型吃 `file` 块）且文档开关不是 `off`
            let configured = _document_purpose.as_deref().unwrap_or("off");
            let purpose = if _files_api == Some(false) || configured == "off" {
                None
            } else if kind == crate::config::DocKind::Data {
                Some(crate::llm::Purpose::UserData)
            } else if configured == "rich_layout_recognition" {
                Some(crate::llm::Purpose::RichLayoutRecognition)
            } else {
                Some(crate::llm::Purpose::TextRecognition)
            };
            let Some(purpose) = purpose else {
                headers.push(("purpose".into(), json!("off")));
                return Ok(ToolOutput {
                    headers,
                    body: ToolBody {
                        content: "已读取文档（文档投递关着：`[files] purpose = off` 或当前模型不吃 `file` 块，内容不会发给模型）"
                            .to_string(),
                        spill: None,
                    },
                    attachments: Vec::new(),
                    status: Status::Success,
                });
            };
            headers.push(("purpose".into(), json!(purpose.as_str())));
            return Ok(ToolOutput {
                headers,
                body: ToolBody {
                    content: "已读取文档（内容会随本次请求一起发送；看不到说明这次没能投递）"
                        .to_string(),
                    spill: None,
                },
                attachments: vec![Attachment::File {
                    path: PathBuf::from(&path),
                    mime: mime.to_string(),
                    size,
                    purpose,
                }],
                status: Status::Success,
            });
        }

        // 参数校验（与 `total` 无关的那几条先做，别为一个必错的调用把整份文件扫一遍）
        if let Some(l) = limit
            && l == 0
        {
            return err(format!("limit 无效: {l}（必须为正整数）"));
        }
        for (label, v) in [("_max_lines", _max_lines), ("_max_bytes", _max_bytes)] {
            if let Some(v) = v
                && v == 0
            {
                return err(format!("{label} 无效: {v}（必须为正整数或 None）"));
            }
        }
        // 兜底：配置没配就取默认（`0` 已被上面拒掉，所以这里只会是 `None`）
        let _max_lines = _max_lines.unwrap_or(Self::DEFAULT_MAX_LINES);
        let _max_bytes = _max_bytes.unwrap_or(Self::DEFAULT_MAX_BYTES);
        let start = offset.unwrap_or(1).saturating_sub(1);

        // 文本：**流式按行扫**（见 [`TextScan`]）——内存只跟窗口走，不跟文件大小走。
        // 非 UTF-8 / 打不开一律按「二进制文件」回（与以前 `read_to_string` 的口径一致）。
        let scanned = match TextScan::open(
            p,
            start,
            _max_lines.min(limit.unwrap_or(usize::MAX)),
            _max_bytes,
        ) {
            Ok(Some(scan)) => scan,
            Ok(None) => {
                let size = p.metadata().map(|m| m.len()).unwrap_or(0);
                return Ok(ToolOutput {
                    headers: vec![("bytes".into(), json!(size))],
                    body: ToolBody {
                        content: "二进制文件，无法按文本读取".to_string(),
                        spill: None,
                    },
                    attachments: Vec::new(),
                    status: Status::Success,
                });
            }
            Err(e) => return err(format!("无法读取 {path}: {e}")),
        };
        let total = scanned.total;
        if let Some(o) = offset
            && (o == 0 || o > total)
        {
            return err(format!("offset 无效: {o}（文件共 {total} 行）"));
        }
        let mut want = total - start;
        if let Some(l) = limit {
            want = want.min(l);
        }
        let picked = scanned.lines;
        // 记一笔快照（**整文件** hash + 这次读到的行区间）：`edit` 靠它区分「抄错了 / 手里那份
        // 是旧的 / 压根没读过这一段」。hash 是扫的时候顺手算的，不额外过一遍文件。
        ctx.state.get_or_init(ReadSnapshots::default).record(
            p,
            scanned.hash,
            (start + 1, start + picked.len()),
        );
        let omitted = want - picked.len();

        let mut body = picked.join("\n");
        if let Some((end, full_line)) = scanned.cut {
            // 半行**必须说出来**：不说模型会当这一行就这么长（还会照抄进 `edit` 的 oldText）。
            // 行区间已经算作读过，`next` 跳过这一行的剩下部分。
            body.push_str(&format!(
                "\n…（第 {} 行共 {} 字节，超过单次读取的字节上限，只显示前 {end} 字节；\
                 整行请用 bash 的 `head -c` / `cut -c` 取）",
                start + 1,
                full_line,
            ));
        }
        let mut headers = Header::new();
        headers.push((
            "lines".into(),
            json!(format!("{}-{}", start + 1, start + picked.len())),
        ));
        headers.push(("total".into(), json!(total)));
        if omitted > 0 {
            // 不落盘：read 的内容可再生（原文件还在），续读拿到的是完整内容。
            headers.push(("next".into(), json!(start + picked.len() + 1)));
        }
        Ok(ToolOutput {
            headers,
            body: ToolBody {
                content: body,
                spill: None,
            },
            attachments: Vec::new(),
            status: Status::Success,
        })
    }
}

/// 剥 UTF-8 BOM：返回 `(BOM, 剩下的正文)`。
///
/// 模型看不见 BOM，照抄下来的 `oldText` 也不会带它 —— 所以 `edit` 匹配前必须剥掉，写回时原样加回
/// （否则整个文件的第一行永远改不动）。
fn split_bom(s: &str) -> (&str, &str) {
    match s.strip_prefix('\u{feff}') {
        Some(rest) => ("\u{feff}", rest),
        None => ("", s),
    }
}

/// CRLF → LF（只折 `\r\n`；孤立 `\r` 是另一种历史行尾，原样留着）。
///
/// 为什么要折：`read` 用 `lines()` 显示，`\r\n` 在模型眼里就是 `\n`，它照抄的 `oldText` 里只有
/// `\n` —— 不折的话「跨行的 oldText」在 CRLF 文件上**必然找不到**。写回时靠 [`splice_text`] 还
/// 原每一行自己的行尾。
fn normalize_to_lf(s: &str) -> std::borrow::Cow<'_, str> {
    if s.contains("\r\n") {
        std::borrow::Cow::Owned(s.replace("\r\n", "\n"))
    } else {
        std::borrow::Cow::Borrowed(s)
    }
}

/// 把替换（**LF 坐标**）拼回原文。
///
/// 没有 `\r` 的文件走逐字节直拼（与以前逐字一致）；含 `\r` 的（CRLF / 混行尾）先把偏移映回原文、
/// 再把 `new` 里的 `\n` 换成**匹配处那一行自己的**行尾 —— 没动到的行保持原样，不会把整个文件的
/// CRLF 悄悄洗成 LF。
fn splice_text(original: &str, replacements: &[(usize, usize, String)], order: &[usize]) -> String {
    if !original.contains('\r') {
        let mut out = String::with_capacity(original.len());
        let mut pos = 0usize;
        for &k in order {
            let (start, end, new) = &replacements[k];
            out.push_str(&original[pos..*start]);
            out.push_str(new);
            pos = *end;
        }
        out.push_str(&original[pos..]);
        return out;
    }
    // 归一化坐标 p → 原文坐标：它前面的每个 CRLF 在归一化里都少 1 字节
    let crlf: Vec<usize> = original.match_indices("\r\n").map(|(i, _)| i).collect();
    let to_original = |p: usize| -> usize {
        let before = crlf
            .iter()
            .enumerate()
            .take_while(|&(k, off)| off - k < p)
            .count();
        p + before
    };
    let mut out = String::with_capacity(original.len());
    let mut pos = 0usize;
    let mut ends_with_cr = false;
    let push = |out: &mut String, part: &str, ends_with_cr: &mut bool| {
        if part.is_empty() {
            return;
        }
        // 接缝：上段以孤立的 `\r` 结尾、下段以 `\n` 开头时插一个 `\n`，否则两者并成 CRLF
        // （等于把一个 CR 行尾悄悄改成了 CRLF）。
        if *ends_with_cr && part.starts_with('\n') {
            out.push('\n');
        }
        out.push_str(part);
        *ends_with_cr = part.ends_with('\r');
    };
    for &k in order {
        let (start, end, new) = &replacements[k];
        let start = to_original(*start);
        let end = to_original(*end);
        push(&mut out, &original[pos..start], &mut ends_with_cr);
        let text = match line_ending_at(original, start) {
            "\n" => new.clone(),
            ending => new.replace('\n', ending),
        };
        push(&mut out, &text, &mut ends_with_cr);
        pos = end;
    }
    push(&mut out, &original[pos..], &mut ends_with_cr);
    out
}

/// `offset` 所在那一行的行尾（`\r\n` / `\n`）；最后一行没终止就跟上一行的行尾。
fn line_ending_at(s: &str, offset: usize) -> &'static str {
    match s[offset..].find('\n') {
        Some(i) => {
            let bytes = s.as_bytes();
            if i > 0 && bytes[offset + i - 1] == b'\r' {
                "\r\n"
            } else {
                "\n"
            }
        }
        None if s[..offset].contains("\r\n") => "\r\n",
        None => "\n",
    }
}

/// 按**真实路径**串行化「读-改-写」。
///
/// 一批 tool_calls 是并发跑的（`parallel_tools` 默认开）：两条改同一文件的调用会各自读到
/// **同一份原文**，后写的把先写的安静地覆盖掉 —— 两边还都报成功。不同文件照样并行。
///
/// key 取 `canonicalize`（`a.txt` / `./a.txt` / 软链是同一个文件）；文件还不存在时取
/// 「父目录的真实路径 + 文件名」，所以 `writ`（先建文件）与 `edit`（后改它）用的是同一把锁。
fn file_lock(path: &Path) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>> = OnceLock::new();
    let mut map = LOCKS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    Arc::clone(
        map.entry(lock_key(path))
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
    )
}

/// [`file_lock`] 的 key：能 `canonicalize` 就用它，否则「真实的父目录 + 文件名」。
fn lock_key(path: &Path) -> PathBuf {
    if let Ok(real) = std::fs::canonicalize(path) {
        return real;
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    match (std::fs::canonicalize(parent), path.file_name()) {
        (Ok(dir), Some(name)) => dir.join(name),
        _ => path.to_path_buf(),
    }
}

// ⚠ 工具描述（`function.description`）**不能**只靠 doc 注释：schemars 会把 doc 里的单换行
// 合并成空格（`merge_description_lines`），而这里要多行 —— 用下面的
// `#[schemars(description = ...)]` 显式给。
#[derive(Deserialize, JsonSchema)]
#[schemars(description = "一次调用做多个精确替换。\n\n\
**匹配规则**：每个 `oldText` 默认要求**在原文中恰好命中 1 处**；所有 edits 都基于**同一份原文**匹配，不是逐条叠加。\n\n\
要**全量替换**（改名 / 统一格式）给那条加 `all: true`；要**正则**加 `regex: true`（支持环视 / 反向引用）—— 两者的细节、上限与陷阱见字段说明。\n\n\
**编辑纪律**（不做很容易白花一次往返）：\n\
- **改前先 read 你要改的那一段**：oldText 从**最近一次** read 的输出里整段复制（含缩进与空行），别凭记忆写；\n\
- oldText 多带几行上下文（**至少 3 行**），别用单行或高重复片段（`}`、`return …`、表格行）—— 命中多次时会把每一处的行号与上下文列出来；\n\
- 同一次调用的多条 edits **互不依赖**：不能引用另一条 edit 的新文本（要级联就分两次调用）；\n\
- **任何一条不成立，整次调用什么都不写入**（原子）→ 重新 read 再改，不要接着用旧内容；\n\
- 改动较大或相邻，就用**一条** edit 覆盖整块，不要拆成多条挨着的 edits。\n\n\
oldText 找不到 / 命中多处 **不算工具故障**（头区是 `replaced: 0` + `applied: false`，不是 `status: failed`）：\n\
正文先说“没有写入任何内容”，再给「原文里最接近的位置 + unified diff」\n\
（`-` 是你写的、`+` 是原文实际内容，`@@` 第二个行号是原文行号）和下一步提示 ——\n\
照 `+` 侧原样重抄（或加长锢点 / 加 `\"all\": true` / 拆成两次调用）再试一次就行。")]
pub struct Edit {
    /// Path to the file to edit (relative or absolute)
    pub path: String,
    /// One or more targeted replacements. Each edit is matched against the original file, not incrementally. Do not include overlapping or nested edits. If two changes touch the same block or nearby lines, merge them into one edit instead.
    #[serde(deserialize_with = "deserialize_edits")]
    pub edits: Vec<EditOp>,
}

// `edits` 数组的元素。**故意不加 doc 注释**：`items` 不该带 description，
// 而 schemars 会把结构体 doc 填上去。
#[derive(Deserialize, JsonSchema)]
#[allow(non_snake_case)]
pub struct EditOp {
    /// Exact text for one targeted replacement. By default it must be **unique** in the original file; set `all: true` to replace **every** occurrence (still at least one). Must not overlap any other edits[].oldText in the same call.
    pub oldText: String,
    /// Replacement text for this targeted edit.
    pub newText: String,
    /// 把 `oldText` 的**每一处**都替换掉（默认要求唯一；`all` 时至少命中一次，返回的 `replaced` 是**实际替换处数**）。
    /// 仅在确实要「全量改名」时用；命中过多（> 500 处）会被拒绝，改用 `writ` 或更长的锚点。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub all: bool,
    /// 把 `oldText` 当**正则**（默认仍是字面匹配）。`newText` 里 `$1`/`${name}` 取捕获组、`$$` 是字面 `$`。
    /// 默认不跨行（`.` 不匹配换行）：跨行加 `(?s)`，按行锚点用 `(?m)`。零宽匹配会被拒。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub regex: bool,
}

/// `edits` 的反序列化：**接受模型常发错的两种形状**。
///
/// 实测（pi 的 `prepareEditArguments` 里点名过 Opus 4.6 / GLM-5.1）：有的模型把整个 `edits`
/// 发成一个 JSON **字符串**，有的直接发**单个对象**而不是单元素数组。两种都修掉 ——
/// 报「参数解析失败」白花一次往返，而意图是明确的。
fn deserialize_edits<'de, D>(deserializer: D) -> Result<Vec<EditOp>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error as _;
    let raw = Value::deserialize(deserializer)?;
    let raw = match raw {
        Value::String(text) => serde_json::from_str(&text).map_err(D::Error::custom)?,
        other => other,
    };
    let array = match raw {
        Value::Array(_) => raw,
        Value::Object(_) => Value::Array(vec![raw]),
        other => {
            return Err(D::Error::custom(format!(
                "edits 必须是数组（收到 {}）",
                match other {
                    Value::Null => "null",
                    Value::Bool(_) => "布尔",
                    Value::Number(_) => "数字",
                    _ => "未知",
                }
            )));
        }
    };
    serde_json::from_value(array).map_err(D::Error::custom)
}

/// 把**可兼容的重叠** ops 合并（git merge 语义：重叠区两边都保持原文 → 不冲突）。
///
/// 每个 op 用「公共前/后缀」拆成三段：`[保持的前缀][改动][保持的后缀]`。
/// 两个 op 若**改动区间**（在原文坐标里）不相交，就一定能合：把并集区间里各自那段换掉即可。
/// 若改动区间相交 → 真的是同一处被两种方式改过，报冲突（交给 `problems`）。
fn merge_compatible(
    content: &str,
    replacements: &mut Vec<(usize, usize, String)>,
    labels: &mut Vec<String>,
) {
    // (op 下标, 改动区间 in 原文, 改动后的文本)
    loop {
        let mut merged_any = false;
        let n = replacements.len();
        'outer: for i in 0..n {
            for j in (i + 1)..n {
                let (si, ei, _) = replacements[i];
                let (sj, ej, _) = replacements[j];
                if sj >= ei || si >= ej {
                    continue; // 不相交
                }
                let a = changed_span(content, &replacements[i]);
                let b = changed_span(content, &replacements[j]);
                if a.0 < b.1 && b.0 < a.1 {
                    // 改动区间相交 → 冲突（这里不 push，交给外层统一报，避免重复）
                    continue;
                }
                // 兼容：按改动位置把并集区间重建
                let (start, end) = (si.min(sj), ei.max(ej));
                let mut chunks = vec![a, b];
                chunks.sort_by_key(|c| c.0);
                let mut out = String::with_capacity(end - start);
                let mut pos = start;
                for (cs, ce, text) in chunks {
                    if ce <= cs {
                        continue; // 纯插入/删除的退化情况交给下面的兜底
                    }
                    out.push_str(&content[pos..cs]);
                    out.push_str(&text);
                    pos = ce;
                }
                out.push_str(&content[pos..end]);
                replacements[i] = (start, end, out);
                labels[i] = format!("{}+{}", labels[i], labels[j]);
                replacements.remove(j);
                labels.remove(j);
                merged_any = true;
                break 'outer;
            }
        }
        if !merged_any {
            break;
        }
    }
}

/// 一个 op 的「改动区间」（原文坐标）：用公共前/后缀剥掉保持不变的头尾。
///
/// 返回 `(start, end, 改动后的文本)`；`start == end` 表示纯插入，`文本` 为空表示纯删除。
fn changed_span(content: &str, op: &(usize, usize, String)) -> (usize, usize, String) {
    let (start, end, new) = op;
    let old = &content[*start..*end];
    let oc: Vec<char> = old.chars().collect();
    let nc: Vec<char> = new.chars().collect();
    let mut p = 0usize;
    while p < oc.len() && p < nc.len() && oc[p] == nc[p] {
        p += 1;
    }
    let mut q = 0usize;
    while q < oc.len() - p && q < nc.len() - p && oc[oc.len() - 1 - q] == nc[nc.len() - 1 - q] {
        q += 1;
    }
    // 把字符下标换算回字节下标
    let byte_at = |chars: &[char], n: usize, base: usize, s: &str| -> usize {
        base + chars[..n]
            .iter()
            .map(|c| c.len_utf8())
            .sum::<usize>()
            .min(s.len() - base)
    };
    let cs = byte_at(&oc, p, *start, content);
    let ce = byte_at(&oc, oc.len() - q, *start, content);
    let ns = byte_at(&nc, p, 0, new);
    let ne = byte_at(&nc, nc.len() - q, 0, new);
    (cs, ce, new[ns..ne].to_string())
}

/// 回溯引擎的步数上限：超过就报错（而不是把 `edit` 卡死）。
///
/// `edit` 只处理单个文件、且目标是换掉一小段文本，正常模式几万步内必然匹配完；
/// 而 `(a+)+$` 这类灾难性回溯会在毫秒级冲破它。
const FANCY_BACKTRACK_LIMIT: usize = 100_000;

/// `fancy-regex` 没有 `expand`（`regex` 才有）→ 自己展开 `$1` / `${name}` / `$$` / `$0`。
fn expand_groups(caps: &fancy_regex::Captures<'_, str>, tpl: &str) -> String {
    let mut out = String::with_capacity(tpl.len());
    let mut chars = tpl.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '$' {
            out.push(c);
            continue;
        }
        match chars.peek().copied() {
            Some('$') => {
                chars.next();
                out.push('$');
            }
            Some('{') => {
                chars.next();
                let mut name = String::new();
                for c in chars.by_ref() {
                    if c == '}' {
                        break;
                    }
                    name.push(c);
                }
                if let Some(m) = caps.name(&name) {
                    out.push_str(m.as_str());
                }
            }
            Some(d) if d.is_ascii_digit() => {
                let mut num = String::new();
                while let Some(d) = chars.peek().copied().filter(char::is_ascii_digit) {
                    num.push(d);
                    chars.next();
                }
                if let Ok(idx) = num.parse::<usize>()
                    && let Some(m) = caps.get(idx)
                {
                    out.push_str(m.as_str());
                }
            }
            _ => out.push('$'),
        }
    }
    out
}

/// 一次 `all: true` 最多替换多少处：再多几乎肯定是锚点太宽（`}` / 空格 / 常见词），
/// 与其把文件改烂，不如让模型换更长的锚点或 `writ`。
/// 重叠但**兼容**的 ops 会被合并（重叠区两边都保持原文）。
///
/// ```
/// # fn main() {
/// // "abcdefg"：edit1 只改 e，edit2 只改 f —— 重叠区 "cde" 两边都说"保持原文" → 合
/// # }
/// ```
const _: () = ();

const MAX_ALL_REPLACEMENTS: usize = 500;

/// 诊断 diff 的**格子上限**（`oldText 行数 × 实际比较的原文行数`）：过了就只在锚点附近开窗口。
///
/// 诊断只在「oldText 找不到」这条错误路径上跑 —— 一次几 MB 可以接受，但不能因为一份 5 万行的
/// 文件把内存吃穿（LCS 表是 `u32`，200 万格 = 8 MB）。
const DIFF_MAX_CELLS: usize = 2_000_000;

/// 开窗口时在 oldText **前面**留多少行上下文（窗口尾部不再外扩：多出来的行只会变成一堆
/// 「原文多出来的 `+`」噪声）。
const DIFF_CONTEXT: usize = 3;

/// 行级 LCS → **unified diff**（与 `git diff` 同形：`@@` 头 + ` `/`-`/`+` 三类行）。
///
/// `old` = 模型抄的那段（`-` 侧，行号从 1 起）；`window` = 原文的一段（`+` 侧）；`offset` =
/// `window` 在原文里的 0 基行偏移 —— 所以 `@@` 的 `+` 侧报的是**原文真实行号**，模型能直接拿它去
/// `read` 回来。
///
/// **不按位置配对**：以前是 `old[k]` ↔ `window[k]` 逐行硬比，oldText 漏抄 / 多抄一行时，后面所有
/// 本来相同的行都会被报成一对 `-`/`+`，看起来像「整段都变了」。这里先算行的 LCS 再回溯
/// （git 的 Myers 只是同一目标的更快实现，输出形状一致）。
fn unified_diff(old: &[&str], window: &[&str], offset: usize) -> String {
    const MAX_LINES: usize = 60;

    /// 一条 diff 行：`tag` 是 ` `/`-`/`+`，`a`/`b` 是它在两侧的行号（1 起）。
    struct Op<'a> {
        tag: u8,
        text: &'a str,
        a: usize,
        b: usize,
    }

    let (n, m) = (old.len(), window.len());
    if n == 0 || m == 0 {
        return String::new();
    }
    // `lcs[i][j]` = old[i..] 与 window[j..] 的 LCS 长度（oldText 通常几十行，window 由
    // `DIFF_MAX_CELLS` 卡过 → 这张表有上界）
    let stride = m + 1;
    let mut lcs = vec![0u32; (n + 1) * stride];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            lcs[i * stride + j] = if old[i] == window[j] {
                lcs[(i + 1) * stride + j + 1] + 1
            } else {
                lcs[(i + 1) * stride + j].max(lcs[i * stride + j + 1])
            };
        }
    }

    // 回溯：相同就保留；两边都不同时先删后增（与 git 的 `-` 在 `+` 前一致）
    let mut ops: Vec<Op> = Vec::with_capacity(n + m);
    let (mut i, mut j) = (0usize, 0usize);
    let (mut a, mut b) = (1usize, offset + 1);
    while i < n && j < m {
        if old[i] == window[j] {
            ops.push(Op {
                tag: b' ',
                text: old[i],
                a,
                b,
            });
            (i, j, a, b) = (i + 1, j + 1, a + 1, b + 1);
        } else if lcs[(i + 1) * stride + j] >= lcs[i * stride + j + 1] {
            ops.push(Op {
                tag: b'-',
                text: old[i],
                a,
                b,
            });
            (i, a) = (i + 1, a + 1);
        } else {
            ops.push(Op {
                tag: b'+',
                text: window[j],
                a,
                b,
            });
            (j, b) = (j + 1, b + 1);
        }
    }
    for text in &old[i..] {
        ops.push(Op {
            tag: b'-',
            text,
            a,
            b,
        });
        a += 1;
    }
    for text in &window[j..] {
        ops.push(Op {
            tag: b'+',
            text,
            a,
            b,
        });
        b += 1;
    }

    // 改动位置 → 各自扩 `CONTEXT` 行上下文 → 挨着 / 重叠的合成一个 hunk
    let mut hunks: Vec<(usize, usize)> = Vec::new();
    for (k, op) in ops.iter().enumerate() {
        if op.tag == b' ' {
            continue;
        }
        let (from, to) = (
            k.saturating_sub(DIFF_CONTEXT),
            (k + DIFF_CONTEXT).min(ops.len() - 1),
        );
        match hunks.last_mut() {
            Some(last) if from <= last.1 + 1 => last.1 = last.1.max(to),
            _ => hunks.push((from, to)),
        }
    }
    if hunks.is_empty() {
        return String::new(); // 逐行一致（只可能差在行尾换行之类）→ 不硬凑一个空 diff
    }

    let mut out = vec![
        "--- 你的 oldText".to_string(),
        "+++ 原文实际内容".to_string(),
    ];
    // 行数预算：先切出要显示的段。**第一处就超预算时截它自己**（总比只给两行文件头强），
    // 后面的 hunk 直接不要 —— 模型要的是「改哪了」，不是整份文件。
    let mut shown: Vec<(usize, usize)> = Vec::new();
    let mut truncated = false;
    let mut budget = MAX_LINES;
    for (from, to) in &hunks {
        let len = to - from + 1;
        if len > budget {
            truncated = true;
            if shown.is_empty() {
                shown.push((*from, *from + budget.max(1) - 1));
            }
            break;
        }
        budget -= len;
        shown.push((*from, *to));
    }

    for (from, to) in shown {
        let hunk = &ops[from..=to];
        // `@@` 头：两侧各自的起点与行数。纯插入 / 纯删除时那一侧是 0 行，起点取「前一行」
        // （git 的 `-0,0` / `+4,0` 就是这个规矩）。
        let a_start = hunk
            .iter()
            .find(|o| o.tag != b'+')
            .map_or(hunk[0].a - 1, |o| o.a);
        let b_start = hunk
            .iter()
            .find(|o| o.tag != b'-')
            .map_or(hunk[0].b - 1, |o| o.b);
        let a_len = hunk.iter().filter(|o| o.tag != b'+').count();
        let b_len = hunk.iter().filter(|o| o.tag != b'-').count();
        out.push(format!(
            "@@ -{} +{} @@",
            diff_span(a_start, a_len),
            diff_span(b_start, b_len)
        ));
        out.extend(hunk.iter().map(|o| format!("{}{}", o.tag as char, o.text)));
    }
    if truncated {
        out.push(format!("…（diff 已截断，共 {} 处改动）", hunks.len()));
    }
    out.join("\n")
}

/// `@@` 里的一段：`起点,行数`；行数为 1 时省略逗号（与 git 的写法一致）。
fn diff_span(start: usize, len: usize) -> String {
    if len == 1 {
        start.to_string()
    } else {
        format!("{start},{len}")
    }
}

impl Tool for Edit {
    async fn call(self, ctx: Ctx) -> ToolResult {
        let Self { path, edits } = self;
        let p = Path::new(&path);
        // 读-改-写整段持锁：同一文件的另一条 edit 会在这儿等（`parallel_tools` 下并发是常态，
        // 不加锁会各读一份原文、后写的覆盖先写的）。不同文件照样并行。
        let _lock = file_lock(p).lock_owned().await;
        if !p.exists() {
            return err(format!("文件不存在: {path}"));
        }
        let raw = match std::fs::read_to_string(p) {
            Ok(c) => c,
            Err(e) => return err(format!("无法读取 {path}: {e}")),
        };
        // BOM：模型看不见它（`read` 输出里也不会带上一个能照抄的字符）→ 匹配前剥掉、写回时原样加回。
        let (bom, raw_body) = split_bom(&raw);
        // CRLF：`read` 用 `lines()` 显示，`\r\n` 在模型眼里就是 `\n`（它照抄的 `oldText` 只有 `\n`）。
        // 所以**匹配一律在 LF 文本上做**，写回时按「每一行自己的行尾」还原（见 [`splice_text`]）。
        let normalized = normalize_to_lf(raw_body);
        let content: &str = &normalized;
        if edits.is_empty() {
            return err("edits 不能为空");
        }

        // 列表里回显的片段最多 120 字（超长的报错会把工具结果撑大）
        let clip = |s: &str| -> String {
            let t: String = s.chars().take(120).collect();
            if s.chars().count() > 120 {
                format!("{t}…")
            } else {
                t
            }
        };

        // —— 诊断：oldText 找不到时，给出「原文里最接近的位置 + unified diff」——
        // 拿 oldText 里最长的一行当锚（最可能是唯一标识），在原文里找字符级最相似的一行
        // （用 LCS 近似 `difflib.ratio()`）；锚行相似度 < 50% 就不给（宁可不给，不给误导）。
        // 定位到锚之后，把 oldText 与原文**逐行做 LCS** 再出 diff —— 不是按位置配对，见 `unified_diff`。
        let lcs_len = |a: &[char], b: &[char]| -> usize {
            let mut prev = vec![0usize; b.len() + 1];
            let mut cur = vec![0usize; b.len() + 1];
            for &ca in a {
                for (j, &cb) in b.iter().enumerate() {
                    cur[j + 1] = if ca == cb {
                        prev[j] + 1
                    } else {
                        cur[j].max(prev[j + 1])
                    };
                }
                std::mem::swap(&mut prev, &mut cur);
            }
            prev[b.len()]
        };
        let nearest_fragment = |content: &str, old: &str| -> String {
            let old_lines: Vec<&str> = old.lines().collect();
            let c_lines: Vec<&str> = content.lines().collect();
            if old_lines.is_empty() || c_lines.is_empty() {
                return String::new();
            }
            let anchor_idx = (0..old_lines.len())
                .max_by_key(|&k| old_lines[k].trim().chars().count())
                .unwrap_or(0);
            let anchor: Vec<char> = old_lines[anchor_idx].trim().chars().collect();
            if anchor.is_empty() {
                return String::new();
            }
            let mut best: Option<(usize, f64)> = None;
            for (i, line) in c_lines.iter().enumerate() {
                let cand: Vec<char> = line.trim().chars().collect();
                let total = anchor.len() + cand.len();
                let r = if total == 0 {
                    1.0
                } else {
                    2.0 * lcs_len(&anchor, &cand) as f64 / total as f64
                };
                if best.is_none_or(|(_, br)| r > br) {
                    best = Some((i, r));
                }
            }
            let Some((best_i, best_r)) = best else {
                return String::new();
            };
            if best_r < 0.5 {
                return String::new();
            }
            let start = best_i.saturating_sub(anchor_idx);
            // 整份文件比一遍最准（即使锚点估偏了，LCS 也能对齐）；文件大到表装不下就只在锚点
            // 附近开窗口 —— 窗口 = oldText 行长 + **前端** `DIFF_CONTEXT` 行上下文，再受
            // [`DIFF_MAX_CELLS`] 约束（窗口尾部不外扩：那只会多出一堆「原文多出来的 `+`」）。
            let window = (old_lines.len() + DIFF_CONTEXT)
                .min((DIFF_MAX_CELLS / old_lines.len().max(1)).max(8));
            let (from, to) = if c_lines.len() <= window {
                (0, c_lines.len())
            } else {
                let from = start.saturating_sub(window.saturating_sub(old_lines.len()));
                (from, (from + window).min(c_lines.len()))
            };
            let diff = unified_diff(&old_lines, &c_lines[from..to], from);
            let body = if diff.is_empty() {
                "    （逐行比对没有差异：多半只差在行尾空白 / 换行）".to_string()
            } else {
                diff.lines()
                    .map(|l| format!("    {l}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            format!(
                "原文里最接近的位置在第 {} 行（锚行相似度 {:.0}%）—— 与你的 oldText 的 diff\
                 （`-` 是你写的、`+` 是原文实际的样子；`@@` 后的第二个行号是原文行号）：\n{body}",
                start + 1,
                best_r * 100.0
            )
        };

        // 每处出现的**行号 + 上下文**：不必再 read 一遍就能判断该给哪处加长（`not_unique` 的典型是
        // 「oldText 太短」，见 stats：9 次里含 `}` 这种一字符的）。
        const MAX_SHOWN: usize = 6;
        const CTX_LINES: usize = 2;
        let occurrences = |content: &str, old: &str| -> String {
            let lines: Vec<&str> = content.lines().collect();
            let span = old.lines().count().max(1);
            let starts: Vec<usize> = content.match_indices(old).map(|(i, _)| i).collect();
            let mut out = vec![format!("    出现在 {} 处：", starts.len())];
            for (k, &byte) in starts.iter().take(MAX_SHOWN).enumerate() {
                let first = content[..byte].matches('\n').count() + 1; // 起始行（1 起）
                let from = first.saturating_sub(1 + CTX_LINES);
                let to = (first - 1 + span + CTX_LINES).min(lines.len());
                out.push(format!(
                    "      #{} 第 {}-{} 行：",
                    k + 1,
                    first,
                    first + span - 1
                ));
                for (idx, line) in lines[from..to].iter().enumerate() {
                    let n = from + idx + 1;
                    let mark = if (first..first + span).contains(&n) {
                        '▸'
                    } else {
                        ' '
                    };
                    out.push(format!("      {mark}{n:>5}| {line}"));
                }
            }
            if starts.len() > MAX_SHOWN {
                out.push(format!(
                    "      …（超过 {} 处，只列前 {} 处）",
                    starts.len(),
                    MAX_SHOWN
                ));
            }
            out.join("\n")
        };

        let mut replacements: Vec<(usize, usize, String)> = Vec::new(); // (start, end, new)
        let mut labels: Vec<String> = Vec::new();
        // 两类结局分开收：
        // - `problems`：**这次没改成**（找不到 / 命中多处 / 重叠 / `all` 太宽）→ 回 `applied: false`；
        // - `hard`：**参数真不合法**（空 oldText / 非法正则 / 零宽 / 回溯超限）→ 回 `status: failed`。
        let mut problems: Vec<String> = Vec::new();
        let mut hard: Vec<String> = Vec::new();
        // 当前文件内容的 hash（**惰性算**：只有真要为某条 oldText 出诊断时才需要）
        let mut current_hash: Option<String> = None;

        for (i, e) in edits.iter().enumerate() {
            let old = e.oldText.as_str();
            let new = e.newText.as_str();
            if old.is_empty() {
                hard.push(format!("edits[{i}].oldText 必须是非空字符串"));
                continue;
            }
            // ① 找命中：字面用 `match_indices`；正则用 `captures_iter`（零宽直接拒）
            let hits: Vec<(usize, usize, String)> = if e.regex {
                // 统一用回溯引擎（fancy-regex）：支持环视 / 反向引用；不需要回溯时它自己委托给
                // `regex`（线性）。步数上限把它关在笼子里 —— 模型写错模式也不会把 `edit` 挂死。
                let re = match fancy_regex::RegexBuilder::new(old)
                    .backtrack_limit(FANCY_BACKTRACK_LIMIT)
                    .build()
                {
                    Ok(re) => re,
                    Err(err) => {
                        hard.push(format!(
                            "edits[{i}].oldText 不是合法正则（`regex: true`）：{err}"
                        ));
                        continue;
                    }
                };
                let mut hits = Vec::new();
                let mut failure = None;
                for caps in re.captures_iter(content) {
                    let caps = match caps {
                        Ok(c) => c,
                        Err(err) => {
                            failure = Some(format!(
                                "回溯超限或匹配失败：{err}\n\
                                 提示：避免 `(a+)+` 这类嵌套量词（灾难性回溯）。"
                            ));
                            break;
                        }
                    };
                    let Some(m) = caps.get(0) else {
                        failure = Some("匹配没有整体捕获组".to_string());
                        break;
                    };
                    if m.start() == m.end() {
                        failure = Some(format!(
                            "命中了**零宽**片段（位置 {}）：这种正则会无限替换（`x*` / `^` / `\\b`），\
                             请加非空约束（`x+` / `^.+`），或先用 `rg -n` 确认想要的匹配。",
                            m.start()
                        ));
                        break;
                    }
                    hits.push((m.start(), m.end(), expand_groups(&caps, new)));
                }
                if let Some(why) = failure {
                    hard.push(format!("edits[{i}].oldText 在 {path} 里：{why}"));
                    continue;
                }
                hits
            } else {
                content
                    .match_indices(old)
                    .map(|(start, piece)| (start, start + piece.len(), new.to_string()))
                    .collect()
            };
            let matched = hits.len();
            if matched == 0 {
                if e.regex {
                    problems.push(format!(
                        "edits[{i}].oldText（正则）在 {path} 里没有命中：{:?}\n\
                             提示：先在 shell 里试 `rg -n '<pattern>' <path>`；常见原因 —— \
                             `.` 不匹配换行（跨行加 `(?s)`）、`^`/`$` 需按行用 `(?m)`、贪婪改 `.*?`。",
                        clip(old)
                    ));
                    continue;
                }
                let mut msg = vec![format!(
                    "edits[{i}].oldText 在 {path} 中找不到（区分大小写）：{:?}",
                    clip(old)
                )];
                // 诊断 1：引用了同一次调用里另一条 edit 的产物
                for (j, other) in edits.iter().enumerate() {
                    if j == i {
                        continue;
                    }
                    let other_new = other.newText.as_str();
                    if !other_new.is_empty() && other_new.contains(old) {
                        msg.push(format!(
                            "    提示：这段文本出现在 edits[{j}].newText 里 —— edits 是对**原文**一次性应用的，\
                             不能引用同一次调用中另一条 edit 产生的文本；请拆成两次调用。"
                        ));
                        break;
                    }
                }
                // 诊断 2：只差空白 / 缩进 / 换行（两边都去掉所有空白再比）
                let norm =
                    |s: &str| -> String { s.chars().filter(|c| !c.is_whitespace()).collect() };
                let (old_norm, content_norm) = (norm(old), norm(content));
                if !old_norm.is_empty() && content_norm.contains(&old_norm) {
                    msg.push(
                        "    提示：忽略空白/换行后能匹配上 → 多半是缩进或空行与原文不完全一致（请从刚读到的内容里整段复制）。"
                            .to_string(),
                    );
                }
                // 诊断 3：原文里最接近的位置 + unified diff（一眼看出差在哪、该抄哪一行，不必再 read 一遍）
                let hint = nearest_fragment(content, old);
                if !hint.is_empty() {
                    msg.push(format!("    {hint}"));
                }
                // 诊断 4：会话级 read 快照 —— 「文件已变」与「你记错了」要的下一步不一样：
                // 前者得重新 read（整个文件都可能旧了），后者只是「别凭记忆写」（不点破的话
                // 模型会去猜缩进，白白多绕一两轮）。
                let hash =
                    current_hash.get_or_insert_with(|| crate::config::hash_id(content.as_bytes()));
                // 读过的行区间：「文件没变、但**你压根没读过这一段**」是最难自查的情形，要直接点破。
                let ranges = |mark: &ReadMark| -> String {
                    if mark.ranges.is_empty() {
                        return "（未记到范围）".to_string();
                    }
                    mark.ranges
                        .iter()
                        .map(|(s, e)| {
                            if s == e {
                                format!("第 {s} 行")
                            } else {
                                format!("第 {s}-{e} 行")
                            }
                        })
                        .collect::<Vec<_>>()
                        .join("、")
                };
                msg.push(match ctx.state.get_or_init(ReadSnapshots::default).last(p) {
                    Some(mark) if mark.hash != *hash => "    提示：这个文件在你上次 read 之后**已被改动** —— \
                         你手上那段是旧副本；请重新 read 后整段复制（整个文件都可能已变，不只这一处）。"
                        .to_string(),
                    Some(mark) => format!(
                        "    提示：文件内容与你上次 read 到的完全一致（那次读到的是{}）—— \
                         若这段不在那个范围里，就是你从没读过它：请 read 到那一段再整段复制，别凭记忆写。",
                        ranges(&mark)
                    ),
                    None => "    提示：本次会话你还没（用 `read`）读过这个文件 —— 先 read 一次再改。".to_string(),
                });
                problems.push(msg.join("\n"));
                continue;
            }
            if matched > 1 && !e.all {
                let mut msg = vec![format!(
                    "edits[{i}].oldText 在 {path} 中出现 {matched} 次，必须唯一：{:?}",
                    clip(old)
                )];
                msg.push(occurrences(content, old));
                msg.push(
                    "    提示：把 oldText 加长到能唯一确定位置（多带几行上下文），与相邻改动合并成一个 edit，\
                     或者——**确实要全量替换**时——给这条加 `\"all\": true`。"
                        .to_string(),
                );
                problems.push(msg.join("\n"));
                continue;
            }
            // `all` 的护栏：一次改掉几百处几乎肯定是锚点选错了（`}` / 空格 / 常见词）
            if matched > MAX_ALL_REPLACEMENTS {
                problems.push(format!(
                    "edits[{i}].oldText 命中 {matched} 处，超过 `all` 的上限 {MAX_ALL_REPLACEMENTS}：\
                     这条锚点太宽（像 `}}` / 空格 / 常见词）。请用更长的锚点、分段替换，或改用 `writ` 重写整个文件。"
                ));
                continue;
            }
            // 注意：两种找法都是**非重叠**的（字面 `match_indices` / 正则 `captures_iter`）
            for (nth, (start, end, text)) in hits.into_iter().enumerate() {
                replacements.push((start, end, text));
                labels.push(if e.all {
                    format!("edits[{i}] #{nth}", nth = nth + 1)
                } else {
                    format!("edits[{i}]")
                });
            }
        }

        // 重叠但**不冲突**的 ops 先合并（git merge 的语义：重叠区两边都说"保持原文"就能合）。
        // 合并失败的（真的对同一处给出不同改法）留在 `problems` 里。
        merge_compatible(content, &mut replacements, &mut labels);

        // 真的替换了几处（`all` 之后 ≠ `edits.len()`）——返回给模型对账用
        let replaced_total = replacements.len();

        let mut order: Vec<usize> = (0..replacements.len()).collect();
        order.sort_by_key(|&k| replacements[k].0);
        for pair in order.windows(2) {
            let (a, b) = (pair[0], pair[1]);
            if replacements[b].0 < replacements[a].1 {
                problems.push(format!(
                    "edits 存在重叠：{} 与 {}（合并失败——重叠区被两边以不同方式改过；\
                     请合并成一个 edit，或拆成两次调用）",
                    labels[a], labels[b]
                ));
            }
        }

        if !hard.is_empty() {
            // 这些是**参数本身不合法**（不是“没改成”）：保持 `status: failed`，
            // 让模型看到“你给我的东西不能用”，而不是“文件里没这段”。
            return err(format!(
                "edit 参数不合法（**未写入任何内容**）：\n{}",
                hard.iter()
                    .map(|m| format!("- {m}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            ));
        }

        if !problems.is_empty() {
            // **没匹配上不是工具故障**：工具跑完了，只是这次一条也没应用。
            // 所以不走 `err(..)`（那会让会话层加 `[工具错误]` + `status: failed`，
            // 读起来像“工具崩了”，会诱导模型去绕 —— 实测踩过）。
            // 改成 `replaced: 0` + `applied: false`：内容仍原样回给模型，
            // 但语义是“这次没改，原因在下面，下一步很明确”。
            let mut body = format!(
                "没有写入任何内容：{} 条 edits 未能应用（所有 edits 对**同一份原文**一次性应用）。",
                problems.len()
            );
            if raw_body != content {
                // 匹配是在 LF 文本上做的，模型手上的 `oldText` 也该是 LF（`read` 就是这么显示的）。
                // 这条只在它硬塞了 `\r` 之类的时候才有用。
                body.push_str(
                    "\n\n（这个文件是 CRLF 行尾；`read` 显示的是 LF，按 LF 写 `oldText` 就行 \
                     —— 写回时会保留原来的行尾）",
                );
            }
            for problem in &problems {
                body.push_str("\n\n");
                body.push_str(problem);
            }
            return Ok(ToolOutput {
                headers: vec![
                    ("replaced".into(), json!(0)),
                    ("applied".into(), json!(false)),
                ],
                ..ToolOutput::text(body)
            });
        }

        let out = format!("{bom}{}", splice_text(raw_body, &replacements, &order));
        if let Err(e) = std::fs::write(p, out) {
            return err(format!("写入失败 {path}: {e}"));
        }
        Ok(ToolOutput {
            headers: vec![("replaced".into(), json!(replaced_total))],
            ..ToolOutput::text("")
        })
    }
}

/// 把 content 写入 path，覆盖已有内容并自动创建父目录。
#[derive(Deserialize, JsonSchema)]
pub struct Writ {
    /// Path to the file to write (relative or absolute)
    pub path: String,
    /// Content to write to the file
    pub content: String,
}

impl Tool for Writ {
    async fn call(self, _ctx: Ctx) -> ToolResult {
        let Self { path, content } = self;
        let p = Path::new(&path);
        // 与 `edit` 共用同一把按路径的锁：一批工具并发时，「写完再改」不能交错。
        let _lock = file_lock(p).lock_owned().await;
        if let Some(parent) = p.parent()
            && !parent.as_os_str().is_empty()
            && let Err(e) = std::fs::create_dir_all(parent)
        {
            return err(format!("创建目录失败 {}: {e}", parent.display()));
        }
        match std::fs::write(p, &content) {
            Ok(()) => Ok(ToolOutput {
                headers: vec![
                    ("wrote".into(), json!(content.chars().count())),
                    ("lines".into(), json!(content.matches('\n').count() + 1)),
                ],
                ..ToolOutput::text("")
            }),
            Err(e) => err(format!("写入失败 {path}: {e}")),
        }
    }
}

/// 执行 shell 命令，返回 stdout / stderr（**无 tty**：stdin 为空、无控制终端）。
///
/// 交互式命令在这里跑不了（编辑器 / 密码 / 确认提示）：请改用非交互参数
/// （`git commit -m` / `-y` / `--no-pager` / `ssh -o BatchMode=yes`），或把这一步交给用户。
#[derive(Deserialize, JsonSchema)]
pub struct Bash {
    /// Shell command to execute
    pub command: String,
    /// 超时秒数（可选；缺省 [`DEFAULT_TIMEOUT_SECS`]，`0` = 不限时）。
    /// `[tools.bash] timeout_seconds = N` 会给它一个默认值（模型显式给的优先）。
    pub timeout_seconds: Option<i64>,
    /// 私有参数：由配置注入，不进 schema
    #[schemars(skip)]
    pub _max_lines: Option<i64>,
    #[schemars(skip)]
    pub _max_bytes: Option<i64>,
    /// 私有参数：受限模式（`--tools` 给了子命令白名单）时注入，command 首词必须命中
    #[schemars(skip)]
    pub _allow_cmds: Option<Vec<String>>,
}

impl Bash {
    /// 起 shell 的**候选**（按优先级）：Unix 先 `bash`（模型写的多半是 bash 语法），起不来再退 `sh`。
    ///
    /// 为什么要有退路：OHOS / busybox / alpine 这类系统**根本没有 bash**，而 `execvp` 找 `bash`
    /// 时会把 PATH 里那些不可读目录下的同名文件算成 **EACCES 而不是 ENOENT**（OHOS 实测：
    /// `PATH=/usr/local/bin:/bin:/usr/bin`，`/usr/bin/bash` 所在目录不可读 → `Os { code: 13 }`），
    /// 所以两种错都得换下一个候选。
    ///
    /// ⚠ **单一事实来源**：起进程一律走 [`spawn_shell`]（`bash` 工具与 TUI 的 `!cmd` 共用），
    /// 别在别处再写 `bash` / `sh` / `-c` 的字面量。
    #[cfg(unix)]
    const SHELLS: [&'static str; 2] = ["bash", "sh"];
    #[cfg(not(unix))]
    const SHELLS: [&'static str; 1] = ["cmd"];

    /// 运行 shell 时传的选项：`bash -c <cmd>` / `sh -c <cmd>` / `cmd /C <cmd>`。
    #[cfg(unix)]
    const SHELL_FLAG: &'static str = "-c";
    #[cfg(not(unix))]
    const SHELL_FLAG: &'static str = "/C";

    /// 输出行数的**兜底上限**：`[tools.bash] _max_lines` 没配时用它。
    ///
    /// 行数取 [`DYNAMIC_LIMITS`] 的一半（2000 → 1000）：动态工具重跑一次未必便宜，bash 的命令
    /// 重跑一次就有，所以同一份字节预算下行数可以更紧。
    ///
    /// 为什么要有兜底（原本 `_max_lines`/`_max_bytes` 默认都是 `None` = 不设上限）：不设上限时
    /// 一次 `print` 就能把几十 MB 塞进**一条** tool 消息，之后每个请求都把整段历史重发一遍 →
    /// 网关（openresty 的 `client_max_body_size`）直接回 413，而且压不动（水位只认 API 上报的
    /// `prompt_tokens`，413 没有 usage）。实测被 78 MB 的字体 dump 坑过一次。
    ///
    /// 语义不变：`_max_lines` 显式写 `0` 仍是「正文空、全文落盘」，只有 **None** 才取兜底。
    const DEFAULT_MAX_LINES: i64 = 1000;

    /// 输出字节数的**兜底上限**（128 KiB，与 [`DYNAMIC_LIMITS`] 同量级）：理由同上。
    ///
    /// 单行超长也受限（[`head_prefix`] 会从行内切到预算处，退到字符边界），所以一条几百 KB 的
    /// 长行不会整行塞进 tool 消息 —— 兜底对「一次性 dump 成一行」和「几万行」一样有效。
    const DEFAULT_MAX_BYTES: i64 = 128 * 1024;
}

/// 起子进程时给它的**终端形态**。
///
/// 两种路径在「stdio / 进程组 / 要不要 tty」上是相反的，参数化一遍就好过在两个地方各写一套：
///
/// | | `Piped`（模型跑的 `bash`） | `Foreground`（人的 `!!cmd`） |
/// |---|---|---|
/// | stdin | 空（`/dev/null`，读到就说 EOF） | 继承真终端 |
/// | stdout/stderr | 管道 | 继承真终端 |
/// | 会话 / 控制终端 | `setsid`：新会话、**无控制终端**（`/dev/tty` 打不开） | 留在原地（必须有控制终端，`vim` 才能用） |
/// | 进程组 | 新会话自带（`pgid = pid`），`kill_group` 照样能杀 | 新进程组，但需调用方把它提成前台组（`tcsetpgrp`） |
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellMode {
    /// 管道 + 无 tty：给模型的数据通道（输出能收、能落盘）。
    Piped,
    /// 继承真终端：给用户的前台作业（`vim` / `git commit` / `ssh` 密码）。
    Foreground,
}

/// 起一个跑 `command` 的 shell 进程。
///
/// 输出：stdout 一根管道；**stderr 在 unix 上被 `dup2(1, 2)` 并进同一根**（顺序稳定、只有一条流）；
/// Windows 上没有 `pre_exec` / dup2 → stderr 是**另一根**管道，调用方必须也读它（[`drain_lines`]），
/// 否则命令往 stderr 写满管道缓冲（约 64KB）就会把自己卡死，而那些字也一个都看不到。
///
/// 候选与选项见 [`Bash::SHELLS`] / [`Bash::SHELL_FLAG`]：逐个试，`ENOENT`（没这个件）与
/// `EACCES`（PATH 里那个目录不可读）都算「这个候选不行」，换下一个；其余错（以及全部候选
/// 都起不来）带上 shell 名直接抛出去。
///
/// 独立进程组与「stderr 进 stdout」也在这儿：**只杀 shell 本体**会让它起的子孙变孤儿、
/// 一直抱着管道写端，取消/超时就会卡到子孙自然退出（`cancel::kill_group` 靠的就是这个进程组）。
///
/// `mode` 定 stdio 与「有没有控制终端」的形态（见 [`ShellMode`]）；`Piped` 还会把 stdin 接成
/// `/dev/null` —— 否则 TUI 下子进程会**继承 raw mode 的终端**，`vim` / `git commit` 能直接抢键盘，
/// 把界面搞死。
pub fn spawn_shell(command: &str, mode: ShellMode) -> std::io::Result<tokio::process::Child> {
    let mut last: Option<(&'static str, std::io::Error)> = None;
    for shell in Bash::SHELLS {
        let mut cmd = tokio::process::Command::new(shell);
        cmd.arg(Bash::SHELL_FLAG).arg(command);
        match mode {
            ShellMode::Piped => {
                cmd.stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
                grouped(cmd.as_std_mut());
            }
            ShellMode::Foreground => {
                cmd.stdin(Stdio::inherit())
                    .stdout(Stdio::inherit())
                    .stderr(Stdio::inherit());
                foreground(cmd.as_std_mut());
            }
        }
        match cmd.spawn() {
            Ok(child) => return Ok(child),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
                ) =>
            {
                last = Some((shell, e));
            }
            Err(e) => return Err(with_shell(e, shell)),
        }
    }
    // 所有候选都起不来：报**最后一个**的错（带上它的名字——不然一句 “Permission denied”
    // 看不出是哪个 shell）
    let (shell, e) = last.expect("SHELLS 非空");
    Err(with_shell(e, shell))
}

/// 读完一根管道，按行追加进 `sink`（保留原始字节，不做行重整）。
///
/// 两个消费者：[`Bash::call`] 与 TUI 的 `!cmd`（`tui::app::exec_shell`）。两边都必须把 stderr 也读掉
/// —— 见 [`spawn_shell`] 关于平台的说明（unix 上它读到的是立即 EOF：那根 fd 已在子进程里被 dup2 换掉）。
pub async fn drain_lines<R: tokio::io::AsyncRead + Unpin>(reader: R, sink: &mut Vec<String>) {
    use tokio::io::AsyncBufReadExt;
    let mut reader = tokio::io::BufReader::new(reader);
    let mut buf: Vec<u8> = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        sink.push(String::from_utf8_lossy(&buf).into_owned());
    }
}

/// 给错误带上 shell 名（`启动失败: sh: Permission denied (os error 13)`）——kind 保留，方便调用方判。
fn with_shell(e: std::io::Error, shell: &str) -> std::io::Error {
    std::io::Error::new(e.kind(), format!("{shell}: {e}"))
}
// ---------------------------------------------------------------- 子进程（bash / !cmd 共用）

/// 一个子进程的**结局**。三态都带着**已读输出**——超时/取消时它往往是唯一的线索。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ended {
    /// 自己退出了：`stdout` / `stderr` **分开给**（谁拼谁定）。
    ///
    /// 为什分开：bash 那边 stderr 早就在 `dup2` 里并进了 stdout（这里 `stderr` 恒空，拼一下等价），
    /// 而 **bin 工具的出参是 JSON**（`docs/tool-contract.md §8`）——stderr 并进去就把信封揺了。
    Done {
        stdout: String,
        stderr: String,
        code: i32,
    },
    TimedOut {
        output: String,
        secs: i64,
    },
    Cancelled {
        output: String,
    },
}

impl Ended {
    /// 已读到的输出（三态都有；`Done` 是**拼好的** stdout+stderr，只给诊断用）。
    pub fn output(&self) -> &str {
        match self {
            Self::Done { stdout, .. } => stdout,
            Self::TimedOut { output, .. } | Self::Cancelled { output } => output,
        }
    }
}

/// 起进程的公共 configure（`Piped` 路径）：**脱开控制终端** + 独立会话 + **stderr 并进 stdout**。
///
/// 三件事：
///   - `setsid()`：子进程成为新会话 / 新进程组的首领（`pgid = pid`）→ `kill_group` 照样能杀；
///     同时**失去控制终端**，`/dev/tty` 打不开 → `vim` / `ssh` 密码提示这类会**直接失败**，
///     而不是在 raw mode 的终端上抢键盘；
///   - stdin 由调用方接 `/dev/null`（见 [`spawn_shell`]）；
///   - `dup2(1, 2)`：stderr 并进 stdout，一根流、顺序稳定（Windows 没有 `pre_exec`，由调用方拼）。
///
/// ⚠ 不能与 `process_group(0)` 叠：先把自己变成进程组首领的话 `setsid()` 会 `EPERM`。
pub fn grouped(cmd: &mut std::process::Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::dup2(1, 2) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
}

/// 起进程的公共 configure（`Foreground` 路径）：只开一个**新进程组**，**不**碰会话 / 控制终端。
///
/// 为什么只到进程组：交还终端时子进程必须有自己的进程组，调用方才能用 `tcsetpgrp` 把它提成
/// 前台组（Ctrl-C / Ctrl-Z / `SIGWINCH` 都按前台组派发）；但**绝不能** `setsid`——那会丢掉
/// 控制终端，`vim` 一起来就 `inappropriate ioctl`。
pub fn foreground(cmd: &mut std::process::Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
        unsafe {
            cmd.pre_exec(|| {
                // 这里**没有作业控制**：Ctrl-Z 把子进程停住就再没人把它拉回来（`wait()` 会挂死），
                // 所以让它在 exec 前就把 SIGTSTP 设成忽略 —— 忽略的处置会跨 exec 继承。
                libc::signal(libc::SIGTSTP, libc::SIG_IGN);
                Ok(())
            });
        }
    }
}

/// 收一个子进程的输出：读流 + 超时 + 取消，**三态都保留已读输出**。
///
/// `timeout = None` 表示不限时；超时/取消走 `kill_group`（杀掉整个进程组），
/// 然后先 `drop` 读取 future 再取缓冲区——否则「报错后才卡住」的那段输出会丢。
pub async fn collect(
    mut child: tokio::process::Child,
    timeout: Option<std::time::Duration>,
    cancel: Option<crate::cancel::Cancel>,
) -> std::io::Result<Ended> {
    async fn read_all<R: tokio::io::AsyncRead + Unpin>(reader: Option<R>, buf: &mut Vec<u8>) {
        let Some(mut reader) = reader else { return };
        use tokio::io::AsyncReadExt;
        let _ = reader.read_to_end(buf).await;
    }

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let pid = child.id().unwrap_or(0);
    let kill = || crate::cancel::kill_group(pid, crate::cancel::SIGKILL);

    let mut out = Vec::new();
    let mut err = Vec::new();
    let mut reading = Box::pin(async {
        let (_, _, status) = tokio::join!(
            read_all(stdout, &mut out),
            read_all(stderr, &mut err),
            child.wait(),
        );
        status
    });
    let mut cancel_waiter = Box::pin(async {
        match cancel {
            Some(cancel) => cancel.cancelled().await,
            None => std::future::pending::<()>().await,
        }
    });

    let mut timed_out = false;
    let mut cancelled = false;
    let waited = if let Some(limit) = timeout {
        tokio::select! {
            r = tokio::time::timeout(limit, &mut reading) => match r {
                Ok(status) => Some(status),
                Err(_) => {
                    timed_out = true;
                    None
                }
            },
            _ = &mut cancel_waiter => {
                cancelled = true;
                None
            }
        }
    } else {
        tokio::select! {
            status = &mut reading => Some(status),
            _ = &mut cancel_waiter => {
                cancelled = true;
                None
            }
        }
    };
    // 先放开借用再取缓冲区
    drop(reading);
    drop(cancel_waiter);

    if timed_out || cancelled {
        kill();
        // 杀完给 3s 回收（D-state 进程不能把调用方拖死）
        let _ = tokio::time::timeout(std::time::Duration::from_secs(3), child.wait()).await;
    }

    let stdout = String::from_utf8_lossy(&out).into_owned();
    let stderr = String::from_utf8_lossy(&err).into_owned();
    let mut output = stdout.clone();
    output.push_str(&stderr);
    if cancelled {
        return Ok(Ended::Cancelled { output });
    }
    if timed_out {
        let secs = timeout.map(|d| d.as_secs() as i64).unwrap_or(0);
        return Ok(Ended::TimedOut { output, secs });
    }
    let status = waited.expect("未取消/未超时必然等到结果")?;
    Ok(Ended::Done {
        stdout,
        stderr,
        code: exit_code(&status),
    })
}

/// 取一段文本的**尾部** `n` 行（超时/取消时附在正文后面用）。
pub fn tail_lines(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(n);
    lines[start..].join("\n")
}

/// 进程退出码，**按 shell 的口径**：正常退出用它的 `code`；被信号杀掉记 `128 + 信号号`
/// （= 你在自己终端里敲完命令 `echo $?` 看到的那个数，如 `kill -9` → 137）。
///
/// 为什么不就直接用 `status.code()`：被信号杀掉时它给 `None`，以前一律写 `-1` —— 模型/用户
/// 只看到一句 `exit=-1`，既不知道是信号，也不知道是哪个。`-1` 现在只留给「连信号都拿不到」的情形。
pub fn exit_code(status: &std::process::ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(status) {
        return 128 + signal;
    }
    -1
}

impl Tool for Bash {
    async fn call(self, ctx: Ctx) -> ToolResult {
        let Self {
            command,
            timeout_seconds,
            _max_lines,
            _max_bytes,
            _allow_cmds,
        } = self;
        // 受限模式（`--tools` 给了子命令白名单）：首词不在白名单里就直接回错，不启动进程
        if let Some(allow) = &_allow_cmds {
            let first = command.split_whitespace().next().unwrap_or("");
            if !allow.iter().any(|c| c == first) {
                let got = if first.is_empty() {
                    "(空命令)"
                } else {
                    first
                };
                // 正文不带头区前缀（旧式的 `[bash] `）：失败语义由 `status` 承载（`session` 这边
                // 会把 `ToolError` 包成 `[工具错误] …`，那是**它**的事，不是工具自己的）
                return err(format!(
                    "本次仅允许以这些命令开头: {}（收到: {got}）",
                    allow.join(", ")
                ));
            }
        }
        // 命令交给 shell（`bash -c`，没有 bash 就 `sh -c`；Windows 是 `cmd /C`）——候选、选项、
        // 进程组与管道只在 [`spawn_shell`] 一处。
        let child = match spawn_shell(&command, ShellMode::Piped) {
            Ok(child) => child,
            Err(e) => return err(format!("启动失败: {e}")),
        };
        // 收输出 + 超时 + 取消：三态都保留已读输出（超时/取消时它往往是唯一的线索）。
        // 超时：参数 `timeout_seconds`（模型给的 / `[tools.bash]` 注入的默认值）> 缺省；
        // **显式 0 = 不限时**。`kill_group` 与「先 drop future 再取缓冲」的细节都住在 [`collect`]。
        let limit = effective_timeout(timeout_seconds, None);
        let ended = match collect(child, limit, ctx.cancel.clone()).await {
            Ok(ended) => ended,
            Err(e) => return err(format!("等待子进程失败: {e}")),
        };
        let (out, status) = match ended {
            Ended::Done {
                stdout,
                stderr,
                code,
            } => {
                let status = if code == 0 {
                    Status::Success
                } else {
                    Status::Failed
                };
                // 与以前一脉相承：shell 的 stderr 已经 `dup2` 进 stdout（这里 `stderr` 通常空），
                // 真有时也拼在尾巴上——`bash` 的正文是给人/模型读的一整段，不分开。
                let mut out = stdout;
                out.push_str(&stderr);
                (out, status)
            }
            Ended::TimedOut { output, secs } => {
                // 秒数与终态由 `Status::Timeout { secs }` 承载（`to_text` 注入
                // `status: "timeout"` + `timeout_secs`），正文里不再重复。
                // 超时的头号原因就是「命令在等人」：这里的提示要直接给出改法，
                // 否则模型只会重试同一条命令。
                let mut text = format!(
                    "命令超时，可能仍在后台运行：{command}\n\
                     若它在等输入（编辑器 / 密码 / 确认），这里没法输入：请改用非交互参数\
                     （`git commit -m` / `-y` / `--no-pager` / `ssh -o BatchMode=yes`），\
                     或把这一步交给用户执行。"
                );
                let tail = tail_lines(&output, 20);
                if !tail.trim().is_empty() {
                    text.push_str("\n\n");
                    text.push_str(&tail);
                }
                return Ok(ToolOutput::text(text).with_status(Status::Timeout { secs }));
            }
            Ended::Cancelled { .. } => {
                return Ok(ToolOutput::text(crate::cancel::CANCEL_TEXT).cancelled());
            }
        };

        // shell 的 stdout 不可再生（进程一结束就没了）→ 超限就把**全文**落盘、正文只留头段预览。
        // （截断/落盘/指针的规矩都住在 `ToolBody::fit` 里一处。）
        let body = ToolBody::fit(
            &ctx,
            &out,
            Limits {
                lines: Some(_max_lines.unwrap_or(Self::DEFAULT_MAX_LINES)),
                bytes: Some(_max_bytes.unwrap_or(Self::DEFAULT_MAX_BYTES)),
            },
        );
        Ok(ToolOutput {
            headers: Header::new(),
            body,
            attachments: Vec::new(),
            status,
        })
    }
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
    /// `repl` **不在这儿**（默认集尽量小：它是个长活解释器，不用的人不该在 schema 里付这份预算）。
    /// 要它得**显式点名**：`--tools read,edit,writ,bash,repl` / `p.tools("repl")`，
    /// 或自己 `Registry::empty(..).with_tool::<repl::Repl>("repl")`。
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
            crate::log::warn(format!(
                "[warn] {name}: `[tools.{name}] _timeout` / `_timeout_seconds` 不再生效 ——\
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
/// `path`、`bash` 取 `command`、`repl` 取 `code`）。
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
///   - 名字 ∈ 内置（read/edit/writ/bash/repl）→ 启用该工具；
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
/// - `Some("builtin")` → 显式全量（内置 + 已加载的动态工具）—— 简称，避免把四个名字抄一遍。
///   注意「全量」= [`Registry::new`] 默认集（`read`/`edit`/`writ`/`bash`，**不含 `repl`**）
///   + 动态工具；想要 `repl` 得在名单里点名，如 `"builtin"` 换成 `"read,edit,writ,bash,repl"`。
///
/// 传进来的 `registry` 是**全量**（内置 + 动态工具）：「一个非内置名字是工具还是 shell 子命令」
/// 得先知道工具都叫什么。
pub fn tools_from_spec(spec: Option<&str>, registry: Registry) -> Registry {
    const BUILTINS: [&str; 5] = ["read", "edit", "writ", "bash", "repl"];

    let Some(spec) = spec.map(str::trim) else {
        return registry;
    };
    if spec.is_empty() {
        return Registry::empty(registry.defaults.clone());
    }
    if spec == "builtin" {
        return registry;
    }

    let plugins: Vec<&str> = registry
        .names()
        .into_iter()
        .filter(|n| !BUILTINS.contains(n))
        .collect();
    let mut enabled: Vec<&'static str> = Vec::new();
    let mut enabled_plugins: Vec<String> = Vec::new();
    let mut allow_cmds: Vec<String> = Vec::new();
    for token in spec.split(',').map(str::trim) {
        if token.is_empty() {
            continue;
        }
        if let Some(&name) = BUILTINS.iter().find(|b| **b == token) {
            if !enabled.contains(&name) {
                enabled.push(name);
            }
        } else if plugins.contains(&token) {
            if !enabled_plugins.iter().any(|n| n == token) {
                enabled_plugins.push(token.to_string());
            }
        } else if !allow_cmds.iter().any(|c| c == token) {
            allow_cmds.push(token.to_string());
        }
    }

    // 「五个内置全列且没有插件工具 / 白名单」→ 也走全量（等价于 `builtin`）。
    // ⚠ 但全量（`registry`）默认**不含 `repl`**：列了 repl 就不能短路，得走下面重建把它装回去。
    if allow_cmds.is_empty()
        && enabled_plugins.is_empty()
        && enabled.len() == BUILTINS.len()
        && !enabled.contains(&"repl")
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
        reg = match name {
            "read" => reg.with_tool::<Read>("read"),
            "edit" => reg.with_tool::<Edit>("edit"),
            "writ" => reg.with_tool::<Writ>("writ"),
            #[cfg(feature = "repl")]
            "repl" => reg.with_tool::<crate::repl::Repl>("repl"),
            // 没编 `repl` 的构建：**明确告警**而不是静默少一个工具 ——
            // `--tools repl` 看着像生效了才是最坏的结果。
            #[cfg(not(feature = "repl"))]
            "repl" => {
                crate::log::warn(
                    "[tools] 这个构建没开 `repl` feature（`--features repl`），已忽略 `repl`",
                );
                reg
            }
            _ => reg.with_tool::<Bash>("bash"),
        };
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
    /// `repl` **不在默认集里**（默认只装四件）：要它得在 `--tools` 名单里点名。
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
        // 无 spec → 默认全量（四件；`repl` 不在默认集里）
        let all = tools_from_spec(None, builtin());
        let mut names = all.names();
        names.sort();
        assert_eq!(names, vec!["bash", "edit", "read", "writ"]);

        // 显式空串 → **一个工具都没有**（与「不给」区分开）
        let none = tools_from_spec(Some(""), builtin());
        assert!(none.names().is_empty(), "{:?}", none.names());
        let none = tools_from_spec(Some("   "), builtin());
        assert!(none.names().is_empty(), "空白也算空");

        // `builtin` → 全量（简称，省得抄四个名字）
        let builtin_only = tools_from_spec(Some("builtin"), builtin());
        let mut names = builtin_only.names();
        names.sort();
        assert_eq!(names, vec!["bash", "edit", "read", "writ"]);

        // 五个全列（含 repl）→ **不能短路回全量**（全量没有 repl），得走重建把它装回去。
        // ⚠ 只在编了 `repl` feature 的构建里断言：没编时 `--tools repl` 是「告警 + 忽略」。
        #[cfg(feature = "repl")]
        {
            let reg = tools_from_spec(Some("read,edit,writ,bash,repl"), builtin());
            assert_eq!(reg.names(), vec!["read", "edit", "writ", "bash", "repl"]);

            // 只点名 repl → 也能装上（默认集里没有它）
            let reg = tools_from_spec(Some("repl"), builtin());
            assert_eq!(reg.names(), vec!["repl"]);
        }
        // 没编 repl：点名它 = 告警 + 忽略（不静默变成受限 bash 白名单）
        #[cfg(not(feature = "repl"))]
        {
            let reg = tools_from_spec(Some("repl"), builtin());
            assert!(
                reg.names().is_empty(),
                "没编 repl 就该一个工具也不给: {:?}",
                reg.names()
            );
        }

        // 只列老四件 → 不给 repl（没列就不给）
        let reg = tools_from_spec(Some("read,edit,writ,bash"), builtin());
        assert_eq!(reg.names(), vec!["read", "edit", "writ", "bash"]);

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
