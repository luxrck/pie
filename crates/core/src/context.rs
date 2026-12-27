//! 上下文管理层：三级压缩（工具级 / 轮次级 / 会话级）+ 原文落盘指针。
//!
//! ⚠ 落盘原文（`context/` / `windows/`）**没有回收路径**：引用扫描 + `context gc` 那一层已退场
//! （`docs/session-state.md §6`：目录边界替代了引用追踪），所以这里只管写、不管删。
//!
//! 消息是扁平 `Vec<Message>`（没有类层级），靠 `role` + `compaction` + `synthetic` 判定，
//! 三种压缩都以「就地改写消息列表」实现：
//!   - **工具级**（level 1）：`keep_last_steps` 个 step 批次**之外**的 tool 输出，行数超过
//!     `head+tail` 就全文落盘 + 头部/尾部留预览，头区给 `header! { "saved": "<path>" }`；
//!   - **轮次级**（level 2）：已完成的轮次（最后一个 user 之前的）压成一条摘要 assistant
//!     （user 保留），原文落盘成 `[轮次原文已保存: <path>]`，摘要只留模型最终输出；
//!   - **会话级**（level 3）：当前轮之前的整段历史落盘成**窗口块**
//!     （`~/.pie/context/session-<hash>`；被会话 meta 的 `compaction_events` 引用，GC 不碰。`/clear` 归档的窗口块
//!     另在会话目录的 `windows/`，见 `Storage::session_windows`），
//!     插一条 `<window_summary path="…">` 摘要 system 消息，旧窗口摘要继续留在上下文里；
//!   - 压缩级别**只升不降**；落盘按内容 hash 寻址（同内容只存一份）。
//!
//! 两个驱动入口：`maybe_compact`（自动，**只看 API 上报的水位**：上一次 `usage.prompt_tokens`
//! ≥「可用输入预算」的 `soft_ratio` 就压，各级压到不能再压）与 `compact`（手动 `/compact`，不看水位）。
//!
//! **不做 token 估算**：水位只有两个来源 —— 服务端上报的 `prompt_tokens`（准），以及
//! 「还没有任何上报」（首次请求前）时**不压**。单条消息的有界由工具层负责
//! （`read` / `bash` 的 `_max_lines` / `_max_bytes` + 超限落盘），服务端预检算最后一道。

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::Value;

use crate::config::{Config, Storage, StoreType};
use crate::llm::{Compaction, Content, Message};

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

/// 工具级压缩时中间省略的标记（turn 级也用同一个，格式对齐）。
const TOOL_GAP: &str = "...[中间省略]...";

