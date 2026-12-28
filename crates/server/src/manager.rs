use super::{
    Options, Output, Value,
    events::{Accepting, View},
    json,
};
use pie_core::{
    cancel::Cancel,
    event::{Subscription, Topic},
    frontend::LockExt,
    llm::{LlmClient, Message, RequestOptions},
    session::{FollowUp, InputFile, PendingInput, Session},
    tools::task,
};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

pub(super) enum Start {
    User(String, Vec<InputFile>),
    Retry,
    Resume,
    Queued(PendingInput),
}

pub(super) struct Live {
    pub follow_up: FollowUp,
    session: Arc<AsyncMutex<Session>>,
    pub path: PathBuf,
    pub view: Arc<Mutex<View>>,
    pub cancel: Cancel,
    pub inbox: pie_core::frontend::Inbox,
    tasks: Arc<task::Tasks>,
    children: PathBuf,
    _subscription: Subscription,
}

impl Live {
    pub fn open(
        opts: &Options,
        out: Output,
        path: PathBuf,
        mode: &str,
        interactive: bool,
        reasoning: bool,
        parent: Option<(&Session, &[Message])>,
    ) -> Result<Self, String> {
        let id = path.file_name().unwrap().to_string_lossy().to_string();
        let lease = Session::acquire_lease(&path)?;
        let llm = LlmClient::new(&opts.config).map_err(|e| e.to_string())?;
        let mut s = if mode == "resume" {
            Session::load_with_saved_cwd(&path, &opts.config, llm, opts.registry.clone())?
        } else {
            let mut config = opts.config.clone();
            if let Some((source, _)) = parent {
                config.cwd = Some(source.effective_cwd());
            }
            Session::new(&config, Some(&path), llm, opts.registry.clone())
        };
        if let Some((_, history)) = parent {
            s.fork_delta(history, None);
        }
        // Inline protects the shared server PID from task/cancel and task/exit.
        s.announce_child(lease)?;
        let view = Arc::new(Mutex::new(View::new(
            id.clone(),
            out,
            interactive,
            reasoning,
        )));
        view.lock_ok().refresh(&s);
        let sink = Arc::downgrade(&view);
        s.install_ui(move |m| {
            if let Some(sink) = sink.upgrade() {
                sink.lock_ok().ui(m)
            }
        });
        let sink = view.clone();
        let cancel = s.cancel_handle();
        let halt = cancel.clone();
        let sub = s.bus_handle().sink("*", move |fact| {
            let mut v = sink.lock_ok();
            v.fact(fact);
            if fact.topic == Topic::TurnStarted && v.closing {
                halt.cancel()
            }
        })?;
        if let Some((p, _)) = parent {
            p.bus_handle().session_forked(&id);
        }
        s.bus_handle().session_opened(mode);
        let tasks = s.state.get_or_init(task::Tasks::default);
        Ok(Self {
            view,
            cancel,
            inbox: s.inbox_handle(),
            follow_up: s.follow_up.clone(),
            tasks,
            children: task::ledger_root(&path),
            path,
            session: Arc::new(AsyncMutex::new(s)),
            _subscription: sub,
        })
    }
    pub fn idle(&self) -> Result<OwnedMutexGuard<Session>, String> {
        self.session
            .clone()
            .try_lock_owned()
            .map_err(|_| "busy".to_owned())
    }
    pub fn idle_for_delete(&self) -> Result<OwnedMutexGuard<Session>, String> {
        let guard = self.idle()?;
        // 排队中和刚启动的任务可能还没在磁盘上登记。
        if self.tasks.has_unfinished() {
            return Err("busy".into());
        }
        Ok(guard)
    }
    pub fn start(
        &self,
        id: Value,
        mut input: Start,
        steps: Option<usize>,
        stream: bool,
    ) -> Result<(), String> {
        let mut s = self.idle()?;
        if matches!(input, Start::Resume) {
            input = Start::Queued(self.follow_up.next_turn(true).ok_or("没有待处理消息")?);
        }
        self.view.lock_ok().accepting = Some(Accepting::Request(id));
        let view = self.view.clone();
        tokio::task::spawn_blocking(move || {
            loop {
                let options = RequestOptions::default().with_stream(Some(stream));
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    tokio::runtime::Handle::current().block_on(async {
                        match input {
                            Start::User(t, files) => {
                                s.turn_with_files(&t, files, steps, options).await
                            }
                            Start::Queued(item) => s.run_queued(item, steps, options).await,
                            Start::Resume => unreachable!(),
                            Start::Retry => s.retry(steps, None, options).await,
                        }
                    })
                }));
                let error = match result {
                    Ok(r) => r.err().map(|e| e.to_string()),
                    Err(_) => Some("回合异常终止".into()),
                };
                let mut v = view.lock_ok();
                v.refresh(&s);
                // 保持 Session 的独占权，直到队列耗尽。每条排队输入拥有完整的回合事件。
                if !v.closing
                    && error.is_none()
                    && !s.cancel_handle().is_cancelled()
                    && let Some(item) = s.follow_up.next_turn(false)
                {
                    v.finish(None);
                    v.accepting = Some(Accepting::Queued);
                    input = Start::Queued(item);
                    continue;
                }
                drop(s);
                v.finish(error);
                break;
            }
        });
        Ok(())
    }

    pub fn task(&self, method: &str, id: Option<&str>) -> Result<Value, String> {
        if method == "task/list" {
            let rows = task::collect(&self.tasks, &self.children, false)
                .into_iter()
                .map(|r| {
                    json!({"id":r.id,"full":r.full,"state":r.state,"secs":r.secs,
                    "source":r.src,"what":r.what,"recent":r.recent})
                })
                .collect::<Vec<_>>();
            return Ok(json!({"tasks":rows}));
        }
        let id = id
            .filter(|k| !k.is_empty() && !k.starts_with('.') && !k.contains(['/', '\\']))
            .ok_or("需要直属 task_id")?;
        let ids = [id.to_string()];
        let result = if method == "task/cancel" {
            task::cancel_many(&ids, &self.tasks, &self.children)
        } else {
            task::exit_many(&ids, &self.tasks, &self.children)
        };
        result
            .map(|r| json!({"text":r.body.content,"status":r.status.label()}))
            .map_err(|e| e.to_string())
    }

    pub fn create_task(
        &self,
        config: &pie_core::config::Config,
        p: &Value,
    ) -> Result<Value, String> {
        let (args, text, rejected) =
            pie_core::commands::split_knobs(p["arguments"].as_str().unwrap_or(""));
        let option = |key: &str| {
            p[key]
                .as_str()
                .map(str::to_owned)
                .or_else(|| args.get(key).cloned())
        };
        let mode = option("mode").unwrap_or_else(|| "once".into());
        let spec = task::Spawn {
            text: p["input"].as_str().unwrap_or(text).to_owned(),
            name: option("name"),
            tools: option("tools"),
            agent: option("agent"),
            mode,
            workspace: self.view.lock_ok().snapshot()["cwd"]
                .as_str()
                .map(str::to_owned),
            pie: None,
            max_workers: None,
            system: None,
            config: None,
            parent: String::new(),
        };
        let result = task::spawn(
            &config.storage,
            Some(config),
            &self.tasks,
            &self.children,
            spec,
        )?;
        Ok(json!({"text":result,"unrecognized_option":rejected}))
    }

    // RPC targets are scoped to the open session, even for absolute names and globs.
    fn targets(
        path: &std::path::Path,
        p: &Value,
        target: &str,
    ) -> Result<Vec<pie_core::frontend::tree::Node>, String> {
        use pie_core::frontend::tree;
        let sessions = path.parent().ok_or("无效会话目录")?;
        let nodes = tree::whole(sessions, path);
        let root = tree::logical_id(sessions, path);
        let me = p["relative_to"].as_str().unwrap_or(&root);
        if !nodes.iter().any(|n| n.full == me) {
            return Err("当前 agent 已不存在".into());
        }
        if let Some(path) = target.trim().strip_prefix('/') {
            let first = path.split('/').next().unwrap_or_default();
            if !first.is_empty() && first != "main" && first != root {
                return Err("只能操作本会话的 agent".into());
            }
        }
        let hits = if target.trim().is_empty() {
            nodes
        } else {
            tree::resolve(&nodes, sessions, me, target)?
        };
        let root = path.canonicalize().map_err(|e| e.to_string())?;
        for n in &hits {
            if !n.is_root
                && !n
                    .dir
                    .canonicalize()
                    .map_err(|e| e.to_string())?
                    .starts_with(&root)
            {
                return Err("无效 agent 目录".into());
            }
        }
        Ok(hits)
    }

    pub fn inspect(
        view: &Mutex<View>,
        path: &std::path::Path,
        history: bool,
        p: &Value,
        reasoning: bool,
    ) -> Result<Value, String> {
        let hits = Self::targets(path, p, p["target"].as_str().unwrap_or(""))?;
        if history {
            let [agent] = hits.as_slice() else {
                return Err("请选择一个 agent".into());
            };
            if agent.is_root {
                return Err("主会话请使用 session/history".into());
            }
            let path = agent.dir.join(pie_core::entry::FILE);
            // Session journals are append-only. Don't replay or transfer an unchanged trace.
            let len = path.metadata().map_err(|e| e.to_string())?.len();
            if p["version"].as_u64() == Some(len) {
                return Ok(json!({"full":agent.full,"version":len,"alive":agent.alive()}));
            }
            let log = pie_core::entry::read(&path)?;
            let messages: Vec<_> = pie_core::session::Session::history_from_log(&agent.dir, &log)?
                .iter()
                .filter_map(pie_core::session::visible_message)
                .map(|mut m| {
                    super::events::gate_reasoning(reasoning, &mut m);
                    m
                })
                .collect();
            let ids = messages
                .iter()
                .filter_map(|m| m["attachments"].as_array())
                .flatten()
                .filter_map(|a| a["id"].as_str())
                .filter(|id| id.starts_with("file-"))
                .map(str::to_owned)
                .collect();
            view.lock_ok()
                .task_images
                .insert(agent.full.clone(), (agent.dir.clone(), ids));
            return Ok(
                json!({"full":agent.full,"version":len,"messages":messages,"alive":agent.alive()}),
            );
        }
        let agents: Vec<_> = hits
            .iter()
            .map(|n| {
                json!({
                    "id":if n.is_root {"main"} else {&n.short},"full":n.full,"parent":n.parent,
                    "mode":n.rt.mode,"what":n.rt.what,"alive":n.alive(),"idle":n.idle,
                    "agent":n.rt.agent,"tools":n.rt.tools,"started_ms":n.rt.started_ms,
                })
            })
            .collect();
        Ok(json!({"agents":agents}))
    }

    // A grandchild may have the same name as a direct child. Only use the in-memory
    // pool for direct children. For descendants address their exact parent's ledger.
    fn pool(
        &self,
        n: &pie_core::frontend::tree::Node,
    ) -> Result<(Arc<task::Tasks>, PathBuf), String> {
        let parent = n.dir.parent().ok_or("无效 agent 目录")?;
        if n.is_root || parent.file_name().and_then(|v| v.to_str()) != Some("children") {
            return Err("请选择子 agent".into());
        }
        let tasks = if parent == self.children {
            self.tasks.clone()
        } else {
            Arc::default()
        };
        Ok((tasks, parent.to_owned()))
    }

    pub fn control(&self, method: &str, p: &Value, target: &str) -> Result<Value, String> {
        // Queued children don't have a journal yet. Direct ids can still leave the queue.
        if !target.contains(['/', '*', '?'])
            && target != "main"
            && p["relative_to"].is_null()
            && self.tasks.taken(target)
        {
            return self.task(method, Some(target));
        }
        let hits = Self::targets(&self.path, p, target)?;
        if hits.iter().any(|n| n.is_root) {
            return Err("主会话请使用 turn/cancel 或 session/close".into());
        }
        let mut lines = Vec::new();
        let mut status = "success";
        for n in hits {
            let (tasks, children) = self.pool(&n)?;
            let ids = [n.name];
            let result = if method == "task/cancel" {
                task::cancel_many(&ids, &tasks, &children)
            } else {
                task::exit_many(&ids, &tasks, &children)
            }
            .map_err(|e| e.to_string())?;
            if result.status.label() != "success" {
                status = "failed";
            }
            lines.push(result.body.content);
        }
        Ok(json!({"text":lines.join("\n"),"status":status}))
    }

    pub fn deliver(
        &self,
        config: &pie_core::config::Config,
        p: &Value,
        target: &str,
        input: &str,
    ) -> Result<Value, String> {
        let hits = Self::targets(&self.path, p, target)?;
        let [n] = hits.as_slice() else {
            return Err("只能向一个 agent 递话".into());
        };
        let (tasks, children) = self.pool(n)?;
        if children != self.children && !n.alive() {
            return Err("已结束的下级任务需要由直属父 agent 重启".into());
        }
        let host = task::Host {
            storage: &config.storage,
            config: Some(config),
        };
        let sent = task::send_to(
            &n.name,
            input,
            &self.path,
            host,
            &tasks,
            &children,
            children == self.children,
            None,
        )?;
        Ok(json!({"text":sent.message,"resumed":sent.resumed,"input_id":sent.input_id}))
    }

    pub fn stop(&self) {
        let mut v = self.view.lock_ok();
        v.closing = true;
        self.cancel.cancel();
        v.dismiss();
    }

    pub async fn close(self) -> Result<(), String> {
        self.stop();
        let mut s = self.session.lock().await;
        let result = s.save();
        drop(s);
        drop(self.session);
        result
    }
}
