# pie：wasm 扩展（设计稿）

> **状态**：`wasm` feature 可用。按域观察和三个 Hook 的现行接口见 [事件与 Hook](events.md)。本文定的是「扩展 = 一个 `.wasm` 组件」，以及它跟 pie 核心之间的
> `Ctx` / Registry / WIT 面。落地后取代 `docs/extension.md` 里的 pyplugin 那套（`S` 代理、json 行协议、
> 长活 Python 宿主）。
> 工具契约（`--help` / `--schema` / `@schema` / argv / 输出帧）见 **`docs/tool-contract.md`**，
> 本文是它的**第二个执行器**（`tool` facet）**加上扩展档**（`events` / `ui` facet）。
> 相关：`docs/internals.md`（代码约定）、`MEMORY.md`（当前状态）。

---

## 0. 一句话

**一个 `.wasm` 组件 = 一个加载单元**，带三个可选 facet：

| facet | 形态 | 实例生命周期 |
| --- | --- | --- |
| `tool` | 模型能调用的工具（和 bin tool 同契约） | **一次性**（一次调用一个实例；状态走 `state` 帧） |
| `events` | 事件订阅（`tool_call` 可否决 …） | **常驻**（会话级一份） |
| `ui` | 状态栏 / 通知 / 自定义 tab / 对话框 | 常驻（跟 `events` 同一个实例） |

三者共用**一个 `Ctx`**、**一套 WIT 类型**、**零 json 行协议**。`shplugin`（`.sh`）与 `pyplugin`（`.py`）
连同长活宿主传输（现在住 `src/repl/host.rs`）在插件这条路上的那一半一起退役 —— 工具走 bin
（`docs/tool-contract.md`），长活扩展走 wasm。

---

## 1. 先钉工具链事实（2026-11-20 查证，wasmtime v51.0.0）

| 事实 | 证据 |
| --- | --- |
| `component-model-async` 是 `wasmtime` crate 的**默认 feature** | `crates/wasmtime/Cargo.toml:130` 的 `default = [..., 'async', 'component-model-async', 'threads', 'stack-switching', ...]` |
| 异步 ABI 默认启用 | `config.rs:2658` `CM_ASYNC = cfg!(feature = "component-model-async")`；注释：「By default this crate feature is enabled」 |
| 异步 ABI 覆盖什么 | `async` 升降级 + **`future<T>` / `stream<T>` / `error-context`**（`config.rs:1321-1323`） |
| 并发 | `concurrency_support` 默认跟着同一 feature 开 → `Store::run_concurrent` / `Func::call_concurrent` / `StreamReader`（`config.rs:2770`、`:3501`） |
| guest 侧能写 async | wit-bindgen v0.63.0：`guest-rust` 有 **`Task` 句柄**；CLI 的 `--async` 已换成 `--sync`（async 成默认） |
| `stackful` 变体 | ⚠ wasmtime 原话「**very incomplete**」（`config.rs:1353`）→ **只用默认的 stackless async** |

**结论：guest 可以 `async`/`await`、可以用 `future`/`stream`、可以 spawn 任务。**
所以「协作式取消」是一条真 `await`，不需要轮询 hack。

---

## 2. 执行模型

### 2.1 两种实例

```
tool facet   ── 每次调用：instantiate → call → drop          （无状态，状态走 state 帧）
events/ui    ── 建会话时 instantiate，随会话存亡              （常驻，状态在 wasm heap 里）
同一个 .wasm 可以有多个 facet；按 export 什么决定实例化几次
```

**为什么工具不常驻**：工具是「一次调用一个结果」，常驻只带来状态污染与竞态。要跨调用留状态 →
用输出帧的 `state`（`docs/tool-contract.md §8.2`）。

⚠ 由此产生一个**已知缺口**：没有「常驻工具」这一档。唯一需要它的是 `repl`，而 repl 不迁（§8.1）。

### 2.2 编译产物共享、实例隔离

- `Engine` + 已编译 `Component` **进程级共享**（wasmtime 的编译缓存），
- 实例按会话（`events`/`ui`）或按调用（`tool`）新建 → 堆独立、状态天然隔离；
- guest `trap` **只死那一个实例**，宿主继续（顺手解决 `MEMORY.md` 里「工具 panic 未文本化」那条）。

### 2.3 取消：三档

| guest 在做什么 | 机制 | 代价 |
| --- | --- | --- |
| 调了任何 host 函数 | **host 在 import 入口检查** → 直接返回 `err cancelled` | 0（guest 不用配合） |
| `await` 着（`execute_tool` / `sleep` / `cancelled`） | 那个 future 以 `cancelled` 结束 | 0 |
| 纯 CPU 死循环、一次都不回 host | **epoch deadline → trap** | **实例报废、状态全丢** |

前两档是主路径（和 pi 的 `AbortSignal` 同构）；第三档是 pie 独有的兜底 —— pi 里不吃 signal 的工具
就是一直跑，没法杀。

### 2.4 慢 guest

常驻实例的调用一律带 deadline；超时 → 标记该实例 quarantine（本回合不再调它）+ 一条告警。
**渲染线程永远不直接调 guest**（见 §6.4）。

---

## 3. `Ctx`：一个类型，运行时能力检查

`ToolCtx` → **`Ctx`**（`crates/core/src/tools/core/contract.rs:342` 现在 6 个字段，改名 110 处 / 7 文件）。

```rust
#[derive(Clone)]
pub struct Ctx {
    // 身份 + 落地（今天已有）
    pub name: String,               // 工具名 / 扩展名
    pub cancel: Option<Cancel>,
    pub state: Arc<SessionState>,   // 会话级槽（按名字 key）
    pub storage: Storage,
    pub session_dir: Option<PathBuf>,
    // 注：会话文件（`PIE_TRANSCRIPT`）不存字段，由 `Ctx::transcript()` 从 `session_dir` 派生
    // 会话投影（只读快照）            ← pi: cwd / model / mode / sessionManager
    pub session: SessionView,       // id / path / cwd / model / effort / turn_count / title
    // 会话动作（排队到 apply point）   ← pi: compact() / abort()
    pub actions: Option<Actions>,   // 立即档只有 cancel；其余排队
    // 调别的工具                      ← pi: ExtensionToolContext.executeTool
    pub tools: Option<ToolInvoker>,
    // TUI                            ← pi: ExtensionUIContext
    pub ui: Option<Ui>,
}
```

### 3.1 一个类型，不做 pi 那样的三层 context

pi 有 `ExtensionContext` / `ExtensionToolContext` / `ExtensionCommandContext` 三层（`types.ts:351/409/427`），
工具拿到中间那层。Rust 里不做，理由：

1. **wasm 边界本来就是运行时**的 —— guest 可以调任意 host 函数，编译期分层对 guest 无约束力；
2. 泛型能力集会污染所有签名（`Ctx` 是按值 clone 反复传的）；
3. 三层类型唯一的受益者是 in-tree 调用方，而 in-tree 只有 5 个内置工具，纪律就够。