/// 落盘正文的统一头：在（原文/消息体）前面加一行 `header! { "saved": "<path>" }` + 空行。
/// tool（头尾预览）与 turn（最终答复）共用。
fn saved_body(path: &Path, body: &str) -> String {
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
// 落盘本身住 `config::Storage`（`store()`：内容寻址 + 原子写都在那儿）——这里只管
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

/// 把落盘的窗口块切成轮次：一个非 synthetic 的 user 开启一轮，其后的无 tool_calls 的 assistant
/// 文本是「最终输出」。返回 `(用户输入, 最终回复)`（回复可为空）。
fn collect_turns(dicts: &[Value]) -> Vec<(String, String)> {
    let mut turns: Vec<(String, String)> = Vec::new();
    let mut q: Option<String> = None;
    let mut final_text = String::new();
    for d in dicts {
        let role = d.get("role").and_then(Value::as_str).unwrap_or("");
        let synthetic = d.get("synthetic").and_then(Value::as_bool).unwrap_or(false);
        let quote = |d: &Value| -> String {
            let content = d.get("content").cloned().unwrap_or(Value::Null);
            let text = Content::from_value(content)
                .map(|c| c.text())
                .unwrap_or_default();
            if text.is_empty() {
                "[图片输入]".to_string()
            } else {
                // 摘要也是要去看的正文：颜色码 / `\r` 覆盖过的中间态一律剔掉
                crate::text::sanitize(&text)
            }
        };
        if role == "user"
            && !synthetic
            && d["follow_up"] == "steer"
            && let Some(q) = &mut q
        {
            q.push('\n');
            q.push_str(&quote(d));
        } else if role == "user" && !synthetic {
            if let Some(q0) = q.take() {
                turns.push((q0, std::mem::take(&mut final_text)));
            }
            q = Some(quote(d));
        } else if role == "assistant" && q.is_some() && d.get("tool_calls").is_none() {
            let content = d.get("content").cloned().unwrap_or(Value::Null);
            if !content.is_null() {
                let text = Content::from_value(content)
                    .map(|c| c.text())
                    .unwrap_or_default();
                // 窗口摘要已有自己的归档路径，只摘录轮次的回复，不复制内部指针。
                let answer =
                    if d.pointer("/compaction/kind").and_then(Value::as_str) == Some("turn") {
                        let body = crate::header::strip_headers(&text);
                        body.strip_prefix(TOOL_GAP)
                            .and_then(|s| s.strip_prefix('\n'))
                            .unwrap_or(body)
                    } else {
                        &text
                    };
                final_text = crate::text::sanitize(answer);
            }
        }
    }
    if let Some(q0) = q.take() {
        turns.push((q0, final_text));
    }
    turns
}

/// 文本节点转义：只动 `&` / `<` / `>`（引号、换行保持原样）——防止正文里的
/// `</user>` / `<window_summary>` 之类把 XML 边界搞坏。
fn xml_escape_text(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// 属性值转义（在文本转义基础上把双引号也转掉）。
fn xml_escape_attr(s: &str) -> String {
    xml_escape_text(s).replace('"', "&quot;")
}

/// 规则式会话摘要（XML）：保留开头 `head` 轮 + 末尾 `tail` 轮，每轮只留
/// `<user>用户输入</user>` + `<assistant>模型最终回复</assistant>`（空回复则不打 `<assistant>`），
/// 中间被省略的轮次用 `<omitted turns="N"/>` 占位；正文做 XML 转义。
fn render_turns_xml(turns: &[(String, String)], head: usize, tail: usize) -> String {
    let total = turns.len();
    if total == 0 {
        return String::new();
    }
    let omitted = total.saturating_sub(head.saturating_add(tail));
    let parts: Vec<&[(String, String)]> = if omitted > 0 {
        vec![&turns[..head], &turns[total - tail..]]
    } else {
        vec![turns]
    };

    let mut lines: Vec<String> = Vec::new();
    for (i, part) in parts.iter().enumerate() {
        let mut prev: Option<&(String, String)> = None;
        for turn in part.iter() {
            if prev == Some(turn) {
                continue; // 相邻重复合并（不影响省略轮数：按原轮数算）
            }
            prev = Some(turn);
            lines.push(format!("<user>{}</user>", xml_escape_text(&turn.0)));
            if !turn.1.is_empty() {
                lines.push(format!(
                    "<assistant>{}</assistant>",
                    xml_escape_text(&turn.1)
                ));
            }
        }
        if omitted > 0 && i == 0 {
            lines.push(format!("<omitted turns=\"{omitted}\"/>"));
        }
    }
    lines.join("\n")
}

/// 规则式会话摘要：保留开头 `head` 轮 + 末尾 `tail` 轮，只留「用户输入 + 模型最终回复」，
/// 中间被省略的轮次显式标注（`<omitted turns="N"/>`）。
pub fn summarize_turns(dicts: &[Value], head: usize, tail: usize) -> String {
    render_turns_xml(&collect_turns(dicts), head, tail)
}

/// 历史窗口的摘要文本：`<window_summary path="…">` + 规则式轮次摘要 XML（自己读盘）。
pub fn build_window_summary(path: &Path, head: usize, tail: usize) -> String {
    let body = summarize_turns(&load_window_dicts(path), head, tail);
    window_summary_text(path, &body)
}

fn window_header(path: &Path) -> String {
    let path = xml_escape_attr(&path.display().to_string());
    format!("{WINDOW_SUMMARY_MARKER} path=\"{path}\">")
}

/// 归档和重建窗口摘要共用同一格式。
pub(crate) fn window_summary_text(path: &Path, body: &str) -> String {
    render_window(window_header(path), body)
}

pub(crate) fn recovered_window_summary(body: &str) -> String {
    render_window(format!("{WINDOW_SUMMARY_MARKER}>"), body)
}

fn render_window(header: String, body: &str) -> String {
    let body = if body.is_empty() {
        "（无可摘要内容）"
    } else {
        body
    };
    format!("{header}\n{body}\n</window_summary>")
}

/// **会话级压缩（第三级，level 3）**：把当前窗口的历史（`messages[1..]`，旧窗口摘要除外）
/// 写进会话目录的 `windows/` 成一块窗口块，并按「system + 各窗口摘要」重开窗口。
/// 返回（新块路径, 流水事件）；没有可归档的内容 → `Ok(None)`；落盘失败 → `Err`（调用方**不动窗口**）。
///
/// ⚠ **只有用户手动触发**（`Session::clear_window` ← `/clear`）：换窗口会让当前轮的工作记忆
/// （刚读的文件、跑的命令）只剩摘要，自动做会让模型莫名「失忆」—— 所以自动压缩只做
/// 工具级（level 1）/ 轮次级（level 2），这一级留给用户。
///
/// 旧窗口摘要（`system` + level 3）不入档（否则「摘要的摘要」层层嵌套），而是留在窗口里
/// —— 重开后的摘要链是连续的一段。
pub fn compact_session(
    messages: &mut Vec<Message>,
    config: &crate::config::SessionCompaction,
    storage: &Storage,
    session: &Path,
) -> std::io::Result<Option<(PathBuf, CompactEvent)>> {
    compact_session_tracked(messages, &mut None, config, storage, session, None)
}

/// 会话级压缩（**带记账**）：把"窗口里被归档的那段"写成一条 `compaction{kind:session}`。
pub fn compact_session_tracked(
    messages: &mut Vec<Message>,
    tracked: &mut Option<&mut Tracked<'_>>,
    config: &crate::config::SessionCompaction,
    storage: &Storage,
    session: &Path,
    tokens_before: Option<usize>,
) -> std::io::Result<Option<(PathBuf, CompactEvent)>> {
    if messages.len() <= 1 {
        return Ok(None);
    }
    // 先算成 owned（下面要整体改写 messages，不能再借它）
    let (dicts, old_summaries): (Vec<Value>, Vec<Message>) = {
        let span = &messages[1..];
        let archivable: Vec<Value> = span
            .iter()
            .filter(|m| {
                !(m.role == "system" && matches!(m.compaction, Some(Compaction::Session { .. })))
            })
            .filter_map(|m| serde_json::to_value(m).ok())
            .collect();
        let kept: Vec<Message> = span
            .iter()
            .filter(|m| {
                m.role == "system" && matches!(m.compaction, Some(Compaction::Session { .. }))
            })
            .cloned()
            .collect();
        (archivable, kept)
    };
    if dicts.is_empty() {
        return Ok(None);
    }
    // 记账：被归档的是 `[1, len-1]` 这一段 —— 端点取这一段里**第一条 / 最后一条真消息**：
    // 换过窗口之后这一段开头全是窗口摘要（`ids` 是 `None`），死取第 1 条就再也拿不到 range，
    // 整条记账被丢掉 → 折叠只留在内存里，重开 / `-r` 就退化回全量（2026-12-12 实测事故）。
    // 有记账表却拿不到 range（视图里全是无 entry 的消息）→ 不归档，不改视图（否则只存内存）。
    let range = tracked
        .as_mut()
        .and_then(|t| t.span_real(1, messages.len().saturating_sub(1)));
    if tracked.is_some() && range.is_none() {
        return Ok(None);
    }
    // 块一律 pretty JSON 数组（与存量块同格式；`load_window_dicts` 两种都读）
    let raw = pretty_indent1(&Value::Array(dicts.clone()));
    let path = storage.store(Some(session), StoreType::Window(&raw))?;
    // 摘要直接拿手上的 dicts 算，不再读一遍盘（消息在内存里要带摘要；entry 不存 text）
    let digest = summarize_turns(&dicts, config.head, config.tail);
    let mut summary = Message::system(window_summary_text(&path, &digest));
    summary.compaction = Some(Compaction::session_at(
        &path,
        Some(dicts.len()),
        tokens_before,
    ));

    // 重开窗口：system 不动，旧摘要留着（不入档），后面接新摘要
    let mut rebuilt: Vec<Message> = Vec::with_capacity(2 + old_summaries.len());
    rebuilt.push(messages[0].clone());
    rebuilt.extend(old_summaries);
    rebuilt.push(summary);
    let rebuilt_len = rebuilt.len();
    *messages = rebuilt;
    if let Some(t) = tracked.as_mut() {
        // 视图：system + 旧摘要们 + 新摘要 —— 与 rebuilt 对齐
        let mut ids: Vec<Option<String>> = vec![t.ids.first().cloned().flatten()];
        ids.extend(std::iter::repeat_n(None, rebuilt_len - 1));
        *t.ids = ids;
        if let Some(range) = range {
            t.ops.push(crate::entry::Compaction {
                kind: crate::entry::CompactionKind::Session,
                target: None,
                range: Some(range),
                text: None,
                path: Some(path.clone()),
                tool: None,
                folded: Some(dicts.len()),
                tokens_before,
                legacy_details: None,
            });
        }
    }
    let event = CompactEvent::session_at(&path, dicts.len(), tokens_before);
    Ok(Some((path, event)))
}

// ---------------------------------------------------------------- 三级压缩

/// step 批次（半开区间）：一次 `assistant(tool_calls)` + 其后的连续 tool 结果。
fn step_batches(flat: &[Message]) -> Vec<(usize, usize)> {
    let mut batches = Vec::new();
    let mut i = 0usize;
    while i < flat.len() {
        let m = &flat[i];
        if m.role == "assistant" && m.tool_calls.as_ref().is_some_and(|c| !c.is_empty()) {
            let mut j = i + 1;
            while j < flat.len() && flat[j].role == "tool" {
                j += 1;
            }
            batches.push((i, j));
            i = j;
        } else {
            i += 1;
        }
    }
    batches
}

/// 最近 `keep` 个 step 批次内 tool 消息的索引（跨轮次滚动保护）。
fn protected_step_tool_indices(flat: &[Message], keep: usize) -> HashSet<usize> {
    let batches = step_batches(flat);
    let keep = keep.max(1);
    let start = batches.len().saturating_sub(keep);
    let mut protected = HashSet::new();
    for (s, e) in &batches[start..] {
        protected.extend((*s..*e).filter(|&i| flat[i].role == "tool"));
    }
    protected
}

/// 压缩时**顺带记账**的那层：视图（messages）+ 与它平行的 entry id + 产出的压缩条目。
///
/// 为什么需要它：压缩要写成 `compaction{range:[from,to]}` / `{target}` 落进 `session.jsonl`，
/// 而压缩器只知道"视图里的第几条" —— `ids` 就是那个翻译表（摘要条是 `None`）。
pub struct Tracked<'a> {
    pub ids: &'a mut Vec<Option<String>>,
    pub ops: Vec<crate::entry::Compaction>,
}

impl Tracked<'_> {
    /// 视图区间 `[from, to]`（含端点）对应的 entry id：两端必须都是真消息（不是摘要条）。
    fn span(&self, from: usize, to: usize) -> Option<(String, String)> {
        let a = self.ids.get(from)?.clone()?;
        let b = self.ids.get(to)?.clone()?;
        Some((a, b))
    }

    /// 同上，但端点取区间里**第一条 / 最后一条真消息**（跳过头尾的摘要条）。
    ///
    /// 会话级压缩（`/clear`）必须走这条：换过一次窗口之后，视图开头是窗口摘要（`ids = None`），
    /// 死取 `from` 永远拿不到端点 → 记账被静默丢掉 → 折叠只存在于内存，重开就退化。
    fn span_real(&self, from: usize, to: usize) -> Option<(String, String)> {
        let span = self.ids.get(from..to.checked_add(1)?)?;
        let first = span.iter().find_map(|id| id.clone())?;
        let last = span.iter().rev().find_map(|id| id.clone())?;
        Some((first, last))
    }
}

