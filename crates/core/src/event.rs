//! Topic 是扩展、本地前端和 RPC 共用的事件词表。
//! 每个事件只派发一次，扩展按注册顺序处理后，将公开字段作为 Fact 交给消费者。
//! ChunkEvent 是模型传输增量。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock, Weak};

use crate::Ctx;
use crate::sync::LockExt;
use futures_util::FutureExt;
use tokio::sync::mpsc;
type AsyncListener = dyn for<'a> Fn(&'a mut Event, Ctx) -> futures_util::future::BoxFuture<'a, Result<(), String>>
    + Send
    + Sync;
#[derive(Clone)]
pub(crate) struct ListenerDef {
    owner: String,
    topic: String,
    run: Arc<AsyncListener>,
}
impl std::fmt::Debug for ListenerDef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("listener")
            .field(&self.owner)
            .field(&self.topic)
            .finish()
    }
}
impl crate::Registry {
    pub fn on<F>(&mut self, topic: &str, run: F) -> Result<(), String>
    where
        F: for<'a> Fn(
                &'a mut Event,
                Ctx,
            ) -> futures_util::future::BoxFuture<'a, Result<(), String>>
            + Send
            + Sync
            + 'static,
    {
        let owner = self
            .namespace()
            .ok_or("监听器需要具名 Registry")?
            .to_string();
        if !crate::tools::valid_tool_name(&owner) || crate::op::reserved(&owner) {
            return Err(format!("非法扩展名: {owner}"));
        }
        if !Topic::valid(topic)
            && !topic.split_once('/').is_some_and(|(domain, name)| {
                !crate::op::reserved(domain)
                    && crate::tools::valid_tool_name(domain)
                    && (name == "*" || crate::tools::valid_tool_name(name))
            })
        {
            return Err(format!("未知事件 {topic}"));
        }
        self.listeners.push(ListenerDef {
            owner,
            topic: topic.into(),
            run: Arc::new(run),
        });
        Ok(())
    }
}
impl ListenerDef {
    async fn invoke(
        &self,
        ev: &mut Event,
        mut ctx: Ctx,
    ) -> Result<Result<(), String>, Box<dyn std::any::Any + Send>> {
        ctx.state.owner.clone_from(&self.owner);
        ctx.call.name.clone_from(&self.owner);
        ctx.call.origin = "extension";
        std::panic::AssertUnwindSafe(async { (self.run)(ev, ctx).await })
            .catch_unwind()
            .await
    }
}
type Notice = (ListenerDef, Event, Arc<Ctx>);
impl EventBus {
    pub(crate) fn bind(&self, registry: &crate::Registry) -> Vec<Subscription> {
        registry
            .listeners
            .iter()
            .map(|l| self.register(&l.topic, Callback::Async(l.clone())))
            .collect()
    }
    /// A synchronous host may emit the first (or last) event outside Tokio.
    pub fn runtime(&self, handle: &tokio::runtime::Handle) {
        self.inner.runtime.get_or_init(|| handle.clone());
    }

