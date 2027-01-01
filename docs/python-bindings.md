# pie：Python 绑定规划（PyO3 / maturin）

桌面接口 `from pie import cu` 已集成在同一个扩展中。窗口采集、控件树和输入示例见 [Pie CU](cu.md)。

## 当前调用约定

- `pie.Pie` 独占一条会话。`p.model(...)`、`p.reasoning_effort(...)`、`p.tools(...)` 原地修改并返回自身。试用不同的配置请先调用 `p.ephemeral()`，需要独立的持久子会话用 `p.fork(...)`。
- `p.at(path)` 和 `p.load(path)` 沿用显式配置，`p.open(path)` 按工作区发现配置。高层 `p.on(...)` 需要先打开会话或已有对话内容，订阅对象可调用 `close()`。
- `await p.chat("开始").then(policy).max_turns(4)` 运行期间独占写入。异步策略可以调用 `p.llm`、`p.json`、`p.choose`、`p.judge`。这些请求使用独立的临时实例，不覆盖会话用量。通过 `p.usage()` 或 `session.usage` 查询本会话最近一次回复或摘要的用量。同一会话的嵌套写入会立即报忙。
- 高层 `at`、`load`、`open` 和持久化的 `fork` 自动登记会话，释放对象时解锁。同一目录已有执行者时，打开会抛出 `PieError`。低层 `pie.Session` 保留独立加载日志的能力，不登记运行状态。
- 低层 `pie.Session.turn` 和 `await pie.Session.aturn` 从 Rust 的 `TurnOutput` 提取正文，仍返回字符串。取消、步数上限与错误请查看 `turn/completed`。

下文保留历次设计记录，当前接口以[类型存根](../bindings/python/python/pie/_pie_rs.pyi)为准。

> **进度**：M0–M3 + M5 ✅（`import pie` 可用：`Config`/`LlmClient`/`ToolRegistry`/`Session`/`Cancel`
> /`run()`/`list_sessions()` + 事件回调 + 异常层级 + 类型存根 + `@pie.op(tool=True)`）。**M4 部分 ✅（2026-10-27）**：
> abi3 已开（`pyo3/abi3-py39` → 一条 `cp39-abi3` wheel 覆盖 3.9+，实测 3.12 / 3.14 同一份文件均通过 39 例
> pytest）；`py.typed` / `.pyi` / `__version__` 已就位。还差 README 示例与 CI / manylinux 打包。
> 实现时定的东西见 §11。
>
> ⚠ **标识符已变**（文中旧段落未逐句改）：`ToolRegistry` → **`Registry`**、`Entry` → **`Plugin`**
> （2026-10-10）；注册表的工具定义通过 `Registry::specs()` 读取。设计演进那些段（如 §5.5）保留原文，
> 按上述映射读即可。
>
> `session.on("tool/requested", handler)` 的回调签名为 `handler(event: pie.Event, ctx: pie.Ctx)`。
> `event.data` 是可修改的字典。用 `ctx.submit(method, **params)` 提交操作。工具签名的首个位置参数
> 可以标注为 `ctx: pie.Ctx`。可写字段和临时上下文见[事件与操作](events.md)。
> 单轮 `turn(on_event=...)` 和 `events()` 按相同的域事件名返回只读结果。用 `ev["type"]`
> 识别事件，`message/delta` 的增量在 `ev["delta"]`，`message/completed` 的可见正文在
> `ev["message"]["text"]`（丢弃的草稿是 `None`）。最终答复由 `turn` 或 `await aturn` 返回。
>
> 目标：把 `pie` 的 harness 能力以原生扩展的形式给 Python 程序调用。包名 `pie`（`import pie`）
> ——它曾与**旧纯 Python 实现**（`python -m pie`，Textual TUI 那套）同名，但那个实现已于 2026-09-23
> 删除（历史与差异见 [`python-legacy.md`](python-legacy.md)），本绑定就是它现在的对应物。
>
> 相关：`README.md`（进度与用法）、`../MEMORY.md`（决策记录）、`python-legacy.md`（旧 Python 版历史）。

---

## 1. 目标与非目标

### 目标

- Python 侧能完成「配一个模型 → 建工具集 → 开会话 → 丢一个任务 → 收事件/收答复」的完整闭环，
  能力对齐（已删除的）旧纯 Python 版的 `run` / `aturn` / `Session` / `Config` / `ToolRegistry`。
- 会话文件、上下文压缩、图片 Files API 这些**跨语言共享**的资产继续共用 `~/.pie/`（两边已同格式）。
- 用 Python 写自定义工具注册进 harness（对齐旧 Python 版 `@pie.op(tool=True)` 的体验）。
- 可分发的 wheel（maturin 构建），至少覆盖本机 macOS，其次 Linux / Windows。

### 非目标

- **TUI 不进绑定**：`crates/tui/src/`（ratatui / crossterm / tui-markdown / arboard）不暴露、不依赖。
  交互界面继续走 `pie` 二进制。
- 不追求 1:1 覆盖旧 Python 版 `__all__`（31 项）；先覆盖「跑 agent」这条主链，其余按需补。
- 不保证与旧 Python 版**行为逐字一致**——Rust 版已有几处有意差异（不回退内联 base64、shell 超限保留头部、
  Toast 时长等），绑定继承 Rust 行为，文档需明示（完整差异清单见 [`python-legacy.md`](python-legacy.md)）。

---

## 2. 现状盘点：四个必须先解决的障碍

| # | 现状 | 影响 |
|---|---|---|
| 1 | **纯 bin crate**：没有 `src/lib.rs`，`Cargo.toml` 只有 `[[bin]]`，`mod config;` 等全是私有 | 外部 crate 拿不到任何 API → 第一步必须提出库 |
| 2 | `mod tui;` 与核心模块**在同一个 crate**，TUI 依赖（ratatui/crossterm/arboard…）是必选依赖 | 绑定会连带编译 TUI（慢、平台依赖）→ 需要 feature gate 或拆 crate |
| 3 | **async-first**：`Pie::turn` / `LlmClient::complete` 都是 `async fn`，需要 tokio runtime | Python 侧要处理 runtime 与 GIL 的关系（见 §5.2） |
| 4 | 工具是**静态泛型**：`tool::<T>(name)` 单态化成函数指针 `fn(Value, ToolCtx) -> BoxFuture`，`Entry.name` 还是 `&'static str` | 运行期从 Python 注册工具没有通道 → 需要给 `Entry` 加一个动态变体（见 §5.5） |