/// 工具级压缩：保护窗口之外、还没压过的 tool 消息（从最老开始）落盘成指针 + head/tail 预览。
/// 返回**真正落盘压缩了几条**（短输出不值得压 → 不计）。
fn compact_tools(
    messages: &mut [Message],
    config: &crate::config::ToolCompaction,
    storage: &Storage,
    session: &Path,
    cb: &mut dyn FnMut(CompactEvent),
    tracked: &mut Option<&mut Tracked<'_>>,
) -> usize {
    let protected = protected_step_tool_indices(messages, config.keep_last_steps);
    let mut count = 0usize;
    for (i, m) in messages.iter_mut().enumerate() {
        if m.role != "tool" || m.compaction.is_some() || protected.contains(&i) {
            continue;
        }
        // ⚠ 只压**纯文本**：`Content::Parts` 的 tool 消息（`read` 读到图、图挂在 content 上那种）
        // 正文就一行标记，本来就短到不值得压 —— 先跳过。哪天出现「长正文 + 图」的 parts 消息，
        // 在这里支持即可（把 text part 拿出来做头尾预览 + 落盘，其余 part 原样接回去）。
        let Some(Content::Text(content)) = &m.content else {
            continue;
        };
        let content = content.clone();
        let lines: Vec<&str> = content.lines().collect();
        if lines.len() <= config.head.saturating_add(config.tail) {
            continue;
        }
        let prefix = m.tool_name.clone().unwrap_or_else(|| "tool".to_string());
        let Ok(path) = storage.store(
            Some(session),
            StoreType::Raw {
                prefix: &prefix,
                body: &content,
            },
        ) else {
            continue;
        };
        let mut preview: Vec<String> = lines[..config.head.min(lines.len())]
            .iter()
            .map(|s| s.to_string())
            .collect();
        preview.push(TOOL_GAP.to_string());
        if config.tail > 0 {
            preview.extend(
                lines[lines.len().saturating_sub(config.tail)..]
                    .iter()
                    .map(|s| s.to_string()),
            );
        }
        let preview = preview.join("\n");
        let tool = m.tool_name.clone().unwrap_or_default();
        // 记账视图里必须能指到这条消息的 entry（否则压缩只存在内存里，重开就复原）→
        // 有 `tracked` 却拿不到 id（如 fork 前缀 / 注入消息）时跳过不压。
        let target = tracked
            .as_mut()
            .and_then(|t| t.ids.get(i).cloned().flatten());
        if tracked.is_some() && target.is_none() {
            continue;
        }
        let content = saved_body(&path, &preview);
        m.content = Some(Content::Text(content.clone()));
        m.compaction = Some(Compaction::tool(&path));
        if let (Some(t), Some(target)) = (tracked.as_mut(), target) {
            t.ops.push(crate::entry::Compaction {
                kind: crate::entry::CompactionKind::Tool,
                target: Some(target),
                range: None,
                text: Some(content),
                path: Some(path.clone()),
                tool: Some(tool.clone()),
                folded: None,
                tokens_before: None,
                legacy_details: None,
            });
        }
        cb(CompactEvent::tool(&tool, &path));
        count += 1;
    }
    count
}

