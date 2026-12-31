//! 会话层负责日志持久化、用量和完整转录，保存可回放的上下文。
//! [`Session::context`] 提供当前上下文的只读视图，[`Session::history`] 展开压缩前的历史。
//!
//! 一次性模式使用暂存会话，目录在 `<sessions>/.staging/<id>/`，写法跟普通会话一样，
//! 记录在首次 `save()` 时一起写入，未保存的目录随会话释放。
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
use crate::entry::{self, Entry, EntryData, RangeCompaction};
use crate::llm::{Content, ContentPart, Message, Usage};
use crate::state::State;
use crate::tools;
pub use crate::turn::{FollowUp, InputFile, PendingInput};
use serde_json::{Value, json};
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

/// 独立进程可以按 PID 取消。进程内会话共用宿主 PID，只能单独取消任务。
pub enum Host {
    /// CLI 独占进程。
    Process,
    /// 进程内执行，自行获取锁。
    Inline,
    /// Server 和 fork 已在打开会话前取得该目录的独占锁。
    Locked(Lease),
}

/// 打开会话之前取得的独占锁，只能交给原目录的会话。
#[derive(Debug)]
pub struct Lease {
    dir: PathBuf,
    file: std::fs::File,
}

impl Drop for Lease {
    fn drop(&mut self) {
        // fork 后子进程可能短暂持有同一个文件描述符，显式解锁让下一次打开立即可用。
        let _ = self.file.unlock();
    }
}

