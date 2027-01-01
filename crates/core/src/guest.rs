//! Rust bindings for the same WIT world used by non-Rust extensions.
#[doc(hidden)]
pub mod bindings {
    wit_bindgen::generate!({path: "../../wit/v3", world:"extension", pub_export_macro:true});
}
use crate::component::{Declaration, Manifest};
pub use crate::{
    component::Output,
    declaration::{Export, Exports, OpError},
};
use bindings::pie::operations::host;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{cell::OnceCell, collections::BTreeMap, pin::Pin, rc::Rc};
pub mod tools {
    pub use super::{
        Export, Exports, OpError, OpResult, Operation, Output, Registry, SystemNoteContext,
    };
}

use crate::ctx::{CallInfo, SessionView};
#[derive(Clone, Deserialize)]
pub struct Ctx {
    pub session: SessionView,
    pub call: CallInfo,
    owner: String,
    #[serde(skip)]
    pub state: StateMap,
}
#[derive(Default, Clone)]
pub struct StateMap;
impl StateMap {
    pub fn get(&self, key: &str) -> Option<Value> {
        host::state_get(key).map(|s| serde_json::from_str(&s).expect("host state JSON"))
    }
    pub fn contains_key(&self, key: &str) -> bool {
        host::state_get(key).is_some()
    }
    pub fn keys(&self) -> Vec<String> {
        host::state_keys()
    }
    pub fn insert(&self, key: &str, value: Value) -> Option<Value> {
        self.put(key, Some(&value.to_string()))
    }
    pub fn remove(&self, key: &str) -> Option<Value> {
        self.put(key, None)
    }
    pub fn clear(&self) {
        host::state_clear()
    }
    fn put(&self, key: &str, value: Option<&str>) -> Option<Value> {
        host::state_put(key, value)
            .expect("valid JSON")
            .map(|s| serde_json::from_str(&s).expect("host state JSON"))
    }
}
impl Ctx {
    pub fn owner(&self) -> &str {
        &self.owner
    }
    pub fn is_cancelled(&self) -> bool {
        host::is_cancelled()
    }
    pub async fn cancelled(&self) {
        host::cancelled().await
    }
    pub fn emit(&self, topic: &str, data: Value) -> Result<(), String> {
        host::emit(topic, &data.to_string())
    }
    pub fn submit(
        &self,
        method: &str,
        params: Value,
    ) -> Result<impl Future<Output = OpResult> + use<>, String> {
        if !params.is_object() {
            return Err("params must be an object".into());
        }
        let task = host::submit(method.to_owned(), params.to_string());
        Ok(async move { serde_json::from_str(&task.await?).map_err(|e| OpError(e.to_string())) })
    }
}

pub type OpResult = Result<Output, OpError>;
impl Output {
    pub fn text(s: impl Into<String>) -> Self {
        Value::String(s.into()).into()
    }
    pub fn failure(s: impl Into<String>) -> Self {
        Self {
            status: "failed".into(),
            ..Self::text(s)
        }
    }
}
impl From<Value> for Output {
    fn from(content: Value) -> Self {
        Self {
            content,
            status: "success".into(),
            headers: vec![],
            timeout_secs: None,
            spill: None,
            attachments: vec![],
            previews: vec![],
        }
    }
}
impl From<String> for Output {
    fn from(s: String) -> Self {
        Self::text(s)
    }
}
impl From<&str> for Output {
    fn from(s: &str) -> Self {
        Self::text(s)
    }
}

pub struct SystemNoteContext<'a> {
    pub name: &'a str,
}
pub trait Operation: serde::de::DeserializeOwned + schemars::JsonSchema + 'static {
    fn system_note(_: &SystemNoteContext<'_>) -> Option<String> {
        None
    }
    fn call(self, ctx: Ctx) -> impl Future<Output = OpResult>;
}
pub struct Event {
    pub data: Value,
}
impl Event {
    pub fn name(&self) -> &str {
        self.data["type"].as_str().unwrap_or_default()
    }
}
type Task<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;
type Listener = Box<dyn for<'a> Fn(&'a mut Event, Ctx) -> Task<'a, Result<(), String>>>;
type Handler = fn(Value, Ctx) -> Task<'static, OpResult>;
pub struct Registry {
    manifest: Manifest,
    handlers: BTreeMap<String, Handler>,
    listeners: Vec<Listener>,
}
impl Registry {
    pub fn new(name: &str) -> Self {
        Self {
            manifest: Manifest {
                contract: 3,
                name: name.into(),
                system_note: None,
                operations: vec![],
                events: vec![],
            },
            handlers: BTreeMap::new(),
            listeners: vec![],
        }
    }
    pub fn register(&mut self, op: fn(&mut Self) -> Result<(), String>) -> Result<(), String> {
        op(self)
    }
    pub fn typed<T: Operation>(&mut self, name: &str, exports: Exports) -> Result<(), String> {
        let full = format!("{}/{}", self.manifest.name, name);
        if self.handlers.contains_key(&full) {
            return Err(format!("duplicate operation: {full}"));
        }
        let (description, parameters) = crate::declaration::schema_of::<T>();
        let exports = exports
            .into_iter()
            .map(|(k, v)| {
                (
                    k,
                    match v {
                        Export::Default => json!(true),
                        Export::Alias(s) => Value::String(s),
                    },
                )
            })
            .collect();
        self.manifest.operations.push(Declaration {
            name: name.into(),
            description,
            parameters,
            exports,
            system_note: T::system_note(&SystemNoteContext { name }),
        });
        self.handlers.insert(full, |params, ctx| {
            Box::pin(async move {
                let args: T = serde_json::from_value(params).map_err(|e| OpError(e.to_string()))?;
                args.call(ctx).await
            })
        });
        Ok(())
    }
    pub fn on<F>(&mut self, topic: &str, f: F) -> Result<(), String>
    where
        F: for<'a> Fn(&'a mut Event, Ctx) -> Task<'a, Result<(), String>> + 'static,
    {
        self.manifest.events.push(topic.into());
        self.listeners.push(Box::new(f));
        Ok(())
    }
}

type Factory = fn() -> Result<Registry, String>;
fn registry(init: Factory) -> Result<Rc<Registry>, String> {
    thread_local! { static REG:OnceCell<Result<Rc<Registry>,String>>=const{OnceCell::new()}; }
    REG.with(|r| r.get_or_init(|| init().map(Rc::new)).clone())
}
#[doc(hidden)]
pub fn install(init: Factory) -> Result<String, String> {
    serde_json::to_string(&registry(init)?.manifest).map_err(|e| e.to_string())
}
#[doc(hidden)]
pub async fn invoke(init: Factory, input: String) -> Result<String, String> {
    let r = registry(init)?;
    let mut input: Value = serde_json::from_str(&input).map_err(|e| e.to_string())?;
    let ctx: Ctx = serde_json::from_str(&host::snapshot()).map_err(|e| e.to_string())?;
    if let Some(index) = input["listener"].as_u64() {
        let mut ev = Event {
            data: input["data"].take(),
        };
        r.listeners.get(index as usize).ok_or("unknown listener")?(&mut ev, ctx).await?;
        return Ok(ev.data.to_string());
    }
    let run = r
        .handlers
        .get(input["method"].as_str().ok_or("missing method")?)
        .ok_or("unknown operation")?;
    let out = run(input["params"].take(), ctx)
        .await
        .map_err(|e| e.to_string())?;
    serde_json::to_string(&out).map_err(|e| e.to_string())
}