/// 轮次级压缩：从最老开始压**已完成**的轮次（最后一个 user 之后是进行中，不压），
/// 一路压到没有可压的。返回压掉的轮数。
fn compact_turns(
    messages: &mut Vec<Message>,
    storage: &Storage,
    session: &Path,
    cb: &mut dyn FnMut(CompactEvent),
    tracked: &mut Option<&mut Tracked<'_>>,
    tokens_before: Option<usize>,
) -> usize {
    let completed = messages
        .iter()
        .filter(|m| m.starts_turn())
        .count()
        .saturating_sub(1);
    let mut count = 0usize;
    for _ in 0..=completed {
        // 每次重扫索引：切片替换会让后面的位置漂移，预算索引会误压进行中的轮次
        let user_idxs: Vec<usize> = messages
            .iter()
            .enumerate()
            .filter(|&(_, m)| m.starts_turn())
            .map(|(i, _)| i)
            .collect();
        let mut victim: Option<(usize, usize)> = None;
        for k in 0..user_idxs.len().saturating_sub(1) {
            let (u, end) = (user_idxs[k], user_idxs[k + 1]);
            let span = &messages[u + 1..end];
            if span.is_empty() {
                continue; // 连续 user，没有内容
            }
            if span.iter().all(|m| {
                m.role == "assistant" && matches!(m.compaction, Some(Compaction::Turn { .. }))
            }) {
                continue; // 已经轮次级压过
            }
            // 有记账表、却拿不到这一段的 entry id（fork 前缀 / 注入）→ 跳过不压（否则只存内存）
            if let Some(t) = tracked.as_ref()
                && t.span(u + 1, end.saturating_sub(1)).is_none()
            {
                continue;
            }
            victim = Some((u, end));
            break;
        }
        let Some((u, end)) = victim else { break };
        let span: Vec<Message> = messages[u + 1..end].to_vec();
        // 记账要在 splice **之前**取 id（之后位置就变了）
        let ids = tracked
            .as_mut()
            .and_then(|t| t.span(u + 1, end.saturating_sub(1)));
        let new_msg = match compact_turn_span(&span, storage, session, cb, tokens_before) {
            Ok(msg) => msg,
            Err(err) => {
                crate::notice::warn(format!("轮次原文保存失败，保留原消息：{err}"));
                break;
            }
        };
        let path = match &new_msg.compaction {
            Some(Compaction::Turn { path, .. }) => path.as_ref().map(std::path::PathBuf::from),
            _ => None,
        };
        let folded = match &new_msg.compaction {
            Some(Compaction::Turn { folded, .. }) => *folded,
            _ => None,
        };
        let text = new_msg.content.as_ref().map(|c| c.text());
        messages.splice(u + 1..end, std::iter::once(new_msg));
        if let Some(t) = tracked.as_mut() {
            t.ids.splice(u + 1..end, std::iter::once(None));
            if let Some(range) = ids {
                t.ops.push(crate::entry::Compaction {
                    kind: crate::entry::CompactionKind::Turn,
                    target: None,
                    range: Some(range),
                    text,
                    path,
                    tool: None,
                    folded,
                    tokens_before,
                    legacy_details: None,
                });
            }
        }
        count += 1;
    }
    count
}

/// 把一轮的叶子压成摘要 assistant（user 保留在外层）：原文落盘 + `[轮次原文已保存: …]` + 最终输出。
fn compact_turn_span(
    span: &[Message],
    storage: &Storage,
    session: &Path,
    cb: &mut dyn FnMut(CompactEvent),
    tokens_before: Option<usize>,
) -> std::io::Result<Message> {
    let raw = pretty_indent1(&Value::Array(
        span.iter()
            .filter_map(|m| serde_json::to_value(m).ok())
            .collect(),
    ));
    let path = storage.store(
        Some(session),
        StoreType::Raw {
            prefix: "turn",
            body: &raw,
        },
    )?;
    let final_text = span
        .iter()
        .filter(|m| m.role == "assistant")
        .filter_map(|m| match &m.content {
            Some(Content::Text(t)) if !t.is_empty() => Some(t.clone()),
            _ => None,
        })
        .next_back()
        .unwrap_or_default();
    let mut lines: Vec<String> = Vec::new();
    if span.len() > 1 {
        lines.push(TOOL_GAP.to_string());
    }
    lines.push(if final_text.is_empty() {
        "[该轮次无最终文本，原文已保存]".to_string()
    } else {
        final_text
    });
    let body = lines.join("\n");
    // `folded` = 被折进这条摘要的原文条数：回滚 / 重压时拿它跟落盘件核对
    let folded = span.len();
    cb(CompactEvent::turn_at(&path, folded, tokens_before));
    let mut msg = Message::assistant(saved_body(&path, &body));
    msg.compaction = Some(Compaction::turn_at(
        Some(&path),
        Some(folded),
        tokens_before,
    ));
    Ok(msg)
}

