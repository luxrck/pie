//! WASI P3 components. Each session owns one isolated store per component.
use crate::{
    Ctx,
    component::Manifest,
    sync::LockExt,
    tools::{Output, Registry, Status},
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant, SystemTime},
};
use wasmtime::{
    Config, Engine, Store, StoreLimits, StoreLimitsBuilder, UpdateDeadline,
    component::{Accessor, Component, HasSelf, Linker},
};
use wasmtime_wasi::{ResourceTable, WasiCtx, WasiCtxView, WasiView};

mod bindings {
    wasmtime::component::bindgen!({
        path:"../../wit/v3", world:"extension",
        exports:{"manifest":async},
    });
}
use bindings::pie::operations::host;

struct StoreData {
    wasi: WasiCtx,
    table: ResourceTable,
    limits: StoreLimits,
    ctx: Ctx,
    user_wait: Duration,
    key: bool,
}

impl host::Host for StoreData {
    fn snapshot(&mut self) -> String {
        json!({
            "owner": self.ctx.owner(),
            "session": self.ctx.session,
            "call": self.ctx.call,
        })
        .to_string()
    }
    fn state_get(&mut self, key: String) -> Option<String> {
        self.ctx.state.get(&key).map(|v| v.to_string())
    }
    fn state_put(&mut self, key: String, value: Option<String>) -> Result<Option<String>, String> {
        let old = match value {
            Some(value) => self.ctx.state.insert(
                &key,
                serde_json::from_str(&value).map_err(|e| e.to_string())?,
            ),
            None => self.ctx.state.remove(&key),
        };
        Ok(old.map(|v| v.to_string()))
    }
    fn state_keys(&mut self) -> Vec<String> {
        self.ctx.state.keys()
    }
    fn state_clear(&mut self) {
        self.ctx.state.clear()
    }
    fn is_cancelled(&mut self) -> bool {
        self.ctx.is_cancelled()
    }
    fn emit(&mut self, topic: String, data: String) -> Result<(), String> {
        self.ctx.emit(
            &topic,
            serde_json::from_str(&data).map_err(|e| e.to_string())?,
        )
    }
}
impl<T> host::HostWithStore<T> for HasSelf<StoreData> {
    async fn cancelled(a: &Accessor<T, Self>) {
        let ctx = a.with(|mut s| s.get().ctx.clone());
        ctx.cancelled().await
    }
    async fn submit(
        a: &Accessor<T, Self>,
        method: String,
        params: String,
    ) -> Result<String, String> {
        let (ctx, key) = a.with(|mut s| {
            let d = s.get();
            (d.ctx.clone(), d.key)
        });
        // Capabilities follow the active model tools, never private operations or other exports.
        let allowed = ctx
            .tools
            .as_ref()
            .and_then(|r| r.operation(&method))
            .is_some_and(|r| {
                r.owner != ctx.owner()
                    && !ctx.stack.contains(&format!("@{}", r.owner))
                    && r.exports.contains_key("tool")
                    && matches!(r.definition.handler, crate::Handler::Context(_))
            });
        let ask = matches!(method.as_str(), "ui/confirm" | "ui/input" | "ui/select");
        if ctx.owner().is_empty()
            || !matches!(
                method.as_str(),
                "turn/cancel"
                    | "ui/notify"
                    | "ui/status"
                    | "ui/progress"
                    | "tab/open"
                    | "tab/update"
                    | "tab/focus"
                    | "tab/close"
            ) && (key || !allowed && !ask)
        {
            return Err(format!("WASM denied: {method}"));
        }
        let params = serde_json::from_str(&params).map_err(|e| format!("params: {e}"))?;
        let receipt = if ask {
            let start = Instant::now();
            let answer = tokio::task::spawn_blocking(move || ctx.submit(&method, params))
                .await
                .map_err(|e| e.to_string())?;
            a.with(|mut s| s.get().user_wait += start.elapsed());
            answer?
        } else {
            ctx.submit(&method, params)?
        };
        let output = receipt.await.map_err(|e| e.to_string())?;
        serde_json::to_string(&crate::component::Output {
            content: output.content,
            headers: output.headers,
            status: output.status.label().into(),
            timeout_secs: output.status.timeout_secs(),
            spill: output.spill.map(|p| p.to_string_lossy().into_owned()),
            attachments: output
                .attachments
                .into_iter()
                .map(serde_json::to_value)
                .collect::<Result<_, _>>()
                .map_err(|e| e.to_string())?,
            previews: output
                .previews
                .into_iter()
                .map(serde_json::to_value)
                .collect::<Result<_, _>>()
                .map_err(|e| e.to_string())?,
        })
        .map_err(|e| e.to_string())
    }
}

