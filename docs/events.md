# Pie 事件、Hook 与 Server

[事件定义](../crates/core/src/event.rs) · [Session](../crates/core/src/session.rs) · [RPC 使用手册](rpc.md) · [桌面与浏览器](gui.md)

## 1. 谁控制会话，谁观察会话

```text
CLI / TUI ──── 进程内调用 ──────────────────────┐
Rust / Python SDK ───────────────────────────────┼─► Session
桌面宿主 ── stdio JSONL ──► pie server ──────┘       │
浏览器 ──── WebSocket（web）───┘                         ├─ Event  只读观察
                                                       ├─ Hook   执行前后干预
                                                       ├─ Action 显式改变状态
                                                       └─ UI     显示与问答
```

图中各入口复用同一份 Rust 实现。TUI 和独立启动的 Server 各自拥有打开的会话，
同一目录沿用 [`Session::announce_running`](../crates/core/src/session.rs) 的 `.running` 独占锁。
桌面宿主可启动 `pie server` 子进程，桌面连接只读写标准流。共享正在运行的 TUI 会话需要另外设计连接方式。

| 能力 | 谁使用 | 约束 |
| --- | --- | --- |
| Event | TUI、SDK、扩展、Server | 已经发生的事实，只读。观察者出错不能改变执行结果 |
| Hook | 进程内扩展、SDK | 在指定位置同步执行。只有声明过的字段可改，只有允许否决的 Hook 收集否决理由 |
| Action | 扩展或控制会话的调用者 | 明确发出修改意图，区分立即执行、排队和最终结果 |
| UI | 当前交互前端 | 通知、面板、用户问答。回答只交给发起该问题的调用方 |

RPC 客户端可以观察工具、提交用户操作、回答分配给它的问题。注册工具、改写调用、否决执行属于扩展能力。
诊断继续走 [`tracing`](../crates/core/src/notice.rs)。对用户有用的通知按会话送到前端，调试日志留在服务端。

## 2. 命名和订阅

- 查询用资源名，如 `session/state`、`session/history`。操作用动词，如 `turn/start`、`turn/cancel`。
- 事件用过去分词，如 `turn/started`、`tool/completed`。流式增量统一用 `delta`。
- Hook 用 `before`、`after`，例如 `tool/before`。Hook 名不出现在 RPC 的事件订阅列表里。
- 每段全小写，优先两段。JSON 字段用 `session_id`、`message_id`、`elapsed_ms`。
- 按域直接订阅，省去统一的 `item/` 层。域名不要求与 Rust 枚举或文件一一对应。

Rust 订阅凭据在 drop 时退订。

```rust,ignore
let _text = session.observe("message/delta", |event| println!("{}", event.data["delta"]))?;
let _tools = session.observe("tool/*", |event| { /* 该域全部事件 */ })?;
let _all = session.observe("*", |event| { /* 全部只读事件 */ })?;
let _policy = session.hook("tool/before", |call| { /* 检查或改写 */ Ok(()) })?;
```

精确匹配、单域通配、全部匹配三种就够。注册时校验名字，避免拼错后一直收不到事件。
每个 Session 保持自己的同步总线。回调中只做短操作，不等待网络、不重新获取当前 Session 的锁。
Server 自己排队、合并和写出，核心层不增加后台派发线程。

## 3. 事件词表

以下 39 个路径由 `Topic::ALL` 统一定义，初始化响应使用这份列表。Rust 回调拿到 `&Fact`，
通过 `topic` 判断事件，通过 `data` 读字段。序列化的字典把路径放入 `type`。RPC 把路径放入 `method`。

