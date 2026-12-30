//! [`Context`] 保存模型当前可见的消息、系统提示词和压缩状态。
//! [`crate::session::Session`] 负责记录变更，按需还原完整转录。
//!
//! ⚠ 落盘原文（`context/` / `windows/`）**没有回收路径**：引用扫描 + `context gc` 那一层已退场
//! （`docs/session-state.md §6`：目录边界替代了引用追踪），所以这里只管写、不管删。
//!
//! `/compact` 用模型摘要替换已完成的消息区间。`/clear` 在本地归档同一区间，留下原文指针。
//! 工具自身的输出上限和全文落盘独立于这两种操作。

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::Value;

use crate::config::{CAPABILITIES, PREAMBLE, Section, SystemPrompt};
use crate::entry::EntryData;
use crate::llm::{Compaction, Content, Message, ToolCall};

/// 模型请求失败时补进历史的那条 assistant 消息的前缀（与 `cancel::CANCEL_TEXT` 同款用途：
/// 让「回合没产出」这件事在历史里留下一条**能认出来**的 assistant 消息，而不是留个悬空提问）。
pub const ERROR_TURN_PREFIX: &str = "[请求失败] ";

/// 这条消息是「请求失败」的收尾消息（`Pie::push_error_turn` 写的）吗？
///
/// 它只是一条**本地记账**（让 user 不悬空），不是模型说过的话；所以重试前要清掉，
/// 不然模型把上一句回答当成一段报错文本。
pub fn is_error_turn(m: &Message) -> bool {
    if m.role != "assistant" {
        return false;
    }
    match m.status {
        Some(status) => status == crate::tools::Status::Failed,
        // 旧日志中的本地错误没有模型信息。模型正文可以合法地引用错误提示。
        None => {
            m.model.is_none()
                && matches!(&m.content, Some(Content::Text(t)) if t.starts_with(ERROR_TURN_PREFIX))
        }
    }
}

/// 断流残留（`content` 空、也没有 `tool_calls` 的 assistant）就地换成这句。
///
/// 为什么是「换」不是「删」：删掉会让后面的消息直接接到前面那条 user 上（拼成“用户连问两句”
/// —— 一条用户没写过的消息），也会让 `ids` 与 `messages` 错位（压缩记账要用）。留着占位既保住
/// 上下文、又不会撞 400（`content or tool_calls must be set`）。
pub(crate) const INTERRUPTED_REPLY: &str = "[上一次回复不完整：内容缺失]";

/// 上面那句的 assistant 形态（`synthetic`：不是模型真说过的话 → 不计轮次、不当轮次边界）。
fn placeholder_assistant() -> Message {
    let mut m = Message::assistant(INTERRUPTED_REPLY);
    m.synthetic = true;
    m
}

/// 当前轮次可使用的消息视图。完整转录和追加日志由 Session 管理。
/// 消息和本地 entry ID 始终成对更新，外部只读。
#[derive(Debug, Clone)]
pub struct Context {
    messages: Vec<Message>,
    ids: Vec<Option<String>>,
    pub(crate) prompt: SystemPrompt,
    /// 上次写入日志的提示词，用于计算分节增量。
    logged: SystemPrompt,
    pub(crate) compactions: Vec<CompactEvent>,
    pub(crate) windows: Vec<PathBuf>,
    /// 压缩后旧请求的 token 数已经失效，等下一次成功上报。
    pub(crate) watermark_stale: bool,
    pub(crate) prefix_len: usize,
    // 就地修改不会增加日志长度，展开历史的缓存还要比较此版本。
    pub(crate) revision: u64,
}

impl Context {
    pub fn new(prompt: SystemPrompt) -> Self {
        let first = Message::system_with_sections(prompt.render(), prompt.sections());
        Self {
            messages: vec![first],
            ids: vec![None],
            logged: prompt.clone(),
            prompt,
            compactions: vec![],
            windows: vec![],
            watermark_stale: false,
            prefix_len: 0,
            revision: 0,
        }
    }

    pub fn messages(&self) -> &[Message] {
        &self.messages
    }

    pub fn compactions(&self) -> &[CompactEvent] {
        &self.compactions
    }

    pub fn windows(&self) -> &[PathBuf] {
        &self.windows
    }

    pub(crate) fn ids(&self) -> &[Option<String>] {
        &self.ids
    }