const MANIFEST_LIMIT: Duration = Duration::from_secs(2);
static ENGINE: OnceLock<Engine> = OnceLock::new();
const HARD_LIMIT: Duration = Duration::from_secs(crate::tools::DEFAULT_TIMEOUT_SECS as u64);

/// 按键拦截的单次上限：它在**输入路径**上，慢一点就是打字延迟。
const EXT_KEY_LIMIT: Duration = Duration::from_millis(50);

/// 一次按键（**与 TUI 框架无关**：crossterm 的类型只活在 `tui` feature 里，
/// 所以 `wasm.rs` 只认这个中立形状，转换在 `tui/app.rs` 做）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct KeyInput {
    pub code: String,
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
}

/// 扩展的单次事件回调上限（比工具的短：它挂在 `tool/requested` 的**关键路径**上，慢就把回合拖住了）。
const EXT_EVENT_LIMIT: Duration = Duration::from_secs(10);

/// epoch 心跳间隔：deadline 的粒度就是它。10ms 对「打死死循环」够快，又不至于空转太多。
const EPOCH_TICK: Duration = Duration::from_millis(10);
impl WasiView for StoreData {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.wasi,
            table: &mut self.table,
        }
    }
}

fn engine() -> &'static Engine {
    ENGINE.get_or_init(|| {
        let engine = Engine::new(&config()).expect("wasm engine 初始化失败（Config 组合不合法）");
        // epoch 心跳：**独立的标准线程**，不用 tokio —— 绑定 / 单测里可能没有 runtime，
        // 而这个心跳必须一直在跑（否则 deadline 永远到不了）。
        let ticker = engine.clone();
        std::thread::Builder::new()
            .name("pie-wasm-epoch".into())
            .spawn(move || {
                loop {
                    std::thread::sleep(EPOCH_TICK);
                    ticker.increment_epoch();
                }
            })
            .expect("起 epoch 心跳线程失败");
        engine
    })
}

fn config() -> Config {
    let mut config = Config::new();
    config.wasm_component_model(true);
    // v51 起 `component-model-async` 是默认 feature，`CM_ASYNC` 也跟着开 —— 显式写出来，
    // 免得将来 feature 组合一变就静默掉档（下一档的 `cancelled()` / `call-tool` 指望它）。
    config.wasm_component_model_async(true);
    // 硬超时的载体。
    config.epoch_interruption(true);
    // 限制单个实例的资源：一个失控的 guest 不该把宿主的内存吃掉。
    config.max_wasm_stack(2 * 1024 * 1024);
    config
}

