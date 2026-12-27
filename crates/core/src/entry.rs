//! 会话文件（`format: 3`）：**append-only 的 entry 流 + 树**。
//!
//! 一个会话 = `<会话目录>/session.jsonl`：**第 1 行是 header，之后每行一条 entry**，
//! 每条都带 `id` / `parent_id` / `timestamp` —— 于是历史是一棵（今天仍是单链的）树，
//! 而"当前视图"是**投影**出来的：从 leaf 回溯取 path，再按压缩记录算出进上下文的那一串消息。
//!
//! 为什么是这个形状（以及和 pi 的差别）：
//!
//!   - **只追加**：一条 entry 写下去就不再改。压缩不是改原消息，而是**追加一条覆盖记录**
//!     （`kind: tool` 换一条的正文、`kind: turn|session` 把一段换成一条摘要）；
//!     原消息永远在文件里 → 可审计、可重放、fork 点可稳定引用。
//!   - **区间而不是保留点**：pi 用 `firstKeptEntryId`（"更早的全折进摘要"，只留最新一条）。
//!     我们的三级压缩是**规则式、逐轮、就地替换、多条摘要并存**（见 `context.rs`），
//!     天然是**区间**语义 → `range: [from, to]`。允许嵌套（`/clear` 必然跨过轮次摘要，
//!     以最新者为准、连同被嵌套的 compaction entry 一起吞掉），**部分交叉报错**
//!     （一定意味着写错了，静态忽略会让上下文静默错位）。
//!   - **`model`/`effort` 不在每条 entry 上重复记**：每条 assistant 消息自带 `model` /
//!     `effort` / `usage`；`llm_change` 只记"用户的选择变了"（一次会话 0~几次），
//!     用来恢复"上一次选的模型"，也顺手补上"切了还没发请求就退出"那个窗口。
//!
//! entry 一共 7 种（含 header）：`session` / `message` / `llm_change` / `cwd_change` /
//! `title` / `compaction` / `custom`。

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::llm::Message;

/// 当前文件格式版本。
pub const FORMAT: u32 = 3;

/// 文件名（与旧的 `messages.jsonl` 分开：旧 reader 不可能误读新格式）。
pub const FILE: &str = "session.jsonl";

// ---------------------------------------------------------------- header

/// 第 1 行：这个会话是谁、从哪儿开始、从哪儿派生。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Header {
    /// 固定 `"session"`（与 entry 的 `type` 同一个判别位）。
    #[serde(rename = "type", default = "session_tag")]
    pub kind: String,
    pub format: u32,
    pub id: String,
    pub timestamp: String,
    /// 初始工作目录（之后的 `/cd` 走 `cwd_change`）。
    pub cwd: String,
    /// 父会话（子会话才有）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<Parent>,
    /// `Inherit::Forked` 的父引用点（跨文件）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork: Option<Fork>,
    /// `Inherit::Brief` 的经验包快照。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub brief: Option<BriefRef>,
}