代价：`Option` 的错从编译期挪到运行期。缓解：给一组门面方法（`ctx.notify(..)` / `ctx.execute_tool(..)`）
内部 `ok_or(Unavailable)`，让调用方写不出裸 `unwrap`。

### 3.2 **没有权限分层**

「所有扩展都能访问所有功能」。唯一的门控是**存在性**，不是权限：

| 模式 | `Ctx::ui` |
| --- | --- |
| TUI | `Some` |
| `-p` 一次性 / `--mode json` | `None` |

其余能力（`execute_tool` / `actions` / `state` / 存储）无条件给。`-p` 模式下 `ui.notify` 静默丢弃
（fire-and-forget，无副作用）。

### 3.3 **不能「直接暴露 `Session` / `Pie`」**

三层理由，从硬到软：

1. **跨 wasm 边界物理上不可能**：WIT 只能传值或 `resource` 句柄。`resource session { model: func() -> string; … }`
   的实质就是「宿主持对象 + guest 拿句柄 + 每次调用回宿主」—— 形式上是暴露 Session，实质仍是白名单方法。
2. **in-tree 也不行**：`Session` 在 `aturn` 里是 `&mut` 独占的（整回合被任务握着）。改成
   `Arc<Mutex<Session>>` 会让状态栏每帧、llm 请求、TUI 全去抢锁，而 guest 回调进来时宿主持锁 →
   自锁。现在「回合中锁被任务握着 → 状态栏读 `Snapshot` 缓存」的结构（`tui/status.rs` 注释）就是
   为避开这个设计的。
3. **pi 自己也没这么做**：`ExtensionContext.sessionManager: ReadonlySessionManager` + 写靠方法
   （`abort()` / `compact()`）。

**所以正确形状是「同名同义」，不是「同对象」**：`Ctx` 的读方法对齐 `Session` 的 getter，写方法用
`Session` 的公开方法名（`ctx.set_model(..)` 而不是 `ctx.actions().set_model(..)`），实现走队列。
这和 `docs/extension.md §2` 冻结的 `S` 完全同构 —— 只是名字从 `S` 变成 `Ctx`，并且**内置工具拿到的
是同一个类型**。

### 3.4 `Ctx` 只在一次调用期间有效

不能存起来跨调用用。wasm 侧就是 per-call 表：

```
calls: HashMap<u64, Arc<Ctx>>    // 每次 import 调用带 ctx_id；调用结束就删
```

WIT 的 `resource` 句柄天然满足这条。bin tool 那条路不需要（它是一次性进程，`Ctx` 在它眼里就是 env + stdin）。

---

## 4. Registry：静态注册表 + 每会话实例

### 4.1 现在为什么这么胖（`crates/core/src/tools/core/contract.rs:2160`）

```rust
pub struct Registry {
    plugins: Vec<Plugin>,                              // name/description/parameters/call
    defaults: HashMap<String, toml::Table>,
    extensions: Vec<ExtensionHook>,                    // 事件订阅（**进程级**）
    owners: HashMap<String, String>,                   // tool → owner
    actions: Arc<Mutex<HashMap<String, Actions>>>,     // session_id → Actions
}
```

后三样是同一个病根的产物：**宿主是进程级、订阅和动作是会话级**（`ExtensionHook` 的注释自己写着）。
pyplugin 的 `S.state` 里还要按 session key 手工隔离状态，也是同一个病。

### 4.2 新结构

```rust
pub struct Registry {                        // 进程级、Clone（bindings 也在用）
    tools: Vec<ToolDef>,                     // 内置 + SDK 注册 + 扩展贡献的
    providers: Vec<Arc<dyn Provider>>,        // 能产出「每会话一份实例」的东西
    defaults: HashMap<String, toml::Table>,  // 私有参数取值（`[tools.defaults.<name>]`）
}

pub struct ToolDef {                         // ✅ 已改名（旧名 `Plugin`）
    pub name: String,
    pub description: String,
    pub parameters: Value,
    pub call: CallFn,
}

pub trait Provider: Send + Sync {
    fn name(&self) -> &str;
    fn events(&self) -> &[&str];             // 空 = 纯 tool facet，不必常驻
    fn spawn(&self, ctx: Ctx) -> BoxFuture<Result<Arc<dyn Extension>>>;
}

struct SessionExtensions { instances: Vec<Arc<dyn Extension>> }  // ← 挂在 Session 上
```

| 要删的 | 状态 |
| --- | --- |
| `extensions: Vec<ExtensionHook>` | 等 `Provider` 落地（wasm 那步） |
| `actions: Arc<Mutex<HashMap<session_id, Actions>>>` | 同上 |
| `owners` | ❌ **不能折进 `ToolDef`**（见下） |

⚠ **修正（2026-12 读代码后）**：`owners` 不能变成 `ToolDef.owner` 一个字段。`with_owner` 有
「**只声明归属、工具根本没注册**」的合法用法 —— 纯钩子插件（`set_hook_state`）靠它把自己的状态
与同名工具的分到同一条落盘 entry（见 `session.rs` 的 `tool_states_are_grouped_by_owner` /
`hook_state_shares_the_owner_entry_and_round_trips`）。只有当「归属」变成**加载单元的属性**
（`Provider` 自带 owner，扩展实例模型就位）之后，这张表才会自然消失。

#### 4.2.1 现在可以安全做的那一半（✅ 已做）

`Plugin` → `ToolDef`、`Registry.plugins` → `Registry.tools`。这是纯改名（无行为变化），
且把「注册表里的一条是一个**工具**」这个事实写进类型名 —— `Plugin` 这个名字从 pyplugin 时代
留下来的，它让读者以为一条记录对应一个插件（实际一个插件可注册多个工具）。

⚠ 统一不等于让工具变常驻：`Tool` **trait** 留给内置工具（`DeserializeOwned + JsonSchema`，类型安全 +
schemars 自动 schema），bin / wasm 走 Registry 的动态 facet。统一发生在 **Registry 层**，不在 trait 层。

### 4.3 取舍：每会话一份实例

代价：内存 × 会话数。缓解：已编译 `Component` 进程级共享，实例化亚毫秒级、堆独立。

这笔交易划算的理由是反向那条路**本来就不安全**：多会话共用一个有状态实例，靠 `S.state` 里按
session key 手工隔离 —— 每加一个状态就得记得加一层 key。按会话实例化让「会话级状态天然隔离」
成为**结构性质**而不是纪律。

---

## 5. WIT 面 v1

### 5.0 落地分两档：**先 tool facet 的 JSON 边界，再类型化面**

✅ **已落地（2026-12，step 4 的一半）**：`crates/core/src/wasm.rs` + `wit/pie-v1.wit`。

