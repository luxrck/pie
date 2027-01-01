use super::{Options, Output, Value, json, manager::Live};
use pie_core::{event::Topic, frontend::LockExt, ui::Answer};
use std::{collections::BTreeMap, fs, path::Path, sync::Arc};

// 删除前检查整棵目录，避免删到一半才遇到只读子目录。只沿真实目录走，不跟随链接。
// 父会话关闭后子进程仍可能活着；直接检查租约也能覆盖还没发布 runtime 的后代。
fn prepare_delete(path: &Path) -> Result<Vec<fs::File>, String> {
    let mut locks = Vec::new();
    let mut pending = vec![path.to_owned()];
    while let Some(dir) = pending.pop() {
        let meta = dir.symlink_metadata().map_err(|e| e.to_string())?;
        if !meta.is_dir() || meta.permissions().readonly() {
            return Err(format!("无法删除会话目录 {}", dir.display()));
        }
        let child = dir
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|name| name == "children");
        for entry in fs::read_dir(&dir).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            let kind = entry.file_type().map_err(|e| e.to_string())?;
            #[cfg(windows)]
            if kind.is_file()
                && entry
                    .metadata()
                    .map_err(|e| e.to_string())?
                    .permissions()
                    .readonly()
            {
                return Err(format!("无法删除只读文件 {}", entry.path().display()));
            }
            if kind.is_dir() {
                pending.push(entry.path());
            } else if child && kind.is_file() && entry.file_name() == ".running" {
                let file = fs::File::open(entry.path()).map_err(|e| e.to_string())?;
                file.try_lock_shared().map_err(|_| "busy".to_owned())?;
                locks.push(file);
            }
        }
    }
    Ok(locks)
}

// 持租约把会话原子移出目录索引，避免递归删除中途 .running 被移除后又有人打开会话。
fn delete_session(path: &Path) -> Result<(), String> {
    let _locks = prepare_delete(path)?;
    // Windows 已由目录外的删除标记阻止新租约，移动前也要关掉子会话锁。
    #[cfg(windows)]
    drop(_locks);
    let staging = path
        .parent()
        .ok_or("无效会话目录")?
        .join(pie_core::session::STAGING_DIR);
    fs::create_dir_all(&staging).map_err(|e| e.to_string())?;
    let removed = staging.join(format!(
        "delete-{}-{}",
        std::process::id(),
        pie_core::session::timestamp()
    ));
    fs::rename(path, &removed).map_err(|e| e.to_string())?;
    if let Err(e) = fs::remove_dir_all(&removed) {
        fs::rename(&removed, path).map_err(|restore| {
            format!(
                "删除失败：{e}，恢复目录失败：{restore}，剩余文件在 {}",
                removed.display()
            )
        })?;
        return Err(e.to_string());
    }
    Ok(())
}

