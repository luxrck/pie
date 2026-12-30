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
use crate::entry::{self, Entry, EntryData};
use crate::llm::{Content, Message, Usage};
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
    /// 已确认的文件边界。写入失败时保留原游标和待写记录。
    cursor: Option<entry::Cursor>,
    /// 导入的日志可能跳号，末尾记录也可能使用自定义 ID。
    seq: usize,
    leaf: Option<String>,
    cwd: String,
}

/// 可恢复的会话数据。模型、工具、事件订阅和取消信号由 Pie 管理。
#[derive(Debug)]
pub struct Session {
    pub path: PathBuf,
    persist: Persist,
    pub(crate) lease: Option<std::fs::File>,
    context: Arc<Context>,
    /// 仅在调用方仍持有历史快照时复用，避免把完整转录永久留在内存里。
    history_cache: std::sync::Mutex<Option<std::sync::Weak<[Message]>>>,
    pub header: entry::Header,
    pending: Vec<Entry>,
    /// 只留统计和归档路径，不保留摘要正文或已折叠的消息。
    compactions: Vec<context::Compaction>,
    /// 压缩使最近的上报失效，原始用量仍用于统计。
    usage_stale: bool,
    reported_total: Option<i64>,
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
        let body = tools::header::strip_headers(&text);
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
        let header = entry::Header::new(name_hint, config.effective_cwd().display().to_string());
        let mut session = Self {
            path,
            persist: Persist {
                durable,
                autosave: durable,
                cursor: None,
                seq: 0,
                leaf: None,
                cwd: header.cwd.clone(),
            },
            lease: None,
            context: Arc::default(),
            history_cache: std::sync::Mutex::new(None),

            header,
            pending: Vec::new(),
            compactions: Vec::new(),
            usage_stale: false,
            reported_total: None,
            state_written: HashMap::new(),
            usage_written: None,
            usage: Usage::default(),
            calls: 0,
            title: None,
            turn_count: 0,
        };
        // 首条系统消息也有本地 ID，随第一批消息一起提交。
        session.append(system.message());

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
        self.persist.seq = entry::sequence(&entries);
        self.persist.leaf = entries.last().map(|e| e.id().to_owned());
        self.persist.cursor = Some(cursor);
        self.persist.cwd = proj.cwd.unwrap_or_else(|| header.cwd.clone());
        self.title = proj.title;
        self.header = header;
        // 丢掉构造新会话时暂存的初始系统消息，恢复后不再持有已提交的 entries。
        self.pending.clear();
        self.replay_state(config, storage, state, &entries)?;
        self.materialize_fork()?;
        let initial_system = entries
            .first()
            .filter(|e| matches!(e.data, EntryData::SystemMessage { .. }))
            .map(|e| e.id().to_owned());
        // 用户轮数：`synthetic` 的（注入的图片消息，role 也是 user）不算轮次；
        // fork 前缀里的也算（它同样是这段对话的"问过几句"）
        self.turn_count += proj.prompts;
        if self.title.is_none() {
            // 旧文件没有 title：从首个用户消息补（不立刻写回，下次 save 就带上了）
            self.title = proj
                .messages
                .iter()
                .find(|m| m.starts_turn() && !m.hidden)
                .and_then(|m| match &m.content {
                    Some(Content::Text(t)) => first_line(t),
                    _ => None,
                });
        }

        self.context_mut().restore(initial_system, proj.messages);
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn defer_writes(&mut self) {
        self.persist.autosave = false;
    }