// ---------------------------------------------------------------- 驱动

/// 压缩统计（`maybe_compact` / `compact` 共用同形状）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CompactStats {
    pub turns: usize,
    pub tools: usize,
    /// 只有手动压缩在「未配置 compaction」时会带这个原因。
    pub skipped: Option<String>,
}

/// 按需压缩（自动）：**只看 API 上报的水位** —— `reported`（上一次 `usage.prompt_tokens`）
/// 达到软阈值就压：工具级 → 轮次级，各级压到不能再压；没有上报（首次请求前）就不动。
///
/// **第三级（会话级）不在这里**：那一级只由用户手动 `/clear` 触发（见 [`compact_session`]）——
/// 自动压缩只做工具级 / 轮次级（换表示：原文落盘 + 指针/摘要，窗口不动）。
///
/// 产出的事件**随返回值交给调用方**：会话层拿去登记 `windows` / 写成 `custom{compaction_event}` 条目。
/// 不走 `on_event` —— 事件是内部记账，不是展示流。
pub fn maybe_compact(
    messages: &mut Vec<Message>,
    config: &Config,
    session: &Path,
    reported: Option<i64>,
) -> (CompactStats, Vec<CompactEvent>) {
    let (stats, events, _) = maybe_compact_tracked(messages, &mut None, config, session, reported);
    (stats, events)
}

/// 带记账的自动压缩（见 [`maybe_compact`]）。
pub fn maybe_compact_tracked(
    messages: &mut Vec<Message>,
    tracked: &mut Option<&mut Tracked<'_>>,
    config: &Config,
    session: &Path,
    reported: Option<i64>,
) -> (
    CompactStats,
    Vec<CompactEvent>,
    Vec<crate::entry::Compaction>,
) {
    let mut stats = CompactStats::default();
    let mut events: Vec<CompactEvent> = Vec::new();
    let Some(compaction) = &config.compaction else {
        return (stats, events, Vec::new());
    };
    // 自动压缩开关关掉 → 水位再高也不动（手动 `/compact` 走 `compact_tracked`，不受它影响）
    if !compaction.auto {
        stats.skipped = Some("auto compaction disabled ([compaction] auto = false)".to_string());
        return (stats, events, Vec::new());
    }
    if config.effective_context_window() == 0 {
        return (stats, events, Vec::new());
    }
    let Some(tokens) = reported else {
        return (stats, events, Vec::new()); // 还没有任何 API 上报（本次会话第一次请求前）→ 不压
    };
    if tokens < config.soft_limit() as i64 {
        return (stats, events, Vec::new());
    }
    let mut push = |e| events.push(e);
    let tokens_before = Some(tokens as usize);
    if let Some(tool_config) = &compaction.tool {
        stats.tools = compact_tools(
            messages,
            tool_config,
            &config.storage,
            session,
            &mut push,
            tracked,
        );
    }
    if compaction.turn {
        stats.turns = compact_turns(
            messages,
            &config.storage,
            session,
            &mut push,
            tracked,
            tokens_before,
        );
    }
    if stats.tools > 0 || stats.turns > 0 {
        crate::notice::warn(format!(
            "[context] 水位 {} 超软阈值 {} → 压缩（tools={}, turns={}）",
            tokens,
            config.soft_limit(),
            stats.tools,
            stats.turns
        ));
    }
    let ops = tracked
        .as_mut()
        .map(|t| std::mem::take(&mut t.ops))
        .unwrap_or_default();
    (stats, events, ops)
}

/// 手动压缩模式（`/compact`）：`Auto` = 工具级 + 轮次级；`Tools` / `Turns` 只做对应那一级。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactMode {
    /// 工具级 + 轮次级
    Auto,
    Tools,
    Turns,
}

/// **手动**压缩（`/compact`）：不看水位，按 `mode` 压；轮次级一路压到不能再压。
/// 会话级（整窗口归档）不在手动范围内——那是 `/clear` 的事。
pub fn compact(
    messages: &mut Vec<Message>,
    config: &Config,
    session: &Path,
    mode: CompactMode,
) -> (CompactStats, Vec<CompactEvent>) {
    let (stats, events, _) = compact_tracked(messages, &mut None, config, session, mode, None);
    (stats, events)
}

