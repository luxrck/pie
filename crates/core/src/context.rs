//! [`Context`] 保存当前可见的消息序列，包括系统提示和压缩后的替换消息。
//! [`crate::session::Session`] 负责记录变更，按需还原完整转录。
//!
//! ⚠ 落盘原文（`context/` / `windows/`）**没有回收路径**：引用扫描 + `context gc` 那一层已退场
//! （`docs/session-state.md §6`：目录边界替代了引用追踪），所以这里只管写、不管删。
//!
//! `/compact` 用模型摘要替换已完成的消息区间。`/clear` 在本地归档同一区间，留下原文指针。
//! 工具自身的输出上限和全文落盘独立于这两种操作。

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::llm::{Content, ContentPart, Message, ToolCall};

pub(crate) const ATTACHMENTS_NOTE: &str = "（以下是上一条工具结果里的附件）";

/// 模型请求失败时补进历史的那条 assistant 消息的前缀（与 `cancel::CANCEL_TEXT` 同款用途：
/// 让「回合没产出」这件事在历史里留下一条**能认出来**的 assistant 消息，而不是留个悬空提问）。
pub const ERROR_TURN_PREFIX: &str = "[请求失败] ";

/// 这条消息是「请求失败」的收尾消息吗？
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
/// —— 一条用户没写过的消息），留着占位既保住
/// 上下文、又不会撞 400（`content or tool_calls must be set`）。
pub(crate) const INTERRUPTED_REPLY: &str = "[上一次回复不完整：内容缺失]";

/// 模型视图中的替换消息和会话压缩记录共用这一份元数据。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Compaction {
    pub kind: CompactionKind,
    pub path: PathBuf,
    pub folded: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_before: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CompactionKind {
    Summary,
    Session,
}

impl Compaction {
    pub(crate) fn message(self, text: String) -> Message {
        let mut message = match self.kind {
            CompactionKind::Summary => Message::assistant(text),
            CompactionKind::Session => Message::system(text),
        };
        message.compaction = Some(self);
        message
    }
}

/// 日志按完成顺序写入，模型和回放按 assistant 声明的调用顺序读取。
pub(crate) fn insert_message(messages: &mut Vec<Message>, message: Message) -> usize {
    let mut index = messages.len();
    if message.role == "tool"
        && messages.last().is_some_and(|m| m.role == "tool")
        && let Some(start) = messages.iter().rposition(|m| m.role != "tool")
        && let Some(calls) = &messages[start].tool_calls
    {
        // 已有的结果是有序子序列。跳过尚未返回的调用，找到本条结果的位置。
        let mut next = start + 1;
        for call in calls {
            if message.tool_call_id.as_ref() == Some(&call.id) {
                index = next;
                break;
            }
            if messages.get(next).and_then(|m| m.tool_call_id.as_ref()) == Some(&call.id) {
                next += 1;
            }
        }
    }
    messages.insert(index, message);
    index
}

/// 当前轮次可使用的消息视图。完整转录和追加日志由 Session 管理。
/// 只有首条非归档的 system 消息才是提示词。
#[derive(Debug, Clone, Default)]
pub struct Context {
    messages: Vec<Message>,
}

impl Context {
    pub(crate) fn cancelled_calls(&self) -> Vec<Message> {
        self.pending_calls()
            .map(|call| {
                let mut message =
                    Message::tool_result(&call.id, &call.function.name, crate::cancel::CANCEL_TEXT);
                message.status = Some(crate::tools::Status::Cancelled);
                message
            })
            .collect()
    }

    // 成批投递工具附件。恢复时也从已提交的结果重建，避免遗漏先完成的调用。
    pub(crate) fn attachments(&self) -> Option<Message> {
        let messages = self.messages();
        let start = messages
            .iter()
            .rposition(|m| m.role != "tool")
            .map_or(0, |i| i + 1);
        let mut files = Vec::new();
        for msg in &messages[start..] {
            if let Some(Content::Parts(parts)) = &msg.tool_files {
                for part in parts {
                    if let ContentPart::Attachment(file) = part {
                        files.push(file.clone());
                    }
                }
            }
        }
        (!files.is_empty()).then(|| Message::user_with_attachments(ATTACHMENTS_NOTE, &files))
    }