另外两个既成事实要利用好：

- `Message` / `Config` 等核心类型**已经全部 serde**（`Serialize + Deserialize`，字段名与旧 Python 版 `to_dict()` 逐字对齐）
  → 跨语言桥接优先走 JSON/dict，不必写逐字段转换。
- Python 绑定在回合期间订阅公开事件，同步接口经 mpsc 把事件转给调用线程，异步接口推送到 asyncio 队列。

---

## 3. 目标 API 草案（Python 侧长什么样）

```python
import pie

cfg = pie.Config.load()                 # ~/.pie/config.toml（等价于 CLI 的 -c）
cfg.model = "deepseek-flash"               # 内存覆盖，不写盘（与 CLI 覆盖项同语义）
cfg.reasoning_effort = "high"

llm   = pie.LlmClient(cfg)
tools = pie.Registry.builtins(cfg)  # read / edit / writ / bash（Rust 侧工具名）

# —— 会话 ——
s = pie.Session.new(cfg, llm, tools)          # 或 Session.load(path, ...) / Session.resume(...)
# s = pie.Session.ephemeral(cfg, llm, tools)  # 不落盘、不写 manifest（服务 / notebook 用）

# ① 回调式（阻塞到回合结束，返回最终答复）
s.aturn("读一下 README 的前 20 行", on_event=lambda ev: print(ev["type"], ev))

# ② 迭代器式（生成器，边跑边取事件；底层同一个 channel）
for ev in s.aturn_stream("同样的问题"):
    if ev["type"] == "assistant_text":
        print(ev["text"], end="")

# ③ 原生 async（M5 起，feature gate；见 §5.2）
async with pie.Session.new(cfg, llm, tools) as s:
    answer = await s.aturn_async("同样的问题", on_event=print)
    async for ev in s.events():
        ...

print(s.messages[-1]["content"])     # 历史是 dict 列表（字段名 = JSONL 字段名）
print(s.usage_report())              # /stat 那段文本
folded = s.compact()  # 返回被摘要替换的消息数
s.save()

# —— 取消 ——
tok = pie.Cancel()
threading.Thread(target=lambda: s.aturn("写一篇长文", on_event=..., cancel=tok)).start()
tok.cancel()

# —— 一次性 ——
print(pie.run("总结这个仓库", cfg=cfg))      # 无会话、不落盘

# —— 自定义工具（M3） ——
@pie.op(tool=True, name="fetch", description="抓一个 URL 的正文")
def fetch(url: str) -> str:
    """url: 要抓的地址"""
    return requests.get(url).text     # 返回值 str → 工具结果文本

tools.register(fetch)                 # 或 tools.register(name="x", handler=f, tool=True)
```

### 曝光面（分档）

| 档 | 对象 | 说明 |
|---|---|---|
| A 必做 | `Config`、`LlmClient`、`ToolRegistry`、`Session`、`Cancel`、`run()`、`Event` | 跑 agent 的主链 |
| B 顺带 | `list_sessions()`、`usage`、`compression_history()`、`full_history()`、`Message`（dict） | 与 CLI 子命令同能力 |
| C 可选 | `upload_file`/`list_files`/`delete_file`、`parse_reserved_tokens`、`build_system_prompt`、常量（`DEFAULT_MODEL` …） | 少数人会用 |
| ✗ | TUI 全部、`main.rs` 的 clap 结构 | 不进绑定 |

### 数据形态：**dict-first + 少量 pyclass**

| Rust 类型 | Python 形态 | 理由 |
|---|---|---|
| `Session` / `Config` / `LlmClient` / `ToolRegistry` / `Cancel` | `#[pyclass]`（有方法、有身份） | 需要持有状态 |
| `Message` | **dict**（`serde_json` → Python；可选 `pythonize` crate 零样板） | 字段多、含压缩元数据，逐字段 pyclass 维护成本高 |
| `Fact` | `pie.Event`，例如 `ev["type"] == "tool/started"` | 以字典方式访问公开字段 |
| `Usage` | dict | 同上 |
| `Config` 的字段 | `to_dict()` / `update(dict)` + 少量 `#[getter]`/`#[setter]`（model / base_url / reasoning_effort / context_window / reserved_tokens / compaction / tools / tui / parallel_tools / memory） | 全字段属性太脆（Rust 结构体会变）；常用项给属性，其余走 dict |
| 每回合的执行旋钮 | `turn(input, on_event=None, cancel=None, max_steps=None, stream=None, parallel_tools=None, reasoning_effort=None, response_format=None)`（**形参**，不在 Config 里）；异步版 `aturn` 同参（少 `on_event`，事件走 `events()`） | 同旧纯 Python 版 `loop.aturn`；`max_steps=None` = 不限，`stream=None` = 默认流式，`parallel_tools=None` = 跟随 `Config.parallel_tools`，`reasoning_effort=None` = 用配置里的思考深度，`response_format=None` = `text` |

配套 `py.typed` + `pie/_pie_rs.pyi` 类型存根，把 dict 写成 `TypedDict`。

---

## 4. 结构方案

### 方案 A：最小侵入（推荐先做）

```
pie/
├── Cargo.toml          # 仍是 package；新增 [lib] + feature gate
├── src/lib.rs          # 新增：pub mod config/llm/tools/session/context/cancel/log
│                       #        #[cfg(feature = "tui")] pub mod tui;
├── src/main.rs         # 变薄：use pie::{...}（lib 名 `pie`，bin 名仍是 `pie`）
├── bindings/python/    # 独立 crate：cdylib，path 依赖 pie，default-features = false
└── python/             # pie 外壳包（__init__.py / .pyi / pyproject.toml / tests）
```

- `Cargo.toml`：`default = ["tui"]`，`tui = []`；`bindings/python` 用 `default-features = false`。
- 优点：改动小（半天），`cargo test` / CLI 行为零变化；TUI 只在绑定时不编译。
- 缺点：TUI 那几个依赖（ratatui / crossterm / ratatui-textarea / tui-markdown / arboard）必须一并改成**可选依赖**（`tui = [...]`，`default = ["tui"]`），否则 `default-features = false` 也照样会把它们解析进依赖图。

### 方案 B：正式三分 workspace（长期）

