//! 会话的**收件箱**：别的 agent / 人 / 外部客户端给这个会话递的话。
//!
//! 为什么单独一个类型（而不是 `Session` 上的一个 `Vec`）：
//!
//! - **投递发生在锁外**。会话跑回合时被 `&mut` 借走，同进程的父 agent、将来的跨进程
//!   listener 都拿不到它 —— 所以队列要住在 `Arc` 里，`push` 不需要 `&mut Session`；
//! - **要能唤醒**：常驻的 member 得能"等有货"（[`Inbox::wait`]），那需要一个 `Notify`；
//! - **和 [`crate::op::Op`] 对称**：那是"宿主改实例"的投递通道，这是"给模型递话"
//!   的投递通道，两者都是"锁外排队、回合边界取走"。
//!
//! 时序（与 Esc 明确分开）：
//!
//! | 通道 | 何时生效 | 用途 |
//! | --- | --- | --- |
//! | [`crate::cancel::Cancel`] | **立即** | 停止 / Esc |
//! | `Inbox` | **回合边界**（`Pie::drain_inbox`） | 递话 / steer / 追加任务 |
//!
//! 消息**不落盘**：一旦被 drain 就变成 `session.jsonl` 里的消息（带
//! [`Message::source`](crate::llm::Message)）；没 drain 就崩 = 丢（它还没生效，丢了是对的）。
//!
//! **一条消息 = 一批 `Message`**（`0..n` 条 `system` + `1..n` 条 `user`，**最后一条必须是 user**）。
//! 为什么允许 `system`：那是"父给子追加一条规则"的正当需求；为什么不允许 `system` 收尾：
//! 那样这一批不构成"一次提问"，下一轮模型没有要回应的问题。**`assistant` / `tool` 一律不收**——
//! 那是伪造对方说过的话 / 远程触发工具，两件事都不能由外部来做。
//!
//! 进程内路由表：[`route`] / [`lookup`] / [`unroute`]，键是**会话目录的绝对路径**（不是 session id
//! —— 不同的树里都可能有 `children/agent-1`，id 会撞）。

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::event::Topic;
use crate::llm::Message;
use crate::sync::LockExt;
use serde_json::json;

/// 默认队列上限：满了 `push` 明确报错（**不静默丢**，也不无限涨）。
pub const DEFAULT_INBOX_MAX: usize = 64;

/// **一批**消息的正文总字节上限（32 KiB）：够一次纠偏 + 几条规则，又不至于让外部客户端
/// 把整份日志塞进来。
pub const MAX_BATCH_BYTES: usize = 32 * 1024;

/// 一批最多几条（`system` + `user` 合计）。
pub const MAX_BATCH_ITEMS: usize = 8;

/// 这话是**哪个 agent** 说的（落进 `Message.source`，只进会话文件、不进 API）。
///
/// 只有一种发送方：**另一个 agent**。人想对会话说话就走会话自己的入口（TUI / `chat`），
/// 不需要一条"以用户身份旁路投递"的通道 —— 那既有身份伪装的风险，也让 `turns` 口径变复杂。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Source {
    /// 发送方的会话 id（目录名）。
    pub session: String,
    /// 它在 `children/` 里的名字（`agent-1` 之类）；没有就 `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// 收件箱里的一条消息。
#[derive(Clone, Debug)]
pub struct InboxMsg {
    /// 单调递增 id（投递方拿它做回执 / 去重）。
    pub id: u64,
    pub from: Source,
    /// `0..n` 条 `system` + `1..n` 条 `user`（最后一条必须是 `user`）。
    pub messages: Vec<crate::llm::Message>,
    /// 投递时刻（`config::now()`，仓里唯一的时钟出口）。
    pub at: Duration,
}