    pub(crate) fn system_id(&mut self, id: Option<String>) {
        self.ids[0] = id;
    }

    pub(crate) fn append(
        &mut self,
        message: Message,
        id: Option<String>,
    ) -> (&Message, &Option<String>) {
        self.messages.push(message);
        self.ids.push(id);
        (self.messages.last().unwrap(), self.ids.last().unwrap())
    }

    pub(crate) fn inherit(&mut self, prefix: Vec<Message>) {
        let n = prefix.len();
        self.messages.splice(1..1, prefix);
        self.ids.splice(1..1, std::iter::repeat_n(None, n));
        self.prefix_len = n;
    }

    /// 系统消息已重建，父会话前缀已插入。仅追加本地投影。
    pub(crate) fn restore(
        &mut self,
        initial_system: Option<String>,
        mut restored: Vec<Message>,
        mut restored_ids: Vec<Option<String>>,
    ) {
        self.system_id(initial_system);
        if restored.first().is_some_and(|m| m.role == "system")
            && restored_ids.first() == self.ids.first()
        {
            restored.remove(0);
            restored_ids.remove(0);
        }
        // 防御一：带 tool_calls 却没有 reasoning_content 的 assistant 消息补空串
        // （thinking 模式回放这种历史会被 DeepSeek 判 400）
        for m in &mut restored {
            if m.tool_calls.is_some() && m.reasoning_content.is_none() {
                m.reasoning_content = Some(String::new());
            }
        }
        // 防御二：坏消息**一律就地修，不剪尾巴**。
        //
        // 坏消息两种：空 assistant（断流只剩半条回复）与 `[请求失败] …`（`push_error_turn` 的本地记账）。
        // 日志是 append-only 的：剪掉（pop）的消息下次载入又会投影回来，而一旦后面又追加了新消息，
        // 它就变成「中间」的、被这里当中间处理 → 视图不一致。所以统一：空 assistant 换占位
        // （否则每轮都撞 400），`[请求失败]` 原样留着（标 `synthetic`、有正文，合法）。
        let mut patched = 0usize;
        let mut first_patched = 0usize;
        let mut failed_kept = 0usize;
        for (i, m) in restored.iter_mut().enumerate() {
            if m.is_empty_assistant() {
                if patched == 0 {
                    first_patched = i;
                }
                patched += 1;
                *m = placeholder_assistant();
            } else if is_error_turn(m) {
                // 本地记账：标成 synthetic（不计轮次），内容照旧 —— 它记录了那次为什么失败
                // 只数**这次才标上**的：否则每次 `-r` 都会把同一条再报一遍
                if !m.synthetic {
                    failed_kept += 1;
                }
                m.synthetic = true;
            }
        }
        if patched > 0 {
            crate::notice::warn(format!(
                "历史第 {} 条是断流残留（空回复），已就地换成占位说明；后面的 {} 条对话保留",
                first_patched + 1,
                restored.len() - first_patched - 1
            ));
        }
        if failed_kept > 0 {
            // **诊断级**（`crate::notice::debug`）：这是宿主的内部记账，用户不能据此做任何事。
            // 那次失败本身在消息流里是一条红色的 `✗`（`Cell::Error`，回放时还原），
            // 所以这句只对改核心的人有用。
            crate::notice::debug(format!(
                "历史里有 {failed_kept} 条「请求失败」记账（不是模型说的话），已标注保留；后面的对话不受影响"
            ));
        }

        self.messages.extend(restored);
        self.ids.extend(restored_ids);
        debug_assert_eq!(self.messages.len(), self.ids.len());
        self.logged.clone_from(&self.prompt);
    }

    /// 原地修补空回复，取出尾部失败记录，交给 Session 逐条写入 drop。
    pub(crate) fn sanitize(&mut self) -> (usize, Vec<Option<String>>) {
        let mut patched = 0;
        for message in &mut self.messages {
            if message.is_empty_assistant() {
                *message = placeholder_assistant();
                patched += 1;
            }
        }
        if patched != 0 {
            self.revision += 1;
        }
        let mut removed = Vec::new();
        while self.messages.last().is_some_and(is_error_turn) {
            self.messages.pop();
            removed.push(self.ids.pop().expect("message and entry id are paired"));
        }
        (patched, removed)
    }

