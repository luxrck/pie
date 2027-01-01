//! Projection under one short lock. Neither cancellation nor snapshots need the Pie lock.
use super::{Output, Value, json};
use pie_core::{
    Pie,
    event::{Fact, Topic},
    session::visible_message,
    ui::{Answer, AskKind, Msg, Notice, TabOp},
};
use std::collections::{BTreeMap, BTreeSet};

pub(super) fn merge(a: &mut Value, b: &Value) -> bool {
    let p = &b["params"];
    if a["method"] != b["method"]
        || [
            "session_id",
            "turn_id",
            "message_id",
            "call_id",
            "attempt",
            "step",
        ]
        .iter()
        .any(|k| a["params"][k] != p[k])
    {
        return false;
    }
    let Some(s) = p["delta"].as_str() else {
        return false;
    };
    let Value::String(t) = &mut a["params"]["delta"] else {
        return false;
    };
    if t.len() + s.len() > 65536 {
        return false;
    }
    t.push_str(s);
    a["params"]["seq"] = p["seq"].clone();
    true
}

// 自动续跑也要允许 input/submitted 交互，但没有第二个 RPC 请求要回复。
pub(super) enum Accepting {
    Request(Output, Value),
    Queued,
}

pub(super) struct Subscriber {
    pub out: Output,
    pub filters: BTreeSet<String>,
    pub window: u64,
    pub interactive: bool,
    pub reasoning: bool,
    // 只登记 task/history 已返回给本连接的附件。分块预览不用反复解析子会话日志。
    pub task_images: BTreeMap<String, (std::path::PathBuf, BTreeSet<String>)>,
}

pub(super) struct View {
    pub clients: BTreeMap<u64, Subscriber>,
    session_id: String,
    pub seq: u64,

    pub turn: Option<String>,
    pub accepting: Option<Accepting>,
    pub done: Option<Value>,
    pub closing: bool,

