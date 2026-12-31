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
pub enum Op {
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

impl Op {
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Receipt {
    Applied,
    Queued,
    Answer(String),
}

impl Ctx {
    /// Submit without borrowing Session. Queued means accepted, not yet applied.
    pub fn submit(&self, op: Op) -> Result<Receipt, String> {
        op.validate()?;
        let owner = if self.call.name.is_empty() {
            "extension"
        } else {
            &self.call.name
        };
        let send = |msg| {
            self.ui
                .send(msg)
                .then_some(Receipt::Applied)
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
                .map(Receipt::Answer)
                .map_err(|e| e.to_string())
        };
        match op {
            Op::Cancel => {
                self.cancel.as_ref().ok_or("没有可用的会话")?.cancel();
                Ok(Receipt::Applied)
            }
            Op::Confirm { prompt, message } => ask(Ask::confirm(owner, prompt).detail(message)),
            Op::Input {
                prompt,
                secret,
                placeholder,
            } => ask(Ask::input(owner, prompt, secret).detail(placeholder)),
            Op::Select { prompt, options } => ask(Ask::select(owner, prompt, options)),
            Op::Status { key, text } => send(Msg::Status {
                key: ui::status_key(owner, &key),
                text,
            }),
            Op::Progress { key, text } => send(Msg::Notice(Notice::Progress {
                key: ui::status_key(owner, &key),
                text,
                retry: None,
            })),
            Op::Notify { text } => send(Msg::Notify { text }),
            Op::TabOpen { id, label } => tab(&id, TabOp::Open { label }),
            Op::TabUpdate { id, lines } => tab(&id, TabOp::Push { lines }),
            Op::TabFocus { id } => tab(&id, TabOp::Focus),
            Op::TabClose { id } => tab(&id, TabOp::Close),
            op => {
                if self.session_dir().is_none() {
                    return Err("没有可用的会话".into());
                }
                self.pending_ops
                    .upgrade()
                    .ok_or("没有可用的会话")?
                    .lock_ok()
                    .push(op);
                Ok(Receipt::Queued)
            }
        }
    }

    pub fn confirm(&self, prompt: impl Into<String>) -> Result<bool, String> {
        match self.submit(Op::Confirm {
            prompt: prompt.into(),
            message: None,
        })? {
            Receipt::Answer(value) => value.parse().map_err(|_| "无效的确认回执".into()),
            _ => unreachable!(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_shared_wire_operations() {
        assert!(matches!(
            Op::parse("turn/cancel", json!({})),
            Ok(Op::Cancel)
        ));
        assert!(matches!(
            Op::parse("context/clear", json!({"session_id":"x"})),
            Ok(Op::Clear)
        ));
        assert!(matches!(
            Op::parse("context/compact", json!({})),
            Ok(Op::Compact)
        ));
        assert!(Op::parse("context/compact", json!({"mode":"unknown"})).is_err());
        assert!(Op::parse("model/set", json!({"model":" "})).is_err());
        assert!(Op::parse("tab/open", json!({"id":"b","label":"long"})).is_err());
    }

    #[test]
    fn directory_alone_cannot_accept_operations() {
        let ctx = Ctx::default().in_session(std::path::Path::new("detached"));
        assert!(ctx.submit(Op::Clear).is_err());
    }

    #[test]
    fn ui_operations_are_immediate_and_scoped() {
        let mut ctx = Ctx::default();
        ctx.call.name = "example".into();
        let (tx, rx) = std::sync::mpsc::channel();
        ctx.ui.install(move |msg| match msg {
            Msg::Ask { ask, reply } => {
                assert_eq!(ask.from, "example");
                reply.send(ui::Answer::Value("true".into())).unwrap();
            }
            Msg::Status { key, .. } => tx.send(key).unwrap(),
            Msg::Tab { key, .. } => tx.send(key).unwrap(),
            _ => panic!("unexpected message"),
        });
        assert!(ctx.confirm("ok?").unwrap());
        for op in [
            Op::Status {
                key: "test".into(),
                text: None,
            },
            Op::TabFocus { id: "log".into() },
        ] {
            assert_eq!(ctx.submit(op), Ok(Receipt::Applied));
        }
        assert_eq!(
            rx.try_iter().collect::<Vec<_>>(),
            ["example:test", "example/log"]
        );
        assert!(ctx.pending_ops.upgrade().is_none());
    }
}