fn session_tag() -> String {
    "session".to_string()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Parent {
    pub session: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Fork {
    /// 父会话 id（给人看）。
    pub session: String,
    /// 从**子会话目录**到父会话目录的相对路径（`../..`）：与 id 是目录名还是路径无关。
    pub path: String,
    /// 父会话里的哪条 entry（含端点：`..=entry` 那段是继承来的前缀）。
    pub entry: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BriefRef {
    /// 内容的短哈希（`brief/<sha>.md` 的文件名）。
    pub sha: String,
    pub path: PathBuf,
}

impl Header {
    pub fn new(id: impl Into<String>, cwd: impl Into<String>) -> Self {
        Self {
            kind: session_tag(),
            format: FORMAT,
            id: id.into(),
            timestamp: now(),
            cwd: cwd.into(),
            parent: None,
            fork: None,
            brief: None,
        }
    }
}

// ---------------------------------------------------------------- entry

/// 所有 entry 共有的信封字段。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Base {
    pub id: String,
    /// `None` 只有第一条（system 消息）——今天一个会话文件是一条单链。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    pub timestamp: String,
}

impl Base {
    pub fn new(id: impl Into<String>, parent_id: Option<String>) -> Self {
        Self {
            id: id.into(),
            parent_id,
            timestamp: now(),
        }
    }
}

/// 一行 entry。`type` 是判别位，其余字段平铺。
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Entry {
    /// 一条消息（**唯一进上下文的内容**）。
    Message {
        #[serde(flatten)]
        base: Base,
        message: Message,
    },
    /// 用户换了模型 / 思考深度（值真的变了才写；两个字段都带**当前值**）。
    LlmChange {
        #[serde(flatten)]
        base: Base,
        model: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<String>,
    },
    /// `/cd`。
    CwdChange {
        #[serde(flatten)]
        base: Base,
        cwd: String,
    },
    /// 会话展示名（自动生成 / 人工改名）。
    Title {
        #[serde(flatten)]
        base: Base,
        title: String,
        /// `true` = 从首条用户消息摘的（不是人改的）。
        #[serde(default)]
        auto: bool,
    },
    /// 压缩：工具级（点改写）/ 轮次·会话级（区间替换）/ 预留的剔除。
    Compaction {
        #[serde(flatten)]
        base: Base,
        #[serde(flatten)]
        compaction: Compaction,
    },
    /// **system prompt 的快照**：分节（`sections`）或整份照抄（`verbatim`），last-wins。
    ///
    /// 两条来源：`chat(messages)` 里给的 `system`（`verbatim: true`，节只有一个 `preamble`），
    /// 以及提示词变了之后的自动快照（`/cd`、`/clear`、`-r` 按配置重建时；`verbatim: false`）。
    /// 每次只记**变了的那次**，重放时按 `name` 合并（与 pi 的 section patch 同义）。
    ///
    /// 老会话里是 `custom{custom_type:"system", data:{"text":…}}` 或 `{"type":"system","text":…}`
    /// —— `entry::parse` 读时归一成 `verbatim: true` + 一个 `preamble` 节。
    System {
        #[serde(flatten)]
        base: Base,
        /// `true` = 整份照抄（`chat(messages)` 给的 system），别再往上叠任何节。
        #[serde(default)]
        verbatim: bool,
        /// 分节快照（顺序即渲染顺序）。
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        sections: Vec<crate::config::Section>,
        /// 老格式（2026-11-30 之前）只有一个 `text` —— 只读兼容，不再写。
        #[serde(default, skip_serializing)]
        text: Option<String>,
    },
    /// 会话级用量：token 是**最近一次**上报值、`calls` 累计（last-wins；老会话是 `custom{usage}`）。
    Usage {
        #[serde(flatten)]
        base: Base,
        #[serde(flatten)]
        usage: crate::llm::UsageTracker,
    },
    /// **扩展往上下文里注入的一条消息**（对齐 pi 的 `custom_message`）：投影成一条 **user** 消息，
    /// 但 `synthetic = true`（不计轮数、不当标题），`source` 标成 `custom:<type>`（复盘看得出不是人说的）。
    ///
    /// 与 [`Entry::Custom`] 的区别：`custom` 是**状态**（不进上下文），这条**进上下文**。
    /// `display = false` 表示"给模型看、但界面不画"（pi 同名字段）。
    CustomMessage {
        #[serde(flatten)]
        base: Base,
        /// 谁的（扩展 / 工具名）；投影后进 `Message.source`。
        custom_type: String,
        /// 正文（纯文本；多模态走 `custom` 状态或工具的附件通道）。
        content: String,
        /// 界面要不要画出来。
        #[serde(default)]
        display: bool,
    },
    /// 工具 / 扩展的状态槽（`custom_type` 维度的 last-wins，不进上下文）。
    ///
    /// 今天只剩 `tool:<owner>`：owner 是**动态**的（插件 / 工具名），所以这条通道留着。
    Custom {
        #[serde(flatten)]
        base: Base,
        custom_type: String,
        data: Value,
    },
}

impl Entry {
    pub fn base(&self) -> &Base {
        match self {
            Self::Message { base, .. }
            | Self::LlmChange { base, .. }
            | Self::CwdChange { base, .. }
            | Self::Title { base, .. }
            | Self::Compaction { base, .. }
            | Self::System { base, .. }
            | Self::Usage { base, .. }
            | Self::Custom { base, .. }
            | Self::CustomMessage { base, .. } => base,
        }
    }

    pub fn id(&self) -> &str {
        &self.base().id
    }

    /// 这条 entry 进不进模型上下文（只有 `message` 进；压缩/状态都是"视图标注"）。
    pub fn is_context_message(&self) -> bool {
        matches!(self, Self::Message { .. } | Self::CustomMessage { .. })
    }

    /// 自检（写盘前 / 载入后都能跑）：`compaction` 的形态必须和 `kind` 对得上。
    pub fn validate(&self) -> Result<(), String> {
        if let Self::Compaction { compaction, .. } = self {
            compaction.validate()?;
        }
        Ok(())
    }
}

/// 压缩的四种形态。**视图操作与记账已合并到这一条**（不再有单独的 `compaction_event` entry）：
///
/// - `tool`：**点**改写（`target` + `text`）+ 账本（`path` / `tool`）；
/// - `turn`：**区间**替换（`range` + `text`）+ 账本（`path` / `folded` / `tokens_before`）；
/// - `session`：**区间**替换（`range`）——不再存 `text`（摘要按当前 head/tail 从 `path` 指向的
///   窗口块重建）+ 账本（`path` / `folded` / `tokens_before`）；
/// - `drop`：**点**剔除（`target`）——让某条不进上下文。
///
/// 旧日志里的 `compaction_event` 在 [`parse`] 时归一到这里的账本形态（只有 `kind` + `path` /
/// `tool` / `folded` / `tokens_before`，没有 `range` / `target` / `text`）。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Compaction {
    pub kind: CompactionKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range: Option<(String, String)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// 被压掉的原文在哪儿（`context/` 或 `windows/`）：给程序、`history()` 展开 / 窗口摘要重建用。
    /// （旧的 `details:{path}` 读时归一到这里。）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    /// 触发落盘的工具名（仅 `tool` 级）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    /// 折掉了原多少条消息（`turn` / `session`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folded: Option<usize>,
    /// 压之前的水位（`prompt_tokens`；`turn` / `session`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_before: Option<usize>,
    /// 旧格式 `details: { path }` （只读，归一后不再写）。
    #[serde(default, rename = "details", skip_serializing)]
    pub legacy_details: Option<Detail>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionKind {
    Tool,
    Turn,
    Session,
    Drop,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Detail {
    pub path: PathBuf,
}

impl Compaction {
    pub fn validate(&self) -> Result<(), String> {
        let has = |b: bool, what: &str| -> Result<(), String> {
            if b {
                Ok(())
            } else {
                Err(format!("compaction({:?}) 缺少 {what}", self.kind))
            }
        };
        // 旧日志归一来的「账本形态」（来自 compaction_event）：只有 kind + path（+ tool/folded/tokens_before），
        // 没有视图操作字段。
        let ledger_only = self.target.is_none()
            && self.range.is_none()
            && self.text.is_none()
            && self.path.is_some();
        match self.kind {
            CompactionKind::Tool => {
                if !ledger_only {
                    has(self.target.is_some(), "target")?;
                    has(self.text.is_some(), "text")?;
                }
                has(self.range.is_none(), "不该有的 range（工具级是点改写）")?;
            }
            CompactionKind::Drop => {
                has(self.target.is_some(), "target")?;
                has(self.text.is_none(), "不该有的 text（剔除不需要新正文）")?;
            }
            CompactionKind::Turn | CompactionKind::Session => {
                if !ledger_only {
                    has(self.range.is_some(), "range")?;
                    // session 级不再存 text（摘要从窗口块重建）；turn 仍需要
                    if self.kind == CompactionKind::Turn {
                        has(self.text.is_some(), "text")?;
                    }
                    has(
                        self.target.is_none(),
                        "不该有的 target（轮次/会话级是区间）",
                    )?;
                }
            }
        }
        Ok(())
    }

    /// 点形态的 target（`tool` / `drop`）。
    pub fn point(&self) -> Option<&str> {
        match self.kind {
            CompactionKind::Tool | CompactionKind::Drop => self.target.as_deref(),
            _ => None,
        }
    }

    /// 这条压缩对应的账本事件（`drop` / 没有 `path` 的返回 `None`）。
    pub fn event(&self) -> Option<crate::event::CompactEvent> {
        let path = self.path.as_deref()?;
        Some(match self.kind {
            CompactionKind::Tool => crate::event::CompactEvent::Tool {
                tool: self.tool.clone().unwrap_or_default(),
                path: path.to_path_buf(),
            },
            CompactionKind::Turn => crate::event::CompactEvent::Turn {
                path: path.to_path_buf(),
                folded: self.folded,
                tokens_before: self.tokens_before,
            },
            CompactionKind::Session => crate::event::CompactEvent::Session {
                path: path.to_path_buf(),
                folded: self.folded,
                tokens_before: self.tokens_before,
            },
            CompactionKind::Drop => return None,
        })
    }

    /// 账本事件 → 账本形态的 `Compaction`（无视图操作字段）。
    pub fn from_event(ev: &crate::event::CompactEvent) -> Self {
        let kind = match ev {
            crate::event::CompactEvent::Tool { .. } => CompactionKind::Tool,
            crate::event::CompactEvent::Turn { .. } => CompactionKind::Turn,
            crate::event::CompactEvent::Session { .. } => CompactionKind::Session,
        };
        Self {
            kind,
            target: None,
            range: None,
            text: None,
            path: Some(ev.raw_path().to_path_buf()),
            tool: match ev {
                crate::event::CompactEvent::Tool { tool, .. } => Some(tool.clone()),
                _ => None,
            },
            folded: ev.folded(),
            tokens_before: ev.tokens_before(),
            legacy_details: None,
        }
    }
}

// ---------------------------------------------------------------- 会话流水（读 / 写）

/// **一整个会话文件**：header + 按写入顺序的 entries（`session.jsonl` 的内存形态）。
///
/// 叫 `Journal` 而不是 `Log`：这个仓库里 “log” 已经被告警出口（`crate::notice`，原 `crate::log`）
/// 和 `tracing` 占着，而这里是**会话的追加式流水**（只 append、按 `parent_id` 串成链）。
#[derive(Clone, Debug)]
pub struct Journal {
    pub header: Header,
    pub entries: Vec<Entry>,
}

impl Journal {
    /// 当前叶子：最后一条 entry（将来的分支/rewind 由参数覆盖）。
    pub fn leaf(&self) -> Option<&str> {
        self.entries.last().map(|e| e.id())
    }

    /// 下一条 entry 的 id（`e1`、`e2`… 单调递增；单写者 + 文件锁保证唯一）。
    pub fn next_id(&self) -> String {
        format!("e{}", self.entries.len() + self.id_offset() + 1)
    }

    /// 导入的日志可能跳号。Session 加载时计算一次，后续按长度递增。
    pub(crate) fn id_offset(&self) -> usize {
        self.entries
            .iter()
            .filter_map(|e| e.id().strip_prefix('e')?.parse::<usize>().ok())
            .filter(|&n| n <= isize::MAX as usize)
            .max()
            .unwrap_or(0)
            .saturating_sub(self.entries.len())
    }

    /// 追加一条：`parent_id` / `id` 自动补齐（只按"最后一条"续链）。
    pub fn push(&mut self, entry: Entry) -> Result<(), String> {
        self.push_with_offset(entry, self.id_offset())
    }

    pub(crate) fn push_with_offset(
        &mut self,
        mut entry: Entry,
        offset: usize,
    ) -> Result<(), String> {
        entry.validate()?;
        let base = match &mut entry {
            Entry::Message { base, .. }
            | Entry::LlmChange { base, .. }
            | Entry::CwdChange { base, .. }
            | Entry::Title { base, .. }
            | Entry::Compaction { base, .. }
            | Entry::System { base, .. }
            | Entry::Usage { base, .. }
            | Entry::Custom { base, .. }
            | Entry::CustomMessage { base, .. } => base,
        };
        base.id = format!("e{}", self.entries.len() + offset + 1);
        base.parent_id = self.leaf().map(str::to_string);
        base.timestamp = now();
        self.entries.push(entry);
        Ok(())
    }
}

/// 只读 header（`-r` 选会话 / 判父子不需要整份日志）。
///
/// 任何异常（文件不在 / 第一行不是 header / 旧格式没有第一行 header）一律 `None` ——
/// 调用方都是"能读到就用，读不到就算了"的场景。
pub fn read_header(path: &Path) -> Option<Header> {
    use std::io::BufRead;
    let file = std::fs::File::open(path).ok()?;
    let mut line = String::new();
    std::io::BufReader::new(file).read_line(&mut line).ok()?;
    let header: Header = serde_json::from_str(line.trim()).ok()?;
    (header.kind == "session").then_some(header)
}

/// 只读快照。读者（包括 fork 子会话）不能修剪父日志。
pub fn read(path: &Path) -> Result<Journal, String> {
    read_snapshot(path).map(|(journal, _)| journal)
}

/// 长度、有效边界和分隔符来自同一次读取，不能在解析完后再 stat。
#[derive(Debug, Clone, Copy)]
pub(crate) struct Cursor {
    len: u64,
    valid: u64,
    needs_lf: bool,
}

pub(crate) fn read_snapshot(path: &Path) -> Result<(Journal, Cursor), String> {
    let mut bytes = Vec::new();
    {
        let mut file =
            std::fs::File::open(path).map_err(|e| format!("读 {}: {e}", path.display()))?;
        file.lock_shared()
            .and_then(|_| file.read_to_end(&mut bytes))
            .map_err(|e| format!("读 {}: {e}", path.display()))?;
    }
    let (journal, valid) = parse_bytes(&bytes).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok((
        journal,
        Cursor {
            len: bytes.len() as u64,
            valid: valid as u64,
            needs_lf: !bytes[..valid].ends_with(b"\n"),
        },
    ))
}

pub fn parse(text: &str) -> Result<Journal, String> {
    parse_prefix(text).map(|(journal, _)| journal)
}

/// 返回完整记录及其字节边界。只有未换行的末条记录允许因 EOF 不完整。
pub fn parse_prefix(text: &str) -> Result<(Journal, usize), String> {
    parse_bytes(text.as_bytes())
}

fn parse_bytes(bytes: &[u8]) -> Result<(Journal, usize), String> {
    let mut header = None;
    let mut entries = Vec::new();
    let mut valid = 0;
    for (n, piece) in bytes.split_inclusive(|&b| b == b'\n').enumerate() {
        let tail = !piece.ends_with(b"\n");
        let line = match std::str::from_utf8(piece) {
            Ok(s) => s.trim(),
            Err(e) if tail && e.error_len().is_none() => break,
            Err(e) => return Err(format!("第 {} 行 UTF-8 无效: {e}", n + 1)),
        };
        if !line.is_empty() {
            if header.is_none() {
                let h: Header =
                    serde_json::from_str(line).map_err(|e| format!("header 解析失败: {e}"))?;
                if h.kind != "session" {
                    return Err(format!("第 1 行不是 header（type={}）", h.kind));
                }
                header = Some(h);
            } else {
                match parse_entry_line(line) {
                    Ok(entry) => {
                        entry.validate()?;
                        entries.push(upgrade_legacy_custom(entry));
                    }
                    Err(e) if tail && e.is_eof() => break,
                    Err(e) => return Err(format!("第 {} 行解析失败: {e}", n + 1)),
                }
            }
        }
        valid += piece.len();
    }
    let header = header.ok_or_else(|| "空文件或不完整的 header".to_string())?;
    Ok((Journal { header, entries }, valid))
}

/// 解析一行 entry：先把旧格式归一（`compaction_event` 变体 → 账本形态的 `compaction`；
/// `compaction.details.path` → `compaction.path`），再反序列化成 `Entry`。
fn parse_entry_line(line: &str) -> Result<Entry, serde_json::Error> {
    let mut v: Value = serde_json::from_str(line)?;
    if let Some(obj) = v.as_object_mut() {
        match obj.get("type").and_then(Value::as_str) {
            Some("compaction_event") => {
                let event = obj.remove("event").unwrap_or(Value::Null);
                let ev = event.as_object().cloned().unwrap_or_default();
                let kind = ev
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or("tool")
                    .to_string();
                obj.insert("type".into(), Value::String("compaction".into()));
                obj.insert("kind".into(), Value::String(kind));
                for (from, to) in [
                    ("path", "path"),
                    ("raw_path", "path"),
                    ("tool", "tool"),
                    ("folded", "folded"),
                    ("tokens_before", "tokens_before"),
                ] {
                    if let Some(val) = ev.get(from).cloned()
                        && !obj.contains_key(to)
                    {
                        obj.insert(to.into(), val);
                    }
                }
            }
            Some("compaction") => {
                if !obj.contains_key("path") {
                    if let Some(p) = obj.remove("details").and_then(|d| d.get("path").cloned()) {
                        obj.insert("path".into(), p);
                    }
                } else {
                    obj.remove("details");
                }
            }
            _ => {}
        }
    }
    serde_json::from_value::<Entry>(v)
}

/// 老会话（`format: 3` 早期）把 system / usage / compaction_event 也塞在 `custom` 里：
/// 读的时候**就地归一**（文件不动、不重写，append-only）→ 下游只有一套处理。
fn upgrade_legacy_custom(entry: Entry) -> Entry {
    let upgraded = match &entry {
        Entry::Custom {
            base,
            custom_type,
            data,
        } => match custom_type.as_str() {
            "system" => {
                let text = data.get("text").and_then(Value::as_str).unwrap_or_default();
                Some(Entry::System {
                    base: base.clone(),
                    verbatim: true,
                    sections: vec![crate::config::Section {
                        name: crate::config::PREAMBLE.to_string(),
                        text: text.to_string(),
                    }],
                    text: None,
                })
            }
            "usage" => serde_json::from_value::<crate::llm::UsageTracker>(data.clone())
                .ok()
                .map(|usage| Entry::Usage {
                    base: base.clone(),
                    usage,
                }),
            "compaction_event" => {
                serde_json::from_value::<crate::event::CompactEvent>(data.clone())
                    .ok()
                    .map(|event| Entry::Compaction {
                        base: base.clone(),
                        compaction: Compaction::from_event(&event),
                    })
            }
            _ => None, // `tool:<owner>` 等扩展状态原样留着（owner 是动态的）
        },
        _ => None,
    };
    upgraded.unwrap_or(entry)
}

/// 直接操作日志的调用方也走相同的写入协议。Session 持有游标，无需逐条重读。
pub fn append(path: &Path, entry: &Entry) -> Result<(), String> {
    entry.validate()?;
    let (journal, cursor) = read_snapshot(path)?;
    if journal.entries.iter().any(|e| e.id() == entry.id()) {
        return Err(format!("重复的 entry id: {}", entry.id()));
    }
    if let Some(parent) = &entry.base().parent_id
        && !journal.entries.iter().any(|e| e.id() == parent)
    {
        return Err(format!("parent_id 指向不存在的 entry: {parent}"));
    }
    commit(
        path,
        Some(cursor),
        &journal.header,
        std::slice::from_ref(entry),
    )
    .map(|_| ())
}

pub fn create(path: &Path, header: &Header) -> Result<(), String> {
    commit(path, None, header, &[]).map(|_| ())
}

/// 一次提交一批。首次创建必须排他，续写时在同一文件锁内检查长度、修复尾部并落盘。
/// 这把短锁与进程存活租约 .running 分开，SDK 和自动保存也受保护。
pub(crate) fn commit(
    path: &Path,
    cursor: Option<Cursor>,
    header: &Header,
    entries: &[Entry],
) -> Result<Cursor, String> {
    fn encode(out: &mut String, item: &impl Serialize) -> Result<(), String> {
        let line = serde_json::to_string(item).map_err(|e| e.to_string())?;
        out.push_str(&escape_line_breaks(&line));
        out.push('\n');
        Ok(())
    }
    let mut batch = String::new();
    match cursor {
        None => {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(|e| format!("建目录: {e}"))?;
            }
            encode(&mut batch, header)?;
        }
        Some(c) if c.needs_lf => batch.push('\n'),
        Some(_) => {}
    }
    for entry in entries {
        encode(&mut batch, entry)?;
    }
    let io_err = |e| format!("写入会话 {}: {e}", path.display());
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(cursor.is_none())
        .open(path)
        .map_err(io_err)?;
    file.lock().map_err(io_err)?;
    let start = if let Some(c) = cursor {
        let len = file.metadata().map_err(io_err)?.len();
        if len != c.len {
            return Err(format!(
                "会话 {} 已被另一个写入者改过（{} → {len} 字节），请重新打开会话",
                path.display(),
                c.len
            ));
        }
        if c.valid < len {
            // 另一写入者可能刚好用等长的完整记录取代了残行。
            file.seek(SeekFrom::End(-1)).map_err(io_err)?;
            let mut last = [0];
            file.read_exact(&mut last).map_err(io_err)?;
            if last[0] == b'\n' {
                return Err(format!(
                    "会话 {} 的残行已修复，请重新打开会话",
                    path.display()
                ));
            }
            file.set_len(c.valid).map_err(io_err)?;
        }
        if batch.is_empty() && c.valid == len {
            return Ok(c);
        }
        file.seek(SeekFrom::Start(c.valid)).map_err(io_err)?;
        c.valid
    } else {
        0
    };
    if let Err(e) = file
        .write_all(batch.as_bytes())
        .and_then(|_| file.sync_data())
    {
        // 本批未确认，避免重试时重复写入其中已成功的几条。
        let _ = file.set_len(start);
        if cursor.is_none() {
            let _ = std::fs::remove_file(path);
        }
        return Err(io_err(e));
    }
    let len = start + batch.len() as u64;
    Ok(Cursor {
        len,
        valid: len,
        needs_lf: false,
    })
}

/// 把会**断行**的字符转成 `\uXXXX`（`splitlines` / `lines()` 类读者切不开）。
///
/// 与 `session::json_line` 同一口径：JSON 允许这些字符**裸着**出现，但它们会让"一行一条"
/// 的文件被劈开（U+0085 NEL、U+2028/2029 行/段分隔符，以及 C1 控制符）。
fn escape_line_breaks(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    for c in line.chars() {
        match c {
            '\u{80}'..='\u{9f}' | '\u{2028}' | '\u{2029}' => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            _ => out.push(c),
        }
    }
    out
}

// ---------------------------------------------------------------- 投影

/// 从 entry 流算出来的"当前会话状态"。
#[derive(Clone, Debug, Default)]
pub struct Projection {
    /// 进上下文的消息（**就地**应用过压缩：区间换成摘要、点改写换正文）。
    pub messages: Vec<Message>,
    /// 与 `messages` **一一对应**的 entry id（`None` = 压缩摘要条，没有自己的 entry）。
    ///
    /// 压缩要写成 `compaction{range:[from,to]}` 就得知道"这段视图对应日志里的哪两条"——
    /// 这个平行数组就是那个映射。
    pub ids: Vec<Option<String>>,
    /// 当前模型 / 思考深度（`llm_change` > 最后一条 assistant > header/配置默认）。
    pub model: Option<String>,
    pub effort: Option<String>,
    /// 当前工作目录（最后一条 `cwd_change` > header.cwd）。
    pub cwd: Option<String>,
    pub title: Option<String>,
}

/// 投影一遍。`leaf = None` → 用最后一条 entry。
pub fn project(log: &Journal, leaf: Option<&str>) -> Result<Projection, String> {
    project_inner(log, leaf, true)
}

/// fork 取指定时点的原始消息。原始 entry 仍在链上，无需依赖后来创建的摘要或归档文件。
pub(crate) fn fork_history(log: &Journal, leaf: &str) -> Result<Vec<Message>, String> {
    project_inner(log, Some(leaf), false).map(|projection| projection.messages)
}

/// 归档缺失时只取这一次 /clear 的原始消息，保留当时已经生效的逻辑删除。
pub(crate) fn window_history(log: &Journal, block: &Path) -> Result<Option<Vec<Message>>, String> {
    // 内容寻址，重复出现的路径可以共享首次恢复的结果。
    let Some((leaf, (from, to))) = log.entries.iter().find_map(|entry| {
        let Entry::Compaction { compaction, .. } = entry else {
            return None;
        };
        if compaction.kind != CompactionKind::Session || compaction.path.as_deref() != Some(block) {
            return None;
        }
        Some((entry.id(), compaction.range.as_ref()?))
    }) else {
        return Ok(None);
    };
    let raw = project_inner(log, Some(leaf), false)?;
    let index = |id: &str| {
        raw.ids
            .iter()
            .position(|v| v.as_deref() == Some(id))
            .ok_or_else(|| format!("无法恢复窗口 {from}..{to}，找不到消息 {id}"))
    };
    let (start, end) = (index(from)?, index(to)?);
    if start > end {
        return Err(format!("窗口范围反向 {from}..{to}"));
    }
    Ok(Some(
        raw.messages.into_iter().take(end + 1).skip(start).collect(),
    ))
}

fn project_inner(log: &Journal, leaf: Option<&str>, compact: bool) -> Result<Projection, String> {
    let path = walk(log, leaf)?;
    let idx: HashMap<&str, usize> = path.iter().enumerate().map(|(i, e)| (e.id(), i)).collect();

    // ① 收集生效的压缩：端点必须都在 path 上（否则整条忽略 —— 那是别的分支的）
    let mut spans: Vec<(usize, usize, usize, &Compaction)> = Vec::new(); // (from, to, seq, 记录)
    let mut points: HashMap<usize, (usize, &Compaction)> = HashMap::new(); // (seq, 记录)
    for (seq, entry) in path.iter().enumerate() {
        let Entry::Compaction { base, compaction } = entry else {
            continue;
        };
        // Drop 表示逻辑删除，完整历史也必须遵守。
        if !compact && compaction.kind != CompactionKind::Drop {
            continue;
        }
        if let Some(target) = compaction.point() {
            let Some(&at) = idx.get(target) else { continue };
            // 同一个 target 多条 → 最新那条说了算
            if points.get(&at).is_none_or(|(prev, _)| *prev < seq) {
                points.insert(at, (seq, compaction));
            }
            continue;
        }
        let Some((from, to)) = &compaction.range else {
            continue;
        };
        let (Some(&a), Some(&b)) = (idx.get(from.as_str()), idx.get(to.as_str())) else {
            // 端点在 path 外（rewind / 别的分支）→ 整条忽略，不能"部分生效"
            crate::notice::warn(format!(
                "compaction {} 的 range {from}..{to} 不在当前链上，已忽略",
                base.id
            ));
            continue;
        };
        if a > b {
            return Err(format!(
                "compaction {} 的 range 反了（{from}..{to}）",
                base.id
            ));
        }
        spans.push((a, b, seq, compaction));
    }
    // 部分交叉 = 写错了（嵌套是正常：/clear 必然跨过轮次摘要）
    for (i, (a1, b1, _, _)) in spans.iter().enumerate() {
        for (a2, b2, _, _) in spans.iter().skip(i + 1) {
            let overlap = a1.max(a2) <= b1.min(b2);
            let nested = (a1 <= a2 && b2 <= b1) || (a2 <= a1 && b1 <= b2);
            if overlap && !nested {
                return Err(format!(
                    "compaction 区间部分交叉（{a1}..{b1} 与 {a2}..{b2}）：只允许嵌套"
                ));
            }
        }
    }

    // ② 投影
    let mut out = Projection::default();
    for (i, entry) in path.iter().enumerate() {
        // 区间：取覆盖 i 的、seq 最大的那条
        if let Some((a, _, _, comp)) = spans
            .iter()
            .filter(|(a, b, _, _)| *a <= i && i <= *b)
            .max_by_key(|(_, _, seq, _)| *seq)
        {
            if i == *a {
                // 摘要插在区间起点（`text` 是**给模型的正文**）。
                // session 级不存 text（摘要按当前 head/tail 从窗口块重建）→ 这里只把区间折叠掉。
                if let Some(text) = &comp.text {
                    let mut msg = Message::assistant(text.clone());
                    msg.synthetic = true; // 不构成轮次边界、不计轮数
                    // 摘要要**带着指针**走：`history()` 靠它把原文展开回来（不然 reload 之后
                    // 这一轮的过程——工具调用 / 工具结果——就只剩一行摘要了）
                    msg.compaction = Some(match comp.kind {
                        CompactionKind::Turn => crate::llm::Compaction::turn_at(
                            comp.path.as_deref(),
                            comp.folded,
                            comp.tokens_before,
                        ),
                        CompactionKind::Session => crate::llm::Compaction::session_at(
                            comp.path.as_deref().unwrap_or(Path::new("")),
                            comp.folded,
                            comp.tokens_before,
                        ),
                        CompactionKind::Tool | CompactionKind::Drop => {
                            crate::llm::Compaction::turn_at(None, comp.folded, comp.tokens_before)
                        }
                    });
                    out.messages.push(msg);
                    out.ids.push(None); // 摘要条没有自己的 entry（它就是那条 compaction）
                }
            }
            continue; // 区间里的其它 entry（含旧的 compaction 记录）一律不进上下文
        }
        match entry {
            Entry::Message { message, .. } => {
                let mut message = message.clone();
                // 点改写（tool：换正文；drop：不进上下文）
                if let Some((_, comp)) = points.get(&i) {
                    match comp.kind {
                        CompactionKind::Tool => {
                            if let Some(path) = &comp.path {
                                message.compaction = Some(crate::llm::Compaction::tool(path));
                            }
                            message.content = comp
                                .text
                                .clone()
                                .map(crate::llm::Content::Text)
                                .or(message.content);
                        }
                        CompactionKind::Drop => continue,
                        _ => {}
                    }
                }
                if let Some(m) = &message.model {
                    out.model = Some(m.clone());
                }
                if message.effort.is_some() {
                    out.effort = message.effort.clone();
                }
                let id = entry.id().to_string();
                out.messages.push(message);
                out.ids.push(Some(id));
            }
            Entry::LlmChange { model, effort, .. } => {
                out.model = Some(model.clone());
                out.effort = effort.clone();
            }
            Entry::CustomMessage {
                custom_type,
                content,
                display,
                ..
            } => {
                // 进上下文的一条 user 消息：`synthetic`（不计轮数、不当标题）+ `source` 标明出处；
                // `display = false` → 界面不画（`hidden`），但模型照样看得到。
                let mut msg = Message::user(content.clone());
                msg.synthetic = true;
                msg.hidden = !*display;
                msg.source = Some(crate::inbox::Source {
                    session: format!("custom:{custom_type}"),
                    name: None,
                });
                let id = entry.id().to_string();
                out.messages.push(msg);
                out.ids.push(Some(id));
            }
            Entry::CwdChange { cwd, .. } => out.cwd = Some(cwd.clone()),
            Entry::Title { title, .. } => out.title = Some(title.clone()),
            // `custom`（工具/扩展状态）与 `system` / `usage` 都**不进上下文**：
            // 它们是状态，由各自的消费者（`Session::replay_custom` / `cli`）直接读 entry 重放。
            Entry::Custom { .. } | Entry::System { .. } | Entry::Usage { .. } => {}
            Entry::Compaction { .. } => {} // 已被上面的区间/点逻辑消费；它自己不产消息
        }
    }
    if out.cwd.is_none() {
        out.cwd = Some(log.header.cwd.clone());
    }
    Ok(out)
}

/// 从 leaf 回溯出时间正序的 path。
fn walk<'a>(log: &'a Journal, leaf: Option<&str>) -> Result<Vec<&'a Entry>, String> {
    let by_id: HashMap<&str, &Entry> = log.entries.iter().map(|e| (e.id(), e)).collect();
    if by_id.len() != log.entries.len() {
        return Err("会话日志包含重复的 entry id".into());
    }
    let leaf = match leaf {
        Some(id) => id,
        None => match log.entries.last() {
            Some(e) => e.id(),
            None => return Ok(Vec::new()),
        },
    };
    if !by_id.contains_key(leaf) {
        return Err(format!("leaf {leaf} 不在日志里"));
    }
    let mut out = Vec::new();
    let mut cur = Some(leaf.to_string());
    while let Some(id) = cur {
        if out.len() >= by_id.len() {
            return Err(format!("会话日志的 parent_id 成环: {id}"));
        }
        let entry = by_id
            .get(id.as_str())
            .ok_or_else(|| format!("parent_id 指向不存在的 entry: {id}"))?;
        out.push(*entry);
        cur = entry.base().parent_id.clone();
    }
    out.reverse();
    Ok(out)
}

