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
        Self::with_relay(s, url, args, "off")
    }
    fn with_relay(s: &Sandbox, url: &str, args: &[&str], relay: &str) -> Self {
        let mut child = s
            .pie(args)
            .env("PIE_DISCOVERY", "off")
            .env("PIE_RELAY", relay)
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
        assert!(init["defaults"]["cwd"].is_string());
        assert!(init["defaults"]["model"].is_string());
        assert!(init["defaults"].get("thinking").is_some());
        let events = init["events"].as_array().unwrap();
        assert_eq!(events.len(), 41);
        assert!(!events.contains(&json!("input/submitted")));
        for name in ["input/queued", "input/removed", "input/consumed"] {
            assert!(events.contains(&json!(name)));
        }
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
        self.send(method, params);
        self.response()
    }
    fn send(&mut self, method: &str, params: Value) {
        self.serial += 1;
        let req = json!({"jsonrpc":"2.0","method":method,"id":self.serial,"params":params});
        writeln!(self.child.stdin.as_mut().unwrap(), "{req}\r").unwrap();
    }
    fn response(&mut self) -> Value {
        self.response_for(self.serial)
    }
    fn response_for(&mut self, id: usize) -> Value {
        if let Some(msg) = self.events.iter().find(|m| m["id"] == id) {
            return msg.clone();
        }
        loop {
            let msg = self.recv();
            if msg["id"] == id {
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
fn working_directory_survives_restart_and_is_scoped_to_each_session() {
    let sandbox = Sandbox::new("rpc-cwd");
    let dir = sandbox.work.join("project");
    std::fs::create_dir(&dir).unwrap();
    let expected = dir.canonicalize().unwrap();
    let start = || Client::start(&sandbox, "http://127.0.0.1:1");
    let mut c = start();
    let original = c.call("session/new", json!({}));
    let key = json!({"session_id":original["session_id"]});
    let other = c.call("session/new", json!({}));
    c.call(
        "cwd/set",
        json!({"session_id":original["session_id"],"cwd":"project"}),
    );
    drop(c); // No turn or graceful shutdown to flush the change.

    let mut c = start();
    let mut rename = key.clone();
    rename["title"] = json!("renamed");
    c.call("session/rename", rename);
    let fork = c.call("session/fork", key.clone());
    assert_eq!(fork["cwd"], json!(expected));
    assert_eq!(
        c.call("session/resume", key.clone())["cwd"],
        json!(expected)
    );
    assert_eq!(
        c.call("session/resume", json!({"session_id":other["session_id"]}))["cwd"],
        original["cwd"]
    );
    c.call(
        "cwd/set",
        json!({"session_id":fork["session_id"],"cwd":original["cwd"]}),
    );
    assert_eq!(c.call("session/state", key)["cwd"], json!(expected));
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
    for name in ["tool/before", "input/submitted"] {
        assert_eq!(
            c.request("event/subscribe", json!({"session_id":a,"events":[name]}))["error"]["code"],
            -32602
        );
    }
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
    let (url, release, _) = model_with_ready(responses);
    (url, release)
}

fn model_with_ready(
    responses: Vec<&'static str>,
) -> (String, mpsc::Sender<()>, mpsc::Receiver<()>) {
    let (ready, started) = mpsc::channel();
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
            let body = if let Some(reply) = body.strip_prefix("wait:") {
                rx.recv_timeout(Duration::from_secs(10)).unwrap();
                reply
            } else {
                body
            };
            let held = body == "hold";
            let content = if get {
                "application/json"
            } else {
                "text/event-stream"
            };
            let body = if held {
                "data: {\"choices\":[{\"delta\":{\"content\":\"working\"}}]}\n\n"
            } else {
                body
            };
            let length = if held { 5000 } else { body.len() };
            write!(stream.get_mut(),"HTTP/1.1 200 OK\r\nContent-Type: {content}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{body}").unwrap();
            if held {
                let _ = ready.send(());
                let _ = rx.recv_timeout(Duration::from_secs(10));
            }
            if responses.len() == 0 {
                break;
            }
        }
    });
    (url, tx, started)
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
    std::fs::write(s.work.join("follow.rs"), "").unwrap();
    assert_eq!(
        c.call("workspace/files", key.clone())["files"],
        json!(["follow.rs"])
    );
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
fn follow_ups_keep_tool_pairs_and_use_the_expected_turn() {
    let s = Sandbox::new("rpc-follow-up");
    let tools = concat!(
        "wait:data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call1\",\"type\":\"function\",\"function\":{\"name\":\"read\",\"arguments\":\"{\\\"path\\\":\\\"missing.rs\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: [DONE]\n\n"
    );
    let answer = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
    let (url, release) = model(vec![tools, answer, answer]);
    let mut c = Client::start(&s, &url);
    let sid = c.call("session/new", json!({}))["session_id"].clone();
    let key = json!({"session_id":sid});
    let turn = c.call("turn/start", json!({"session_id":sid,"input":"first"}))["turn_id"].clone();
    c.until("step/started");
    let p = json!({"session_id":sid,"input":"same","turn_id":turn});
    let queued = c.call("turn/queue", p.clone());
    let steer = c.call("turn/steer", p.clone());
    let withdrawn = c.call("turn/queue", p);
    c.call(
        "turn/dequeue",
        json!({"session_id":sid,"input_id":withdrawn["input_id"]}),
    );
    let state = c.call("session/state", key.clone());
    assert_eq!(state["outbox"].as_array().unwrap().len(), 2);
    assert_eq!(state["follow_up"], "steer");
    release.send(()).unwrap();
    assert_eq!(c.until("turn/completed")["turn_id"], turn);
    let second = c.until("turn/started")["turn_id"].clone();
    assert_ne!(second, turn);
    assert_eq!(c.until("turn/completed")["turn_id"], second);
    let history = c.call("session/history", key.clone());
    let messages = history["messages"].as_array().unwrap();
    assert_eq!(
        messages
            .iter()
            .map(|m| m["role"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "user",
            "assistant",
            "tool",
            "user",
            "assistant",
            "user",
            "assistant"
        ]
    );
    assert_eq!(messages[3]["input_id"], steer["input_id"]);
    assert_eq!(messages[3]["follow_up"], "steer");
    assert_eq!(messages[5]["input_id"], queued["input_id"]);
    assert_eq!(messages[5]["follow_up"], "queue");
    assert_eq!(c.call("session/state", key.clone())["outbox"], json!([]));
    c.call("session/close", key.clone());
    c.call("session/resume", key.clone());
    let restored = c.call("session/history", key);
    for i in [0, 3, 5] {
        assert_eq!(restored["messages"][i], messages[i]);
    }
    let list = c.call("session/list", json!({}));
    assert!(list["sessions"][0].get("turns").is_none());
}

#[test]
fn cancel_pauses_pending_messages_until_resumed() {
    let s = Sandbox::new("rpc-paused");
    let (url, release) = model(vec![
        "hold",
        "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
    ]);
    let mut c = Client::start(&s, &url);
    let sid = c.call("session/new", json!({}))["session_id"].clone();
    let key = json!({"session_id":sid});
    let turn = c.call("turn/start", json!({"session_id":sid,"input":"first"}))["turn_id"].clone();
    c.until("message/delta");
    let p = json!({"session_id":sid,"turn_id":turn,"input":"later"});
    c.call("turn/queue", p.clone());
    c.call("turn/cancel", p.clone());
    assert_eq!(c.until("turn/completed")["status"], "cancelled");
    assert!(c.request("turn/steer", p)["error"].is_object());
    let state = c.call("session/state", key.clone());
    assert_eq!(state["status"], "idle");
    assert_eq!(state["outbox"][0]["text"], "later");
    let _ = release.send(());
    c.call("turn/resume", key.clone());
    assert_eq!(c.until("turn/completed")["status"], "completed");
    assert_eq!(c.call("session/state", key)["outbox"], json!([]));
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
    // 声明了 reasoning 能力的客户端能拿到思考正文（消费端靠它把「思考过程」挂在消息上）
    assert_eq!(complete["params"]["message"]["reasoning"], "think");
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
    let history = c.call("session/history", json!({"session_id":sid}));
    let answer = history["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(answer["text"], "ok");
    assert!(answer["thought_ms"].is_null());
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

#[test]
fn attachment_chunks_are_scoped_and_roundtrip_in_real_user_history() {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let s = Sandbox::new("rpc-files");
    std::fs::write(s.work.join("lib.rs"), "// only referenced").unwrap();
    std::fs::write(s.work.join(".env"), "not listed").unwrap();
    let (url, _) = model(vec![
        "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
    ]);
    let mut c = Client::start(&s, &url);
    let sid = c.call("session/new", json!({}))["session_id"].clone();
    let other = c.call("session/new", json!({}))["session_id"].clone();
    let key = json!({"session_id":sid});
    assert_eq!(
        c.call("workspace/files", key.clone())["files"],
        json!(["lib.rs"])
    );
    let image = include_bytes!("../crates/app/icons/icon.png");
    let first=c.call("attachment/upload",json!({"session_id":sid,"name":"screenshot.png","offset":0,"size":image.len(),"data":STANDARD.encode(&image[..24])}));
    let id = &first["attachment_id"];
    assert_eq!(first["complete"], false);
    for invalid in [
        json!({"session_id":sid,"name":"../bad","size":1,"data":"YQ==","offset":0}),
        json!({"session_id":sid,"attachment_id":id,"offset":23,"data":"YQ=="}),
        json!({"session_id":other,"attachment_id":id,"offset":24,"data":"YQ=="}),
    ] {
        assert!(c.request("attachment/upload", invalid)["error"].is_object())
    }
    assert!(
        c.request(
            "turn/start",
            json!({"session_id":sid,"input":"","attachments":[id]})
        )["error"]
            .is_object()
    );
    let done=c.call("attachment/upload",json!({"session_id":sid,"attachment_id":id,"offset":24,"data":STANDARD.encode(&image[24..])}));
    assert_eq!(done["complete"], true);
    let preview = json!({"session_id":sid,"attachment_id":id});
    assert_eq!(
        c.call("attachment/preview", preview.clone())["data"],
        STANDARD.encode(image)
    );
    assert!(
        c.request(
            "turn/start",
            json!({"session_id":other,"input":"","attachments":[id]})
        )["error"]
            .is_object()
    );
    assert!(
        c.request(
            "turn/start",
            json!({"session_id":sid,"input":"","workspace_files":["../bad"]})
        )["error"]
            .is_object()
    );
    let text = c.call(
        "attachment/upload",
        json!({"session_id":sid,"name":"file.txt","offset":0,"size":3,"data":"YWJj"}),
    );
    c.call("turn/start",json!({"session_id":sid,"input":"检查附件","attachments":[id,text["attachment_id"]],"workspace_files":["lib.rs"]}));
    assert_eq!(c.until("turn/completed")["status"], "completed");
    assert!(c.request("attachment/preview", preview)["error"].is_object());
    c.call("session/close", key.clone());
    c.call("session/resume", key.clone());
    let history = c.call("session/history", key);
    let user = &history["messages"][0];
    assert_eq!(user["role"], "user");
    assert_eq!(user["text"], "检查附件");
    assert!(!user.to_string().contains("base64"));
    let files = user["attachments"].as_array().unwrap();
    assert_eq!(files.len(), 3);
    assert_eq!(files[2]["mime"], "workspace");
    assert_eq!(files[2]["id"], "");
    let dir = s.home.join("sessions").join(sid.as_str().unwrap());
    let copy = dir.join("files").join(files[1]["id"].as_str().unwrap());
    assert_eq!(std::fs::read(copy).unwrap(), b"abc");
    let journal = std::fs::read_to_string(dir.join("session.jsonl")).unwrap();
    assert!(journal.contains("files/file-"));
    assert!(!journal.contains("base64") && !journal.contains("file_id"));
    assert_eq!(
        c.call(
            "attachment/preview",
            json!({"session_id":sid,"attachment_id":files[0]["id"]})
        )["data"],
        STANDARD.encode(image)
    );
    assert!(
        c.request(
            "attachment/preview",
            json!({"session_id":other,"attachment_id":files[0]["id"]})
        )["error"]
            .is_object()
    );
}

#[test]
fn delete_removes_the_session_and_respects_leases() {
    let s = Sandbox::new("rpc-delete");
    let mut owner = Client::start(&s, "http://127.0.0.1:1");
    let mut peer = Client::start(&s, "http://127.0.0.1:1");
    let id = owner.call("session/new", json!({}))["session_id"].clone();
    let key = json!({"session_id":id});
    owner.call("session/rename", json!({"session_id":id,"title":"Keep me"}));
    assert_eq!(
        peer.call("session/list", json!({}))["sessions"][0]["title"],
        "Keep me"
    );
    owner.call("session/pin", key.clone());
    assert_eq!(
        peer.call("session/list", json!({}))["sessions"][0]["pinned"],
        true
    );
    // 会话开着时别的连接删不得（租约）
    assert_eq!(
        peer.request("session/delete", key.clone())["error"]["code"],
        -32001
    );
    // 删了就是删了：没有废纸篓，也恢复不了
    owner.call("session/delete", key.clone());
    assert_eq!(peer.call("session/list", json!({}))["sessions"], json!([]));
    assert!(!s.home.join("sessions").join(id.as_str().unwrap()).exists());
    assert!(peer.request("session/resume", key.clone())["error"].is_object());
    assert!(peer.request("session/restore", key.clone())["error"].is_object());
    assert!(
        owner
            .events
            .iter()
            .any(|e| e["method"] == "session/deleted")
    );
}

#[test]
fn delete_rejects_active_tasks_even_when_the_parent_is_idle() {
    let s = Sandbox::new("rpc-delete-active");
    let (url, _hold) = model(vec!["hold"]);
    let mut c = Client::start(&s, &url);
    let id = c.call("session/new", json!({}))["session_id"].clone();
    let key = json!({"session_id":id});
    c.call(
        "task/create",
        json!({"session_id":id,"arguments":"name=review mode=once wait"}),
    );
    assert_eq!(c.call("session/state", key.clone())["status"], "idle");
    assert_eq!(
        c.request("session/delete", key.clone())["error"]["code"],
        -32001
    );
    c.call("task/exit", json!({"session_id":id,"target":"review"}));
    assert!(!c.events.iter().any(|e| e["method"] == "session/deleted"));
}

#[test]
fn stored_session_delete_checks_nested_leases_before_removing_files() {
    let s = Sandbox::new("rpc-delete-stored");
    let journal = s.write_session("stored", &s.cwd(), "keep");
    let child = journal.parent().unwrap().join("children/a/children/b");
    std::fs::create_dir_all(&child).unwrap();
    let lease = std::fs::File::create(child.join(".running")).unwrap();
    lease.lock().unwrap();
    let mut c = Client::start(&s, "http://127.0.0.1:1");
    let key = json!({"session_id":"stored"});
    assert_eq!(
        c.request("session/delete", key.clone())["error"]["code"],
        -32001
    );
    assert!(journal.exists());
    drop(lease);
    let original = child.metadata().unwrap().permissions();
    let mut readonly = original.clone();
    readonly.set_readonly(true);
    std::fs::set_permissions(&child, readonly).unwrap();
    let failed = c.request("session/delete", key.clone());
    std::fs::set_permissions(&child, original).unwrap();
    assert!(failed["error"].is_object());
    assert!(journal.exists());
    c.call("session/delete", key);
    assert!(!journal.exists());
}

#[test]
fn failed_delete_keeps_the_session_open_and_emits_no_deletion() {
    let s = Sandbox::new("rpc-delete-failure");
    let mut c = Client::start(&s, "http://127.0.0.1:1");
    let id = c.call("session/new", json!({}))["session_id"].clone();
    let key = json!({"session_id":id});
    // 让移出目录失败，避免依赖 chmod（root 也能运行这个测试）。
    let blocker = s.home.join("sessions/.staging");
    std::fs::write(&blocker, "").unwrap();
    assert!(c.request("session/delete", key.clone())["error"].is_object());
    assert_eq!(c.call("session/state", key.clone())["status"], "idle");
    assert!(!c.events.iter().any(|e| matches!(
        e["method"].as_str(),
        Some("session/deleted" | "session/closed")
    )));
    std::fs::remove_file(blocker).unwrap();
    c.call("session/delete", key);
}

#[test]
fn desktop_commands_use_scoped_rpc_without_starting_a_turn() {
    let sandbox = Sandbox::new("rpc-commands");
    let mut c = Client::start(&sandbox, "http://127.0.0.1:1");
    let catalog = c.call("command/list", json!({}));
    let commands = catalog["commands"].as_array().unwrap();
    let cmd = |name: &str| commands.iter().find(|v| v["name"] == name).unwrap();
    assert_eq!(cmd("/thinking")["completion"], "level");
    for name in ["/compact", "/clear"] {
        assert_eq!(cmd(name)["completion"], "");
        assert!(!cmd(name)["description"].as_str().unwrap().contains('|'));
    }
    assert_eq!(cmd("/model")["allow_busy"], false);
    assert_eq!(cmd("/task")["allow_busy"], true);
    let id = c.call("session/new", json!({}))["session_id"].clone();
    let key = json!({"session_id":id});
    assert_eq!(cmd("/clear")["operation"], "context/clear");
    assert_eq!(
        c.call("command/run", json!({"session_id":id,"input":"/clear"}))["folded"],
        0
    );
    for input in ["/compact extra", "/model set", "context/clear"] {
        assert!(
            c.request("command/run", json!({"session_id":id,"input":input}))["error"].is_object()
        );
    }
    let usage = c.call("session/usage", key.clone());
    let report = usage["report"].as_str().unwrap();
    let file = report
        .lines()
        .find_map(|line| line.strip_prefix("会话文件："))
        .unwrap();
    assert!(!file.starts_with(r"\\?\"), "{report}");
    assert!(
        std::path::Path::new(file).ends_with("session.jsonl"),
        "{report}"
    );
    assert!(std::path::Path::new(file).is_file(), "{report}");
    let info = c.call("task/info", key.clone());
    assert_eq!(info["agents"][0]["id"], "main");
    for method in ["context/compact", "context/clear"] {
        assert_eq!(c.call(method, key.clone())["folded"], 0);
    }
    for mode in ["tools", "turns", "auto"] {
        assert!(
            c.request("context/compact", json!({"session_id":id,"mode":mode}))["error"].is_object()
        );
    }
    for (method, params) in [
        ("context/compact", json!({"session_id":id,"mode":"invalid"})),
        (
            "task/create",
            json!({"session_id":id,"arguments":"mode=invalid job"}),
        ),
        ("task/exit", json!({"session_id":id,"target":"main"})),
        ("task/history", json!({"session_id":id,"target":"/../x"})),
        (
            "inbox/send",
            json!({"session_id":id,"target":"/other/x","input":"test"}),
        ),
    ] {
        assert_eq!(
            c.request(method, params)["error"]["code"],
            -32602,
            "{method}"
        );
    }
    assert!(
        c.call("session/history", key)["messages"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn resident_cancel_preserves_process_and_exit_releases_lease() {
    let sandbox = Sandbox::new("rpc-resident-control");
    let (url, release, started) = model_with_ready(vec![
        "hold",
        "data: {\"choices\":[{\"delta\":{\"content\":\"continued\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
    ]);
    let mut c = Client::start(&sandbox, &url);
    let id = c.call("session/new", json!({}))["session_id"].clone();
    let target = json!({"session_id":id,"target":"review"});
    let dir = sandbox
        .sessions()
        .join(id.as_str().unwrap())
        .join("children/review");
    let wait_for = |condition: &mut dyn FnMut() -> bool| {
        for _ in 0..150 {
            if condition() {
                return;
            }
            std::thread::sleep(Duration::from_millis(40));
        }
        panic!("agent did not reach expected state");
    };
    c.call(
        "task/create",
        json!({"session_id":id,"arguments":"name=review mode=resident initial"}),
    );
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        started.recv_timeout(Duration::from_secs(6)).unwrap();
        assert_eq!(c.call("task/cancel", target.clone())["status"], "success");
        wait_for(&mut || {
            std::fs::read_to_string(dir.join("session.jsonl"))
                .is_ok_and(|s| s.contains("用户手动终止"))
        });
        release.send(()).unwrap();
        let sent = c.call(
            "inbox/send",
            json!({"session_id":id,"target":"review","input":"continue"}),
        );
        assert_eq!(sent["resumed"], false);
        wait_for(&mut || {
            std::fs::read_to_string(dir.join("session.jsonl"))
                .is_ok_and(|s| s.contains("continued"))
        });
    }));
    let exit = c.call("task/exit", target);
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
    assert_eq!(exit["status"], "success");
    wait_for(&mut || {
        std::fs::File::open(dir.join(".running")).is_ok_and(|f| f.try_lock_shared().is_ok())
    });
}

#[test]
fn subagent_image_preview_requires_the_matching_task_history() {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let sandbox = Sandbox::new("rpc-agent-preview");
    let image = include_bytes!("../crates/app/icons/icon.png");
    std::fs::write(sandbox.work.join("sample.png"), image).unwrap();
    let (url, _) = model(vec![
        concat!(
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"inspect","type":"function","function":{"name":"read","arguments":"{\"path\":\"sample.png\"}"}}]},"finish_reason":"tool_calls"}]}"#,
            "\n\ndata: [DONE]\n\n"
        ),
        "data: {\"choices\":[{\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
    ]);
    let mut c = Client::start(&sandbox, &url);
    let id = c.call("session/new", json!({}))["session_id"].clone();
    c.call(
        "task/create",
        json!({"session_id":id,"arguments":"name=review mode=once inspect"}),
    );
    c.until("task/completed");
    let trace = c.call("task/history", json!({"session_id":id,"target":"review"}));
    let tool = trace["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "tool")
        .unwrap();
    let file = &tool["attachments"][0]["id"];
    assert!(file.is_string(), "{tool}");
    let mut query = json!({"session_id":id,"attachment_id":file});
    assert!(c.request("attachment/preview", query.clone())["error"].is_object());
    query["target"] = json!("unrelated");
    assert!(c.request("attachment/preview", query.clone())["error"].is_object());
    query["target"] = trace["full"].clone();
    assert_eq!(
        c.call("attachment/preview", query)["data"],
        STANDARD.encode(image)
    );
}

#[test]
fn desktop_can_start_follow_and_resume_an_agent_without_a_parent_turn() {
    let sandbox = Sandbox::new("rpc-agent");
    let answer = concat!(
        "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"done\"},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n"
    );
    let (url, _) = model(vec![answer, answer]);
    let mut c = Client::start(&sandbox, &url);
    let id = c.call("session/new", json!({}))["session_id"].clone();
    let key = json!({"session_id":id});
    c.call(
        "task/create",
        json!({"session_id":id,"arguments":"name=review mode=once initial"}),
    );
    c.until("task/completed");
    let info = c.call("task/info", json!({"session_id":id,"target":"rev*"}));
    assert_eq!(info["agents"][0]["id"], "review");
    let target = json!({"session_id":id,"target":"review"});
    let trace = c.call("task/history", target.clone());
    assert_eq!(trace["messages"][0]["text"], "initial");
    let cached = c.call(
        "task/history",
        json!({"session_id":id,"target":"review","version":trace["version"]}),
    );
    assert!(cached.get("messages").is_none());
    let sent = c.call(
        "inbox/send",
        json!({"session_id":id,"target":"review","input":"continue"}),
    );
    assert_eq!(sent["resumed"], true);
    c.until("task/completed");
    let trace = c.call("task/history", target);
    assert!(
        trace["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["text"] == "continue")
    );
    assert_eq!(c.call("session/history", key)["messages"], json!([]));
}

#[test]
fn fork_after_reply_uses_visible_history_and_keeps_parent_intact() {
    let sandbox = Sandbox::new("rpc-fork-reply");
    let dir = sandbox.home.join("sessions/parent");
    std::fs::create_dir_all(&dir).unwrap();
    let date = "2021-04-01T00:00:00.000";
    let header = json!({"type":"session/header","format":4,"id":"parent","timestamp":date,"cwd":sandbox.work});
    let mut log = format!("{header}\n");
    for (i, (role, text, hidden)) in [
        ("user", "first", false),
        ("user", "context", true),
        ("assistant", "answer", false),
        ("user", "later", false),
        ("assistant", "answer", false),
    ]
    .into_iter()
    .enumerate()
    {
        let line = json!({"type":format!("message/{role}"),"id":format!("e{i}"),
            "parent_id":i.checked_sub(1).map(|prev|format!("e{prev}")),
            "timestamp":date,"content":text,"hidden":hidden});
        log.push_str(&format!("{line}\n"));
    }
    std::fs::write(dir.join("session.jsonl"), log).unwrap();
    let (url, _) = model(vec![]);
    let mut c = Client::start(&sandbox, &url);
    let key = json!({"session_id":"parent"});
    for bad in [json!(0), json!(2), json!(20), json!(-1), json!("1")] {
        assert!(
            c.request(
                "session/fork",
                json!({"session_id":"parent","after_message":bad})
            )["error"]
                .is_object()
        );
    }
    assert_eq!(
        std::fs::read_dir(sandbox.home.join("sessions"))
            .unwrap()
            .count(),
        1
    );
    for live in [false, true] {
        if live {
            c.call("session/resume", key.clone());
        }
        c.events.clear();
        let child = c.call(
            "session/fork",
            json!({"session_id":"parent","after_message":1}),
        );
        let child_id = &child["session_id"];
        let lifecycle: Vec<_> = c
            .events
            .iter()
            .filter(|e| {
                matches!(
                    e["method"].as_str(),
                    Some("session/forked" | "session/opened")
                )
            })
            .collect();
        let [forked, opened] = &lifecycle[..] else {
            panic!("unexpected session events: {lifecycle:?}");
        };
        assert_eq!(forked["method"], "session/forked");
        assert_eq!(forked["params"]["session_id"], "parent");
        assert_eq!(&forked["params"]["child_id"], child_id);
        assert_eq!(opened["method"], "session/opened");
        assert_eq!(&opened["params"]["session_id"], child_id);
        assert_eq!(opened["params"]["mode"], "fork");
        let h = c.call("session/history", json!({"session_id":child["session_id"]}));
        let msgs = h["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0]["text"], "first");
        assert_eq!(msgs[1]["text"], "answer");
    }
    let full = c.call("session/fork", key.clone());
    for sid in [json!("parent"), full["session_id"].clone()] {
        let h = c.call("session/history", json!({"session_id":sid}));
        assert_eq!(h["messages"].as_array().unwrap().len(), 4);
        assert_eq!(h["messages"][2]["text"], "later");
    }
}

#[test]
fn sidebar_actions_on_stored_sessions_do_not_open_the_parent() {
    let sandbox = Sandbox::new("rpc-sidebar");
    let dir = sandbox.home.join("sessions/parent");
    std::fs::create_dir_all(&dir).unwrap();
    let date = "2021-04-01T00:00:00.000";
    let header = json!({"type":"session/header","format":4,"id":"parent","timestamp":date,"cwd":sandbox.work});
    let message =
        json!({"type":"message/user","id":"e1","timestamp":date,"content":"original question"});
    let log = dir.join("session.jsonl");
    std::fs::write(&log, format!("{header}\n{message}\n")).unwrap();
    let (url, _) = model(vec![]);
    let mut c = Client::start(&sandbox, &url);
    let key = json!({"session_id":"parent"});
    c.call(
        "session/rename",
        json!({"session_id":"parent","title":"Saved title"}),
    );
    let before = std::fs::read(&log).unwrap();
    let child = c.call("session/fork", key.clone())["session_id"].clone();
    assert_ne!(child, "parent");
    for (method, key, value) in [
        ("session/renamed", "title", json!("Saved title")),
        ("session/forked", "child_id", child.clone()),
    ] {
        assert!(c.events.iter().any(|e| e["method"] == method
            && e["params"]["session_id"] == "parent"
            && e["params"]["seq"] == 0
            && e["params"][key] == value));
    }
    assert_eq!(std::fs::read(&log).unwrap(), before);
    let history = c.call("session/history", json!({"session_id":child}));
    assert_eq!(history["messages"][0]["text"], "original question");
    let list = c.call("session/list", json!({}));
    let parent = list["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["session_id"] == "parent")
        .unwrap();
    assert_eq!(parent["open"], false);
    assert_eq!(parent["title"], "Saved title");
    assert_eq!(parent["activity_at"], date);
    let mut peer = Client::start(&sandbox, &url);
    assert_eq!(
        peer.call("session/resume", key.clone())["title"],
        "Saved title"
    );
    assert!(c.request("session/fork", key)["error"].is_object());
    assert!(
        c.request(
            "session/rename",
            json!({"session_id":"parent","title":"No"})
        )["error"]
            .is_object()
    );
}

#[test]
fn session_list_tracks_prompts_not_journal_writes() {
    let sandbox = Sandbox::new("rpc-activity");
    let (url, _tx) = model(vec!["hold"]);
    let mut c = Client::start(&sandbox, &url);
    let create = |id: &str, date: &str| {
        let dir = sandbox.home.join("sessions").join(id);
        std::fs::create_dir_all(&dir).unwrap();
        let mut lines = vec![
            json!({"type":"session/header","format":4,"id":id,"timestamp":date,"cwd":sandbox.work})
                .to_string(),
        ];
        for (i, message) in [
            json!({"role":"user","content":"old question"}),
            json!({"role":"assistant","content":"answer"}),
            json!({"role":"user","content":"internal","hidden":true}),
            json!({"role":"user","content":"attachment","synthetic":true}),
            json!({"role":"user","content":"mail","source":{"session":"other"}}),
        ]
        .into_iter()
        .enumerate()
        {
            let mut line = message;
            let role = line.as_object_mut().unwrap().remove("role").unwrap();
            line["type"] = json!(format!("message/{}", role.as_str().unwrap()));
            line["id"] = json!(format!("e{}", i + 1));
            line["parent_id"] = json!((i > 0).then(|| format!("e{i}")));
            line["timestamp"] = json!(if i == 0 {
                date
            } else {
                "2022-05-01T00:00:00.000"
            });
            lines.push(line.to_string());
        }
        std::fs::write(dir.join("session.jsonl"), lines.join("\n") + "\n").unwrap();
    };
    create("recent", "2021-04-01T00:00:00.000");
    let old_time = "2020-03-01T00:00:00.000";
    create("old", old_time);
    let key = json!({"session_id":"old"});
    let check = |c: &mut Client| {
        let rows = c.call("session/list", json!({}));
        assert_eq!(rows["sessions"][0]["session_id"], "recent");
        assert_eq!(rows["sessions"][1]["activity_at"], old_time);
    };
    check(&mut c);
    c.call("session/resume", key.clone());
    c.call(
        "session/rename",
        json!({"session_id":"old","title":"changed"}),
    );
    c.call("session/save", key.clone());
    check(&mut c);
    c.call("session/close", key.clone());
    check(&mut c);
    c.call("session/resume", key);
    let turn = c.call(
        "turn/start",
        json!({"session_id":"old","input":"new prompt"}),
    );
    c.until("message/completed");
    let rows = c.call("session/list", json!({}));
    assert_eq!(rows["sessions"][0]["session_id"], "old");
    assert_ne!(rows["sessions"][0]["activity_at"], old_time);
    c.call(
        "turn/cancel",
        json!({"session_id":"old","turn_id":turn["turn_id"]}),
    );
    c.until("turn/completed");
}

#[test]
fn legacy_history_is_not_listed_or_rewritten() {
    let sandbox = Sandbox::new("rpc-legacy-date");
    let dir = sandbox.home.join("sessions/legacy");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("messages.jsonl");
    std::fs::write(&path, "{\"role\":\"user\",\"content\":\"old\"}\n").unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_600_000_000))
        .unwrap();
    let mut c = Client::start(&sandbox, "http://127.0.0.1:1");
    assert_eq!(c.call("session/list", json!({}))["sessions"], json!([]));
    assert!(
        c.request("session/resume", json!({"session_id":"legacy"}))
            .get("error")
            .is_some()
    );
    assert!(!dir.join("session.jsonl").exists());
}

#[cfg(feature = "wasm")]
#[test]
fn wasm_command_exports_only() {
    let guest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("examples/wasm-memory/target/wasm32-wasip3/debug/wasm_memory.wasm");
    if !guest.exists() {
        return;
    }
    let sandbox = Sandbox::new("rpc-wasm");
    let dir = sandbox.home.join("extensions");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::copy(guest, dir.join("memory.wasm")).unwrap();
    let mut client = Client::start(&sandbox, "http://127.0.0.1:1");
    let catalog = client.call("command/list", json!({}));
    assert!(
        catalog["commands"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["name"] == "/stats" && v["operation"] == "memory/stats")
    );
    let id = client.call("session/new", json!({}))["session_id"].clone();
    let output = client.call("command/run", json!({"session_id":id,"input":"/stats"}));
    assert_eq!(output["output"]["content"]["inputs"], 0);
    assert!(
        client.request(
            "command/run",
            json!({"session_id":id,"input":"/memory probe"})
        )["error"]
            .is_object()
    );
}

impl Client {
    fn invitation(&mut self) -> Value {
        use base64::Engine;
        let data = self.call("device/code", json!({}));
        assert_eq!(data["code"].as_str().unwrap().len(), 6);
        // Read the same matrix as the camera. No test-only access to credentials.
        let cells = data["cells"].as_str().unwrap().as_bytes();
        let width = data["width"].as_u64().unwrap() as usize;
        let mut pixels = vec![255; 400 * 400];
        for (i, pixel) in pixels.iter_mut().enumerate() {
            let x = (i % 400) * (width + 8) / 400;
            let y = (i / 400) * (width + 8) / 400;
            if (4..width + 4).contains(&x)
                && (4..width + 4).contains(&y)
                && cells[(y - 4) * width + x - 4] == b'1'
            {
                *pixel = 0;
            }
        }
        let pixels = base64::engine::general_purpose::STANDARD.encode(pixels);
        let qr = self.call("device/scan", json!({"pixels":pixels}));
        let mut fields = qr
            .as_str()
            .unwrap()
            .strip_prefix("pie://pair/v2/")
            .unwrap()
            .split('/');
        let addresses = fields.next().unwrap();
        let room = fields.next().unwrap();
        let secret = fields.next().unwrap();
        let key = fields.next().unwrap();
        assert!(fields.next().is_none());
        assert_eq!(addresses.split(',').next().unwrap(), data["address"]);
        assert_eq!(room, data["room"]);
        assert_eq!(room.len(), 64);
        assert_eq!(secret.len(), 64);
        assert_ne!(room, secret);
        json!({"address":data["address"],"room":room,"secret":secret,"key":key})
    }

    // device/pair stays outstanding while the scanner confirms in a second RPC.
    fn consent(&mut self, request: &Value, allow: bool) -> Value {
        let pair = self.serial;
        self.call("device/confirm", json!({"request":request,"allow":allow}));
        self.response_for(pair)
    }

    fn remote(&mut self, device: &Value, method: &str, params: Value) -> Value {
        self.serial += 1;
        let req = json!({"jsonrpc":"2.0","method":"device/send","params":{"device":device,
            "message":{"jsonrpc":"2.0","id":self.serial,"method":method,"params":params}}});
        writeln!(self.child.stdin.as_mut().unwrap(), "{req}").unwrap();
        loop {
            let msg = self.until("device/message");
            if msg["message"]["id"] == self.serial {
                assert_eq!(&msg["device"], device);
                return msg["message"].clone();
            }
        }
    }
}

#[test]
fn qr_pairing_and_reconnect_through_transit() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let relay = listener.local_addr().unwrap().to_string();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let accept = || {
            let (socket, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&socket).read_line(&mut line).unwrap();
            let fields: Vec<_> = line.split_whitespace().collect();
            assert_eq!(&fields[..2], &["please", "relay"]);
            assert_eq!(fields[2].len(), 64);
            assert_eq!(&fields[3..5], &["for", "side"]);
            assert_eq!(fields[5].len(), 16);
            (socket, fields[2].to_owned(), fields[5].to_owned())
        };
        for _ in 0..3 {
            let (mut a, token, left) = accept();
            let (mut b, other, right) = accept();
            assert_eq!(token, other);
            assert_ne!(left, right);
            tx.send(token).unwrap();
            a.write_all(b"ok\n").unwrap();
            b.write_all(b"ok\n").unwrap();
            let pipe = |mut from: std::net::TcpStream, mut to: std::net::TcpStream| {
                std::thread::spawn(move || {
                    let _ = std::io::copy(&mut from, &mut to);
                    let _ = to.shutdown(std::net::Shutdown::Both);
                });
            };
            pipe(a.try_clone().unwrap(), b.try_clone().unwrap());
            pipe(b, a);
        }
    });
    let host = Sandbox::new("host-relay");
    let phone = Sandbox::new("phone-relay");
    let start = |s| Client::with_relay(s, "http://127.0.0.1:1", &["server", "--app"], &relay);
    let mut a = start(&host);
    let mut b = start(&phone);
    let mut qr = a.invitation();
    // No discovery, no PIN fallback to the transit server.
    assert!(b.request("device/pair", json!({"code":"012345"}))["error"].is_object());
    // A stale QR falls back to transit but must still verify the QR's key.
    let stale = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    qr["address"] = json!(stale);
    let mut bad = qr.clone();
    bad["key"] = json!("A".repeat(43));
    assert!(b.request("device/pair", bad)["error"].is_object());
    let first = rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(b.call("device/list", json!({}))["devices"], json!([]));

    b.send("device/pair", qr.clone());
    let request = a.until("device/pairing");
    assert!(request["address"].is_null());
    assert_eq!(request["request"], b.until("device/pairing")["request"]);
    assert_eq!(a.call("device/list", json!({}))["devices"], json!([]));
    let meeting = rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(first, meeting);
    assert_eq!(meeting, qr["room"]);
    assert_ne!(meeting, qr["secret"]);
    a.call(
        "device/confirm",
        json!({"request":request["request"],"allow":true}),
    );
    assert_eq!(a.call("device/list", json!({}))["devices"], json!([]));
    let id = b.consent(&request["request"], true)["result"]["device"].clone();
    assert!(id.is_string());
    assert_eq!(
        b.call("device/list", json!({}))["devices"][0]["address"],
        ""
    );
    assert_eq!(
        b.remote(&id, "initialize", json!({}))["result"]["protocol_version"],
        1
    );
    drop((a, b));

    let _host = start(&host);
    let mut b = start(&phone);
    let mut state = b.call("device/list", json!({}));
    while state["devices"][0]["online"] != true {
        state = b.until("device/changed");
    }
    assert_eq!(state["devices"][0]["connecting"], false);
    assert_ne!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), meeting);
    assert_eq!(
        b.remote(&id, "initialize", json!({}))["result"]["protocol_version"],
        1
    );
}

