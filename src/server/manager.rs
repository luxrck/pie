use super::{Options, Output, Value, events::View, json};
use crate::{
    cancel::Cancel,
    event::{Subscription, Topic},
    llm::{LlmClient, RequestOptions},
    session::Session,
    sync::LockExt,
    tools::task,
};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

pub(super) struct Live {
    session: Arc<AsyncMutex<Session>>,
    pub view: Arc<Mutex<View>>,
    pub cancel: Cancel,
    pub inbox: crate::inbox::Inbox,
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
        parent: Option<&mut Session>,
    ) -> Result<Self, String> {
        let id = path.file_name().unwrap().to_string_lossy().to_string();
        let lease = Session::acquire_lease(&path)?;
        let llm = LlmClient::new(&opts.config).map_err(|e| e.to_string())?;
        let mut s = if mode == "resume" {
            Session::load(&path, &opts.config, llm, opts.registry.clone())?
        } else {
            Session::new(&opts.config, Some(&path), llm, opts.registry.clone())
        };
        if let Some(p) = parent.as_ref() {
            s.fork_delta(&p.history_arc(), None);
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
        let sub = s.observe("*", move |fact| {
            let mut v = sink.lock_ok();
            v.fact(fact);
            if fact.topic == Topic::TurnStarted && v.closing {
                halt.cancel()
            }
        })?;
        if let Some(p) = parent {
            p.bus_handle()
                .emit(Topic::Forked, || json!({"child_id":id}));
        }
        s.bus_handle().emit(Topic::Opened, || json!({"mode":mode}));
        let tasks = s.state.get_or_init(task::Tasks::default);
        Ok(Self {
            view,
            cancel,
            inbox: s.inbox_handle(),
            tasks,
            children: task::ledger_root(&path),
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
    pub fn start(
        &self,
        id: Value,
        input: Option<String>,
        steps: Option<usize>,
        stream: bool,
    ) -> Result<(), String> {
        let mut s = self.idle()?;
        self.view.lock_ok().accepting = Some(id);
        let view = self.view.clone();
        tokio::task::spawn_blocking(move || {
            let options = RequestOptions::default().with_stream(Some(stream));
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                tokio::runtime::Handle::current().block_on(async {
                    match input {
                        Some(t) => s.aturn(&t, steps, None, options).await,
                        None => s.retry(steps, None, options).await,
                    }
                })
            }));
            let error = match result {
                Ok(r) => r.err().map(|e| e.to_string()),
                Err(_) => Some("回合异常终止".into()),
            };
            let mut v = view.lock_ok();
            v.refresh(&s);
            drop(s);
            v.finish(error);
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