```wit
world tool { export manifest: func() -> string; export run: func(input: string) -> string; }
```

一句话：**一个 `.wasm` = 一个加载单元；工具的名字/描述/参数由 `manifest` 自报（等价 bin 工具的
`--schema`），入/出都是一根 JSON 串**。

为什么先把边界做成 JSON（而不是直接上 `resource` / record）：

- **工具这一档本来就是 JSON**：模型给的是 `arguments` JSON，交回的是 `ToolOutput` —— 在这里类型化
  不会减少任何不确定性，只会多一层 WIT 映射；
- **不需要 `bindgen!`**，也就不需要 `wasm-tools` 与代码生成；
- 真需要类型化的是**扩展**那一档（下表：`session` / `ui` / 事件回调），它们走 host imports +
  `resource`，那部分再用 `bindgen!` —— 等下面这张表真的开始接的时候。

✅ **4b-1 也落地了（2026-12）**：`wit/pie-v1.wit` 现在带 **4 个 sync host import**：

```wit
interface host {
    record session-view { id, path, cwd, model, effort, turn-count, title }

    // —— 读 / 生存
    session:      func() -> session-view;   // 会话只读投影
    state:        func() -> string;         // 本工具上次交回的状态（JSON）
    is-cancelled: func() -> bool;           // 廉价查询（放内循环轮询）
    sleep:        func(ms: u64) -> result<_, string>;   // 有界等待；取消时 err
    call-tool:    func(name: string, args: string) -> result<string, string>;  // 嵌套调用

    // —— tab 面板（推模型：宿主只缓存你给的行，永不回来问你）
    tab-open:  func(id: string, label: string) -> result<_, string>;   // label ≤ 2 字符
    tab-push:  func(id: string, lines: list<tab-line>) -> result<_, string>;
    tab-focus: func(id: string);
    tab-close: func(id: string);

    // —— 说给人听（都走宿主日志通道，绝不写 stderr）
    log:      func(level: u8, message: string);          // 诊断
    notify:   func(level: u8, message: string);          // 一条通知（进消息流 / Notice）
    status:   func(key: string, text: option<string>);   // 状态栏具名段（none = 摘掉）
    progress: func(key: string, text: option<string>);   // 一行进度（同 key 就地刷新；none = 结束）
}
world tool      { import host; export manifest: func() -> string; export run: func(input: string) -> string; }
```

**`status` / `progress` 不需要任何 TUI 新机制**：两者都复用既有的 `log` sink ——
`status` 发 `Kind::Status`（TUI 侧进状态栏的具名段、按 key 覆盖，空文本 = 摘掉；
没装 TUI 出口时是静默空操作），`progress` 直接映射到 `UiEvent::Retry{key}` / `RetryDone`
（那个「同 key 就地更新」的块早就在了）。`key` 由宿主加 `<扩展名>:` 前缀，两个扩展撞不到。

实现要点（都是实测踩出来的）：

- **`Store` 的数据就是 `Ctx`**（再包一层 `StoreData { ctx, wasi, table }`，用 `HasData` 投影成
  `&mut Ctx`）→ **不需要 `ctx_id` 路由表**：一个 store 只服务一次调用。
- **必须挂 `wasmtime-wasi`**：guest 是 `wasm32-wasip2`（带 std），任何真组件都会 import
  `wasi:io/poll` / `wasi:cli`，不挂连**实例化**都过不去。
- **沙箱面（v1）**：`WasiCtxBuilder::new()` 的默认值正好是对的 —— stdin 关、**stdout/stderr 丢弃**
  （TUI 期间绝不能让 guest 直接写我们的 stdout）、无 env、无网络；唯一例外是把 `cwd` **只读**预开成 `.`。
  要输出就用 `host.log`。
- **整段跑在 `spawn_blocking` 上**：v1 全是 sync 调用（guest 也是 sync 导出），丢给阻塞线程池
  既不吃 tokio worker，也不用碰 async ABI。

✅ `sleep` 也接了（**sync、有界**：取消时提前返回 `err`）。
⚠ 还没有的：`call-tool`（嵌套调用，要 `Ctx.tools` + 拒绝重入当前实例）。async ABI 故意不用，见 §5.1.1。

✅ **manifest 由组件自己报（2026-12 改）**：`export manifest: func() -> string`，返回
`{"contract": 1, "tools": [ … ]}`（单条的形状与 bin 工具的 `--schema` **同一份**，代码里共用
`bintool::Schema`）。

- **为什么不是旁边的 `foo.json`**：`run` 的边界是 JSON 串，类型推不出 `parameters`，所以总得
  有个地方写它；但放**文件名配对**的 sidecar 里，改名 / 拷漏 / 放错目录都是**静默降级**
  （名字退成文件名、`parameters` 退成 `{}`，模型当场变瞎）。搬到 wasm 里之后它和代码同生共死。
- **信封是列表**：一个组件可以贡献多个工具（`run` 靠入参里的 `tool` 分派），`tools` 几条就注册
  几个 —— 信封从第一天就是列表，加第二个工具不是破坏性变更。
- **宿主在启动时调一次**（`WasmTool::load_all`，2 秒上限、epoch 兜底）；旧格式（只导出 `run`）
  或 `manifest` 不合法的组件**整个跳过 + 一条告警**，不做降级。

✅ **`events` facet 与 `ui.notify` 也落地了（2026-12）**：同一个 WIT 文件里两个世界 ——

```wit
world tool      { import host; import current-event; export manifest: func() -> string; export run: func(input: string) -> string; }
world extension { import host; import current-event; export events; }   // ← 常驻实例收事件

// current-event（import）：guest 读/改“当前事件”（只在 on-event 回调内有效）
interface current-event {
    kind: func() -> string;                // 事件名
    data: func() -> string;                // 线上 JSON（与 Python 绑定同一份）
    set-data: func(data: string);          // 改写（白名单：tool_call 的 name / arguments）
}

// events（export）：组件实现的
subscribe: func() -> list<string>;         // 自报要收哪些事件名（空 = 什么也不收）
on-event: func() -> option<string>;        // 读/改都用 current-event::*；some(理由) = 否决
on-key: func(key: key) -> bool;
```

- **为什么是单独一个 interface**：`events` 是 **export**（guest 实现、宿主调），而读/改这三个
  是 guest **调**宿主的 → 方向反了；放 `host` 里靠 `event-` 前缀分组又容易读成“能拿到事件对象”。
  现在 guest 侧就是 `current_event::set_data(...)`，命名空间与方向都对。

- **每个会话一份常驻实例**：`Session::attach_wasm_extensions` 扫 `<root>/extensions/`（只看导出
  `pie:ext/events` 的那几个 —— 导出 `manifest` 的是工具，归 `main` 装注册表），
  实例化后按 `subscribe()` 报的名字挂上总线；实例和订阅凭据一起存进 `SessionState` 的槽
  （同生共死）。**没有 `session_id` 路由表**：会话级实例自己就带着本会话的 `Ctx`。