/// 会话文件的写入进度和运行租约。
#[derive(Debug)]
struct Persist {
    /// 普通会话自动追加消息。暂存会话在首次保存时转为普通会话，未保存就释放时删除目录。
    durable: bool,
    #[cfg(test)]
    deferred: bool,
    lease: Option<Lease>,
    pending: Vec<Entry>,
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
    context: Arc<Context>,
    pub header: entry::Header,
    /// 只留统计和归档路径，不保留摘要正文或已折叠的消息。
    compactions: Vec<context::Compaction>,
    /// 最近一次普通回复或手动压缩后测量的用量。
    pub usage: Usage,
    /// 会话标题 = 首个用户输入的首行（落成 `title` 条目）。
    pub title: Option<String>,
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
    /// 空的临时会话还没有对外可用的 ID。
    pub fn id(&self) -> Option<String> {
        (self.is_durable() || self.header.parent.is_some() || self.context().messages().len() > 1)
            .then(|| self.header.id.clone())
    }
    /// 返回持久会话目录，暂存路径仅供内部写入。
    pub fn dir(&self) -> Option<PathBuf> {
        self.is_durable().then(|| self.path.clone())
    }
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
                #[cfg(test)]
                deferred: false,
                lease: None,
                pending: Vec::new(),
                cursor: None,
                seq: 0,
                leaf: None,
                cwd: header.cwd.clone(),
            },
            context: Arc::default(),
            header,
            compactions: Vec::new(),
            usage: Usage::default(),
            title: None,
        };
        // 首条系统消息也有本地 ID，随第一批消息一起提交。
        session.append(system.message()).expect("初始系统消息");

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
        self.persist.pending.clear();
        self.replay_state(config, storage, state, &entries)?;
        if let Some(fork) = &self.header.fork {
            match Self::fork_prefix(&self.path, fork, 0) {
                Ok(prefix) => self.context_mut().inherit(prefix),
                // 旧会话可能已经将前缀归档，允许仅凭本地记录继续。
                Err(_) if self.windows().next().is_some() => {}
                Err(e) => return Err(e),
            }
        }
        let initial_system = entries
            .first()
            .filter(|e| matches!(e.data, EntryData::SystemMessage { .. }))
            .map(|e| e.id().to_owned());
        if self.title.is_none() {
            // 旧文件没有 title：从首个用户消息补（不立刻写回，下次 save 就带上了）
            self.title = proj
                .messages
                .iter()
                .find(|m| m.starts_turn() && m.source.is_none() && !m.hidden)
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
        self.persist.deferred = true;
    }

    pub(crate) fn cwd(&mut self, cwd: String) {
        if cwd != self.persist.cwd {
            self.record(EntryData::Cwd { cwd });
        }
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
        if renamed {
            // 目录换了地方 → 账本 / 视图里记的**旧绝对路径**（压缩原文、窗口块）全部作废：
            // `/clear` 归档的窗口块指向 `.staging/…`（rename 后不存在了）→ 窗口摘要重建不出来，
            // `history()` 也展不开。趁着刚搬完赶紧改过来。
            self.rebase_paths(&from);
        }
        Ok(())
    }

    /// 供回调使用的只读会话信息，不持有文件锁。
    pub fn view(&self, cwd: PathBuf) -> crate::ctx::SessionView {
        crate::ctx::SessionView {
            id: config::name_of(&self.path),
            path: self.path.clone(),
            cwd,
            title: self.title.clone().unwrap_or_default(),
        }
    }
    /// 用 `session.context().clone()` 保留当前快照。完整转录请用 [`Self::history`]。
    pub fn context(&self) -> &Arc<Context> {
        &self.context
    }

    // 只有修改上下文时才分离仍被 Turn 或 SDK 持有的快照。
    fn context_mut(&mut self) -> &mut Context {
        Arc::make_mut(&mut self.context)
    }

    /// 已提升（活过进程）了吗？`false` = 还在 `.staging/` 里，`Drop` 就删。
    pub fn is_durable(&self) -> bool {
        self.persist.durable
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
        let history = entry::history(&parent_log.0, &parent_log.1, Some(&fork.entry)).map_err(|e| {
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
    pub(crate) fn append(&mut self, mut message: Message) -> Result<&Message, String> {
        message.id = Some(
            self.record(EntryData::from_message(message.clone()))
                .ok_or_else(|| "会话消息无法写入日志".to_owned())?,
        );
        // 写入失败时保留 pending 和对应的内存消息，供调用者重新保存。
        let system = message.role == "system";
        let index = self.context_mut().append(message);
        if !system {
            self.flush()?;
        }
        Ok(&self.context.messages()[index])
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

    /// 只读父日志的子任务可引用派生点。独立会话和带附件的会话持有自己的副本。
    pub(crate) fn inherit(
        &mut self,
        history: &[Message],
        mut point: Option<entry::Fork>,
        ctx: &crate::Ctx,
    ) -> Result<(), String> {
        let mut messages = Self::fork_messages(history);
        for message in &mut messages {
            let Some(Content::Parts(parts)) = &mut message.content else {
                continue;
            };
            for part in parts {
                let ContentPart::Attachment(file) = part else {
                    continue;
                };
                point = None;
                if let Err(err) = ctx.store_file(file) {
                    crate::notice::warn(err.to_string());
                    let id = file.preview().id;
                    message.attachments.retain(|a| a.id != id);
                    *part = ContentPart::Text(format!("[附件缺失：{}]", file.name));
                }
            }
        }
        if let Some(point) = point {
            self.context_mut().inherit(messages);
            self.header.fork = Some(point);
        } else {
            for message in messages {
                self.append(message)?;
            }
        }
        Ok(())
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

    pub fn compactions(&self) -> &[context::Compaction] {
        &self.compactions
    }

    pub fn windows(&self) -> impl Iterator<Item = &Path> {
        self.compactions
            .iter()
            .filter(|c| c.kind == context::CompactionKind::Session)
            .map(|c| c.path.as_path())
    }

    /// 追加与回放共用同一条路径。摘要请求的用量不代表压缩后的上下文占用。
    fn observe(&mut self, data: &EntryData) {
        match data {
            EntryData::Assistant {
                usage: Some(usage), ..
            } => self.usage = *usage,
            EntryData::SummaryCompaction(c) | EntryData::SessionCompaction(c) => {
                self.usage = c.context_usage.unwrap_or_default();
            }
            _ => {}
        }
        if let Some(compaction) = data.compaction() {
            self.compactions.push(compaction);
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
        for e in &mut self.persist.pending {
            if let EntryData::User {
                content: Some(Content::Parts(parts)),
                ..
            }
            | EntryData::Tool {
                files: Some(Content::Parts(parts)),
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

    pub(crate) fn record_state(&mut self, state: &State, registry: &crate::tools::Registry) {
        for (owner, data) in state.take_changes(registry.owners()) {
            self.record(EntryData::State { owner, data });
        }
    }

    /// 分配日志 ID 并暂存记录。调用方决定写入时机。
    pub(crate) fn record(&mut self, entry: EntryData) -> Option<String> {
        let id = format!("e{}", self.persist.seq + 1);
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
        self.persist.pending.push(row);
        Some(id)
    }

    /// 父会话可能还有未落盘的 /clear 或状态记录。只有提交成功的 id 才能交给子会话。
    pub(crate) fn fork_point(&mut self) -> Result<Option<crate::entry::Fork>, String> {
        if !self.persist.durable {
            return Ok(None);
        }
        self.save()?;
        Ok(self.persist.leaf.as_ref().map(|entry| crate::entry::Fork {
            session: self.header.id.clone(),
            path: "../..".into(),
            entry: entry.to_owned(),
        }))
    }

    /// 手动保存和消息自动落盘共用同一份游标和写锁。
    pub(crate) fn save(&mut self) -> Result<(), String> {
        let cursor = crate::entry::commit(
            &self.path.join(crate::entry::FILE),
            self.persist.cursor,
            &self.header,
            &self.persist.pending,
        )?;
        self.persist.cursor = Some(cursor);
        self.persist.pending.clear();
        self.persist.pending.shrink_to(8);
        Ok(())
    }

    /// 自动写入只处理普通会话的待写记录。失败时保留这批记录供下次重试。
    pub(crate) fn flush(&mut self) -> Result<(), String> {
        #[cfg(test)]
        if self.persist.deferred {
            return Ok(());
        }
        if self.persist.durable && !self.persist.pending.is_empty() {
            self.save().map_err(|e| format!("会话落盘失败: {e}"))?;
        }
        Ok(())
    }

    /// 先保存原文，返回待提交的压缩记录与替换消息。
    pub(crate) fn archive(
        &self,
        range: std::ops::Range<usize>,
        storage: &crate::Storage,
        summary: Option<(&str, Usage)>,
    ) -> std::io::Result<(RangeCompaction, Message)> {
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
        let data = RangeCompaction {
            range: bounds,
            text: text.clone(),
            path,
            folded: range.len(),
            tokens_before: self.usage.prompt_tokens.map(|n| n.max(0) as usize),
            usage: summary.map(|(_, usage)| usage),
            context_usage: None,
        };
        let kind = if summary.is_some() {
            context::CompactionKind::Summary
        } else {
            context::CompactionKind::Session
        };
        let message = data.metadata(kind).message(text);
        Ok((data, message))
    }

    /// 压缩记录和替换消息使用同一 ID，调用方无需直接修改上下文。
    pub(crate) fn fold(
        &mut self,
        range: std::ops::Range<usize>,
        entry: EntryData,
        mut message: Message,
    ) -> std::io::Result<()> {
        message.id = Some(
            self.record(entry)
                .ok_or_else(|| std::io::Error::other("无法记录上下文压缩"))?,
        );
        self.context_mut().fold(range, message);
        self.flush().map_err(std::io::Error::other)
    }

    /// 已提交的字节位置和当前待写条数。
    pub(crate) fn checkpoint(&self) -> (u64, usize) {
        (
            self.persist.cursor.map_or(0, |c| c.valid),
            self.persist.pending.len(),
        )
    }

    /// 提交成功时旧 pending 已移到磁盘，需从文件增量跳过这部分。
    pub(crate) fn entries_since(&self, (offset, skip): (u64, usize)) -> Result<Vec<Entry>, String> {
        let end = self.checkpoint().0;
        if offset == end {
            return Ok(self.persist.pending[skip..].to_vec());
        }
        let mut entries =
            entry::read_range(&self.path.join(entry::FILE), offset..end, &self.header)?;
        if skip > entries.len() {
            return Err("会话增量缺少已提交的记录".into());
        }
        entries.drain(..skip);
        entries.extend_from_slice(&self.persist.pending);
        Ok(entries)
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

    /// 完整转录。没有压缩时直接展开当前消息，压缩过的会话按需回放日志。
    pub fn history(&self) -> Vec<Message> {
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
                EntryData::State { owner, data }
                    if data.get("tools").is_some_and(Value::is_object)
                        || data.get("hooks").is_some() =>
                {
                    tools.insert(owner, data);
                }
                _ => {}
            }
        }
        if let Some(prompt) = system {
            self.context_mut().replace_system(prompt.message());
        }
        for (owner, data) in tools {
            state.restore(owner, data);
        }
        Ok(())
    }

    /// 会话持有运行锁直到释放。登记失败时不留锁，也不让后续保存重放失败的登记。
    pub(crate) fn start(&mut self, host: Host, storage: &crate::Storage) -> Result<(), String> {
        if self.persist.lease.is_some() {
            return Err("会话已在运行".into());
        }
        let inline = !matches!(host, Host::Process);
        let lease = match host {
            Host::Locked(lease) if lease.dir == self.path => lease,
            Host::Locked(_) => return Err("运行锁不属于当前会话".into()),
            _ => Self::acquire_lease(&self.path)?,
        };
        let mut data = json!({
            "pid": std::process::id(),
            "started": config::now().as_millis() as u64,
        });
        if inline {
            data["inline"] = json!(true);
            if let Some(parent) = self
                .path
                .parent()
                .filter(|p| p.file_name().is_some_and(|n| n == "children"))
                .and_then(Path::parent)
            {
                data["parent"] = json!(crate::tools::task::logical_id(&storage.sessions(), parent));
            }
        }
        // task spawn 通过环境变量传递父会话、任务和角色。子进程写自己的日志。
        for (key, env) in [
            ("prompt", "PIE_TASK_PROMPT"),
            ("tools", "PIE_TASK_TOOLS"),
            ("mode", "PIE_TASK_MODE"),
            ("parent", "PIE_TASK_PARENT"),
            ("agent", "PIE_TASK_AGENT"),
        ] {
            if let Ok(value) = std::env::var(env)
                && !value.is_empty()
            {
                data[key] = Value::String(value);
            }
        }
        let snapshot = data.to_string();
        let leaf = self.persist.leaf.clone();
        self.record(EntryData::State {
            owner: "runtime".into(),
            data,
        })
        .ok_or("运行记录无效")?;
        if let Err(err) = self.save() {
            self.persist.pending.pop();
            self.persist.seq -= 1;
            self.persist.leaf = leaf;
            return Err(err);
        }
        self.persist.lease = Some(lease);
        // 目录扫描用的缓存，日志提交成功后再更新。
        if let Err(e) = crate::storage::write_swap(
            &self.path.join(crate::tree::RUNTIME_MARKER),
            snapshot.as_bytes(),
        ) {
            crate::notice::warn(format!("runtime 快照落盘失败: {e}"));
        }
        Ok(())
    }

    /// SDK 子会话必须在注册路由、写 brief 或追加消息之前取得租约。
    pub fn acquire_lease(dir: &Path) -> Result<Lease, String> {
        #[cfg(windows)]
        Self::check_deleting(dir)?;
        let lease = Self::lock_running(dir)?;
        #[cfg(windows)]
        Self::check_deleting(dir)?;
        Ok(lease)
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
            session.persist.lease = None;
        }
        let result = delete();
        if let Err(error) = &result
            && let Some(session) = live
        {
            session.persist.lease =
                Some(Self::lock_running(dir).map_err(|e| format!("{error}；无法恢复会话锁：{e}"))?);
        }
        result
    }

    fn lock_running(dir: &Path) -> Result<Lease, String> {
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
        Ok(Lease {
            dir: dir.to_owned(),
            file,
        })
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