```
crates/pie-core   # lib：config/llm/tools/session/context/cancel/log（无 TUI 依赖）
crates/pie-cli    # bin：main.rs + tui/
crates/pie-py     # cdylib：PyO3 绑定
```

- 优点：依赖边界硬隔离；将来 `pie-core` 可单独发 crates.io。
- 缺点：一次大搬家（所有 `crate::` 路径、`include_str!` 相对路径、测试分布全要动），
  且 `pie/` 目前**还没进 git**（`git status` 显示 `?? pie/`）——大重构前先提交，否则不可回退。

**建议：先 A，等 API 稳定、真要发 crates.io 时再做 B。** 两者对绑定代码的写法没有区别
（都是 `pie::Pie` 这种路径），所以先 A 不会白干。

---

## 5. 关键技术决策

### 5.1 事件分发：**channel + 「持 GIL 的消费线程」**，而不是「tokio 线程里回调 Python」

`aturn` 要在大任务的中间推事件。两种做法：

| 做法 | 问题 |
|---|---|
| 在 tokio worker 里 `Python::attach` 直接调 Python 回调 | 需要跨线程 attach；回调若碰 `Session` → **死锁/借用冲突**；回调抛异常要跨 FFI 边界处理 |
| **（推荐）** Rust 侧把事件推进 `mpsc`（`Fact` 已是 `Clone + Send`），Python 侧在 `aturn` 内**同步 recv 循环**，在持 GIL 的状态下调回调 | 只需一处锁；回调重入可控（见 §5.4）；同一个 channel 天然支持「生成器式」API |

代价：Rust 侧要 `allow_threads` 包住 recv（否则阻塞 Python 线程的同时还持 GIL → 别的线程全停）。
即：`py.allow_threads(|| rx.recv())` → 拿到事件 → 回 GIL → 调回调 → 再 `allow_threads`。循环体小、直白。

### 5.2 异步模型：**同步是默认入口，原生 async 是第二个入口**（不二选一，asyncio 放 M5）

**结论：能导出异步方法，而且两套入口不冲突**——核心本来就是 `async fn`，同步入口只是套一层 `block_on`。
现成方案是 `pyo3-async-runtimes`（`pyo3-asyncio` 的维护续作；当前 **0.29.0**，与 **pyo3 0.29.2** 配套）：
`future_into_py(py, async { … })` 把 tokio future 变成 Python 侧可 `await` 的对象。

[单轮绑定](../bindings/python/src/session.rs) 在异步任务中持有会话写锁，等待 `Pie::turn` 完成后提取 `output.answer`。同步入口在等待期间释放 GIL。

**但 async 入口会新引入三个同步版没有的问题**——这才是把它放 M5 的真正原因：

| # | 问题 | 说明 | 做法 |
|---|---|---|---|
| ① | 事件流怎么给 | `on_event` 回调会在 tokio 线程上跑 → 又回到 §5.1 里被否掉的「跨线程 attach GIL 调 Python」，且回调抛异常要跨 FFI 边界处理 | 事件推给一个 Python `asyncio.Queue`（从 tokio 线程 `loop.call_soon_threadsafe(queue.put_nowait, ev)`），Python 侧 `async for ev in s.events()` —— **channel 的 async 版**，用户代码仍不在 tokio 线程里跑 |
| ② | 取消语义 | 直接取消底层 future 可能跳过历史回填和结束事件 | `Session.aturn` 用 `asyncio.shield` 保护底层 future，收到取消后调用 `session.stop()` 并等待 Rust 收尾 |
| ③ | loop / runtime 生命周期 | `future_into_py` 要求调用时处于运行中的 asyncio loop；同一进程两个 loop、或 `asyncio.run()` 跑两次 → runtime 与 loop 配对、退出时残留任务（`coroutine was never awaited` / loop closed 后才 resolve）都是常见故障 | 用 `pyo3_async_runtimes::tokio::get_runtime()`（**进程级** runtime，不随 loop 生死），而不是每个 loop 建一个；并文档化「一个进程一个 loop 最稳」 |

**为什么示例默认写同步**（不是因为做不到）：

1. 跑 agent 是「发起 → 等结果 → 期间没别的活」的形状，同步 + 回调就够；要并发就 `await asyncio.to_thread(s.aturn, …)`（一行），照样不冻解释器（§5.4 的 `allow_threads` 已放 GIL）。
2. 上面三条每条做错都是**挂死或静默失效**（取消不生效、事件丢），比同步版的 bug 难查一个量级。先把主链跑通、API 定形，再上 async。
3. 同步入口的实现（channel pump）在 async 版里**仍然是基础**（`asyncio.Queue` 就是它换了个出口）—— 先做不白干。

**M5 的目标形态**（feature gate `asyncio`，不影响同步路径）：

```python
async with pie.Session.new(cfg, llm, tools) as s:
    task = asyncio.create_task(s.aturn_async("写一篇长文"))   # 事件走 asyncio.Queue
    async for ev in s.events():
        print(ev["type"])
    answer = await task
    # task.cancel() / s.stop() 都能真的停住 shell 子进程与模型请求

### 5.3 借用与重入：`#[pyclass]` 内用 `Mutex`，锁不上就报错

- `Session`（Rust）的 `aturn` 要 `&mut self`，而回调期间 Python 可能回头调 `s.usage_report()`。
- 用 `Mutex<Pie>`（**不是 `RefCell`**：`RefCell` 不是 `Sync`，且回调可能来自另一线程）
  + `try_lock()` 失败 → 抛 `RuntimeError("session 正忙（回合进行中）")`。
- 文档明写：**回调里不要碰同一个 Session**（其它 Session/纯函数随便用）。
- free-threading（3.13t+）：`allow_threads` 在 no-GIL 构建下是 no-op，互斥只能靠 `Mutex` —— 上面的设计恰好兼容。

### 5.4 GIL 纪律（正确性红线）

1. 任何「可能跑几十秒」的 Rust 调用（模型请求、工具执行、压缩）**必须** `allow_threads`，否则会冻住整个解释器。
2. 回调只做「把事件转成 Python 对象 + 调用户函数」，不在 Rust 侧持锁进回调。
3. 不用「持 GIL」当同步手段（那在 3.13t 下不成立）。

### 5.5 Python 定义的工具（M3）

`Entry` 现在长这样：