- **订阅名单由 guest 自报（`subscribe()`）**：宿主初始化时问一次，**只挂它报过的名字** ——
  名单外的名字一个字节都不会跨进 wasm（`content_delta` / `reasoning_delta` 两个增量尤其贵）；
  名字先过 `event::wanted_names`（剔掉词表外的 + 一条告警、去重、保序）。
  ⚠ **想否决/改写 `tool_call` 就必须报它**（否决与观察是同一个回调）。
- **一套词汇覆盖全部事件**：`current-event::kind` + `data`（JSON）+ `set-data`。加新事件、
  给事件加字段都**不用再改 WIT** —— 这是当初选它而不要「每个事件一个 variant/verdict」的理由。
- **改写 = 看起来就在那里改**（不是返回值）：

  ```rust
  fn on_event() -> Option<String> {
      if current_event::kind() != "tool_call" { return None }
      let mut v: serde_json::Value = serde_json::from_str(&current_event::data()).ok()?;
      if v["arguments"]["command"] == "rm -rf /" {
          v["arguments"]["command"] = "ls".into();
          current_event::set_data(&v.to_string());     // ← 执行的就是改后的
      }
      None
  }
  ```

  宿主侧走 `event::apply_rewrite` 的**白名单**：目前只放 `tool_call` 的 `name` / `arguments`
  （换工具、改参数）；`id`、`message.role`、`turn_done` 等一律只读。改写会打一条 `notice::debug`
  （「谁把什么改成了什么」，`PIE_LOG` 开了才看得到）。
- **可否决（只 `tool_call`）**：`on-event` 回 `some(理由)` → `aturn` 落成 `[策略拒绝] 理由`（那次调用
  不执行，历史仍合法）。**fail-open**：guest trap / 报错 → 放行 + 一条告警（拦不住不能把回合卡死）。
- **`ui.notify(level, msg)`**：进宿主日志通道 → TUI 的消息流 Notice / CLI 的 stderr。
  （`ui.status` / `progress` / `push-tab-content` 还要改 TUI，见 §6，未做。）

⚠ **`events` 接口两次破坏性变更（都在 2026-12-13）**：先加 `subscribe` / `on-event`，再把
`on-tool-call` 换成「一套 `event-*` + `on-event`」。WIT 是静态契约，旧扩展会**实例化失败**，
得用新 WIT 重编。（`option<…>` 不能用在导出上，所以「新函数可选」在 WIT 层做不到。）

⚠ **`Store::new` 之后 deadline 是 0**：心跳每加一次 epoch 就超，于是**实例化当场 trap
「interrupt」**（第一次写扩展时撞的）。所以每次进 guest 之前都要重装 —— `wasm.rs::arm()`。
扩展的单次回调上限比工具短（10s vs 120s）：它挂在 `tool_call` 的关键路径上。

#### 5.0.1 冒烟测试（已验证端到端）

`crates/core/src/wasm.rs` 末尾的 `mod tests`（**内联**，与仓库其它 500+ 条同一处风格），需要一个手工编的 guest（**没设 env 就自动跳过**，默认 `cargo test` 不受影响）：

```sh
rustup target add wasm32-wasip2
# 一个最小 guest（`wit_bindgen::generate!({path:"wit", world:"tool"})` +
#  `impl bindings::Guest for …` —— 两个方法都要实现：`manifest()` 返回那份 JSON，`run()` 干活）
PIE_WASM_GUEST=/tmp/wasmguest/target/wasm32-wasip2/release/wasmguest.wasm \
  cargo test --features wasm wasm::tests
```

两条断言都跑通了：① guest 读得到 `host.session()` / `state()` / `is_cancelled()`，交回的 `state`
进了头区；② **死循环的 guest 被 epoch 打死**（1 秒预算，实测 ~1.5s 返回）。

两个坑记在这儿：
- **`Trap` 不在 `Display` 里**：wasmtime 的顶层错误只给 wasm backtrace，epoch 中断要从
  `source()` 链上 `downcast_ref::<Trap>()`（`wasm.rs::is_epoch_trap`）。
- **release 下假死循环**：`loop { n+=1; if n==u64::MAX {break} }` 会被 LLVM 算成常量、直接优化掉
  （第一版就是这么「秒过」的）。要 `core::hint::black_box(n)`。

### 5.1 切分原则：**sync = 立刻返回的，async = 可能等的**

| WIT | 形状 | 说明 |
| --- | --- | --- |
| `session()` | sync，返回 record | id / path / cwd / model / effort / turn_count / title |
| `state` 读写 | sync | 会话级槽，transient 内存 + 交回时落 `meta["state"]` |
| `log(level, msg)` | sync | 走 `notice::warn` / `notice::debug`（`tracing`；TUI 期间不能写 stderr） |
| `is-cancelled()` | sync → bool | 廉价查询，可放内循环 |
| `sleep(ms)` | **sync**（✅ v1 已接） | 有界等待；取消时 `err("cancelled")` 提前返回 |
| 动作（`set-model` / `compact` / `clear-window` / `reset` / `inject-context` / `send`） | sync（排队） | 落 `Actions` + apply point，语义不变 |
| `execute-tool(name, args)` | **async** | 等价 pi 的 `executeTool`；拒绝重入当前实例 |
| `ui.notify` / `ui.status` / `ui.progress` | sync | fire-and-forget，进 channel |
| `ui.select` / `ui.confirm` / `ui.input` | **sync**（✅ v1 已接，见 §5.1.2） | 阻塞等用户；`esc` / 取消 → `err`（= 早期口头说的 `ask_user`） |
| `ui.push-tab-content(id, lines)` | sync | 见 §6.4（**推**，不是渲染回调） |
| `on-key(ev) -> bool` | 由 guest **导出** | host 只在扩展声明要键时才调 |

不按「重不重要」分，按「会不会等」分 —— 每次 async 调用有 task 分配 + 复制开销。

#### 5.1.1 `async func` 试过了，**v1 故意不用**（2026-12 结论）

WIT 里写 `async func` 能解析通过（wasmtime v51 的 CM async 默认开），但宿主侧代价比预想大：

1. 带 async 函数的接口，host trait 从 `Host` 变成 **`HostWithStore<T>`**，方法签名带
   `&Accessor<T, Self>`，而且要求**「host 实现类型」自己**实现 `HasData`（不是 store 数据）；
2. 导出侧的调用要整体变 async（`instantiate_async` + `call_async`），我们现在的
   `spawn_blocking` 路线得推翻。

更要紧的是**语义**：「一直阻塞到取消」的 `cancelled()` 会让 epoch 硬超时失效 ——
host 函数阻塞期间 wasm 根本没在跑，deadline 检查不到，死等的 guest 永远打不死。
所以 v1 给的是**有界轮询**：

