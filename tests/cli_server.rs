//! Spawn the real CLI with an isolated home. Model traffic stays on loopback.
mod common;
use common::Sandbox;
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    process::{Child, Stdio},
    sync::mpsc,
    time::Duration,
};

struct Client {
    child: Child,
    rx: mpsc::Receiver<String>,
    events: Vec<Value>,
    serial: usize,
}
impl Client {
    fn start(s: &Sandbox, url: &str) -> Self {
        Self::with_args(s, url, &["server"])
    }
    fn with_args(s: &Sandbox, url: &str, args: &[&str]) -> Self {
        let mut child = s
            .pie(args)
            .env("OPENAI_BASE_URL", url)
            .env("OPENAI_API_KEY", "test-only")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let input = BufReader::new(child.stdout.take().unwrap());
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in input.lines() {
                if tx.send(line.unwrap()).is_err() {
                    break;
                }
            }
        });
        let mut c = Self {
            child,
            rx,
            events: Vec::new(),
            serial: 0,
        };
        let init = c.call(
            "initialize",
            json!({"capabilities":{"ui":true,"reasoning":true}}),
        );
        assert_eq!(init["protocol_version"], 1);
        assert_eq!(init["events"].as_array().unwrap().len(), 35);
        c
    }
    fn recv(&self) -> Value {
        let line = self
            .rx
            .recv_timeout(Duration::from_secs(10))
            .expect("waiting for server");
        let msg: Value =
            serde_json::from_str(&line).unwrap_or_else(|_| panic!("non-JSON stdout: {line}"));
        assert_eq!(msg["jsonrpc"], "2.0");
        msg
    }
    fn request(&mut self, method: &str, params: Value) -> Value {
        self.serial += 1;
        let req = json!({"jsonrpc":"2.0","method":method,"id":self.serial,"params":params});
        writeln!(self.child.stdin.as_mut().unwrap(), "{req}\r").unwrap();
        loop {
            let msg = self.recv();
            if msg["id"] == self.serial {
                return msg;
            }
            self.events.push(msg);
        }
    }
    fn call(&mut self, method: &str, p: Value) -> Value {
        let r = self.request(method, p);
        assert!(r.get("result").is_some(), "{method}: {r}");
        r["result"].clone()
    }
    fn until(&mut self, method: &str) -> Value {
        loop {
            let m = self.recv();
            let found = m["method"] == method;
            self.events.push(m.clone());
            if found {
                return m["params"].clone();
            }
        }
    }
}
impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn sessions_lease_filter_and_resume() {
    let s = Sandbox::new("rpc");
    let mut c = Client::start(&s, "http://127.0.0.1:1");
    writeln!(c.child.stdin.as_mut().unwrap(), "not-json").unwrap();
    assert_eq!(c.recv()["error"]["code"], -32700);
    let original = c.call("session/new", json!({}));
    let a = original["session_id"].clone();
    let b = c.call("session/new", json!({}))["session_id"].clone();
    assert_ne!(a, b);
    let key = json!({"session_id":a});
    let mut peer = Client::start(&s, "http://127.0.0.1:1");
    assert_eq!(
        peer.request("session/resume", key.clone())["error"]["code"],
        -32001
    );
    assert_eq!(
        c.request(
            "event/subscribe",
            json!({"session_id":a,"events":["tool/before"]})
        )["error"]["code"],
        -32602
    );
    c.call(
        "event/subscribe",
        json!({"session_id":a,"events":["session/*","session/renamed"]}),
    );
    c.call("session/rename", json!({"session_id":a,"title":"only A"}));
    c.call("model/set", json!({"session_id":a,"model":"local-test"}));
    assert_eq!(
        c.events
            .iter()
            .filter(|e| e["method"] == "session/renamed")
            .count(),
        1
    );
    assert!(!c.events.iter().any(|e| e["method"] == "model/changed"));
    assert_ne!(
        c.call("session/state", json!({"session_id":b}))["model"],
        "local-test"
    );
    c.call("session/close", key.clone());
    assert_eq!(peer.call("session/resume", key.clone())["title"], "only A");
    peer.child.stdin.take();
    assert!(peer.child.wait().unwrap().success());
    // Like CLI resume, the active model follows the new client config.
    assert_eq!(c.call("session/resume", key)["model"], original["model"]);
}