    pub(crate) fn save(&mut self, cwd: String) -> Result<(), String> {
        if cwd != self.persist.cwd {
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
        self.history_cache
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .take();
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
                Err(_) if self.windows().next().is_some() => return Ok(()),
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
    pub(crate) fn commit_system(&mut self, prompt: config::SystemPrompt) {
        let sections = prompt.diff(self.context.system());
        if sections.is_empty() {
            return;
        }
        self.record(EntryData::System {
            verbatim: prompt.is_verbatim(),
            sections,
        });
        self.context_mut().replace_system(prompt.message());
    }

    /// 只在这里把新消息和它的日志 ID 一起追加到当前视图。
    pub(crate) fn append(&mut self, mut message: Message) -> &Message {
        message.id = self.record(EntryData::from_message(message.clone()));
        self.context_mut().append(message)
    }

    pub(crate) fn account(&mut self, usage: &crate::llm::Usage) {
        self.usage = *usage;
        self.calls = self.calls.saturating_add(1);
        self.usage_stale = false;
    }

    pub(crate) fn sanitize(&mut self) -> (usize, usize) {
        let before = self.context.messages().len();
        let (patched, removed) = self.context_mut().sanitize();
        let dropped = before - self.context.messages().len();
        for target in removed {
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
                // 继承消息的本地 ID 是 `None`（每次 load 按 header.fork 物化）。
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
                let mut message = m.clone();
                message.id = None;
                seeded.push(message);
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
        self.reported_total
    }

    pub fn compactions(&self) -> &[context::Compaction] {
        &self.compactions
    }

    pub fn windows(&self) -> impl Iterator<Item = &Path> {
        self.compactions
            .iter()
            .filter(|c| c.kind == context::CompactionKind::Session)
            .map(|c| c.path.as_path())
    }

    /// 追加和恢复走同一套增量统计，避免每次查询都重读日志。
    fn observe(&mut self, data: &EntryData) {
        if let Some(c) = data.compaction() {
            self.compactions.push(c);
            self.usage_stale = true;
        }
        let usage = match data {
            EntryData::Assistant { usage, .. } => usage.as_ref(),
            EntryData::SummaryCompaction(c) => c.usage.as_ref(),
            _ => None,
        };
        if let Some(n) = usage.and_then(|u| u.total_tokens) {
            self.reported_total = Some(self.reported_total.unwrap_or_default().saturating_add(n));
        }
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
        for c in &mut self.compactions {
            c.path = fix(&c.path);
        }
        for e in &mut self.pending {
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
                EntryData::SummaryCompaction(c) | EntryData::SessionCompaction(c) => {
                    (&mut c.path, &mut c.text)
                }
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
        self.persist.leaf.as_deref()
    }
    pub fn next_id(&self) -> String {
        format!("e{}", self.persist.seq + 1)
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
        let id = self.next_id();
        let row = Entry {
            base: entry::Base::new(id.clone(), self.persist.leaf.clone()),
            data: entry,
        };
        if let Err(e) = row.validate() {
            crate::notice::warn(format!("entry 未写入（{e}）"));
            return None;
        }
        if let EntryData::Cwd { cwd } = &row.data {
            self.persist.cwd.clone_from(cwd);
        }
        self.observe(&row.data);
        self.persist.seq += 1;
        self.persist.leaf = Some(id.clone());
        self.pending.push(row);
        // **每有一条消息（用户输入 / 模型回复 / 工具结果）就把它落到 `session.jsonl`。**
        // 以前只在退出 / `/save` 时写：会话进行中文件根本不存在（`-r` 读不到、崩了全丢），
        // 所以才有了「转录快照」那套影子文件。现在文件本身是**活的**。
        if is_message {
            self.flush_append();
        }
        Some(id)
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
            &self.pending,
        )?;
        self.persist.cursor = Some(cursor);
        self.pending.clear();
        self.pending.shrink_to(8);
        Ok(())
    }

    pub(crate) fn flush_append(&mut self) {
        if self.persist.autosave
            && !self.pending.is_empty()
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
        self.context
            .system()
            .map(Message::content_text)
            .unwrap_or_default()
    }

    /// 当前 system prompt 的**分节**（名字 → 正文，顺序即渲染顺序）。
    ///
    /// 整份照抄（`chat(messages)` 给的 system）时只有 `preamble` 一节。
    pub fn system_sections(&self) -> Vec<(String, String)> {
        let Some(system) = self.context.system() else {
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
                    vec![(config::PREAMBLE.into(), text)]
                }
            }
        }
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
        let messages = self.context.messages();
        let bounds = (
            messages[range.start]
                .id
                .clone()
                .ok_or_else(|| std::io::Error::other("缺少起始记录"))?,
            messages[range.end - 1]
                .id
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
            text: text.clone(),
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
        let mut message = entry.compaction().expect("range compaction").message(text);
        if let Some((_, usage)) = summary {
            self.account(&usage);
        }
        self.flush_usage();
        let id = self
            .record(entry)
            .ok_or_else(|| std::io::Error::other("无法记录上下文压缩"))?;
        message.id = Some(id);
        self.context_mut().fold(range, message);
        self.flush_append();
        Ok(())
    }

    /// 已提交的字节位置和当前待写条数。
    pub(crate) fn checkpoint(&self) -> (u64, usize) {
        (
            self.persist.cursor.map_or(0, |c| c.valid),
            self.pending.len(),
        )
    }

    /// 提交成功时旧 pending 已移到磁盘，需从文件增量跳过这部分。
    pub(crate) fn entries_since(&self, (offset, skip): (u64, usize)) -> Result<Vec<Entry>, String> {
        let end = self.checkpoint().0;
        if offset == end {
            return Ok(self.pending[skip..].to_vec());
        }
        let mut entries =
            entry::read_range(&self.path.join(entry::FILE), offset..end, &self.header)?;
        if skip > entries.len() {
            return Err("会话增量缺少已提交的记录".into());
        }
        entries.drain(..skip);
        entries.extend_from_slice(&self.pending);
        Ok(entries)
    }

    /// 完整转录。没有压缩时直接展开当前消息，压缩过的会话按需回放日志。
    pub fn history(&self) -> Vec<Message> {
        if let Some(shared) = self
            .history_cache
            .lock_ok()
            .as_ref()
            .and_then(|w| w.upgrade())
        {
            return shared.to_vec();
        }
        self.expand_history()
    }

    pub fn history_arc(&self) -> Arc<[Message]> {
        let mut cache = self.history_cache.lock_ok();
        if let Some(shared) = cache.as_ref().and_then(|w| w.upgrade()) {
            return shared;
        }
        let expanded: Arc<[Message]> = self.expand_history().into();
        *cache = Some(Arc::downgrade(&expanded));
        expanded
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
        if !self.compactions.is_empty()
            && let Ok(mut history) = self
                .entries_since((0, 0))
                .and_then(|entries| Self::history_from_log(&self.path, &self.header, &entries))
        {
            // 日志可能从 user 开始。只有原始提示词的 ID 匹配时才能覆盖首条消息。
            let Some(system) = self.context.system() else {
                return history;
            };
            if let Some(first) = history.first_mut()
                && system.id.is_some()
                && first.id == system.id
                && first.role == "system"
            {
                *first = system.clone();
            } else {
                history.insert(0, system.clone());
            }
            return history;
        }
        let mut out = Vec::new();
        Self::expand_into(&self.path, self.context.messages(), &mut out, 0);
        out
    }

    /// 归档原文可能是 JSON 数组或逐行 JSON。跳过不可读的单条记录。
    fn read_window(path: &Path) -> Vec<Message> {
        let Ok(text) = std::fs::read_to_string(path) else {
            return Vec::new();
        };
        if text.trim_start().starts_with('[') {
            return serde_json::from_str::<Vec<Value>>(&text)
                .unwrap_or_default()
                .into_iter()
                .filter_map(|v| serde_json::from_value(v).ok())
                .collect();
        }
        text.lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }

    fn expand_into(dir: &Path, messages: &[Message], out: &mut Vec<Message>, depth: usize) {
        for m in messages {
            match (&m.compaction, &m.spill) {
                (Some(c), _) if c.path.exists() => {
                    let path = &c.path;
                    let mut raws = Self::read_window(path);
                    for raw in &mut raws {
                        if let Some(content) = &mut raw.content
                            && let Err(e) = content.resolve(dir)
                        {
                            crate::notice::warn(e);
                        }
                    }
                    if depth >= 2 || raws.is_empty() {
                        out.push(m.clone());
                        continue;
                    }
                    // 归档按内容寻址，不改写文件本身。嵌套指针在展开时迁移。
                    if let (Some(parent), Some(name)) = (dir.parent(), dir.file_name()) {
                        let from = parent.join(STAGING_DIR).join(name);
                        for raw in &mut raws {
                            raw.rebase(&|p| {
                                p.strip_prefix(&from)
                                    .map(|rel| dir.join(rel))
                                    .unwrap_or_else(|_| p.to_owned())
                            });
                        }
                    }
                    Self::expand_into(dir, &raws, out, depth + 1);
                }
                // 工具预览对应被截断的输出全文（纯文本，不是消息）。
                //
                // 头区（`header! { … }` 块 / 旧的 `[exit=N]`）不在落盘件里，从压缩后的消息里补回来——否则回放的
                // bash 行看不到退出码，会被当成成功（回放里失败的命令显示 〼 且不带正文）。
                (_, Some(path)) if m.role == "tool" && path.exists() => {
                    let pointer = m.content_text();
                    // 头区（`header! { … }` 块）不在落盘件里，从压缩后的消息里补回来；
                    // 旧会话是 `[exit=N]` / 指针行那种文本头 → 按空行切，保持老行为。
                    let (headers, _) = tools::header::split_header_body(&pointer);
                    let head_text = if headers.is_empty() {
                        pointer
                            .split_once("\n\n")
                            .map_or(pointer.clone(), |(head, _)| head.to_string())
                    } else {
                        tools::header::render(&headers)
                    };
                    let full = std::fs::read_to_string(path).unwrap_or_else(|_| pointer.clone());
                    let text = if head_text.is_empty() || full.starts_with(&head_text) {
                        full
                    } else {
                        format!("{head_text}\n\n{full}")
                    };
                    out.push(Message {
                        id: m.id.clone(),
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

    /// 在同一条父链上恢复提示词、用量、压缩事件和每个 owner 的最新快照。
    fn replay_state(
        &mut self,
        config: &Config,
        storage: &crate::Storage,
        state: &State,
        entries: &[Entry],
    ) -> Result<(), String> {
        let mut system: Option<crate::config::SystemPrompt> = None;
        let mut usage = None;
        let mut tools = std::collections::BTreeMap::new();
        for entry in entry::walk(entries, None)? {
            self.observe(&entry.data);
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
                    self.usage_stale = false;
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
            self.context_mut().replace_system(prompt.message());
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
        if self.usage_stale {
            None
        } else {
            self.usage.prompt_tokens
        }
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