```rust
pub struct Entry {
    pub name: &'static str,
    pub description: String,
    pub parameters: Value,
    pub call: fn(Value, ToolCtx) -> BoxFuture<OpResult>,
}
```

改造（对现有内置工具零行为变化）：

```rust
enum EntryImpl {
    // 原样：Rust 结构体工具（单态化函数指针）
    Static { call: fn(Value, ToolCtx) -> BoxFuture<OpResult> },
    // 新增：Python 回调
    Python { callback: Py<PyAny>, arg_types: ..., /* 供返回/异常桥接 */ },
}
pub struct Entry { pub name: String, pub description: String, pub parameters: Value, pub imp: EntryImpl }
```

- `name: &'static str` → `String`（`names()` 返回值跟着变成 `Vec<&str>`，调用点小改）。
- 调用：`Python::attach` → 把 args（JSON → Python dict）传进去 → 结果 `str` 直接用 / `dict` 序列化成 JSON /
  其它类型 `str()`；Python 异常 → `OpError(格式化文本)`（工具失败本来就文本化回传，不中断回合）。
- **schema 来源**两选一（先做①）：① 显式给 JSON schema；② `@pie.op(tool=True)` 装饰器从 `inspect.signature` +
  类型注解 + docstring 推导（对齐旧纯 Python 版 `@pie.op(tool=True)` 的 `parameters` 推导）。
- 线程语义要写清：Python 函数在 **tokio worker 线程**上调用（持 GIL），阻塞式 I/O 会占住一个 worker；
  默认多线程 runtime 下可接受，重 I/O 的建议自己 await/线程池。

### 5.6 类型映射表（要点）

| Rust | Python | 备注 |
|---|---|---|
| `Option<T>` | `T \| None` | `reserved_tokens: Option<i64>`：`None` ↔ Python `None`；配置侧 `"auto"` 映射为 `None` |
| `compact()` 返回值 | `int` | 被摘要替换的消息数，无变化时为 0 |
| `LlmError` / `ConfigError` | 异常层级：`PieError` → `LlmError`（带 `.status`）/ `ConfigError` / `OpError` | `status()` / `retryable()` 暴露成属性 |
| `PathBuf` | `str`（`os.fspath` 兼容） | 读写都走 `os.PathLike` |
| `Message` / `Usage` | `dict` | 字段名保持 JSONL 原名（`tool_call_id` 而非 `toolCallId`） |
| `Config.api_key` | ⚠️ `repr` 打码；默认值是**空串**（不内置 key，靠 `OPENAI_API_KEY` 兜底） | 文档与 `Config.load()` 都要提示 |

### 5.7 路径与共享资产

- 继续用 `~/.pie/`（`sessions/` `context/` `files/` `memory.md` `config.toml`），
  用 `PIE_HOME` / `PIE_CONFIG_FILE` 重定向（与 CLI 完全一致）。
- `Config.load()` 与 CLI 同样认 `OPENAI_API_KEY` / `OPENAI_BASE_URL` 两个环境变量（覆盖配置文件里的
  `api_key` / `base_url`；空串 = 没设）—— 想用 `OPENAI_*` 跑同一个脚本时不用改 TOML。
- 这意味着**旧 Python 版 / pie CLI / 绑定**共享同一批会话文件 —— 已经在做的同格式契约，
  绑定侧只是多一个消费者；旧版写的会话文件现在仍能读（见 `python-legacy.md`）。

---

## 6. 打包与分发

- 构建后端 **maturin**（`pyproject.toml` + `[tool.maturin] module-name = "pie._pie_rs", features = ["pyo3/extension-module"]`）。
- **abi3**（`pyo3/abi3-py39`，**2026-10-27 已开**）：`maturin build --release` 出 `pie-<ver>-cp39-abi3-<platform>.whl`，一条覆盖 3.9+（实测同一份文件在 3.12 与 3.14 上均通过 39 例 pytest）；若要 free-threading 支持需另出 `cp313t` wheel。
- 平台：macOS arm64/x86_64（本机）、Linux manylinux（rustls + ring，**无 C 依赖**，天然友好）、Windows msvc。
- 开发环：
  ```bash
  cd bindings/python
  uv venv && source .venv/bin/activate
  uv pip install maturin pytest
  maturin develop --release      # 装进当前 venv
  maturin build --release        # wheel 在工作区根目录的 target/wheels
  ```
- 本机注意（沿用 `README.md` 的环境备忘）：cargo 不在 PATH（用 `~/.cargo/bin`）；
  crates.io 走公司代理 MITM → `~/.cargo/config.toml` 的 `http.cainfo` / `http.proxy` 已配好，构建时置
  `CARGO_TARGET_DIR=~/.cache/pie-target`（源码在 /mnt/d 时尤其必要）。
- 版本：`pie` Cargo version = wheel version = `pie.__version__`（单一来源）。

---

## 7. 测试策略

| 层 | 做法 |
|---|---|
| Rust 单测 | 现有的 118 项保持不变（`cargo test`）——M0 的验收就是「一个不挂」 |
| 绑定单测（不联网） | `pie` 侧 `Config.base_url` 指向**本地假 SSE 服务器**：pytest 里用 `http.server` 回放固定 chunk（tool_calls → 文本 → `[DONE]`）→ 端到端跑 aturn |
| 工具/事件桥接 | 断言 `Event` 序列、Python 自定义工具被调用、异常 → `OpError` 文本 |
| 契约测试 | 与旧纯 Python `pie` 包对拍：同一台假服务器、同一任务 → 相同工具调用与文件布局（**该包已于 2026-09-23 删除，此路不再可行**；工具 schema 逐字对拍那条先例也随 `fixtures/` 移除） |
| 共享资产 | 「Rust 写会话 → Python 读」/「Python 写 → Rust 读」双向（已有 session 契约测试，扩到绑定） |
| GIL 行为 | 起两条 Python 线程：一条跑 `aturn`（慢假服务器），另一条 `time.sleep` 计数 → 验证没被冻住 |

不需要 pty（无 TUI）。

---

## 8. 里程碑