/// 带记账的压缩：除统计与事件外，还产出**该写进日志的压缩条目**（`ids` 由调用方维护）。
pub fn compact_tracked(
    messages: &mut Vec<Message>,
    tracked: &mut Option<&mut Tracked<'_>>,
    config: &Config,
    session: &Path,
    mode: CompactMode,
    tokens_before: Option<usize>,
) -> (
    CompactStats,
    Vec<CompactEvent>,
    Vec<crate::entry::Compaction>,
) {
    let mut stats = CompactStats::default();
    let mut events: Vec<CompactEvent> = Vec::new();
    let Some(compaction) = &config.compaction else {
        stats.skipped = Some("compaction disabled (未配置 [compaction])".to_string());
        return (stats, events, Vec::new());
    };
    let mut push = |e| events.push(e);
    if matches!(mode, CompactMode::Auto | CompactMode::Tools)
        && let Some(tool_config) = &compaction.tool
    {
        stats.tools = compact_tools(
            messages,
            tool_config,
            &config.storage,
            session,
            &mut push,
            tracked,
        );
    }
    if matches!(mode, CompactMode::Auto | CompactMode::Turns) && compaction.turn {
        stats.turns = compact_turns(
            messages,
            &config.storage,
            session,
            &mut push,
            tracked,
            tokens_before,
        );
    }
    let ops = tracked
        .as_mut()
        .map(|t| std::mem::take(&mut t.ops))
        .unwrap_or_default();
    (stats, events, ops)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{CompactionConfig, SessionCompaction, ToolCompaction};
    use crate::llm::{FunctionCall, ToolCall};
    use crate::sync::LockExt;
    use serde_json::json;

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

    fn assistant_calls(id: &str, name: &str) -> Message {
        Message {
            role: "assistant".into(),
            tool_calls: Some(vec![ToolCall {
                id: id.into(),
                kind: "function".into(),
                function: FunctionCall {
                    name: name.into(),
                    arguments: "{}".into(),
                },
            }]),
            ..Default::default()
        }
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
    fn tool_level_spills_outside_keep_window_only() {
        let _g = env_lock();
        let dir = pie_dir_tmp("tool-level");
        let body = long_body(200);
        let mut msgs = vec![
            Message::system("s"),
            assistant_calls("c1", "bash"),
            Message::tool_result("c1", "bash", body.clone()),
            assistant_calls("c2", "bash"),
            Message::tool_result("c2", "bash", body.clone()),
        ];
        let mut events: Vec<CompactEvent> = Vec::new();
        let n = compact_tools(
            &mut msgs,
            &ToolCompaction {
                head: 2,
                tail: 2,
                keep_last_steps: 1,
            },
            &storage(),
            &storage().session_dir("s"),
            &mut |e| events.push(e),
            &mut None,
        );
        assert_eq!(n, 1, "只压保护窗口（最近 1 个 step 批次）之外的那条");
        assert_eq!(msgs[4].compaction, None, "最近一批受保护");
        let compressed = &msgs[2];
        assert!(matches!(
            compressed.compaction,
            Some(Compaction::Tool { .. })
        ));
        let text = compressed.content_text();
        assert!(text.starts_with("header! { \"saved\": "), "{text}");
        assert!(
            text.contains("line 1") && text.contains("line 200"),
            "{text}"
        );
        assert!(text.contains(TOOL_GAP), "{text}");
        let raw = PathBuf::from(compressed.compaction.as_ref().unwrap().path().unwrap());
        assert!(raw.exists());
        assert_eq!(
            std::fs::read_to_string(&raw).unwrap(),
            body,
            "原文完整可回取"
        );
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].level(), 1);
        match &events[0] {
            CompactEvent::Tool { tool, .. } => assert_eq!(tool, "bash"),
            other => panic!("期望工具级事件：{other:?}"),
        }
        // 短输出不值得压
        let mut short = vec![
            assistant_calls("c3", "bash"),
            Message::tool_result("c3", "bash", "ok"),
        ];
        assert_eq!(
            compact_tools(
                &mut short,
                &ToolCompaction::default(),
                &storage(),
                &storage().session_dir("s"),
                &mut |_| {},
                &mut None
            ),
            0
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_window_has_nothing_to_archive() {
        assert!(
            compact_session(&mut vec![], &Default::default(), &storage(), Path::new("."))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn failed_turn_compaction_keeps_tool_pair() {
        let mut msgs = vec![
            Message::system("s"),
            Message::user("one"),
            assistant_calls("c1", "bash"),
            Message::tool_result("c1", "bash", "out"),
            Message::user("two"),
        ];
        let before = json!(msgs);
        let blocker = std::env::current_exe().unwrap();
        let config = Config {
            compaction: Some(Default::default()),
            ..Default::default()
        };
        let (stats, events) = compact(&mut msgs, &config, &blocker, CompactMode::Turns);
        assert_eq!(json!(msgs), before);
        assert_eq!(stats.turns, 0);
        assert!(events.is_empty());
    }

    /// 轮次级：user 保留、叶子压成一条摘要 assistant（带指针 + 最终输出）。
    #[test]
    fn turn_level_keeps_user_and_final_text() {
        let _g = env_lock();
        let dir = pie_dir_tmp("turn-level");
        let mut msgs = vec![
            Message::system("s"),
            Message::user("第一轮问题"),
            assistant_calls("c1", "bash"),
            Message::tool_result("c1", "bash", "out1"),
            Message::assistant("第一轮答复"),
            Message::user("第二轮问题"),
            Message::assistant("第二轮答复"),
        ];
        let mut events: Vec<CompactEvent> = Vec::new();
        let n = compact_turns(
            &mut msgs,
            &storage(),
            &storage().session_dir("s"),
            &mut |e| events.push(e),
            &mut None,
            Some(12_345),
        );
        assert_eq!(n, 1);
        assert_eq!(msgs.len(), 5, "3 条叶子 → 1 条摘要");
        assert_eq!(msgs[1].role, "user", "user 保留");
        assert!(matches!(msgs[2].compaction, Some(Compaction::Turn { .. })));
        let text = msgs[2].content_text();
        assert!(text.starts_with("header! { \"saved\": "), "{text}");
        assert!(text.contains("...[中间省略]..."), "{text}");
        assert!(text.contains("第一轮答复"), "{text}");
        assert!(PathBuf::from(msgs[2].compaction.as_ref().unwrap().path().unwrap()).exists());
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].level(), 2);
        // 压之前的水位（对齐 pi 的 `tokensBefore`）：消息与事件都带着
        assert_eq!(
            msgs[2].compaction.as_ref().unwrap().tokens_before(),
            Some(12_345)
        );
        assert_eq!(events[0].tokens_before(), Some(12_345));
        match &events[0] {
            CompactEvent::Turn { folded, .. } => assert!(folded.unwrap_or(0) >= 1, "{events:?}"),
            other => panic!("期望轮次级事件：{other:?}"),
        }
        // 已经压过 → 没有可再压的
        assert_eq!(
            compact_turns(
                &mut msgs,
                &storage(),
                &storage().session_dir("s"),
                &mut |_| {},
                &mut None,
                None
            ),
            0
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 会话级：当前轮之前的历史落盘成窗口块，插一条 `<window_summary path="…">` 摘要 system 消息。
    #[test]
    /// 第三级（会话级，[`compact_session`]）：整窗口落盘，当前轮**也**进归档，窗口重开成 system + 摘要。
    fn compact_session_spills_the_whole_window() {
        let _g = env_lock();
        let dir = pie_dir_tmp("archive-window");
        let mut msgs = vec![
            Message::system("当前提示词"),
            Message::user("旧问题"),
            Message::assistant("旧答复"),
            Message::user("当前问题"),
        ];
        let config = SessionCompaction { head: 1, tail: 1 };
        let (path, event) =
            compact_session(&mut msgs, &config, &storage(), &storage().session_dir("s"))
                .expect("落盘成功")
                .expect("有内容可归档");
        assert!(path.exists(), "{path:?}");
        assert_eq!(event.level(), 3);
        assert_eq!(event.raw_path(), path);
        // 窗口重开：system + 一条摘要（当前轮也被归档 → 摘要里）
        assert_eq!(msgs.len(), 2, "{msgs:?}");
        assert_eq!(msgs[0].role, "system");
        assert_eq!(msgs[0].content_text(), "当前提示词", "system 不动");
        assert!(matches!(
            msgs[1].compaction,
            Some(Compaction::Session { .. })
        ));
        let text = msgs[1].content_text();
        assert!(text.starts_with(WINDOW_SUMMARY_MARKER), "{text}");
        assert!(
            text.starts_with(&format!("<window_summary path=\"{}\">", path.display())),
            "{text}"
        );
        assert!(text.ends_with("</window_summary>"), "{text}");
        assert!(text.contains("<user>旧问题</user>"), "{text}");
        assert!(text.contains("<assistant>旧答复</assistant>"), "{text}");
        assert!(text.contains("<user>当前问题</user>"), "{text}");
        assert!(
            text.contains("旧问题") && text.contains("当前问题"),
            "{text}"
        );
        // 原文都在落盘件里（能从指针回取）
        let raw = std::fs::read_to_string(&path).unwrap();
        for needle in ["旧问题", "旧答复", "当前问题"] {
            assert!(raw.contains(needle), "块里丢了 {needle}");
        }
        // 只剩 system + 旧摘要 → 没有再可归档的
        let again =
            compact_session(&mut msgs, &config, &storage(), &storage().session_dir("s")).unwrap();
        assert!(again.is_none(), "只剩 system + 旧摘要 → 没内容可归档");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 自动压缩只在 API 上报的水位超过软阈值时触发，并且没有上报（首次请求前）时不动。
    #[test]
    fn maybe_compact_triggers_above_soft_limit_only() {
        let _g = env_lock();
        let dir = pie_dir_tmp("maybe");
        let config = Config {
            context_window: Some(400),
            reserved_tokens: None,
            compaction: Some(CompactionConfig {
                tool: Some(ToolCompaction {
                    head: 1,
                    tail: 1,
                    keep_last_steps: 1,
                }),
                ..Default::default()
            }),
            ..Default::default()
        };

        // 没有上报（本次会话还没发过请求）→ 不动
        let mut short = vec![Message::system("s"), Message::user("hi")];
        let (stats, events) = maybe_compact(&mut short, &config, &storage().session_dir("s"), None);
        assert_eq!(stats, CompactStats::default());
        assert!(events.is_empty());

        // 有上报但没到软阈值（400×0.8 = 320）→ 也不动
        let (stats, _) = maybe_compact(&mut short, &config, &storage().session_dir("s"), Some(10));
        assert_eq!(stats, CompactStats::default());

        // 一条巨长 tool 输出（≈ 5000 字符 → 远超 400×0.8）→ 触发工具级压缩
        let mut long = vec![
            Message::system("s"),
            assistant_calls("c1", "bash"),
            Message::tool_result("c1", "bash", long_body(2000)),
            assistant_calls("c2", "bash"),
            Message::tool_result("c2", "bash", "ok"),
        ];
        let (stats, events) =
            maybe_compact(&mut long, &config, &storage().session_dir("s"), Some(9999));
        assert_eq!(stats.tools, 1);
        assert_eq!(events.len(), 1, "工具级事件也从这里回报");
        assert!(matches!(long[2].compaction, Some(Compaction::Tool { .. })));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A+：自动压缩只做工具级 / 轮次级；第三级（整窗口归档）不在这里
    /// （只由用户 `/clear` 触发）—— 即使配了 `[compaction.session]` 也不归档。
    #[test]
    fn auto_compaction_never_archives_the_window() {
        let _g = env_lock();
        let dir = pie_dir_tmp("auto-no-session");
        let config = Config {
            context_window: Some(400),
            reserved_tokens: None,
            compaction: Some(CompactionConfig::default()),
            ..Default::default()
        };
        let mut msgs = vec![
            Message::system("s"),
            Message::user("q1"),
            Message::assistant("a1"),
            Message::user("q2"),
        ];
        let (_, events) =
            maybe_compact(&mut msgs, &config, &storage().session_dir("s"), Some(9999));
        assert!(events.iter().all(|e| e.level() < 3), "{events:?}");
        assert!(
            msgs.iter()
                .all(|m| !matches!(m.compaction, Some(Compaction::Session { .. }))),
            "{msgs:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 手动压缩：轮到不能再压；未配置 `[compaction]` 时给出 skipped 原因。
    #[test]
    fn manual_compact_reports_skipped_when_disabled() {
        let _g = env_lock();
        let dir = pie_dir_tmp("manual");
        let mut config = Config {
            compaction: None,
            ..Default::default()
        };
        let mut msgs = vec![Message::system("s"), Message::user("hi")];
        let (stats, events) = compact(
            &mut msgs,
            &config,
            &storage().session_dir("s"),
            CompactMode::Auto,
        );
        assert!(stats.skipped.is_some());
        assert_eq!(stats.turns, 0);
        assert!(events.is_empty());

        config.compaction = Some(CompactionConfig {
            // 保护窗口只罩住最近 1 个 step 批次，好让更早的那批能被压
            tool: Some(ToolCompaction {
                keep_last_steps: 1,
                ..Default::default()
            }),
            ..Default::default()
        });
        let mut msgs = vec![
            Message::system("s"),
            Message::user("q1"),
            assistant_calls("c1", "bash"),
            Message::tool_result("c1", "bash", long_body(200)),
            Message::assistant("a1"),
            Message::user("q2"),
            assistant_calls("c2", "bash"),
            Message::tool_result("c2", "bash", "ok"), // 最近一批：受 keep 保护
        ];
        let (stats, events) = compact(
            &mut msgs,
            &config,
            &storage().session_dir("s"),
            CompactMode::Auto,
        );
        assert_eq!(stats.tools, 1, "压掉保护窗口之外那条长输出");
        assert_eq!(stats.turns, 1, "第一轮（已完成）压成摘要");
        assert_eq!(events.len(), 2, "工具级 + 轮次级各一条");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 工具自带落盘（`ToolOutput.spill`）→ 消息**构造时**就带上 `compaction` 元数据，
    /// 并由会话层记一条压缩流水；回放（`full_history`）靠它把全文展开回去。
    #[test]
    fn shell_spill_is_set_on_the_message_for_replay() {
        let _g = env_lock();
        let dir = pie_dir_tmp("spill");
        let full = raw(&long_body(200), "bash");
        // 这正是 `aturn` 回填工具结果时做的事：标工具级元数据，顺手产一条事件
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
    fn summarize_turns_keeps_head_tail_and_marks_gap() {
        let dicts: Vec<Value> = (1..=5)
            .flat_map(|i| {
                vec![
                    json!({"role": "user", "content": format!("问{i}")}),
                    json!({"role": "assistant", "content": format!("答{i}")}),
                ]
            })
            .collect();
        let s = summarize_turns(&dicts, 1, 1);
        assert!(s.contains("<user>问1</user>"), "{s}");
        assert!(s.contains("<assistant>答1</assistant>"), "{s}");
        assert!(s.contains("<omitted turns=\"3\"/>"), "{s}");
        assert!(s.contains("<user>问5</user>"), "{s}");
        assert!(!s.contains("问3"), "{s}");
        // 轮数不够时全留
        assert!(summarize_turns(&dicts, 10, 10).contains("问3"));
        assert_eq!(summarize_turns(&[], 1, 1), "");
        let first = summarize_turns(&dicts, 1, 0);
        assert!(first.contains("问1") && !first.contains("问2"), "{first}");
        assert_eq!(summarize_turns(&dicts, 0, 0), "<omitted turns=\"5\"/>");
        assert!(summarize_turns(&dicts, usize::MAX, 2).contains("问3"));
    }

    #[test]
    fn steer_stays_in_the_original_turn_summary() {
        let turns = collect_turns(&[
            serde_json::json!({"role":"user","content":"task"}),
            serde_json::json!({"role":"user","content":"constraint","follow_up":"steer"}),
            serde_json::json!({"role":"assistant","content":"answer"}),
            serde_json::json!({"role":"user","content":"next","follow_up":"queue"}),
        ]);
        assert_eq!(
            turns,
            vec![
                ("task\nconstraint".into(), "answer".into()),
                ("next".into(), String::new())
            ]
        );
    }

    /// 摘要正文要 XML 转义（用户/回答里可能带 `</user>` / `<window_summary>`），外层包 `<window_summary>`。
    #[test]
    fn window_summary_is_xml_and_escaped() {
        let dicts = vec![
            json!({"role": "user", "content": "a < b & </user> <window_summary>"}),
            json!({"role": "assistant", "content": "x > y & <b>ok</b>"}),
        ];
        let xml = summarize_turns(&dicts, 3, 5);
        assert!(
            xml.contains("<user>a &lt; b &amp; &lt;/user&gt; &lt;window_summary&gt;</user>"),
            "{xml}"
        );
        assert!(
            xml.contains("<assistant>x &gt; y &amp; &lt;b&gt;ok&lt;/b&gt;</assistant>"),
            "{xml}"
        );
        let wrapped = window_summary_text(Path::new("/tmp/w\"x"), &xml);
        assert!(
            wrapped.starts_with("<window_summary path=\"/tmp/w&quot;x\">"),
            "{wrapped}"
        );
        assert!(wrapped.ends_with("</window_summary>"), "{wrapped}");
        // 新旧两种摘要前缀都要认得
        assert!(is_window_summary_text(&wrapped));
        assert!(is_window_summary_text("[历史窗口: /x]\n\n1. …"));
        assert!(!is_window_summary_text("普通文本"));
        // 空块：标签里放「无可摘要内容」
        let empty = window_summary_text(Path::new("/tmp/w"), "");
        assert!(empty.contains("（无可摘要内容）"), "{empty}");
    }
    /// `auto = false`：**自动**压缩不触发，但**手动** `/compact` 仍按各级配置工作。
    #[test]
    fn auto_off_still_allows_manual_compaction() {
        let _g = env_lock();
        let dir = pie_dir_tmp("auto-off");
        let config = Config {
            compaction: Some(CompactionConfig {
                auto: false,
                ..CompactionConfig::default()
            }),
            ..Config::default()
        };
        // 轮次级压的是「已完成的一轮」→ 至少要两个 user
        let mut msgs = vec![
            Message::system("s"),
            Message::user("问1"),
            Message::assistant("答1"),
            Message::user("问2"),
            Message::assistant("答2"),
        ];
        // 自动：水位再高也不动
        let (stats, events) = maybe_compact(&mut msgs, &config, &dir, Some(9_999_999));
        assert_eq!((stats.tools, stats.turns), (0, 0), "{stats:?}");
        assert!(
            stats.skipped.is_some_and(|m| m.contains("auto")),
            "要说明原因"
        );
        assert!(events.is_empty());

        // 手动：照压（轮次级）
        let (stats, _, _) = compact_tracked(
            &mut msgs,
            &mut None,
            &config,
            &dir,
            CompactMode::Turns,
            None,
        );
        assert!(stats.turns >= 1, "手动应当照压：{stats:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
