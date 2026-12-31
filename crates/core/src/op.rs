//! Host operations. Session mutations run at a batch boundary, UI replies and cancellation
//! must not wait for the session lock. No RPC envelope or routing information lives here.
use crate::{
    Ctx,
    sync::LockExt,
    ui::{self, Ask, Choice, Msg, Notice, TabLine, TabOp},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

fn visible() -> bool {
    true
}
fn extension() -> String {
    "extension".into()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "method", content = "params")]
pub(crate) enum Builtin {
    #[serde(rename = "turn/cancel")]
    Cancel,
    #[serde(rename = "model/set")]
    SetModel { model: String },
    #[serde(rename = "thinking/set")]
    SetThinking { thinking: String },
    #[serde(rename = "context/compact")]
    Compact,
    #[serde(rename = "context/clear")]
    Clear,
    #[serde(rename = "context/inject")]
    Inject {
        #[serde(default = "extension")]
        source: String,
        text: String,
        #[serde(default = "visible")]
        display: bool,
    },
    #[serde(rename = "inbox/send")]
    Send { target: String, input: String },
    #[serde(rename = "ui/confirm")]
    Confirm {
        prompt: String,
        message: Option<String>,
    },
    #[serde(rename = "ui/input")]
    Input {
        prompt: String,
        placeholder: Option<String>,
        #[serde(default)]
        secret: bool,
    },
    #[serde(rename = "ui/select")]
    Select {
        prompt: String,
        options: Vec<Choice>,
    },
    #[serde(rename = "ui/status")]
    Status { key: String, text: Option<String> },
    #[serde(rename = "ui/progress")]
    Progress { key: String, text: Option<String> },
    #[serde(rename = "ui/notify")]
    Notify { text: String },
    #[serde(rename = "tab/open")]
    TabOpen { id: String, label: String },
    #[serde(rename = "tab/update")]
    TabUpdate { id: String, lines: Vec<TabLine> },
    #[serde(rename = "tab/focus")]
    TabFocus { id: String },
    #[serde(rename = "tab/close")]
    TabClose { id: String },
}

impl Builtin {
    /// Transport adapters extract session and turn identifiers before dispatch.
    pub fn parse(method: &str, params: Value) -> Result<Self, String> {
        let params = match method {
            "context/compact" | "context/clear" if params.get("mode").is_some() => {
                return Err(format!("{method} 不接受 mode"));
            }
            "context/compact" | "context/clear" | "turn/cancel" => Value::Null,
            _ => params,
        };
        let op: Self = serde_json::from_value(serde_json::json!({"method":method,"params":params}))
            .map_err(|e| format!("{method}: {e}"))?;
        op.validate()?;
        Ok(op)
    }
    pub(crate) fn validate(&self) -> Result<(), String> {
        match self {
            Self::SetModel { model } if model.trim().is_empty() => Err("缺少 model".into()),
            Self::SetThinking { thinking } if thinking.trim().is_empty() => {
                Err("缺少 thinking".into())
            }
            Self::Send { target, input } if target.trim().is_empty() || input.trim().is_empty() => {
                Err("缺少 target 或 input".into())
            }
            Self::Inject { text, .. } if text.trim().is_empty() => Err("缺少 text".into()),
            Self::TabOpen { label, .. } if !(1..=2).contains(&label.chars().count()) => {
                Err("tab label 只能是 1~2 个字符".into())
            }
            _ => Ok(()),
        }
    }
}

use crate::{Handler, OpError, OpResult, Output};
use tokio::sync::oneshot;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Op {
    pub method: String,
    #[serde(default = "empty_params")]
    pub params: Value,
}
fn empty_params() -> Value {
    serde_json::json!({})
}
impl Op {
    pub fn parse(method: &str, params: Value) -> Result<Self, String> {
        if !method.split('/').all(crate::tools::valid_tool_name) || !params.is_object() {
            return Err(format!("无效操作或参数: {method}"));
        }
        if CORE.iter().any(|(name, _)| *name == method) {
            Builtin::parse(method, params.clone())?;
        }
        Ok(Self {
            method: method.into(),
            params,
        })
    }
}