#[test]
fn ipv6_pairing_requires_local_consent_and_an_unexpired_invitation() {
    if TcpListener::bind("[::1]:0").is_err() {
        return;
    }
    let host = Sandbox::new("mac6");
    let client = Sandbox::new("phone6");
    let start = |s| Client::with_args(s, "http://127.0.0.1:1", &["server", "--app"]);
    let mut a = start(&host);
    let mut b = start(&client);
    let mut qr = a.invitation();
    let port = qr["address"]
        .as_str()
        .unwrap()
        .parse::<std::net::SocketAddr>()
        .unwrap()
        .port();
    let addr = format!("[::1]:{port}");
    qr["address"] = json!(addr);
    for field in ["key", "room", "secret"] {
        let mut bad = qr.clone();
        bad.as_object_mut().unwrap().remove(field);
        assert!(b.request("device/pair", bad)["error"].is_object());
    }
    for bad in [
        json!({"code":"123456123456","address":addr}),
        json!({"code":"123456","address":addr}),
    ] {
        assert!(b.request("device/pair", bad)["error"].is_object());
    }
    b.send("device/pair", qr.clone());
    let request = a.until("device/pairing")["request"].clone();
    assert_eq!(b.until("device/pairing")["request"], request);
    b.call("device/cancel", json!({"request":request}));
    assert_eq!(a.until("device/expired")["request"], request);
    assert!(b.request("device/pair", qr)["error"].is_object());

    let mut expired = a.invitation();
    expired["address"] = json!(addr);
    a.call("device/expire", json!({"room":expired["room"]}));
    assert!(b.request("device/pair", expired)["error"].is_object());

    for (issuer, scanner) in [(false, true), (true, false), (true, true)] {
        let mut params = a.invitation();
        params["address"] = json!(addr);
        b.send("device/pair", params.clone());
        let verify = a.until("device/pairing");
        let other = b.until("device/pairing");
        assert_eq!(verify["request"], other["request"]);
        assert_eq!(other["device"], params["key"]);
        assert!(other["name"].is_string());
        assert_eq!(a.call("device/list", json!({}))["devices"], json!([]));
        assert!(
            a.request("device/confirm", json!({"request":"stale","allow":true}))["error"]
                .is_object()
        );
        a.call(
            "device/confirm",
            json!({"request":verify["request"],"allow":issuer}),
        );
        assert_eq!(a.call("device/list", json!({}))["devices"], json!([]));
        let reply = if issuer {
            b.consent(&other["request"], scanner)
        } else {
            b.response()
        };
        let allow = issuer && scanner;
        assert_eq!(reply["result"]["device"].is_string(), allow);
        assert!(b.request("device/pair", params)["error"].is_object());
        if !allow {
            assert_eq!(b.call("device/list", json!({}))["devices"], json!([]));
            assert_eq!(a.call("device/list", json!({}))["devices"], json!([]));
        }
    }
    assert_eq!(
        b.call("device/list", json!({}))["devices"][0]["address"],
        addr
    );
    // A fresh scan while online should update a previously saved route, too.
    let mut qr = a.invitation();
    let v4 = format!("127.0.0.1:{port}");
    qr["address"] = json!(v4);
    b.send("device/pair", qr);
    let verify = a.until("device/pairing");
    a.call(
        "device/confirm",
        json!({"request":verify["request"],"allow":true}),
    );
    assert!(b.consent(&verify["request"], true)["result"]["device"].is_string());
    assert_eq!(
        b.call("device/list", json!({}))["devices"][0]["address"],
        v4
    );
}