/// 给这个 store 重新装一个 deadline（**每次进 guest 之前都要装**）。
///
/// ⚠ 坑：`Store::new` 之后 deadline 是 0 —— 心跳线程每加一次 epoch 就超，于是
/// **实例化当场 trap「interrupt」**（第一次写扩展时就撞了）。所以实例化前也要装一次。
fn arm(store: &mut Store<StoreData>, limit: Duration) {
    let ticks = |d: Duration| d.as_nanos().div_ceil(EPOCH_TICK.as_nanos()).max(1) as u64;
    store.data_mut().user_wait = Duration::ZERO;
    let started = Instant::now();
    // Check cancellation even in guest code that never yields to Tokio.
    let interval = Duration::from_millis(50);
    store.set_epoch_deadline(ticks(limit.min(interval)));
    let mut cancelling = false;
    store.epoch_deadline_callback(move |hook| {
        // 心跳在用户交互期间继续推进，回调只在 guest 恢复执行后才有机会运行。
        let spent = started.elapsed().saturating_sub(hook.data().user_wait);
        // Give a cooperative guest one interval to return from host.cancelled().
        let was_cancelled = cancelling;
        cancelling = hook.data().ctx.is_cancelled();
        Ok(if spent >= limit || was_cancelled && cancelling {
            UpdateDeadline::Interrupt
        } else {
            UpdateDeadline::Continue(ticks((limit - spent).min(interval)))
        })
    });
}

// ---------------------------------------------------------------- 编译缓存

/// `路径 → (mtime, 大小, 已编译组件)`。键里带 mtime/大小：改了文件就重编。
static COMPONENTS: OnceLock<Mutex<HashMap<PathBuf, (SystemTime, u64, Component)>>> =
    OnceLock::new();

fn component(path: &Path) -> Result<Component, String> {
    let meta =
        std::fs::metadata(path).map_err(|e| format!("读不到 wasm 扩展 {}: {e}", path.display()))?;
    let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
    let size = meta.len();
    let cache = COMPONENTS.get_or_init(|| Mutex::new(HashMap::new()));

    let cached = cache
        .lock_ok()
        .get(path)
        .filter(|(m, n, _)| *m == mtime && *n == size)
        .map(|(_, _, c)| c.clone());
    if let Some(component) = cached {
        return Ok(component);
    }

    let compiled = Component::from_file(engine(), path)
        .map_err(|e| format!("wasm 组件编译失败 {}: {e}", path.display()))?;
    cache
        .lock_ok()
        .insert(path.to_path_buf(), (mtime, size, compiled.clone()));
    Ok(compiled)
}

type Instance = (Store<StoreData>, bindings::Extension);
type Instances = Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<Option<Instance>>>>>;

async fn instantiate(component: &Component) -> Result<Instance, String> {
    let mut linker = Linker::new(engine());
    bindings::Extension::add_to_linker::<_, HasSelf<StoreData>>(&mut linker, |s| s)
        .map_err(|e| e.to_string())?;
    wasmtime_wasi::p3::add_to_linker(&mut linker).map_err(|e| e.to_string())?;
    let data = StoreData {
        ctx: Ctx::default(),
        wasi: WasiCtx::default(),
        table: ResourceTable::new(),
        limits: StoreLimitsBuilder::new().memory_size(128 << 20).build(),
        user_wait: Duration::ZERO,
        key: false,
    };
    let mut store = Store::new(engine(), data);
    store.limiter(|s| &mut s.limits);
    arm(&mut store, MANIFEST_LIMIT);
    let instance = bindings::Extension::instantiate_async(&mut store, component, &linker)
        .await
        .map_err(|e| format!("{e:#}"))?;
    Ok((store, instance))
}

#[derive(Clone)]
pub(crate) struct Guest {
    path: PathBuf,
    component: Component,
}
impl std::fmt::Debug for Guest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.path.fmt(f)
    }
}