impl InboxMsg {
    /// 正文（给日志 / 测试用；真实投递走 `messages`）。
    pub fn text(&self) -> String {
        self.messages
            .iter()
            .map(|m| m.content_text())
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// `push` 的失败语义（都是**明确错误**，不静默丢）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InboxError {
    /// 队列满了（投递方该重试或放弃，而不是以为送达了）。
    Full { max: usize },
    /// 一条也没有（或全是空白）。
    Empty,
    /// 正文太长（超过 [`MAX_BATCH_BYTES`]）。
    TooLong { limit: usize },
    /// 条数太多（超过 [`MAX_BATCH_ITEMS`]）。
    TooMany { limit: usize },
    /// 角色不对：只收 `system` / `user`（且最后一条必须是 `user`）。
    BadRole { index: usize, detail: String },
    /// 跨进程投递失败（写 `inbox.jsonl` 的 I/O 错）。
    Io(String),
    /// `to` 解析不出任何会话目录（名字就错了 / 目录不存在）。
    NotFound { to: String },
    /// 发给自己（那是死循环的种子）。
    SelfSend,
}

impl std::fmt::Display for InboxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            InboxError::Full { max } => write!(f, "收件箱已满（{max} 条）"),
            InboxError::Empty => write!(f, "消息是空的"),
            InboxError::TooLong { limit } => write!(f, "正文超过 {limit} 字节"),
            InboxError::TooMany { limit } => write!(f, "一次最多 {limit} 条"),
            InboxError::BadRole { index, detail } => {
                write!(f, "第 {} 条不合规：{detail}", index + 1)
            }
            InboxError::Io(e) => write!(f, "跨进程投递失败：{e}"),
            InboxError::NotFound { to } => write!(
                f,
                "找不到 agent {to:?}（试过：树根的 children / 自身的 children / lead / 会话目录 / 路径）"
            ),
            InboxError::SelfSend => write!(f, "不能发给自己（那是死循环的种子）"),
        }
    }
}

impl std::error::Error for InboxError {}

struct Inner {
    queue: Mutex<VecDeque<InboxMsg>>,
    /// 有货就 `notify_waiters`：常驻 member 的 `wait` 靠它。
    notify: tokio::sync::Notify,
    seq: AtomicU64,
    max: usize,
}

/// 会话的收件箱（`Clone` 是**共享**语义：内部是 `Arc`）。
#[derive(Clone)]
pub struct Inbox {
    pub(crate) bus: crate::event::WeakBus,
    inner: Arc<Inner>,
}

impl std::fmt::Debug for Inbox {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Inbox")
            .field("len", &self.len())
            .field("max", &self.inner.max)
            .finish()
    }
}

impl Default for Inbox {
    fn default() -> Self {
        Self::new(DEFAULT_INBOX_MAX)
    }
}

/// 结构校验（**策略**不在这里）：非空、条数、角色、最后一条是 `user`、总字节。
///
/// "谁能发 `system`" 放在调用方（[`crate::pie::Pie::send`]）——它才知道发送方是 agent 还是人。
fn validate(messages: &[crate::llm::Message]) -> Result<(), InboxError> {
    if messages.is_empty() {
        return Err(InboxError::Empty);
    }
    if messages.iter().all(|m| m.content_text().trim().is_empty()) {
        return Err(InboxError::Empty);
    }
    if messages.len() > MAX_BATCH_ITEMS {
        return Err(InboxError::TooMany {
            limit: MAX_BATCH_ITEMS,
        });
    }
    let mut total = 0usize;
    for (i, m) in messages.iter().enumerate() {
        match m.role.as_str() {
            "user" | "system" => {}
            other => {
                return Err(InboxError::BadRole {
                    index: i,
                    detail: format!("只收 system / user，收到 {other}"),
                });
            }
        }
        let text = m.content_text();
        if text.trim().is_empty() {
            return Err(InboxError::BadRole {
                index: i,
                detail: "正文是空的".to_string(),
            });
        }
        total += text.len();
    }
    if total > MAX_BATCH_BYTES {
        return Err(InboxError::TooLong {
            limit: MAX_BATCH_BYTES,
        });
    }
    if messages.last().map(|m| m.role.as_str()) != Some("user") {
        return Err(InboxError::BadRole {
            index: messages.len() - 1,
            detail: "最后一条必须是 user（否则这一轮没有要回应的问题）".to_string(),
        });
    }
    Ok(())
}