    pub fn needs_reply(&self) -> bool {
        // 工具的图片、文档和扩展注入都是合成的 user 消息，不能遮住未完成的提问。
        self.messages
            .iter()
            .rev()
            .find(|m| m.role != "tool" && !(m.role == "user" && m.synthetic))
            .is_some_and(|m| {
                m.starts_turn()
                    || (m.role == "assistant"
                        && m.tool_calls.as_ref().is_some_and(|c| !c.is_empty()))
            })
    }

    /// 日志可能在一批工具结果写到一半时中断。按调用 ID 匹配，保留原调用顺序。
    pub fn pending_calls(&self) -> impl Iterator<Item = &ToolCall> {
        let end = self
            .messages
            .iter()
            .rposition(|m| m.role != "tool")
            .map_or(0, |i| i + 1);
        let (before, results) = self.messages.split_at(end);
        let calls = before
            .last()
            .filter(|m| m.role == "assistant")
            .and_then(|m| m.tool_calls.as_deref())
            .unwrap_or_default();
        let done: HashSet<_> = results
            .iter()
            .filter_map(|m| m.tool_call_id.as_deref())
            .collect();
        calls
            .iter()
            .filter(move |call| !done.contains(call.id.as_str()))
    }

    pub(crate) fn tokens(&self, reported: Option<i64>) -> Option<i64> {
        if self.watermark_stale { None } else { reported }
    }

    /// 只归档本地已有日志 ID 的完整轮次。进行中的输入和工具调用不占保留名额。
    pub(crate) fn compact_range(
        &self,
        keep_last_turns: usize,
        active: bool,
    ) -> Option<std::ops::Range<usize>> {
        let messages = &self.messages;
        let start = (1 + self.prefix_len..messages.len()).find(|&i| {
            self.ids[i].is_some()
                && !matches!(messages[i].compaction, Some(Compaction::Session { .. }))
        })?;
        let mut end = messages.len();
        if self.needs_reply() || messages.last().is_some_and(is_error_turn) {
            // 引导消息仍属于正在执行的任务，整个任务都要留给下一步。
            end = messages[start..].iter().rposition(|m| {
                m.starts_turn()
                    && !(active && m.follow_up == Some(crate::config::FollowUpMode::Steer))
            })? + start;
        }
        if keep_last_turns > 0 {
            let (index, _) = messages[start..end]
                .iter()
                .enumerate()
                .rev()
                .filter(|(_, m)| m.starts_turn())
                .nth(keep_last_turns - 1)?;
            end = start + index;
        }
        (start < end).then_some(start..end)
    }

    pub(crate) fn fold(
        &mut self,
        range: std::ops::Range<usize>,
        id: String,
        message: Message,
        event: CompactEvent,
    ) {
        self.messages.splice(range.clone(), [message]);
        self.ids.splice(range, [Some(id)]);
        if let CompactEvent::Session { path, .. } = &event {
            self.windows.push(path.clone());
        }
        self.compactions.push(event);
        self.watermark_stale = true;
        self.revision += 1;
    }

    /// 替换渲染后的系统消息，并生成用于恢复提示词的增量记录。
    pub(crate) fn sync_system(&mut self) -> Option<EntryData> {
        self.messages[0] =
            Message::system_with_sections(self.prompt.render(), self.prompt.sections());
        if self.prompt == self.logged {
            return None;
        }
        let verbatim = self.prompt.is_verbatim();
        let mut sections = match &self.prompt {
            SystemPrompt::Verbatim(text) => vec![Section {
                name: PREAMBLE.into(),
                text: text.clone(),
            }],
            SystemPrompt::Built(current) => current
                .iter()
                .filter(|(name, text)| {
                    self.logged.is_verbatim() || self.logged.get(name) != Some(text.as_str())
                })
                .map(|(name, text)| Section {
                    name: name.clone(),
                    text: text.clone(),
                })
                .collect(),
        };
        // 空节删除旧的工具说明，避免恢复时再次加入。
        if !verbatim
            && self.prompt.get(CAPABILITIES).is_none()
            && self.logged.get(CAPABILITIES).is_some()
        {
            sections.push(Section {
                name: CAPABILITIES.into(),
                text: String::new(),
            });
        }
        if sections.is_empty() {
            return None;
        }
        self.logged.clone_from(&self.prompt);
        self.revision += 1;
        Some(EntryData::System { verbatim, sections })
    }