impl Guest {
    async fn invoke(&self, mut ctx: Ctx, input: Value) -> Result<String, String> {
        let key = input["event"] == "ui/key";
        let limit = if key {
            EXT_KEY_LIMIT
        } else if input.get("event").is_some() {
            EXT_EVENT_LIMIT
        } else {
            HARD_LIMIT
        };
        let slots = ctx.state.get_or_init(Instances::default);
        let slot = slots
            .lock_ok()
            .entry(self.path.clone())
            .or_default()
            .clone();
        let mut locked = if key || ctx.stack.iter().any(|k| k.starts_with('@')) {
            slot.try_lock()
                .map_err(|_| "WASM nested instance is busy")?
        } else {
            slot.lock().await
        };
        // Keep a store only after a clean return. Traps and cancelled calls drop it.
        let (mut store, instance) = match locked.take() {
            Some(v) => v,
            None => instantiate(&self.component).await?,
        };
        ctx.stack.push(format!("@{}", ctx.owner()));
        store.data_mut().key = key;
        store.data_mut().ctx = ctx;
        arm(&mut store, limit);
        let encoded = input.to_string();
        let run = store.run_concurrent(async |a| instance.call_invoke(&a, encoded).await);
        let response = tokio::time::timeout(if key { EXT_KEY_LIMIT } else { HARD_LIMIT }, run)
            .await
            .map_err(|_| "WASM operation timed out")?
            .map_err(|e| format!("{e:#}"))?
            .map_err(|e| format!("{e:#}"))?;
        store.data_mut().ctx = Ctx::default();
        *locked = Some((store, instance));
        response
    }
}

fn blocking<F: Future + Send + 'static>(f: F) -> Result<F::Output, String>
where
    F::Output: Send + 'static,
{
    std::thread::spawn(move || {
        Ok(tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?
            .block_on(f))
    })
    .join()
    .map_err(|_| "WASM worker panic")?
}

pub(crate) fn load(path: &Path) -> Result<Registry, String> {
    let compiled = component(path)?;
    let guest = Guest {
        path: path.into(),
        component: compiled.clone(),
    };
    let text = blocking(async move {
        let (mut store, instance) = instantiate(&compiled).await?;
        tokio::time::timeout(MANIFEST_LIMIT, instance.call_manifest(&mut store))
            .await
            .map_err(|_| "WASM manifest timed out")?
            .map_err(|e| format!("{e:#}"))?
    })??;
    let manifest: Manifest = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    if manifest.contract != 3
        || !crate::tools::valid_tool_name(&manifest.name)
        || crate::op::reserved(&manifest.name)
        || manifest.events.is_empty() && manifest.operations.is_empty()
    {
        return Err("invalid contract 3 manifest".into());
    }
    let mut registry = Registry::new(&manifest.name);
    if let Some(note) = manifest.system_note {
        registry = registry.extension_note(
            &manifest.name,
            std::sync::Arc::new(move |_| Some(note.clone())),
        );
    }
    for op in manifest.operations {
        let mut exports = crate::Exports::new();
        for (kind, v) in op.exports {
            if !matches!(kind.as_str(), "command" | "mcp" | "tool") {
                return Err(format!("未知出口: {kind}"));
            }
            let e = match v {
                Value::Bool(false) => continue,
                Value::Bool(true) => crate::Export::Default,
                Value::String(s) => crate::Export::Alias(s),
                _ => return Err("invalid export".into()),
            };
            exports.insert(kind, e);
        }
        if !op.parameters.is_object() {
            return Err("parameters must be an object".into());
        }
        let guest = guest.clone();
        let name = registry.define(
            &op.name,
            &op.description,
            op.parameters,
            std::sync::Arc::new(move |params, ctx| {
                let guest = guest.clone();
                Box::pin(async move {
                    let input = json!({"method":ctx.call.name,"params":params});
                    let text = guest.invoke(ctx.clone(), input).await?;
                    let out: crate::component::Output =
                        serde_json::from_str(&text).map_err(|e| e.to_string())?;
                    let status = match out.status.as_str() {
                        "success" => Status::Success,
                        "failed" => Status::Failed,
                        "cancelled" => Status::Cancelled,
                        "timeout" => Status::Timeout {
                            secs: out.timeout_secs.ok_or("missing timeout_secs")?,
                        },
                        _ => return Err("invalid WASM status".into()),
                    };
                    // File paths and tool state are host capabilities. Only host imports may set them.
                    let headers = out
                        .headers
                        .into_iter()
                        .filter(|(k, _)| !crate::tools::RESERVED_META.contains(&k.as_str()))
                        .collect();
                    let body = match out.content {
                        Value::String(text) => {
                            Output::fit(&ctx, &text, crate::tools::DYNAMIC_LIMITS)
                        }
                        value => value.into(),
                    };
                    Ok(Output {
                        headers,
                        status,
                        ..body
                    })
                })
            }),
            exports,
        )?;
        registry = registry
            .with_static_note(&name, op.system_note)
            .in_extension(&name, &manifest.name, None);
    }
    for (index, topic) in manifest.events.into_iter().enumerate() {
        let guest = guest.clone();
        if topic == "ui/key" {
            registry.hotkeys.push((manifest.name.clone(), guest, index));
            continue;
        }
        registry.on(&topic, move |ev, ctx| {
            let guest = guest.clone();
            Box::pin(async move {
                let input = json!({"listener":index,"event":ev.name(),"data":ev.to_value()});
                let result: Value = serde_json::from_str(&guest.invoke(ctx, input).await?)
                    .map_err(|e| e.to_string())?;
                if !result.is_null() {
                    ev.apply(result)?;
                }
                Ok(())
            })
        })?;
    }
    Ok(registry)
}

