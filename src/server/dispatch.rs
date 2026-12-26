use super::{Options, Output, Value, json, manager::Live};
use crate::{context::CompactMode, event::Topic, sync::LockExt, ui::Answer};
use std::{collections::BTreeMap, sync::Arc};

pub(super) struct Connection {
    options: Arc<Options>,
    pub output: Output,
    sessions: BTreeMap<String, Live>,
    closing: tokio::task::JoinSet<()>,
    initialized: bool,
    interactive: bool,
    reasoning: bool,
}

fn required<'a>(p: &'a Value, key: &str) -> Result<&'a str, String> {
    p[key]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| format!("需要非空字段 {key}"))
}

impl Connection {
    pub fn new(options: Arc<Options>, output: Output) -> Self {
        Self {
            options,
            output,
            sessions: BTreeMap::new(),
            closing: Default::default(),
            initialized: false,
            interactive: false,
            reasoning: false,
        }
    }
    pub fn receive(&mut self, line: &str) {
        while self.closing.try_join_next().is_some() {}
        let Ok(req) = serde_json::from_str::<Value>(line) else {
            return self.output.error(Value::Null, -32700, "JSON 解析失败");
        };
        let id = req["id"].clone();
        if req["jsonrpc"] != "2.0" || !(id.is_number() || id.is_string() || id.is_null()) {
            return self
                .output
                .error(Value::Null, -32600, "无效的 JSON-RPC 请求");
        }
        if req.get("method").is_none()
            && (req.get("result").is_some() || req.get("error").is_some())
        {
            if let Some(key) = id.as_str() {
                for live in self.sessions.values() {
                    if let Some((_, reply)) = live.view.lock_ok().pending.remove(key) {
                        let v = &req["result"];
                        let answer = match v.get("value").unwrap_or(v) {
                            Value::String(s) => Answer::Value(s.clone()),
                            Value::Bool(b) => Answer::Value(b.to_string()),
                            _ => Answer::Cancelled,
                        };
                        let _ = reply.send(answer);
                        break;
                    }
                }
            }
            return;
        }
        let Some(method) = req["method"].as_str() else {
            return self.output.error(id, -32600, "需要 method");
        };
        if req.get("id").is_none() {
            return;
        }
        let p = &req["params"];
        if !p.is_null() && !p.is_object() {
            return self.output.error(id, -32602, "params 必须是对象");
        }
        match self.dispatch(&id, method, p) {
            Ok(Some(value)) => self.output.ok(id, value),
            Ok(None) => {}
            Err(e) => {
                let code = match e.as_str() {
                    "未知方法" => -32601,
                    "busy" => -32001,
                    "会话未打开" => -32002,
                    "过期的 turn_id" => -32003,
                    "请先 initialize" => -32000,
                    _ if e.starts_with("无法独占") => -32001,
                    _ => -32602,
                };
                self.output.error(id, code, e)
            }
        }
    }
    fn dispatch(&mut self, id: &Value, method: &str, p: &Value) -> Result<Option<Value>, String> {
        let opts = &self.options;
        let store = &opts.config.storage;
        match method {
            "initialize" => {
                if self.initialized {
                    return Err("已经初始化".into());
                }
                if p.get("protocol_version").is_some_and(|v| v != 1) {
                    return Err("仅支持协议版本 1".into());
                }
                self.initialized = true;
                self.interactive = p["capabilities"]["ui"].as_bool().unwrap_or(false);
                self.reasoning = p["capabilities"]["reasoning"].as_bool().unwrap_or(false);
                return Ok(Some(json!({
                    "protocol_version":1,"server":"pie","version":env!("CARGO_PKG_VERSION"),
                    "events":Topic::ALL,"capabilities":{
                        "ui":self.interactive,"reasoning":self.reasoning,"multi_session":true
                    }
                })));
            }
            _ if !self.initialized => return Err("请先 initialize".into()),
            "session/list" => {
                let sessions = crate::cli::list_sessions(store, None, false)
                    .into_iter()
                    .map(|r| {
                        json!({"session_id":r.id,"title":r.first_query,"mtime":r.mtime,
                        "turns":r.turns,"open":self.sessions.contains_key(&r.id)})
                    })
                    .collect::<Vec<_>>();
                return Ok(Some(json!({"sessions":sessions})));
            }
            "session/new" | "session/resume" | "session/fork" => {
                let parent = if method == "session/fork" {
                    Some(self.live(p)?.idle()?)
                } else {
                    None
                };
                let (mode, path) = if method == "session/resume" {
                    let sid = required(p, "session_id")?;
                    if let Some(live) = self.sessions.get(sid) {
                        return Ok(Some(live.view.lock_ok().snapshot()));
                    }
                    let row = crate::cli::list_sessions(store, None, false)
                        .into_iter()
                        .find(|r| r.id == sid)
                        .ok_or("会话不存在")?;
                    ("resume", row.path)
                } else {
                    let root = store.sessions();
                    std::fs::create_dir_all(&root).map_err(|e| e.to_string())?;
                    let path = loop {
                        let dir = root.join(format!("chat-{}", crate::session::timestamp()));
                        match std::fs::create_dir(&dir) {
                            Ok(()) => break dir,
                            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                            Err(e) => return Err(e.to_string()),
                        }
                    };
                    (if parent.is_some() { "fork" } else { "new" }, path)
                };
                let mut parent = parent;
                let live = Live::open(
                    opts,
                    self.output.clone(),
                    path,
                    mode,
                    self.interactive,
                    self.reasoning,
                    parent.as_deref_mut(),
                )?;
                let state = live.view.lock_ok().snapshot();
                self.sessions
                    .insert(state["session_id"].as_str().unwrap().into(), live);
                return Ok(Some(state));
            }
            "session/close" => {
                let live = self
                    .sessions
                    .remove(required(p, "session_id")?)
                    .ok_or("会话未打开")?;
                live.stop();
                let out = self.output.clone();
                let id = id.clone();
                self.closing.spawn(async move {
                    match live.close().await {
                        Ok(()) => out.ok(id, json!({})),
                        Err(e) => out.error(id, -32005, e),
                    }
                });
                return Ok(None);
            }
            "model/list" => {
                let client = crate::llm::LlmClient::new(&opts.config).map_err(|e| e.to_string())?;
                let out = self.output.clone();
                let id = id.clone();
                let stop = out.stop.clone();
                self.closing.spawn(async move{
                    tokio::select!{_=stop.cancelled()=>{},result=client.list_models()=>match result{
                        Ok(models)=>out.ok(id,json!({"models":models})),Err(e)=>out.error(id,-32005,e)
                    }}
                });
                return Ok(None);
            }
            _ => {}
        }
        let live = || self.live(p);
        let value = match method {
            "session/state" | "session/history" => {
                // 快照和入队共享投影锁，两个 delta 不能跨过这个响应合并。
                let v = live()?.view.lock_ok();
                let snapshot = if method == "session/history" {
                    v.history()
                } else if p["include_history"] == true {
                    v.snapshot_with_history()
                } else {
                    v.snapshot()
                };
                self.output.ok(id.clone(), snapshot);
                return Ok(None);
            }
            "tool/list" => live()?.view.lock_ok().snapshot()["tools"].clone(),
            "event/subscribe" | "event/unsubscribe" => {
                let filters: Vec<String> =
                    serde_json::from_value(p["events"].clone()).map_err(|_| "需要 events 数组")?;
                if filters.iter().any(|s| !Topic::valid(s)) {
                    return Err("未知事件名".into());
                }
                let mut v = live()?.view.lock_ok();
                if let Some(w) = p.get("coalesce_ms") {
                    v.window = w
                        .as_u64()
                        .filter(|n| *n <= 1000)
                        .ok_or("coalesce_ms 应为 0..1000")?;
                }
                if method == "event/subscribe" {
                    v.filters = filters.into_iter().collect()
                } else {
                    v.filters = Topic::ALL
                        .iter()
                        .filter(|t| {
                            v.filters.iter().any(|f| t.matches(f))
                                && !filters.iter().any(|f| t.matches(f))
                        })
                        .map(|t| t.name().to_owned())
                        .collect();
                }
                json!({"seq":v.seq,"events":v.filters,"coalesce_ms":v.window})
            }
            "turn/start" | "turn/retry" => {
                let input = if method == "turn/start" {
                    Some(required(p, "input")?.to_string())
                } else {
                    None
                };
                live()?.start(id.clone(), input, opts.max_steps, opts.stream)?;
                return Ok(None);
            }
            "turn/cancel" => {
                let mut v = live()?.view.lock_ok();
                if v.turn.as_deref() != Some(required(p, "turn_id")?) || v.done.is_some() {
                    return Err("过期的 turn_id".into());
                }
                live()?.cancel.cancel();
                v.dismiss();
                json!({"accepted":true})
            }
            "task/list" | "task/exit" | "task/cancel" => {
                live()?.task(method, p["task_id"].as_str())?
            }
            "inbox/send" => {
                let from = crate::inbox::Source {
                    session: "client".to_string(),
                    name: None,
                };
                let msg = crate::llm::Message::user(required(p, "input")?);
                json!({"id":live()?.inbox.push(from,vec![msg]).map_err(|e|e.to_string())?})
            }
            "session/rename" | "session/save" | "model/set" | "thinking/set" | "cwd/set"
            | "context/compact" | "context/clear" => {
                let mut s = live()?.idle()?;
                match method {
                    "session/rename" => s.rename(required(p, "title")?)?,
                    "session/save" => s.save()?,
                    "model/set" => s.model(required(p, "model")?),
                    "thinking/set" => {
                        let level = required(p, "thinking")?;
                        if !s.thinking_levels().iter().any(|x| x == level) && level != "none" {
                            return Err("不支持该思考档位".into());
                        }
                        s.reasoning_effort(level)
                    }
                    "cwd/set" => {
                        let dir = s.effective_cwd().join(required(p, "cwd")?);
                        if !dir.is_dir() {
                            return Err("目录不存在".into());
                        }
                        s.set_cwd(&dir)
                    }
                    "context/compact" => {
                        s.compact(CompactMode::Auto);
                    }
                    _ => {
                        s.clear_window().map_err(|e| e.to_string())?;
                    }
                }
                let mut v = live()?.view.lock_ok();
                v.refresh(&s);
                v.snapshot()
            }
            _ => return Err("未知方法".into()),
        };
        Ok(Some(value))
    }
    fn live(&self, p: &Value) -> Result<&Live, String> {
        self.sessions
            .get(required(p, "session_id")?)
            .ok_or_else(|| "会话未打开".into())
    }
    pub async fn shutdown(mut self) {
        for live in self.sessions.values() {
            live.stop()
        }
        for (_, live) in self.sessions {
            if let Err(e) = live.close().await {
                eprintln!("{e}")
            }
        }
        self.output.stop.cancel();
        while self.closing.join_next().await.is_some() {}
    }
}