#[test]
fn device_probe_returns_to_offline_when_the_peer_does_not_answer() {
    let phone = Sandbox::new("device-state");
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    std::fs::create_dir_all(&phone.home).unwrap();
    let book = json!({
        "private": vec![1; 32], "public": vec![2; 32], "port": 0,
        "peers": {"test": {"name": "Test", "address": silent.local_addr().unwrap()}}
    });
    std::fs::write(phone.home.join("devices.json"), book.to_string()).unwrap();
    let mut app = Client::with_args(&phone, "http://127.0.0.1:1", &["server", "--app"]);
    let mut state = app.call("device/list", json!({}));
    if state["devices"][0]["connecting"] != true {
        state = app.until("device/changed");
    }
    assert_eq!(state["devices"][0]["connecting"], true);
    assert_eq!(state["devices"][0]["online"], false);
    drop(silent);
    let state = app.until("device/changed");
    assert_eq!(state["devices"][0]["connecting"], false);
    assert_eq!(state["devices"][0]["online"], false);
}

#[test]
fn paired_apps_share_the_live_turn_in_both_directions() {
    let mac = Sandbox::new("mac");
    let phone = Sandbox::new("phone");
    let (url, _tx) = model(vec!["hold"]);
    let start = |s| Client::with_args(s, &url, &["server", "--app"]);
    let mut a = start(&mac);
    let mut b = start(&phone);
    let mut qr = a.invitation();
    let port = qr["address"]
        .as_str()
        .unwrap()
        .parse::<std::net::SocketAddr>()
        .unwrap()
        .port();
    let addr = format!("127.0.0.1:{port}");
    qr["address"] = json!(addr);
    let mut wrong = qr.clone();
    wrong["secret"] = json!("0".repeat(64));
    assert!(b.request("device/pair", wrong)["error"].is_object());
    assert_eq!(a.call("device/list", json!({}))["devices"], json!([]));
    // A stale route accepts TCP but never speaks Pie. Still reach the fallback.
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    qr["address"] = json!(silent.local_addr().unwrap());
    qr["fallback"] = json!(addr);
    b.send("device/pair", qr);
    let verify = a.until("device/pairing");
    assert_eq!(verify["request"], b.until("device/pairing")["request"]);
    assert_eq!(a.call("device/list", json!({}))["devices"], json!([]));
    let pending = b.serial;
    b.call(
        "device/confirm",
        json!({"request":verify["request"],"allow":true}),
    );
    assert_eq!(a.call("device/list", json!({}))["devices"], json!([]));
    a.call(
        "device/confirm",
        json!({"request":verify["request"],"allow":true}),
    );
    let id = b.response_for(pending)["result"]["device"].clone();
    let peer = a.until("device/changed")["devices"][0]["id"].clone();
    assert_ne!(id, peer);
    assert_eq!(
        a.remote(&peer, "initialize", json!({}))["result"]["protocol_version"],
        1
    );
    assert_eq!(
        b.remote(&id, "initialize", json!({}))["result"]["protocol_version"],
        1
    );
    assert_eq!(
        b.remote(&id, "device/list", json!({}))["error"]["code"],
        -32601
    );
    let sid = a.call("session/new", json!({}))["session_id"].clone();
    let key = json!({"session_id":sid});
    let t = a.call("turn/start", json!({"session_id":sid,"input":"hello"}))["turn_id"].clone();
    a.until("message/delta");
    let attached = b.remote(&id, "session/resume", key.clone());
    assert_eq!(attached["result"]["turn_id"], t);
    assert_eq!(attached["result"]["draft"]["text"], "working");
    let follow = json!({"session_id":sid,"turn_id":t,"input":"change"});
    assert!(b.remote(&id, "turn/steer", follow.clone())["result"]["input_id"].is_string());
    assert_eq!(a.until("input/queued")["text"], "change");
    drop(b);
    a.until("device/changed");
    assert_eq!(a.call("session/state", key.clone())["turn_id"], t);
    let mut b = start(&phone);
    // Reconnection can finish before the initialize response.
    let mut connected = b.call("device/list", json!({}));
    while connected["devices"][0]["online"] != true {
        connected = b.until("device/changed");
    }
    assert_eq!(connected["devices"][0]["connecting"], false);
    b.remote(&id, "initialize", json!({}));
    assert_eq!(
        b.remote(&id, "session/resume", key.clone())["result"]["turn_id"],
        t
    );
    assert_eq!(
        b.remote(&id, "turn/cancel", follow)["result"]["accepted"],
        true
    );
    assert_eq!(a.until("turn/completed")["status"], "cancelled");
    a.call("device/remove", json!({"device":peer}));
    assert_eq!(a.call("device/list", json!({}))["devices"], json!([]));
}

#[cfg(unix)]
#[test]
fn ssh_stdio_attaches_to_app_session() {
    let s = Sandbox::new("ssh");
    let url = "http://127.0.0.1:1";
    let mut app = Client::with_args(&s, url, &["server", "--app"]);
    let key = json!({"session_id":app.call("session/new",json!({}))["session_id"]});
    let mut ssh = Client::with_args(&s, url, &["server", "--attach"]);
    assert_eq!(
        ssh.call("session/resume", key.clone())["session_id"],
        key["session_id"]
    );
    ssh.call("session/detach", key.clone());
    assert_eq!(
        ssh.request("session/state", key.clone())["error"]["code"],
        -32002
    );
    assert_eq!(app.call("session/state", key)["status"], "idle");
}