| 里程碑 | 内容 | 验收 | 估时 |
|---|---|---|---|
| **M0 结构准备** | `src/lib.rs` + `tui` feature；`main.rs` 改薄（`use pie::…`）；`bindings/python` 骨架 + `#[pymodule]` 空模块 | `cargo test` 全绿、CLI 行为不变、`import pie` 成功 | 0.5d |
| **M1 最小闭环** | `Config` + `LlmClient` + `ToolRegistry::builtins` + `Session`（`new`/`load`/`resume`/`ephemeral`/`aturn`/`save`）+ 事件回调 + 错误层级 | 一段 Python 脚本跑通「提问 → 模型调 `read` → 打印答复」；pytest 走假服务器 | 2–3d |
| **M2 API 补齐** | `run()`、`Cancel`、`compact`/`compression_history`/`full_history`/`usage_report`/`reset`、`list_sessions`、`Config` 属性 + `to_dict`/`update`、`PIE_HOME` 支持 | 能力对齐 CLI；上述对象都有回归用例 | 1–2d |
| **M3 Python 工具** ✅ | `Entry` 动态变体 + `register()` + `@pie.op(tool=True)`（签名→schema）+ 返回值/异常桥接 + 线程语义文档 | Python 工具被模型调用、结果回传、异常文本化；与内置工具同列表 | 2d |
| **M4 打包** 🔶 | maturin + abi3 + `py.typed` / `.pyi` + README 示例 + `__version__` | 干净 venv 里 `pip install` wheel 可用 | 1–2d |
| **M5** ✅ | `aturn_async` + `events()`（`pyo3-async-runtimes 0.29`，feature gate `asyncio`；三个坑见 §5.2） | `await` 版本可用、**`task.cancel()` 真能停住**、不破坏同步路径 | 2–4d |
| M5 剩余 | free-threading wheel；PyPI/CI | — | 按需 |

依赖顺序：M1 之后（M2 与 M3 可并行）；M4 最早在 M1 后可先做（便于分发试用）。

---

## 9. 风险清单

| 风险 | 影响 | 对策 |
|---|---|---|
| GIL 死锁 / 回调重入 | 卡死或 panic 穿过 FFI（进程崩） | §5.4 纪律 + `Mutex::try_lock` + 回调里禁碰同一 Session + 有专门回归 |
| 阻塞式 Python 工具占住 tokio worker | 并发下降、看似卡住 | 多线程 runtime + 文档；必要时 `spawn_blocking` |
| 类型面漂移（Rust 字段改了、Python 没跟上） | 静默错误 | dict-first（JSON 自动同步）+ `.pyi` 由 Rust 测试对拍字段名 |
| `pie/` 未进 git | 大重构（方案 B）不可回退 | **M0 前先 `git add pie/`** |
| 与旧 Python 版行为分叉 | 用户预期落差 | 文档明确「有意差异」清单（现收在 `docs/python-legacy.md`） |
| PyO3 版本 API 变动（如 `Python::with_gil` → `Python::attach`） | 编译不过 | 动手时以锁定版本的文档为准，别照抄过时示例 |
| abi3 + free-threading 目标不同 | wheel 矩阵变大 | 先只出 abi3 常规 wheel，3.13t 按需 |

---

## 10. 待拍板的点

**M1 已按推荐默认开工**（括号里是实际采取的选项，要改现在改最便宜）：

1. **包名 / 模块名**：`pie_rs`（扩展模块 `pie._pie_rs`）？还是叫 `pie.rust` / 别的？
   → 先用了 `pie_rs`，**2026-09-23 用户点名改成 `pie`**（外壳包 `pie/`、扩展模块 `pie._pie_rs`、
   发行名也改成 `pie`）—— 曾与旧纯 Python 版同名（那个实现已删除，现无冲突）。
2. **异步**：同步为主 + M5 补原生 async（推荐，见 §5.2；两者共用同一个内部实现，不冲突），
   还是 M1 就直接上 asyncio（少一轮 API 定形，但前面三周的 bug 面更大）？ → 已按 **同步为主**。
3. **事件形态**：回调 + 迭代器都给（草案），还是只给回调？ → 已只给 **`on_event` 回调**（迭代器 / `async for` 留给 M5）。
4. **Config 形态**：dict-first（`to_dict`/`update` + 少量属性）还是逐字段属性？
   → 已用 **常用字段属性**（`to_dict`/`update` 放 M2；核心 `Config` 没实现 Serialize，做它要先给核心加）。
5. **M3（Python 自定义工具）是否进第一版**？ → 暂不进（M1 只内置四件套）。
6. **结构**：方案 A（lib.rs + feature，最小侵入）还是直接上方案 B（三分 workspace）？ → 已用 **方案 A**。
7. **分发范围**：本机 `maturin develop` 自用，还是要 wheel 分发 / 进 CI？ → 暂本机自用（abi3 wheel 是 M4）。

---

## 11. 实现时定的东西（M0 / M1，写完才知道的）

### 结构（方案 A 落地）

- 根包 `pie` 是 SDK 和 CLI 入口，`pie-tui` 与 `pie-server` 是可选依赖。用 `cargo tree -p pie --no-default-features` 验证无界面依赖图。
- `bindings/python` 是 workspace 成员 `pie-py`，直接依赖 `pie-core`，只在绑定内部将其命名为 `pie`。另外启用 `pie-cu` 的 `tool` feature，支持 `Registry.from_spec("cu")`，不编译其原生后端。
  原生模块为 `_pie_rs`，maturin 的 `module-name` 为 `pie._pie_rs`。
- 核心为绑定加的两处：`tools::Entry` / `tools::ToolRegistry` 加 `#[derive(Clone)]`
  （绑定要拿副本建会话；`LlmClient` / `Config` 本来就 Clone）。

### PyO3 0.29 的 API 坑（都是编译期踩出来的）

1. `Python::with_gil` / `allow_threads` 现在叫 **`Python::attach` / `py.detach`**。
2. `detach` 的闭包要 `Ungil`。stable 下 `Ungil` 就是 `Send`，但**按引用捕获**的闭包还要被捕获类型
   是 `Sync` —— 而 `mpsc::Receiver` 是 `Send + !Sync` → `py.detach(|| rx.recv())` **编译不过**。
   写法：把 receiver **按值**进闭包再带出来：
   `let mut rx = rx; loop { let (next, ev) = py.detach(move || { let e = rx.recv(); (rx, e) }); rx = next; … }`。
3. `bool::into_pyobject` 给的是 `Borrowed<PyBool>`（Python 里 bool 是单例）→ 要 `.to_owned()`
   再 `.into_any().unbind()`；`i64` / `f64` / `&str` 直接给 `Bound`。
