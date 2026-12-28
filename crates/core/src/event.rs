//! Topic 是扩展、本地前端和 RPC 共用的事件词表。
//! 每个事件只派发一次，扩展按注册顺序处理后，将公开字段作为 Fact 交给消费者。
//! ChunkEvent 是模型传输增量，CompactEvent 负责压缩记账。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock, Weak};

use crate::Ctx;
use crate::llm::Message;
use crate::sync::{ReadExt, WriteExt};
use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------- 传输增量（模型层内）

/// 流式增量。`done` 不在这里——最终结果由 `stream()` 直接返回。
///
/// ⚠ 变体名一律带 `Delta`：这里的每一条都是**片段**，不是成品。
/// 尤其是 `ToolCallDelta.arguments` 是「**本次收到的片段**」（要拼接），
/// `tool/requested` 在调用组装完成后发布完整参数。
#[derive(Clone, Debug)]
pub enum ChunkEvent {
    ReasoningDelta(String),
    ContentDelta(String),
    ToolCallDelta {
        index: usize,
        id: String,
        name: String,
        arguments: String,
    },
}

// ---------------------------------------------------------------- 压缩（记账，随会话落盘）

/// 一次压缩的记录（`Session.compaction_events` 的一条，随会话落盘）。
///
/// 类型由 variant 决定，落盘写成 `kind` 标签（`#[serde(tag = "kind")]`）——不再另存冗余的
/// 一次压缩的记账（level 1/2/3）：落成 [`crate::entry::Compaction`] 的 `tool` / `folded` /
/// `tokens_before` / `path` 字段，不再有独立 entry。`hash` 由路径现算（文件名里的内容寻址 hash），
/// `summary` / `ts` 已去掉（旧日志里的这些键被 serde 忽略）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum CompactEvent {
    /// 工具级（level 1）：工具输出落盘。`tool` 是触发落盘的工具名。
    Tool {
        #[serde(default)]
        tool: String,
        #[serde(alias = "raw_path")]
        path: PathBuf,
    },
    /// 轮次级（level 2）：已完成的轮次压成摘要。
    Turn {
        #[serde(alias = "raw_path")]
        path: PathBuf,
        /// 折叠了原先多少条消息（`None` = 旧会话没记）。与 `Message.compaction` 的 `folded`
        /// 同口径：回滚 / 重压时拿它跟落盘件里的条数核对。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        folded: Option<usize>,
        /// 压之前的水位（`prompt_tokens`）。对齐 pi 的 `tokensBefore`。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tokens_before: Option<usize>,
    },
    /// 会话级（level 3）：整段历史落盘成窗口块。
    Session {
        #[serde(alias = "raw_path")]
        path: PathBuf,
        /// 同 `CompactEvent::Turn` 的 `folded`（窗口块里归档了几条）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        folded: Option<usize>,
        /// 同 `CompactEvent::Turn` 的 `tokens_before`。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tokens_before: Option<usize>,
    },
}

impl CompactEvent {
    /// 工具级事件（level 1）。
    pub fn tool(tool: &str, path: &Path) -> Self {
        Self::Tool {
            tool: tool.to_string(),
            path: path.to_path_buf(),
        }
    }

    /// 轮次级事件（level 2）；`folded` = 这次折掉的原文消息条数。
    pub fn turn(path: &Path, folded: usize) -> Self {
        Self::turn_at(path, folded, None)
    }

    /// 同上，带"压之前的水位"（`prompt_tokens`）。
    pub fn turn_at(path: &Path, folded: usize, tokens_before: Option<usize>) -> Self {
        Self::Turn {
            path: path.to_path_buf(),
            folded: Some(folded),
            tokens_before,
        }
    }

    /// 压之前的水位（`prompt_tokens`）；工具级没有这个概念。
    pub fn tokens_before(&self) -> Option<usize> {
        match self {
            Self::Turn { tokens_before, .. } | Self::Session { tokens_before, .. } => {
                *tokens_before
            }
            Self::Tool { .. } => None,
        }
    }

    /// 会话级事件（level 3）。
    pub fn session(path: &Path, folded: usize) -> Self {
        Self::session_at(path, folded, None)
    }