    pub(crate) fn rebase(&mut self, fix: impl Fn(&Path) -> PathBuf) {
        for w in &mut self.windows {
            *w = fix(w);
        }
        for e in &mut self.compactions {
            match e {
                crate::event::CompactEvent::Tool { path, .. }
                | crate::event::CompactEvent::Summary { path, .. }
                | crate::event::CompactEvent::Session { path, .. } => *path = fix(path),
            }
        }
        // 暂存阶段没有写过日志，第一次提交前更新结构化路径和给模型看的头区。
        // 只改由压缩器生成的路径，不替换用户正文中恰好相同的字符串。
        for m in &mut self.messages {
            Self::rebase_message(m, &fix);
        }

        self.revision += 1;
    }

    pub(crate) fn rebase_message(m: &mut Message, fix: &impl Fn(&Path) -> PathBuf) {
        if let Some(Content::Parts(parts)) = &mut m.content {
            for part in parts {
                if let crate::llm::ContentPart::Attachment(a) = part {
                    a.path = fix(&a.path);
                }
            }
        }
        let Some(compaction) = &mut m.compaction else {
            return;
        };
        let path = match compaction {
            Compaction::Tool { path }
            | Compaction::Summary {
                path: Some(path), ..
            }
            | Compaction::Session { path, .. } => path,
            Compaction::Summary { path: None, .. } => return,
        };
        let new = fix(Path::new(path));
        if let Some(Content::Text(text)) = &mut m.content {
            rebase_summary(text, Path::new(path), &new);
        }
        *path = new.display().to_string();
    }
}

// ---------------------------------------------------------------- 目录与常量
//
// 磁盘布局（`context_dir` / `windows_dir`）住 `config`——一处定义，别处只管用。

/// 窗口摘要消息的开头标记（新格式 `<window_summary path="…">`，便于识别）。
pub const WINDOW_SUMMARY_MARKER: &str = "<window_summary";

/// 旧格式（`[历史窗口: <path>]`）——老会话 `session.jsonl` 里记的投影折叠摘要还是它，
/// 载入去重必须两种都认（见 [`is_window_summary_text`]）。
const LEGACY_WINDOW_SUMMARY_MARKER: &str = "[历史窗口:";

/// 一段文本是不是窗口摘要（新旧两种格式开头都认）。
pub fn is_window_summary_text(s: &str) -> bool {
    let s = s.trim_start();
    s.starts_with(WINDOW_SUMMARY_MARKER) || s.starts_with(LEGACY_WINDOW_SUMMARY_MARKER)
}

/// 按角色列出可见文本和工具调用。长记录优先保留问题和每条工具结果的首尾。
pub(crate) fn summary_input(messages: &[Message], budget: usize) -> Result<String, String> {
    use std::fmt::Write;
    let mut lines = Vec::with_capacity(messages.len());
    for m in messages {
        let mut line = format!("{}: {}", m.role, m.content_text());
        for call in m.tool_calls.iter().flatten() {
            let _ = write!(
                line,
                "\n{}({})",
                call.function.name, call.function.arguments
            );
        }
        if let Some(Content::Parts(parts)) = &m.content {
            for part in parts {
                if let crate::llm::ContentPart::Attachment(a) = part {
                    let _ = write!(line, "\n[附件 {} {}]", a.name, a.path.display());
                }
            }
        }
        lines.push(line);
    }
    // 服务端已经可能拒绝了整段原请求。为摘要指令留出空间，按 UTF-8 边界截断超长记录。
    let limit = budget.saturating_sub(512).saturating_sub(lines.len());
    let mut spare = limit;
    let mut lengths: Vec<_> = lines.iter().map(String::len).collect();
    lengths.sort_unstable();
    let mut cap = limit;
    for (i, len) in lengths.into_iter().enumerate() {
        cap = spare / (lines.len() - i);
        if len > cap {
            if cap < 24 {
                return Err("摘要输入预算不足，已保留原消息".into());
            }
            break;
        }
        spare -= len;
    }
    let mut out = String::new();
    for line in lines {
        if line.len() <= cap {
            out.push_str(&line);
        } else {
            let n = cap.saturating_sub(5) / 2;
            out.push_str(&line[..line.floor_char_boundary(n)]);
            out.push_str("[…]");
            out.push_str(&line[line.ceil_char_boundary(line.len() - n)..]);
        }
        out.push('\n');
    }
    Ok(out)
}