// Each request gets a fresh TCP connection. A held socket simulates a stalled provider.
fn model(responses: Vec<&'static str>) -> (String, mpsc::Sender<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut responses = responses.into_iter();
        for sock in listener.incoming() {
            let mut stream = BufReader::new(sock.unwrap());
            let mut request = String::new();
            stream.read_line(&mut request).unwrap();
            let mut len = 0;
            loop {
                let mut header = String::new();
                if stream.read_line(&mut header).unwrap() == 0 || header.trim().is_empty() {
                    break;
                }
                if let Some(n) = header.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = n.trim().parse().unwrap();
                }
            }
            stream.read_exact(&mut vec![0; len]).unwrap();
            let get = request.starts_with("GET");
            let body = if get {
                r#"{"data":[]}"#
            } else {
                responses.next().expect("unexpected model request")
            };
            let held = body == "hold";
            let content = if get {
                "application/json"
            } else {
                "text/event-stream"
            };
            let length = if held { 5000 } else { body.len() };
            write!(stream.get_mut(),"HTTP/1.1 200 OK\r\nContent-Type: {content}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{body}").unwrap();
            if held {
                let _ = rx.recv_timeout(Duration::from_secs(10));
            }
            if responses.len() == 0 {
                break;
            }
        }
    });
    (url, tx)
}

#[test]
fn prompt_cancel_and_read_while_busy() {
    let s = Sandbox::new("rpc-cancel");
    let (url, _tx) = model(vec!["hold"]);
    let mut c = Client::start(&s, &url);
    let sid = c.call("session/new", json!({}))["session_id"].clone();
    let key = json!({"session_id":sid});
    let t = c.call("turn/start", json!({"session_id":sid,"input":"hello"}))["turn_id"].clone();
    assert!(t.is_string());
    assert_eq!(c.call("session/state", key.clone())["turn_id"], t);
    c.call("session/history", key.clone());
    assert_eq!(
        c.request("turn/retry", key.clone())["error"]["code"],
        -32001
    );
    assert_eq!(
        c.request("turn/cancel", json!({"session_id":sid,"turn_id":"stale"}))["error"]["code"],
        -32003
    );
    c.call("turn/cancel", json!({"session_id":sid,"turn_id":t}));
    let done = c.until("turn/completed");
    assert_eq!(done["turn_id"], t);
    assert_eq!(done["status"], "cancelled");
    assert_eq!(c.call("session/state", key)["status"], "idle");
}

#[test]
fn stream_finishes_once_and_retry_does_not_duplicate_the_user() {
    let s = Sandbox::new("rpc-delta");
    let answer = concat!(
        "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"reasoning_content\":\"think\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\"hel\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\"lo\"},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n"
    );
    let (url, _) = model(vec![answer, answer]);
    let mut c = Client::start(&s, &url);
    let sid = c.call("session/new", json!({}))["session_id"].clone();
    let key = json!({"session_id":sid});
    let first = c.call("turn/start", json!({"session_id":sid,"input":"hello"}));
    assert_eq!(c.until("turn/completed")["status"], "completed");
    let events = &c.events;
    assert!(
        events
            .windows(2)
            .all(|p| p[0]["params"]["seq"].as_u64() < p[1]["params"]["seq"].as_u64())
    );
    let delta = events
        .iter()
        .find(|e| e["method"] == "message/delta")
        .unwrap();
    assert_eq!(delta["params"]["delta"], "hello");
    let complete = events
        .iter()
        .find(|e| {
            e["method"] == "message/completed" && e["params"]["message"]["role"] == "assistant"
        })
        .unwrap();
    assert_eq!(
        complete["params"]["message_id"],
        delta["params"]["message_id"]
    );
    assert_eq!(complete["params"]["message"]["text"], "hello");
    assert_ne!(
        first["turn_id"],
        c.call("turn/retry", key.clone())["turn_id"]
    );
    c.until("turn/completed");
    let history = c.call("session/history", key);
    let messages = history["messages"].as_array().unwrap();
    assert_eq!(messages.iter().filter(|m| m["role"] == "user").count(), 1);
    assert_eq!(messages.len(), 3);
}