| 事件域 | 事件 | 触发条件和用途 |
| --- | --- | --- |
| 会话 | `session/opened`、`session/closed` | 注册、订阅和租约就绪后报告打开，附 `mode = new / resume / fork`。关闭前完成收尾，避免和旧 `close` 重复 |
| 会话列表 | `session/pinned`、`session/unpinned`、`session/deleted` | Server 修改置顶或删除会话后发出。未打开会话的通知见 [RPC](rpc.md#通知与反向请求) |
| 会话属性 | `session/renamed`、`session/forked`、`session/saved` | 含首次自动命名。派生通知发给父会话，子会话收到 opened。显式保存成功才发 saved |
| 回合 | `turn/started`、`turn/completed` | 一次用户提交、重试或 SDK 回合。终态带状态、步数、耗时和错误信息 |
| 步骤 | `step/started`、`step/completed` | 一次逻辑模型决策及它产生的工具批次。网络重试沿用同一步 |
| 消息 | `message/started`、`message/delta`、`message/completed` | 生成中的消息按 ID 增长，完整消息覆盖临时内容。用户、注入、非流式消息允许直接完成 |
| 思考 | `reasoning/started`、`reasoning/delta`、`reasoning/completed` | 关联正在生成的消息和请求尝试，结束时报告耗时。仅向允许接收该内容的订阅者发送正文 |
| 工具 | `tool/requested`、`tool/started`、`tool/delta`、`tool/completed` | 分开记录原始请求、实际执行、输出和最终结局，详见 §5 |
| 配置 | `model/changed`、`thinking/changed`、`cwd/changed` | 生效值变化时发，带 `previous`、`current`。思考档位按归一化后的值比较 |
| 上下文 | `context/compacted`、`context/cleared` | 压缩报告级别、触发原因、折叠条数和可用的水位。归档成功后才报告清空 |
| 历史 | `history/changed` | 已发布的历史发生删除、替换等变化，附版本或原因，客户端重新取历史 |
| 用量 | `usage/updated` | 模型成功上报后更新，区分本次请求用量、会话调用次数和累计用量 |
| 请求重试 | `retry/scheduled`、`retry/started`、`retry/completed` | 分别表示安排退避、发起下一次尝试和结束重试。取消时也结束进度 |
| 子任务 | `task/queued`、`task/started`、`task/changed`、`task/completed` | 排队、进程启动、活动状态变化、任务终结。常驻任务进入 idle 只发 changed |
| 递话 | `inbox/received`、`inbox/consumed` | 接收方发现来信，以及取走处理。写方投递成功只由请求回执说明 |

### 3.1 旧接口

原有 `Session::on`、`Pie::on`、Python `on`、WIT 的旧名和 13 个事件的 JSON 形状保持不变。
旧 `on("*")` 不接收新事件。新订阅可取具体路径、`tool/*` 或 `*`。拼错名字会报错。
Python `session.observe` 收到独立 dict，`session.hook` 回调可就地修改 dict，返回字符串表示拒绝。
Rust 和 Python 的新订阅都需要持有凭据。

| 现有名字 | 新观察接口 | 新接口提供的语义 |
| --- | --- | --- |
| `turn_start`、`turn_done` | `turn/started`、`turn/completed` | 执行 ID 和结构化状态 |
| `content_delta`、`reasoning_delta` | `message/delta`、`reasoning/delta` | 消息 ID、尝试编号和流结束 |
| `message`、`answer` | `message/completed` | 以完整消息为准，旧非流式 answer 不再追加一遍 |
| `tool_call` | `tool/requested` + `tool/before` Hook + 条件性的 `tool/started` | 老回调仍可修改或否决，新观察者明确看到各阶段 |
| `tool_result` | `tool/completed` | 区分拒绝、失败、取消和超时，筛选宿主字段 |
| `compacted`、`cleared` | `context/compacted`、`context/cleared` | 携带已有压缩统计 |
| `model_changed`、`cwd_changed`、`close` | `model/changed`、`cwd/changed`、`session/closed` | 关闭事件只发布一次 |

## 4. 一轮里有哪些边界

一次用户提问可能触发多次模型决策。下面是简化的成功路径，省略用量和配置通知。

```text
turn/started
  message/completed         user
  step/started              step=1
    message/started         m1
    reasoning/started       m1
    reasoning/delta         m1
    reasoning/completed     m1
    message/completed       m1，assistant 提出调用 c1
    tool/requested          c1，原始请求
      [tool/before]         扩展同步检查
    tool/started            c1，实际执行
    tool/delta              c1
    tool/completed          c1
    message/completed       role=tool，关联 c1
  step/completed
  step/started              step=2
    message/started         m2
    message/delta           m2
    message/completed       m2，最终答复
  step/completed
turn/completed              status=completed
```

- 重置取消信号后执行 `turn/before`。拒绝时没有 started，也不写用户消息。
  Server 在观察到 `turn/started` 时先发请求回执。通过 `turn_id` 取消，避免取消另一个回合。
- 成功、失败、取消和达到步数上限分别为 `completed`、`failed`、`cancelled`、`max_steps_reached`。
  回合报告实际模型步骤数、耗时和错误。SDK 的答复字符串沿用原行为。
- 流式答案用同一个 `message_id`。正式消息可带 `entry_id`。失败或取消的临时消息以 `message: null` 关闭。
  重试用新的 ID 和递增的 `attempt`。手动重试另开回合，无需再写同一条用户消息。
- `usage/updated` 的 `usage` 对应该次请求，`calls` 为请求次数，`reported_total_tokens` 只对日志中有上报的值求和。
  未知用量用 null。历史修复或附件降级时发 `history/changed`。

## 5. 工具和 Hook

| Hook | 允许的操作 | 使用范围 |
| --- | --- | --- |
| `tool/before` | 改写工具名、参数或否决。ID、来源、父调用关系只读 | 与旧回调共享顺序，兼容 `tool_call` |
| `turn/before` | 在写入历史前处理新的用户输入或拒绝受理。拒绝时返回请求错误，不发 started | 重试、递话、SDK 注入各有原始语义，避免二次处理 |
| `tool/after` | 工具返回后、结果发布和写入上下文前处理正文 | 保护执行状态、宿主 state、附件和落盘记账 |

旧 `tool_call` 和 `tool/before` 按注册顺序执行，所有否决理由一起收集。
`tool/requested` 提供原始参数字符串，`tool/started` 报告改写、补默认值并去掉私有键后的参数对象。
执行后 `tool/after` 只允许改正文，已经推送的增量不能撤回。

| 路径 | 事件 |
| --- | --- |
| 正常或执行中失败 | requested → before → started → 零到多次 delta → after → completed |
| 策略拒绝、JSON 无效、未知工具、排队时取消 | requested → completed，中间可能已运行 before |
| 运行中取消或超时 | started 后停止输出，发布一次 completed |

工具结局为 `success`、`failed`、`cancelled`、`timeout`、`denied`。并行调用按实际完成顺序报告，
按模型原顺序写入历史。模型 ID 只在同批内唯一，按会话、回合、步骤和 `call_id` 关联。

- `model`、`recovery` 分别为模型新请求和补做历史悬挂调用，均走模型 Hook。
- `extension` 给嵌套调用独立 ID，并带 `parent_call_id`。`sdk` 对应工具句柄，`manual` 对应 TUI 的 `!cmd`。
  这些显式调用不重入模型策略。交还终端的 `!!cmd` 仍由终端控制。
- WASM 的 `subscribe` 可混合旧名、新路径、域通配和三个 Hook。仍使用 WIT v1 的
  `current-event` 读写。为避免嵌套死锁，忙碌的实例跳过重入的新回调。扩展按键留在 TUI。

## 6. Action、任务和交互

进程内动作沿用 `Actions::submit` 的立即执行和下一步执行规则。RPC 修改忙碌会话会收到 busy。
任务排队、进程启动、常驻任务进入或离开 idle、任务终结分别在任务池和 watcher 发布。
`task/cancel` 打断当前回合，`task/exit` 结束进程。已经存在的任务从 `task/list` 恢复。
内存信箱入队发 received，取走发 consumed。跨进程来信在接收端读到完整记录时连续发布两者。

`ui::Port` 由 Session 显式传给 LLM、工具线程和 WASM。调用方可以用 `install_ui` 安装会话出口。
未安装时兼容 CLI/TUI 的全局出口。问题的 Sender 留在 Rust 内部，只有接收问题的连接可以回答，
关闭、取消或断线时释放回执。详细规则见 [RPC](rpc.md)。

## 7. Server 的边界

打开前获取租约。每个会话有独立的 Session 锁、取消句柄和可读取的事件投影。
回合在阻塞工作线程内驱动异步模型请求，允许同步 guest 等待 UI。读取回执、快照和取消都不等待 Session 锁。
终态通知要等投影刷新和 Session 锁释放后才发送，这样前端能立即发起下一轮。
所有传输共用有界队列和增量合并逻辑。快照响应在投影锁内入队，合并不能跨越快照。

## 8. 文件布局与实施顺序

| 文件 | 职责 |
| --- | --- |
| [event.rs](../crates/core/src/event.rs)、[session.rs](../crates/core/src/session.rs) | 订阅、Hook、生命周期与兼容层 |
| [ui.rs](../crates/core/src/ui.rs)、[state.rs](../crates/core/src/state.rs)、[wasm.rs](../crates/core/src/wasm.rs) | 会话出口、状态与扩展 |
| [tools/exec/](../crates/core/src/tools/exec/) | IPython 工具、长活宿主和驱动 |
| [server/src/lib.rs](../crates/server/src/lib.rs)、[web.rs](../crates/server/src/web.rs) | stdio、输出队列、可选本机 WebSocket |
| [dispatch.rs](../crates/server/src/dispatch.rs)、[manager.rs](../crates/server/src/manager.rs)、[events.rs](../crates/server/src/events.rs) | 方法与回执、会话所有权、事件投影 |
| [crates/app/](../crates/app/)、[web/](../web/) | Tauri 宿主与共用界面 |

回归测试见 [CLI 端到端测试](../tests/cli_server.rs)、[Python 绑定](../bindings/python/tests/test_bindings.py)
和各模块单元测试。原先的实施阶段与风险分析保留在下方，实际接口以上文为准。

<details>
<summary>原设计稿与实施分析</summary>

## 原稿 4. 一轮里有哪些边界

一次用户提问可能触发多次模型决策。下面是简化的成功路径，省略用量和配置通知。

```text
turn/started
  message/completed         user
  step/started              step=1
    message/started         m1
    reasoning/started       m1
    reasoning/delta         m1
    reasoning/completed     m1
    message/completed       m1，assistant 提出调用 c1
    tool/requested          c1，原始请求
      [tool/before]         扩展同步检查
    tool/started            c1，实际执行
    tool/delta              c1
    tool/completed          c1
    message/completed       role=tool，关联 c1
  step/completed
  step/started              step=2
    message/started         m2
    message/delta           m2
    message/completed       m2，最终答复
  step/completed
turn/completed              status=completed
```

- **回合。** `turn/start` 的响应只表示受理。为每次执行分配新 `turn_id`，包括手动重试。
  [`run_turn`](../crates/core/src/session.rs#L1568) 会重置取消信号、查询模型能力，之后才发旧 `TurnStart`。
  受理后立即取消不能被重置吞掉。建议先登记执行 ID 和待取消状态，在启动处检查，拒绝过期 ID。
  每个已开始的回合恰有一个 `turn/completed`，状态为 `completed`、`cancelled`、`failed` 或 `max_steps_reached`。
  在核心分支保留真实结局，旧 SDK 在返回时转换成原有字符串。别从答复是否等于 `CANCEL_TEXT` 推断取消。
- **步骤。** [回合循环](../crates/core/src/session.rs#L1664) 还会补跑旧历史中悬空的工具。
  用 `origin = recovery` 标记这批调用，单独记录恢复工作，不增加模型调用统计。
  自动网络重试递增 `attempt`。用户主动 `turn/retry` 开新回合并复用原问题。
- **消息。** 生成前分配 `message_id`，完成时与 [`push_view`](../crates/core/src/session.rs#L1401) 收到的可选 entry ID 关联。
  同一条消息的增量和成品用同一个 ID。失败、断流、取消也要关闭已开始的临时消息，带终态，避免留下正在生成的气泡。
  历史里的错误回执和取消回执按其用途展示。收到回合终态时不再插入答复。
- **思考与重试。** [流式请求](../crates/core/src/llm.rs#L1382) 允许只收到思考内容后重试。
  失败尝试的思考块要结束或撤销，下一次尝试不能把新内容续在旧块后面。
- **历史与用量。** [`sanitize_history`](../crates/core/src/session.rs#L1352) 会修补消息、移除上轮失败回执，附件降级也会改旧消息。
  仅靠追加事件无法恢复完整视图。用 `history/changed` 通知刷新，结合 [`history_arc`](../crates/core/src/session.rs#L3068) 取回历史。
  [`UsageTracker::record`](../crates/core/src/llm.rs#L551) 覆盖最近一次 Token 数并累加调用次数。累计 Token 需要另算，未知水位用 `null`。

## 5. 工具和 Hook

### 5.1 哪些动作允许扩展干预

| Hook | 允许的操作 | 建议顺序 |
| --- | --- | --- |
| `tool/before` | 改写工具名、参数或否决。ID、来源、父调用关系只读 | 优先兼容现有 `tool_call` |
| `turn/before` | 在写入历史前处理新的用户输入或拒绝受理。拒绝时返回请求错误，不发 started | 后续按需。重试、递话、SDK 注入各有原始语义，避免二次处理 |
| `tool/after` | 工具返回后、结果发布和写入上下文前处理正文 | 后续按需。保护执行状态、宿主 state、附件和落盘记账 |

暂缓模型请求、模型原始输出、历史改写和压缩策略 Hook。现有 WASM `on-key` 留在前端输入路径，
保留 Esc 等停止键的护栏。纯观察需求优先用 Event，需要改变后续状态时使用 Action。

当前 [`EventBus::dispatch`](../crates/core/src/event.rs#L625) 按注册顺序把同一份可变事件交给订阅者。
观察者提前注册就可能看到尚未改写的参数。新接口应在明确的阶段发布只读数据。
执行前的旧回调与新 Hook 共享有序改写链，每个注册只执行一次。保留收集所有否决理由和 panic 回滚的语义。
最终工具名、参数经校验和默认值补齐后，再发布实际执行信息。

| 路径 | 预期事件顺序 |
| --- | --- |
| 正常或执行中失败 | requested → before → started → 零到多次 delta → 可选 after → completed |
| 被否决、参数非法、排队时取消 | requested → before 或取消检查 → completed，跳过 started |
| 已运行后取消或超时 | started 之后停止输出，最终发一次 completed |

每条 requested 对应一条 completed。建议结局为 `success`、`failed`、`cancelled`、`timeout`、`denied`。
保持旧绑定的状态表示，新增拒绝原因可在新接口单独表达。工具被拒也要为模型补一条配对结果。
并发时按实际完成顺序发工具终态，按原调用顺序写入历史。用 `call_id` 关联两者，前端只画一张工具卡片。

### 5.2 已发现的覆盖缺口

| 位置 | 当前行为 | 设计约束 |
| --- | --- | --- |
| [`Session::tool_call`](../crates/core/src/session.rs#L2317) | 整批先 `bus.ask`，再串行或并发执行 | requested 可整批发布。started 应紧贴实际分发，串行等待中的调用不能显示为运行中 |
| [非法 JSON 分支](../crates/core/src/session.rs#L2391) | 构造 `ToolOutput::text`，其[默认状态](../crates/core/src/tools/core/contract.rs#L243)为成功 | 待修正为失败并保留错误信息，增加回归测试 |
| [`ToolInvoker::call`](../crates/core/src/tools/core/contract.rs#L607) | WASM 嵌套调用直接进 Registry，继承父调用的输出键 | 给子调用独立 ID 和 `parent_call_id`。明确重入规则后再开放嵌套 Hook |
| [`ToolHandle::call`](../crates/core/src/tools/core/contract.rs#L949) 与 [手动 shell](../crates/tui/src/app.rs#L2114) | SDK 句柄、TUI 手动命令各有执行入口 | 分别标识 `sdk`、`manual`。现有模型 Hook 不覆盖这些路径，手动命令保持原有历史语义 |
| [`run_tool_batch`](../crates/core/src/session.rs#L1929) | 旧 result 发出后才提取附件和宿主状态 | 对外筛选可展示字段，保留实际执行参数和结果，收起内部状态。已发送的 delta 无法靠 after 撤回 |

来源建议为 `model`、`recovery`、`extension`、`manual`、`sdk`。
[模型返回值检查](../crates/core/src/llm.rs#L595) 只保证同一批 ID 不重复。跨批次要结合会话、回合和步骤定位，
或独立生成执行 ID 并保留原始调用 ID。嵌套调度时避免再次同步进入仍持锁的同一 WASM 实例。

## 6. Action、任务和交互

### 6.1 受理与生效

[`Actions::submit`](../crates/core/src/action.rs#L87) 已区分 `now` 和 `next_step`。
[`drain_actions`](../crates/core/src/session.rs#L4018) 在工具回填后的安全位置修改会话，部分错误只发告警。
新 RPC 首版可让需要独占会话的设置操作在忙时返回 `busy`。若向客户端承诺排队，必须给 `action_id`，
并在生效、失败或取消时回报最终结果，包括回合提前结束时仍在队列里的动作。可选的 `action/completed` 待有排队需求再加。

- [模型切换](../crates/core/src/session.rs#L521) 已通知，思考档位目前只写变更记录。
  [自动命名](../crates/core/src/session.rs#L1181) 只记 title entry。新事件都应从真正生效的位置发，覆盖命令和扩展两条路径。
- [自动落盘](../crates/core/src/session.rs#L2892) 失败会告警。消息已在内存生成与显式保存成功是两件事，
  保存失败要让调用者看到，不能误发 `session/saved`。

### 6.2 子任务和递话

[`Tasks`](../crates/core/src/tools/task/pool.rs) 的排队项只在内存里，进程启动和退出由 [spawn/watcher](../crates/core/src/tools/task/spawn.rs#L327) 掌握。
[取消运行中的任务](../crates/core/src/tools/task/ops.rs#L649) 只打断当前回合，常驻进程可以继续收信。
排队中取消则直接出队并结束。按现有命令名区分 `task/cancel` 和 `task/exit`。
任务可能跨过父回合甚至父进程存活，不能用父回合的 completed 推断子任务结束。

父进程先用任务池和账本扫描同步状态。子进程的逐字输出需要额外通道。
[内存 Inbox](../crates/core/src/inbox.rs#L434) 可以在入队时知道 received，
[跨进程收件箱](../crates/core/src/session.rs#L3878) 要到接收方读取完整记录才能确认。
如果发现和消费发生在同一处，可以连续发两条。consumed 只保证取走，模型是否已回复另看回合结果。

### 6.3 UI 和用户回执

- 单向通知为 `ui/notice`、`ui/status`、`ui/progress`。扩展面板为
  `tab/opened`、`tab/updated`、`tab/focused`、`tab/closed`。
- `ui/select`、`ui/confirm`、`ui/input` 是 **Server 发起的请求**。用 JSON-RPC 的请求 ID 关联回答，
  仅发给有交互权的连接。多个问题排队，每个请求最多接收一次回答。秘密输入不进入事件广播、日志或快照。
- 回合取消、问题过期或关闭会话时清除待答项，对仍连接的前端发 `ui/dismissed`，附原请求 ID。
  断线时释放该连接的所有回执，拒绝迟到或来自其他连接的回答。
- [`ui::ask`](../crates/core/src/ui.rs#L277) 的 `Sender<Answer>` 留在 Rust，Server 适配层保管待答映射。
  继续保留无 UI 立即失败、前端丢弃问题时的 `FrontendGone`、100 ms 分片查取消和 WASM 等待期间的计时保护。
  不支持弹窗的客户端必须立即释放回执，参见[现有测试](../crates/core/src/ui.rs#L526)。
- [WASM 的 on-event](../crates/core/src/wasm.rs#L902) 会同步调用 guest。可能等待用户的路径必须隔离阻塞，
  RPC 读循环、取消和答复不能等待 `Session` 锁或排在正在执行的回合后面。
- 多会话前，把 [`ui::install`](../crates/core/src/ui.rs#L237) 的全局单槽补成显式的会话级出口。
  通过工具 Ctx、LLM 请求和 WASM 实例传递，覆盖后台输出线程。不能靠当前选中的窗口猜会话。
  CLI、TUI 保留兼容入口。工具流和重试迁到结构化事件后，同一前端只消费一份。

## 7. Server 的边界

Server 对每个打开的会话持有 Session、租约、订阅凭据、取消句柄和可独立读取的状态。
不同项目可能有同名会话，注册表要能区分它们。以下是拟议的 stdio 交互，每行一条 JSON，顺序为客户端请求、受理响应、服务端通知。

```jsonl
{"jsonrpc":"2.0","id":1,"method":"turn/start","params":{"session_id":"s1","input":"你好"}}
{"jsonrpc":"2.0","id":1,"result":{"turn_id":"t1"}}
{"jsonrpc":"2.0","method":"turn/started","params":{"session_id":"s1","turn_id":"t1","seq":1,"mode":"prompt"}}
```

- 事件名放在 `method`。公共字段有 `session_id`、可选的 `turn_id` 和 `seq`。
  请求 ID 只关联一次请求和响应。回合外的改名、子任务变化等可以没有 `turn_id`。
- **快照。** `session/state` 提供配置摘要、活动回合、未完成消息、工具状态和允许当前连接查看的待答问题。
  `session/history` 提供可见历史。两者都应能在回合占用 Session 时读取。避免把完整配置、隐藏注入和宿主内部字段直接序列化。
- **顺序。** 建议每个会话按发布顺序编号，快照记录同一位置。先注册订阅并暂存后续更新，
  返回位置 N 的快照后只应用 N 之后的更新。过滤和合并可能产生序号间隔，不能仅靠跳号判断漏发。
  合并不能跨快照边界。首版重连取快照，暂不承诺按序号回放。
- **积压。** 每个连接使用有界队列。只合并同会话、同回合、同消息或调用、同尝试的连续增量，
  先试 30–50 ms，遇到完成事件立即刷新。工具实时预览可限长。关键通知无法入队时标记失效并要求重同步，
  必要时断开慢连接并释放回执。stdout 只承载协议，日志写 stderr。

## 8. 文件布局与实施顺序

```text
src/
  event.rs       现有单文件，事件定义、只读观察、订阅和兼容映射
  action.rs      现有单文件，立即和排队动作
  ui.rs          现有单文件，会话出口、问题与回答
  session.rs     现有单文件，在实际状态变化处发事件
  server/        新增的服务端代码都放这里
    mod.rs       入口和运行循环
    protocol.rs  请求、响应、通知的线上类型
    dispatch.rs  方法分派、请求和回执
    manager.rs   会话、租约、活动回合和快照
    events.rs    事件投影、合并与写出
    stdio.rs     JSONL 读写
```

文件按实际代码量增设。Hook 可以先写在 `event.rs`，确有必要再加单文件 `hook.rs`。
先在 Server 内管理会话，等 TUI 和 Server 出现可复用逻辑再考虑单文件 `controller.rs`。
保留已有模块路径和 TUI 的直接调用方式，不把现有单文件改造成目录。

| 阶段 | 工作与验收 |
| --- | --- |
| M0 | 固定旧 Rust、Python、WASM 的事件顺序、参数改写和退订测试，记录旧 JSON 样本 |
| M1 | 只读观察与 Hook 分开。交换注册顺序，实际执行参数保持一致。拒绝时不发 started |
| M2 | 补回合、步骤、消息、思考、工具边界。测试流式与非流式去重、自动重试、非法参数、并行同名工具、取消和超时 |
| M3 | UI 按会话隔离。测试同名输出键、无界面、弹窗排队、取消和断线。补配置、用量、重试通知 |
| M4 | `pie server` 单会话 stdio。验证第一条请求不会被 CLI 读走、stdout 纯 JSONL、执行中能取消和回答、关闭时保存并释放租约 |
| M5 | 多会话与快照恢复。验证同名会话隔离、慢客户端、历史失效、常驻任务与跨进程递话 |
| M6–M7 | 先接桌面 GUI，再评估 WebSocket 的连接认证、访问范围与部署方式 |

实现前仍需确定嵌套调用的 Hook 重入策略、旧订阅迁移周期，以及多客户端场景中谁负责回答问题。

</details>