4. 给异常实例挂属性（如 `.status`）：`PyErr::new_err` **拿不到实例** → 用
   `py.get_type::<LlmError>().call1((msg,))` 造实例 → `setattr` → `PyErr::from_value(inst)`。
5. macOS 的扩展模块由 Python 宿主解析符号。`bindings/python/build.rs` 调用
   `pyo3_build_config::add_extension_module_link_args()`，使 `cargo build --workspace` 同样支持这个链接方式。

### 回合 pump 的形状（§5.1 的落地）

- 会话锁 = `Arc<tokio::sync::Mutex<Session>>`；`aturn` 开始时 `try_lock_owned()`（拿到就移进
  `spawn` 的任务里跨 await 持有，所以必须 tokio 的锁，不是 `std::sync::Mutex`）。
- 忙 → 直接 `RuntimeError("session 正忙")`（**不排队**：排队会在「回调里碰同一个 session」时死锁）。
- 事件：`mpsc` + 调用线程 pump（`py.detach` 等事件、回 GIL 调用户回调）——**用户代码永远不在 tokio 线程上跑**。
- 回调抛异常：记下来，**让回合跑完**再抛回去（半路撤会把历史写坏）；这条要有用例。
- `s.stop()`：把当前回合的 `Cancel` 存在 `current: Mutex<Option<Cancel>>` 里供别的线程触发。

### 与旧 Python 版不一致的地方（照实暴露，不偷偷改）

- `cfg.compaction` 控制自动摘要，默认关闭。手动 `compact()` 会调用当前模型。
  通过 `cfg.update({"compaction": {"keep_last_turns": 2, "auto": False}})` 让摘要与归档保留最近两轮。

- `Config` **没实现 Serialize** → `to_dict()` 要等给核心加上（或手写每个字段），所以 M1 只给了常用属性。

### 测试与环境

- 绑定回归 = pytest + **本地假 SSE 端点**（`http.server`，按 `messages[-1].role` 决定回工具调用还是最终答复）；
  一条不联网。`PIE_HOME` 指到 tmp 目录 → 不碰真实 `~/.pie`（`ephemeral` 不落盘另有断言）。
- `.gitignore` 加了 `pie/bindings/*/target/`（这个 crate 有自己的 target/）。
- 绑定侧 dev 环境：`bindings/python/.venv`（maturin + pytest）。
- **类型检查：`uvx ty check .`**（2026-12-13 起，**整个绑定目录、含 tests**）。Astral 的 `ty`
  （Rust，极快，零安装 —— `uvx` 直接拉）：包（含手写的 `.pyi`）、`examples/`、`tests/` 全查，**已归零**。
  第一次跑就抓到三类真问题：
  - 存根 9 条（`Awaitable` 未导入、`Chat` 方法缺 `...` 导致隐式返回 `None`、`_tool.py` 对
    `Callable` 取 `__name__` —— 后者还是真 bug：`functools.partial` 没有该属性）；
  - `examples/` 6 条**真漂移**（`pie.suspend_progress` 已删、`aturn` 不再收 `on_event=` / `cancel=`、
    `Session.resume` 不存在、`append(aturn(...))` 少了 `await`）—— 用户照抄就会炸；
  - `tests/` 43 条：fake server 的动态属性（收进 `_Server` 类）、回调注解还写着 `list[dict]`（应为
    `list[pie.Event]`）、一个 `seen: list[tuple[int, int]]` 实际存了 3 元组（**真 bug**）、
    故意的非法值（`response_format="xml"`）改用 `# ty: ignore[invalid-argument-type]`。

  ⚠ `ty` **没有** `stubtest` 等价物（只有 `check` / `server`）—— “`.pyi` 与方法名/签名与 Rust
  实现是否一致”仍靠 `tests/test_stub_parity.py`，以及（要更彻底时）`python -m mypy.stubtest pie`。

### 按次旋钮补齐：`reasoning_effort` / `response_format`（2026-10-04）

用户：「`LlmClient.complete` / `.stream` 的请求参数也加上 `reasoning_effort`、`response_format`吧。」

对照 DeepSeek 的 chat-completions 文档我们缺的可设项共 5 个（`temperature` / `top_p` / `response_format` /
`stop` / `tool_choice` / `logprobs` / `user_id`；两个 `*_penalty` 已 deprecated、不该发）。这次只补**两个
最常用的**，且都做成**按次覆盖**（不进 Config、不写回文件——与 `max_steps` / `stream` 同一条口径）：

- 核心：`LlmClient::complete` / `stream` 多两个尾参；`Pie::turn`、绑定的 `turn` /
  `aturn` / `turn_future` / `run` / `arun` 跟着透传。
- `reasoning_effort: Option<&str>`：`None` = 用客户端自身的（= 配置值）；`Some` = 覆盖，且与配置值
  **过同一套归一**（空串 / `none` = 关闭思考 → 改发 `thinking: {type: disabled}`）。
  归一函数提到 `config::normalize_reasoning_effort`（原来 `Config` 那个方法体）——三个消费者一处定义。
- `response_format: ResponseFormat`（`Text` / `JsonObject`，默认 `Text`）：`Text` **不发**该字段
  （服务端默认就是 text，少发一个字段对非 DeepSeek 端点也更安全）；`JsonObject` 才发
  `{"type": "json_object"}`。绑定侧收字符串（`None` / `"text"` / `"json_object"`），
  `crate::parse_response_format` 解析，非法值当场抛 `PieError`。
- 一个坑：绑定里 `response_format` 必须在**持 GIL 的那层**就解析好——回合块返回的是 `LlmError`，
  `?` 一个 `PyErr` 进不去（`turn` / `aturn` / `turn_future` 各一处）。
- 回归：核心 `request_body_per_call_overrides`（覆盖 / 关闭思考 / 默认不发 / 字符串解析）、
  绑定两条（同步 `complete` + `turn`、异步 `aturn` 的 kwargs 透传）+ 非法值报错。
- 核心的 `llm::RequestOptions` 统一控制模型、温度、输出上限、思考强度、回复格式和流式开关。
  Python 的 `pie.LlmOptions` 用于无状态调用，绑定将流式开关设为关闭。

### M5：asyncio 入口（2026-09-23）

API 形状（§5.2 的目标形态）：