```text
loop { if host.is-cancelled() { … }; if 条件 { break }; host.sleep(200)?; }
```

`sleep` 是 **sync**（宿主这条线程本来就是阻塞线程），取消时返回 `err`。
以后真要 async（不占线程），再按上面 1/2 两步上，语义不变。

#### 5.1.2 等用户**不算**超时（`EpochControl`，✅ 已落地）

`select` / `confirm` / `input` 是 **sync** 的：guest 停在 host 调用里等用户，不需要 async ABI
（宿主这条线程本来就是阻塞线程，`ui::ask` 分片 100ms 醒一次查取消）。

但这里有个真坑，写下来免得以后「优化」掉：

> **epoch 心跳不管 wasm 在不在跑都在加。** 用户对着对话框想三分钟，一答完 wasm 恢复执行，
> 第一个 epoch 检查就撞上已经过期的 deadline → 当场 trap，那次工作全白做。

修法不能只是「等待期间续命」：等待期间 wasm 根本没在跑，**回调不会被调用**。所以 `Ctx.epoch`
（`EpochControl`）记三样，回调按顺序判：

```
rearm（刚等完）  → Continue(整份预算)   // 等待的时间本来就不该计入
awaiting（正在等）→ Continue(1)          // 饿不死，但用户不答它也跑不下去
否则            → Interrupt            // 与默认行为等价
```

语义代价（要认）：**问过一次之后预算重新开始**。guest 不能靠反复弹对话框逃避超时 —— 每次都要人答，
而 `Esc` 就能停。

回归测试：`wasm::tests::waiting_for_the_user_does_not_burn_the_epoch_budget`
（1 秒预算，用户「想」1.2s，断言正常跑完；没有 `rearm` 这条会红）。

### 5.2 明确不做

| 不做 | 为什么 |
| --- | --- |
| 权限分层（`wants_ui` 之类） | 全部开放；唯一门控是 `-p` 模式下没有 UI |
| widget / 组件树 / `renderCall` | pie 的 TUI 是 ratatui + 纯文本流，没有组件树；抄 pi 的 `setWidget((tui,theme)=>Component)` 等于当场发明架构，且把 `tui/pane.rs` 冻成 ABI |
| 常驻工具档 | 唯一需求是 repl，而 repl 不迁（§8.1） |
| `set_footer` / `set_header` / `set_editor_component` | 同上（都是「返回组件」的 API） |

### 5.3 ABI 纪律

`Ctx` 是 ABI 中心：WIT 一发布就要版本，每个版本 host 都得留实现。所以 v1 **故意小**（读数 5 个 +
动作 6 个 + 工具 1 个 + UI 4 个）。加东西一律走新版本号，别改老接口。这和
`docs/extension.md §2` 冻结 `S` 是同一个判断（那次冻结是对的：只加了 `inject` / `send` 两个）。

---

## 6. UI：推 vs 拉

### 6.1 现有 TUI 的区域（`tui/app.rs:1673`）

```
[ body         ]  Min(3)          ← 消息流（Tab::Chat）或 REPL 画布（Tab::Repl）
[ palette_area ]  Length(panel)   ← 补全面板
[ input        ]  Length(h)       ← 输入框（软换行、动态高）
[ status_row   ]  Length(1)       ← 状态栏（最下方）
+ Toast（右下角 3s 自消） + 滚动条（body 右缘固定 1 列） + 选区（Log / Input）
```

`body` 归谁由 `Tab` 决定（`tui/repl.rs:48`：`Chat` / `Repl`）—— **`Tab::Repl` 已经证明「body 区可以
被一个非消息流的渲染者独占」**，所以 tab_panel 不是新架构，是给第三档加位置。

### 6.2 pi 的能力 → pie 的落点

| pi | pie | 现有部件 | 档 |
| --- | --- | --- | --- |
| `notify(msg,type)` | 消息流一条 / Toast | `UiEvent::Notice`、`Toast` | 推 |
| `setStatus(key,text)` | `status_row` 具名段 | `status::Snapshot` → 加 `extra: BTreeMap` | 推 |
| `setWorkingMessage` | 同 key 就地更新 | `UiEvent::Retry{key}` / `RetryDone` | 推 |
| `pasteToEditor` / `setEditorText` / `getEditorText` | `input` | `TextArea` | 推 |
| `setTitle` | 终端标题 | 现成 | 推 |
| `onTerminalInput` | 键盘拦截 | 主循环已 select 终端事件 | ✅ 见 §6.6 |
| `setWidget` / `setFooter` / `setHeader` / `custom` / `setEditorComponent` | **不做** | 参数是组件工厂 | ❌ |
| （pie 自有）tab_panel | `Tab::Ext(id)` 独占 body | `pane::CellBlock` 折行器 | **拉→推**（见 6.4） |
| `select` / `confirm` / `input` | ✅ 见 §6.5 | palette / 单行输入 | 模态队列 |
| `editor`（多行编辑） | 不做 | — | ❌ |

### 6.3 UI 一律走 channel，绝不同步回调

`App` 独占渲染循环（4219 行，`render_to_string` 是唯一出口）。同步回调只有两种结果：死锁，或者让
guest 在渲染线程上跑。所以 `Ctx::ui` 的方法全是「发消息到 `UiEvent`，立刻返回」。

### 6.4 `tab_panel`：**照现有画布模型 —— 推内容，App 渲染**

上一版设计想「每帧向 guest 要内容（拉）+ 异步取 + 缓帧」。看完现有画布实现，那个担心用错了地方：

```rust
// tui/app.rs:862 / 880 —— 画布是 App 自己喂的
self.repl.on_tool_call(&name, &arguments);
self.repl.on_tool_result(&name, &text, status, &images);
```

`tui::repl::Repl` 持有 `entries: Vec<Entry>`，内容来自**回合事件**（宿主侧数据），App 自己排版、自己管
滚动/折行/滚动条/图缩放。**从来不是「每帧回调工具」。**

所以 `tab_panel` 的 v1 照搬：

```
扩展： ui.push-tab-content(id, lines)   ← 一次 host 调用，App 存进自己的缓冲区
App ： 每帧从自己的缓冲区渲染（pane 折行 + 滚动条 + pageup/alt+up）
```

好处：**没有每帧跨边界调用** → 「慢 guest 卡主循环」不存在；滚动/折行/滚动条全归 App（`MEMORY.md`
红线：折行只住 `pane.rs`、滚动条换算只有 `app.scrollbar_jump`）；guest 想刷新就再推一次。

代价：做不了逐帧动画（v1 接受）。需要时再加 `ui.invalidate(id)`，仍然不引入渲染回调。

`Tab` 改动：`enum Tab { Chat, Repl, Ext(String) }` —— 不再 `Copy`、`label()` 变动态，30 处匹配的机械改动。