#[derive(Debug)]
pub(crate) struct Request {
    pub id: u64,
    pub op: Op,
    pub owner: String,
    pub origin: &'static str,
    pub reply: Option<oneshot::Sender<OpResult>>,
}
#[derive(Debug)]
pub struct Receipt {
    pub id: u64,
    completion: Completion,
}
#[derive(Debug)]
enum Completion {
    Ready(Output),
    Pending(oneshot::Receiver<OpResult>),
    Deferred,
}
impl Receipt {
    pub fn state(&self) -> &'static str {
        match self.completion {
            Completion::Ready(_) => "applied",
            Completion::Pending(_) => "pending",
            Completion::Deferred => "queued",
        }
    }
    pub fn ready(&self) -> Option<&Output> {
        if let Completion::Ready(value) = &self.completion {
            Some(value)
        } else {
            None
        }
    }
}
impl Future for Receipt {
    type Output = OpResult;
    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<OpResult> {
        use std::task::Poll;
        match &mut self.completion {
            Completion::Ready(value) => Poll::Ready(Ok(std::mem::take(value))),
            Completion::Pending(rx) => std::pin::Pin::new(rx)
                .poll(cx)
                .map(|r| r.unwrap_or_else(|_| Err(OpError("操作已关闭".into())))),
            Completion::Deferred => Poll::Ready(Err(OpError(
                "操作已排队，当前回调不能等待执行结果，无需重复提交".into(),
            ))),
        }
    }
}
impl From<String> for OpError {
    fn from(reason: String) -> Self {
        Self(reason)
    }
}
impl From<&str> for OpError {
    fn from(reason: &str) -> Self {
        Self(reason.into())
    }
}

impl Ctx {
    /// External clients can wake an idle owner. In-turn snapshots never wait for a Pie lock.
    pub async fn client(pie: &std::sync::Arc<tokio::sync::Mutex<crate::Pie>>) -> Self {
        let mut ctx = pie.lock().await.ctx();
        ctx.driver = Some(std::sync::Arc::downgrade(pie));
        ctx
    }
    pub fn submit(&self, method: &str, params: Value) -> Result<Receipt, String> {
        self.submit_with(method, params, std::convert::identity)
    }

    /// Allow bindings to carry task-local context across the nested task boundary.
    pub fn submit_with<F: Future<Output = ()> + Send + 'static>(
        &self,
        method: &str,
        params: Value,
        scope: impl FnOnce(futures_util::future::BoxFuture<'static, ()>) -> F,
    ) -> Result<Receipt, String> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let op = Op::parse(method, params)?;
        let reg = self.tools.as_ref().and_then(|r| r.operation(method));
        let core = CORE.iter().find(|(n, _)| *n == method);
        if !self.session.path.as_os_str().is_empty()
            && self.pending_ops.strong_count() == 0
            && self.tools.is_some()
        {
            return Err("会话已关闭".into());
        }
        let completion = if let Some((_, host)) = core {
            let builtin = Builtin::parse(method, op.params.clone())?;
            if !host {
                Completion::Ready(self.immediate(builtin)?)
            } else {
                let queue = self.pending_ops.upgrade().ok_or("没有可用的会话")?;
                let driver = self.driver.as_ref().and_then(|w| w.upgrade());
                let (reply, completion) = if driver.is_some() {
                    let (tx, rx) = oneshot::channel();
                    (Some(tx), Completion::Pending(rx))
                } else {
                    (None, Completion::Deferred)
                };
                let wake = driver
                    .map(|p| {
                        tokio::runtime::Handle::try_current()
                            .map(|rt| (rt, p))
                            .map_err(|_| "没有异步运行时")
                    })
                    .transpose()?;
                let mut pending = queue.lock_ok();
                if pending.len() >= 256 {
                    return Err("操作队列已满".into());
                }
                pending.push(Request {
                    id,
                    op,
                    owner: self.owner.clone(),
                    origin: self.call.origin,
                    reply,
                });
                drop(pending);
                if let Some((runtime, pie)) = wake {
                    runtime.spawn(async move {
                        pie.lock().await.drain().await;
                    });
                }
                completion
            }
        } else {
            let reg = reg.ok_or_else(|| format!("未知操作: {method}"))?;
            if !matches!(reg.definition.handler, Handler::Context(_)) {
                return Err("操作没有执行权限".into());
            }
            if self.stack.iter().any(|name| name == method)
                || self.stack.len() >= crate::tools::MAX_TOOL_DEPTH as usize
            {
                return Err(format!("递归操作: {method}"));
            }
            let mut ctx = self.clone().nested();
            ctx.driver = None;
            ctx.call.origin = "extension";
            let registry = self.tools.clone().unwrap();
            let (tx, rx) = oneshot::channel();
            tokio::runtime::Handle::try_current()
                .map_err(|_| "没有异步运行时")?
                .spawn(scope(Box::pin(async move {
                    let reg = registry.operation(&op.method).unwrap();
                    let closed = ctx.closed.clone();
                    let run = registry.invoke(reg, &op.params, ctx);
                    let output = if let Some(signal) = closed {
                        tokio::select! {
                            biased;
                            _ = signal.cancelled() => Err("会话已关闭".into()),
                            result = run => result,
                        }
                    } else {
                        run.await
                    };
                    let _ = tx.send(output);
                })));
            Completion::Pending(rx)
        };
        Ok(Receipt { id, completion })
    }
    pub(crate) fn immediate(&self, op: Builtin) -> Result<Output, String> {
        op.validate()?;
        let owner = if self.call.name.is_empty() {
            "extension"
        } else {
            &self.call.name
        };
        let send = |msg| {
            self.ui
                .send(msg)
                .then_some(Output::default())
                .ok_or_else(|| "没有可用的 UI".to_owned())
        };
        let tab = |id: &str, op| {
            send(Msg::Tab {
                key: ui::tab_key(owner, id),
                op,
            })
        };
        let ask = |q| {
            ui::ask_on(&self.ui, q, self.cancel.as_ref())
                .map(Output::text)
                .map_err(|e| e.to_string())
        };
        match op {
            Builtin::Cancel => {
                self.cancel.as_ref().ok_or("没有可用的会话")?.cancel();
                Ok(Output::default())
            }
            Builtin::Confirm { prompt, message } => {
                ask(Ask::confirm(owner, prompt).detail(message))
            }
            Builtin::Input {
                prompt,
                secret,
                placeholder,
            } => ask(Ask::input(owner, prompt, secret).detail(placeholder)),
            Builtin::Select { prompt, options } => ask(Ask::select(owner, prompt, options)),
            Builtin::Status { key, text } => send(Msg::Status {
                key: ui::status_key(owner, &key),
                text,
            }),
            Builtin::Progress { key, text } => send(Msg::Notice(Notice::Progress {
                key: ui::status_key(owner, &key),
                text,
                retry: None,
            })),
            Builtin::Notify { text } => send(Msg::Notify { text }),
            Builtin::TabOpen { id, label } => tab(&id, TabOp::Open { label }),
            Builtin::TabUpdate { id, lines } => tab(&id, TabOp::Push { lines }),
            Builtin::TabFocus { id } => tab(&id, TabOp::Focus),
            Builtin::TabClose { id } => tab(&id, TabOp::Close),
            _ => Err("操作需要宿主执行".into()),
        }
    }
    pub fn confirm(&self, prompt: impl Into<String>) -> Result<bool, String> {
        self.immediate(Builtin::Confirm {
            prompt: prompt.into(),
            message: None,
        })?
        .body()
        .parse()
        .map_err(|_| "无效的确认回执".into())
    }
}