    fn enqueue(&self, listener: ListenerDef, ev: Event, ctx: Arc<Ctx>) -> Result<(), String> {
        let mut queue = self.inner.queue.lock_ok();
        if queue.as_ref().is_none_or(|tx| tx.is_closed()) {
            let (tx, mut rx) = mpsc::channel::<Notice>(256);
            let runtime = self
                .inner
                .runtime
                .get()
                .cloned()
                .or_else(|| tokio::runtime::Handle::try_current().ok())
                .ok_or("异步通知需要运行时")?;
            runtime.spawn(async move {
                while let Some((listener, mut event, ctx)) = rx.recv().await {
                    let closing = event.topic == Topic::Closed;
                    let run = tokio::time::timeout(
                        std::time::Duration::from_secs(30),
                        listener.invoke(&mut event, (*ctx).clone()),
                    );
                    // On session shutdown, cancel slow callbacks and skip the backlog.
                    // Only the close notification may still run.
                    let outcome = if !closing && let Some(closed) = &ctx.closed {
                        tokio::select! {
                            biased;
                            _ = closed.cancelled() => continue,
                            result = run => result,
                        }
                    } else {
                        run.await
                    };
                    match outcome {
                        Ok(Ok(Ok(()))) => (),
                        Ok(Ok(Err(reason))) => crate::notice::warn(format!(
                            "{} {}: {reason}",
                            listener.owner,
                            event.name()
                        )),
                        _ => crate::notice::warn(format!(
                            "{} {} 通知超时或异常",
                            listener.owner,
                            event.name()
                        )),
                    }
                }
            });
            *queue = Some(tx);
        }
        queue
            .as_ref()
            .unwrap()
            .try_send((listener, ev, ctx))
            .map_err(|_| "异步通知队列已满".into())
    }
}
impl Ctx {
    pub fn emit(&self, name: &str, data: Value) -> Result<(), String> {
        if self
            .closed
            .as_ref()
            .is_some_and(|closed| closed.is_cancelled())
        {
            return Err("会话已关闭".into());
        }
        let (domain, key) = name.split_once('/').ok_or("事件需要命名空间")?;
        if domain != self.owner()
            || crate::op::reserved(domain)
            || !crate::tools::valid_tool_name(key)
            || !data.is_object()
        {
            return Err(format!("无权发布或事件格式无效: {name}"));
        }
        let bus = self.ui.bus.get().ok_or("会话已关闭")?;
        let targets: Vec<_> = bus
            .inner
            .listeners
            .read_ok()
            .iter()
            .filter_map(|(_, filter, cb)| match cb {
                Callback::Async(l)
                    if filter == name
                        || filter == "*"
                        || filter.strip_suffix("/*") == Some(domain) =>
                {
                    Some(l.clone())
                }
                _ => None,
            })
            .collect();
        let ctx = bus.inner.ctx.read_ok().clone().ok_or("会话已关闭")?;
        for l in targets {
            bus.enqueue(
                l,
                Event {
                    topic: Topic::Custom,
                    custom: Some(name.into()),
                    data: data.clone(),
                    messages: vec![],
                    replace_history: false,
                },
                ctx.clone(),
            )?;
        }
        Ok(())
    }
}
use crate::llm::Message;
use crate::sync::{ReadExt, WriteExt};
use serde::Serialize;
use serde_json::{Value, json};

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

/// 可编辑事件按序等待，异步通知进入会话队列。执行回调之前先释放监听器锁，订阅者可在回调中退订。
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
    custom: Option<String>,
    pub data: serde_json::Value,
    pub messages: Vec<Message>,
    /// step/started only. Send messages instead of the session history (including system).
    pub replace_history: bool,
}

impl Event {
    fn validate_step(&self) -> Result<(), String> {
        if self.replace_history {
            if self.messages.is_empty()
                || self.messages.iter().any(|m| {
                    !matches!(m.role.as_str(), "system" | "user" | "assistant" | "tool")
                        || (m.content.is_none() && m.tool_calls.is_none())
                })
            {
                return Err("step/started 替换输入需要有效的消息列表".into());
            }
        } else if self.messages.iter().any(|m| {
            m.role != "user"
                || m.tool_calls.is_some()
                || m.tool_call_id.is_some()
                || m.content.is_none()
        }) {
            return Err("step/started 仅可追加临时 user 消息".into());
        }
        Ok(())
    }
    pub fn name(&self) -> &str {
        self.custom.as_deref().unwrap_or(self.topic.name())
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
    Async(ListenerDef),
    Final(Arc<Sink>),
}

#[derive(Default)]
struct BusInner {
    listeners: RwLock<Vec<(u64, String, Callback)>>,
    next_id: AtomicU64,
    queue: std::sync::Mutex<Option<mpsc::Sender<Notice>>>,
    runtime: std::sync::OnceLock<tokio::runtime::Handle>,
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

    pub(crate) fn close(&self, id: String) {
        // Discard the old sender first so even a full queue can deliver session/closed.
        self.inner.queue.lock_ok().take();
        self.emit(Topic::Closed, || serde_json::json!({"session_id":id}));
        self.inner.queue.lock_ok().take();
        let ctx = self.inner.ctx.write_ok().take();
        drop(ctx);
    }