pub(crate) fn saved_body(path: &Path, body: &str) -> String {
    format!(
        "header! {{ \"saved\": {} }}\n\n{}",
        serde_json::to_string(&path.display().to_string()).expect("路径可序列化"),
        body
    )
}

/// 只重建由本模块写出的头区，保留摘要正文和用户文本。
pub(crate) fn rebase_summary(text: &mut String, old: &Path, new: &Path) {
    if old == new {
        return;
    }
    if let Some(body) = text.strip_prefix(&saved_body(old, "")) {
        *text = saved_body(new, body);
    } else if let Some(body) = text.strip_prefix(&window_header(old)) {
        *text = window_header(new) + body;
    }
}

// ---------------------------------------------------------------- 落盘
//
// 落盘本身住 `crate::Storage`（`store()`：内容寻址 + 原子写都在那儿）——这里只管
// 「什么时候写、写哪个前缀」，即 `context/`（压缩原文）与 `windows/`（窗口块）两个目录的用法。

/// 压缩事件（定义已搬去 [`crate::event`]；这里再导出，`crate::context::CompactEvent` 路径不变）。
pub use crate::event::CompactEvent;

/// JSON 美化（缩进 1 空格）——落盘原文 / `--mode transcript` 用。
pub fn pretty_indent1(value: &Value) -> String {
    let mut buf = Vec::new();
    let formatter = serde_json::ser::PrettyFormatter::with_indent(b" ");
    let mut ser = serde_json::Serializer::with_formatter(&mut buf, formatter);
    if value.serialize(&mut ser).is_err() {
        return String::new();
    }
    String::from_utf8(buf).unwrap_or_default()
}

// ---------------------------------------------------------------- 窗口块读取与摘要

/// 读落盘的窗口块 / 压缩原文：JSON 数组或 JSONL 都支持；纯文本（工具输出）→ 空。
pub fn load_window_dicts(path: &Path) -> Vec<Value> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    if text.trim_start().starts_with('[') {
        return serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default();
    }
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v.is_object())
        .collect()
}

