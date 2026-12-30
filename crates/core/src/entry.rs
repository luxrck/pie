//! V4 会话日志。首行 session/header，后续记录通过 parent_id 组成只追加的树。
//! 压缩记录保存最终正文和有效区间，重放不运行压缩器，也不依赖归档文件。
//! history 保留被压缩的原文，project 按顺序替换上下文，二者都应用 message/drop。

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::llm::{Compaction, Content, InputAttachment, Message};

/// 当前文件格式版本。
pub const FORMAT: u32 = 4;

/// 文件名（与旧的 `messages.jsonl` 分开：旧 reader 不可能误读新格式）。
pub const FILE: &str = "session.jsonl";

// ---------------------------------------------------------------- header

/// 第 1 行：这个会话是谁、从哪儿开始、从哪儿派生。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Header {
    /// 固定 `"session/header"`（与 entry 的 `type` 同一个判别位）。
    #[serde(rename = "type")]
    pub kind: String,
    pub format: u32,
    pub id: String,
    pub timestamp: String,
    /// 初始工作目录（之后的 `/cd` 走 `session/cwd`）。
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
    "session/header".to_string()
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

/// 日志信封由 Session 分配，正文的字段取决于 type。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Entry {
    #[serde(flatten)]
    pub base: Base,
    #[serde(flatten)]
    pub data: EntryData,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RangeCompaction {
    pub range: (String, String),
    pub text: String,
    pub path: PathBuf,
    pub folded: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_before: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<crate::llm::Usage>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum EntryData {
    #[serde(rename = "session/model")]
    Model {
        model: String,
        effort: Option<String>,
    },
    #[serde(rename = "session/cwd")]
    Cwd { cwd: String },
    #[serde(rename = "session/title")]
    Title {
        title: String,
        #[serde(default)]
        auto: bool,
    },
    #[serde(rename = "session/system")]
    System {
        verbatim: bool,
        sections: Vec<crate::config::Section>,
    },
    #[serde(rename = "session/usage")]
    Usage {
        #[serde(default)]
        calls: i64,
        #[serde(flatten, with = "session_usage")]
        usage: crate::llm::Usage,
    },
    #[serde(rename = "session/state")]
    State { owner: String, data: Value },
    #[serde(rename = "message/user")]
    User {
        content: Option<Content>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<InputAttachment>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<crate::inbox::Source>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        follow_up: Option<crate::config::FollowUpMode>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        synthetic: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        hidden: bool,
    },
    #[serde(rename = "message/assistant")]
    Assistant {
        content: Option<Content>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<crate::tools::Status>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_calls: Option<Vec<crate::llm::ToolCall>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning_content: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thought_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<crate::llm::Usage>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        synthetic: bool,
    },
    #[serde(rename = "message/tool")]
    Tool {
        call_id: String,
        name: String,
        content: Option<Content>,
        status: Option<crate::tools::Status>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<InputAttachment>,
        // 工具自己截断输出时，原文指针必须和结果在同一行提交。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        spill: Option<PathBuf>,
    },
    #[serde(rename = "message/system")]
    SystemMessage {
        content: Option<Content>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sections: Option<Vec<crate::config::Section>>,
    },
    #[serde(rename = "message/context")]
    Context {
        source: String,
        text: String,
        display: bool,
    },
    #[serde(rename = "message/drop")]
    Drop { target: String },
    #[serde(rename = "compaction/tool")]
    ToolCompaction {
        target: String,
        text: String,
        path: PathBuf,
        tool: String,
    },
    #[serde(rename = "compaction/summary")]
    SummaryCompaction(RangeCompaction),
    // V4 既有会话只在回放时读取旧的工具和轮次记录。
    #[serde(rename = "compaction/turn")]
    TurnCompaction(RangeCompaction),
    #[serde(rename = "compaction/session")]
    SessionCompaction(RangeCompaction),
}

impl Entry {
    pub fn base(&self) -> &Base {
        &self.base
    }
    pub fn id(&self) -> &str {
        &self.base.id
    }
    pub fn validate(&self) -> Result<(), String> {
        if self.id().is_empty() {
            return Err("entry 缺少 id".into());
        }
        match &self.data {
            EntryData::ToolCompaction { target, .. } | EntryData::Drop { target }
                if target.is_empty() =>
            {
                return Err("缺少目标 id".into());
            }
            EntryData::SessionCompaction(c)
            | EntryData::SummaryCompaction(c)
            | EntryData::TurnCompaction(c)
                if c.range.0.is_empty() || c.range.1.is_empty() || c.folded == 0 =>
            {
                return Err("压缩区间无效".into());
            }
            _ => {}
        }
        Ok(())
    }
}

impl EntryData {
    pub(crate) fn from_message(m: Message) -> Self {
        if m.synthetic
            && m.role == "user"
            && let Some(source) = m
                .source
                .as_ref()
                .and_then(|s| s.session.strip_prefix("context:"))
        {
            return Self::Context {
                source: source.into(),
                text: m.content_text(),
                display: !m.hidden,
            };
        }
        match m.role.as_str() {
            "user" => Self::User {
                content: m.content,
                attachments: m.attachments,
                source: m.source,
                input_id: m.input_id,
                follow_up: m.follow_up,
                synthetic: m.synthetic,
                hidden: m.hidden,
            },
            "assistant" => Self::Assistant {
                content: m.content,
                status: m.status,
                tool_calls: m.tool_calls,
                reasoning_content: m.reasoning_content,
                thought_ms: m.thought_ms,
                model: m.model,
                effort: m.effort,
                usage: m.usage,
                synthetic: m.synthetic,
            },
            "tool" => Self::Tool {
                call_id: m.tool_call_id.unwrap_or_default(),
                name: m.tool_name.unwrap_or_default(),
                content: m.content,
                status: m.status,
                attachments: m.attachments,
                spill: m
                    .compaction
                    .as_ref()
                    .and_then(Compaction::path)
                    .map(PathBuf::from),
            },
            "system" => Self::SystemMessage {
                content: m.content,
                sections: m.sections,
            },
            other => panic!("未知消息角色 {other}"),
        }
    }
    pub fn message(&self) -> Option<Message> {
        let mut m = Message::default();
        match self {
            Self::User {
                content,
                attachments,
                source,
                input_id,
                follow_up,
                synthetic,
                hidden,
            } => {
                m.role = "user".into();
                m.content = content.clone();
                m.attachments = attachments.clone();
                m.source = source.clone();
                m.input_id = input_id.clone();
                m.follow_up = *follow_up;
                m.synthetic = *synthetic;
                m.hidden = *hidden;
            }
            Self::Assistant {
                content,
                status,
                tool_calls,
                reasoning_content,
                thought_ms,
                model,
                effort,
                usage,
                synthetic,
            } => {
                m.role = "assistant".into();
                m.content = content.clone();
                m.status = *status;
                m.tool_calls = tool_calls.clone();
                m.reasoning_content = reasoning_content.clone();
                m.thought_ms = *thought_ms;
                m.model = model.clone();
                m.effort = effort.clone();
                m.usage = usage.clone();
                m.synthetic = *synthetic;
            }
            Self::Tool {
                call_id,
                name,
                content,
                status,
                attachments,
                spill,
            } => {
                m.role = "tool".into();
                m.tool_call_id = Some(call_id.clone());
                m.tool_name = Some(name.clone());
                m.content = content.clone();
                m.status = *status;
                m.attachments = attachments.clone();
                m.compaction = spill.as_deref().map(Compaction::tool);
            }
            Self::SystemMessage { content, sections } => {
                m.role = "system".into();
                m.content = content.clone();
                m.sections = sections.clone();
            }
            Self::Context {
                source,
                text,
                display,
            } => {
                m = Message::user(text.clone());
                m.synthetic = true;
                m.hidden = !*display;
                m.source = Some(crate::inbox::Source {
                    session: format!("context:{source}"),
                    name: None,
                });
            }
            _ => return None,
        }
        Some(m)
    }

    pub(crate) fn replacement(&self) -> Message {
        match self {
            Self::SessionCompaction(c) => {
                let mut m = Message::system(c.text.clone());
                m.compaction = Some(Compaction::session_at(
                    &c.path,
                    Some(c.folded),
                    c.tokens_before,
                ));
                m
            }
            Self::SummaryCompaction(c) | Self::TurnCompaction(c) => {
                let mut m = Message::assistant(c.text.clone());
                m.compaction = Some(Compaction::summary_at(
                    Some(&c.path),
                    Some(c.folded),
                    c.tokens_before,
                ));
                m
            }
            _ => unreachable!("only range compactions replace a message span"),
        }
    }

    pub fn event(&self) -> Option<crate::event::CompactEvent> {
        use crate::event::CompactEvent;
        Some(match self {
            Self::Tool {
                spill: Some(path),
                name,
                ..
            } => CompactEvent::tool(name, path),
            Self::ToolCompaction { tool, path, .. } => CompactEvent::tool(tool, path),
            Self::SummaryCompaction(c) | Self::TurnCompaction(c) => {
                CompactEvent::summary_at(&c.path, c.folded, c.tokens_before)
            }
            Self::SessionCompaction(c) => {
                CompactEvent::session_at(&c.path, c.folded, c.tokens_before)
            }
            _ => return None,
        })
    }
}

/// 导入的日志可能跳号。载入时算一次，追加时保持 O(1)。
pub(crate) fn id_offset(entries: &[Entry]) -> usize {
    entries
        .iter()
        .filter_map(|e| e.id().strip_prefix('e')?.parse::<usize>().ok())
        .filter(|&n| n <= isize::MAX as usize)
        .max()
        .unwrap_or(0)
        .saturating_sub(entries.len())
}

pub(crate) fn push(entries: &mut Vec<Entry>, offset: usize, data: EntryData) -> Result<(), String> {
    let base = Base::new(
        format!("e{}", entries.len() + offset + 1),
        entries.last().map(|e| e.id().to_owned()),
    );
    let entry = Entry { base, data };
    entry.validate()?;
    entries.push(entry);
    Ok(())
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
    (header.kind == "session/header" && header.format == FORMAT).then_some(header)
}

/// 只读快照。读者（包括 fork 子会话）不能修剪父日志。
pub fn read(path: &Path) -> Result<(Header, Vec<Entry>), String> {
    read_snapshot(path).map(|(journal, _)| journal)
}

/// 长度、有效边界和分隔符来自同一次读取，不能在解析完后再 stat。
#[derive(Debug, Clone, Copy)]
pub(crate) struct Cursor {
    len: u64,
    valid: u64,
    needs_lf: bool,
}

pub(crate) fn read_snapshot(path: &Path) -> Result<((Header, Vec<Entry>), Cursor), String> {
    let mut bytes = Vec::new();
    {
        let mut file =
            std::fs::File::open(path).map_err(|e| format!("读 {}: {e}", path.display()))?;
        file.lock_shared()
            .and_then(|_| file.read_to_end(&mut bytes))
            .map_err(|e| format!("读 {}: {e}", path.display()))?;
    }
    let (mut journal, valid) =
        parse_bytes(&bytes).map_err(|e| format!("{}: {e}", path.display()))?;
    let dir = path.parent().unwrap_or(Path::new("."));
    for entry in &mut journal.1 {
        if let EntryData::User {
            content: Some(content),
            ..
        } = &mut entry.data
        {
            content.resolve(dir)?;
        }
    }
    Ok((
        journal,
        Cursor {
            len: bytes.len() as u64,
            valid: valid as u64,
            needs_lf: !bytes[..valid].ends_with(b"\n"),
        },
    ))
}

pub fn parse(text: &str) -> Result<(Header, Vec<Entry>), String> {
    parse_prefix(text).map(|(journal, _)| journal)
}

/// 返回完整记录及其字节边界。只有未换行的末条记录允许因 EOF 不完整。
pub fn parse_prefix(text: &str) -> Result<((Header, Vec<Entry>), usize), String> {
    parse_bytes(text.as_bytes())
}

fn parse_bytes(bytes: &[u8]) -> Result<((Header, Vec<Entry>), usize), String> {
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
                if h.format != FORMAT {
                    return Err(format!("不支持的会话格式 v{}，需要 v{FORMAT}", h.format));
                }
                if h.kind != "session/header" {
                    return Err(format!("第 1 行不是 header（type={}）", h.kind));
                }
                header = Some(h);
            } else {
                match serde_json::from_str::<Entry>(line) {
                    Ok(entry) => {
                        entry.validate()?;
                        entries.push(entry);
                    }
                    Err(e) if tail && e.is_eof() => break,
                    Err(e) => return Err(format!("第 {} 行解析失败: {e}", n + 1)),
                }
            }
        }
        valid += piece.len();
    }
    let header = header.ok_or_else(|| "空文件或不完整的 header".to_string())?;
    Ok(((header, entries), valid))
}

