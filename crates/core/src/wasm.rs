//! `.wasm` 扩展的**执行器**（tool facet + events facet；UI 面见 `ui`）。
//!
//! 接口住 `wit/v1/pie.wit`，两个世界。工具那一档：
//!
//! ```wit
//! world tool {
//!     import host;                                  // session / is-cancelled / state / log / ui…
//!     export manifest: func() -> string;            // 自报名字/描述/参数（等价 bin 的 --schema）
//!     export run: func(input: string) -> string;    // 入出都是 JSON 文本
//! }
//! ```
//!
//! 为什么边界是「JSON 字符串」而不是类型化 record：
//!
//! - **工具这一档本来就是 JSON**：模型给的是 `arguments` JSON，交回的是 `Output`。
//!   在这里换成类型化接口不会减少任何不确定性，只会多一层 WIT 映射；
//! - 真正需要类型化的是**扩展**那一档（事件回调 / `ui`），那部分随 `events` facet 一起来。
//! - 所以 `parameters` 推不出来，只能由组件**自己写**（`manifest`）：一个组件可以报多个工具，
//!   `run` 靠入参里的 `tool` 分派。
//!
//! 生命周期（`docs/wasm-extension.md §2`）：
//! - **一次调用一个实例**：`Store` 新建 → 调 `run` → 丢；状态走返回值里的 `state`；
//! - **`Store` 的数据就是 [`Ctx`]**：所以 host import 直接读写调用上下文，不需要 `ctx_id` 路由表
//!   （一个 store 只服务一次调用，天然就是「这次调用的 ctx」）；
//! - **编译产物缓存**：`Component` 按 `(路径, mtime, 大小)` 缓存，同一个 `.wasm` 只编一次；
//! - **硬超时**：epoch deadline（10ms 一格心跳）。超了就 `trap`，**实例作废、状态全丢**。
//!
//! ⚠ 为什么整段跑在 `spawn_blocking` 上：v1 只用 **sync** 的 host imports（和 sync 的 guest 调用），
//! 而 wasm 执行本身是阻塞的。丢给阻塞线程池既不吃 tokio 的 worker，也不用碰 async ABI。
//! 等 `cancelled()`（等取消）与 `call-tool`（嵌套调用）落地时再谈 `call_async`。
//!
//! ⚠ 还没接的（按 `docs/wasm-extension.md §10`）：
//! 1. async 那几行：`cancelled()` / `sleep` / `call-tool`；
//! 2. `events` / `ui` facet（常驻实例 + 回调 + 状态栏/tab）；
//! 3. `Cancelled` 与 epoch 的联动（现在只有超时，`Esc` 要等 guest 自己 `is-cancelled()` 轮询）。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Value, json};
use wasmtime::component::{Component, Linker};
use wasmtime::{Config, Engine, Store, UpdateDeadline};
use wasmtime_wasi::{FsPerms, ResourceTable, WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView};

use crate::sync::LockExt;
use crate::tools::{CallFn, Ctx, OpError, Output, Registry, Status};

/// 一次 guest 调用的**硬上限**（epoch 兜底；合作式取消是主路径，见模块头）。
pub const HARD_LIMIT: Duration = Duration::from_secs(120);

/// 按键拦截的单次上限：它在**输入路径**上，慢一点就是打字延迟。
const EXT_KEY_LIMIT: Duration = Duration::from_millis(50);

/// 一次按键（**与 TUI 框架无关**：crossterm 的类型只活在 `tui` feature 里，
/// 所以 `wasm.rs` 只认这个中立形状，转换在 `tui/app.rs` 做）。
#[derive(Debug, Clone, PartialEq, Eq)]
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

/// 生成的绑定：`Tool`（世界）+ `host::Host`（要实现的 trait）。
mod bindings {
    wasmtime::component::bindgen!({
        path: "../../wit/v1/pie.wit",
        world: "tool",
    });
}

/// 同一个 wit 文件的**另一个世界**：扩展（常驻实例 + 事件回调）。
mod bindings_ext {
    wasmtime::component::bindgen!({
        path: "../../wit/v1/pie.wit",
        world: "extension",
    });
}

// ---------------------------------------------------------------- host imports

/// 两个 WIT world 的 host 接口都由当前实例的 StoreData 实现。
///
/// 一条纪律：host import **不许 panic**（panic 会带崩整次调用），也不许阻塞很久 ——
/// 它们跑在跑 guest 的那条线程上。
impl bindings::pie::ext::host::Host for StoreData {
    fn session(&mut self) -> bindings::pie::ext::host::SessionView {
        bindings::pie::ext::host::SessionView {
            id: self.ctx.session.id.clone(),
            path: self.ctx.session.path.display().to_string(),
            cwd: self.ctx.session.cwd.display().to_string(),
            model: self.ctx.config.model.clone(),
            effort: self.ctx.config.reasoning_effort.clone(),
            title: self.ctx.session.title.clone(),
        }
    }

    fn is_cancelled(&mut self) -> bool {
        self.ctx.cancel.as_ref().is_some_and(|c| c.is_cancelled())
    }

    fn state(&mut self) -> String {
        self.ctx
            .state
            .inner
            .get(&self.ctx.call.name)
            .map(|v| v.to_string())
            .unwrap_or_else(|| "{}".to_string())
    }

    fn submit(&mut self, method: String, params: String) -> Result<String, String> {
        let params = serde_json::from_str(&params).map_err(|e| format!("params: {e}"))?;
        if !crate::op::CORE.iter().any(|(name, _)| *name == method) {
            return Err(format!("unknown core method {method}"));
        }
        let receipt = self.ctx.submit(&method, params)?;
        if let Some(answer) = receipt.ready().and_then(|o| o.content.as_str()) {
            return Ok(serde_json::json!({"answer":answer}).to_string());
        }
        Ok(serde_json::json!(receipt.state()).to_string())
    }

    fn notify(&mut self, level: u8, message: String) {
        self.notify_user(level, &message);
    }

    fn status(&mut self, key: String, text: Option<String>) {
        let _ = self.ctx.immediate(crate::op::Builtin::Status { key, text });
    }

    fn progress(&mut self, key: String, text: Option<String>) {
        self.progress_inner(key, text);
    }

    fn log(&mut self, level: u8, message: String) {
        self.log_inner(level, message);
    }

    fn sleep(&mut self, ms: u64) -> Result<(), String> {
        self.sleep_inner(ms)
    }

    fn call_tool(&mut self, name: String, args: String) -> Result<String, String> {
        self.call_tool_inner(name, args)
    }

    fn tab_open(&mut self, id: String, label: String) -> Result<(), String> {
        self.tab_open_inner(id, label)
    }