    /// 同上，带"压之前的水位"。
    pub fn session_at(path: &Path, folded: usize, tokens_before: Option<usize>) -> Self {
        Self::Session {
            path: path.to_path_buf(),
            folded: Some(folded),
            tokens_before,
        }
    }

    /// 这次压缩折掉了多少条原始消息（`None` = 旧会话没记）。
    pub fn folded(&self) -> Option<usize> {
        match self {
            Self::Tool { .. } => None,
            Self::Turn { folded, .. } | Self::Session { folded, .. } => *folded,
        }
    }

    /// 压缩级别（1 工具级 / 2 轮次级 / 3 会话级，与 `Message.compaction` 的变体同口径）。
    pub fn level(&self) -> u8 {
        match self {
            Self::Tool { .. } => 1,
            Self::Turn { .. } => 2,
            Self::Session { .. } => 3,
        }
    }

    /// 落盘原文的路径。
    pub fn raw_path(&self) -> &Path {
        match self {
            Self::Tool { path, .. } | Self::Turn { path, .. } | Self::Session { path, .. } => path,
        }
    }

    /// 落盘件的 hash 段（文件名里的内容寻址 hash，现算）。
    pub fn hash(&self) -> String {
        crate::config::hash_of(self.raw_path())
    }
}

/// 同步派发。执行回调之前先释放监听器锁，订阅者可在回调中退订。
/// 回调不要重新获取当前会话的锁。异步消费者可以把 Fact 发到自己的 channel。
#[derive(Clone, Default)]
pub struct EventBus {
    inner: Arc<BusInner>,
}

/// Mutable only during extension dispatch. Only declared changes are committed.
/// Request-local messages are never published in a Fact or appended to session history.
#[derive(Debug, Clone)]
pub struct Event {
    pub topic: Topic,
    pub data: serde_json::Value,
    pub messages: Vec<Message>,
    /// step/started only. Send messages instead of the session history (including system).
    pub replace_history: bool,
}

impl Event {
    pub fn name(&self) -> &'static str {
        self.topic.name()
    }
    pub fn to_value(&self) -> serde_json::Value {
        let mut data = self.data.clone();
        data["type"] = self.name().into();
        if self.topic == Topic::StepStarted {
            data["messages"] = serde_json::json!(self.messages);
            data["replace_history"] = self.replace_history.into();
        }
        data
    }
    pub fn apply(&mut self, mut data: serde_json::Value) -> Result<(), String> {
        if self.topic == Topic::StepStarted {
            if let Some(messages) = data.get_mut("messages") {
                self.messages =
                    serde_json::from_value(messages.take()).map_err(|e| e.to_string())?;
            }
            if let Some(replace) = data.get("replace_history") {
                self.replace_history =
                    replace.as_bool().ok_or("replace_history must be boolean")?;
            }
        }
        self.data = data;
        Ok(())
    }
}

type Handler = dyn Fn(&mut Event, &Ctx) -> Result<(), String> + Send + Sync;
type Sink = dyn Fn(&Fact) + Send + Sync;
#[derive(Clone)]
enum Callback {
    Extension(Arc<Handler>),
    Final(Arc<Sink>),
}

#[derive(Default)]
struct BusInner {
    listeners: RwLock<Vec<(u64, String, Callback)>>,
    next_id: AtomicU64,
    ctx: RwLock<Option<Arc<Ctx>>>,
}

impl std::fmt::Debug for EventBus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EventBus")
            .field("listeners", &self.listener_count())
            .finish()
    }
}

/// 一次订阅的凭据：**drop 掉即退订**。
///
/// `owns = false` 的是[`Subscription::keep_alive`] 造出来的“非拥有句柄”：drop 它不退订
/// （真正拥有者活在别处，比如 `Pie::on` 把 owning 那份存在内部）。
pub struct Subscription {
    bus: Weak<BusInner>,
    id: u64,
    owns: bool,
}

impl std::fmt::Debug for Subscription {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Subscription")
            .field("id", &self.id)
            .field("owns", &self.owns)
            .finish()
    }
}

