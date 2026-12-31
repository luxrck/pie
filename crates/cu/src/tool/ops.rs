//! Structured operations use a dedicated, per-session Python worker. The
//! worker accepts JSON only and cannot execute cells from an MCP request.
use crate::{Button, Modifier};
use base64::{Engine, engine::general_purpose::STANDARD};
use pie_core::{
    StoreType,
    cancel::SIGKILL,
    repl::host::{Interrupt, Outcome, PyHost, Spec, stopped},
    tools::{Attachment, Ctx, Export, OpError, OpResult, Output, Registry, Status},
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::{sync::Mutex, time::Instant};

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Empty {}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Query {
    #[serde(default)]
    query: String,
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Open {
    name: String,
}

fn yes() -> bool {
    true
}
fn limit() -> usize {
    150
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Observe {
    /// Exact window ID from windows. Mutually exclusive with app.
    window: Option<String>,
    /// Running application. Omit both selectors to observe the primary display.
    app: Option<String>,
    #[serde(default = "yes")]
    image: bool,
    #[serde(default = "yes")]
    tree: bool,
    #[serde(default)]
    query: String,
    #[serde(default = "limit")]
    #[schemars(range(min = 1, max = 150))]
    limit: usize,
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Act {
    /// Latest snapshot from this session. Consumed once.
    snapshot: String,
    #[schemars(length(min = 1, max = 64))]
    actions: Vec<Action>,
    /// Return the settled observation after the batch.
    #[serde(default = "yes")]
    observe: bool,
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case", tag = "action", deny_unknown_fields)]
enum Action {
    Press {
        element: String,
    },
    Focus {
        element: String,
    },
    Move {
        x: u32,
        y: u32,
    },
    /// Specify either a full element ID or screenshot pixels (x,y).
    Click {
        element: Option<String>,
        x: Option<u32>,
        y: Option<u32>,
        button: Option<Button>,
        #[schemars(range(min = 1, max = 3))]
        count: Option<u8>,
        #[serde(default)]
        modifiers: Vec<Modifier>,
    },
    Drag {
        x1: u32,
        y1: u32,
        x2: u32,
        y2: u32,
        #[serde(default)]
        modifiers: Vec<Modifier>,
    },
    /// Positive dx scrolls right. Positive dy scrolls up.
    Scroll {
        x: u32,
        y: u32,
        #[serde(default)]
        dx: i32,
        #[serde(default)]
        dy: i32,
    },
    /// One key or a supported chord, e.g. cmd+l on macOS.
    Key {
        key: String,
    },
    /// Target a field, screenshot point, or the verified keyboard focus.
    Type {
        text: String,
        element: Option<String>,
        x: Option<u32>,
        y: Option<u32>,
    },
    Wait {
        #[schemars(range(max = 10000))]
        ms: u32,
    },
}

pub(super) fn install(reg: &mut Registry, python: String) {
    fn add<T: JsonSchema + serde::de::DeserializeOwned + Serialize + Send>(
        reg: &mut Registry,
        python: &str,
        name: &'static str,
        description: &str,
    ) {
        let python: Arc<str> = python.into();
        reg.define(
            name,
            description,
            schemars::schema_for!(T).to_value(),
            Arc::new(move |args, ctx| {
                let python = python.clone();
                Box::pin(async move {
                    let params: T =
                        serde_json::from_value(args).map_err(|e| OpError(e.to_string()))?;
                    request(ctx, &python, json!({"op":name,"params":params})).await
                })
            }),
            [("mcp".into(), Export::Default)].into(),
        )
        .expect("invalid built-in CU operation");
    }
    add::<Empty>(
        reg,
        &python,
        "status",
        "Check desktop support, permissions, displays and background input limits.",
    );
    add::<Query>(
        reg,
        &python,
        "apps",
        "Find installed and running applications by name.",
    );
    add::<Query>(
        reg,
        &python,
        "windows",
        "List available windows by application name or title.",
    );
    add::<Open>(
        reg,
        &python,
        "open",
        "Select or launch an application by name and observe its windows.",
    );
    add::<Observe>(
        reg,
        &python,
        "observe",
        "Observe one window, a running app, or the primary display. Returns a fresh snapshot, controls and optionally a masked screenshot.",
    );
    add::<Act>(
        reg,
        &python,
        "act",
        "Execute ordered actions on the latest snapshot. Use full element IDs or image pixels. Stop on error. Check completed and the new observation before continuing, never replay a partial batch.",
    );
}

#[derive(Default)]
struct Worker(Mutex<Option<Arc<PyHost>>>);

async fn request(ctx: Ctx, fallback: &str, payload: Value) -> OpResult {
    let worker = ctx.state.get_or_init(Worker::default);
    let deadline = Some(Instant::now() + Duration::from_secs(60));
    let cancel = ctx.cancel.as_ref();
    let mut slot = tokio::select! {
        biased;
        reason = stopped(cancel, deadline) => return Ok(match reason {
            Outcome::Cancelled => Output::text("cancelled").cancelled(),
            _ => Output::text("not_started").with_status(Status::Timeout { secs: 60 })
        }),
        slot = worker.0.lock() => slot,
    };
    if slot.is_none() {
        let python = ctx
            .config
            .python_interpreter()
            .unwrap_or_else(|| fallback.to_owned());
        let python = pie_core::storage::expand_tilde(&python);
        let script = [super::INIT, super::RUNTIME, include_str!("ops.py")].join("\n");
        let spec = Spec::new("cu", &python.to_string_lossy(), &script);
        let (host, _) = PyHost::start(&spec).await.map_err(OpError)?;
        *slot = Some(host);
    }
    let outcome = slot
        .as_ref()
        .unwrap()
        .request(
            payload,
            cancel,
            deadline,
            Interrupt {
                sig: SIGKILL,
                grace: Duration::ZERO,
            },
        )
        .await
        .map_err(OpError)?;
    let mut reply = match outcome {
        Outcome::Reply(value) => value,
        Outcome::Cancelled => return Ok(Output::text("cancelled").cancelled()),
        _ => {
            return Ok(Output::text("timeout, verify desktop before retry")
                .with_status(Status::Timeout { secs: 60 }));
        }
    };
    let mut out = Output {
        content: reply["result"].take(),
        ..Default::default()
    };
    if out.content.get("error").is_some() {
        out.status = Status::Failed;
    }
    if let Some(image) = reply["png"].as_str() {
        let data = STANDARD.decode(image).map_err(|e| OpError(e.to_string()))?;
        let file = ctx
            .storage
            .store(
                ctx.session_dir(),
                StoreType::Blob {
                    data: &data,
                    ext: ".png",
                },
            )
            .and_then(Attachment::from);
        match file {
            Ok(file) => out.attachments.push(file),
            Err(error) => {
                out.status = Status::Failed;
                out.content["image_error"] = json!(error.to_string());
            }
        }
    }
    Ok(out)
}