    pub pending: BTreeMap<String, (Value, std::sync::mpsc::Sender<Answer>)>,
    step: u64,
    state: Value,
    draft: Value,
    calls: BTreeMap<String, Value>,
    messages: Vec<Value>,
    outbox: Vec<Value>,
    tabs: BTreeMap<String, Value>,
    statuses: BTreeMap<String, String>,
}
impl View {
    pub fn new(session_id: String, out: Output, interactive: bool, reasoning: bool) -> Self {
        let mut view = Self {
            session_id,
            clients: Default::default(),
            seq: 0,

            turn: None,
            accepting: None,
            done: None,
            closing: false,

            pending: BTreeMap::new(),
            step: 0,
            state: json!({}),
            draft: Value::Null,
            calls: BTreeMap::new(),
            messages: Vec::new(),
            outbox: Vec::new(),
            tabs: BTreeMap::new(),
            statuses: BTreeMap::new(),
        };
        view.attach(out, interactive, reasoning);
        view
    }
    pub fn attach(&mut self, out: Output, interactive: bool, reasoning: bool) {
        self.clients.entry(out.id).or_insert_with(|| Subscriber {
            out,
            interactive,
            reasoning,
            window: 35,
            task_images: BTreeMap::new(),
            filters: BTreeSet::from(["*".into()]),
        });
    }
    pub fn detach(&mut self, id: u64) {
        self.clients.remove(&id);
        if !self.clients.values().any(|c| c.interactive) {
            self.dismiss()
        }
    }
    pub fn answer(&mut self, client: u64, key: &str, answer: Answer) -> bool {
        if self.clients.get(&client).is_some_and(|c| c.interactive)
            && let Some((_, tx)) = self.pending.remove(key)
        {
            let _ = tx.send(answer);
            self.publish("ui/dismissed", json!({"request_id":key}), None);
            return true;
        }
        false
    }
    pub fn refresh(&mut self, s: &Pie) {
        self.messages = s
            .session
            .history()
            .iter()
            .filter_map(visible_message)
            .collect();
        self.state = json!({
            "follow_up":s.config.follow_up,"title":s.session.title,"model":s.config.model,"thinking":s.config.reasoning_effort(),
            "thinking_levels":s.reasoning_efforts(),"cwd":s.config.effective_cwd(),"usage":s.session.usage.snapshot(),
            "context_tokens":s.session.usage.prompt_tokens,
            "context_window":s.config.context_window(),"tools":s.registry.names()
        });
    }
    pub fn cwd(&self) -> Option<String> {
        self.state["cwd"].as_str().map(str::to_owned)
    }
    pub fn snapshot(&self, client: u64) -> Value {
        let sub = self.clients.get(&client);
        let mut state = self.state.clone();
        let status = if self.closing {
            "closing"
        } else if self.turn.is_some() || self.accepting.is_some() {
            "running"
        } else {
            "idle"
        };
        let extra = json!({
            "session_id":self.session_id,"seq":self.seq,"status":status,"turn_id":self.turn,
            "step":self.step,"draft":self.draft,"calls":self.calls,"tabs":self.tabs,
            "outbox":self.outbox,"statuses":self.statuses,"pending":self.pending.values().map(|(v,_)|v).collect::<Vec<_>>()
        });
        if let (Value::Object(fields), Value::Object(extra)) = (&mut state, extra) {
            fields.extend(extra);
        }
        if !sub.is_some_and(|s| s.reasoning) {
            gate_reasoning(false, &mut state["draft"])
        }
        if !sub.is_some_and(|s| s.interactive) {
            state["pending"] = json!([])
        }
        state
    }
    fn messages(&self, client: u64) -> Value {
        let mut messages = self.messages.clone();
        if !self.clients.get(&client).is_some_and(|s| s.reasoning) {
            for m in &mut messages {
                gate_reasoning(false, m)
            }
        }
        Value::Array(messages)
    }
    pub fn snapshot_with_history(&self, client: u64) -> Value {
        let mut state = self.snapshot(client);
        state["messages"] = self.messages(client);
        state
    }
    pub fn has_attachment(&self, id: &str) -> bool {
        self.messages.iter().rev().any(|m| {
            m["attachments"]
                .as_array()
                .is_some_and(|files| files.iter().any(|file| file["id"] == id))
        })
    }
    pub fn history(&self, client: u64) -> Value {
        json!({"session_id":self.session_id,"seq":self.seq,"messages":self.messages(client)})
    }
    fn publish(&mut self, method: &str, mut p: Value, topic: Option<Topic>) {
        self.seq += 1;
        p["session_id"] = json!(self.session_id);
        p["seq"] = json!(self.seq);
        if self.turn.is_some() && !method.starts_with("task/") {
            p["turn_id"] = json!(self.turn);
            p["step"] = json!(self.step);
        }
        let delta = matches!(
            topic,
            Some(Topic::ToolDelta | Topic::MessageDelta | Topic::ReasoningDelta)
        );
        for sub in self.clients.values() {
            if let Some(t) = topic
                && (!sub.filters.iter().any(|f| t.matches(f))
                    || (!sub.reasoning && matches!(t, Topic::ReasoningDelta)))
            {
                continue;
            }
            let mut params = p.clone();
            if matches!(topic, Some(Topic::MessageCompleted)) {
                gate_reasoning(sub.reasoning, &mut params["message"]);
            }
            sub.out.queue(
                json!({"jsonrpc":"2.0","method":method,"params":params}),
                if delta { sub.window } else { 0 },
            );
        }
    }
    pub(super) fn notify(&mut self, t: Topic, p: Value) {
        self.publish(t.name(), p, Some(t))
    }
    pub fn fact(&mut self, f: &Fact) {
        use Topic::*;
        let p = &f.data;
        let key = p["call_id"].as_str().unwrap_or_default();
        match f.topic {
            InputQueued => {
                self.outbox.push(p.clone());
                self.outbox.sort_by_key(|item| item["mode"] == "queue");
            }
            InputConsumed | InputRemoved => self.outbox.retain(|i| i["input_id"] != p["input_id"]),
            TurnStarted => {
                self.step = 0;
                self.turn = p["turn_id"].as_str().map(str::to_owned);
                if let Some(Accepting::Request(out, id)) = self.accepting.take() {
                    out.ok(id, json!({"turn_id":self.turn}))
                }
            }
            TurnCompleted => {
                self.done = Some(p.clone());
                return;
            }
            StepStarted => self.step = p["step"].as_u64().unwrap_or_default(),
            MessageStarted => self.draft = p.clone(),

            MessageDelta | ReasoningDelta => {
                append(
                    &mut self.draft,
                    if f.topic == MessageDelta {
                        "text"
                    } else {
                        "reasoning"
                    },
                    p,
                    false,
                );
            }
            MessageCompleted => {
                if self.draft["message_id"] == p["message_id"] {
                    self.draft = Value::Null
                }
                let data = p.clone();
                if !data["message"].is_null() {
                    self.messages.push(data["message"].clone());
                }
                return self.notify(f.topic, data);
            }
            ToolStarted | ToolRequested => {
                // Requested carries the original JSON string, Started the public argument object.
                let mut call = p.clone();
                let args = &call["arguments"];
                let summary = match args.as_str() {
                    Some(raw) => pie_core::tools::tool_summary(raw),
                    None => pie_core::tools::tool_summary(&args.to_string()),
                };
                call["summary"] = json!(summary);
                let mut active = call.clone();
                active["status"] = json!(if f.topic == ToolStarted {
                    "running"
                } else {
                    "pending"
                });
                self.calls.insert(key.into(), active);
                return self.notify(f.topic, call);
            }
            ToolDelta => {
                if let Some(call) = self.calls.get_mut(key) {
                    append(call, "text", p, true)
                }
            }
            ToolCompleted => {
                self.calls.remove(key);
            }
            HistoryChanged => {
                let len = self
                    .messages
                    .len()
                    .saturating_sub(p["dropped"].as_u64().unwrap_or_default() as usize);
                self.messages.truncate(len);
            }
            Renamed => self.state["title"] = p["title"].clone(),
            ModelChanged => self.state["model"] = p["current"].clone(),
            ThinkingChanged => self.state["thinking"] = p["current"].clone(),
            CwdChanged => self.state["cwd"] = p["current"].clone(),
            Compacted | Cleared => self.state["context_tokens"] = Value::Null,
            UsageUpdated => {
                self.state["usage"] = p["usage"].clone();
                self.state["context_tokens"] = p["context_tokens"].clone();
            }
            _ => {}
        }
        self.notify(f.topic, p.clone())
    }
    pub fn finish(&mut self, error: Option<String>) {
        self.dismiss();
        self.draft = Value::Null;
        self.calls.clear();
        if let Some(Accepting::Request(out, id)) = self.accepting.take() {
            out.error(id, -32004, error.unwrap_or_else(|| "回合未启动".into()))
        } else if self.turn.is_some() {
            let done = self
                .done
                .take()
                .unwrap_or_else(|| json!({"status":"failed","error":error}));
            if let Some(err) = done["error"].as_str() {
                self.publish("ui/notice", json!({"level":"error","text":err}), None);
            }
            if done["status"] != "completed" {
                for item in &mut self.outbox {
                    item["mode"] = json!("queue");
                }
            }
            self.notify(Topic::TurnCompleted, done);
        }
        self.turn = None;
    }
    pub fn dismiss(&mut self) {
        for (id, (_, reply)) in std::mem::take(&mut self.pending) {
            let _ = reply.send(Answer::Cancelled);
            self.publish("ui/dismissed", json!({"request_id":id}), None);
        }
    }
    pub fn ui(&mut self, msg: Msg) {
        if self.closing {
            return;
        }
        match msg {
            Msg::Ask { ask, reply } => {
                // 同步的打开/关闭和设置操作不能反向等待正在分派该请求的读线程。
                if !self
                    .clients
                    .values()
                    .any(|c| c.interactive && !c.out.stop.is_cancelled())
                    || (self.turn.is_none() && self.accepting.is_none())
                {
                    return;
                }
                let method = match ask.kind {
                    AskKind::Input { .. } => "ui/input",
                    AskKind::Confirm => "ui/confirm",
                    AskKind::Select { .. } => "ui/select",
                };
                self.seq += 1;
                static REQUEST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
                let id = format!(
                    "ask:{}",
                    REQUEST.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                );
                let req = json!({
                    "jsonrpc":"2.0","method":method,"id":id,
                    "params":{
                        "session_id":self.session_id,"turn_id":self.turn,"seq":self.seq,
                        "prompt":ask.prompt,"detail":ask.detail,"from":ask.from,
                        "options":ask.choices(),"secret":ask.is_secret()
                    }
                });
                self.pending.insert(id, (req.clone(), reply));
                for c in self.clients.values().filter(|c| c.interactive) {
                    c.out.send(req.clone())
                }
            }
            Msg::Notify { text } => self.publish("ui/notice", json!({"text":text}), None),
            Msg::Status { key, text } => {
                if let Some(t) = &text {
                    self.statuses.insert(key.clone(), t.clone());
                } else {
                    self.statuses.remove(&key);
                }
                self.publish("ui/status", json!({"key":key,"text":text}), None);
            }
            Msg::Tab { key, op } => {
                let tab = self.tabs.entry(key.clone()).or_insert_with(|| json!({}));
                let method = match &op {
                    TabOp::Open { label } => {
                        tab["label"] = json!(label);
                        "tab/opened"
                    }
                    TabOp::Push { lines } => {
                        tab["lines"] = json!(lines);
                        "tab/updated"
                    }
                    TabOp::Focus => "tab/focused",
                    TabOp::Close => {
                        self.tabs.remove(&key);
                        "tab/closed"
                    }
                };
                self.publish(method, json!({"key":key,"tab":self.tabs.get(&key)}), None)
            }
            Msg::Notice(Notice::Stream { .. }) => {}
            Msg::Notice(Notice::Progress { key, text, retry }) => self.publish(
                "ui/progress",
                json!({"key":key,"text":text,"retry":retry}),
                None,
            ),
        }
    }
}