/// 跨进程投递时单条正文的上限（与 `mail` 工具一致：留足 JSON 转义余量后仍 < 4 KiB，
/// 才能保证 `O_APPEND` 的单次写入是原子的）。
pub const MAX_FILE_TEXT_BYTES: usize = 2 * 1024;

/// **跨进程投递**：把一批消息合并成一行 JSON，追加到目标会话的 `inbox.jsonl`。
///
/// 读端是 `Inbox::read_file`（每步开头），格式与 `mail` 工具完全一致
/// （`{"from","text"}`）—— 两个投递方共用同一个读端，少一套格式就少一处会漂的地方。
///
/// 与内存收件箱的差别（都写在这里，别指望读端再补）：
///   - 只承载**正文**：`system` 那几条会被并进同一段文本（落地后一律是 user 消息）；
///   - 单条正文超 [`MAX_FILE_TEXT_BYTES`] 直接报错，**不截断**（截断 = 静默丢语义）。
fn deliver_to_file(
    dir: &std::path::Path,
    from: &str,
    messages: &[crate::llm::Message],
) -> Result<(), InboxError> {
    validate(messages)?;
    let text = messages
        .iter()
        .map(|m| m.content_text())
        .collect::<Vec<_>>()
        .join("\n\n");
    if text.len() > MAX_FILE_TEXT_BYTES {
        return Err(InboxError::TooLong {
            limit: MAX_FILE_TEXT_BYTES,
        });
    }
    let ts = crate::config::now().as_millis() as u64;
    // `id` 只需要“同一次投递能对上”：`from` + 毫秒 + 纳秒尾数（跨进程也不会撞到同一条）。
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let line = serde_json::json!({
        "id": format!("{from}-{ts}-{nanos}"),
        "input_id": messages.first().and_then(|m| m.input_id.as_ref()),
        "from": from,
        "text": text,
        "ts": ts,
        "reply_to": null,
        "hops": 0,
    })
    .to_string()
        + "\n";
    let file = dir.join("inbox.jsonl");
    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(&file)
        .map_err(|e| InboxError::Io(format!("打不开 {}: {e}", file.display())))?;
    // **一次 write**：两次会让别的进程插进半条消息（`O_APPEND` 只保证单次写的原子性）。
    std::io::Write::write_all(&mut f, line.as_bytes())
        .map_err(|e| InboxError::Io(format!("写 {} 失败: {e}", file.display())))
}

/// **进程内路由表**：会话目录（绝对路径）→ 它的收件箱。
///
/// 键用**路径**而不是 session id：不同的树里都可能有 `children/agent-1`，id 会撞。
static ROUTES: std::sync::LazyLock<Mutex<std::collections::HashMap<std::path::PathBuf, Inbox>>> =
    std::sync::LazyLock::new(|| Mutex::new(std::collections::HashMap::new()));

fn routes() -> std::sync::MutexGuard<'static, std::collections::HashMap<std::path::PathBuf, Inbox>>
{
    ROUTES.lock_ok()
}

/// 登记运行中或暂存会话的进程内收件箱。
pub fn route(dir: &std::path::Path, inbox: Inbox) {
    routes().insert(normalize(dir), inbox);
}

/// 只移除当前句柄自己的路由。提升时在同一把锁内换到新目录。
pub fn unroute(dir: &std::path::Path, inbox: &Inbox, moved_to: Option<&std::path::Path>) {
    let mut table = routes();
    let key = normalize(dir);
    if table.get(&key).is_some_and(|old| old.same_as(inbox)) {
        table.remove(&key);
    }
    if let Some(target) = moved_to {
        table.insert(normalize(target), inbox.clone());
    }
}

/// 按会话目录取收件箱（`None` = 这个进程里没有这条会话，或者它已经结束）。
pub fn lookup(dir: &std::path::Path) -> Option<Inbox> {
    routes().get(&normalize(dir)).cloned()
}