pub(crate) fn on_key(ctx: &Ctx, input: &KeyInput) -> bool {
    let Some(registry) = &ctx.tools else {
        return false;
    };
    registry.hotkeys.iter().any(|(owner, guest, index)| {
        let mut ctx = ctx.clone();
        ctx.state.owner = owner.clone();
        ctx.call.name = owner.clone();
        let guest = guest.clone();
        ctx.call.origin = "extension";
        let event = json!({
            "event":"ui/key",
            "listener":index,
            "data":{"type":"ui/key","key":input,"consumed":false},
        });
        blocking(async move { guest.invoke(ctx, event).await })
            .ok()
            .and_then(Result::ok)
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .is_some_and(|v| v["consumed"] == true)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn safe_bash_confirmation_controls_nested_submission() {
        let guest = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../examples/wasm-safe-bash/target/wasm32-wasip3/debug/wasm_safe_bash.wasm");
        if !guest.exists() {
            return;
        }
        let mut r = Registry::default().dynamic(
            "bash",
            "",
            json!({}),
            Arc::new(|params, _| Box::pin(async move { Ok(params["command"].clone().into()) })),
        );
        r.merge(load(&guest).unwrap()).unwrap();
        for (allow, command, ask) in [
            (false, "echo ok", false),
            (false, "rm example", true),
            (true, "rm example", true),
        ] {
            let ctx = Ctx::default();
            let (tx, rx) = std::sync::mpsc::channel();
            ctx.ui.install(move |msg| {
                if let crate::ui::Msg::Ask { ask, reply } = msg {
                    tx.send(ask.detail).unwrap();
                    reply
                        .send(crate::ui::Answer::Value(allow.to_string()))
                        .unwrap();
                }
            });
            let result = r
                .dispatch("safe_bash", &json!({"command":command}), ctx)
                .await;
            assert_eq!(
                rx.try_recv().ok().flatten().as_deref(),
                ask.then_some(command)
            );
            if ask && !allow {
                assert!(result.unwrap_err().0.contains("拒绝"));
            } else {
                assert_eq!(result.unwrap().content, command);
            }
        }
        let dir = std::env::temp_dir().join(format!("pie-wasm-fit-{}", std::process::id()));
        let text = "测试".repeat(30_000);
        let pending = Arc::new(Mutex::new(Vec::new()));
        let mut ctx = Ctx::default().in_session(&dir);
        ctx.pending_ops = Arc::downgrade(&pending);
        let out = r
            .dispatch("safe_bash", &json!({"command":text}), ctx)
            .await
            .unwrap();
        let path = out.spill.unwrap();
        assert!(
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("safe_bash-")
        );
        assert!(out.content.as_str().unwrap().len() < text.len());
        assert_eq!(std::fs::read_to_string(path).unwrap(), text);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