/// 思考正文按订阅者能力（`initialize` 的 `capabilities.reasoning`）决定去留：
/// 没声明就一个字不发 —— 快照、`message/completed` 和 `task/history` 里都不留它
/// （见 `docs/rpc.md`）。
pub(super) fn gate_reasoning(reasoning: bool, message: &mut Value) {
    if !reasoning && let Some(fields) = message.as_object_mut() {
        fields.remove("reasoning");
    }
}

fn append(target: &mut Value, key: &str, p: &Value, limit: bool) {
    if !target[key].is_string() {
        target[key] = json!("")
    }
    if let Value::String(t) = &mut target[key] {
        t.push_str(p["delta"].as_str().unwrap_or_default());
        if limit && t.len() > 65536 {
            t.drain(..t.ceil_char_boundary(t.len() - 65536));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pie_core::{cancel::Cancel, ui::Ask};
    use tokio::sync::mpsc;

    fn setup() -> (View, mpsc::Receiver<(Value, u64)>) {
        let (tx, rx) = mpsc::channel(8);
        let mut v = View::new(
            "s".into(),
            Output {
                id: 1,
                tx,
                stop: Cancel::new(),
            },
            true,
            false,
        );
        v.turn = Some("t".into());
        (v, rx)
    }

    #[test]
    fn queued_turn_allows_interactive_hooks_without_a_second_rpc_reply() {
        let (mut v, mut rx) = setup();
        v.turn = None;
        v.accepting = Some(Accepting::Queued);
        let (reply, _answer) = std::sync::mpsc::channel();
        v.ui(Msg::Ask {
            ask: Ask::confirm("host", "ok?"),
            reply,
        });
        assert_eq!(rx.try_recv().unwrap().0["method"], "ui/confirm");
        v.fact(&Fact {
            topic: Topic::TurnStarted,
            data: json!({"turn_id":"next"}),
        });
        assert_eq!(rx.try_recv().unwrap().0["method"], "turn/started");
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn first_interactive_answer_dismisses_all_views() {
        let (mut v, mut first) = setup();
        let (tx, mut second) = mpsc::channel(8);
        v.attach(
            Output {
                id: 2,
                tx,
                stop: Cancel::new(),
            },
            true,
            true,
        );
        let (reply, answer) = std::sync::mpsc::channel();
        v.ui(Msg::Ask {
            ask: Ask::confirm("tool", "ok?"),
            reply,
        });
        let id = first.try_recv().unwrap().0["id"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(second.try_recv().unwrap().0["id"], id);
        assert!(!v.answer(3, &id, Answer::Cancelled));
        assert!(v.answer(2, &id, Answer::Value("true".into())));
        assert!(!v.answer(1, &id, Answer::Cancelled));
        assert!(matches!(answer.try_recv(),Ok(Answer::Value(s)) if s=="true"));
        for rx in [&mut first, &mut second] {
            assert_eq!(rx.try_recv().unwrap().0["method"], "ui/dismissed");
        }
        v.fact(&Fact {
            topic: Topic::ReasoningDelta,
            data: json!({"delta":"secret"}),
        });
        assert!(first.try_recv().is_err());
        assert_eq!(second.try_recv().unwrap().0["params"]["delta"], "secret");
        assert!(!v.snapshot(1).to_string().contains("secret"));
        assert!(v.snapshot(2).to_string().contains("secret"));
    }

    #[test]
    fn usage_only_reports_the_latest_request_and_clears_stale_context() {
        let (mut view, _rx) = setup();
        view.fact(&Fact {
            topic: Topic::UsageUpdated,
            data: json!({"usage":{"prompt_tokens":42},"context_tokens":42}),
        });
        let snapshot = view.snapshot(1);
        assert_eq!(snapshot["usage"], json!({"prompt_tokens":42}));
        assert_eq!(snapshot["context_tokens"], 42);
        assert!(snapshot.get("reported_total_tokens").is_none());
        view.fact(&Fact {
            topic: Topic::Cleared,
            data: json!({}),
        });
        let snapshot = view.snapshot(1);
        assert!(snapshot["context_tokens"].is_null());
        assert_eq!(snapshot["usage"]["prompt_tokens"], 42);
    }

    #[test]
    fn tool_events_and_snapshots_show_the_same_argument_summary() {
        let (mut v, mut rx) = setup();
        let args = json!({"path":"src/app.rs","content":"long body"});
        for (topic, arguments) in [
            (Topic::ToolRequested, json!(args.to_string())),
            (Topic::ToolStarted, args),
        ] {
            v.fact(&Fact {
                topic,
                data: json!({"call_id":"a","arguments":arguments}),
            });
            let event = rx.try_recv().unwrap().0;
            assert_eq!(event["params"]["summary"], "src/app.rs");
            assert_eq!(v.snapshot(1)["calls"]["a"]["summary"], "src/app.rs");
        }
    }

    #[test]
    fn question_ids_are_unique_and_dismissal_releases_every_sender() {
        let (mut v, mut rx) = setup();
        let mut answers = Vec::new();
        for _ in 0..2 {
            let (tx, ans) = std::sync::mpsc::channel();
            answers.push(ans);
            v.ui(Msg::Ask {
                ask: Ask::input("ext", "password", true),
                reply: tx,
            });
        }
        let q1 = rx.try_recv().unwrap().0;
        let q2 = rx.try_recv().unwrap().0;
        assert_ne!(q1["id"], q2["id"]);
        assert_eq!(q1["params"]["secret"], true);
        let (_, reply) = v.pending.remove(q1["id"].as_str().unwrap()).unwrap();
        reply.send(Answer::Value("private-test".into())).unwrap();
        assert!(!v.snapshot(1).to_string().contains("private-test"));
        v.dismiss();
        assert_eq!(rx.try_recv().unwrap().0["params"]["request_id"], q2["id"]);
        assert_eq!(answers[1].recv().unwrap(), Answer::Cancelled);
        assert!(v.pending.is_empty());
        v.clients.get_mut(&1).unwrap().interactive = false;
        let (tx, ans) = std::sync::mpsc::channel();
        v.ui(Msg::Ask {
            ask: Ask::confirm("host", "ok?"),
            reply: tx,
        });
        assert!(ans.recv().is_err());
    }

    #[test]
    fn merging_preserves_boundaries_and_advances_to_last_seq() {
        let mut a = json!({"method":"tool/delta","params":{"seq":1,"session_id":"s","turn_id":"t","call_id":"a","delta":"hi"}});
        let mut b = a.clone();
        b["params"]["delta"] = json!("!");
        b["params"]["seq"] = json!(2);
        for key in [
            "session_id",
            "turn_id",
            "step",
            "attempt",
            "call_id",
            "message_id",
        ] {
            let mut other = b.clone();
            other["params"][key] = json!("other");
            assert!(!merge(&mut a, &other));
        }
        assert!(merge(&mut a, &b));
        assert_eq!(a["params"]["delta"], "hi!");
        assert_eq!(a["params"]["seq"], 2);
    }

    #[test]
    fn slow_client_is_disconnected_and_reasoning_is_opt_in() {
        let (mut v, _rx) = setup();
        v.fact(&Fact {
            topic: Topic::ReasoningDelta,
            data: json!({"delta":"sensitive"}),
        });
        assert!(!v.snapshot(1).to_string().contains("sensitive"));
        for _ in 0..10 {
            v.notify(Topic::StepStarted, json!({}))
        }
        assert!(v.clients[&1].out.stop.is_cancelled());
    }

    /// 消息里的思考正文同样按 `capabilities.reasoning` 取舍：没声明就一个字都不发，
    /// 不管是 `message/completed` 还是快照/历史。
    #[test]
    fn message_reasoning_is_opt_in() {
        let (mut v, mut rx) = setup();
        v.fact(&Fact {
            topic: Topic::MessageCompleted,
            data: json!({"message_id":"m1","message":{"role":"assistant","text":"hi","reasoning":"secret"}}),
        });
        assert!(
            rx.try_recv().unwrap().0["params"]["message"]
                .get("reasoning")
                .is_none()
        );
        assert!(
            v.snapshot_with_history(1)["messages"][0]
                .get("reasoning")
                .is_none()
        );
        v.clients.get_mut(&1).unwrap().reasoning = true;
        v.fact(&Fact {
            topic: Topic::MessageCompleted,
            data: json!({"message_id":"m2","message":{"role":"assistant","text":"hi","reasoning":"shown"}}),
        });
        assert_eq!(
            rx.try_recv().unwrap().0["params"]["message"]["reasoning"],
            "shown"
        );
        assert_eq!(
            v.snapshot_with_history(1)["messages"][1]["reasoning"],
            "shown"
        );
    }
}