/// 把 `to` 解析成“某个会话目录”。
///
/// 候选顺序（**全仓只有这一份**：`Pie::send` / 扩展动作 `send` / `task send` / 工具都走它）：
///   ① `lead` 或树根的目录名 → 树根（父会话）
///   ② `<树根>/children/<to>`（兄弟）
///   ③ 自身 `children/<to>`（我手下的）
///   ④ `<sessions_root>/<to>`（全局会话目录，给了才有）
///   ⑤ **看起来像路径才考虑**直接当路径（绝对 / 带 `/` / 以 `.` 开头）
///
/// 命中判据：**进程内有它的收件箱** 或 **目录存在**（前者让尚未 `save` 的会话也能寻址）。
///
/// ⚠ 第⑤那一条必须加“看起来像路径”这个限：否则一个普通名字（如 `target` / `src`）会
/// 恰好命中 **cwd 里同名目录**，把消息默默投到目录外（实测把消息写进了 `<repo>/target/inbox.jsonl`）。
/// 纯名字只允许通过会话目录解析。
pub fn resolve(
    me: &std::path::Path,
    to: &str,
    sessions_root: Option<&std::path::Path>,
) -> Option<std::path::PathBuf> {
    let me = normalize(me);
    let root = crate::sdk::tree_root(&me).to_path_buf();
    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    if to == "lead" || crate::config::name_of(&root) == to {
        candidates.push(root.clone());
    }
    candidates.push(root.join("children").join(to));
    if root != me {
        candidates.push(me.join("children").join(to));
    }
    if let Some(sessions) = sessions_root {
        candidates.push(sessions.join(to));
    }
    let looks_like_path = to.contains('/')
        || to.contains(std::path::MAIN_SEPARATOR)
        || to.starts_with('.')
        || std::path::Path::new(to).is_absolute();
    if looks_like_path {
        candidates.push(std::path::PathBuf::from(to));
    }
    candidates
        .into_iter()
        .find(|dir| lookup(dir).is_some() || dir.is_dir())
}

/// 一次投递落到哪儿了。
#[derive(Debug)]
pub enum Delivered {
    /// 同进程：进了内存队列（带上收件箱 id）。
    Memory(u64),
    /// 跨进程：追到了它的 `inbox.jsonl`（读端是那边的 `drain_inbox_file`）。
    File(std::path::PathBuf),
}

/// **唯一的投递入口**：先解析，再“活句柄优先，否则写文件”。
///
/// 为什么要合成一个：以前 `Pie::send` / `mail` / `task send` / 扩展动作各写一遍寻址与投递，
/// 四份实现互相偏差（比如 `mail` 不认识 `lead` 与兄弟）。现在它们全走这里，
/// 只各自保留自己**多出来的那一步**（比如 `task send` 去池子/账本里查 id）。
pub fn send(
    me: &std::path::Path,
    to: &str,
    from: &str,
    messages: &[crate::llm::Message],
    sessions_root: Option<&std::path::Path>,
) -> Result<Delivered, InboxError> {
    let Some(dir) = resolve(me, to, sessions_root) else {
        // 寻址失败时仍优先报告消息错误。正常投递只在写入时校验一次。
        validate(messages)?;
        return Err(InboxError::NotFound { to: to.to_string() });
    };
    deliver(&dir, me, from, messages)
}

/// 向**已知目录**投递（`to` 已解析好）：活句柄优先，否则写文件。
pub fn deliver(
    dir: &std::path::Path,
    me: &std::path::Path,
    from: &str,
    messages: &[crate::llm::Message],
) -> Result<Delivered, InboxError> {
    if normalize(dir) == normalize(me) {
        validate(messages)?;
        return Err(InboxError::SelfSend);
    }
    if let Some(inbox) = lookup(dir) {
        let id = inbox.push(
            Source {
                session: from.to_string(),
                name: Some(from.to_string()),
            },
            messages.to_vec(),
        )?;
        return Ok(Delivered::Memory(id));
    }
    deliver_to_file(dir, from, messages)?;
    Ok(Delivered::File(dir.to_path_buf()))
}