#### 6.4.1 落地形态（✅ 2026-12）

- **WIT**：`tab-open / tab-push / tab-focus / tab-close` + `record tab-line { text, style }`
  （`style`：0 plain / 1 dim / 2 accent / 3 warn / 4 error）。`id` 只在本扩展内唯一 ——
  宿主用 `ui::tab_key(扩展名, id)` 加前缀（状态段用 `ui::status_key`，`:` 分隔），两个扩展撞不到。
- **传输**：`crates/core/src/ui.rs`（`install` / `send` / `Guard`；没装出口 = 静默丢弃）。
  **为什么不复用 `log`**：`Notice` 只带一个字符串，而 tab 要「一堆带样式的行」，`ask` 还要回执。
- **App 侧**：扩展推的行变成 `Cell::Plain { text, style }`，进与消息流**同一块**
  [`Transcript`](tabs.rs)（`cells` + `Pane` 排版缓存 + 滚动 + 拖选 + 滚动条）。
  所以长行按宽度**折行**、可滚、可拖选复制——不再“截断 + 只看尾部”。
- **切换**：`/tab`（无参列出）、`/tab <名字>`（按 key 后缀或 label）；**没有 `/tab off`**（退出只走 `Esc`）。
  `Esc` 在 tab 里**先回底、再退出**（2026-12-26）：滚上去时第一下 esc 只回底（提示条上也写
  `↓ 回到底部 · Esc`），贴底后下一次才退出 tab；退出不打断里面那个 agent 的回合 ——
  要停它走 `/cancel`（空参 = 当前 tab 的那个）。
  状态栏上用 `status_extra["ui:tab"] = "[B]"` 标一眼。
- **v1 的取舍已改**（2026-12-09）：扩展 tab 现在与消息流共用一份渲染（``Pane``），折行/滚动/
  拖选复制都白拿；代价是每帧跑一遍 `Pane::layout`（有增量缓存，只重排变过的行）。

#### 6.6 `on-key`（✅ 2026-12，含护栏）

```wit
record key { code: string, ctrl: bool, alt: bool, shift: bool }   // code: char:a / enter / esc / f5 / up …
on-key: func(key: key) -> bool;        // true = 消费掉（输入框收不到）
```

**为什么吃解析后的 `KeyEvent` 而不是 pi 那种「终端原始字节串」**：

| | pi（`onTerminalInput`） | pie |
| --- | --- | --- |
| 入参 | 原始串 `"\x14"` | `key` record（`code` + 修饰键） |
| 为什么 | 它的 TUI 是自己的，字节层是公开 API | 我们的按键**已经**被 crossterm 解码；给原始串等于让 guest 复刻一遍解码（还得处理 bracketed paste / 鼠标序列 / kitty 协议） |
| 返回 | `{consume?, data?}`（能改写） | `bool`（只吞，不改写）。**不做 `data` 重映射**：需要重放输入，容易造按键回声与扩展互斗 |

**两条护栏**（pi 没有，我们加）：

1. **停止/退出通道永不经过 guest**：`ctrl+c` / `ctrl+d` / `esc` 在 `hotkey_input()` 里就被挡掉
   （`tui/app.rs`）。pi 里扩展**能**吞掉 `ctrl+c`（它走 keybinding 层，在 input listener 之后）——
   pie 的 TUI 独立持有会话，其他客户端无法接管它的停止键。
2. **只喂「可能是快捷键」的**：带 `ctrl`/`alt` 的组合、`F1..F12`。普通打字、方向键、退格都不喂
   —— 按键是高频路径（人手快时 20 次/秒），每个字符过一次 wasm 就是可感的输入延迟。

**fail-open**：handler 报错 / trap → 按「没消费」处理，且**每个实例只告警一次**
（坏扩展不能每按一下刷一条）。单次上限 50ms（`EXT_KEY_LIMIT`）——它在输入路径上。

**实现位置**：`App` 从 `SessionState` 的槽里抓一份 `Arc<WasmExtensions>`（**不需要会话锁**，
所以回合跑着时按键照样能进 guest），`on_key` 的第一件事就是问扩展。

### 6.5 对话框（= 早期口头说的 `ask_user`，✅ 已落地）

对外三个函数、对内**一套** `Ask`（`crates/core/src/ui.rs`）：

```wit
select:  func(prompt: string, options: list<ask-option>) -> result<string, string>
confirm: func(prompt: string, message: option<string>) -> result<bool, string>
input:   func(prompt: string, placeholder: option<string>, secret: bool) -> result<string, string>
```

| | 正常 | 空 | `esc` / 取消 | 没有前端 | 界面没了 |
| --- | --- | --- | --- | --- | --- |
| `select` | `ok(value)` | — | `err(cancelled)` | `err` | `err` |
| `confirm` | `ok(true/false)` | — | 同 | 同 | 同 |
| `input` | `ok(text)` | `ok("")`（要不要允许由 guest 定） | 同 | 同 | 同 |

**模态队列**（不是「后到的失败」）：`App.asks: VecDeque<Asking>`，一次只显示队首，答完弹下一个。
为什么必须排队：`parallel_tools` 默认开，同批两个工具都问是合法场景，而「谁先到」是竞态 ——
拒绝后到那个等于随机让一个工具失败。队列长度天然有界（guest 在 `ask` 里阻塞，一个 guest 最多
贡献一个问题；跨回合不会叠）。

键位语义（`App::on_ask_key`）：

| 键 | 行为 |
| --- | --- |
| `↑` / `↓` | 移高亮（`select` / `confirm`） |
| `Enter` | 回答队首（`input` 收单行缓冲，空串照发） |
| `Esc` | **只取消当前那一个**，接着弹下一个（想全推掉就继续按） |
| `Ctrl+C` | 撤掉**所有**问题 + 停回合，**不退出进程**（连按两次才退） |

**实现要点**：`ui::ask` 分片阻塞（100ms 一片查取消）；等之前立 `Ctx.epoch.awaiting`（§5.1.2）。
`input` 用**自己的单行缓冲**，不碰主编辑框（复用就得存取草稿，边界一堆）；`secret` 只改显示。

**别在自动回调里无脑调它**：`select` 会把那个工具调用（乃至 `on-tool-call` 钩子）卡在等人上 ——
同批其他工具照常跑（并行），用户会以为整个 agent 停下来了。

---

## 7. 取消的最终约定（含一处改名）

### 7.1 三件套（tokio-util 惯用法）

```
cancel()            触发
is_cancelled()      查
cancelled().await   等
```

### 7.2 要改的名字

现在同一个 crate 里有俩 `cancelled()`，一个等、一个查：

| 位置 | 形状 |
| --- | --- |
| `Cancel::cancelled()`（`cancel.rs:84`） | `async fn` —— **等** |
| ~~`Pie::cancelled()`~~ → **`Pie::is_cancelled()`**（`pie.rs:431`，公开 SDK） | `fn -> bool` —— **查** |