impl Subscription {
    /// 再要一个**不会在 drop 时退订**的句柄（用于“调用方可能把凭据丢了”的场景）。
    ///
    /// 真实的解绑靠 owning 那份 drop，或显式 [`Subscription::close`]。
    pub fn keep_alive(&self) -> Self {
        Self {
            bus: self.bus.clone(),
            id: self.id,
            owns: false,
        }
    }

    /// 显式退订（与 owning 句柄 drop 等价；可重复调用）。
    pub fn close(&self) {
        let Some(bus) = self.bus.upgrade() else {
            return;
        };
        // 监听者可能持有同一总线的其他订阅，在锁外析构，避免递归获取写锁。
        let removed = {
            let mut listeners = bus.listeners.write_ok();
            listeners
                .iter()
                .position(|(id, _, _)| *id == self.id)
                .map(|i| listeners.remove(i))
        };
        drop(removed);
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        if !self.owns {
            return; // 非拥有句柄：退订由 owning 那份负责
        }
        self.close();
    }
}

impl EventBus {
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn set_ctx(&self, ctx: Ctx) {
        let old = self.inner.ctx.write_ok().replace(Arc::new(ctx));
        drop(old);
    }

    fn register(&self, name: &str, cb: Callback) -> Subscription {
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        self.inner.listeners.write_ok().push((id, name.into(), cb));
        Subscription {
            bus: Arc::downgrade(&self.inner),
            id,
            owns: true,
        }
    }

    /// Extension callbacks run in registration order without holding a bus lock.
    pub fn on(
        &self,
        name: &str,
        f: impl Fn(&mut Event, &Ctx) -> Result<(), String> + Send + Sync + 'static,
    ) -> Result<Subscription, String> {
        if !Topic::valid(name) {
            return Err(format!("未知事件 {name}"));
        }
        Ok(self.register(name, Callback::Extension(Arc::new(f))))
    }

    /// Transport boundary. Receives only finalized public fields.
    #[doc(hidden)]
    pub fn sink(
        &self,
        name: &str,
        f: impl Fn(&Fact) + Send + Sync + 'static,
    ) -> Result<Subscription, String> {
        if !Topic::public().any(|topic| topic.matches(name)) {
            return Err(format!("未知事件 {name}"));
        }
        Ok(self.register(name, Callback::Final(Arc::new(f))))
    }

    pub fn listener_count(&self) -> usize {
        self.inner.listeners.read_ok().len()
    }
}

