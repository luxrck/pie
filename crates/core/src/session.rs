//! 会话层负责日志持久化、用量和完整转录，保存可回放的上下文。
//! [`Session::context`] 提供当前上下文的只读视图，[`Session::history`] 展开压缩前的历史。
//!
//! 一次性模式走 `Pie::staging()`：目录在 `<sessions>/.staging/<id>/`，写法跟普通会话一样，
//! 只是默认不每事件落盘（`autosave = false`），且没有 `save()` 提升就活不过本进程。
//!
//! **持久化契约**：一个会话 = **一个目录** `~/.pie/sessions/chat-<YYYYMMDD-HHMMSS>_<微秒>/`
//!
//!   - session.jsonl 首行 session/header，后续按 session、message、compaction 分域；
//!   - `context/`（压缩原文）与 `windows/`（`/clear` 归档）：跟着会话走，删目录即回收；
//!   - 消息自动追加，暂存会话首次保存时一起写入；
//!   - 恢复时重建首条系统提示词，压缩摘要按原文回放；
//!   - resume 的阶梯：**同 cwd → 同 workspace（项目根，含子目录）→ 没找到（新建）**，
//!     每级都按 `session.jsonl` 的 mtime 取最新；不拿别的项目 / 别的目录的会话凑数（跨处用 `-s`）；
//!     子会话（`parent` 非空）不参与；未知字段 serde 直接忽略；
//!   - 仅支持 V4，旧文件不会原地迁移。
//!
//! 目录名用 `chat-<本地时间 YYYYMMDD-HHMMSS>_<微秒>`（`config::fmt_local_stamp`）：看得懂时间，
//! 又仍然「可排序 + 微秒级不撞车」。排序与「最新会话」一律看 `session.jsonl` 的 mtime，
//! 名字只负责不重复（所以本地时区/DST 挪一下也不影响任何行为）。

use crate::config::{self, Config};
pub use crate::context::ERROR_TURN_PREFIX;
use crate::context::{self, Context};
use crate::entry::EntryData;
use crate::llm::{Compaction, Content, Message, Usage};
use crate::state::State;
use crate::sync::LockExt;
use crate::tools;
pub use crate::turn::{FollowUp, InputFile, PendingInput};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
/// 暂存会话的目录名（`<sessions>/.staging/<id>/`）：`sessions -l` / `-r` 不扫它，
/// `save()` 把里面的目录 `rename` 到 `<sessions>/<id>/` 就算“提升”。
pub const STAGING_DIR: &str = ".staging";

// Windows forbids moving a directory with open files below it. During deletion a
// sibling marker covers the interval in which the in-tree leases must be closed.
#[cfg(windows)]
pub(crate) fn deletion_marker(dir: &Path) -> PathBuf {
    let mut name = std::ffi::OsString::from(".deleting-");
    name.push(dir.file_name().unwrap_or_default());
    dir.with_file_name(name)
}

/// 落盘状态：能不能丢 / 要不要自动写 / 写到第几条。
#[derive(Debug)]
struct Persist {
    /// 已经**提升**了吗（`false` = 还在 `.staging/` 里，活不过本进程）。
    ///
    /// 为什么不是 `path: Option<PathBuf>`：`path` 还当会话名/回显用（要一直有值）；
    /// 而“要不要活过进程”是另一件事 —— 只影响 `save()`（提升）与 `Drop`（删目录）。
    durable: bool,
    /// 每来一条消息就追加进 `session.jsonl`？（普通会话 `true`；**暂存会话 `false`** ——
    /// 它攒着，直到 `save()` 提升时一次写清。写盘就只在 [`Session::flush_append`] 一处判。）
    autosave: bool,
    /// 只有整批同步成功才推进这两个游标。None 表示必须排他创建日志。
    saved: usize,
    cursor: Option<crate::entry::Cursor>,
    id_offset: usize,
}

/// [`Session::history`] 缓存的**失效锚点**：这五样任何一样变了，就说明「展开的输入」变了。
///
/// 为什么不用「在每个写入点上清缓存」：写入路径有十几个（`push_message` / `inject` /
/// `fold` / `record` / `load` / `/clear` / fork …），漏一个就是
/// **读到旧历史**，而且以后新加一条写入路径还得记得回来补一行。锚点是从会话状态**现取**的
/// （[`Session::history_key`]）：只要历史真的变了，这里面至少有一项跟着变。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct HistoryKey {
    /// 日志条数：所有追加（消息 / 压缩记账 / 注入 / 标题 / 用量）都会 +1。
    entries: usize,
    /// 压缩事件数（工具级 / 轮次级 / 会话级）：**比 entries 更准**（入口也算）。    /// （条数可能不变甚至变少），事件流水只增。
    compactions: usize,
    /// fork 前缀条数：父前缀**不进日志**（真相在父文件里），只有视图里有。
    prefix_len: usize,
    /// 视图条数：`/clear` 的替换与 `fork_delta()` 只动视图、不动日志。
    messages: usize,
    /// 就地改视图的次数：`sanitize_history`（空 assistant 换占位）/ 附件降级 ——
    /// **内容变了但没有新 entry**，只能靠这个计数器（`Context::revision`）记。
    revisions: u64,
}