    fn tab_push(
        &mut self,
        id: String,
        lines: Vec<bindings::pie::ext::host::TabLine>,
    ) -> Result<(), String> {
        let lines = lines
            .into_iter()
            .map(|l| {
                Ok(crate::ui::TabLine {
                    text: l.text,
                    style: l.style.try_into()?,
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        self.tab_push_inner(id, lines)
    }

    fn tab_focus(&mut self, id: String) {
        self.tab_focus_inner(id);
    }

    fn tab_close(&mut self, id: String) {
        self.tab_close_inner(id);
    }

    fn select(
        &mut self,
        prompt: String,
        options: Vec<bindings::pie::ext::host::AskOption>,
    ) -> Result<String, String> {
        let options = options
            .into_iter()
            .map(|o| crate::ui::Choice {
                value: o.value,
                label: o.label,
                description: o.description,
            })
            .collect();
        self.ask_inner(crate::op::Builtin::Select { prompt, options })
    }

    fn confirm(&mut self, prompt: String, message: Option<String>) -> Result<bool, String> {
        self.ask_inner(crate::op::Builtin::Confirm { prompt, message })
            .map(|v| v == "true")
    }

    fn input(
        &mut self,
        prompt: String,
        placeholder: Option<String>,
        secret: bool,
    ) -> Result<String, String> {
        self.ask_inner(crate::op::Builtin::Input {
            prompt,
            placeholder,
            secret,
        })
    }
}

/// 仅在同步事件回调期间，当前实例可以读写自己的事件。
impl bindings::pie::ext::current_event::Host for StoreData {
    fn kind(&mut self) -> String {
        self.event
            .as_ref()
            .map(|event| event.kind.clone())
            .unwrap_or_default()
    }

    fn data(&mut self) -> String {
        self.event
            .as_ref()
            .map(|event| event.data.to_string())
            .unwrap_or_default()
    }

    fn set_data(&mut self, data: String) {
        let Some(event) = &mut self.event else {
            return;
        };
        match serde_json::from_str(&data) {
            Ok(value) => event.data = value,
            Err(e) => crate::notice::warn(format!("event-set-data 不是合法 JSON（忽略）：{e}")),
        }
    }
}

/// extension 世界的 host 接口：与 tool 世界**同一个 WIT 接口**，所以行为必须一致 ——
/// 两套 trait 是 `bindgen!` 按 world 分别生成的，只能实现两遍，逻辑全转发到 `*_inner`。
impl bindings_ext::pie::ext::host::Host for StoreData {
    fn session(&mut self) -> bindings_ext::pie::ext::host::SessionView {
        let v = bindings::pie::ext::host::Host::session(self);
        bindings_ext::pie::ext::host::SessionView {
            id: v.id,
            path: v.path,
            cwd: v.cwd,
            model: v.model,
            effort: v.effort,
            title: v.title,
        }
    }

    fn is_cancelled(&mut self) -> bool {
        self.ctx.cancel.as_ref().is_some_and(|c| c.is_cancelled())
    }

    fn state(&mut self) -> String {
        self.ctx
            .state
            .inner
            .get(&self.ctx.call.name)
            .map(|v| v.to_string())
            .unwrap_or_else(|| "{}".to_string())
    }

    fn submit(&mut self, method: String, params: String) -> Result<String, String> {
        bindings::pie::ext::host::Host::submit(self, method, params)
    }

    fn notify(&mut self, level: u8, message: String) {
        self.notify_user(level, &message);
    }

    fn status(&mut self, key: String, text: Option<String>) {
        let _ = self.ctx.immediate(crate::op::Builtin::Status { key, text });
    }

    fn progress(&mut self, key: String, text: Option<String>) {
        self.progress_inner(key, text);
    }

    fn log(&mut self, level: u8, message: String) {
        self.log_inner(level, message);
    }

    fn sleep(&mut self, ms: u64) -> Result<(), String> {
        self.sleep_inner(ms)
    }

    fn call_tool(&mut self, name: String, args: String) -> Result<String, String> {
        self.call_tool_inner(name, args)
    }

    fn tab_open(&mut self, id: String, label: String) -> Result<(), String> {
        self.tab_open_inner(id, label)
    }

    fn tab_push(
        &mut self,
        id: String,
        lines: Vec<bindings_ext::pie::ext::host::TabLine>,
    ) -> Result<(), String> {
        let lines = lines
            .into_iter()
            .map(|l| {
                Ok(crate::ui::TabLine {
                    text: l.text,
                    style: l.style.try_into()?,
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        self.tab_push_inner(id, lines)
    }

    fn tab_focus(&mut self, id: String) {
        self.tab_focus_inner(id);
    }

    fn tab_close(&mut self, id: String) {
        self.tab_close_inner(id);
    }

    // —— 对话框：与 tool 世界共用同一份 `ask_inner`（把类型换成这个 world 那一套）。
    fn select(
        &mut self,
        prompt: String,
        options: Vec<bindings_ext::pie::ext::host::AskOption>,
    ) -> Result<String, String> {
        let options = options
            .into_iter()
            .map(|o| bindings::pie::ext::host::AskOption {
                value: o.value,
                label: o.label,
                description: o.description,
            })
            .collect();
        bindings::pie::ext::host::Host::select(self, prompt, options)
    }

    fn confirm(&mut self, prompt: String, message: Option<String>) -> Result<bool, String> {
        bindings::pie::ext::host::Host::confirm(self, prompt, message)
    }

    fn input(
        &mut self,
        prompt: String,
        placeholder: Option<String>,
        secret: bool,
    ) -> Result<String, String> {
        bindings::pie::ext::host::Host::input(self, prompt, placeholder, secret)
    }
}

/// `current-event`（**两个世界各一份 trait**，逻辑与 tool 世界同一份）。
impl bindings_ext::pie::ext::current_event::Host for StoreData {
    fn kind(&mut self) -> String {
        bindings::pie::ext::current_event::Host::kind(self)
    }

    fn data(&mut self) -> String {
        bindings::pie::ext::current_event::Host::data(self)
    }

    fn set_data(&mut self, data: String) {
        bindings::pie::ext::current_event::Host::set_data(self, data);
    }
}

impl StoreData {
    /// `notify` 的唯一实现（两个世界的 Host 都转发到这儿）。
    fn notify_user(&mut self, level: u8, message: &str) {
        let _ = level;
        if self
            .ctx
            .immediate(crate::op::Builtin::Notify {
                text: message.into(),
            })
            .is_err()
        {
            crate::notice::warn(format!("[{}] {message}", self.ctx.call.name));
        }
    }

    // —— tab：两个世界各有自己的 `TabLine` 类型，所以逻辑只写一份，两边各自转换成
    //    `crate::ui::TabLine` 再进来。
    fn tab_open_inner(&mut self, id: String, label: String) -> Result<(), String> {
        self.ctx
            .immediate(crate::op::Builtin::TabOpen { id, label })
            .map(|_| ())
    }
    fn tab_push_inner(&mut self, id: String, lines: Vec<crate::ui::TabLine>) -> Result<(), String> {
        self.ctx
            .immediate(crate::op::Builtin::TabUpdate { id, lines })
            .map(|_| ())
    }
    fn tab_focus_inner(&mut self, id: String) {
        let _ = self.ctx.immediate(crate::op::Builtin::TabFocus { id });
    }
    fn tab_close_inner(&mut self, id: String) {
        let _ = self.ctx.immediate(crate::op::Builtin::TabClose { id });
    }
    fn progress_inner(&mut self, key: String, text: Option<String>) {
        let _ = self
            .ctx
            .immediate(crate::op::Builtin::Progress { key, text });
    }

    fn log_inner(&mut self, level: u8, message: String) {
        // 一律走宿主日志（TUI 期间写 stderr 会砸屏）。level 目前只是前缀。
        let tag = match level {
            0 => "debug",
            1 => "info",
            _ => "warn",
        };
        crate::notice::warn(format!("[wasm:{}][{tag}] {message}", self.ctx.call.name));
    }

    /// WIT 调用是同步的。恢复执行后只扣除这次等待，不重置已用的执行预算。
    fn ask_inner(&mut self, ask: crate::op::Builtin) -> Result<String, String> {
        let start = Instant::now();
        let result = self.ctx.immediate(ask);
        self.user_wait += start.elapsed();
        Ok(result?.body().into_owned())
    }

    /// 嵌套调另一个工具（**sync**：我们本来就在阻塞线程上，`block_on` 是安全的）。
    fn call_tool_inner(&mut self, name: String, args: String) -> Result<String, String> {
        let args: Value = serde_json::from_str(&args)
            .map_err(|e| format!("`call-tool({name})` 的 args 不是合法 JSON: {e}"))?;
        let handle = tokio::runtime::Handle::try_current()
            .map_err(|_| "没有异步运行时，没法嵌套调用".to_string())?;
        handle.block_on(self.ctx.call(&name, args))
    }

    /// 睡一会儿（**sync**：宿主这条线程本来就是阻塞线程）。
    ///
    /// 取消时提前返回 `Err("cancelled")` —— 于是 guest 的「等条件」循环是有界轮询
    /// （`is-cancelled()` 查 + `sleep` 等），每次等待都能回到 wasm 里让 epoch 检查硬超时。
    fn sleep_inner(&mut self, ms: u64) -> Result<(), String> {
        let dur = Duration::from_millis(ms);
        let Some(cancel) = self.ctx.cancel.clone() else {
            std::thread::sleep(dur);
            return Ok(());
        };
        // 已经在阻塞线程上了，`block_on` 一个极短的 future 是安全的；没有 runtime 就退化成纯 sleep。
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => handle.block_on(async move {
                tokio::select! {
                    _ = tokio::time::sleep(dur) => Ok(()),
                    _ = cancel.cancelled() => Err("cancelled".to_string()),
                }
            }),
            Err(_) => {
                std::thread::sleep(dur);
                Ok(())
            }
        }
    }
}

// ---------------------------------------------------------------- store 数据

/// 每个实例独占一份，嵌套和并发调用不共享事件或计时状态。
struct StoreData {
    ctx: Ctx,
    wasi: WasiCtx,
    table: ResourceTable,
    user_wait: Duration,
    event: Option<CurrentEvent>,
}

struct CurrentEvent {
    kind: String,
    data: Value,
}

impl StoreData {
    fn new(ctx: Ctx) -> Self {
        Self {
            wasi: wasi_ctx(&ctx.session.cwd),
            ctx,
            table: ResourceTable::new(),
            user_wait: Duration::ZERO,
            event: None,
        }
    }
}

impl wasmtime::component::HasData for StoreData {
    type Data<'a> = &'a mut StoreData;
}

impl WasiView for StoreData {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.wasi,
            table: &mut self.table,
        }
    }
}

/// 沙箱面（v1）：**只读**开一个 cwd，没有 env / args / 网络 / stdio。
///
/// `WasiCtxBuilder::new()` 的默认值正好是对的：stdin 关、stdout/stderr 丢弃（TUI 期间**不能**
/// 让 guest 直接写我们的 stdout，会砸屏 —— 要输出就用 `host.log`）、无 env、无网络。
/// 唯一的例外是 preopen：工具要读文件（`disk_usage` 这类），所以把 `cwd` 以**只读**挂成 `.`。
fn wasi_ctx(cwd: &Path) -> WasiCtx {
    let mut builder = WasiCtxBuilder::new();
    // 写权限不在 v1：要落产物就走 `attachments`（宿主负责落盘），或者等以后开专门的 `files` 目录。
    let _ = builder.preopened_dir(cwd, ".", FsPerms::ReadOnly);
    builder.build()
}

// ---------------------------------------------------------------- engine

/// 进程级 `Engine`：**编译缓存挂在它上面**（同一个 `.wasm` 只编一次），所以只能有一个。
static ENGINE: OnceLock<Engine> = OnceLock::new();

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
    store.set_epoch_deadline(ticks(limit));
    store.epoch_deadline_callback(move |hook| {
        // 心跳在用户交互期间继续推进，回调只在 guest 恢复执行后才有机会运行。
        let spent = started.elapsed().saturating_sub(hook.data().user_wait);
        Ok(if spent >= limit {
            UpdateDeadline::Interrupt
        } else {
            UpdateDeadline::Continue(ticks(limit - spent))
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

// ---------------------------------------------------------------- 调用

/// 调一次 guest 的 `run`，把回执变成 [`Output`]。
///
/// `state` 与 `attachments` 走**头区**（`state` / `attachments` 是宿主消费的键）：这样
/// `Pie::settle_output` / `meta["state"]` 那套一行都不用改，bin tool 与 wasm 工具同一条投递路。
async fn invoke(
    path: &Path,
    ctx: &Ctx,
    args: &Value,
    state: Value,
    limit: Duration,
) -> Result<Output, String> {
    // 整个 wasm 执行是**阻塞**的 → 丢给阻塞线程池（别占 tokio worker）。
    let path = path.to_path_buf();
    let ctx = ctx.clone();
    let args = args.clone();
    tokio::task::spawn_blocking(move || run_blocking(&path, &ctx, &args, &state, limit))
        .await
        .map_err(|e| format!("wasm 扩展的执行线程 panic 了: {e}"))?
}

fn run_blocking(
    path: &Path,
    ctx: &Ctx,
    args: &Value,
    state: &Value,
    limit: Duration,
) -> Result<Output, String> {
    let (mut store, instance) = tool_instance(path, ctx.clone(), limit)?;

    let input = json!({
        "args": args,
        "state": state,
        "tool": ctx.call.name,
    })
    .to_string();

    let reply = instance.call_run(&mut store, &input).map_err(|e| {
        // epoch 到期 = 被硬超时打死（实例已随之作废、状态全丢）。
        // ⚠ 不能用 `e.to_string()` 猜：wasmtime 的 `Display` 只给 wasm backtrace，trap 本体在
        // **source 链**上（实测），所以要顺着链 downcast 到 `Trap`。
        let text = e.to_string();
        if is_epoch_trap(&e) {
            format!(
                "wasm 扩展 {} 超过 {}s 没返回，已被 epoch 硬超时打断（实例作废、状态丢失）",
                path.display(),
                limit.as_secs()
            )
        } else {
            format!("wasm 扩展 {} 执行失败: {text}", path.display())
        }
    })?;

    // 出参形状与 bin 工具**同一份**（`tools::Reply`：body / spill / limits / state /
    // attachments / meta）—— 两个执行器只在这里分家。
    let out: crate::tools::Reply = serde_json::from_str(&reply).map_err(|e| {
        format!(
            "wasm 扩展 {} 回的不是合法 JSON: {e}（原文：{}）",
            path.display(),
            head(&reply)
        )
    })?;
    Ok(out.into_output(ctx, Status::Success, ""))
}

/// 建 store + 挂 linker + 实例化 **tool 世界**（`run` 与 `manifest` 共用这一段）。
///
fn tool_instance(
    path: &Path,
    ctx: Ctx,
    limit: Duration,
) -> Result<(Store<StoreData>, bindings::Tool), String> {
    let component = component(path)?;
    let engine = engine();
    let mut store = Store::new(engine, StoreData::new(ctx));
    arm(&mut store, limit);

    let mut linker: Linker<StoreData> = Linker::new(engine);
    bindings::Tool::add_to_linker::<_, StoreData>(&mut linker, |s| s)
        .map_err(|e| format!("wasm 扩展 {} 的 host 接口挂不上: {e}", path.display()))?;
    // WASI p2（guest 带 std 就一定会 import 它）。
    wasmtime_wasi::p2::add_to_linker_sync(&mut linker)
        .map_err(|e| format!("wasm 扩展 {} 的 WASI 接口挂不上: {e}", path.display()))?;

    let instance = bindings::Tool::instantiate(&mut store, &component, &linker)
        .map_err(|e| format!("wasm 扩展实例化失败 {}: {e}", path.display()))?;
    Ok((store, instance))
}

/// 问组件要一次 `manifest`（同步；跑在启动路径上，所以有 [`MANIFEST_LIMIT`]）。
fn manifest(path: &Path) -> Result<String, String> {
    let (mut store, instance) = tool_instance(path, Ctx::default(), MANIFEST_LIMIT)?;
    instance.call_manifest(&mut store).map_err(|e| {
        if is_epoch_trap(&e) {
            format!(
                "`manifest` 超过 {}s 没返回，已被 epoch 硬超时打断（组件被跳过）",
                MANIFEST_LIMIT.as_secs()
            )
        } else {
            format!("调用 `manifest` 失败: {e}")
        }
    })
}

/// 这个错误是不是 **epoch deadline 到期**（= 硬超时打断）。
///
/// 顺着 `source()` 链找 `Trap::Interrupt`：wasmtime 的顶层 `Display` 只有 backtrace，
/// 光看字符串会漏（第一版就是这么漏的）。
fn is_epoch_trap(err: &wasmtime::Error) -> bool {
    let mut cur = Some(err.as_ref() as &(dyn std::error::Error + 'static));
    while let Some(e) = cur {
        if let Some(trap) = e.downcast_ref::<wasmtime::Trap>() {
            return matches!(trap, wasmtime::Trap::Interrupt);
        }
        cur = e.source();
    }
    false
}

/// 报错信息里回显的原文片段（字节安全：按字符边界退）。
fn head(text: &str) -> String {
    const MAX: usize = 200;
    if text.len() <= MAX {
        return text.to_string();
    }
    let end = (0..=MAX)
        .rev()
        .find(|i| text.is_char_boundary(*i))
        .unwrap_or(0);
    format!("{}…", &text[..end])
}

// ---------------------------------------------------------------- 常驻扩展

/// **常驻实例**：建会话时实例化一次，之后收事件回调（`events` facet）。
///
/// 与 [`WasmTool`]（每次调用一个新 `Store`）的分工：工具是「一次调用一个结果」，
/// 扩展要**活着**才能收事件、记住自己的状态（`docs/wasm-extension.md §2.1`）。
pub struct LoadedExtension {
    pub(crate) system_note: Option<String>,
    /// 扩展名（= 文件名主干，日志里用）。
    pub name: String,
    /// 常驻的 store。`Store` 不是 `Sync`，所以包一层 `Mutex`（事件从回合线程同步派发）。
    store: Mutex<Store<StoreData>>,
    /// 按键路径上一旦出错就置位：`on-key` 是高频路径，坏扩展不能每按一下刷一条告警。
    warned: std::sync::atomic::AtomicBool,
    instance: bindings_ext::Extension,
}

impl LoadedExtension {
    /// 实例化一个扩展。`ctx` 是它的初始上下文（会话投影 / 取消信号 / 状态槽）。
    pub fn load(path: &Path, ctx: Ctx) -> Result<Self, String> {
        let component = component(path)?;
        let engine = engine();
        let mut store = Store::new(engine, StoreData::new(ctx));
        arm(&mut store, HARD_LIMIT);
        let mut linker: Linker<StoreData> = Linker::new(engine);
        bindings_ext::Extension::add_to_linker::<_, StoreData>(&mut linker, |s| s)
            .map_err(|e| format!("扩展 {} 的 host 接口挂不上: {e}", path.display()))?;
        wasmtime_wasi::p2::add_to_linker_sync(&mut linker)
            .map_err(|e| format!("扩展 {} 的 WASI 接口挂不上: {e}", path.display()))?;
        let raw = linker
            .instantiate(&mut store, &component)
            .map_err(|e| format!("扩展实例化失败 {}: {e}", path.display()))?;
        let instance = bindings_ext::Extension::new(&mut store, &raw)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        // Optional export outside the required WIT world. Older event components need no changes.
        let system_note =
            if let Ok(f) = raw.get_typed_func::<(), (String,)>(&mut store, "system-note") {
                arm(&mut store, MANIFEST_LIMIT);
                match f.call(&mut store, ()) {
                    Ok((note,)) => Some(note),
                    Err(e) => return Err(format!("system-note: {e}")),
                }
            } else {
                None
            };
        Ok(Self {
            system_note,
            name: path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("extension")
                .to_string(),
            store: Mutex::new(store),
            warned: std::sync::atomic::AtomicBool::new(false),
            instance,
        })
    }

    /// 问一次「这个键要不要吞掉」。`true` = 消费（输入框收不到）。
    ///
    /// fail-open：trap / 超时 / 报错都按「没消费」处理，并且**每个实例只告警一次**
    /// （按键是高频路径，坏扩展不能每按一下就刷一条）。
    pub fn on_key(&self, key: &KeyInput) -> bool {
        let mut store = self.store.lock_ok();
        arm(&mut store, EXT_KEY_LIMIT);
        let k = bindings_ext::exports::pie::ext::events::Key {
            code: key.code.clone(),
            ctrl: key.ctrl,
            alt: key.alt,
            shift: key.shift,
        };
        match self.instance.pie_ext_events().call_on_key(&mut *store, &k) {
            Ok(consumed) => consumed,
            Err(e) => {
                if !self.warned.swap(true, std::sync::atomic::Ordering::Relaxed) {
                    crate::notice::warn(format!(
                        "[wasm:{}] on-key 失败（按键一律放行，后续不再重复告警）：{e}",
                        self.name
                    ));
                }
                false
            }
        }
    }

    // 嵌套工具和后台流可能在 guest 持锁时发出。跳过忙碌的实例，防止自锁。
    pub(crate) fn on_event(&self, name: &str, data: &mut Value, ctx: &Ctx) -> Option<String> {
        let Ok(mut store) = self.store.try_lock() else {
            return None;
        };
        store.data_mut().ctx.session = ctx.session.clone();
        store.data_mut().ctx.config = ctx.config.clone();
        store.data_mut().event = Some(CurrentEvent {
            kind: name.into(),
            data: data.clone(),
        });
        arm(&mut store, EXT_EVENT_LIMIT);
        let result = self.instance.pie_ext_events().call_on_event(&mut *store);
        let event = store.data_mut().event.take()?;
        match result {
            Ok(reason) => {
                if reason.is_none() {
                    *data = event.data
                }
                reason
            }
            Err(e) => {
                crate::notice::warn(format!("[wasm:{}] {name} 失败：{e}", self.name));
                None
            }
        }
    }

    /// 这个扩展要收哪些事件名（guest 自报；自报失败 = 空名单，什么也收不到）。
    ///
    pub fn subscribe(&self) -> Vec<String> {
        let mut store = self.store.lock_ok();
        arm(&mut store, EXT_EVENT_LIMIT);
        match self.instance.pie_ext_events().call_subscribe(&mut *store) {
            Ok(names) => {
                use crate::event::Topic;
                let mut out = Vec::new();
                for name in names {
                    if Topic::valid(&name) {
                        for t in Topic::ALL {
                            if t.matches(&name) && !out.iter().any(|s| s == t.name()) {
                                out.push(t.name().into());
                            }
                        }
                    } else {
                        crate::notice::warn(format!("未知订阅 {name}"))
                    }
                }
                out
            }
            Err(e) => {
                crate::notice::warn(format!(
                    "[wasm:{}] subscribe 失败（什么也收不到）：{e}",
                    self.name
                ));
                Vec::new()
            }
        }
    }
}

/// 一个会话装载的**全部**扩展（串上订阅凭据一起活：`Subscription` 一 drop 就退订）。
#[derive(Default)]
pub struct WasmExtensions {
    pub instances: Vec<std::sync::Arc<LoadedExtension>>,
    /// 订阅凭据（只为保活）。
    ///
    /// `wasm` 模块收窄成 `pub(crate)` 后外面读不到它了，但**不能删**：它一 drop 就退订。
    #[allow(dead_code)]
    pub subs: Vec<crate::event::Subscription>,
}

impl WasmExtensions {
    /// 按键分派：**按注册顺序**问每个实例，第一个说「消费」的就吞掉。
    pub fn on_key(&self, key: &KeyInput) -> bool {
        self.instances.iter().any(|ext| ext.on_key(key))
    }
}

/// 扫一个目录里的 `*.wasm`（按文件名排序；目录不存在 = 空）。
/// 一个 `.wasm` 导出了哪些 facet（看组件类型，**不实例化**）。
///
/// 判据是导出名（`wit/v1/pie.wit` 的两个 world）：
/// - `manifest` → **工具**（world `tool`：靠它自报名字/描述/参数，等价 bin 工具的 `--schema`）；
/// - `pie:ext/events…` → **扩展**（world `extension`）。
///
/// 两者可以同时为真（组件自己合成的 world 里两个都导出）—— 调用方按需分别接。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Facets {
    pub tool: bool,
    pub events: bool,
}

impl Facets {
    pub fn any(&self) -> bool {
        self.tool || self.events
    }
}

pub fn facets(path: &Path) -> Result<Facets, String> {
    let mut out = Facets::default();
    for name in export_names(path)? {
        if name == "manifest" {
            out.tool = true;
        }
        if name.starts_with("pie:ext/events") {
            out.events = true;
        }
    }
    Ok(out)
}

/// 组件导出的名字（不实例化，只看类型）。
fn export_names(path: &Path) -> Result<Vec<String>, String> {
    let component = component(path)?;
    Ok(component
        .component_type()
        .exports(engine())
        .map(|(name, _)| name.to_string())
        .collect())
}

// ---------------------------------------------------------------- 加载

/// 一个 `.wasm` 自报的**一条**工具定义（`export manifest` 里的一个 `tools` 条目）。
///
/// 为什么 manifest 在 wasm **里面**而不是旁边一个 json：`run` 的边界是 JSON 串（见模块头），
/// 类型推不出 `parameters`；但把 schema 放旁边文件就得靠**文件名配对**——改名 / 拷漏 / 放错目录
/// 都是**静默降级**（名字退成文件名、`parameters` 退成 `{}`，模型当场变瞎）。现在它和代码同生共死，
/// 说的就是它真正要跑的那份东西（描述、参数、超时全在 guest 的源码里）。
///
/// 一个组件可以贡献**多条**（`run` 靠入参里的 `tool` 分派），所以加载入口是 [`Self::load_all`]。
#[derive(Debug, Clone)]
pub struct WasmTool {
    pub name: String,
    pub description: String,
    system_note: Option<String>,
    extension: String,
    extension_note: Option<String>,
    pub parameters: Value,
    pub path: PathBuf,
    /// 自报的 `timeout_seconds`（`0` = 不限时）；真正生效的由
    /// [`crate::tools::effective_timeout`] 算（参数 `timeout_seconds` 会盖掉它）。
    pub timeout_seconds: Option<u64>,
}

/// `manifest` 的**信封**（单条工具的形状见 [`crate::tools::bintool::Schema`]，两边共用）。
///
/// ```json
/// { "contract": 1,
///   "tools": [ { "name": "safe_bash", "description": "…", "parameters": { … } } ] }
/// ```
///
/// 信封从第一天就是**列表**（单工具的组件写一条）：“一个组件注册几个工具”不该是破坏性变更。
#[derive(Debug, serde::Deserialize)]
struct Envelope {
    name: Option<String>,
    system_note: Option<String>,
    #[serde(default = "crate::tools::bintool::one")]
    contract: u32,
    #[serde(default)]
    tools: Vec<crate::tools::bintool::Schema>,
}

/// `manifest` 探针的上限：**跑在启动路径上**，一个卡住的组件不能把 pie 拖死
/// （与 bin 工具的 `--schema` 探测同一档，只是 wasm 实例化比起进程便宜，所以更短）。
const MANIFEST_LIMIT: Duration = Duration::from_secs(2);

/// `timeout_seconds = 0`（不限时）在 wasm 上落到的预算：epoch 是唯一能把一口气死循环的 guest 打死的
/// 手段（真不限时 = 永久占住一个阻塞线程），所以给一个「等价于不限时」的有限值。
const NO_LIMIT: Duration = Duration::from_secs(24 * 3600);

/// 把 `manifest` 的文本编成若干条工具定义（包在 [`WasmTool::load_all`] 里的纯函数：
/// 探针要一个真组件，而“信封怎么解”值得单独测试）。
fn parse_manifest(path: &Path, text: &str) -> Result<Vec<WasmTool>, String> {
    let envelope: Envelope = serde_json::from_str(text.trim()).map_err(|e| {
        format!(
            "`manifest` 回的不是合法 JSON: {e}（原文：{}）",
            head(text.trim())
        )
    })?;
    if envelope.contract != 1 {
        return Err(format!(
            "`manifest` 的 contract 是 {}，这个 pie 只认 1",
            envelope.contract
        ));
    }
    if envelope.tools.is_empty() {
        return Err("`manifest` 的 `tools` 是空的（至少写一条）".to_string());
    }
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or_else(|| format!("wasm 扩展名字取不出来: {}", path.display()))?;

    let mut out: Vec<WasmTool> = Vec::new();
    for schema in envelope.tools {
        let spec = schema
            .finish(stem, "wasm 工具")
            .map_err(|e| format!("`manifest` 不合规：{e}"))?;
        if out.iter().any(|tool| tool.name == spec.name) {
            return Err(format!("`manifest` 里工具名 `{}` 重复", spec.name));
        }
        out.push(WasmTool {
            name: spec.name,
            description: spec.description,
            system_note: spec.system_note,
            extension: envelope
                .name
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(stem)
                .to_owned(),
            extension_note: envelope.system_note.clone(),
            parameters: spec.parameters,
            path: path.to_path_buf(),
            timeout_seconds: spec.timeout_seconds,
        });
    }
    Ok(out)
}

impl WasmTool {
    /// 问组件要一次 manifest（`export manifest: func() -> string`），编成若干条工具定义。
    ///
    /// 任何一步失败都影响**整个组件**（调用方跳过 + 告警）：旧格式（只导出 `run`）、
    /// 不是合法 JSON、`tools` 为空、名字重复 / 不合法、`parameters` 缺失。
    pub fn load_all(path: &Path) -> Result<Vec<Self>, String> {
        // 旧格式与坏组件在这儿就说明白，别让用户去猜 wasmtime 的实例化报错。
        let names = export_names(path)?;
        if !names.iter().any(|n| n == "manifest") {
            return Err(
                "缺 `manifest` 导出：wasm 工具要自报名字/描述/参数（`export manifest: func() -> string`，\
                 见 wit/v1/pie.wit）——旧格式的组件（只有 `run`）请用新版 WIT 重编一次"
                    .to_string(),
            );
        }
        if !names.iter().any(|n| n == "run") {
            return Err("缺 `run` 导出（工具组件要同时导出 `manifest` 与 `run`）".to_string());
        }

        let text = manifest(path)?;
        parse_manifest(path, &text)
    }

    /// 装载成一个 `CallFn`（每次调用：新 `Store` → 调 `run` → 丢）。
    fn call_fn(&self) -> CallFn {
        let path = self.path.clone();
        let manifest = self.timeout_seconds;
        std::sync::Arc::new(move |args: Value, ctx: Ctx| {
            let path = path.clone();
            Box::pin(async move {
                // `state` 从会话槽里取「本工具上一次交回的那份」；没有就是 `{}`。
                let state = ctx
                    .state
                    .inner
                    .get(&ctx.call.name)
                    .unwrap_or_else(|| json!({}));
                // 超时：`args.timeout_seconds`（模型给的 / 配置注入的默认值）> 自报的 > 缺省。
                // `timeout_seconds` 是宿主的参数 → 算完就摘掉，guest 看不到。
                let mut args = args;
                let limit = crate::tools::effective_timeout(
                    crate::tools::take_timeout_param(&mut args),
                    manifest,
                );
                // wasm 没有「真·不限时」：epoch 是唯一能把一口气死循环的 guest 打死的手段
                // （把它放跑 = 占死一个阻塞线程），所以 `0` 落到一个很长的有限预算。
                invoke(&path, &ctx, &args, state, limit.unwrap_or(NO_LIMIT))
                    .await
                    .map_err(OpError)
            })
        })
    }

    /// 装进注册表（重名 → 报错，由调用方跳过这个工具）。
    pub fn install(&self, registry: Registry) -> Result<Registry, String> {
        if registry.get(self.name.as_str()).is_some() {
            return Err(format!("工具已存在: {}（wasm 扩展被跳过）", self.name));
        }
        // 与 bin 工具同一套：schema 里加宿主的 `timeout_seconds`，调用时从 `args` 摘走。
        let mut registry = registry;
        registry.define(
            &self.name,
            &self.description,
            crate::tools::with_timeout_param(&self.parameters),
            self.call_fn(),
            [("tool".into(), crate::Export::Default)].into(),
        )?;
        Ok(registry
            .with_static_note(&self.name, self.system_note.clone())
            .in_extension(&self.name, &self.extension, self.extension_note.clone()))
    }
}

// ---------------------------------------------------------------- 冒烟测试（可选）

/// wasm 执行器的**端到端**冒烟测试：需要一个**真的 guest 组件**（本仓不把 `.wasm` 提交进 git）。
///
/// 没设对应的环境变量就**直接跳过** —— 一个需要外部二进制的用例不该让默认 `cargo test` 变红
/// （与 `repl` 那边「没装 IPython 就跳过」、`extensions` 里那几条同一条风格）。
///
/// ```sh
/// # 一、最简单的 tool guest（见本模块头）
/// rustup target add wasm32-wasip2
/// cargo new --lib /tmp/wasmguest && cd /tmp/wasmguest
/// #   Cargo.toml: crate-type = ["cdylib"]；依赖 wit-bindgen = "0.63"
/// #   src/lib.rs: mod bindings { wit_bindgen::generate!({ path: "wit", world: "tool" }) }
/// #               impl bindings::Guest for Component {
/// #                   fn manifest() -> String { r#"{"contract":1,"tools":[…]}"#.to_string() }
/// #                   fn run(input: String) -> String { … }
/// #               }
/// #               bindings::export!(Component with_types_in bindings);
/// cp /path/to/pie/wit/v1/pie.wit wit/
/// cargo build --release --target wasm32-wasip2
///
/// # 二、events facet 的扩展（world 换 `extension`，实现 exports::pie::ext::events::Guest）
/// # 三、本仓示例：examples/wasm-safe-bash（见 docs/wasm-extension.md §10.1）
///
/// PIE_WASM_GUEST=…/wasmguest.wasm \
/// PIE_WASM_EXT=…/wasmext.wasm \
/// PIE_WASM_SAFE_BASH=/path/to/pie/examples/wasm-safe-bash/target/wasm32-wasip2/release/wasm_safe_bash.wasm \
///   cargo test --features wasm wasm::tests
/// ```
#[cfg(test)]
mod tests {
    use crate::sync::LockExt;
    use crate::tools::{Ctx, Registry, SessionView};
    use crate::ui::{Msg, Notice, TabOp};
    use crate::wasm::WasmTool;
    use std::path::Path;

    #[test]
    fn stores_isolate_current_events_and_wait_time() {
        use super::bindings::pie::ext::current_event::Host;
        use super::{CurrentEvent, StoreData, arm, engine};
        use std::time::Duration;

        let ctx = Ctx::default();
        let mut first = wasmtime::Store::new(engine(), StoreData::new(ctx.clone()));
        let mut second = StoreData::new(ctx);
        first.data_mut().event = Some(CurrentEvent {
            kind: "step/started".into(),
            data: serde_json::json!({"step":1}),
        });
        first.data_mut().user_wait = Duration::from_secs(5);
        second.set_data("{}".into());
        assert_eq!(second.kind(), "");
        assert_eq!(second.user_wait, Duration::ZERO);
        assert_eq!(first.data().event.as_ref().unwrap().data["step"], 1);
        arm(&mut first, Duration::from_secs(1));
        assert_eq!(first.data().user_wait, Duration::ZERO);
    }

    /// 装载一个组件，取它报的**第一条**工具（冒烟用的 guest 每个只报一条）。
    fn load_one(path: &Path) -> WasmTool {
        WasmTool::load_all(path)
            .expect("读 manifest / wasm 失败")
            .into_iter()
            .next()
            .expect("manifest 里一条工具都没有")
    }

    /// 信封（`{"contract":1,"tools":[…]}`）的解析：**一个组件报几个就注册几个**。
    ///
    /// 用不用真组件：探针要一个 `.wasm`，而“信封怎么解”是纯逻辑，所以直接调 `parse_manifest`。
    #[test]
    fn manifest_envelope_is_a_list_and_validates_each_entry() {
        use super::parse_manifest;
        let path = Path::new("/tmp/two_tools.wasm");

        let manifest = r#"{"contract":1,"name":"pair","system_note":"A & B","tools":[
            {"name":"a","parameters":{},"system_note":"<first>"},
            {"name":"b","parameters":{}}
        ]}"#;
        let mut reg = crate::tools::Registry::empty(Default::default());
        for tool in parse_manifest(path, manifest).unwrap() {
            reg = tool.install(reg).unwrap();
        }
        let xml = reg.capabilities(path, &Default::default());
        assert_eq!(
            xml,
            r#"<extension name="pair">
  <note>A &amp; B</note>
  <tool name="a">&lt;first&gt;</tool>
</extension>"#
        );

        // ① 两条 → 两条（名字/超时各自生效，没写 name 的退成文件名主干）
        let ok = r#"{"contract":1,"tools":[
            {"name":"a","description":"甲","parameters":{"type":"object"},"timeout_seconds":7},
            {"description":"乙","parameters":{}}
        ]}"#;
        let tools = parse_manifest(path, ok).expect("两条该都解出来");
        assert_eq!(tools.len(), 2, "tools 几条就几条：{tools:?}");
        assert_eq!(tools[0].name, "a");
        assert_eq!(tools[0].timeout_seconds, Some(7));
        assert_eq!(tools[1].name, "two_tools", "没写 name → 文件名主干");
        assert_eq!(
            tools[1].timeout_seconds, None,
            "没写 timeout_seconds → 走缺省"
        );

        // ② 缺 `parameters`：不降级成 `{}`（那会让模型看不见参数），整份拒掉
        let no_parameters = r#"{"tools":[{"name":"a"}]}"#;
        assert!(
            parse_manifest(path, no_parameters)
                .expect_err("缺 parameters 该报错")
                .contains("parameters"),
            "错误该点名 `parameters`"
        );

        // ③ 撞名：同一份 manifest 里两条同名 → 整份拒掉
        let dup = r#"{"tools":[{"name":"a","parameters":{}},{"name":"a","parameters":{}}]}"#;
        assert!(
            parse_manifest(path, dup)
                .expect_err("撞名该报错")
                .contains("重复"),
            "错误该说清是重名"
        );

        // ④ 空列表 / 不认识的 contract：都拒
        assert!(parse_manifest(path, r#"{"tools":[]}"#).is_err());
        assert!(parse_manifest(path, r#"{"contract":2,"tools":[{"parameters":{}}]}"#).is_err());
    }

    /// sink（`ui::install`）是**进程级**的，而 cargo 默认并行跑同一 module 的
    /// 用例 —— 不串行化的话「谁最后装谁赢」，断言会随机看别人的 sink（历史上有过这种假红）。
    async fn serial() -> tokio::sync::MutexGuard<'static, ()> {
        static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        LOCK.lock().await
    }

    /// 端到端：装载 → 调用 → 拿回正文 + `state`。
    ///
    /// 断言只看「host imports 真的通了」这件事：正文里应该有 guest 从 `host.session()` 读到的
    /// 模型名与 cwd，`state` 应该被交回成头区里的 `state` 键（宿主消费键）。
    #[tokio::test]
    async fn guest_reads_session_state_and_returns_state() {
        let _serial = serial().await;
        let Ok(guest) = std::env::var("PIE_WASM_GUEST") else {
            eprintln!("跳过：没设 PIE_WASM_GUEST（见本文件头部）");
            return;
        };

        // 给 guest 一个能嵌套调用的真工具（`call-tool("read", …)`）。
        const MARKER: &str = "NESTED-OK";
        std::fs::write("/tmp/pie-wasm-smoke.txt", format!("{MARKER}\n")).expect("写测试文件");

        // **一个**出口：叙事帧（`Msg::Notice`）与结构化消息都进这里。
        //
        // `Ask` 在这里**代替用户回答**：这一条用例验的是「host → 前端 → 回执 → guest」整条路通，
        // 不模拟真实按键（那部分在 `tui::app` 的单测里）。
        let seen: std::sync::Arc<std::sync::Mutex<Vec<Notice>>> = Default::default();
        let sink = seen.clone();
        let tabs: std::sync::Arc<std::sync::Mutex<Vec<Msg>>> = Default::default();
        let tab_sink = tabs.clone();
        let _guard = crate::ui::install(move |msg| {
            if let Msg::Notice(notice) = msg {
                sink.lock_ok().push(notice);
                return;
            }
            if let Msg::Ask { ask, reply } = &msg {
                // select / confirm / input 各给一种答案
                let value = match ask.kind {
                    crate::ui::AskKind::Input { .. } => "sk-typed",
                    crate::ui::AskKind::Confirm => "true",
                    crate::ui::AskKind::Select { .. } => "b", // 第二项
                };
                let _ = reply.send(crate::ui::Answer::Value(value.to_string()));
            }
            tab_sink.lock_ok().push(msg);
        });

        let tool = load_one(Path::new(&guest));
        let registry = tool
            .install(Registry::empty(Default::default()).tool::<crate::tools::Read>("read"))
            .expect("装不进注册表（重名？）");

        // `Ctx.tools` 在**生产**里是 `Session` 每回合注入的（`Pie::turn`），测试里手动接一份。
        let ctx = Ctx {
            call: crate::ctx::CallInfo {
                name: tool.name.clone(),
                ..Default::default()
            },
            tools: Some(std::sync::Arc::new(registry.clone())),
            config: std::sync::Arc::new(crate::config::Config {
                model: "smoke-model".into(),
                reasoning_effort: "low".into(),
                ..Default::default()
            }),
            session: SessionView {
                id: "s-smoke".to_string(),
                path: "/tmp/pie-smoke".into(),
                cwd: "/tmp".into(),
                title: "t".to_string(),
                ..Default::default()
            },
            ..Ctx::default()
        };

        let out = registry
            .dispatch(&tool.name, &serde_json::json!({"x": 1}), ctx)
            .await
            .expect("调用失败");

        let text = out.to_text();
        assert!(
            text.contains("smoke-model"),
            "guest 应该读到 host.session().model：{text:?}"
        );
        assert!(text.contains("/tmp"), "guest 应该读到 cwd：{text:?}");
        assert!(
            text.contains("cancelled=false"),
            "没取消时 is-cancelled() 应该是 false：{text:?}"
        );
        assert!(
            text.contains("nested=true"),
            "`call-tool(\"read\", …)` 应该把文件内容带回 guest（marker {MARKER}）：{text:?}"
        );
        assert!(
            text.contains("slept=true"),
            "sync `sleep` 应该成功（有界等待）：{text:?}"
        );
        // 对话框：三条 host 函数各自拿到回执（confirm → true、select → 第二项、input → 文本）
        assert!(
            text.contains("confirmed=true")
                && text.contains("picked=b")
                && text.contains("typed=sk-typed"),
            "`ui.select` / `confirm` / `input` 应该把用户的答案带回 guest：{text:?}"
        );
        // 进度块：以「扩展名:自己的 key」的形态推进同一个 sink（叙事帧）。
        let notices = seen.lock_ok();
        assert!(
            notices
                .iter()
                .any(|n| matches!(n, Notice::Progress { key, .. }
                    if key == &format!("{}:job", tool.name))),
            "`ui.progress` 该推进 sink：{notices:?}"
        );
        drop(notices);

        // tab 面板 + 状态段：都从 `ui` 这条出口出来，key 带扩展名前缀
        let tabs = tabs.lock_ok();
        let tab_key = crate::ui::tab_key(&tool.name, "board");
        assert!(
            tabs.iter().any(
                |m| matches!(m, crate::ui::Msg::Tab { key, op: TabOp::Open { label } }
                if key == &tab_key && label == "B")
            ),
            "`ui.tab-open` 该推进 sink：{} 条消息",
            tabs.len()
        );
        assert!(
            tabs.iter().any(
                |m| matches!(m, crate::ui::Msg::Tab { key, op: TabOp::Push { lines } }
                if key == &tab_key && lines.len() == 1 && lines[0].text.contains("扩展面板"))
            ),
            "`ui.tab-push` 该把行推过来：{} 条消息",
            tabs.len()
        );
        assert!(
            tabs.iter()
                .any(|m| matches!(m, crate::ui::Msg::Status { key, text }
                if key == &format!("{}:mode", tool.name)
                    && text.as_deref() == Some("fast"))),
            "`ui.status` 该走 ui 这条出口：{} 条消息",
            tabs.len()
        );

        assert!(
            out.headers.iter().any(|(k, _)| k == "state"),
            "guest 交回的 state 应该进头区（宿主消费键）：{text:?}"
        );
    }

    /// 扩展（`events` facet）：常驻实例收到 `tool/requested` 后可以**否决**。
    ///
    /// 用 `PIE_WASM_EXT` 指向一个导出 `events.on-tool-call` 的组件（见本文件头部）。
    #[tokio::test]
    async fn extension_can_veto_a_tool_call() {
        let _serial = serial().await;
        let Ok(ext) = std::env::var("PIE_WASM_EXT") else {
            eprintln!("跳过：没设 PIE_WASM_EXT（见本文件头部）");
            return;
        };

        let view = SessionView {
            id: "s-ext".to_string(),
            cwd: "/tmp".into(),
            ..SessionView::default()
        };
        let mut ctx = Ctx {
            config: crate::Config {
                model: "ext-model".into(),
                ..Default::default()
            }
            .into(),
            session: view.clone(),
            ..Default::default()
        };
        ctx.call.name = "wasmext".into();
        let loaded = crate::wasm::LoadedExtension::load(std::path::Path::new(&ext), ctx.clone())
            .expect("扩展装不起来");

        // 命中策略 → 否决（理由原样回给宿主）
        let mut deny = serde_json::json!({"call_id":"call-1","name":"bash","arguments":{"command":"rm -rf /tmp/x"}});
        let verdict = loaded.on_event("tool/requested", &mut deny, &ctx);
        assert!(
            verdict.as_deref().is_some_and(|r| r.contains("策略拒绝")),
            "该被否决：{verdict:?}"
        );

        // 没命中 → 放行
        let mut allow =
            serde_json::json!({"call_id":"call-2","name":"bash","arguments":{"command":"ls"}});
        assert!(
            loaded
                .on_event("tool/requested", &mut allow, &ctx)
                .is_none()
        );

        // 按键拦截：扩展只认 ctrl+t，别的放行
        let key = |code: &str, ctrl: bool| crate::wasm::KeyInput {
            code: code.to_string(),
            ctrl,
            alt: false,
            shift: false,
        };
        assert!(loaded.on_key(&key("char:t", true)), "ctrl+t 该被消费");
        assert!(!loaded.on_key(&key("char:x", true)), "ctrl+x 不该被消费");
        assert!(!loaded.on_key(&key("char:t", false)), "裸 t 不该被消费");
    }

    /// 死循环的 guest 必须被 **epoch 硬超时**打死（`docs/wasm-extension.md §2.3` 的第三档）。
    ///
    /// 用到 guest 里的 `spin` 分支（1 秒预算直接给 `invoke`，不经 manifest）。
    #[tokio::test]
    async fn runaway_guest_is_killed_by_epoch_deadline() {
        let _serial = serial().await;
        let Ok(guest) = std::env::var("PIE_WASM_GUEST") else {
            eprintln!("跳过：没设 PIE_WASM_GUEST（见本文件头部）");
            return;
        };

        // **一个**出口：叙事帧与结构化消息都进这里（这里只收集，不画）。
        let seen: std::sync::Arc<std::sync::Mutex<Vec<Notice>>> = Default::default();
        let sink = seen.clone();
        let tabs: std::sync::Arc<std::sync::Mutex<Vec<crate::ui::Msg>>> = Default::default();
        let tab_sink = tabs.clone();
        let _guard = crate::ui::install(move |msg| {
            if let Msg::Notice(notice) = msg {
                sink.lock_ok().push(notice);
                return;
            }
            tab_sink.lock_ok().push(msg);
        });

        // 直接调 `invoke`（不经 registry）：这条用例验的是 **deadline**，与 manifest 那一层无关，
        // 所以可以自己指定 1 秒预算（manifest 里的 `timeout_seconds` 不是这条用例的对象）。
        let mut ctx = Ctx::default();
        ctx.call.name = "spin".into();

        let started = std::time::Instant::now();
        let err = crate::wasm::invoke(
            Path::new(&guest),
            &ctx,
            &serde_json::json!({"spin": true}),
            serde_json::json!({}),
            std::time::Duration::from_secs(1),
        )
        .await
        .expect_err("死循环的 guest 不该成功返回");
        let text = format!("{err:?}");

        assert!(
            text.contains("硬超时") || text.contains("超时"),
            "应该是 epoch 硬超时的错：{text}"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(30),
            "deadline 得真生效（1s 的预算，实际 {:?}）",
            started.elapsed()
        );
    }

    /// **用户在对话框上花的时间不算进工具的硬超时**（`StoreData::user_wait` + epoch 回调）。
    ///
    /// 场景：给 1 秒预算，而 guest 一开口就弹 `confirm`，用户想 1.2 秒才答。没有这条豁免的话，
    /// guest 一恢复执行就撞上已经过期的 deadline → 当场 trap，那次工作白做。这里断言它
    /// **正常跑完**（正文里 `confirmed=true`）。
    #[tokio::test]
    async fn waiting_for_the_user_does_not_burn_the_epoch_budget() {
        let _serial = serial().await;
        let Ok(guest) = std::env::var("PIE_WASM_GUEST") else {
            eprintln!("跳过：没设 PIE_WASM_GUEST（见本文件头部）");
            return;
        };

        // 每次 `Ask` 都「想」1.2 秒再答 —— 比 1 秒的预算还长
        let _ui_guard = crate::ui::install(|msg| {
            if let crate::ui::Msg::Ask { reply, .. } = msg {
                std::thread::sleep(std::time::Duration::from_millis(1200));
                let _ = reply.send(crate::ui::Answer::Value("true".to_string()));
            }
        });

        // 同样绕过 registry：只要 1 秒预算（manifest 里的 `timeout_seconds` 不是这条用例的对象）。
        let mut ctx = Ctx::default();
        ctx.call.name = "ask".into();
        let out = crate::wasm::invoke(
            Path::new(&guest),
            &ctx,
            &serde_json::json!({}),
            serde_json::json!({}),
            std::time::Duration::from_secs(1),
        )
        .await
        .expect("在对话框上多等一会儿不该被硬超时打死");
        let text = out.to_text();
        assert!(
            text.contains("confirmed=true"),
            "用户答 `true` 之后 guest 该继续往下跑：{text:?}"
        );
    }

    /// **`examples/wasm-safe-bash`**：跑命令，遇到 `rm` 先问用户。
    ///
    /// 这一条把 wasm 工具的三样能力串起来验：`host.confirm`（模态问用户）+ `host.call_tool`
    /// （嵌套调内置 `bash`）+ 输出转发（把 bash 自己的 `header!` 摘掉）。
    ///
    /// 三种情形：
    /// 1. 普通命令 → **不问**，直接跑（没有 Ask 到前端）；
    /// 2. `rm` + 用户答「取消」 → **不执行**（目录还在）；
    /// 3. `rm` + 用户答「确定」 → 执行（目录没了）。
    #[tokio::test]
    async fn safe_bash_asks_before_rm_and_honours_the_answer() {
        let _serial = serial().await;
        let Ok(guest) = std::env::var("PIE_WASM_SAFE_BASH") else {
            eprintln!("跳过：没设 PIE_WASM_SAFE_BASH（见本文件头部）");
            return;
        };

        // 前端：把问题记下来，按 `answer` 回复（默认「取消」）。
        let answer = std::sync::Arc::new(std::sync::Mutex::new(false));
        let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sink_answer = answer.clone();
        let sink_asked = asked.clone();
        let _ui_guard = crate::ui::install(move |msg| {
            if let crate::ui::Msg::Ask { ask, reply } = msg {
                sink_asked.lock_ok().push(format!(
                    "{}: {}",
                    ask.prompt,
                    ask.detail.unwrap_or_default()
                ));
                let ok = *sink_answer.lock_ok();
                let _ = reply.send(crate::ui::Answer::Value(ok.to_string()));
            }
        });

        let tool = load_one(Path::new(&guest));
        assert_eq!(
            tool.name, "safe_bash",
            "名字该来自组件自己的 `manifest`（不是文件名）"
        );
        let registry = tool
            .install(Registry::empty(Default::default()).tool::<crate::tools::Bash>("bash"))
            .expect("装不进注册表");

        // `Ctx.tools` 在**生产**里是 `Session` 每回合注入的（`Pie::turn`），测试里手动接一份。
        let ctx = || Ctx {
            call: crate::ctx::CallInfo {
                name: tool.name.clone(),
                ..Default::default()
            },
            tools: Some(std::sync::Arc::new(registry.clone())),
            ..Ctx::default()
        };

        let tmp = std::env::temp_dir().join(format!("pie-safe-bash-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).expect("建临时目录");
        let victim = tmp.join("victim");
        std::fs::create_dir_all(&victim).expect("建 victim");

        // ① 普通命令：不问、照跑
        let out = registry
            .dispatch(
                &tool.name,
                &serde_json::json!({"command": "echo safe-bash-ok"}),
                ctx(),
            )
            .await
            .expect("普通命令该跑成功");
        let text = out.to_text();
        assert!(
            text.contains("safe-bash-ok"),
            "bash 的正文该被转发：{text:?}"
        );
        assert!(
            !text.contains("header!"),
            "bash 自己的 `header!` 该被摘掉（不然是嵌套协议）：{text:?}"
        );
        assert!(asked.lock_ok().is_empty(), "不带 rm 的命令不该问用户");

        // ② 带 rm + 用户拒绝 → 不执行
        *answer.lock_ok() = false;
        let deny = registry
            .dispatch(
                &tool.name,
                &serde_json::json!({"command": format!("rm -rf {}", victim.display())}),
                ctx(),
            )
            .await
            .expect("拒绝不该让调用失败");
        assert!(
            deny.to_text().contains("用户拒绝"),
            "该说清「没跑」：{}",
            deny.to_text()
        );
        assert!(victim.exists(), "用户拒绝了，`rm` 绝不能真跑");
        assert_eq!(asked.lock_ok().len(), 1, "这条该问过一次");
        assert!(
            asked.lock().unwrap()[0].contains("rm"),
            "问题的详情里该带命令本身：{:?}",
            asked.lock().unwrap()[0]
        );

        // ③ 带 rm + 用户同意 → 执行
        *answer.lock_ok() = true;
        let ok = registry
            .dispatch(
                &tool.name,
                &serde_json::json!({"command": format!("rm -rf {}", victim.display())}),
                ctx(),
            )
            .await
            .expect("同意之后该跑成功");
        assert!(
            !victim.exists(),
            "用户同意了，`rm` 该真跑（输出：{}）",
            ok.to_text()
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }
}

// The guest ABI is synchronous. Wasmtime suspends guest execution for async host calls.
mod v2 {
    wasmtime::component::bindgen!({
        path:"../../wit/v2/pie.wit",world:"extension",
        imports:{default:async},
        exports:{default:async},
    });
}

impl v2::pie::operations::host::Host for StoreData {
    async fn emit(&mut self, topic: String, data: String) -> Result<(), String> {
        self.ctx.emit(
            &topic,
            serde_json::from_str(&data).map_err(|e| format!("data: {e}"))?,
        )
    }
    async fn submit(&mut self, method: String, params: String) -> Result<String, String> {
        let reg = self
            .ctx
            .tools
            .as_ref()
            .and_then(|r| r.operation(&method))
            .ok_or("unknown operation")?;
        if reg.owner == self.ctx.owner()
            || self.ctx.stack.contains(&format!("@{}", reg.owner))
            || (!reg.exports.contains_key("tool")
                || !matches!(reg.definition.handler, crate::Handler::Context(_)))
                && !matches!(
                    method.as_str(),
                    "turn/cancel" | "ui/notify" | "ui/status" | "ui/progress"
                )
        {
            return Err(format!("WASM denied: {method}"));
        }
        let params = serde_json::from_str(&params).map_err(|e| format!("params: {e}"))?;
        let receipt = self.ctx.submit(&method, params)?;
        let result = receipt.await.map_err(|e| e.to_string())?;
        // A completed operation may have failed with useful output. The WIT
        // error branch is reserved for rejected or unavailable operations.
        Ok(json!({
            "status": result.status.label(),
            "timeout_secs": result.status.timeout_secs(),
            "content": result.content,
            "headers": result.headers,
            "spill": serde_json::to_value(result.spill).map_err(|e| e.to_string())?,
            "attachments": serde_json::to_value(result.attachments).map_err(|e| e.to_string())?,
            "previews": serde_json::to_value(result.previews).map_err(|e| e.to_string())?,
        })
        .to_string())
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    contract: u32,
    name: String,
    system_note: Option<String>,
    #[serde(default)]
    operations: Vec<Declaration>,
    #[serde(default)]
    events: Vec<String>,
}
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Declaration {
    name: String,
    description: String,
    parameters: Value,
    #[serde(default)]
    exports: HashMap<String, Value>,
}
type Instance = (Store<StoreData>, v2::Extension);
type Instances = Mutex<HashMap<PathBuf, std::sync::Arc<tokio::sync::Mutex<Option<Instance>>>>>;

async fn instantiate(component: &Component) -> Result<Instance, String> {
    let mut linker = Linker::new(engine());
    v2::Extension::add_to_linker::<_, StoreData>(&mut linker, |s| s).map_err(|e| e.to_string())?;
    wasmtime_wasi::p2::add_to_linker_async(&mut linker).map_err(|e| e.to_string())?;
    let mut data = StoreData::new(Ctx::default());
    data.wasi = WasiCtxBuilder::new().build();
    let mut store = Store::new(engine(), data);
    arm(&mut store, MANIFEST_LIMIT);
    let instance = v2::Extension::instantiate_async(&mut store, component, &linker)
        .await
        .map_err(|e| e.to_string())?;
    Ok((store, instance))
}

async fn guest(path: &Path, mut ctx: Ctx, input: Value) -> Result<Value, String> {
    let slots = ctx.state.get_or_init(Instances::default);
    let slot = slots.lock_ok().entry(path.into()).or_default().clone();
    let mut locked = if ctx.stack.iter().any(|key| key.starts_with('@')) {
        slot.try_lock()
            .map_err(|_| "WASM nested instance is busy")?
    } else {
        slot.lock().await
    };
    // Take ownership during the call. Cancellation/traps discard the instance, including its Ctx.
    let (mut store, instance) = match locked.take() {
        Some(v) => v,
        None => instantiate(&component(path)?).await?,
    };
    ctx.stack.push(format!("@{}", ctx.owner()));
    store.data_mut().ctx = ctx;
    arm(&mut store, EXT_EVENT_LIMIT);
    let encoded = input.to_string();
    let response =
        tokio::time::timeout(EXT_EVENT_LIMIT, instance.call_invoke(&mut store, &encoded))
            .await
            .map_err(|_| "WASM operation timed out")?
            .map_err(|e| e.to_string())?;
    store.data_mut().ctx = Ctx::default();
    *locked = Some((store, instance));
    serde_json::from_str(&response?).map_err(|e| e.to_string())
}

fn declarations(path: &Path, manifest: Manifest) -> Result<Registry, String> {
    if manifest.contract != 2
        || !crate::tools::valid_tool_name(&manifest.name)
        || crate::op::reserved(&manifest.name)
        || manifest.events.is_empty() && manifest.operations.is_empty()
    {
        return Err("invalid contract 2 manifest".into());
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
        let path = path.to_owned();
        registry.define(
            &op.name,
            &op.description,
            op.parameters,
            std::sync::Arc::new(move |params, ctx| {
                let path = path.clone();
                Box::pin(async move {
                    let input = json!({"method":ctx.call.name,"params":params});
                    Ok(guest(&path, ctx, input).await?.into())
                })
            }),
            exports,
        )?;
    }
    for topic in manifest.events {
        let path = path.to_owned();
        registry.on(&topic, move |ev, ctx| {
            let path = path.clone();
            Box::pin(async move {
                let input = json!({"event":ev.name(),"data":ev.to_value()});
                let result = guest(&path, ctx, input).await?;
                if !result.is_null() {
                    ev.apply(result)?;
                }
                Ok(())
            })
        })?;
    }
    Ok(registry)
}
pub(crate) fn install(path: &Path, mut registry: Registry) -> Result<Registry, String> {
    if export_names(path)?.iter().any(|n| n == "invoke") {
        let component = component(path)?;
        let text = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| e.to_string())?
                .block_on(async {
                    let (mut store, instance) = instantiate(&component).await?;
                    instance
                        .call_manifest(&mut store)
                        .await
                        .map_err(|e| e.to_string())
                })
        })
        .join()
        .map_err(|_| "manifest panic")??;
        registry.merge(declarations(
            path,
            serde_json::from_str(&text).map_err(|e| e.to_string())?,
        )?)?;
    } else {
        for tool in WasmTool::load_all(path)? {
            registry = tool.install(registry)?;
        }
    }
    Ok(registry)
}