// ---------------------------------------------------------------- 时间戳

/// `YYYY-MM-DDTHH:MM:SS.mmm`（本地时间，可字典序排、可读）。
pub fn now() -> String {
    local_timestamp(crate::config::now())
}

pub(crate) fn local_timestamp(d: std::time::Duration) -> String {
    let stamp = crate::config::fmt_local_stamp(d.as_secs() as i64); // 20261120-115006
    let (date, time) = stamp.split_at(8);
    format!(
        "{}-{}-{}T{}:{}:{}.{:03}",
        &date[0..4],
        &date[4..6],
        &date[6..8],
        &time[1..3],
        &time[3..5],
        &time[5..7],
        d.subsec_millis()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header() -> Header {
        Header::new("s1", "/tmp")
    }

    fn msg(role: &str, text: &str) -> Entry {
        Entry::Message {
            base: Base::new("", None),
            message: if role == "user" {
                Message::user(text)
            } else {
                Message::assistant(text)
            },
        }
    }

    fn log_with(entries: Vec<Entry>) -> Journal {
        let mut log = Journal {
            header: header(),
            entries: Vec::new(),
        };
        for e in entries {
            log.push(e).expect("push");
        }
        log
    }

    fn texts(p: &Projection) -> Vec<String> {
        p.messages.iter().map(|m| m.content_text()).collect()
    }

    /// 所有 entry 都能序列化 → 解析回来（信封印在顶层、`type` 是判别位）。
    #[test]
    fn entry_round_trip() {
        let mut log = Journal {
            header: header(),
            entries: Vec::new(),
        };
        log.push(msg("user", "你好")).unwrap();
        log.push(Entry::LlmChange {
            base: Base::new("", None),
            model: "deepseek-flash".into(),
            effort: Some("high".into()),
        })
        .unwrap();
        log.push(Entry::CwdChange {
            base: Base::new("", None),
            cwd: "/tmp/x".into(),
        })
        .unwrap();
        log.push(Entry::Title {
            base: Base::new("", None),
            title: "修代理".into(),
            auto: true,
        })
        .unwrap();
        log.push(Entry::Custom {
            base: Base::new("", None),
            custom_type: "tool:repl".into(),
            data: serde_json::json!({"cells": 1}),
        })
        .unwrap();
        log.push(Entry::System {
            base: Base::new("", None),
            verbatim: true,
            sections: vec![crate::config::Section {
                name: crate::config::PREAMBLE.to_string(),
                text: "你是评审".into(),
            }],
            text: None,
        })
        .unwrap();
        log.push(Entry::Usage {
            base: Base::new("", None),
            usage: crate::llm::UsageTracker {
                calls: 3,
                prompt_tokens: Some(10),
                ..Default::default()
            },
        })
        .unwrap();
        log.push(Entry::Compaction {
            base: Base::new("", None),
            compaction: Compaction {
                kind: CompactionKind::Tool,
                target: Some("e1".into()),
                range: None,
                text: Some("头…尾".into()),
                path: Some("context/x.json".into()),
                tool: Some("bash".into()),
                folded: None,
                tokens_before: None,
                legacy_details: None,
            },
        })
        .unwrap();

        let mut text = serde_json::to_string(&log.header).unwrap();
        text.push('\n');
        for e in &log.entries {
            text.push_str(&serde_json::to_string(e).unwrap());
            text.push('\n');
        }
        let back = parse(&text).expect("parse");
        assert_eq!(back.entries.len(), 8);
        assert_eq!(back.header.id, "s1");
        // 信封平铺：第一行 entry 的 JSON 里有 parent_id/type
        let first = serde_json::to_value(&back.entries[1]).unwrap();
        assert_eq!(first["type"], "llm_change");
        assert_eq!(first["parent_id"], "e1");
        assert_eq!(first["model"], "deepseek-flash");
        // 新变体的形状：字段平铺在顶层（`usage` 不带 `usage` 这个键）
        let usage = serde_json::to_value(&back.entries[6]).unwrap();
        assert_eq!(usage["type"], "usage");
        assert_eq!(usage["calls"], 3);
        assert_eq!(usage["prompt_tokens"], 10);
        // 压缩条目：视图操作（target/text）与账本（path/tool）合并在同一条
        let comp = serde_json::to_value(&back.entries[7]).unwrap();
        assert_eq!(comp["type"], "compaction");
        assert_eq!(comp["kind"], "tool");
        assert_eq!(comp["path"], "context/x.json");
        assert_eq!(comp["tool"], "bash");
        assert!(
            !comp.to_string().contains("details"),
            "details 字段已扁平化：{comp}"
        );
    }

    /// 旧 `compaction_event` entry 在 parse 时归一到账本形态的 `compaction`。
    #[test]
    fn legacy_compaction_event_entry_is_upgraded_on_read() {
        let mut text = serde_json::to_string(&header()).unwrap();
        text.push('\n');
        text.push_str(r#"{"type":"compaction_event","id":"e1","timestamp":"t","event":{"kind":"session","ts":1,"path":"windows/window-x","hash":"h","summary":"旧摘要","folded":3}}"#);
        text.push('\n');
        let log = parse(&text).expect("parse");
        match &log.entries[0] {
            Entry::Compaction { compaction, .. } => {
                assert_eq!(compaction.kind, CompactionKind::Session);
                assert_eq!(
                    compaction.path.as_deref(),
                    Some(std::path::Path::new("windows/window-x"))
                );
                assert_eq!(compaction.folded, Some(3));
                assert!(compaction.range.is_none() && compaction.text.is_none());
            }
            other => panic!("应归一成 compaction：{other:?}"),
        }
        // 旧 `compaction` 的 details.path 也归一到顶层 path
        let mut text2 = serde_json::to_string(&header()).unwrap();
        text2.push('\n');
        text2.push_str(r#"{"type":"compaction","id":"e1","timestamp":"t","kind":"turn","range":["e1","e1"],"text":"x","details":{"path":"context/turn-y"}}"#);
        text2.push('\n');
        let log2 = parse(&text2).expect("parse details");
        match &log2.entries[0] {
            Entry::Compaction { compaction, .. } => {
                assert_eq!(
                    compaction.path.as_deref(),
                    Some(std::path::Path::new("context/turn-y"))
                );
            }
            other => panic!("期望 compaction：{other:?}"),
        }
    }

    /// 老会话把 system / usage / compaction_event 塞在 `custom` 里：**读时归一**成新变体
    /// （文件不动、不重写；`tool:<owner>` 保持原样）。
    #[test]
    fn legacy_custom_entries_are_upgraded_on_read() {
        let mut text = serde_json::to_string(&header()).unwrap();
        text.push('\n');
        for line in [
            r#"{"type":"custom","id":"e1","timestamp":"t","custom_type":"system","data":{"text":"你是评审"}}"#,
            r#"{"type":"custom","id":"e2","parent_id":"e1","timestamp":"t","custom_type":"usage","data":{"calls":5,"prompt_tokens":9}}"#,
            r#"{"type":"custom","id":"e3","parent_id":"e2","timestamp":"t","custom_type":"compaction_event","data":{"kind":"tool","ts":1,"tool":"bash","path":"context/a.txt","hash":"h"}}"#,
            r#"{"type":"custom","id":"e4","parent_id":"e3","timestamp":"t","custom_type":"tool:repl","data":{"cells":2}}"#,
        ] {
            text.push_str(line);
            text.push('\n');
        }
        let log = parse(&text).expect("parse");
        // 老格式（只有 `text`）读进来归一成 `verbatim: true` + 一个 preamble 节
        assert!(matches!(
            &log.entries[0],
            Entry::System { verbatim: true, sections, .. }
                if sections.len() == 1 && sections[0].name == "preamble" && sections[0].text == "你是评审"
        ));
        assert!(
            matches!(&log.entries[1], Entry::Usage { usage, .. } if usage.calls == 5 && usage.prompt_tokens == Some(9))
        );
        assert!(
            matches!(&log.entries[2], Entry::Compaction { compaction, .. } if compaction.kind == CompactionKind::Tool)
        );
        assert!(
            matches!(&log.entries[3], Entry::Custom { custom_type, .. } if custom_type == "tool:repl"),
            "扩展状态原样留着"
        );
    }

    /// 工具级：点改写（原文还在，只换正文）。
    #[test]
    fn projection_rewrites_one_message() {
        let mut log = log_with(vec![
            msg("user", "跑一下"),
            msg("assistant", "好"),
            msg("assistant", "很长"),
        ]);
        log.push(Entry::Compaction {
            base: Base::new("", None),
            compaction: Compaction {
                kind: CompactionKind::Tool,
                target: Some("e3".into()),
                range: None,
                text: Some("头…尾".into()),
                path: None,
                tool: None,
                folded: None,
                tokens_before: None,
                legacy_details: None,
            },
        })
        .unwrap();
        let p = project(&log, None).unwrap();
        assert_eq!(texts(&p), vec!["跑一下", "好", "头…尾"]);
    }

    /// 轮次级：区间换一条摘要，插在**区间起点**（不是挪到最前）。
    #[test]
    fn projection_folds_a_range_in_place() {
        let mut log = log_with(vec![
            msg("user", "t1"),
            msg("assistant", "a1"),
            msg("user", "t2"),
            msg("assistant", "a2"),
        ]);
        log.push(Entry::Compaction {
            base: Base::new("", None),
            compaction: Compaction {
                kind: CompactionKind::Turn,
                target: None,
                // 只折 a1（e2）；user 保留在区间外 —— 与 `compact_turns` 的形态一致
                range: Some(("e2".into(), "e2".into())),
                text: Some("(a1 的摘要)".into()),
                path: None,
                tool: None,
                folded: None,
                tokens_before: None,
                legacy_details: None,
            },
        })
        .unwrap();
        let p = project(&log, None).unwrap();
        assert_eq!(texts(&p), vec!["t1", "(a1 的摘要)", "t2", "a2"]);
    }

    /// 嵌套：会话级吞掉轮次级（连它的 compaction entry 一起）。
    #[test]
    fn projection_lets_a_nested_session_fold_swallow_turn_folds() {
        let mut log = log_with(vec![
            msg("user", "t1"),
            msg("assistant", "a1"),
            msg("user", "t2"),
            msg("assistant", "a2"),
            msg("user", "t3"),
            msg("assistant", "a3"),
        ]);
        log.push(Entry::Compaction {
            base: Base::new("", None),
            compaction: Compaction {
                kind: CompactionKind::Turn,
                target: None,
                range: Some(("e2".into(), "e3".into())),
                text: Some("(a1)".into()),
                path: None,
                tool: None,
                folded: None,
                tokens_before: None,
                legacy_details: None,
            },
        })
        .unwrap();
        log.push(Entry::Compaction {
            base: Base::new("", None),
            compaction: Compaction {
                kind: CompactionKind::Session,
                target: None,
                range: Some(("e1".into(), "e5".into())),
                text: Some("[窗口]".into()),
                path: None,
                tool: None,
                folded: None,
                tokens_before: None,
                legacy_details: None,
            },
        })
        .unwrap();
        let p = project(&log, None).unwrap();
        assert_eq!(
            texts(&p),
            vec!["[窗口]", "a3"],
            "旧轮次摘要应当被窗口摘要吞掉"
        );
    }

    /// 部分交叉 → 报错（嵌套才允许）。
    #[test]
    fn partial_overlap_is_an_error() {
        let mut log = log_with(vec![
            msg("user", "1"),
            msg("assistant", "2"),
            msg("user", "3"),
            msg("assistant", "4"),
        ]);
        for (from, to) in [("e1", "e3"), ("e2", "e4")] {
            log.push(Entry::Compaction {
                base: Base::new("", None),
                compaction: Compaction {
                    kind: CompactionKind::Turn,
                    target: None,
                    range: Some((from.into(), to.into())),
                    text: Some("x".into()),
                    path: None,
                    tool: None,
                    folded: None,
                    tokens_before: None,
                    legacy_details: None,
                },
            })
            .unwrap();
        }
        assert!(project(&log, None).unwrap_err().contains("部分交叉"));
    }

    /// 半截行（崩溃残留）→ 丢掉最后一行，前面照读。
    #[test]
    fn truncated_last_line_is_ignored() {
        let mut log = log_with(vec![msg("user", "hi")]);
        log.push(msg("assistant", "ok")).unwrap();
        let mut text = serde_json::to_string(&log.header).unwrap();
        text.push('\n');
        for e in &log.entries {
            text.push_str(&serde_json::to_string(e).unwrap());
            text.push('\n');
        }
        text.push_str("{\"type\":\"message\",\"id\":\"e9\",\"paren"); // 半截
        let back = parse(&text).expect("半截行应当被忽略");
        assert_eq!(back.entries.len(), 2);
    }

    /// last-wins：`llm_change` / `cwd_change` / `title` / `custom`。
    #[test]
    fn later_entries_win_for_state_entries() {
        let mut log = log_with(vec![msg("user", "hi")]);
        for (model, effort) in [("m1", Some("low")), ("m2", Some("high"))] {
            log.push(Entry::LlmChange {
                base: Base::new("", None),
                model: model.into(),
                effort: effort.map(str::to_string),
            })
            .unwrap();
        }
        log.push(Entry::CwdChange {
            base: Base::new("", None),
            cwd: "/a".into(),
        })
        .unwrap();
        log.push(Entry::CwdChange {
            base: Base::new("", None),
            cwd: "/b".into(),
        })
        .unwrap();
        for (t, auto) in [("自动名", true), ("改过的名", false)] {
            log.push(Entry::Title {
                base: Base::new("", None),
                title: t.into(),
                auto,
            })
            .unwrap();
        }
        // 状态条目（`system` / `usage` / `compaction_event` / `custom`）都**不进上下文**：
        // 消息条数只由 `message` 决定
        log.push(Entry::System {
            base: Base::new("", None),
            verbatim: true,
            sections: vec![crate::config::Section {
                name: crate::config::PREAMBLE.to_string(),
                text: "你是评审".into(),
            }],
            text: None,
        })
        .unwrap();
        log.push(Entry::Usage {
            base: Base::new("", None),
            usage: crate::llm::UsageTracker {
                calls: 7,
                ..Default::default()
            },
        })
        .unwrap();
        log.push(Entry::Custom {
            base: Base::new("", None),
            custom_type: "tool:repl".into(),
            data: serde_json::json!({"tools": {"repl": {"v": 2}}}),
        })
        .unwrap();

        let p = project(&log, None).unwrap();
        assert_eq!(p.model.as_deref(), Some("m2"));
        assert_eq!(p.effort.as_deref(), Some("high"));
        assert_eq!(p.cwd.as_deref(), Some("/b"));
        assert_eq!(p.title.as_deref(), Some("改过的名"));
        assert_eq!(p.messages.len(), 1, "只有那条 user 消息进上下文");
        assert_eq!(p.messages[0].content_text(), "hi");
    }

    /// 端点在 path 外（rewind / 别的分支）→ 整条忽略，不报错、不部分生效。
    #[test]
    fn range_outside_the_chain_is_ignored() {
        let mut log = log_with(vec![msg("user", "a"), msg("assistant", "b")]);
        log.push(Entry::Compaction {
            base: Base::new("", None),
            compaction: Compaction {
                kind: CompactionKind::Turn,
                target: None,
                range: Some(("e1".into(), "e99".into())),
                text: Some("x".into()),
                path: None,
                tool: None,
                folded: None,
                tokens_before: None,
                legacy_details: None,
            },
        })
        .unwrap();
        let p = project(&log, None).unwrap();
        assert_eq!(texts(&p), vec!["a", "b"], "两条消息都在");
    }

    /// `validate()`：形态和 kind 对不上就报错。
    #[test]
    fn compaction_shape_is_validated() {
        let bad = Compaction {
            kind: CompactionKind::Turn,
            target: Some("e1".into()), // 轮次不该有 target
            range: Some(("e1".into(), "e2".into())),
            text: Some("x".into()),
            path: None,
            tool: None,
            folded: None,
            tokens_before: None,
            legacy_details: None,
        };
        assert!(bad.validate().is_err());
        let ok = Compaction {
            kind: CompactionKind::Tool,
            target: Some("e1".into()),
            range: None,
            text: Some("x".into()),
            path: None,
            tool: None,
            folded: None,
            tokens_before: None,
            legacy_details: None,
        };
        assert!(ok.validate().is_ok());
    }

    /// 投影返回的 `ids` 与 `messages` 一一对应（摘要条是 `None`）—— 压缩要写成
    /// `compaction{range:[from,to]}` 时，靠它把"视图里的第几条"翻译成"日志里的哪条 entry"。
    #[test]
    fn projection_ids_line_up_with_messages() {
        let mut log = Journal {
            header: header(),
            entries: Vec::new(),
        };
        for (role, text) in [
            ("system", "sys"),
            ("user", "问"),
            ("assistant", "答"),
            ("user", "再问"),
        ] {
            log.push(Entry::Message {
                base: Base::new("", None),
                message: Message {
                    role: role.to_string(),
                    content: Some(crate::llm::Content::Text(text.to_string())),
                    ..Message::user(text)
                },
            })
            .unwrap();
        }
        let u1 = log.entries[1].id().to_string();
        let a1 = log.entries[2].id().to_string();
        // 把「问 + 答」折成一条摘要（区间 = e2..e3）
        log.push(Entry::Compaction {
            base: Base::new("", None),
            compaction: Compaction {
                kind: CompactionKind::Turn,
                target: None,
                range: Some((u1.clone(), a1.clone())),
                text: Some("（摘要）".to_string()),
                path: None,
                tool: None,
                folded: None,
                tokens_before: None,
                legacy_details: None,
            },
        })
        .unwrap();

        let proj = project(&log, None).expect("投影");
        assert_eq!(proj.messages.len(), 3, "{:?}", proj.messages);
        assert_eq!(proj.ids.len(), proj.messages.len());
        assert!(proj.ids[0].is_some(), "system 有 entry");
        assert_eq!(proj.ids[1], None, "摘要条没有自己的 entry");
        assert!(proj.ids[2].is_some(), "最后那条 user 有 entry");
        assert!(
            proj.messages[1].content_text().contains("摘要"),
            "{:?}",
            proj.messages[1]
        );
    }

    #[test]
    fn invalid_append_leaves_log_readable() {
        let dir = std::env::temp_dir().join(format!("pie-bad-entry-{}", std::process::id()));
        let path = dir.join(FILE);
        create(&path, &header()).unwrap();
        let mut entry = msg("user", "hi");
        if let Entry::Message { base, .. } = &mut entry {
            *base = Base::new("e1", Some("missing".into()));
        }
        assert!(append(&path, &entry).is_err());
        assert!(read(&path).unwrap().entries.is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// 落盘 → 读回（含 header 只写一次、append 追加）。
    #[test]
    fn create_append_read_round_trip() {
        let dir = std::env::temp_dir().join(format!("pie-entry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join(FILE);
        create(&path, &header()).expect("create");
        let e = Entry::Message {
            base: Base::new("e1", None),
            message: Message::user("hi"),
        };
        append(&path, &e).expect("append");
        append(
            &path,
            &Entry::Title {
                base: Base::new("e2", Some("e1".into())),
                title: "t".into(),
                auto: true,
            },
        )
        .expect("append2");
        let back = read(&path).expect("read");
        assert_eq!(back.entries.len(), 2);
        assert_eq!(back.leaf(), Some("e2"));
        assert_eq!(back.next_id(), "e3");
        let p = project(&back, None).unwrap();
        assert_eq!(texts(&p), vec!["hi"]);
        assert_eq!(p.title.as_deref(), Some("t"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 时间戳形如 `YYYY-MM-DDTHH:MM:SS.mmm` 且可字典序排。
    #[test]
    fn now_is_sortable_iso_like() {
        let a = now();
        assert_eq!(a.len(), 23, "{a}");
        assert_eq!(&a[4..5], "-");
        assert_eq!(&a[10..11], "T");
        assert_eq!(&a[19..20], ".");
        assert!(a <= now());
    }
}