pub(crate) fn reserved(name: &str) -> bool {
    crate::event::Topic::ALL
        .iter()
        .any(|t| t.name().split_once("/").unwrap().0 == name)
        || matches!(
            name,
            "core"
                | "turn"
                | "model"
                | "thinking"
                | "context"
                | "inbox"
                | "ui"
                | "tab"
                | "session"
                | "input"
                | "step"
                | "message"
                | "tool"
                | "usage"
                | "task"
                | "reasoning"
                | "system"
        )
}

pub(crate) const CORE: &[(&str, bool)] = &[
    ("turn/cancel", false),
    ("model/set", true),
    ("thinking/set", true),
    ("context/compact", true),
    ("context/clear", true),
    ("context/inject", true),
    ("inbox/send", true),
    ("ui/confirm", false),
    ("ui/input", false),
    ("ui/select", false),
    ("ui/status", false),
    ("ui/progress", false),
    ("ui/notify", false),
    ("tab/open", false),
    ("tab/update", false),
    ("tab/focus", false),
    ("tab/close", false),
];

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn core_operations_validate_before_accepting() {
        let mut r = crate::Registry::default();
        r.install_core().unwrap();
        assert_eq!(r.operations().count(), 17);
        for &(method, _) in CORE {
            assert!(r.operation(method).is_some());
        }
        assert!(Op::parse("context/compact", json!({"mode":"tools"})).is_err());
        assert!(Op::parse("model/set", json!({"model":" "})).is_err());
        assert!(Op::parse("tab/open", json!({"id":"b","label":"long"})).is_err());
        let ctx = Ctx::default().in_session(std::path::Path::new("detached"));
        assert!(ctx.submit("context/clear", json!({})).is_err());
    }
    #[test]
    fn immediate_ui_is_scoped() {
        let mut ctx = Ctx::default();
        ctx.call.name = "example".into();
        let (tx, rx) = std::sync::mpsc::channel();
        ctx.ui.install(move |msg| match msg {
            Msg::Ask { ask, reply } => {
                assert_eq!(ask.from, "example");
                reply.send(ui::Answer::Value("true".into())).unwrap();
            }
            Msg::Status { key, .. } | Msg::Tab { key, .. } => tx.send(key).unwrap(),
            _ => panic!(),
        });
        assert!(ctx.confirm("ok?").unwrap());
        assert_eq!(
            ctx.submit("ui/status", json!({"key":"test"}))
                .unwrap()
                .state(),
            "applied"
        );
        assert_eq!(
            ctx.submit("tab/focus", json!({"id":"log"}))
                .unwrap()
                .state(),
            "applied"
        );
        assert_eq!(
            rx.try_iter().collect::<Vec<_>>(),
            ["example:test", "example/log"]
        );
    }
}