    pub fn new(first: Message) -> Self {
        Self {
            messages: vec![first],
        }
    }

    pub fn messages(&self) -> &[Message] {
        &self.messages
    }

    /// 当前 system prompt 的**分节**（名字 → 正文，顺序即渲染顺序）。
    ///
    /// 整份照抄（`chat(messages)` 给的 system）时只有 `preamble` 一节。
    pub fn sections(&self) -> Vec<(String, String)> {
        let Some(system) = self.system() else {
            return vec![];
        };
        match &system.sections {
            Some(sections) => sections
                .iter()
                .filter(|s| !s.text.trim().is_empty())
                .map(|s| (s.name.clone(), s.text.clone()))
                .collect(),
            None => {
                let text = system.content_text();
                if text.trim().is_empty() {
                    vec![]
                } else {
                    vec![(crate::config::PREAMBLE.into(), text)]
                }
            }
        }
    }

    pub fn system(&self) -> Option<&Message> {
        self.messages
            .first()
            .filter(|m| m.role == "system" && m.compaction.is_none())
    }

    /// 更新提示词时沿用原日志 ID。没有提示词的视图要保留原来的首条消息。
    pub(crate) fn replace_system(&mut self, mut message: Message) {
        debug_assert!(message.role == "system" && message.compaction.is_none());
        if self.system().is_some() {
            message.id = self.messages[0].id.take();
            self.messages[0] = message;
        } else {
            self.messages.insert(0, message);
        }
    }

    pub(crate) fn append(&mut self, message: Message) -> usize {
        insert_message(&mut self.messages, message)
    }

    pub(crate) fn inherit(&mut self, mut prefix: Vec<Message>) {
        for m in &mut prefix {
            m.id = None;
        }
        let start = usize::from(self.system().is_some());
        self.messages.splice(start..start, prefix);
    }