#[test]
fn automatic_retry_closes_the_first_draft() {
    let s = Sandbox::new("rpc-retry");
    std::fs::create_dir_all(&s.home).unwrap();
    std::fs::write(
        s.home.join("config.toml"),
        "max_retry_delay_seconds = 1.0\n",
    )
    .unwrap();
    let broken = "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"discard me\"}}]}\n\n";
    let ok = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\ndata: [DONE]\n\n";
    let (url, _) = model(vec![broken, ok]);
    let mut c = Client::start(&s, &url);
    let sid = c.call("session/new", json!({}))["session_id"].clone();
    c.call("turn/start", json!({"session_id":sid,"input":"hi"}));
    let done = c.until("turn/completed");
    assert_eq!(done["status"], "completed");
    assert_eq!(done["steps"], 1);
    let starts: Vec<_> = c
        .events
        .iter()
        .filter(|e| e["method"] == "message/started")
        .collect();
    assert_eq!(starts.len(), 2);
    assert_eq!(starts[1]["params"]["attempt"], 2);
    let first = &starts[0]["params"]["message_id"];
    assert_ne!(*first, starts[1]["params"]["message_id"]);
    assert!(c.events.iter().any(|e| e["method"] == "message/completed"
        && e["params"]["message_id"] == *first
        && e["params"]["status"] == "failed"));
    for method in [
        "retry/scheduled",
        "retry/started",
        "retry/completed",
        "reasoning/completed",
    ] {
        assert_eq!(
            c.events.iter().filter(|e| e["method"] == method).count(),
            1,
            "{method}"
        );
    }
}

#[cfg(feature = "wasm")]
#[test]
fn guest_confirmation_works_during_a_turn() {
    let Ok(guest) = std::env::var("PIE_WASM_SAFE_BASH") else {
        return;
    };
    let s = Sandbox::new("rpc-ui");
    let extensions = s.home.join("extensions");
    std::fs::create_dir_all(&extensions).unwrap();
    std::fs::copy(guest, extensions.join("safe.wasm")).unwrap();
    // Just echo the literal word which triggers the example's confirmation.
    let call = concat!(
        r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"parent","type":"function","function":{"name":"safe_bash","arguments":"{\"command\":\"echo rm\"}"}}]},"finish_reason":"tool_calls"}]}"#,
        "\n\ndata: [DONE]\n\n"
    );
    let ok = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\ndata: [DONE]\n\n";
    let (url, _) = model(vec![call, ok]);
    let mut c = Client::with_args(&s, &url, &["--tools", "core,safe_bash", "server"]);
    let sid = c.call("session/new", json!({}))["session_id"].clone();
    c.call("turn/start", json!({"session_id":sid,"input":"hi"}));
    c.until("ui/confirm");
    let id = c.events.last().unwrap()["id"].clone();
    let snap = c.call("session/state", json!({"session_id":sid}));
    assert_eq!(snap["pending"][0]["id"], id);
    let reply = json!({"jsonrpc":"2.0","id":id,"result":true});
    writeln!(c.child.stdin.as_mut().unwrap(), "{reply}").unwrap();
    assert_eq!(c.until("turn/completed")["status"], "completed");
    assert!(c.events.iter().any(|e| e["method"] == "tool/started"
        && e["params"]["parent_call_id"] == "parent"
        && e["params"]["call_id"] != "parent"));
}