/// 直接操作日志的调用方也走相同的写入协议。Session 持有游标，无需逐条重读。
pub fn append(path: &Path, entry: &Entry) -> Result<(), String> {
    entry.validate()?;
    let ((header, entries), cursor) = read_snapshot(path)?;
    if entries.iter().any(|e| e.id() == entry.id()) {
        return Err(format!("重复的 entry id: {}", entry.id()));
    }
    if let Some(parent) = &entry.base().parent_id
        && !entries.iter().any(|e| e.id() == parent)
    {
        return Err(format!("parent_id 指向不存在的 entry: {parent}"));
    }
    commit(path, Some(cursor), &header, std::slice::from_ref(entry)).map(|_| ())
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
    if header.format != FORMAT || header.kind != "session/header" {
        return Err(format!("需要 v{FORMAT} session/header"));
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
        entry.validate()?;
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
    /// 全链上未删除的非合成用户输入数，窗口压缩不清零。
    pub prompts: usize,
    /// 与 `messages` **一一对应**的 entry id（`None` 仅用于跨会话继承，摘要使用压缩记录的 id）。
    ///
    /// 压缩要写成 `compaction{range:[from,to]}` 就得知道"这段视图对应日志里的哪两条"——
    /// 这个平行数组就是那个映射。
    pub ids: Vec<Option<String>>,
    /// 当前模型 / 思考深度（`session/model` > 最后一条 assistant > header/配置默认）。
    pub model: Option<String>,
    pub effort: Option<String>,
    /// 当前工作目录（最后一条 `session/cwd` > header.cwd）。
    pub cwd: Option<String>,
    pub title: Option<String>,
}

/// 投影一遍。`leaf = None` → 用最后一条 entry。
pub fn project(
    header: &Header,
    entries: &[Entry],
    leaf: Option<&str>,
) -> Result<Projection, String> {
    project_inner(header, entries, leaf, true)
}

/// 未压缩的消息序列。逻辑删除对历史和上下文都生效。
pub fn history(
    header: &Header,
    entries: &[Entry],
    leaf: Option<&str>,
) -> Result<Vec<Message>, String> {
    project_inner(header, entries, leaf, false).map(|p| p.messages)
}
pub(crate) fn fork_history(
    header: &Header,
    entries: &[Entry],
    leaf: &str,
) -> Result<Vec<Message>, String> {
    history(header, entries, Some(leaf))
}

/// 在当前有效消息序列上按追加顺序执行。区间端点可以是较早的压缩结果。
fn project_inner(
    header: &Header,
    entries: &[Entry],
    leaf: Option<&str>,
    compact: bool,
) -> Result<Projection, String> {
    use EntryData::*;
    let mut out = Projection {
        cwd: Some(header.cwd.clone()),
        ..Default::default()
    };
    for e in walk(entries, leaf)? {
        let position = |id: &str| {
            out.ids
                .iter()
                .position(|v| v.as_deref() == Some(id))
                .ok_or_else(|| format!("{} 引用不在当前上下文的 entry {id}", e.id()))
        };
        match &e.data {
            Title { title, .. } => out.title = Some(title.clone()),
            Cwd { cwd } => out.cwd = Some(cwd.clone()),
            Model { model, effort } => {
                out.model = Some(model.clone());
                out.effort = effort.clone();
            }
            Drop { target } => {
                let i = position(target)?;
                if out.messages.remove(i).starts_turn() {
                    out.prompts -= 1;
                }
                out.ids.remove(i);
            }
            ToolCompaction {
                target, text, path, ..
            } if compact => {
                let i = position(target)?;
                let m = &mut out.messages[i];
                if m.role != "tool" {
                    return Err(format!("{target} 不是工具消息"));
                }
                m.content = Some(Content::Text(text.clone()));
                m.compaction = Some(Compaction::tool(path));
                out.ids[i] = Some(e.id().to_owned());
            }
            TurnCompaction(c) | SummaryCompaction(c) | SessionCompaction(c) if compact => {
                let (start, end) = (position(&c.range.0)?, position(&c.range.1)?);
                if start > end {
                    return Err(format!("{} 压缩区间反向", e.id()));
                }
                let m = e.data.replacement();
                out.messages.splice(start..=end, [m]);
                out.ids.splice(start..=end, [Some(e.id().to_owned())]);
            }
            _ => {
                if let Some(m) = e.data.message() {
                    if m.starts_turn() {
                        out.prompts += 1;
                    }
                    if m.model.is_some() {
                        out.model = m.model.clone();
                        out.effort = m.effort.clone();
                    }
                    out.messages.push(m);
                    out.ids.push(Some(e.id().to_owned()));
                }
            }
        }
    }
    Ok(out)
}

/// 从 leaf 回溯出时间正序的 path。
pub(crate) fn walk<'a>(entries: &'a [Entry], leaf: Option<&str>) -> Result<Vec<&'a Entry>, String> {
    let by_id: HashMap<&str, &Entry> = entries.iter().map(|e| (e.id(), e)).collect();
    if by_id.len() != entries.len() {
        return Err("会话日志包含重复的 entry id".into());
    }
    let leaf = match leaf {
        Some(id) => id,
        None => match entries.last() {
            Some(e) => e.id(),
            None => return Ok(Vec::new()),
        },
    };
    if !by_id.contains_key(leaf) {
        return Err(format!("leaf {leaf} 不在日志里"));
    }
    let mut out = Vec::new();
    let mut cur = Some(leaf);
    while let Some(id) = cur {
        if out.len() >= by_id.len() {
            return Err(format!("会话日志的 parent_id 成环: {id}"));
        }
        let entry = by_id
            .get(id)
            .ok_or_else(|| format!("parent_id 指向不存在的 entry: {id}"))?;
        out.push(*entry);
        cur = entry.base().parent_id.as_deref();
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

mod session_usage {
    use crate::llm::{CompletionTokensDetails, Usage};
    use serde::{Deserialize, Serialize};
    pub fn serialize<S: serde::Serializer>(usage: &Usage, s: S) -> Result<S::Ok, S::Error> {
        usage.session_fields().serialize(s)
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Usage, D::Error> {
        let value = serde_json::Value::deserialize(d)?;
        let reasoning_tokens = value["reasoning_tokens"].as_i64();
        let mut usage: Usage = serde_json::from_value(value).map_err(serde::de::Error::custom)?;
        if reasoning_tokens.is_some() {
            usage.completion_tokens_details = Some(CompletionTokensDetails { reasoning_tokens });
        }
        Ok(usage)
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    fn header() -> Header {
        Header::new("s1", "/tmp")
    }

    fn log(items: Vec<EntryData>) -> (Header, Vec<Entry>) {
        let mut entries = vec![];
        for data in items {
            push(&mut entries, 0, data).unwrap();
        }
        (header(), entries)
    }
    fn user(text: &str) -> EntryData {
        EntryData::from_message(Message::user(text))
    }
    fn range(from: &str, to: &str, text: &str) -> RangeCompaction {
        RangeCompaction {
            range: (from.into(), to.into()),
            text: text.into(),
            path: "windows/missing".into(),
            folded: 2,
            tokens_before: Some(50),
            usage: None,
        }
    }
    fn encode(j: &(Header, Vec<Entry>)) -> String {
        let mut text = serde_json::to_string(&j.0).unwrap();
        for e in &j.1 {
            text.push('\n');
            text.push_str(&serde_json::to_string(e).unwrap());
        }
        text
    }
    #[test]
    fn entry_round_trip() {
        use EntryData::*;
        let log = log(vec![
            user("q"),
            Title {
                title: "saved".into(),
                auto: false,
            },
            Cwd {
                cwd: "/tmp/dir".into(),
            },
            Model {
                model: "llm".into(),
                effort: Some("high".into()),
            },
            System {
                verbatim: false,
                sections: vec![],
            },
            Usage {
                calls: 0,
                usage: Default::default(),
            },
            State {
                owner: "gh".into(),
                data: serde_json::json!({"tools":{}}),
            },
            Context {
                source: "ci".into(),
                text: "passed".into(),
                display: true,
            },
            EntryData::from_message(Message::assistant("a")),
            EntryData::from_message(Message::tool_result("c", "read", "file")),
            EntryData::from_message(Message::system("extra")),
        ]);
        let raw = encode(&log);
        let back = parse(&raw).unwrap();
        assert_eq!(encode(&back), raw);
        assert!(raw.contains("message/context") && !raw.contains("\"role\""));
        let p = project(&back.0, &back.1, None).unwrap();
        assert_eq!(p.title.as_deref(), Some("saved"));
        assert_eq!(p.cwd.as_deref(), Some("/tmp/dir"));
        assert_eq!(p.model.as_deref(), Some("llm"));
        assert_eq!(p.messages.len(), 5);
        assert!(p.messages[1].synthetic && !p.messages[1].hidden);
        assert_eq!(p.messages[1].content_text(), "passed");
    }
    #[test]
    fn nested_folds_use_live_ids_and_preserve_state_and_originals() {
        use EntryData::*;
        let log = log(vec![
            user("q"),
            EntryData::from_message(Message::tool_result("call", "read", "raw")),
            Title {
                title: "keep".into(),
                auto: false,
            },
            EntryData::from_message(Message::assistant("a")),
            ToolCompaction {
                target: "e2".into(),
                text: "short".into(),
                path: "context/x".into(),
                tool: "read".into(),
            },
            TurnCompaction(range("e5", "e4", "turn")),
            SessionCompaction(range("e1", "e6", "session")),
            user("drop"),
            Drop {
                target: "e8".into(),
            },
        ]);
        let log = parse(&encode(&log)).unwrap();
        let tool = project(&log.0, &log.1, Some("e5")).unwrap();
        assert_eq!(tool.messages[1].content_text(), "short");
        assert_eq!(tool.messages[1].tool_call_id.as_deref(), Some("call"));
        let turn = project(&log.0, &log.1, Some("e6")).unwrap();
        assert_eq!(turn.messages[1].content_text(), "turn");
        assert_eq!(turn.ids[1].as_deref(), Some("e6"));
        let p = project(&log.0, &log.1, None).unwrap();
        assert_eq!(p.title.as_deref(), Some("keep"));
        assert_eq!(p.ids, vec![Some("e7".into())]);
        assert_eq!(p.messages[0].content_text(), "session");
        assert_eq!(p.messages[0].role, "system");
        assert_eq!(p.prompts, 1);
        let raw = history(&log.0, &log.1, None).unwrap();
        assert_eq!(raw.len(), 3);
        assert_eq!(raw[1].content_text(), "raw");
    }
    #[test]
    fn invalid_ranges_and_stale_targets_fail() {
        for (from, to) in [("e1", "e2"), ("e2", "e3"), ("e3", "unknown")] {
            let j = log(vec![
                user("1"),
                user("2"),
                EntryData::TurnCompaction(range("e1", "e1", "x")),
                EntryData::SessionCompaction(range(from, to, "bad")),
            ]);
            assert!(project(&j.0, &j.1, None).is_err());
        }
    }
    #[test]
    fn append_rejects_invalid_targets_and_leaves_the_log_unchanged() {
        let path = std::env::temp_dir().join(format!(
            "pie-invalid-{}-{}",
            std::process::id(),
            crate::session::timestamp()
        ));
        create(&path, &header()).unwrap();
        let row = Entry {
            base: Base::new("e1", None),
            data: user("ok"),
        };
        append(&path, &row).unwrap();
        let before = std::fs::read(&path).unwrap();
        let invalid = Entry {
            base: Base::new("e2", Some("e1".into())),
            data: EntryData::Drop {
                target: String::new(),
            },
        };
        assert!(append(&path, &invalid).is_err());
        assert!(append(&path, &row).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), before);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn version_and_truncated_tail() {
        let raw = encode(&log(vec![user("q")]));
        assert!(
            parse(&raw.replace("\"format\":4", "\"format\":3"))
                .unwrap_err()
                .contains("v3")
        );
        assert_eq!(parse(&(raw + "\n{\"id\":")).unwrap().1.len(), 1);
        assert!(serde_json::from_str::<Entry>(r#"{"type":"compaction/session","id":"e1","timestamp":"x","range":["a","b"],"folded":2,"path":"x"}"#).is_err());
    }
    #[test]
    fn create_append_read_round_trip() {
        let dir = std::env::temp_dir().join(format!("pie-entry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join(FILE);
        create(&path, &header()).unwrap();
        let mut e = Entry {
            base: Base::new("e1", Some("bad".into())),
            data: user("hi"),
        };
        assert!(append(&path, &e).is_err());
        assert!(read(&path).unwrap().1.is_empty());
        e.base.parent_id = None;
        append(&path, &e).unwrap();
        assert!(append(&path, &e).is_err());
        assert_eq!(read(&path).unwrap().1[0].id(), "e1");
        std::fs::remove_dir_all(dir).unwrap();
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