```python
task = asyncio.create_task(s.aturn("写一篇长文"))   # 事件走 asyncio.Queue
async for ev in s.events():
    print(ev["type"])
answer = await task
```

- **Rust 侧只留三个小口**（`#[cfg(feature = "asyncio")]`，默认开）：
  `Session.aturn()`（建队列 + 登记 + 转交给 Python 胶水）、`Session.turn_future(input, sink, …)`
  （`pyo3_async_runtimes::tokio::future_into_py`，回合跑在**进程级** runtime 上）、`Session.events()`
  （返回 `pie._async._Events`）。队列在 `aturn` 里**同步**建好并登记 → 返回后 `s.events()`
  立刻可用（不用先 await 一下让协程跑起来）。
- **胶水在 Python 侧**（`pie/_async.py`）——三条坑逐条对着 §5.2 办：
  1. **事件怎么给**：`sink` 从 tokio 线程被调用，只做 `loop.call_soon_threadsafe(queue.put_nowait, ev)`
     （`asyncio.Queue` 不是线程安全的）；回合结束时推一个 `None` → 胶水换成哨兵 → `async for` 自然结束。
     用户代码**仍然不在 tokio 线程上跑**。
  2. **取消**：对正在执行的 `Session.aturn` 调用 `task.cancel()` 后，等待该任务会收到
     `CancelledError`。此时 Rust 已完成工具消息配对、历史写入和 `turn/completed` 事件派发，
     可以立即复用会话。同步工具如果仍在阻塞，取消也要等待它返回。
  3. **loop / runtime 生命周期**：runtime 是进程级的，不随 loop 生死；**一个进程一个 loop 最稳**
     （写进模块 docstring）。
- 依赖：`pyo3-async-runtimes 0.29`（feature 名是 **`tokio-runtime`**，不是 `tokio`）+ optional，
  `default = ["asyncio"]`。
- 回归：`events()` 早调报错、`aturn` 的完整事件序列 + 答复、取消（含取消后会话仍可用）。

### 命名对齐：`turn` / `aturn` + `run` / `arun`（2026-10-04）

用户：「可以加一个 `arun`（异步 run）嘛？同时 Python 侧的 `Session.aturn` 表示异步运行，同步版本叫
`Session.turn` 这样 ok 嘛？」—— **ok，而且更自洽**：`a` 前缀在 Python 里就是 async 的惯例，
而在此之前 `Session.aturn` 是**同步**的（`a` 来自 Rust 的 `async fn`），异步那个反而叫 `aturn_async`。

| | 同步（阻塞，期间释放 GIL） | 异步（返回可 await 的对象） |
|---|---|---|
| 会话 | `Session.turn(input, on_event=…)` | `Session.aturn(input)`（事件走 `events()`） |
| 一次性 | `pie.run(task, …)` | `pie.arun(task, …)` |

- `arun` **不绕线程**：与 `Session.aturn` 同一条路（`future_into_py` + 进程级 runtime），回合期间
  事件循环不阻塞；`run` / `arun` 共用 `resolve_runtime()` 解析默认件（免得默认值分叉）。
- **兼容**：旧的**同步** `aturn` → 改名 `turn`（同名反向，保留不了兼容，所以 docstring 里写明了
  「旧代码 `session.aturn("…")` 现在会拿到一个没被 await 的 coroutine」）；一度留过 `aturn_async`
  别名，随后**删掉**（`aturn` 已经是异步那个名字了 —— 用户点名删的）。胶水函数也随之改名 `pie._async.aturn`。
- `turn_future` 仍是底层口（`pie/_async.py` 用），名字没动。
- 回归：绑定 30 例（新增 `arun` 一条；同步调用整体改名为 `turn`）。

### M3：Python 工具（2026-09-23）

- **核心一侧**：`Entry` 的名字改 `String`、调用体换成 `CallFn = Arc<dyn Fn(Value, ToolCtx) -> BoxFuture<OpResult>>`
  （内置工具包 `erased::<T>` 的 fn 指针，Python 工具包绑定给的回调）→ **两条路共用同一条分发链**，
  模型看不出区别；`Debug` 手写（`dyn Fn` 不是 Debug）。
- **schema 在 Python 侧算**（`pie/_op.py` 的 `tool()` / `_type_to_schema`，与旧纯 Python 版**逐字同款**）：
  实测同一批签名两边产出的 `definition()` **逐字相同**（`str/int/float/bool/list/dict/Optional`；
  下划线参数不进 schema；描述取 `description` → docstring 首行 → 函数名）。