/// 路径归一：**纯词法**，绝不碰文件系统。
///
/// 为什么不用 `canonicalize`：① 会话目录在 `save` 之前根本不存在（那时 canonicalize 必失败 →
/// 存的是原样路径，等目录建出来再查就永远对不上）；② macOS 上 `/var` 与 `/private/var` 是
/// 同一个地方的两个名字，canonicalize 会中途改口。所以只做"相对 → 绝对"和 `.`/`..` 化简。
pub(crate) fn normalize(dir: &std::path::Path) -> std::path::PathBuf {
    let abs = if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(dir))
            .unwrap_or_else(|_| dir.to_path_buf())
    };
    let mut out = std::path::PathBuf::new();
    for part in abs.components() {
        match part {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

impl Inbox {
    pub fn new(max: usize) -> Self {
        Self {
            bus: Default::default(),
            inner: Arc::new(Inner {
                queue: Mutex::new(VecDeque::new()),
                notify: tokio::sync::Notify::new(),
                seq: AtomicU64::new(1),
                max: max.max(1),
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, VecDeque<InboxMsg>> {
        self.inner.queue.lock_ok()
    }

    /// 投递一条：返回 id（给投递方做回执）。
    ///
    /// 满了 / 空 / 过长 → **明确报错**，绝不静默丢（"以为送达了"是最坏的一种失败）。
    pub fn push(
        &self,
        from: Source,
        messages: Vec<crate::llm::Message>,
    ) -> Result<u64, InboxError> {
        validate(&messages)?;
        let id = {
            let mut queue = self.lock();
            if queue.len() >= self.inner.max {
                return Err(InboxError::Full {
                    max: self.inner.max,
                });
            }
            let id = self.inner.seq.fetch_add(1, Ordering::Relaxed);
            queue.push_back(InboxMsg {
                id,
                from,
                messages,
                at: crate::config::now(),
            });
            id
        };
        // 锁外唤醒：`notify_waiters` 只叫醒"此刻已在等"的人，正是我们要的语义
        //（没人等就什么都不做；等的人醒来会自己再查一次队列）。
        self.bus.emit(
            crate::event::Topic::InboxReceived,
            || serde_json::json!({"id":id,"source":"memory"}),
        );
        self.inner.notify.notify_waiters();
        Ok(id)
    }

    /// 回合边界一次性取走（FIFO 顺序）。
    pub fn drain(&self) -> Vec<InboxMsg> {
        let batch: Vec<_> = self.lock().drain(..).collect();
        for msg in &batch {
            self.consumed(msg)
        }
        batch
    }

    /// **常驻模式**用：等下一批投递（内存队列 + `inbox.jsonl`），最多等 `timeout`。
    ///
    /// 返回拼好的文本（多条用空行连）；超时 / 取消 → `None`。**不**推进历史
    /// （调用方把它当成新一轮的输入交给 `turn`）。
    pub async fn poll(
        &self,
        dir: &std::path::Path,
        cancel: &crate::cancel::Cancel,
        timeout: Duration,
    ) -> Option<String> {
        let started = tokio::time::Instant::now();
        loop {
            let msgs: Vec<_> = self.receive(dir).collect();
            if !msgs.is_empty() {
                return Some(
                    msgs.iter()
                        .map(|m| m.content_text())
                        .collect::<Vec<_>>()
                        .join("\n\n"),
                );
            }
            let left = timeout.saturating_sub(started.elapsed());
            if cancel.is_cancelled() || left.is_zero() {
                return None;
            }
            tokio::time::sleep(left.min(Duration::from_millis(50))).await;
        }
    }

    /// 一条投递可包含多条消息，每条消息保留投递方身份。
    pub(crate) fn receive(&self, dir: &std::path::Path) -> impl Iterator<Item = Message> + use<> {
        self.messages().chain(self.read_file(dir))
    }

    pub(crate) fn messages(&self) -> impl Iterator<Item = Message> + use<> {
        self.drain().into_iter().flat_map(|msg| {
            msg.messages.into_iter().map(move |mut m| {
                m.source = Some(msg.from.clone());
                m
            })
        })
    }

    /// 从 inbox.pos 开始，只消费完整的 JSONL 行，半行留到下一次。
    pub(crate) fn read_file(&self, dir: &std::path::Path) -> Vec<Message> {
        let mut out: Vec<Message> = Vec::new();
        if !dir.is_dir() {
            return out; // 目录还没建：跨进程那条路不适用
        }
        let inbox = dir.join("inbox.jsonl");
        // 防御：一次最多读 1 MiB，别让一个坏文件吃光内存。
        const MAX_BYTES: u64 = 1024 * 1024;
        let Ok(mut f) = std::fs::File::open(&inbox) else {
            return out; // 没人给你发过东西
        };
        let len = f.metadata().map(|m| m.len()).unwrap_or(0);
        let pos_file = dir.join("inbox.pos");
        let pos: u64 = std::fs::read_to_string(&pos_file)
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0);
        // 文件被换过（截断 / 重写）→ 从头来；否则**从 pos 直接 seek**，只读尾巴
        // （这条每步开头都跑，别每次把整个收件箱读进内存）。
        let start = if pos > len { 0 } else { pos };
        if std::io::Seek::seek(&mut f, std::io::SeekFrom::Start(start)).is_err() {
            return out;
        }
        let mut tail = Vec::new();
        use std::io::Read as _;
        if (&mut f).take(MAX_BYTES).read_to_end(&mut tail).is_err() {
            return out;
        }
        let Some(end) = tail.iter().rposition(|b| *b == b'\n') else {
            return out; // 一行完整的都没有
        };
        let complete = &tail[..=end];
        for seg in complete.split_inclusive(|b| *b == b'\n') {
            let line = seg.strip_suffix(b"\n").unwrap_or(seg);
            if line.is_empty() {
                continue;
            }
            let Ok(text) = std::str::from_utf8(line) else {
                crate::notice::warn("[inbox] 跳过一行不是 UTF-8 的投递");
                continue;
            };
            let Ok(v) = serde_json::from_str::<serde_json::Value>(text) else {
                crate::notice::warn("[inbox] 跳过一行不是 JSON 的投递");
                continue;
            };
            let Some(text) = v.get("text").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let from = v
                .get("from")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("external");
            if let Some(bus) = self.bus.get() {
                let id = bus.id("i");
                for topic in [Topic::InboxReceived, Topic::InboxConsumed] {
                    bus.emit(topic, || json!({"id":id,"source":"file","from":from}));
                }
            }
            let mut m = Message::user(text.to_string());
            m.input_id = v["input_id"].as_str().map(str::to_owned);
            m.source = Some(crate::inbox::Source {
                session: from.to_string(),
                name: None,
            });
            out.push(m);
        }
        // 消息已经进了历史（或交给调用方）才推进 pos：写失败宁可下次重复消费，也不能丢。
        let consumed = start + complete.len() as u64;
        if let Err(e) = std::fs::write(&pos_file, consumed.to_string()) {
            crate::notice::warn(format!(
                "[inbox] 记不住消费位置 {}: {e}",
                pos_file.display()
            ));
        }
        out
    }

    /// 取走一条（FIFO，**消费**）。
    ///
    /// 给"成员自己等活、拿到后当作这一轮的提问"的常驻循环用（[`Pie::recv`]）；
    /// 会话内部那条路走 [`Inbox::drain`]（一次性取空、转成历史消息）。
    pub fn take(&self) -> Option<InboxMsg> {
        let msg = self.lock().pop_front()?;
        self.consumed(&msg);
        Some(msg)
    }

    fn consumed(&self, msg: &InboxMsg) {
        self.bus.emit(
            crate::event::Topic::InboxConsumed,
            || serde_json::json!({"id":msg.id,"source":"memory","from":msg.from}),
        );
    }

    /// 是不是同一个收件箱（`send` 给自己要拒）。
    pub fn same_as(&self, other: &Inbox) -> bool {
        std::sync::Arc::ptr_eq(&self.inner, &other.inner)
    }

    pub fn len(&self) -> usize {
        self.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn capacity(&self) -> usize {
        self.inner.max
    }

    /// 等"有货"（或超时）。**只看不动**：消费仍走 [`Inbox::drain`]。
    ///
    /// 给常驻的 member 用（`while let Some(m) = inbox.wait(..) { … }`）。刻意不在这里消费：
    /// 消费必须在**持有会话锁**的那一侧发生（转成历史消息），否则会出现"取走了但没入历史"。
    pub async fn wait(&self, timeout: Duration) -> Option<InboxMsg> {
        self.wait_for(timeout, || self.lock().front().cloned())
            .await
    }

    /// 多个接收者同时醒来时，没抢到消息的继续等到自己的超时。
    pub async fn recv(&self, timeout: Duration) -> Option<InboxMsg> {
        self.wait_for(timeout, || self.take()).await
    }

    async fn wait_for(
        &self,
        timeout: Duration,
        read: impl Fn() -> Option<InboxMsg>,
    ) -> Option<InboxMsg> {
        let started = tokio::time::Instant::now();
        loop {
            // 先注册再读，确保检查空队列到开始等待之间不会丢通知。
            let notified = self.inner.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(msg) = read() {
                return Some(msg);
            }
            let left = timeout.saturating_sub(started.elapsed());
            if left.is_zero() {
                return None;
            }
            if tokio::time::timeout(left, notified).await.is_err() {
                return None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inbox() -> Inbox {
        Inbox::new(4)
    }

    /// 一个发送方（agent）。
    fn src() -> Source {
        Source {
            session: "s1".into(),
            name: Some("agent-1".into()),
        }
    }

    /// 一条 user 消息（测试里最常用的形状）。
    fn say(text: &str) -> Vec<crate::llm::Message> {
        vec![crate::llm::Message::user(text)]
    }

    /// 跨进程投递：一条消息 → `inbox.jsonl` 里**一行可解析的 JSON**（读端是 `drain_inbox_file`）。
    #[test]
    fn deliver_to_file_writes_one_parseable_line() {
        let dir = std::env::temp_dir().join(format!("pie-inbox-deliver-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        deliver_to_file(&dir, "parent", &say("补边界")).unwrap();
        // 再来一条：追加，不覆盖
        deliver_to_file(&dir, "parent", &say("别改 tests")).unwrap();

        let raw = std::fs::read_to_string(dir.join("inbox.jsonl")).unwrap();
        let lines: Vec<&str> = raw.lines().filter(|l| !l.is_empty()).collect();
        assert_eq!(lines.len(), 2, "两条投递 = 两行：{raw}");
        let v: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(v["from"], "parent");
        assert_eq!(v["text"], "补边界");
    }

    /// 跨进程投递拒绝坏输入：超长（不截断，直接报错）、非 user/system 的角色。
    #[test]
    fn deliver_to_file_rejects_bad_input() {
        let dir =
            std::env::temp_dir().join(format!("pie-inbox-deliver-bad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let big = "x".repeat(MAX_FILE_TEXT_BYTES + 1);
        let err = deliver_to_file(&dir, "p", &say(&big)).unwrap_err();
        assert!(
            matches!(err, InboxError::TooLong { .. }),
            "应当 TooLong：{err}"
        );

        let mut m = crate::llm::Message::user("hi");
        m.role = "assistant".into();
        let err = deliver_to_file(&dir, "p", &[m]).unwrap_err();
        assert!(
            matches!(err, InboxError::BadRole { .. }),
            "应当 BadRole：{err}"
        );
        assert!(!dir.join("inbox.jsonl").exists(), "失败时一行也不该写");
    }

    /// FIFO + id 单调 + `drain` 取空。
    #[test]
    fn push_is_fifo_and_drain_empties() {
        let b = inbox();
        assert!(b.is_empty());
        assert_eq!(b.push(src(), say("第一句")).unwrap(), 1);
        assert_eq!(
            b.push(
                Source {
                    session: "s1".into(),
                    name: None,
                },
                say("第二句"),
            )
            .unwrap(),
            2
        );
        assert_eq!(b.len(), 2);
        let got = b.drain();
        assert_eq!(
            got.iter().map(|m| m.text()).collect::<Vec<_>>(),
            ["第一句".to_string(), "第二句".to_string()]
        );
        assert_eq!(got[1].from.session, "s1");
        assert!(b.is_empty());
    }

    /// 满了明确报错（不静默丢）。
    #[test]
    fn full_queue_rejects_loudly() {
        let b = Inbox::new(2);
        b.push(src(), say("a")).unwrap();
        b.push(src(), say("b")).unwrap();
        assert_eq!(b.push(src(), say("c")), Err(InboxError::Full { max: 2 }));
        b.drain();
        assert!(b.push(src(), say("c")).is_ok(), "取空之后又能收");
    }

    /// 空 / 过长也明确报错。
    #[test]
    fn empty_and_too_long_are_errors() {
        let b = inbox();
        assert_eq!(b.push(src(), say("   ")), Err(InboxError::Empty));
        let long = "x".repeat(MAX_BATCH_BYTES + 1);
        assert_eq!(
            b.push(src(), say(&long)),
            Err(InboxError::TooLong {
                limit: MAX_BATCH_BYTES
            })
        );
        assert!(b.is_empty(), "报错的那些一条都不该进队列");
    }

    /// `wait` 会在有货时立刻返回、超时返回 `None`，并且**不消费**。
    #[tokio::test]
    async fn wait_wakes_on_push_without_consuming() {
        let b = inbox();
        assert!(b.wait(Duration::from_millis(10)).await.is_none());

        let b2 = b.clone();
        let producer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            b2.push(src(), say("来了")).unwrap();
        });
        let got = b.wait(Duration::from_secs(2)).await.expect("应当等到");
        assert_eq!(got.text(), "来了");
        assert_eq!(b.len(), 1, "`wait` 只看不动 —— 消费仍走 drain");
        producer.await.unwrap();
    }
    #[tokio::test]
    async fn concurrent_recv_consumes_distinct_messages() {
        let b = inbox();
        let producer = async {
            tokio::task::yield_now().await;
            b.push(src(), say("a")).unwrap();
            tokio::task::yield_now().await;
            b.push(src(), say("b")).unwrap();
        };
        let (a, c, ()) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(b.recv(Duration::MAX), b.recv(Duration::MAX), producer)
        })
        .await
        .unwrap();
        assert_ne!(a.unwrap().id, c.unwrap().id);
        assert!(b.recv(Duration::ZERO).await.is_none());
    }

    /// 寻址：`lead` → 树根；兄弟名 → `<树根>/children/<名>`；纯名字 → 全局会话目录；
    /// **纯名字绝不被当成相对路径**（曾经把消息投进 `<repo>/target/inbox.jsonl`，因为 cwd 里
    /// 恰好有个同名目录 —— 这是静默误投，必须钉住）。
    #[test]
    fn resolve_prefers_the_session_tree_and_never_guesses_paths() {
        let base = std::env::temp_dir().join(format!("pie-inbox-resolve-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let lead = base.join("chat-1");
        let kids = lead.join("children");
        let sibling = kids.join("c04");
        let mine = kids.join("c03");
        let other = base.join("sessions").join("chat-9");
        let sink = base.join("a-plain-dir");
        for p in [&sibling, &mine, &other, &sink] {
            std::fs::create_dir_all(p).unwrap();
        }
        let sessions = base.join("sessions");
        let got = |to: &str| resolve(&mine, to, Some(&sessions));

        assert_eq!(got("lead"), Some(lead.clone()), "`lead` 该指向树根");
        assert_eq!(
            got("c04"),
            Some(sibling.clone()),
            "兄弟名该指向 `<树根>/children/<名>`"
        );
        assert_eq!(got("chat-9"), Some(other.clone()), "纯名字该查全局会话目录");
        // ① 纯名字：哪儿都没有就 `None`（绝不能落到 `PathBuf::from(to)`）
        assert_eq!(got("no-such-name"), None, "纯名字不该当相对路径");
        // ② 看起来像路径：照路径用
        let as_path = sink.to_string_lossy().into_owned();
        assert_eq!(got(&as_path), Some(sink.clone()), "绝对路径该照用");

        let _ = std::fs::remove_dir_all(&base);
    }
}