/// 文本节点转义：只动 `&` / `<` / `>`（引号、换行保持原样）——防止正文里的
/// `</user>` / `<window_summary>` 之类把 XML 边界搞坏。
pub(crate) fn xml_escape_text(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// 属性值转义（在文本转义基础上把双引号也转掉）。
pub(crate) fn xml_escape_attr(s: &str) -> String {
    xml_escape_text(s).replace('"', "&quot;")
}

fn window_header(path: &Path) -> String {
    let path = xml_escape_attr(&path.display().to_string());
    format!("{WINDOW_SUMMARY_MARKER} path=\"{path}\">")
}

/// 归档和重建窗口摘要共用同一格式。
pub(crate) fn window_summary_text(path: &Path, body: &str) -> String {
    render_window(window_header(path), body)
}

fn render_window(header: String, body: &str) -> String {
    let body = if body.is_empty() {
        "（无可摘要内容）"
    } else {
        body
    };
    format!("{header}\n{body}\n</window_summary>")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::LockExt;
    use crate::{Storage, StoreType};

    #[test]
    fn sanitize_only_removes_assistant_failures() {
        let mut context = Context::new(SystemPrompt::verbatim("[请求失败] system"));
        assert_eq!(context.sanitize(), (0, vec![]));
        context.append(
            Message::user("[请求失败] 这是什么意思？"),
            Some("e2".into()),
        );
        let before = context.clone();
        context.append(Message::assistant("[请求失败] timeout"), Some("e3".into()));
        assert_eq!(context.sanitize(), (0, vec![Some("e3".into())]));
        assert!(context.needs_reply());
        assert_eq!(context.ids(), before.ids());
        assert_eq!(context.messages().len(), 2);
        context.append(
            Message {
                model: Some("test".into()),
                ..Message::assistant("[请求失败] 是一个本地提示")
            },
            Some("e4".into()),
        );
        assert_eq!(context.sanitize(), (0, vec![]));
        assert!(!context.needs_reply());
    }

    /// 测试用数据目录：跟随进程级 `PIE_HOME`（`pie_dir_tmp` + `env_lock` 那套）。
    fn storage() -> Storage {
        Storage::default()
    }

    /// 落一段压缩原文 → 路径（`StoreType::Raw` 的薄包装，只为测试读起来短）。
    fn raw(body: &str, prefix: &str) -> PathBuf {
        let session = storage().session_dir("test-session");
        storage()
            .store(Some(&session), StoreType::Raw { prefix, body })
            .unwrap()
    }

    /// 测试会改进程级 `PIE_HOME` → 用全局锁把它们串行化（与 `llm` 的测试共用同一把锁）。
    /// 某个测试 panic 后锁会中毒（这不是错误，只是个测试挂了）→ 继续拿锁，别连锁失败。
    fn env_lock() -> std::sync::MutexGuard<'static, ()> {
        crate::config::ENV_LOCK.lock_ok()
    }

    fn pie_dir_tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pie-ctx-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        crate::config::set_env("PIE_HOME", &dir);
        dir
    }

    fn long_body(n: usize) -> String {
        (1..=n).map(|i| format!("line {i}\n")).collect()
    }

    #[test]
    fn content_hash_dedupes_identical_blobs() {
        let _g = env_lock();
        let dir = pie_dir_tmp("hash");
        let a = raw("same", "bash");
        let b = raw("same", "bash");
        assert_eq!(a, b, "同内容只落一份");
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "same");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 工具级：保护窗口外的长输出落盘成指针 + head/tail 预览，原文可完整取回。
    #[test]
    fn summary_budget_preserves_short_messages_and_utf8_boundaries() {
        let mut answer = Message::assistant(format!("开头{}结尾", "中文".repeat(200)));
        answer.reasoning_content = Some("private reasoning".into());
        let messages = [Message::user("task"), answer, Message::user("correction")];
        let text = summary_input(&messages, 700).unwrap();
        assert!(text.len() <= 700 - 512);
        assert!(text.contains("user: task") && text.contains("user: correction"));
        assert!(text.contains("开头") && text.contains("[…]") && text.contains("结尾"));
        assert!(!text.contains("private reasoning"));
        assert!(summary_input(&messages, 530).is_err());
    }

    #[test]
    fn retention_counts_only_completed_turns() {
        let mut ctx = Context::new(SystemPrompt::verbatim("sys"));
        assert_eq!(ctx.compact_range(0, false), None);
        for (i, m) in [
            Message::user("a"),
            Message::assistant("b"),
            Message::user("c"),
            Message::assistant("d"),
            Message::user("pending"),
        ]
        .into_iter()
        .enumerate()
        {
            ctx.append(m, Some(format!("e{i}")));
        }
        assert_eq!(ctx.compact_range(0, true), Some(1..5));
        assert_eq!(ctx.compact_range(1, true), Some(1..3));
        assert_eq!(ctx.compact_range(2, false), None);
        assert_eq!(ctx.compact_range(usize::MAX, false), None);
    }

    #[test]
    fn shell_spill_is_set_on_the_message_for_replay() {
        let _g = env_lock();
        let dir = pie_dir_tmp("spill");
        let full = raw(&long_body(200), "bash");
        // 这正是 `Pie::turn` 回填工具结果时做的事：标工具级元数据，顺手产一条事件
        let mut msg = Message::tool_result("c1", "bash", "line 1\n...\nline 200\n");
        msg.compaction = Some(Compaction::tool(&full));
        assert_eq!(
            msg.compaction,
            Some(Compaction::tool(&full)),
            "落盘即工具级"
        );
        assert_eq!(
            msg.compaction.as_ref().and_then(Compaction::path),
            Some(full.to_str().unwrap())
        );
        // 没落盘 → 不标
        let plain = Message::tool_result("c2", "read", "x");
        assert!(plain.compaction.is_none());

        let entry = CompactEvent::tool("bash", &full);
        assert_eq!(entry.level(), 1);
        match &entry {
            CompactEvent::Tool { tool, .. } => assert_eq!(tool, "bash"),
            other => panic!("期望工具级事件：{other:?}"),
        }
        // 关键：原文落在**会话目录**的 `context/` 下（删会话目录 = 一起回收，不再有引用扫描）
        assert_eq!(
            full.parent(),
            Some(
                storage()
                    .session_dir("test-session")
                    .join("context")
                    .as_path()
            )
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn window_pointer_escapes_path() {
        let text = window_summary_text(Path::new("a&b\""), "done");
        assert!(text.contains("a&amp;b&quot;"));
    }
}
