//! 会话的**收件箱**：别的 agent / 人 / 外部客户端给这个会话递的话。
//!
//! 为什么单独一个类型（而不是 `Session` 上的一个 `Vec`）：
//!
//! - **投递发生在锁外**。会话跑回合时被 `&mut` 借走，同进程的父 agent、将来的跨进程
//!   listener 都拿不到它 —— 所以队列要住在 `Arc` 里，`push` 不需要 `&mut Session`；
//! - **要能唤醒**：常驻的 member 得能"等有货"（[`Inbox::wait`]），那需要一个 `Notify`；
//! - **和 [`crate::action::Actions`] 对称**：那是"宿主改实例"的投递通道，这是"给模型递话"
//!   的投递通道，两者都是"锁外排队、回合边界取走"。
//!
//! 时序（与 Esc 明确分开）：
//!
//! | 通道 | 何时生效 | 用途 |
//! | --- | --- | --- |
//! | [`crate::cancel::Cancel`] | **立即** | 停止 / Esc |
//! | `Inbox` | **回合边界**（[`Session::drain_inbox`](crate::session::Session::drain_inbox)） | 递话 / steer / 追加任务 |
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
pub fn validate(messages: &[crate::llm::Message]) -> Result<(), InboxError> {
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
/// 读端是 `Session::drain_inbox_file`（每步开头），格式与 `mail` 工具完全一致
/// （`{"from","text"}`）—— 两个投递方共用同一个读端，少一套格式就少一处会漂的地方。
///
/// 与内存收件箱的差别（都写在这里，别指望读端再补）：
///   - 只承载**正文**：`system` 那几条会被并进同一段文本（落地后一律是 user 消息）；
///   - 单条正文超 [`MAX_FILE_TEXT_BYTES`] 直接报错，**不截断**（截断 = 静默丢语义）。
pub fn deliver_to_file(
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
    ROUTES.lock().unwrap_or_else(|e| e.into_inner())
}

/// 登记一条会话（`Session::at` 调；进程内可见）。
pub fn route(dir: &std::path::Path, inbox: Inbox) {
    routes().insert(normalize(dir), inbox);
}

/// 注销（`Session::drop` 调）。
pub fn unroute(dir: &std::path::Path) {
    routes().remove(&normalize(dir));
}

/// 按会话目录取收件箱（`None` = 这个进程里没有这条会话，或者它已经结束）。
pub fn lookup(dir: &std::path::Path) -> Option<Inbox> {
    routes().get(&normalize(dir)).cloned()
}

/// 把 `to` 解析成"这个进程里活着的某个会话目录"（**给插件动作通道用**：它只有当前会话目录，
/// 没有 `Pie` 的配置与路线解析）。
///
/// 顺序与 `Pie::send` 一致：`<树根>/children/<to>` → 自身 `children/<to>` → 树根（目录名或
/// `lead`）→ 直接当路径。找不到 → `None`。
pub fn resolve_peer(me: &std::path::Path, to: &str) -> Option<std::path::PathBuf> {
    let me = normalize(me);
    let root = crate::pie::tree_root(&me).to_path_buf();
    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    if to == "lead" || crate::config::name_of(&root) == to {
        candidates.push(root.clone());
    }
    candidates.push(root.join("children").join(to));
    if root != me {
        candidates.push(me.join("children").join(to));
    }
    candidates.push(std::path::PathBuf::from(to));
    candidates.into_iter().find(|dir| lookup(dir).is_some())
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
            inner: Arc::new(Inner {
                queue: Mutex::new(VecDeque::new()),
                notify: tokio::sync::Notify::new(),
                seq: AtomicU64::new(1),
                max: max.max(1),
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, VecDeque<InboxMsg>> {
        self.inner.queue.lock().unwrap_or_else(|e| e.into_inner())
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
        self.inner.notify.notify_waiters();
        Ok(id)
    }

    /// 回合边界一次性取走（FIFO 顺序）。
    pub fn drain(&self) -> Vec<InboxMsg> {
        let mut queue = self.lock();
        queue.drain(..).collect()
    }

    /// 取走一条（FIFO，**消费**）。
    ///
    /// 给"成员自己等活、拿到后当作这一轮的提问"的常驻循环用（[`Pie::recv`]）；
    /// 会话内部那条路走 [`Inbox::drain`]（一次性取空、转成历史消息）。
    pub fn take(&self) -> Option<InboxMsg> {
        self.lock().pop_front()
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
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if let Some(first) = self.lock().front() {
                return Some(first.clone());
            }
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                return None;
            }
            // 先注册再查一次：`notify_waiters` 不会留permits，所以"注册后复查"是必须的
            let notified = self.inner.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !self.is_empty() {
                continue;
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
}