// 域事件词表供扩展、绑定和 RPC 共用。
macro_rules! topics {
    ($($variant:ident => $name:literal),+ $(,)?) => {
        #[derive(Clone,Copy,Debug,PartialEq,Eq,Serialize)]
        pub enum Topic { $(#[serde(rename=$name)] $variant),+ }
        impl Topic {
            pub const ALL: &'static [Self] = &[$(Self::$variant),+];
            pub fn name(self) -> &'static str { match self { $(Self::$variant => $name),+ } }
        }
    }
}
topics! {
    Opened => "session/opened", Closed => "session/closed", Renamed => "session/renamed",
    Pinned => "session/pinned", Unpinned => "session/unpinned",
    Deleted => "session/deleted",
    Forked => "session/forked", Saved => "session/saved",
    TurnStarted => "turn/started", TurnCompleted => "turn/completed",
    StepStarted => "step/started", StepCompleted => "step/completed",
    MessageStarted => "message/started", MessageDelta => "message/delta", MessageCompleted => "message/completed",
    ReasoningStarted => "reasoning/started", ReasoningDelta => "reasoning/delta", ReasoningCompleted => "reasoning/completed",
    ToolRequested => "tool/requested", ToolStarted => "tool/started", ToolDelta => "tool/delta", ToolCompleted => "tool/completed",
    ModelChanged => "model/changed", ThinkingChanged => "thinking/changed", CwdChanged => "cwd/changed",
    Compacted => "context/compacted", Cleared => "context/cleared", HistoryChanged => "history/changed",
    UsageUpdated => "usage/updated",
    RetryScheduled => "retry/scheduled", RetryStarted => "retry/started", RetryCompleted => "retry/completed",
    TaskQueued => "task/queued", TaskStarted => "task/started", TaskChanged => "task/changed", TaskCompleted => "task/completed",
    InputSubmitted => "input/submitted",
    InputQueued => "input/queued", InputRemoved => "input/removed", InputConsumed => "input/consumed",
    InboxReceived => "inbox/received", InboxConsumed => "inbox/consumed",
}
impl Topic {
    pub fn matches(self, filter: &str) -> bool {
        filter == "*"
            || filter == self.name()
            || filter
                .strip_suffix("/*")
                .is_some_and(|d| self.name().split_once('/').unwrap().0 == d)
    }
    /// Input may still be edited or rejected and is never broadcast.
    pub fn public() -> impl Iterator<Item = Self> {
        Self::ALL
            .iter()
            .copied()
            .filter(|t| *t != Self::InputSubmitted)
    }
    pub fn valid(filter: &str) -> bool {
        Self::ALL.iter().any(|t| t.matches(filter))
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Fact {
    #[serde(rename = "type")]
    pub topic: Topic,
    #[serde(flatten)]
    pub data: serde_json::Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnStatus {
    Completed,
    Cancelled,
    Failed,
    MaxStepsReached,
}

#[derive(Default, Clone, Debug)]
pub(crate) struct WeakBus(Weak<BusInner>);
impl WeakBus {
    pub(crate) fn get(&self) -> Option<EventBus> {
        self.0.upgrade().map(|inner| EventBus { inner })
    }
    pub(crate) fn emit(&self, topic: Topic, data: impl FnOnce() -> serde_json::Value) {
        if let Some(bus) = self.get() {
            bus.emit(topic, data)
        }
    }
}

impl EventBus {
    // 前端只报告它实际负责的生命周期，原始事件发送接口留在核心内部。
    #[doc(hidden)]
    pub fn session_opened(&self, mode: &str) {
        self.emit(Topic::Opened, || serde_json::json!({"mode": mode}));
    }

    #[doc(hidden)]
    pub fn session_forked(&self, child_id: &str) {
        self.emit(Topic::Forked, || serde_json::json!({"child_id": child_id}));
    }

    #[doc(hidden)]
    pub fn manual_bash_started(&self, cmd: &str) -> String {
        let id = self.id("c");
        for topic in [Topic::ToolRequested, Topic::ToolStarted] {
            self.emit(topic, || {
                serde_json::json!({
                    "origin": "manual", "call_id": id, "name": "bash", "arguments": {"cmd": cmd}
                })
            });
        }
        id
    }

    #[doc(hidden)]
    pub fn manual_bash_completed(&self, id: &str, body: &str, outcome: &str) {
        self.emit(Topic::ToolCompleted, || {
            serde_json::json!({
                "origin": "manual", "call_id": id, "name": "bash", "text": body, "status": outcome
            })
        });
    }

    pub(crate) fn weak(&self) -> WeakBus {
        WeakBus(Arc::downgrade(&self.inner))
    }
    pub(crate) fn id(&self, prefix: &str) -> String {
        static SERIAL: AtomicU64 = AtomicU64::new(1);
        format!("{prefix}{}", SERIAL.fetch_add(1, Ordering::Relaxed))
    }

    pub(crate) fn interested(&self, topic: Topic) -> bool {
        self.inner
            .listeners
            .read_ok()
            .iter()
            .any(|(_, name, _)| topic.matches(name))
    }

    pub(crate) fn emit(&self, topic: Topic, data: impl FnOnce() -> serde_json::Value) {
        if self.interested(topic) {
            let _ = self.dispatch(topic, data(), false);
        }
    }

    /// Collect edits locally, then publish once. Input and step context are private.
    pub(crate) fn dispatch(
        &self,
        topic: Topic,
        data: serde_json::Value,
        editable: bool,
    ) -> Result<Event, String> {
        use Topic::*;
        let targets: Vec<_> = self
            .inner
            .listeners
            .read_ok()
            .iter()
            .filter(|(_, name, _)| topic.matches(name))
            .map(|(_, _, f)| f.clone())
            .collect();
        let mut ev = Event {
            topic,
            data,
            messages: vec![],
            replace_history: false,
        };
        let mut errors = vec![];
        let mut ctx = None;
        if targets.is_empty() {
            return Ok(ev);
        }
        let publish =
            topic != InputSubmitted && targets.iter().any(|cb| matches!(cb, Callback::Final(_)));
        let original = (publish && topic == ToolRequested).then(|| ev.data.clone());
        // Expose objects to all languages. Restore the exact original bytes if unchanged.
        let parsed = if topic == ToolRequested
            && targets
                .iter()
                .any(|cb| matches!(cb, Callback::Extension(_)))
        {
            ev.data["arguments"]
                .as_str()
                .and_then(|v| serde_json::from_str::<serde_json::Value>(v).ok())
                .filter(|v| v.is_object())
        } else {
            None
        };
        let raw = parsed
            .as_ref()
            .map(|args| std::mem::replace(&mut ev.data["arguments"], args.clone()));
        for cb in &targets {
            let Callback::Extension(f) = cb else { continue };
            let ctx =
                ctx.get_or_insert_with(|| self.inner.ctx.read_ok().clone().unwrap_or_default());
            let mut next = ev.clone();
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&mut next, ctx))) {
                Ok(Ok(())) if editable => match topic {
                    InputSubmitted => {
                        if next.data["input"].is_string() {
                            ev.data["input"] = next.data["input"].take();
                        }
                    }
                    ToolRequested => {
                        if next.data["name"].as_str().is_some_and(|s| !s.is_empty()) {
                            ev.data["name"] = next.data["name"].take();
                        }
                        if let Some(args) = next.data.get_mut("arguments") {
                            ev.data["arguments"] = args.take();
                        }
                    }
                    ToolCompleted => {
                        if next.data["text"].is_string() {
                            ev.data["text"] = next.data["text"].take();
                        }
                    }
                    StepStarted => {
                        ev.messages = next.messages;
                        ev.replace_history = next.replace_history;
                    }
                    _ => (),
                },
                Ok(Err(reason))
                    if editable
                        && matches!(topic, InputSubmitted | ToolRequested | StepStarted) =>
                {
                    errors.push(reason)
                }
                Ok(Err(reason)) => crate::notice::warn(format!("{}: {reason}", topic.name())),
                Err(_) => crate::notice::warn(format!("{} 回调 panic，已撤销改动", topic.name())),
                _ => (),
            }
        }
        if topic == ToolRequested && editable {
            let args = &mut ev.data["arguments"];
            if let (Some(original), Some(raw)) = (parsed, raw)
                && *args == original
            {
                *args = raw;
            } else if !args.is_string() {
                *args = args.to_string().into();
            }
        }
        if publish {
            let fact = Fact {
                topic,
                data: original.unwrap_or_else(|| ev.data.clone()),
            };
            for cb in targets {
                if let Callback::Final(f) = cb
                    && std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&fact))).is_err()
                {
                    crate::notice::warn(format!("{} 通知失败", topic.name()));
                }
            }
        }
        if errors.is_empty() {
            Ok(ev)
        } else {
            Err(errors.join("；"))
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::{Arc, Mutex};

    #[test]
    fn panicking_listener_cannot_leave_a_partial_rewrite() {
        let bus = EventBus::new();
        let _bad = bus
            .on("*", |event, _| {
                event.data["name"] = "changed".into();
                panic!("broken listener")
            })
            .unwrap();
        let _other = bus
            .on("tool/*", |e, _| {
                Err(e.data["name"].as_str().unwrap().to_owned())
            })
            .unwrap();
        assert_eq!(
            bus.dispatch(Topic::ToolRequested, json!({"name":"bash"}), true)
                .unwrap_err(),
            "bash"
        );
    }

    #[test]
    fn listener_can_own_another_subscription() {
        let bus = EventBus::new();
        let child = bus.on("*", |_, _| Ok(())).unwrap();
        let outer = bus
            .on("*", move |_, _| {
                let _ = &child;
                Ok(())
            })
            .unwrap();
        outer.close();
        assert_eq!(bus.listener_count(), 0);
    }

    #[test]
    fn bus_fans_out_and_drops_the_subscription() {
        let bus = EventBus::new();
        let (tx, rx) = std::sync::mpsc::channel();
        let mut subs = Vec::new();
        for tag in ["a", "b"] {
            let tx = tx.clone();
            subs.push(
                bus.sink("turn/*", move |e| tx.send((tag, e.topic)).unwrap())
                    .unwrap(),
            );
        }
        bus.emit(Topic::TurnStarted, || json!({}));
        drop(subs.pop());
        bus.emit(Topic::TurnCompleted, || json!({}));
        assert_eq!(
            rx.try_iter().collect::<Vec<_>>(),
            [
                ("a", Topic::TurnStarted),
                ("b", Topic::TurnStarted),
                ("a", Topic::TurnCompleted)
            ]
        );
    }

    #[test]
    fn names_are_validated_and_raw_requests_preserved() {
        let bus = EventBus::new();
        assert!(bus.on("tool_call", |_, _| Ok(())).is_err());
        assert!(bus.sink("content_delta", |_| {}).is_err());
        assert!(bus.sink("input/submitted", |_| {}).is_err());
        assert!(Topic::valid("input/submitted"));
        assert!(!Topic::public().any(|t| t == Topic::InputSubmitted));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        let _sink = bus
            .sink("*", move |f| sink.lock().unwrap().push(f.clone()))
            .unwrap();
        let _edit = bus
            .on("tool/*", |e, _| {
                e.data = json!({"name":"read","arguments":{"path":"x"},"call_id":"forged"});
                Ok(())
            })
            .unwrap();
        let raw = json!({"name":"bash","call_id":"original","arguments":"{}"});
        let event = bus
            .dispatch(Topic::ToolRequested, raw.clone(), true)
            .unwrap();
        assert_eq!(event.data["name"], "read");
        assert_eq!(event.data["call_id"], "original");
        assert_eq!(event.data["arguments"], r#"{"path":"x"}"#);
        assert_eq!(seen.lock().unwrap()[0].data, raw);
    }

    #[test]
    fn only_extensions_see_temporary_messages() {
        let bus = EventBus::new();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        let _sink = bus
            .sink("*", move |f| sink.lock().unwrap().push(f.clone()))
            .unwrap();
        let _edit = bus
            .on("*", |e, _| {
                e.replace_history = true;
                e.messages.push(Message::user("temporary"));
                e.data["step"] = 99.into();
                Ok(())
            })
            .unwrap();
        let step = bus
            .dispatch(Topic::StepStarted, json!({"step":1}), true)
            .unwrap();
        assert!(step.replace_history);
        assert_eq!(step.messages.len(), 1);
        bus.dispatch(Topic::InputSubmitted, json!({"input":"private"}), true)
            .unwrap();
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].data, json!({"step":1}));
    }

    #[test]
    fn subscribing_from_inside_a_listener_does_not_deadlock() {
        let bus = EventBus::new();
        let inside = bus.weak();
        let kept = Arc::new(Mutex::new(Vec::new()));
        let _outer = bus
            .on("*", move |_, _| {
                kept.lock()
                    .unwrap()
                    .push(inside.get().unwrap().on("*", |_, _| Ok(()))?);
                Ok(())
            })
            .unwrap();
        bus.emit(Topic::Cleared, || json!({"count":0}));
        assert_eq!(bus.listener_count(), 2);
    }

    #[test]
    fn subscription_filters_by_name_and_keep_alive_does_not_own() {
        let bus = EventBus::new();
        let (tx, rx) = std::sync::mpsc::channel();
        let owning = bus
            .sink("message/delta", move |e| tx.send(e.topic).unwrap())
            .unwrap();
        drop(owning.keep_alive());
        bus.emit(Topic::ReasoningDelta, || json!({}));
        bus.emit(Topic::MessageDelta, || json!({}));
        owning.keep_alive().close();
        bus.emit(Topic::MessageDelta, || json!({}));
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [Topic::MessageDelta]);
    }

    #[test]
    fn topic_names_match_the_wire() {
        let mut seen = std::collections::HashSet::new();
        for &topic in Topic::ALL {
            assert!(seen.insert(topic.name()));
            assert!(topic.name().contains('/'));
            assert_eq!(json!(topic), topic.name());
            let wire = json!(Fact {
                topic,
                data: json!({"seq":1})
            });
            assert_eq!(wire, json!({"type":topic.name(),"seq":1}));
        }
    }
}