✅ **已改（2026-12，第 2 步）**：`Pie::cancelled()` / `Inner::cancelled()` 改名 `is_cancelled`；
Python 绑定 `p.cancelled()` 同步改为 `p.is_cancelled()`（`examples/goal_driver.py` 已跟），
`pie.Cancel.cancelled` getter 也改 `is_cancelled`。**`Cancel::{cancel, is_cancelled, cancelled}`
保持原样**（和 tokio-util 逐字一致）。

于是全仓只有一套语义：`cancelled()` 永远是「等」。

### 7.3 分层形状

| 层 | 查 | 等 |
| --- | --- | --- |
| host `Cancel` | `is_cancelled()` | `cancelled().await` |
| WIT / guest | `is-cancelled() -> bool` | `cancelled() -> future<()>` |
| Rust 糖 | `ctx.check_cancelled()?` | `ctx.cancelled().await` |

（早前为「等取消」发明的 `sleep` 轮询 hack 删除 —— 现在直接 await。）

---

## 8. 不做的

### 8.1 `repl` 不做 wasm 插件（但它是边界用例）

读了 `src/repl/mod.rs`(723) + `src/repl/driver.py`(293) + `crates/tui/src/repl.rs`(1075)：**三个语义硬阻断**。

| 阻断 | 说明 |
| --- | --- |
| **没有子进程** | WASI 0.3 没有 proc_spawn → `!shell` / `subprocess` 全废（repl 的 schema 第一行就是「支持 `%` 魔法与 `!shell`」） |
| **中断保状态不存在** | repl 的取消是「`SIGINT` → `KeyboardInterrupt` 变成一帧回执 → **变量保住**」（3s 停不住才 `SIGKILL`）。wasm 只有「协作返回」和「epoch 报废丢状态」两档，**中间那档没有**；WASI 也没有信号 |
| **解释器生态** | CPython+IPython+pip 包+matplotlib 进 wasm 基本没戏；退化后只剩「纯表达式求值器」，价值 ≈ 0 |

**连带约束**：宿主传输（现在住 `src/repl/host.rs`）以前同时服务 `pyplugin` 和 `repl`。退役 pyplugin 时**不能整个删** ——
repl 那一半得留下（搬进 `repl.rs` 或改名 `repl_host.rs`）。也就是说「不再用 json 行协议」这条
**在 repl 上必须留一个例外**：它和插件系统无关，是内置工具自己的传输。

✅ **已做（2026-12）**：`repl` 已隔离成 `Cargo.toml` 的 **`repl` feature（默认不编）**——
`src/repl/` 整目录 `#[cfg(feature = "repl")]`，`--tools repl` 在没编时告警并忽略（不静默变少一个工具）。
这样宿主传输 + Python 驱动那整套就不会默认进构建（现在它们都在 `src/repl/` 下、同一个 feature 门控）。

**repl 验的是插件的 `Ctx` 能力面**：它需要的 `state` 槽 / `cancel` / `session_dir` / 会话文件路径（`Ctx::transcript()`）/
附件 / `ToolBody::fit` —— `Ctx` 里**全都有，一个都不用新加**。这正面验证了 §3 的形状。

### 8.2 其余

| 不做 | 为什么 |
| --- | --- |
| 常驻工具档（native resident + IPC） | 唯一需求是 repl；引入它等于恢复一整套跨进程协议。**「常驻 / 中断保状态」是内置工具的领域** |
| 权限分层 | §3.2 |
| widget / 组件树 | §5.2 |
| Python 写 wasm 扩展 | componentize-py / jco 的 async 支持远落后于 Rust；Python 只剩 SDK 绑定 |

---

## 9. 验收用例

| 用例 | 验什么 facet |
| --- | --- |
| `examples/computer_use.py` | **tool**：复杂 schema、结构化参数、附件 |
| 一个策略拦截扩展（`tool_call` 里 `deny`） | **events**：可否决 + `Ctx` 动作通道 |
| repl 的画布（把内容源抽象出来，不改 repl） | **ui / tab_panel**：推内容 + App 渲染 |

---

## 10. 落地顺序

| 步 | 内容 | 验收 |
| --- | --- | --- |
| 1 | ✅ 已做（2026-12）：`ToolCtx → Ctx` 改名（110 处）+ 加 `session` / `actions` 字段（`SessionView` 也在这一步） | `cargo test` 逐字全绿（零行为变化） |
| 2 | ✅ 已做（2026-12）：`Pie::cancelled()` → `is_cancelled()`（含 Python 绑定） | 全仓一套取消语义 |
| 3 | Registry 瘦身 —— **3b 已被实际路线吸收**：`pyplugin` / `shplugin` 整个删掉之后，`extensions` / `actions` 两张旁表**已经不存在了**；替代品是「扩展实例按会话持有」（`Session::attach_wasm_extensions` + `SessionState` 槽），不需要 `Provider` trait | ✅ 全绿 |
| 4 | wasm 执行器 —— **拆三步**：<br>4a ✅ engine 共享 + `Component` 按 mtime 缓存 + epoch 心跳与 deadline + 一次调用一个 `Store`<br>4b-1 ✅ **WASI 挂上** + `bindgen!` + `StoreData` 投影 + 沙箱面（stdout/stderr 丢弃、无 env、无网、cwd 只读预开）<br>4b-2 ✅ `sleep`（sync、有界、取消提前返回）—— async ABI **故意不用**（§5.1.1）<br>4b-3 ✅ `call-tool`（`Ctx.tools` + `Ctx.depth` + `MAX_TOOL_DEPTH=4` + 拒自调用） | ✅ 冒烟 3 条全绿；死循环 guest 被 epoch 打死、不卡主进程 |
| 5 | ✅ WIT v1 的 **tool facet** 跑通（9 个 host import + `run`） | ✅ 冒烟：真 guest 读到会话投射 / 调 `sleep` / 嵌套 `read` / 交回 `state` |
| 6 | ✅ **v1 的 UI 面全齐**：`events` facet（`on-tool-call` 否决 + `on-key` 含护栏 + 2026-12-13 的 `subscribe()` / `on-event`）+ `notify` / `status` / `progress` / `tab_panel` | ✅ 冒烟：扩展否决 `rm`、`ctrl+t` 被消费；`status`/`progress`/`tab` 到达 sink |
| 7 | ✅ 删 `pyplugin` / `shplugin`（宿主传输只留 repl 那一半，已搬进 `src/repl/`） | ✅ 全绿 |
| 8 | ✅ `tab_panel`（`ui.tab-*` + `/tab` + `Esc`；`Tab` 枚举没动，用 `active_ext` 叠加） | ✅ App 单测 2 条 + 冒烟 1 条 |
| 9 | ✅ `ui.select` / `confirm` / `input`（= 早期口头说的 `ask_user`）：`crates/core/src/ui.rs` 的 `Ask` + `App` 的模态队列 + epoch 记账（§5.1.2 / §6.5） | ✅ App 单测 4 条（选择 / 排队 / `Esc` 只取消当前 / `Ctrl+C` 清全部 / `secret` 掩码）+ 冒烟 1 条（三种对话框的回执都到 guest）+ 1 条（等用户不烧预算） |
| 10 | ✅ **加载入口（一个目录）**：`crates/core/src/extensions.rs` 扫 `<数据根>/extensions/`，按 artifact 自己导出的 facet 分派 —— `.wasm` 有 `run` → 工具（`main` 装注册表）、有 `pie:ext/events` → 每会话一份常驻实例、两个都有 → **两样都注册**；可执行文件 → 工具（⚠ 执行器未接，明确告警不静默）；其它 → 忽略 | ✅ 单测 4 条（混装分类 / 侧车名装进注册表 / 坏组件跳过 / README 忽略） |