    /// 保留重建的提示词和父会话前缀，只追加本地消息。缺少初始提示词的日志没有对应 ID。
    pub(crate) fn restore(&mut self, initial_id: Option<String>, mut restored: Vec<Message>) {
        if self.system().is_some() {
            if initial_id.is_some() && restored.first().is_some_and(|m| m.id == initial_id) {
                restored.remove(0);
            }
            self.messages[0].id = initial_id;
        }
        // 回放时保留本地失败记录，直到重试时才由 sanitize 移除。
        let mut patched = 0usize;
        let mut first_patched = 0usize;
        let mut failed_kept = 0usize;
        for (i, m) in restored.iter_mut().enumerate() {
            // DeepSeek 思考模式要求工具调用带有 reasoning_content。
            if m.tool_calls.is_some() && m.reasoning_content.is_none() {
                m.reasoning_content = Some(String::new());
            }
            if m.repair() {
                if patched == 0 {
                    first_patched = i;
                }
                patched += 1;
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
    }

    /// 原地修补空回复，取出尾部失败记录，交给 Session 逐条写入 drop。
    pub(crate) fn sanitize(&mut self) -> (usize, Vec<String>) {
        let mut patched = 0;
        for message in &mut self.messages {
            if message.repair() {
                patched += 1;
            }
        }
        let mut removed = Vec::new();
        while self.messages.last().is_some_and(is_error_turn) {
            if let Some(id) = self.messages.pop().unwrap().id {
                removed.push(id);
            }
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

    /// 只归档本地已有日志 ID 的完整轮次。进行中的输入和工具调用不占保留名额。
    pub(crate) fn compact_range(
        &self,
        keep_last_turns: usize,
        active: bool,
    ) -> Option<std::ops::Range<usize>> {
        let messages = &self.messages;
        let offset = usize::from(self.system().is_some());
        let start = (offset..messages.len()).find(|&i| {
            messages[i].id.is_some()
                && !messages[i]
                    .compaction
                    .as_ref()
                    .is_some_and(|c| c.kind == CompactionKind::Session)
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

    pub(crate) fn fold(&mut self, range: std::ops::Range<usize>, message: Message) {
        self.messages.splice(range, [message]);
    }

    pub(crate) fn rebase(&mut self, fix: impl Fn(&Path) -> PathBuf) {
        // 暂存阶段没有写过日志，第一次提交前更新结构化路径和给模型看的头区。
        // 只改由压缩器生成的路径，不替换用户正文中恰好相同的字符串。
        for m in &mut self.messages {
            m.rebase(&fix);
        }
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
    let header = crate::tools::header::render(&[(
        "saved".into(),
        Value::String(path.display().to_string()),
    )]);
    format!("{header}\n\n{body}")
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
    let header = window_header(path);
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
    use crate::entry::EntryData;
    use crate::sync::LockExt;
    use crate::{Storage, StoreType};

    #[test]
    fn replace_system_preserves_the_prompt_id_and_later_system_messages() {
        let mut context = Context::new(Message {
            id: Some("e1".into()),
            ..Message::system("before")
        });
        context.append(Message::user("question"));
        context.append(Message::system("later"));
        context.replace_system(Message::system("after"));
        let system = context.system().unwrap();
        assert_eq!(system.id.as_deref(), Some("e1"));
        assert_eq!(system.content_text(), "after");
        assert_eq!(context.messages().len(), 3);
        assert_eq!(context.messages()[2].content_text(), "later");
    }

    #[test]
    fn missing_prompt_never_costs_the_first_message() {
        let mut empty = Context::default();
        assert!(empty.system().is_none());
        empty.replace_system(Message::system("new"));
        assert_eq!(empty.messages().len(), 1);

        let archive = Compaction {
            kind: CompactionKind::Session,
            path: "archive".into(),
            folded: 2,
            tokens_before: None,
        }
        .message("archived".into());
        for first in [Message::user("question"), archive] {
            let mut context = Context::new(first.clone());
            context.append(Message::system("later"));
            assert!(context.system().is_none());
            context.replace_system(Message::system("new"));
            assert_eq!(context.messages().len(), 3);
            assert_eq!(context.messages()[1].content_text(), first.content_text());
            assert_eq!(context.messages()[1].compaction, first.compaction);
        }
    }

    #[test]
    fn repairing_a_partial_reply_preserves_its_id() {
        let mut context = Context::new(Message {
            id: Some("e2".into()),
            ..Message::assistant("")
        });
        assert_eq!(context.sanitize(), (1, vec![]));
        let reply = &context.messages()[0];
        assert!(reply.synthetic);
        assert_eq!(reply.id.as_deref(), Some("e2"));
        assert_eq!(reply.content_text(), INTERRUPTED_REPLY);
        assert_eq!(context.sanitize(), (0, vec![]));
    }

    #[test]
    fn sanitize_only_removes_assistant_failures() {
        let mut context = Context::new(Message::system("[请求失败] system"));
        assert_eq!(context.sanitize(), (0, vec![]));
        context.append(Message {
            id: Some("e2".into()),
            ..Message::user("[请求失败] 这是什么意思？")
        });
        let before = context.clone();
        context.append(Message {
            id: Some("e3".into()),
            ..Message::assistant("[请求失败] timeout")
        });
        assert_eq!(context.sanitize(), (0, vec!["e3".to_string()]));
        assert!(context.needs_reply());
        assert_eq!(context.messages()[1].id, before.messages()[1].id);
        assert_eq!(context.messages().len(), 2);
        context.append(Message {
            model: Some("test".into()),
            ..Message::assistant("[请求失败] 是一个本地提示")
        });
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

    /// 生成用于落盘测试的长文本。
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
        let mut ctx = Context::new(Message::system("sys"));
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
            ctx.append(Message {
                id: Some(format!("e{i}")),
                ..m
            });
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
        let mut msg = Message::tool_result("c1", "bash", "preview");
        msg.spill = Some(full.clone());
        let entry = EntryData::from_message(msg);
        assert!(entry.compaction().is_none());
        let restored = entry.message().unwrap();
        assert_eq!(restored.spill.as_ref(), Some(&full));
        assert!(restored.compaction.is_none());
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