pub(super) struct Connection {
    options: Arc<Options>,
    pub output: Output,
    uploads: super::attachments::Uploads,
    generation: u64,
    models: Option<pie_core::ModelCatalog>,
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
            uploads: Default::default(),
            generation: 0,
            models: Default::default(),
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
                let v = &req["result"];
                let answer = match v.get("value").unwrap_or(v) {
                    Value::String(s) => Answer::Value(s.clone()),
                    Value::Bool(b) => Answer::Value(b.to_string()),
                    _ => Answer::Cancelled,
                };
                for live in self.options.runtime.lock_ok().sessions.values() {
                    if live
                        .view
                        .lock_ok()
                        .answer(self.output.id, key, answer.clone())
                    {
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
        let store = &opts.storage;
        let client = self.output.id;
        let mut runtime = opts.runtime.lock_ok();
        if self.generation != runtime.generation {
            self.models = None;
            self.generation = runtime.generation;
        }
        let super::Runtime {
            config, sessions, ..
        } = &mut *runtime;
        let find = |sid: &str| {
            sessions
                .get(sid)
                .filter(|s| s.view.lock_ok().clients.contains_key(&client))
                .ok_or_else(|| "会话未打开".to_string())
        };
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
                    "defaults":{
                        "model":config.model,"cwd":config.effective_cwd().to_string_lossy(),
                        "follow_up":config.follow_up,"thinking":config.reasoning_effort(),
                        "thinking_levels":pie_core::config::reasoning_levels().collect::<Vec<_>>()
                    },
                    "events":Topic::public().collect::<Vec<_>>(),"capabilities":{
                        "ui":self.interactive,"reasoning":self.reasoning,"multi_session":true
                    }
                })));
            }
            _ if !self.initialized => return Err("请先 initialize".into()),
            "command/list" => return Ok(Some(pie_core::commands::catalog(&opts.registry))),
            "session/list" => {
                // Opening a session appends runtime metadata. Neither that nor a title
                // change should move the conversation, even if timestamps tie.
                let mut rows = pie_core::cli::list_sessions(store, None, false);
                rows.sort_by(|a, b| {
                    b.activity_at
                        .cmp(&a.activity_at)
                        .then_with(|| b.id.cmp(&a.id))
                });
                let sessions = rows.into_iter()
                    .map(|r| {
                        let live = sessions.get(&r.id);
                        json!({
                            "session_id":r.id, "title":r.first_query, "mtime":r.mtime,
                            "activity_at":r.activity_at, "pinned":r.path.join(".pinned").exists(),
                            "open":live.is_some(), "running":live.is_some_and(|s|s.view.lock_ok().turn.is_some())
                        })
                    })
                    .collect::<Vec<_>>();
                return Ok(Some(json!({"sessions":sessions})));
            }
            "session/pin" | "session/unpin" | "session/delete" => {
                let sid = required(p, "session_id")?;
                let row = pie_core::cli::list_sessions(store, None, false)
                    .into_iter()
                    .find(|r| r.id == sid)
                    .ok_or("会话不存在")?;
                let live = sessions.get(sid);
                if live.is_some_and(|s| s.path != row.path) {
                    return Err("会话目录已改变".into());
                }
                let _lease = if live.is_none() {
                    Some(pie_core::session::Session::acquire_lease(&row.path)?)
                } else {
                    None
                };
                if method == "session/delete" {
                    let guard = live.map(Live::exclusive).transpose()?;
                    #[cfg(windows)]
                    let mut guard = guard;
                    #[cfg(windows)]
                    pie_core::session::Session::with_delete_guard(
                        &row.path,
                        guard.as_deref_mut().map(|a| &mut a.session),
                        || {
                            drop(_lease);
                            delete_session(&row.path)
                        },
                    )?;
                    #[cfg(not(windows))]
                    delete_session(&row.path)?;
                    drop(guard);
                    if let Some(live) = live {
                        live.view.lock_ok().notify(Topic::Deleted, json!({}));
                        sessions.remove(sid);
                    } else {
                        self.notify_stored(sid, Topic::Deleted, json!({}));
                    }
                    self.uploads.clear(sid);
                    return Ok(Some(json!({})));
                }
                let (marker, set, topic) = match method {
                    "session/pin" => (".pinned", true, Topic::Pinned),
                    _ => (".pinned", false, Topic::Unpinned),
                };
                let path = row.path.join(marker);
                if set {
                    std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(path)
                        .map_err(|e| e.to_string())?;
                } else if let Err(e) = std::fs::remove_file(path)
                    && e.kind() != std::io::ErrorKind::NotFound
                {
                    return Err(e.to_string());
                }
                if let Some(live) = live {
                    live.view.lock_ok().notify(topic, json!({}));
                } else {
                    self.notify_stored(sid, topic, json!({}));
                }
                return Ok(Some(json!({})));
            }
            "session/rename" => {
                let sid = required(p, "session_id")?;
                let title = required(p, "title")?;
                if let Some(live) = sessions.get(sid) {
                    let mut s = live.idle()?;
                    s.rename(title)?;
                    // Other devices can list this session without attaching to its live view.
                    s.save()?;
                    let mut view = live.view.lock_ok();
                    view.refresh(&s);
                    return Ok(Some(if view.clients.contains_key(&client) {
                        view.snapshot(client)
                    } else {
                        json!({"session_id":sid,"title":s.session.title})
                    }));
                }
                let (mut s, _lease) = self.load_stored(sid, config)?;
                let before = s.session.title.clone();
                s.rename(title)?;
                if s.session.title != before {
                    s.save()?;
                    self.notify_stored(
                        sid,
                        Topic::Renamed,
                        json!({"title":s.session.title,"auto":false}),
                    );
                }
                return Ok(Some(json!({"session_id":sid,"title":s.session.title})));
            }
            "session/new" | "session/resume" | "session/fork" => {
                let (session, mode) = if method == "session/fork" {
                    let sid = required(p, "session_id")?;
                    let how = match p.get("after_message") {
                        Some(value) => pie_core::Inherit::Through(
                            serde_json::from_value(value.clone())
                                .map_err(|_| "after_message 必须是非负整数")?,
                        ),
                        None => pie_core::Inherit::Forked,
                    };
                    let live = sessions.get(sid);
                    let mut guard;
                    let mut stored;
                    let parent = if let Some(live) = live {
                        guard = live.idle()?;
                        &mut *guard
                    } else {
                        stored = self.load_stored(sid, config)?;
                        &mut stored.0
                    };
                    let child = parent
                        .fork(how, pie_core::Name::Chat)
                        .map_err(|e| e.to_string())?;
                    if live.is_none() {
                        self.notify_stored(
                            sid,
                            Topic::Forked,
                            json!({"child_id":child.session.header.id}),
                        );
                    }
                    (child, "fork")
                } else {
                    let path;
                    let (attach, mode) = if method == "session/resume" {
                        let sid = required(p, "session_id")?;
                        if let Some(live) = sessions.get(sid) {
                            let mut view = live.view.lock_ok();
                            view.attach(self.output.clone(), self.interactive, self.reasoning);
                            return Ok(Some(view.snapshot(client)));
                        }
                        path = self.stored_path(sid)?;
                        (pie_core::Attach::Saved(&path), "resume")
                    } else {
                        (pie_core::Attach::New, "new")
                    };
                    let llm = pie_core::llm::LlmClient::new(config).map_err(|e| e.to_string())?;
                    let session = attach.open(
                        pie_core::Host::Server,
                        config,
                        store,
                        llm,
                        opts.registry.clone(),
                    )?;
                    (session, mode)
                };
                let live = Live::open(
                    session,
                    self.output.clone(),
                    mode,
                    self.interactive,
                    self.reasoning,
                )?;
                if let Some(catalog) = &self.models {
                    let mut s = live.idle()?;
                    s.catalog(Some(catalog.clone()));
                    live.view.lock_ok().refresh(&s);
                }
                let state = live.view.lock_ok().snapshot(client);
                sessions.insert(state["session_id"].as_str().unwrap().into(), live);
                return Ok(Some(state));
            }
            "workspace/files" => {
                let root = if p.get("session_id").is_some() {
                    // Follow-up drafts can reference files while the turn owns Pie.
                    find(required(p, "session_id")?)?
                        .view
                        .lock_ok()
                        .cwd()
                        .ok_or("工作目录不可用")?
                        .into()
                } else {
                    config.effective_cwd()
                };
                let out = self.output.clone();
                let id = id.clone();
                self.closing
                    .spawn_blocking(move || out.ok(id, super::attachments::workspace(&root)));
                return Ok(None);
            }
            "attachment/upload" | "attachment/remove" | "attachment/preview" => {
                let sid = required(p, "session_id")?;
                let live = find(sid)?;
                let value = match method {
                    "attachment/upload" => self.uploads.upload(sid, p)?,
                    "attachment/remove" => {
                        self.uploads.remove(sid, required(p, "attachment_id")?)?;
                        json!({})
                    }
                    "attachment/preview" => {
                        let id = required(p, "attachment_id")?;
                        let dir = if p.get("target").is_some() {
                            let target = required(p, "target")?.trim_start_matches('/');
                            let dir = live
                                .view
                                .lock_ok()
                                .clients
                                .get(&client)
                                .ok_or("会话未打开")?
                                .task_images
                                .get(target)
                                .filter(|(_, ids)| ids.contains(id))
                                .map(|(dir, _)| dir.clone())
                                .ok_or("子任务没有该附件")?;
                            let dir = dir.canonicalize().map_err(|e| e.to_string())?;
                            let root = live.path.canonicalize().map_err(|e| e.to_string())?;
                            if !dir.starts_with(&root) || dir == root {
                                return Err("无效 agent 目录".into());
                            }
                            dir
                        } else {
                            if !id.starts_with("att_") && !live.view.lock_ok().has_attachment(id) {
                                return Err("当前会话没有该附件".into());
                            }
                            live.path.clone()
                        };
                        self.uploads.preview(
                            sid,
                            &store.session_files(&dir),
                            id,
                            p["offset"].as_u64().unwrap_or(0),
                        )?
                    }
                    _ => unreachable!(),
                };
                return Ok(Some(value));
            }
            "session/detach" => {
                let sid = required(p, "session_id")?;
                find(sid)?.view.lock_ok().detach(client);
                self.uploads.clear(sid);
                return Ok(Some(json!({})));
            }
            "session/close" => {
                find(required(p, "session_id")?)?;
                self.uploads.clear(required(p, "session_id")?);
                let live = sessions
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
            "account/balance" => {
                let client = find(required(p, "session_id")?)?.idle()?.llm.clone();
                let out = self.output.clone();
                let id = id.clone();
                self.closing.spawn(async move {
                    tokio::select! {
                        _ = out.stop.cancelled() => {},
                        result = client.balance() => match result {
                            Ok(balance) => out.ok(id,json!(balance)),
                            Err(e) => out.error(id,-32005,e.to_string()),
                        }
                    }
                });
                return Ok(None);
            }
            "model/list" => {
                if cfg!(any(target_os = "ios", target_os = "android")) && config.api_key.is_empty()
                {
                    return Ok(Some(json!({"models":[],"thinking_levels":{}})));
                }
                let client = pie_core::llm::LlmClient::new(config).map_err(|e| e.to_string())?;
                let out = self.output.clone();
                let id = id.clone();
                let cache = pie_core::ModelCatalog::default();
                self.models = Some(cache.clone());
                self.closing.spawn(async move {
                    tokio::select! {
                        _ = out.stop.cancelled() => {},
                        result = client.models() => match result {
                            Ok(infos) => {
                                let mut ids: Vec<_> = infos.iter().map(|m| m.id.clone()).collect();
                                ids.sort();
                                let levels: BTreeMap<_,_> = infos.iter().filter_map(|m| {
                                    let supported = &m.effort.as_ref()?.supported_levels;
                                    (!supported.is_empty()).then(|| (m.id.clone(), supported.clone()))
                                }).collect();
                                let _ = cache.set(infos);
                                out.ok(id,json!({"models":ids,"thinking_levels":levels}));
                            }
                            Err(e) => {
                                let _ = cache.set(Vec::new());
                                out.error(id,-32005,e)
                            }
                        }
                    }
                });
                return Ok(None);
            }
            _ => {}
        }
        use pie_core::TurnInput;
        if matches!(method, "turn/steer" | "turn/queue") {
            use pie_core::config::FollowUpMode;
            let sid = required(p, "session_id")?;
            let live = find(sid)?;
            let turn = required(p, "turn_id")?;
            let mode = if method == "turn/steer" {
                FollowUpMode::Steer
            } else {
                FollowUpMode::Queue
            };
            let text = p["input"].as_str().ok_or("需要 input")?;
            let files = self.uploads.take(sid, p)?;
            let input_id = live
                .follow_up
                .submit(Some(turn), mode, text.to_owned(), files)?;
            return Ok(Some(json!({"input_id":input_id})));
        }
        if method == "turn/start" {
            let sid = required(p, "session_id")?;
            let live = find(sid)?;
            let text = p["input"].as_str().ok_or("需要 input")?;
            drop(live.idle()?);
            let files = self.uploads.take(sid, p)?;
            if files.is_empty() && text.trim().is_empty() {
                return Err("缺少输入或附件".into());
            }
            live.start(
                self.output.clone(),
                id.clone(),
                Some(TurnInput::User(text.to_owned(), files)),
                opts.max_steps,
                opts.stream,
            )?;
            return Ok(None);
        }
        let live = || find(required(p, "session_id")?);
        let value = match method {
            "session/state" | "session/history" => {
                // 快照和入队共享投影锁，两个 delta 不能跨过这个响应合并。
                let v = live()?.view.lock_ok();
                let snapshot = if method == "session/history" {
                    v.history(client)
                } else if p["include_history"] == true {
                    v.snapshot_with_history(client)
                } else {
                    v.snapshot(client)
                };
                self.output.ok(id.clone(), snapshot);
                return Ok(None);
            }
            "tool/list" => live()?.view.lock_ok().snapshot(client)["tools"].clone(),
            "event/subscribe" | "event/unsubscribe" => {
                let filters: Vec<String> =
                    serde_json::from_value(p["events"].clone()).map_err(|_| "需要 events 数组")?;
                if filters
                    .iter()
                    .any(|s| !Topic::public().any(|t| t.matches(s)))
                {
                    return Err("未知事件名".into());
                }
                let mut view = live()?.view.lock_ok();
                let seq = view.seq;
                let v = view.clients.get_mut(&client).ok_or("会话未打开")?;
                if let Some(w) = p.get("coalesce_ms") {
                    v.window = w
                        .as_u64()
                        .filter(|n| *n <= 1000)
                        .ok_or("coalesce_ms 应为 0..1000")?;
                }
                if method == "event/subscribe" {
                    v.filters = filters.into_iter().collect()
                } else {
                    v.filters = Topic::public()
                        .filter(|t| {
                            v.filters.iter().any(|f| t.matches(f))
                                && !filters.iter().any(|f| t.matches(f))
                        })
                        .map(|t| t.name().to_owned())
                        .collect();
                }
                json!({"seq":seq,"events":v.filters,"coalesce_ms":v.window})
            }
            "turn/dequeue" => {
                live()?.follow_up.remove(required(p, "input_id")?)?;
                json!({"removed":true})
            }
            "turn/retry" | "turn/resume" => {
                let start = (method == "turn/retry").then_some(TurnInput::Retry);
                live()?.start(
                    self.output.clone(),
                    id.clone(),
                    start,
                    opts.max_steps,
                    opts.stream,
                )?;
                return Ok(None);
            }
            "turn/cancel" => {
                let live = live()?;
                let mut v = live.view.lock_ok();
                if v.turn.as_deref() != Some(required(p, "turn_id")?) || v.done.is_some() {
                    return Err("过期的 turn_id".into());
                }
                live.cancel.cancel();
                v.dismiss();
                json!({"accepted":true})
            }
            "session/usage" => json!({"report": pie_core::commands::status(&*live()?.idle()?)}),
            "task/create" => live()?.create_task(config, store, p)?,
            "task/info" | "task/history" => {
                let path = live()?.path.clone();
                let view = live()?.view.clone();
                let history = method == "task/history";
                if history {
                    required(p, "target")?;
                }
                let (out, id, params, reasoning) =
                    (self.output.clone(), id.clone(), p.clone(), self.reasoning);
                self.closing.spawn_blocking(move || {
                    match Live::inspect(&view, client, &path, history, &params, reasoning) {
                        Ok(data) => out.ok(id, data),
                        Err(e) => out.error(id, -32602, e),
                    }
                });
                return Ok(None);
            }
            "task/cancel" | "task/exit" if p.get("target").is_some() => {
                live()?.control(method, p, required(p, "target")?)?
            }
            "inbox/send" if p.get("target").is_some() => live()?.deliver(
                config,
                store,
                p,
                required(p, "target")?,
                required(p, "input")?,
            )?,
            "task/list" | "task/exit" | "task/cancel" => {
                live()?.task(method, p["task_id"].as_str())?
            }
            "inbox/send" => {
                let from = pie_core::frontend::Source {
                    session: "client".to_string(),
                    name: None,
                };
                let msg = pie_core::llm::Message::user(required(p, "input")?);
                json!({"id":live()?.inbox.push(from,vec![msg]).map_err(|e|e.to_string())?})
            }
            "context/compact" | "model/set" | "thinking/set" | "context/clear" | "command/run" => {
                let mut s = live()?.idle()?;
                let command = method == "command/run";
                let op = if command {
                    s.registry
                        .command(required(p, "input")?)?
                        .ok_or("未知命令")?
                } else {
                    pie_core::Op::parse(method, p.clone())?
                };
                let view = live()?.view.clone();
                let models = self.models.clone();
                let out = self.output.clone();
                let id = id.clone();
                let save = op.method == "context/clear";
                let model = op.method == "model/set";
                let compact = op.method == "context/compact";
                if compact || save || command {
                    s.cancel.reset();
                }
                self.closing.spawn(async move {
                    let result = async {
                        let before = s.session.compactions().len();
                        let output=s.apply(op).await.map_err(|e| e.to_string())?;
                        let folded = s
                            .session
                            .compactions()
                            .get(before)
                            .map(|e| e.folded)
                            .unwrap_or(0);
                        if model && let Some(catalog) = models {
                            s.catalog(Some(catalog));
                        }
                        if folded > 0 {
                            s.save()?;
                        }
                        let mut v = view.lock_ok();
                        v.refresh(&s);
                        let mut snapshot = v.snapshot(client);
                        if command {
                            snapshot["output"]=json!({"content":output.content,"text":output.to_text(),"status":output.status.label()});
                        }
                        if save || compact {
                            snapshot["folded"] = json!(folded);
                        }
                        Ok::<_, String>(snapshot)
                    }
                    .await;
                    drop(s);
                    match result {
                        Ok(snapshot) => out.ok(id, snapshot),
                        Err(e) => out.error(id, -32005, e),
                    }
                });
                return Ok(None);
            }
            "session/save" | "cwd/set" => {
                let mut s = live()?.idle()?;
                match method {
                    "session/save" => s.save()?,
                    "cwd/set" => {
                        let dir = s
                            .config
                            .effective_cwd()
                            .join(pie_core::storage::expand_tilde(required(p, "cwd")?));
                        if !dir.is_dir() {
                            return Err("目录不存在".into());
                        }
                        s.cwd(&dir, pie_core::SystemSync::Full);
                        s.save()?
                    }
                    _ => unreachable!(),
                }
                let mut v = live()?.view.lock_ok();
                v.refresh(&s);
                v.snapshot(client)
            }
            _ => return Err("未知方法".into()),
        };
        Ok(Some(value))
    }
    fn notify_stored(&self, sid: &str, topic: Topic, mut params: Value) {
        params["session_id"] = json!(sid);
        params["seq"] = json!(0);
        self.output
            .send(json!({"jsonrpc":"2.0","method":topic.name(),"params":params}));
    }

    fn stored_path(&self, sid: &str) -> Result<std::path::PathBuf, String> {
        pie_core::cli::list_sessions(&self.options.storage, None, false)
            .into_iter()
            .find(|row| row.id == sid)
            .map(|row| row.path)
            .ok_or_else(|| "会话不存在".to_owned())
    }

    // Sidebar actions need a consistent journal, without publishing a running
    // session or holding its lease after the action completes.
    fn load_stored(
        &self,
        sid: &str,
        config: &pie_core::config::Config,
    ) -> Result<(pie_core::Pie, pie_core::session::Lease), String> {
        let path = self.stored_path(sid)?;
        let lease = pie_core::session::Session::acquire_lease(&path)?;
        let opts = &self.options;
        let llm = pie_core::llm::LlmClient::new(config).map_err(|e| e.to_string())?;
        let s = pie_core::Attach::Saved(&path).open(
            pie_core::Host::Detached,
            config,
            &opts.storage,
            llm,
            opts.registry.clone(),
        )?;
        Ok((s, lease))
    }

    pub async fn shutdown(mut self) {
        self.output.stop.cancel();
        for live in self.options.runtime.lock_ok().sessions.values() {
            live.view.lock_ok().detach(self.output.id);
        }
        while self.closing.join_next().await.is_some() {}
    }
}