---

## 10.1 示例：`examples/wasm-safe-bash`（已端到端验证）

一个**同时**演示三样 host 能力的真工具：跑 shell 命令，遇到 `rm` 先问用户。

```
host.confirm(...)            ← 模态问用户（§6.5）
host.call_tool("bash", ...)  ← 嵌套调内置工具（拒绝重入 / 深度 4）
```

| 决定 | 为什么 |
| --- | --- |
| **问不到就不执行** | 没有 UI（`-p`）/ 用户 `Esc` / 会话取消 → 一律**不跑**。安全工具不能「问不到就默认执行」 |
| 危险判据 = 「命令行里有 `rm` 这个词」 | 按空白与 `; & \| ( ) $ > <` 切开、剥引号、取 token 的文件名部分（`/bin/rm` / `sudo rm` / `$(rm …)` 都能抓）。保守（`git rm` 也问），但**只看字面**：`alias x=rm; x -rf /` 抓不到 —— 这是示例，不是审计工具 |
| 转发 bash 输出时**摘掉它自己的 `header!`** | 那段是 bash 与宿主之间的话，留在正文里就是嵌套协议。`saved`（全文落盘路径）单独提出来附在正文末尾 —— 那个指针有用，不能丢 |

编 + 装：

```sh
rustup target add wasm32-wasip2
cd examples/wasm-safe-bash && cargo build --release --target wasm32-wasip2
cp target/wasm32-wasip2/release/wasm_safe_bash.wasm ~/.pie/extensions/safe_bash.wasm
# 没有 sidecar：manifest 由组件自己 `export manifest` 报（2026-12 改，见 §4）
```

测试：`wasm::tests::safe_bash_asks_before_rm_and_honours_the_answer`（内联在 `crates/core/src/wasm.rs` 末尾）
（`PIE_WASM_SAFE_BASH=…/wasm_safe_bash.wasm`）。三条断言：普通命令**不问**、带 `rm` 时用户**拒绝 → 目录还在**、**同意 → 目录没了**。

---

## 11. wasip3 + async 实测（2026-12，已验证）

用探针验的（`wasm32-wasip3` + `wit-bindgen 0.63` + `wasmtime 51`），结论：

| 项 | 结果 |
| --- | --- |
| `rustup target add wasm32-wasip3` | ✅ 有，std 能编（`rustc 1.102.0-nightly`） |
| guest 侧 `async func`（import + export 都是 async） | ✅ 编出 121 KB component |
| 宿主侧 `bindgen!` | async import 走 **`HostWithStore<T>`**：方法**没有 `&mut self`**，第一个参数是 `&Accessor<T, Self>`；另需 `impl Host for T {}`（空）+ `impl HasData for T` |
| 调 async 导出 | ⚠ **不能用 `&mut Store`**：`instantiate_async(&mut store, …)` 之后，导出调用必须在 **`store.run_concurrent(async |accessor| inst.call_run(accessor, …)).await`** 里 |
| WASI | ⚠ p3 guest 要 **`wasmtime_wasi::p3::add_to_linker`**（p2 那个不够：它 import `wasi:cli/environment@0.3.0`），同样要求 `WasiView` |
| **epoch 硬超时** | ✅ 在 `run_concurrent` 路径上照常生效（500ms 的 deadline 实测 621ms trap `wasm trap: interrupt`） |

### 11.1 两个坑（都踩过）

1. **`Config::epoch_interruption(true)` 漏了 = epoch 是空操作**。探针第一版就漏了，于是「死循环 guest」挂了 5 分钟没有任何超时。
   ⚠ 由此得一条纪律：**任何"跑 guest"的探针/测试都必须带外层超时**（探针里连 `tokio::time::timeout` 都不够，见下一条）。
2. **async guest 里的同步 spin 会阻塞整条线程**：guest 的 `run` 是 async 但循环里没有 await 点，
   于是它在**一次 poll 里**跑到底 —— `tokio::time::timeout` 根本轮不到执行（实测：外层 3s 超时也没触发）。
   ⇒ **硬超时只能靠 epoch**；而且这类调用**必须继续跑在阻塞/专用线程上**（我们现在的 `spawn_blocking` 是对的），
   否则一条死循环 guest 会把 tokio worker 卡死。

### 11.2 对我们设计的影响

改成 async 的**真实收益只有一条**：`cancelled()` 能写成 `await`（不用有界轮询）。
`sleep` 没有收益（我们本来就在阻塞线程上）；`call-tool` 的收益也小（它已经走 `spawn_blocking`）。
代价：**WIT 破坏性变更**（`run` 与所有 host 函数都要 async）+ 全套 `HostWithStore`/`Accessor`/`run_concurrent` 改造 + guest 模板跟着变。

⇒ **v1 继续用 sync**（`is-cancelled()` 轮询 + `sleep`），等真有「必须 await」的需求再上；上面这张表就是那时的施工图。

---

## 12. 待实测 / 待定

> [Server](rpc.md) 负责前端通信，扩展注册与改写只在进程内执行。

1. **`wasmtime` 在 `aarch64-unknown-linux-ohos` 上能不能跑**（内嵌需要 JIT 可执行内存或退 `pulley`；
   `target_env = "ohos"` 没人验过）。退路：OHOS 版不带 `wasm` feature（只有 bin 工具）。
2. **`CM_MORE_ASYNC_BUILTINS` 的默认值**没验准；用到某些 builtin 时要显式开。
3. **epoch deadline 与 async 的交互**（await 挂起期间 epoch 是否照常计；guest 侧 `select!` 里 trap 的表现）。
4. `stackful` 明确「very incomplete」→ 不碰，只用默认 stackless。
5. guest 侧 `select!` 的 Rust 糖长什么样（`wit-bindgen` 生成的 future 是否 `Unpin`、能否直接进 `tokio::select!`）。
