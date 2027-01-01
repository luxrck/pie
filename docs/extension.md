## 操作与出口

用 `Registry::new("memory")` 声明扩展，用 `Registry::builtins(defaults)` 建宿主表。普通函数使用 `#[pie::op]`。需要自己实现 `Operation` 时用 `registry.typed::<T>(name, exports)`。两种写法共享注册校验与调度。

```rust
/// Look up a memory by name.
#[pie::op(tool, command="/a", mcp)]
async fn search(ctx: pie::Ctx, query: String) -> pie::OpResult {
    Ok(ctx.state.get(&query).unwrap_or_default().into())
}

let mut memory = pie::Registry::new("memory");
memory.register(search)?;
registry.merge(memory)?;
```

规范名是 `memory/search`。默认工具名为 `memory_search`，默认命令为 `/memory search`，MCP 候选名为 `memory__search`。MCP 声明不会启动服务。出口可以通过 `[tools]`、`[commands]`、`[mcp]` 的 `spec` 独立筛选，支持 `memory/*` 和 `memory/search as find`。命令接受 JSON 对象，也可以将唯一必填字符串作为位置参数，其他选项用 `--limit 10`。

持有会话时用 `pie.apply(op).await`。扩展调用 `ctx.submit(method, params)?` 即提交，回执可等待。工具或监听器请求会话写操作时只排队，等待该回执立即报错，不能重提。持有共享会话的外部宿主可预先创建 `Ctx::client(&pie).await`，提交后自动唤醒空闲会话。关闭会话会终止等待。取消不依赖会话锁。

`registry.on(topic, |event, ctx| Box::pin(async move { ... }))` 按会话绑定。可编辑事件串行等待，其他通知经过 256 项有界队列，过载时丢弃新通知并告警。单个通知超时为 30 秒。只有绑定的扩展身份能通过 `ctx.emit("memory/updated", data)` 发布本域通知。

## stdio MCP 服务

```sh
pie mcp --list       # 查看各扩展声明的工具数和默认启用数
pie mcp --list cu    # 查看 pie mcp cu 会提供哪些工具
pie mcp              # 按 [mcp].spec 导出
pie mcp cu           # 选择 CU
pie mcp cu,memory    # 还需编译并安装 memory 示例扩展
```

`--list` 只查看注册表，不启动服务。指定扩展时会列出每个工具的启用状态，已启用的工具显示客户端实际使用的名称。扩展名可以是 `list`，例如 `pie mcp list` 会尝试启动这个扩展。

MCP 客户端通过标准输入输出启动并连接 Pie。日志写入标准错误。每个进程使用独立的临时会话，同一连接内的工具串行执行并共享扩展状态。无需启动 `pie server` 或填写模型 API Key。

```toml
[mcp]
spec = ["cu/windows as windows", "memory/*"]
```

- 不带参数时，未配置 `[mcp].spec` 就不会导出工具。单独设置 `[tools]` 不会开放 MCP 访问。
- 指定扩展时，未配置 `[mcp].spec` 就导出该扩展声明的全部 MCP 工具。已有配置时只取交集，并保留配置中的别名。上例中 `pie mcp cu` 只导出 `windows`。显式指定的扩展不存在或没有可用出口时启动失败。
- `tools/list` 返回导出名和输入 Schema。`tools/call` 仅接受已导出的名字。JSON 对象以文本和 `structuredContent` 两种形式返回，图片以 MCP 图片块返回。执行失败时检查 `isError`。可用 `notifications/cancelled` 取消运行中或等待中的调用。