    #[cfg(feature = "wasm")]
    pub fn on_key(&self, input: &crate::wasm::KeyInput) -> bool {
        let ctx = self.inner.ctx.read_ok().clone();
        ctx.is_some_and(|ctx| crate::wasm::on_key(&ctx, input))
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
        pub enum Topic { Custom, $(#[serde(rename=$name)] $variant),+ }
        impl Topic {
            pub const ALL: &'static [Self] = &[$(Self::$variant),+];
            pub fn name(self) -> &'static str { match self { Self::Custom=>"extension/notification", $(Self::$variant => $name),+ } }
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
    pub(crate) fn message(&self, message: &Message, draft: Option<(String, usize)>) {
        if message.visible() {
            self.emit(Topic::MessageCompleted, || {
                let (message_id, attempt) = draft.unwrap_or_else(|| (self.id("m"), 1));
                json!({
                    "message_id":message_id, "attempt":attempt, "entry_id":message.id,
                    "status":"completed", "message":crate::session::visible_message(message)
                })
            });
        }
        if let Some(id) = &message.input_id
            && message.follow_up.is_some()
        {
            self.emit(
                Topic::InputConsumed,
                || json!({"input_id":id,"mode":message.follow_up}),
            );
        }
    }

    pub(crate) async fn input(
        &self,
        input: &mut String,
        mode: Option<crate::config::FollowUpMode>,
    ) -> Result<(), String> {
        let mut ev = self
            .dispatch(
                Topic::InputSubmitted,
                json!({"input":input,"mode":mode}),
                true,
            )
            .await?;
        if let Value::String(text) = ev.data["input"].take() {
            *input = text;
        }
        Ok(())
    }

    pub(crate) async fn step(&self, id: &str, step: usize) -> Result<Event, String> {
        let input = self
            .dispatch(Topic::StepStarted, json!({"turn_id":id,"step":step}), true)
            .await?;
        Ok(input)
    }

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
            // Read-only dispatch only enqueues async listeners. It must never suspend.
            self.dispatch(topic, data(), false)
                .now_or_never()
                .expect("notification blocked")
                .ok();
        }
    }

    /// Collect edits locally, then publish once. Input and step context are private.
    pub(crate) async fn dispatch(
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
            custom: None,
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
                .any(|cb| matches!(cb, Callback::Extension(_) | Callback::Async(_)))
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
            if matches!(cb, Callback::Final(_)) {
                continue;
            }
            let ctx =
                ctx.get_or_insert_with(|| self.inner.ctx.read_ok().clone().unwrap_or_default());
            let mut next = ev.clone();
            let outcome = match cb {
                Callback::Extension(f) => {
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&mut next, ctx)))
                }
                Callback::Async(l) if editable => l.invoke(&mut next, (**ctx).clone()).await,
                Callback::Async(l) => {
                    if let Err(e) = self.enqueue(l.clone(), next, ctx.clone()) {
                        crate::notice::warn(e);
                    }
                    continue;
                }
                Callback::Final(_) => unreachable!(),
            };
            match outcome {
                Ok(Ok(())) if editable => match topic {
                    InputSubmitted => {
                        if next.data["input"].is_string() {
                            ev.data["input"] = next.data["input"].take();
                        }
                    }
                    ToolRequested => {
                        if !next.data["name"].as_str().is_some_and(|s| !s.is_empty())
                            || !(next.data["arguments"].is_object()
                                || next.data["arguments"].is_string())
                        {
                            errors.push("tool/requested 需要有效的名称和参数".into());
                            continue;
                        }
                        ev.data["name"] = next.data["name"].take();
                        ev.data["arguments"] = next.data["arguments"].take();
                    }
                    ToolCompleted => {
                        if next.data["text"].is_string() {
                            ev.data["text"] = next.data["text"].take();
                        }
                    }
                    StepStarted => {
                        if let Err(e) = next.validate_step() {
                            errors.push(e);
                            continue;
                        }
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

    #[tokio::test]
    async fn panicking_listener_cannot_leave_a_partial_rewrite() {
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
                .await
                .unwrap_err(),
            "bash"
        );
    }

    #[tokio::test]
    async fn listener_can_own_another_subscription() {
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

    #[tokio::test]
    async fn bus_fans_out_and_drops_the_subscription() {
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

    #[tokio::test]
    async fn names_are_validated_and_raw_requests_preserved() {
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
            .await
            .unwrap();
        assert_eq!(event.data["name"], "read");
        assert_eq!(event.data["call_id"], "original");
        assert_eq!(event.data["arguments"], r#"{"path":"x"}"#);
        assert_eq!(seen.lock().unwrap()[0].data, raw);
    }

    #[tokio::test]
    async fn only_extensions_see_temporary_messages() {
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
            .await
            .unwrap();
        assert!(step.replace_history);
        assert_eq!(step.messages.len(), 1);
        bus.dispatch(Topic::InputSubmitted, json!({"input":"private"}), true)
            .await
            .unwrap();
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].data, json!({"step":1}));
    }

    #[tokio::test]
    async fn subscribing_from_inside_a_listener_does_not_deadlock() {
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

    #[tokio::test]
    async fn subscription_filters_by_name_and_keep_alive_does_not_own() {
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

    #[tokio::test]
    async fn topic_names_match_the_wire() {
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