/// 可恢复的会话数据。模型、工具、事件订阅和取消信号由 Pie 管理。
#[derive(Debug)]
pub struct Session {
    pub path: PathBuf,
    persist: Persist,
    pub(crate) lease: Option<std::fs::File>,
    context: Arc<Context>,
    /// [`Session::history_arc`] 的缓存：`(锚点, 展开好的转录)`。命中也拿 `&self` 能读 → 放锁里。
    ///
    /// 值本身是 `Arc<[Message]>`：命中时只克隆**一个指针**，不克隆整卷消息（那才是高频调用的
    /// 大头）。`history()` 为了保持 `Vec<Message>` 的公开签名仍然 `to_vec()` 一次。
    history_cache: std::sync::Mutex<Option<(HistoryKey, std::sync::Arc<[Message]>)>>,
    /// 会话的真相层：header + append-only entries（`session.jsonl`）。
    pub header: crate::entry::Header,
    pub entries: Vec<crate::entry::Entry>,
    /// 按 owner 去重，和用量分开，插件名可以是 usage。
    state_written: HashMap<String, Value>,
    usage_written: Option<(Usage, i64)>,
    /// 用量：token 是最近一次上报值，`calls` 累计（见 `Usage`）。
    pub usage: Usage,
    pub calls: i64,
    /// 会话标题 = 首个用户输入的首行（落成 `title` 条目）。
    pub title: Option<String>,
    /// 用户消息条数（载入时按历史重算）。
    pub turn_count: usize,
}
impl Drop for Session {
    fn drop(&mut self) {
        if !self.persist.durable && self.path.exists() {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}
/// UI 只取可展示字段，不转发 system、隐藏注入和附件的原始数据。
pub fn visible_message(m: &Message) -> Option<Value> {
    if !m.visible() {
        return None;
    }
    let text = match &m.content {
        Some(Content::Parts(parts)) if !m.attachments.is_empty() => {
            // 仅过滤 App 产生的工作区说明和旧版内联文件正文，保留用户交错输入。
            let mut text = Vec::new();
            for (i, part) in parts.iter().enumerate() {
                let Some(t) = part.text() else { continue };
                if t.is_empty()
                    || (i > 0
                        && m.attachments.iter().any(|item| {
                            (item.mime == "workspace"
                                && t == format!(
                                    "工作区文件（需要时使用 read 读取）：{:?}",
                                    item.name
                                ))
                                || (item.mime == "text/plain"
                                    && t.starts_with(&format!("文件 {:?} 的内容：\n", item.name)))
                        }))
                {
                    continue;
                }
                text.push(t);
            }
            text.join("\n")
        }
        _ => m.content_text(),
    };
    let text = if m.role == "tool" {
        let body = crate::header::strip_headers(&text);
        // 只抑制内置 read 的图片说明，插件的正文和错误仍原样保留。
        if m.tool_name.as_deref() == Some("read")
            && body == tools::core::read::IMAGE_NOTE
            && m.attachments
                .iter()
                .any(|a| a.mime.starts_with("image/") && !a.id.is_empty())
        {
            ""
        } else {
            body
        }
    } else {
        &text
    };
    // 摘要仅用于展示，模型请求和持久化的 ToolCall 保留原始参数。
    let mut calls = json!(m.tool_calls);
    if let Some(items) = calls.as_array_mut() {
        for call in items {
            if let Some(args) = call["function"]["arguments"].as_str() {
                call["summary"] = json!(crate::tools::tool_summary(args));
            }
        }
    }
    Some(json!({
        "role":m.role,"text":text,"reasoning":m.reasoning_content,"attachments":m.attachments,
        "call_id":m.tool_call_id,"tool_calls":calls,"status":m.status,"model":m.model,
        "thought_ms":m.thought_ms,"source":m.source,"follow_up":m.follow_up,"input_id":m.input_id,
    }))
}

impl Session {
    pub(crate) fn new(
        path: PathBuf,
        config: &Config,
        system: config::SystemPrompt,
        durable: bool,
    ) -> Self {
        let name_hint = path_name_hint(&path);
        let mut session = Self {
            path,
            persist: Persist {
                durable,
                autosave: durable,
                saved: 0,
                cursor: None,
                id_offset: 0,
            },
            lease: None,
            context: Arc::new(Context::new(system)),
            history_cache: std::sync::Mutex::new(None),

            // header 记的是**会话的** cwd（`config.cwd` > 进程 cwd）：`-r` / `Attach::Latest`
            // 靠它找“同一条会话”。写进程 cwd 的话，SDK 的 `Pie::open(dir)` 开了会话
            // 却把家记在别处。
            header: crate::entry::Header::new(
                name_hint,
                config.effective_cwd().display().to_string(),
            ),
            entries: Vec::new(),
            state_written: HashMap::new(),
            usage_written: None,
            usage: Usage::default(),
            calls: 0,
            title: None,
            turn_count: 0,
        };
        // 视图第 0 条（system prompt）也要有对应的 entry，否则 `save` 的"只追加"判断永远不成立
        let first = session.context.messages()[0].clone();
        let id = session.record(EntryData::from_message(first));
        session.context_mut().system_id(id);

        session
    }

    pub(crate) fn restore(
        &mut self,
        config: &Config,
        storage: &crate::Storage,
        state: &State,
        (header, entries): (crate::entry::Header, Vec<crate::entry::Entry>),
        cursor: crate::entry::Cursor,
        proj: crate::entry::Projection,
    ) -> Result<(), String> {
        self.persist.saved = entries.len();
        self.persist.id_offset = crate::entry::id_offset(&entries);
        self.persist.cursor = Some(cursor);
        self.title = proj.title;
        self.header = header;
        self.entries = entries;
        self.replay_state(config, storage, state)?;
        self.materialize_fork()?;
        let initial_system = self
            .entries
            .first()
            .filter(|e| matches!(e.data, EntryData::SystemMessage { .. }))
            .map(|e| e.id().to_owned());
        self.context_mut()
            .restore(initial_system, proj.messages, proj.ids);
        // 用户轮数：`synthetic` 的（注入的图片消息，role 也是 user）不算轮次；
        // fork 前缀里的也算（它同样是这段对话的"问过几句"）
        self.turn_count += proj.prompts;
        if self.title.is_none() {
            // 旧文件没有 title：从首个用户消息补（不立刻写回，下次 save 就带上了）
            self.title = self.context.messages()[1 + self.context.prefix_len..]
                .iter()
                .find(|m| m.starts_turn() && !m.hidden)
                .and_then(|m| match &m.content {
                    Some(Content::Text(t)) => first_line(t),
                    _ => None,
                });
        }

        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn defer_writes(&mut self) {
        self.persist.autosave = false;
    }

    pub(crate) fn save(&mut self, cwd: String) -> Result<(), String> {
        let last = self
            .entries
            .iter()
            .rev()
            .find_map(|e| match &e.data {
                EntryData::Cwd { cwd, .. } => Some(cwd.clone()),
                _ => None,
            })
            .unwrap_or_else(|| self.header.cwd.clone());
        if cwd != last {
            self.record(EntryData::Cwd { cwd });
        }

        self.commit_entries()
    }

    pub(crate) fn promote(&mut self, target: PathBuf) -> Result<(), String> {
        if target.exists() {
            return Err(format!(
                "{} 已经有会话了，不能把暂存会话提升过去；换个 session id 或先移走它",
                target.display()
            ));
        }
        let from = self.path.clone();
        let renamed = self.path.exists();
        if renamed {
            if let Some(parent) = target.parent()
                && let Err(e) = std::fs::create_dir_all(parent)
            {
                return Err(format!("创建会话目录失败 {}: {e}", parent.display()));
            }
            std::fs::rename(&self.path, &target).map_err(|e| {
                format!(
                    "提升会话失败（{} → {}）：{e}",
                    from.display(),
                    target.display()
                )
            })?;
        }
        self.path = target;
        self.persist.durable = true;
        self.persist.autosave = true;
        if renamed {
            // 目录换了地方 → 账本 / 视图里记的**旧绝对路径**（压缩原文、窗口块）全部作废：
            // `/clear` 归档的窗口块指向 `.staging/…`（rename 后不存在了）→ 窗口摘要重建不出来，
            // `history()` 也展不开。趁着刚搬完赶紧改过来。
            self.rebase_paths(&from);
        }
        Ok(())
    }

    pub(crate) fn flush_state(&mut self, values: impl IntoIterator<Item = (String, Value)>) {
        let mut values: std::collections::BTreeMap<_, _> = values.into_iter().collect();
        // 最后一个键被删除时也需要写入空快照，防止恢复旧值。
        for owner in self.state_written.keys() {
            values
                .entry(owner.clone())
                .or_insert_with(|| json!({"tools":{}}));
        }
        for (owner, data) in values {
            if self.state_written.get(&owner) != Some(&data) {
                self.record(EntryData::State {
                    owner: owner.clone(),
                    data: data.clone(),
                });
                self.state_written.insert(owner, data);
            }
        }
        self.flush_usage();
    }

    /// 供回调使用的只读会话信息，不持有文件锁。
    pub fn view(&self, cwd: PathBuf) -> crate::ctx::SessionView {
        crate::ctx::SessionView {
            id: config::name_of(&self.path),
            path: self.path.clone(),
            cwd,
            turn_count: self.turn_count,
            title: self.title.clone().unwrap_or_default(),
        }
    }
    /// 用 `session.context().clone()` 保留当前快照。完整转录请用 [`Self::history`]。
    pub fn context(&self) -> &Arc<Context> {
        &self.context
    }

    pub(crate) fn context_mut(&mut self) -> &mut Context {
        Arc::make_mut(&mut self.context)
    }

    /// 已提升（活过进程）了吗？`false` = 还在 `.staging/` 里，`Drop` 就删。
    pub fn is_durable(&self) -> bool {
        self.persist.durable
    }

    fn materialize_fork(&mut self) -> Result<(), String> {
        if let Some(fork) = &self.header.fork {
            let prefix = match Self::fork_prefix(&self.path, fork, 0) {
                Ok(prefix) => prefix,
                // 旧会话可能已经将前缀归档，允许仅凭本地记录继续。
                Err(_) if !self.context.windows.is_empty() => return Ok(()),
                Err(e) => return Err(e),
            };
            self.turn_count = prefix.iter().filter(|m| m.starts_turn()).count();
            // 归档只覆盖有本地记录 ID 的消息，父会话前缀仍然可见。
            self.context_mut().inherit(prefix);
        }
        Ok(())
    }

    /// 把「这个 fork 点之前的全部历史」物化出来。**递归**：父自己可能也是 fork 出来的
    /// （孙会话），它的前缀住在祖父文件里 —— 只读父文件拿到的只有父自己那几句。
    fn fork_prefix(
        dir: &Path,
        fork: &crate::entry::Fork,
        depth: usize,
    ) -> Result<Vec<Message>, String> {
        // 深度上限：防手改出环（A → B → A）把栈打穿
        if depth >= 16 {
            return Err(format!(
                "fork 链太深（第 {depth} 层还指向 {}），可能成环了",
                fork.session
            ));
        }
        let parent_dir = dir.join(&fork.path);
        let parent_log = crate::entry::read(&parent_dir.join(crate::entry::FILE)).map_err(|e| {
            format!(
                "父会话读不出来（fork 点 {} 在 {}）：{e}",
                fork.entry,
                parent_dir.display()
            )
        })?;
        let mut prefix = match &parent_log.0.fork {
            Some(up) => Self::fork_prefix(&parent_dir, up, depth + 1)?,
            None => Vec::new(),
        };
        let history = crate::entry::fork_history(&parent_log.0,&parent_log.1, &fork.entry).map_err(|e| {
            format!("无法恢复父会话的 fork 点 {}：{e}\n  → 改用 Inherit::Brief（蒸馏经验），或重开一段对话", fork.entry)
        })?;
        prefix.extend(Self::fork_messages(&history));
        Ok(prefix)
    }

    /// **把当前 system prompt 落到两处**：`messages[0]`（发出去的那条）+ 日志里的增量 patch。
    ///
    /// 两步必须成对：只写 message 不写 patch → `-r` 之后提示词回到旧基线；只写 patch 不写
    /// message → 这一回合发出去的还是旧的。
    pub(crate) fn commit_system(&mut self) {
        if let Some(patch) = self.context_mut().sync_system() {
            self.record(patch);
        }
    }

    /// 只在这里把新消息和它的日志 ID 一起追加到当前视图。
    pub(crate) fn append(&mut self, message: Message) -> (&Message, &Option<String>) {
        let id = self.record(EntryData::from_message(message.clone()));
        self.context_mut().append(message, id)
    }

    pub(crate) fn account(&mut self, usage: &crate::llm::Usage) {
        self.usage = *usage;
        self.calls = self.calls.saturating_add(1);
        self.context_mut().watermark_stale = false;
    }

    pub(crate) fn sanitize(&mut self) -> (usize, usize) {
        let (patched, removed) = self.context_mut().sanitize();
        let dropped = removed.len();
        for target in removed.into_iter().flatten() {
            self.record(EntryData::Drop { target });
        }

        (patched, dropped)
    }

    pub(crate) fn inherit(
        &mut self,
        history: &[Message],
        fork: Option<(crate::entry::Fork, Option<String>)>,
    ) {
        let seeded = Self::fork_messages(history);
        if seeded.is_empty() && fork.is_none() {
            return;
        }
        self.turn_count += seeded.iter().filter(|m| m.starts_turn()).count();
        match fork {
            Some((point, parent)) => {
                // fork-delta：前缀的真相在父文件里（`header.fork` 指过去）→ 本会话不写 entries，
                // 视图里的 `ids` 是 `None`（每次 load 按 header.fork 物化）。
                self.context_mut().inherit(seeded);
                self.header.fork = Some(point);
                self.header.parent = parent.map(|session| crate::entry::Parent { session });
            }
            None => {
                // 内联复制：没有父文件可指 → **直接写成自己的 `message` entries**（纯追加，
                // 不再靠压实重写）。子会话是新建的，视图里目前只有 system prompt，
                // 所以一条条 record 落进日志的顺序就是视图顺序。
                debug_assert!(
                    self.context.messages().len() == 1,
                    "内联 fork 只应发生在新会话上"
                );
                for m in seeded {
                    self.append(m);
                }
            }
        }
    }

    /// 创建和重载 fork 继承用户消息（含附件）与助手文本，跳过工具调用。
    fn fork_messages(history: &[Message]) -> Vec<Message> {
        let mut seeded: Vec<Message> = Vec::new();
        for m in history {
            if m.compaction.is_some() || m.role == "system" {
                continue;
            }
            if m.tool_calls.is_some() || m.tool_call_id.is_some() {
                continue;
            }
            if m.role == "user" && matches!(&m.content, Some(Content::Parts(_))) {
                seeded.push(m.clone());
                continue;
            }
            let text = m.content_text();
            if text.trim().is_empty() {
                continue;
            }
            let mut inherited = match m.role.as_str() {
                "assistant" => Message::assistant(text),
                "user" => Message::user(text),
                _ => continue,
            };
            inherited.synthetic = m.synthetic;
            inherited.follow_up = m.follow_up;
            inherited.hidden = m.hidden;
            inherited.source = m.source.clone();
            seeded.push(inherited);
        }
        seeded
    }

    /// 有上报的请求累计值。旧历史缺上报时不推算、不填零。
    pub fn reported_total(&self) -> Option<i64> {
        let mut totals = self.entries.iter().filter_map(|entry| match &entry.data {
            EntryData::Assistant { usage, .. } => usage.as_ref()?.total_tokens,
            EntryData::SummaryCompaction(c) => c.usage.as_ref()?.total_tokens,
            _ => None,
        });
        let first = totals.next()?;
        Some(totals.fold(first, i64::saturating_add))
    }

    /// 会话目录搬家后：把账本 / 视图里的旧绝对路径换到当前目录下（只换带旧前缀的）。
    fn rebase_paths(&mut self, from: &Path) {
        let to = self.path.clone();
        let fix = |p: &Path| -> PathBuf {
            match p.strip_prefix(from) {
                Ok(rest) => to.join(rest),
                Err(_) => p.to_path_buf(),
            }
        };

        self.context_mut().rebase(fix);
        for e in &mut self.entries {
            if let EntryData::User {
                content: Some(Content::Parts(parts)),
                ..
            } = &mut e.data
            {
                for part in parts {
                    if let crate::llm::ContentPart::Attachment(file) = part {
                        file.path = fix(&file.path);
                    }
                }
            }
            let (p, text) = match &mut e.data {
                EntryData::SummaryCompaction(c)
                | EntryData::TurnCompaction(c)
                | EntryData::SessionCompaction(c) => (&mut c.path, &mut c.text),
                EntryData::ToolCompaction { path, text, .. } => (path, text),
                EntryData::Tool {
                    spill: Some(path),
                    content: Some(Content::Text(text)),
                    ..
                } => (path, text),
                _ => continue,
            };
            let new = fix(p);
            context::rebase_summary(text, p, &new);
            *p = new;
        }
    }

    /// 当前日志末尾的条目 ID。
    pub fn leaf(&self) -> Option<&str> {
        self.entries.last().map(|e| e.id())
    }
    pub fn next_id(&self) -> String {
        format!("e{}", self.entries.len() + self.persist.id_offset + 1)
    }

    pub(crate) fn record(&mut self, entry: EntryData) -> Option<String> {
        // 初始 system 在 fork 头确定前构造，随第一条真实消息一起提交。
        let is_message = matches!(
            entry,
            EntryData::User { .. }
                | EntryData::Assistant { .. }
                | EntryData::Tool { .. }
                | EntryData::Context { .. }
        );
        let id = match crate::entry::push(&mut self.entries, self.persist.id_offset, entry) {
            Ok(()) => self.entries.last().map(|e| e.id().to_string()),
            Err(e) => {
                crate::notice::warn(format!("entry 未写入（{e}）"));
                return None;
            }
        };
        // **每有一条消息（用户输入 / 模型回复 / 工具结果）就把它落到 `session.jsonl`。**
        // 以前只在退出 / `/save` 时写：会话进行中文件根本不存在（`-r` 读不到、崩了全丢），
        // 所以才有了「转录快照」那套影子文件。现在文件本身是**活的**。
        if is_message {
            self.flush_append();
        }
        id
    }

    /// 父会话可能还有未落盘的 /clear 或状态记录。只有提交成功的 id 才能交给子会话。
    pub(crate) fn fork_point(&mut self) -> Result<Option<crate::entry::Fork>, String> {
        if !self.persist.durable {
            return Ok(None);
        }
        self.commit_entries()?;
        Ok(self.leaf().map(|entry| crate::entry::Fork {
            session: self.header.id.clone(),
            path: "../..".into(),
            entry: entry.to_owned(),
        }))
    }

    /// 手动保存和消息自动落盘共用同一份游标和写锁。
    fn commit_entries(&mut self) -> Result<(), String> {
        let cursor = crate::entry::commit(
            &self.path.join(crate::entry::FILE),
            self.persist.cursor,
            &self.header,
            &self.entries[self.persist.saved..],
        )?;
        self.persist.cursor = Some(cursor);
        self.persist.saved = self.entries.len();
        Ok(())
    }

    pub(crate) fn flush_append(&mut self) {
        if self.persist.autosave
            && self.persist.saved < self.entries.len()
            && let Err(e) = self.commit_entries()
        {
            crate::notice::warn(format!("会话落盘失败: {e}"));
        }
    }

    /// 恢复 / 新建后的概览（CLI 提示用）。
    pub fn summary(&self) -> String {
        format!("{} 轮历史，{} 次请求", self.turn_count, self.calls)
    }

    /// 当前这份 system prompt **渲染后**的文本（= 发出去的 `messages[0]`）。
    ///
    /// 对齐 pi 的 `session.systemPrompt`：想确认"模型到底看到了什么"就看它，不用去翻历史。
    pub fn system_prompt(&self) -> String {
        self.context.prompt.render()
    }

    /// 当前 system prompt 的**分节**（名字 → 正文，顺序即渲染顺序）。
    ///
    /// 整份照抄（`chat(messages)` 给的 system）时只有 `preamble` 一节。
    pub fn system_sections(&self) -> Vec<(String, String)> {
        Self::sections_of(&self.context.prompt)
    }

    pub(crate) fn sections_of(prompt: &crate::config::SystemPrompt) -> Vec<(String, String)> {
        let names = [
            crate::config::PREAMBLE,
            crate::prompt::CAPABILITIES,
            crate::config::PROJECT_CONTEXT,
            crate::config::MEMORY,
            crate::config::ADDENDUM,
            crate::config::RUNTIME,
        ];
        names
            .iter()
            .filter_map(|name| {
                prompt
                    .get(name)
                    .filter(|text| !text.trim().is_empty())
                    .map(|text| (name.to_string(), text.to_string()))
            })
            .collect()
    }

    /// 恢复后由用户决定是否继续。已落盘的工具结果不会再次执行。
    pub fn has_pending_turn(&self) -> bool {
        self.context.needs_reply()
    }

    /// 先落盘原文，再用日志实际分配的 ID 同步模型上下文。
    pub(crate) fn fold(
        &mut self,
        range: std::ops::Range<usize>,
        storage: &crate::Storage,
        summary: Option<(&str, crate::llm::Usage)>,
    ) -> std::io::Result<()> {
        use crate::StoreType;
        let ids = self.context.ids();
        let bounds = (
            ids[range.start]
                .clone()
                .ok_or_else(|| std::io::Error::other("缺少起始记录"))?,
            ids[range.end - 1]
                .clone()
                .ok_or_else(|| std::io::Error::other("缺少结束记录"))?,
        );
        let raw = serde_json::to_string(&self.context.messages()[range.clone()])?;
        let kind = if summary.is_some() {
            StoreType::Raw {
                prefix: "summary",
                body: &raw,
            }
        } else {
            StoreType::Window(&raw)
        };
        let path = storage.store(Some(&self.path), kind)?;
        let text = match summary {
            Some((body, _)) => context::saved_body(&path, &format!("[上下文摘要]\n{body}")),
            None => context::window_summary_text(&path, &format!("已归档 {} 条消息", range.len())),
        };
        let data = crate::entry::RangeCompaction {
            range: bounds,
            text,
            path,
            folded: range.len(),
            tokens_before: self.context_tokens().map(|n| n.max(0) as usize),
            usage: summary.map(|(_, usage)| usage),
        };
        let entry = if summary.is_some() {
            EntryData::SummaryCompaction(data)
        } else {
            EntryData::SessionCompaction(data)
        };
        let message = entry.replacement();
        let event = entry.event().expect("range compaction");
        if let Some((_, usage)) = summary {
            self.account(&usage);
        }
        self.flush_usage();
        let id = self
            .record(entry)
            .ok_or_else(|| std::io::Error::other("无法记录上下文压缩"))?;
        self.context_mut().fold(range, id, message, event);
        self.flush_append();
        Ok(())
    }

    /// 完整转录：按消息顺序**展开压缩指针**——工具级还原落盘全文，轮次级 / 会话级还原原始消息序列。
    ///
    /// 给 TUI resume 回放用：会话里存的是「摘要 + 指针」，照着回放看着没头没尾；展开才是当初界面上
    /// 真正出现过的内容。落盘文件不在（被删了 / 换了数据根）就退回压缩形式本身。
    ///
    /// 不再把压缩流水里「已不在消息中」的原文追加到末尾——那些原文要么仍在消息
    /// 里（各自展开）、要么属于已归档的窗口块（走 `windows` 重建的摘要消息），另追加一遍只会让回放
    /// 顺序错乱。
    ///
    /// **这是要 `Vec` 的那一版**（公开签名不变）：它必然 `to_vec()` 一次，所以嵌入方的高频调用
    /// 走 [`Session::history_arc`]（缓存命中时只克隆一个 `Arc`）。
    pub fn history(&self) -> Vec<Message> {
        self.history_arc().to_vec()
    }

    /// 同 [`Session::history`]，但返回 `Arc<[Message]>`：**缓存命中时不再读盘**（`load_window_dicts`）、
    /// **不再克隆整卷消息**。
    ///
    /// 缓存的失效靠 `HistoryKey`（下面的私有结构）—— 它从会话状态**现取**（日志条数 / 压缩事件数 / fork 前缀 /
    /// 视图条数 / 就地改视图的次数），不在十几个写入点上各插一行「清缓存」：写没写新 entry、
    /// 视图变没变，都能从状态本身看出来，以后新加写入路径也漏不了。
    pub fn history_arc(&self) -> std::sync::Arc<[Message]> {
        let key = self.history_key();
        {
            let cache = self.lock_history_cache();
            if let Some((cached, expanded)) = cache.as_ref()
                && *cached == key
            {
                return expanded.clone();
            }
        }
        // 没命中：慢慢展开（读指针文件 + 克隆整卷），算完写回
        let expanded: std::sync::Arc<[Message]> = self.expand_history().into();
        *self.lock_history_cache() = Some((key, expanded.clone()));
        expanded
    }

    /// [`Session::history_arc`] 的缓存锚点：见 [`HistoryKey`]。
    fn history_key(&self) -> HistoryKey {
        HistoryKey {
            entries: self.entries.len(),
            compactions: self.context.compactions.len(),
            prefix_len: self.context.prefix_len,
            messages: self.context.messages().len(),
            revisions: self.context.revision,
        }
    }

    /// 缓存本体（毒锁不当错误：缓存脏了顶多重算一次）。
    fn lock_history_cache(
        &self,
    ) -> std::sync::MutexGuard<'_, Option<(HistoryKey, std::sync::Arc<[Message]>)>> {
        self.history_cache.lock_ok()
    }

    /// 从日志还原原始对话。归档用于模型按需读取，不参与摘要重建。
    pub fn history_from_log(
        dir: &Path,
        header: &crate::entry::Header,
        entries: &[crate::entry::Entry],
    ) -> Result<Vec<Message>, String> {
        let mut messages = crate::entry::history(header, entries, None)?;
        if let Some(fork) = &header.fork {
            let i = usize::from(messages.first().is_some_and(|m| m.role == "system"));
            messages.splice(i..i, Self::fork_prefix(dir, fork, 0)?);
        }
        let mut out = Vec::with_capacity(messages.len());
        Self::expand_into(dir, &messages, &mut out, 0);
        Ok(out)
    }

    fn expand_history(&self) -> Vec<Message> {
        if !self.context.compactions.is_empty()
            && let Ok(mut history) = Self::history_from_log(&self.path, &self.header, &self.entries)
        {
            if let (Some(first), Some(system)) =
                (history.first_mut(), self.context.messages().first())
                && first.role == "system"
                && system.role == "system"
            {
                *first = system.clone();
            }
            return history;
        }
        let mut out = Vec::new();
        Self::expand_into(&self.path, self.context.messages(), &mut out, 0);
        out
    }

    fn expand_into(dir: &Path, messages: &[Message], out: &mut Vec<Message>, depth: usize) {
        for m in messages {
            let raw = m
                .compaction
                .as_ref()
                .and_then(Compaction::path)
                .map(PathBuf::from)
                .filter(|p| p.exists());
            match (m.compaction.as_ref(), raw) {
                // 轮次级 / 会话级：落盘的是整段原文（JSON 数组或 JSONL）
                (Some(Compaction::Summary { .. } | Compaction::Session { .. }), Some(path)) => {
                    let mut raws: Vec<Message> = context::load_window_dicts(&path)
                        .into_iter()
                        .filter_map(|v| serde_json::from_value::<Message>(v).ok())
                        .collect();
                    for raw in &mut raws {
                        if let Some(content) = &mut raw.content
                            && let Err(e) = content.resolve(dir)
                        {
                            crate::notice::warn(e);
                        }
                    }
                    // turn 块从真实提问的下一条开始，首条可以是合成的 user 消息。
                    if depth >= 2 || raws.is_empty() {
                        out.push(m.clone());
                        continue;
                    }
                    // 归档按内容寻址，不改写文件本身。嵌套指针在展开时迁移。
                    if let (Some(parent), Some(name)) = (dir.parent(), dir.file_name()) {
                        let from = parent.join(STAGING_DIR).join(name);
                        for raw in &mut raws {
                            Context::rebase_message(raw, &|p| {
                                p.strip_prefix(&from)
                                    .map(|rel| dir.join(rel))
                                    .unwrap_or_else(|_| p.to_owned())
                            });
                        }
                    }
                    Self::expand_into(dir, &raws, out, depth + 1);
                }
                // 工具级：落盘的是被截断的那份输出全文（纯文本，不是消息）。
                //
                // 头区（`header! { … }` 块 / 旧的 `[exit=N]`）不在落盘件里，从压缩后的消息里补回来——否则回放的
                // bash 行看不到退出码，会被当成成功（回放里失败的命令显示 〼 且不带正文）。
                (Some(Compaction::Tool { .. }), Some(path)) if m.role == "tool" => {
                    let pointer = m.content_text();
                    // 头区（`header! { … }` 块）不在落盘件里，从压缩后的消息里补回来；
                    // 旧会话是 `[exit=N]` / 指针行那种文本头 → 按空行切，保持老行为。
                    let (headers, _) = crate::header::split_header_body(&pointer);
                    let head_text = if headers.is_empty() {
                        pointer
                            .split_once("\n\n")
                            .map_or(pointer.clone(), |(head, _)| head.to_string())
                    } else {
                        crate::header::render(&headers)
                    };
                    let full = std::fs::read_to_string(&path).unwrap_or_else(|_| pointer.clone());
                    let text = if head_text.is_empty() || full.starts_with(&head_text) {
                        full
                    } else {
                        format!("{head_text}\n\n{full}")
                    };
                    out.push(Message {
                        status: m.status,
                        attachments: m.attachments.clone(),
                        ..Message::tool_result(
                            m.tool_call_id.clone().unwrap_or_default(),
                            m.tool_name.clone().unwrap_or_default(),
                            text,
                        )
                    });
                }
                _ => out.push(m.clone()),
            }
        }
    }

    // `messages[0]` 的两件维护工作：这里的「运行时状态」与下面的 `/clear` 重建。

    /// 在同一条父链上恢复提示词、用量、压缩事件和每个 owner 的最新快照。
    fn replay_state(
        &mut self,
        config: &Config,
        storage: &crate::Storage,
        state: &State,
    ) -> Result<(), String> {
        let context = Arc::make_mut(&mut self.context);
        let mut system: Option<crate::config::SystemPrompt> = None;
        let mut usage = None;
        let mut tools = std::collections::BTreeMap::new();
        for entry in crate::entry::walk(&self.entries, None)? {
            if let Some(ev) = entry.data.event() {
                if let EntryData::SessionCompaction(c) = &entry.data {
                    context.windows.push(c.path.clone());
                }
                context.compactions.push(ev);
                // 工具首次返回的截断预览没有改写已有上下文。
                if !matches!(entry.data, EntryData::Tool { .. }) {
                    context.watermark_stale = true;
                }
            }
            match &entry.data {
                EntryData::System { verbatim, sections } => {
                    if *verbatim {
                        let one = sections
                            .iter()
                            .find(|s| s.name == crate::config::PREAMBLE)
                            .map(|s| s.text.clone())
                            .unwrap_or_default();
                        system = Some(crate::config::SystemPrompt::verbatim(one));
                    } else {
                        // 分节 patch：**按 name 折叠**到"配置基线"那份上（对齐 pi 的重放语义）。
                        // 之前的整份照抄会被后续 patch 顶掉（此时回到了配置基线）。
                        let mut base = match system.take() {
                            Some(prompt) if !prompt.is_verbatim() => prompt,
                            _ => crate::config::SystemPrompt::build(config, storage),
                        };
                        for sec in sections {
                            base.set(sec.name.clone(), sec.text.clone());
                        }
                        system = Some(base);
                    }
                }
                EntryData::Usage { usage: u, calls } => {
                    usage = Some((*u, *calls));
                    context.watermark_stale = false;
                }
                EntryData::State { owner, data }
                    if data.get("tools").is_some_and(Value::is_object)
                        || data.get("hooks").is_some() =>
                {
                    tools.insert(owner.clone(), data.clone());
                }
                _ => {}
            }
        }
        if let Some(prompt) = system {
            context.prompt = prompt;
        }
        if let Some((usage, calls)) = usage {
            self.calls = calls;
            self.usage_written = Some((usage, calls));
            self.usage = usage;
        }
        for (owner, data) in tools {
            state.restore(&owner, &data);
            self.state_written.insert(owner, data);
        }
        Ok(())
    }

    fn flush_usage(&mut self) {
        if self.usage_written != Some((self.usage, self.calls)) {
            self.record(EntryData::Usage {
                usage: self.usage,
                calls: self.calls,
            });
            self.usage_written = Some((self.usage, self.calls));
        }
    }

    /// API 上报的上下文占用（tokens）——**压缩 / `/clear` 之后那份已过时** → 返回 `None`
    /// （等下一次 API 上报；状态栏据此把环降成空，不要拿旧值当现状）。
    pub fn context_tokens(&self) -> Option<i64> {
        self.context.tokens(self.usage.prompt_tokens)
    }

    // SDK 子会话必须在注册路由、写 brief 或追加消息之前取得租约。
    pub fn acquire_lease(dir: &Path) -> Result<std::fs::File, String> {
        #[cfg(windows)]
        Self::check_deleting(dir)?;
        let file = Self::lock_running(dir)?;
        #[cfg(windows)]
        Self::check_deleting(dir)?;
        Ok(file)
    }

    #[cfg(windows)]
    fn check_deleting(dir: &Path) -> Result<(), String> {
        let mut root = dir;
        while let Some(parent) = root.parent() {
            if deletion_marker(root)
                .try_exists()
                .map_err(|e| e.to_string())?
            {
                return Err("busy".into());
            }
            if !parent.ends_with("children") {
                break;
            }
            let Some(next) = parent.parent() else { break };
            root = next;
        }
        Ok(())
    }

    /// Hold the exclusion marker until deletion completes or the live session is locked again.
    #[cfg(windows)]
    pub fn with_delete_guard(
        dir: &Path,
        mut live: Option<&mut Self>,
        delete: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), String> {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x04000000;
        let _marker = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
            .open(deletion_marker(dir))
            .map_err(|e| format!("无法保护待删除会话：{e}"))?;
        if let Some(session) = live.as_deref_mut() {
            session.lease = None;
        }
        let result = delete();
        if let Err(error) = &result
            && let Some(session) = live
        {
            session.lease =
                Some(Self::lock_running(dir).map_err(|e| format!("{error}；无法恢复会话锁：{e}"))?);
        }
        result
    }

    fn lock_running(dir: &Path) -> Result<std::fs::File, String> {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("建不了会话目录 {}: {e}", dir.display()))?;
        let path = dir.join(".running");
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(|e| format!("建不了 {}: {e}", path.display()))?;
        file.try_lock()
            .map_err(|e| format!("无法独占会话 {}: {e}", dir.display()))?;
        Ok(file)
    }
}
/// 会话 id 的兜底来源：目录名（`chat-20261120-…` 或用户给的 id）。
pub(crate) fn path_name_hint(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// `<本地时间 YYYYMMDD-HHMMSS>_<微秒 6 位>`：看得懂时间、仍可字典序排、同一秒内不撞车。
pub fn timestamp() -> String {
    let now = config::now();
    // `fmt_local_stamp` 吃 `i64`（unix 秒，1970 前为负）；`now()` 给的 `u64` 在 5840 亿年后才溢出。
    let stamp = config::fmt_local_stamp(now.as_secs() as i64);
    format!("{stamp}_{:06}", now.subsec_micros())
}

pub(crate) fn first_line(text: &str) -> Option<String> {
    let line = text.trim().lines().next().unwrap_or("").trim();
    (!line.is_empty()).then(|| line.to_string())
}