- **注册口是 `Registry.register(...)`**：
  两种用法 `register(pie.op(tool=True)(fn))` / `register(name=…, handler=…, description=…, parameters=…, tool=True)`。
  支持同步函数、`async def` 和实现了同步或异步 `__call__` 的对象。工具名须符合
  `[A-Za-z0-9_-]{1,64}` 且不能重复。首个位置参数可标注 `pie.Ctx`，其余按关键字传参。见 [扩展加载](extension.md#python-sdk-扩展)。
- **调用**时若 handler 返回可等待对象，绑定会等待它完成。最终结果须为 `str` 或 `dict`。
  抛出的异常以 `[工具错误] …` 回给模型，回合继续。工具中不要操作正在执行的同一个 Session。
- **事件循环**由调用方式决定。`await session.aturn(...)` 在调用方的 asyncio 循环运行协程，
  适合复用绑定到该循环的异步客户端。`session.turn(...)` 在后台线程为每次异步工具调用
  单独执行 `asyncio.run`，不要跨次复用绑定到旧循环的连接。`session.stop()` 会请求取消
  正在运行的协程，工具可以在 `finally` 中释放资源。

### M2 补齐 + 类型存根（2026-09-23）

- **补齐的 API**：模块级 `run(task, config=None, llm=None, tools=None, max_steps=…, stream=…,
  parallel_tools=…)`（内部就是「建临时会话 → `aturn`」，**无会话不落盘**）、`list_sessions(limit=None)`
  （键名与 CLI `sessions --json` 一致）、`Config.to_dict()` / `update(dict)`、
  `Session.clear_window()` / `set_model()` / `set_reasoning_effort()` / `config`（快照）。
- **`to_dict` / `update` 复用核心的 `Config::to_toml()`**（为此把它从 private 改成 `pub`）：
  字段列表只有那一份，绑定侧不再抄一遍。`update` 的语义是「当前值 → 打补丁 → 再 deserialize 一遍」
  → 归一/校验与读配置文件同一条路；**未知键直接报错**（打错字不会静默失效）；运行时字段
  （`config_file` / `system_prompt` / …）原样保留。
- **类型存根** `python/pie/_pie_rs.pyi`：dict 形状写成 `TypedDict`（例如 `ToolStarted` 包含实际执行的 `arguments`）。三条对拍用例防漂移：`__all__` ⊆ 存根、
  类上的公开属性双向对拍、事件 dict 的键 ⊆ 对应 TypedDict。
  - ⚠ `__init__.py` 里再导出**类型名**要用 `if TYPE_CHECKING:` + **`X as X`** 写法：
    `--strict` 下 mypy 不认隐式再导出（普通 `from … import X` 在外面会「未定义」）；
    同时**别放进 `__all__`**（那会让运行时的 `import *` 炸，这些名字只在 `.pyi` 里存在）。
- 验收：`mypy --strict` 干净（含判别联合的 `reveal_type` 窄化），pytest 20 例全绿。


### 与 Rust 面的对齐（2026-11-29 审过一遍）

按方法逐个对过：`Chat` 8/8 完全对齐（ `Batch` / `Sample` / `Stats` / 去重器已于 2026-12-11 从两边一起删掉）；
`Pie` / `Session` 的差异如下，**都是有意的**。

**形状对齐（改了）**

- **`pie.LlmOptions`** 是无状态调用的参数：构造时一次给全（Rust 是结构体字面量，
  这里是关键字实参），之后只读 —— 不再有链式 setter（那等于再造一个 builder）。
  ```python
  opts = pie.LlmOptions(temperature=0.2, max_tokens=64, response_format="json_object")
  ```
- `p.tools(..)` / `p.chat(..).tools(..)` / 子会话 `.tools(..)` 的入参统一：`None` / `""` = **无工具**，
  `"core"` = 内置全量，`"read,ls"` = `--tools` 说明，`Registry` = 整张表。
  `pie.Registry()` 一直是**空表**（无工具），`Registry.builtins(cfg)` 才是全量。
- `Session.turn(..)` / `aturn(..)` / `turn_future(..)` 的 `input` 也吃一批消息
  （`[{role, content}, …]`，开头的 `system` 换掉 system prompt —— 与 Rust `TurnInput::Messages` 相同）。
- 补上：`Pie.temperature(..)` / `Pie.max_tokens(..)`（按次旋钮）、`Session.retry()`、
  `Session.thinking_levels()`。

**故意不绑（Python 自己拼得出来 / 属于 CLI）**

| Rust | 为什么不在 Python |
| --- | --- |
| `Pie::models()` / `Pie::balance()` | CLI/TUI 用；要模型的用 `LlmClient.list_models` / `fetch_balance` |

**命名漂移（保留旧名，别按 Rust 名字找）**

| Python | Rust | 说明 |
| --- | --- | --- |
| `Session.stop()` | `Pie::cancel()` | 返回 `bool`（是否真停到了东西）；`pie/_async.py` 的 `CancelledError` 桥接就调它 |
| `Session.set_tools(reg)` | `Pie::tools(reg)` | 旧名，保留兼容 |

## 具名扩展

[CU 扩展](cu.md#cu-扩展与-mcp-导出) 可用 `tools.merge(pie.cu.extension())` 安装。`tools.specs()` 列出模型工具，`tools.specs("mcp")` 返回 MCP 工具声明，`tools.exports("mcp")` 返回导出名到规范名的映射。注册不会启动 MCP Server。

```python
memory = pie.Registry(name="memory")

@memory.op(tool=True, command=True, mcp=True)
async def search(ctx: pie.Ctx, query: str, limit: int = 10):
    ctx.emit("memory/updated", {"limit": limit})
    return {"query": query, "limit": limit}

@memory.on("memory/updated")
async def updated(event, ctx):
    print(event["limit"])

tools = pie.Registry.builtins(config)
tools.merge(memory)
session = pie.Session.ephemeral(config, client, tools)
rows = session.apply("memory/search", query="pie")
```

`@memory.op(tool=True)` 默认打开模型出口。`@pie.op` 生成可直接调用的 `OpDef` 声明，交给 `tools.register(declaration, command="/a", tool=False)` 安装。直接传入 handler 时需显式开启出口。回调返回的普通 JSON 保持结构，工具的 body、header、state 字典仍按工具协议处理。异步宿主用 `await p.apply(method, **params)`。

`session.apply()`、`await p.apply()`、`receipt.result()` 和 `await receipt` 使用相同的结果规则。

- 普通成功结果直接返回 Python 值，保留字典、列表、数值、空字符串及 `None` 等类型。
- 成功结果带头信息、落盘文件、附件或预览时返回 `pie.Output`。`content` 是原始正文，`headers` 是有序键值对列表，`spill` 是 `pathlib.Path` 或 `None`，`attachments` 和 `previews` 分别是提交给模型和仅供显示的文件描述列表。嵌套处理函数可原样返回该对象。
- 已执行但失败、取消或超时时抛出 `pie.OpError`。`exc.status` 分别为 `failed`、`cancelled`、`timeout`。`exc.output` 保留完整的 `pie.Output`，超时秒数可读 `exc.output.timeout_secs`，即使正文为空也能识别失败。
- 未知操作、拒绝调用或等待已排队的回执也会抛出 `pie.OpError`，此时 `status` 和 `output` 均为 `None`。

扩展内 `receipt = ctx.submit(method, **params)` 在返回前已提交。检查 `receipt.state`，pending 或 applied 可用 `await receipt` 取结果。同步调用者可使用 `receipt.result()`。queued 表示已交给宿主，当前回调等待会报错。用 `@memory.on` 绑定异步监听器，随会话解绑。

同步监听器可直接读取已完成回执。会话写入已排队时，`result()` 和 `await` 均抛出 `pie.OpError`，无需再次提交。在 Tokio 或 asyncio 循环上对 pending 回执调用 `result()` 会抛出 `RuntimeError`，原回执仍可等待。嵌套调用继承提交时的事件循环与上下文变量。普通通知在后台按会话排队，同步修改模型也能触发首次通知。关闭时会丢弃积压通知，需要观察到结果时请在释放会话前等待相应事件。