CU 的客户端配置与权限见 [接入 MCP 客户端](cu.md#接入-mcp-客户端)。WASM 扩展需要启用 `wasm` feature。

# 旧版扩展设计记录

> 以下内容是已退役的 Python 插件宿主方案。当前的订阅、操作和扩展状态见[事件与操作](events.md)。
> 当前摘要和归档操作分别为 `context/compact` 与 `context/clear`，均无模式参数。
> WASM 组件见 [WASM 扩展](wasm-extension.md)，外部工具见[工具契约](tool-contract.md)。

---

## 0. 一句话

**用 Python 写扩展 = 订阅事件 + 用 `S` 改当前实例**（两条通道都已落地，见 §5）：

```python
session.on("tool_call", lambda event, S: S.cancel())
```

- `session.on(kind, fn)` —— **唯一注册面**；回调**可以表态**：`None` = 通过，一句理由 = 否决
  （只对 `tool_call` 这类「动作前」的事件有含义）；
- `event` —— 值的字典（事件词汇表见 `crates/core/src/event.rs`）；
- `S` —— **当前会话的代理**：**属性 = 事实（读）**、**方法 = 已有的 `Session` 方法（改）**；
- 「改」要么**立即**（方法只需 `&self`），要么**排队到 apply point**（方法要 `&mut self`）——**规则就这一条**；
- 「拦」只有一条通道：**同步订阅的回调返回值**（`Err(理由)`），且只有 `tool_call` 会被真正拦下。

## 1. Rust 侧现状

**已就位**

| | |
|---|---|
| 事件词汇表 | `event.rs`：`TurnEvent` / `SessionEvent` / `Event` 信封（`Turn` / `Session` 两支） |
| 出口 | `EventBus::send(event)`（**一律同步**：在发事件那条线程上按注册顺序调完才返回）+ `Subscription`（drop 即退订）；`Session::on(..)` |
| 拿工具句柄 | `Session::tool(name) -> Option<ToolHandle>`（调回原工具的实现快照） |
| 注册表 | `Registry`：`get` / `handle` / `specs` / `names` / `inject_defaults` / `dispatch` |
| 长活宿主 | `pyhost.rs`（一行一 JSON、`id` 配对、**首行清单**、懒重启、按进程组杀）——`repl` 在用 |

**当时缺、现已补齐的四样**（留档，免得又有人去「补」一遍）：

| 曾经缺 | 现在 |
|---|---|
| 事件里没有**调用 id** | 事件词汇表已统一到 `serde`（`tag = "type"`），`Event::name()` 是唯一词表 |
| `on` 的第二个参数 | 回调本就是 `Fn(&Event) -> Result<(), String>`（表态走返回值）+ 宿主侧 `_Proxy(ctx)` 就是 `S` |
| 宿主协议 | 清单报 `extensions.subscribe`；事件帧 + **动作帧**（`{"call":N,…}`）两类都在跑 |
| 载体不统一 | `pyplugin` 已迁到 `PyHost`（宿主只剩一份传输） |

## 2. `S` 的形状（**冻结：不新增 Session 方法**）

**属性**（`Session` 现有 pub 字段的投影，只读）：`path` / `model` / `cwd` / `usage` / `title` / `tools()`。

**方法**（`Session` 现有公开方法，按「要不要 `&mut self`」天然分两档）：

| 立即（`&self`） | 排队到生效点（`&mut self`） |
|---|---|
| `cancel()` / `save()` / `usage_report()` / `tool(name)` | `set_model(name)` / `set_reasoning_effort(level)` / `compact(mode)` / `clear_window()` / `reset()` |

**生效点**：**每步开头一处**（`aturn` 循环顶部 —— 那里上一批工具已回填完、历史里无悬挂 `tool_call`，
改配置 / 压缩都不会把 API 序列弄乱）。动作只保证「**从下一个生效点起**生效」，不保证当场。

（设计里曾提「四处生效点」；实测一处就够 —— 工具调用之后一定回到循环顶部，所以那一处已覆盖
「回合开头」与「工具回填之后」。多开只会多几个「历史里可能有悬挂 `tool_call`」的窗口。）

⚠ **这一节是冻结的**：`note` / `set_cwd` / `replace_tool` / `rewrite_tool_output` / `remove_tool`
这类**新方法一律不加**。要「改工具广告 / 改注册表」这类能力，等链路通了之后另开一题。

## 3. 已废弃的概念（别再复活）

| 废弃 | 为什么 |
|---|---|
| 决策点 / `Reply`（`Allow`/`Deny`/`ReplaceArgs`/`Abort`）god-enum | 换成**一条极小的同步通道**：订阅回调返回 `Ok(())` / `Err(理由)` —— 两态，没有枚举。**改写**走「改掉手上那份事件」（Rust 订阅者拿 `&mut Event`；wasm 扩展调 `current_event::set_data`），白名单在 `event::apply_rewrite` —— 仍然**没有枚举**。 |
| `Ctx { facts, caps }` / `CtxFacts` | 它的两半就是 `S` 的**属性**与**方法**，不需要额外一个类型 |
| `Action` 枚举 | 线上形状就是「**方法名 + 参数**」（`{"method":…,"args":…}`），Rust 侧不再平行维护一份词表 |
| hooks 清单（`"hooks": ["before_tool", …]`） | 只有一份订阅清单（`"subscribe"`） |
| `Hooks` trait / `Decision` / `on_decide` | 同上；回调**不返回**任何东西，要改就调 `S` 的方法 |
| 回调拿 `&mut Session` | 跨进程拿不到；进程内也在 `aturn` 的 `&mut` 之外 → 一律走 `S`（排队） |
| 给 `Session` 加新方法 | **冻结**：代理只暴露已有方法 |

## 4. 协议（在 `pyplugin` 的宿主上「加键」，不新建）

**清单**（stdout 首行）：

```json
{ "tools": [ … ],
  "extensions": { "subscribe": ["tool_call", "turn_done"] },
  "warnings": [] }
```

**三种帧**

| 方向 | 形状 | 阻塞 |
|---|---|---|
| Rust → 宿主（事件） | `{"event":{"type":"tool_call",…}, "ctx":{ …S 的属性… }}` | **否**（写一行就走；可否决的 kind 要等回话） |
| Rust → 宿主（要回话的事件） | 同上，但**等**这一行的应答 | 是（一次往返；带超时） |
| 宿主 → Rust（表态） | `{"id":N,"deny":"理由"｜null}` | — |
| 宿主 → Rust（**动作**） | `{"call":7,"session":"…","method":"cancel","args":{}}` | 要回执 |
| Rust → 宿主（动作回执） | `{"call_reply":7,"result":{"ok":true,"effective":"now"｜"next_step"}}` | — |

⚠ **两个方向的 `id` 各用各的键**（`id` = Rust 发起，`call` = 宿主发起，回执用 `call_reply`）：
两边各自从 1 开始数，共用一个键必撞。动作帧带 `session`（宿主是进程级共享的，得说改的是哪个会话），
Rust 侧按 `session → Actions` 路由（`Registry.actions_handle()`）。

三条约定：

1. **订阅过滤写在清单里**（Rust 据此决定发不发）；**默认不含 token 增量**——`assistant_text` /
   `reasoning` 这类逐帧事件要显式订阅（远端观察者一次工具调用就是一次 IPC，别把增量灌进去）。
2. **帧里带会话身份**（`ctx.session_id` / `ctx.path`）：宿主是**进程级共享**的（挂在 `Registry` 上、
   被同进程多个会话复用），而订阅是**会话级**的 —— 插件的自有状态也得按会话 key。
3. **回执的 `ok` 只表示「已受理」**，不等于「已生效」（`effective` 说清楚），否则插件会写出
   「我改了怎么没变」这种困惑。

## 4.5 插件放哪儿 / 怎么写（已落地）

```
~/.pie/plugins/no_rm.py        # 文件 = 插件；也可以写 @tool（工具），或者两者都写
```

**插件不需要装任何包**（包括 pie 绑定）。宿主启动时先试真绑定，装了就用它；没装就把编译期
嵌进来的 `_tool.py`（12 KB 纯 Python，与 `bindings/python` 里那份**同一个源文件**）`exec` 成
`sys.modules['pie']` 垫片 —— 于是插件里 `from pie import op` 照常能写，那个解释器里却一个包
都没有。垫片只提供糖（`op` / `OpDef` / `SessionProxy`）；想用 `pie.llm()` / `pie.Session` 的
插件才自己把完整绑定装进它的解释器（那时 `@op(tool=True)` 就是绑定里那个类，宿主按**形状**认它，
不是 `isinstance`）。

```python
def no_rm(S, event):                     # `S` 在**第一位**（与工具一致）；event = 事件 dict
    if event.get("name") != "bash":
        return None
    if "rm " in (event.get("arguments") or {}).get("command", ""):
        return "策略拒绝：检测到 rm"       # ← 返回一句理由 = 否决（只有 tool_call 有这档）
    return None                           # None = 通过

session.on("tool_call", no_rm)            # `session` 由宿主注进模块 globals（同 `tool`）
```

**工具返回值**（`@op(tool=True)` 的函数）：

```python
def f(...) -> str:                  # ① 原样当工具输出：作者自己排 `header! { … }` + 空行 + 正文
def f(...) -> dict:                 # ② 结构化（三个键都可选；头区由宿主渲染，与手写逐字相同）
    return {"body": "正文", "header": {"count": 3}, "state": {"n": 1}}
```

- `header` 的值**不限形状**（数组 / 嵌套对象照原样渲染）；不认识的键 → 工具错误（不猜）。
- **`header` 的 `attachments` 键 = 交给模型的图 / 文档**（路径、路径数组，或
  `{"path": …, "purpose": …}`）：与 `state` 一样是**宿主消费的键** —— 读出来就从头区摘掉
  （模型看不到），解析成 `Attachment::{Image,File}` 后与 `read` 走**同一条投递路**
  （`Session::settle_output`）。种类只看扩展名（`image/*` → 图，docx/pdf/… → 文档）；
  认不出的扩展名 / 文件不在 / 文档碰上 `[files] purpose = off` → 只告警跳过（不是工具错误）。
- `state` 是这次调用结束时的最终值，**优先于同一次调用里 `S.state` 的写入**；不给就用 `S.state`
  （`S` 那个 dict 的当前内容）。没声明 `S` 也能靠返回值给 `state`。
- 成败仍是结构化的：**抛异常 = 失败**（没有 `status` 键让你手写）。

Shell 工具没有 dict：stdout 文本 + `header! { "state": … }` / `header! { "attachments": … }`
就是它的同一份契约（两个键都由宿主消费，模型看不到）。

`S`：**属性**=事实（`S.session_id` / `S.session_path` / `S.cwd` / `S.model`），**方法**=动作
（`S.cancel()` / `S.set_model(…)` / `S.set_reasoning_effort(…)` / `S.compact(mode)` / `S.clear_window()` /
`S.reset()` / **`S.inject(text, type=…, display=…)`** / **`S.send(to, text)`**），
外加 **`S.state`**：本会话 + 本工具（或本插件）的 dict —— **工具里和事件里都可写**，返回时整份交回
（工具交回 `data.tools.<工具名>`，事件交回 `data.hooks.<插件名>`）。
`S.inject(text, type="…", display=True)` = **把一条外部事实塞给当前会话的模型**
（落盘为 `message/context`；Rust / Python 侧同名列 `Session::inject` / `Pie::inject` / `p.inject(..)`）：
投影成一条 `synthetic` user 消息（**不计轮次、不当标题**），
`source.session = context:<type>` 标明出处，`display=False` → 界面不画（请求里照样带着）。
`S.send(to, text)` = **替当前 agent 给同一棵树里的另一条会话递话**：`to` 可以是
`children/<名字>` / 树根（目录名或 `"lead"`）/ 路径；受理 ≠ 已生效（对方下一个 apply point 才看到）。
两条都是**排队档**（`effective: "next_step"`），并且 `aturn` **收尾时也会再 drain 一次** ——
所以"最后一批工具里注入"不会因为模型这一轮就答完而丢掉。

⚠ **没有**读"别的工具状态"的入口（曾有 `S.tool_state`，2026-11-29 删）。
每个方法返回**回执 dict**（`{"ok":true,"effective":"now"|"next_step"}`）。

⚠ Python 侧只实现白名单里那几个方法（拼错名字 → **本地 `AttributeError`**，比远程往返更早报错）。

**失败语义**（都已落地）：宿主/回调抛异常 → 打 stderr + **当通过**；等回话超时（默认 5s）→ 放行 + 告警；
进程在飞时被杀 / stdin 关掉（pie 退出）→ 那几帧的回话不保证（同样是放行）。**总之：拦不住就往过放，不会把回合卡死。**

## 4.6 插件里自建会话（subagent 模式）

插件**可以**在自己的 handler 里用绑定 API 起一个（或多个）`pie.Session` —— `examples/subagent.py`
就是这么干的。关键是分清**三套工具集**，它们互不干扰：

| 工具从哪来 | 谁收集 | 谁调用 | 有 `S` 吗 |
|---|---|---|---|
| 插件模块**级**的 `@op(tool=True)` | pyplugin 宿主（`_main` 扫 `vars(module)` 找 `OpDef`） | **pie 主进程**（走宿主帧） | ✅ 宿主注入 |
| 插件里 `pie.Registry.register(...)` 的 | 你自建的那个 `pie.Registry`（就在插件进程内） | **子会话**（绑定在进程内直调） | ❌ `register()` 会拒收声明了 `S` 的 |
| `pie.Registry.builtins(config)` | 核心 | 子会话 | ❌ |

**宿主不知道子会话存在**：它只看到「这个 handler 还没返回」。子会话的工具调用**不走宿主的
stdin/stdout**（那是绑定在进程内直接调 Rust 的 `Registry`），所以没有帧重入、id 串台、死锁那类问题。

```python
def _child_session(S, config):
    llm = pie.LlmClient(config)
    tools = pie.Registry.builtins(config)      # 内置五件（read/edit/writ/bash/repl）—— 不含插件工具，结构上不会递归

    @op(tool=True, description="只给子代理用")            # ⚠ 在**函数里**创建：模块级会被宿主同时收走
    def scratch(text: str) -> str: ...

    tools.register(scratch)                    # 普通工具就行（可以返回 dict / 交回 state）
    return pie.Session.new(config, llm, tools, id=f"{S.session_id}-sub", parent=S.session_id)
```

两个坑：

1. **模块级 vs 函数里**：模块级的 `OpDef` 会被宿主收集 → pie 主进程也能调它（与"只给子会话"矛盾）；
   在函数里创建的 `OpDef` 不在 `vars(module)` 里，宿主看不见。
2. **占 worker**：插件工具调用跑在宿主的线程池（`_MAX_WORKERS = 8`）里，一个 subagent 的**整体时长**
   （含它自己的多轮）一直占着一个 —— 8 个并发 subagent 就把池占满。

**错误边界是分开的**：子会话里的工具报错由绑定文本化回**子会话的模型**（`[工具错误] …`）；
父这边只看到 subagent 的最终文本。用量同理：子会话的 token 不进父的 `/stat`（父的上下文里只多一段
工具输出）。

## 5. 落地顺序（每步独立可验、可回退）

| 步 | 做什么 | 验证 |
|---|---|---|
| **S3** | `pyplugin` 迁到 `PyHost`（+ 首行清单；顺带 lifecycle / 优雅关闭）——**纯重构** | pyplugin 的真解释器测试全绿；宿主只剩一份传输 |
| **S4** | ✅ **回话通道已落地**：`on(kind, f：Fn(&Event) -> Result<(), String>)`；`tool_call` 上 `Err` → 那次调用不执行、落 `[策略拒绝] 理由`（历史仍合法）；多订阅者任一否决即否决、理由全收。未做：`SessionProxy`（等 M1 有真消费者）与 apply point | ✅ 单测 3 条 + 绑定端到端 1 条 |
| **M1** | ✅ **已落地**：清单报 `extensions.subscribe`（宿主从插件的 `session.on(…)` 自动收集）；事件帧 `{"event":…,"ctx":…}`（可否决的 kind 带 `id` 并等回话，其余只写一行）；回话 `{"id":N,"deny":"理由"|null}`；`~/.pie/plugins/*.py` 里的插件被真正加载 | ✅ Rust 集成测试（真宿主 + 真插件）+ 手工驱动宿主 4 帧全对 |
| **M2** | ✅ **已落地**：动作帧 `{"call":N,"session":…,"method":…,"args":{…}}` → `Registry` 按 `session_id` 路由到 `action::Actions`；立即档（`cancel`）当场办、排队档入队 + `aturn` 每步开头 `drain_actions()`；回执 `{"call_reply":N,"result":{…}}`；Python 侧 `_Proxy` 只暴露白名单方法 | ✅ 单测（`action.rs` 2 + `session` 3）+ **真宿主集成测试 2 条**（立即档 `S.cancel()` 落到取消信号；排队档 `S.set_model()` 入队 + `drain_actions()` 落地）+ 手工驱动宿主 5 个动作全对 |
| **M2 之后还欠** | 订阅过滤（**默认不含 token 增量**）、动作审计落盘、队列上限 + 丢弃计数 | — |

**S4 之前不写任何 Python 协议代码**——形状要先用内置消费者验证（`_allow_cmds` 改写成「内置订阅」是最省事的那个消费者）。

## 6. 不做（守边界）

- **dylib 插件**：为省一个进程引 `libloading` + `unsafe` + ABI 冻结，违背「零 C 依赖」取向。
  对外只有 Python 一条路；Rust 侧扩展 = in-tree（`impl Tool` / 内置订阅），不是插件机制。
- **同步拦截**（见 §3）。
- **通用对象图远程调用**：只暴露白名单方法，不做「把实例序列化过去」。
- **把 `repl` 搬成插件**：它的内核要独立进程 + 中断保状态语义 + 零依赖（只要求 `python3` + IPython，
  不要求装 `pie` 绑定），保持内置工具。
- **为改工具 description 去掉 `#[schemars(skip)]`**：那会把 `_max_lines` 这类私有旋钮交给模型。

## 7. 还没定的接口细节

1. **事件 → JSON 的映射放哪**：绑定的 `event_to_py` 是**手写**的（且比 serde 多一个 `arguments_raw`
   键）。宿主协议要成为第二个消费者 → 建议统一（给 `event.rs` 的类型加 serde 派生，绑定与宿主都吃它），
   否则两边一定会漂。
2. **`TurnEvent::ToolCall` / `OpResult` 加 `id`**（绑定 dict 是**加键**，兼容）。
3. **插件里 `session.on(kind, fn)` 与绑定的 `Session.on(cb)` 签名不同**（一个两参、一个一参）：
   建议接受（宿主里那个 `S` 是「插件视角的会话代理」，不是绑定里的 `Session`），但文档写清。
4. ✅ **已定**：插件与工具**同一个目录** `<root>/plugins/`（`~/.pie/plugins/`）——一个文件 = 一个插件，
   可以只写 `@op(tool=True)`、只写 `session.on(…)`、或两者都写。配置键 `[python] plugins`（旧名 `tools` 靠
   serde alias 照读）；`<root>/plugins/` 是**约定目录、存在即用**。

工具清单中的别名、命名空间和 `*` 只改变出口。`bash,git,read as doc` 仍将 Bash 的首词限制为 `git`。这一检查只约束命令首词，不能隔离任意 shell 脚本。Rust 的 `tools_from_spec` 和 `pie_cu::tool::from_spec` 返回 `Result`，非法选择和冲突需交给调用方处理。
