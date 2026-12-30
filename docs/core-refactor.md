# Pie 核心重构计划

> 进度基准为 `60b9cf5`。当前工作区编译未通过。下一步先修复 `Chat` 的异步生命周期，再迁移所有 `Pie::turn` 调用方。下文的「已落地」只表示代码已合入，整轮验收见文末。

## 目标与边界

一个 `Pie` 独占一个 `Session`。CLI、TUI、Server、Dive 和 Python 共用同一条单轮执行路径。桌面端继续通过 Server 通信。SDK 的 `Chat` 负责多轮编排，交互式前端可以直接调用 `Pie::turn`。

| 对象 | 职责 | 代码入口 |
| --- | --- | --- |
| `Pie` | 持有配置、模型客户端、工具表、会话和状态，执行模型请求、工具调用和会话变更 | [pie.rs](../crates/core/src/pie.rs) |
| `Turn` | 调度一轮内的步骤，处理引导、恢复、取消、预算和事件顺序 | [turn.rs](../crates/core/src/turn.rs) |
| `Chat` | 独占借用 `Pie`，用 `chat`、`then` 和 `max_turns` 编排多轮 | [sdk.rs](../crates/core/src/sdk.rs) |
| `Session` | 持有日志头、条目、文件锁、用量和当前上下文，负责增量写入、保存和恢复 | [session.rs](../crates/core/src/session.rs)、[entry.rs](../crates/core/src/entry.rs) |
| `Context` | 保存模型可见的消息、系统提示词、压缩记录、历史窗口和用量水位 | [context.rs](../crates/core/src/context.rs) |
| `State` | 每个 Pie 初始化一份。按键保存可持久化的 JSON，按类型保存仅在进程内有效的对象 | [state.rs](../crates/core/src/state.rs) |
| `Ctx` | 给工具和扩展提供会话与配置快照、共享状态和 `submit(Op)` 入口 | [ctx.rs](../crates/core/src/ctx.rs)、[op.rs](../crates/core/src/op.rs) |

本轮保留 `Ctx.session: SessionView`。回调只需要 ID、路径、工作目录、标题和轮次，不应延长文件锁和临时会话目录的生命周期。保留现有 `Config`、`Storage`、系统提示词和 [V4 会话日志](session-state.md) 的语义。

## 进度

| 范围 | 已落地 | 仍需处理或验证 |
| --- | --- | --- |
| 执行环境 | `Agent` 合并到 `Pie`，移除 SDK 的 `Inner`、`Slot`、`Leased` 和共享会话的 `Pie::clone` | 确认运行期间仍可取消、提交后续输入、订阅事件，父取消传给子，子取消不影响父和兄弟 |
| 创建与派生 | `new(config)`、`open(dir, attach)`、`fork`、`ephemeral` 已接入，移除 `from_config`、`ForkPlan`、`build_child` 和 `child_inner` | 核对显式配置与工作区发现的优先级、`attach` 的行为、临时会话晋升和子目录冲突 |
| 模型与工具 | `model`、`reasoning_effort` 原地修改，`reasoning_efforts` 查询档位，当前值从配置读取 | 检查模型列表缓存和切换后的能力刷新，确保工具切换影响下一步。保留调用方显式传入的请求选项 |
| 日志与用量 | 删除独立 `Journal`、`UsageTracker`。Session 直接持有 `header`、`entries`、`usage`、`calls` | 核对日志、CLI、RPC、Python 的字段。会话记录最近一次上报和累计成功调用数，跨派生会话的调用统计单独计算 |
| 上下文 | `Arc<Context>` 写时复制。删除 `CompactionState`，字段并入 Context | 回放工具、轮次、会话三级压缩，检查旧快照不变、完整历史可读、压缩后旧水位失效 |
| 工具与扩展 | `SessionState` 和 `States` 合并为 `State`，统一 `get/set/remove` 和 `get_or_init`。UI 与待执行 Op 已移出 | 验证同名工具与扩展互不覆盖，删除最后一个键后恢复不会复活旧值，REPL 和读缓存不写入日志 |
| 单轮执行 | 删除 `turn::Host`，引入快照、步骤回调和 `TurnOutput` | **编译阻塞**。完善异步边界、取消和错误收尾，迁移返回值 |
| 多轮与接入端 | `Chat` 借用 `&mut Pie`。各宿主已开始迁移到 Pie | 修复 Python 异步回调重入，核对订阅和设置方法的行为，跑全量测试并更新使用文档 |

## 一轮如何执行

当前公开入口和目标返回值如下。内部步骤回调的签名仍可调整。

```rust
pub async fn turn(
    &mut self,
    input: impl Into<TurnInput>,
    max_steps: Option<usize>,
    parallel_tools: Option<bool>,
    options: RequestOptions<'_>,
) -> Result<TurnOutput, LlmError>

pub struct TurnOutput {
    pub context: Arc<Context>,
    pub answer: String,
    pub usage: Usage,
    pub calls: i64,
    pub steps: usize,
    pub status: TurnStatus,
}
```

1. `Pie` 解析请求选项，将当前上下文快照和 `TurnInput` 交给 `Turn::run`。输入包括用户消息、排队消息、结构化消息和重试。重试沿用已有提问。
2. `Turn` 调度 `Input / Steer / Model / Recovery`。Pie 的步骤回调应用变更，返回下一份快照。单个会话仍按顺序写入，外部可继续读取旧快照。
3. 请求前处理待执行的 Op、收件箱和压缩。扩展可通过 `step/started` 临时追加或替换请求消息。Dive 替换本步输入时，旧截图不能随历史再次发给模型。
4. 模型回复和工具结果逐步写入 Session。工具可并行执行，结果按原调用顺序提交。整批结束后才接收 `steer`，`queue` 留给下一轮。恢复未完成的工具批次占用循环预算，不增加模型请求步数。
5. 成功、失败、取消和达到步数上限都要收尾。已开始的步骤先发 `step/completed`，会话写入完成后再发 `turn/completed`。返回的快照应与此时 Session 的上下文一致。

## 接下来的工作顺序

### 1. 恢复编译

- [ ] 修复 [Chat::into_future](../crates/core/src/sdk.rs) 在 `Box::pin(self.run())` 处的 `higher-ranked lifetime error`。检查 `Turn::run` 的 `AsyncFnMut`、`Step<'_>` 和 `Request` 的借用范围，保留宿主所需的 `Send` 能力。
- [ ] 逐个检查 [CLI](../src/main.rs)、[TUI](../crates/tui/src/app.rs)、[Server](../crates/server/src/manager.rs)、[Dive](../crates/dive/src/main.rs)、[Python](../bindings/python/src/session.rs) 和 [核心测试](../crates/core/src/pie_tests.rs) 的调用。需要文本的地方读取 `output.answer`，判断取消用 `output.status`。当前测试仍对整个 `TurnOutput` 调用 `is_empty()`。
- [ ] 核对 `ChatOutcome.steps` 和 `TurnOutput.steps` 的含义，单独测试取消、恢复和重试下的步骤数与成功调用数。移除仅在测试中使用的生产代码导入。

### 2. 校正提交和恢复顺序

- [ ] 当前 `Turn::run` 先发完成事件，`Pie::turn` 随后才补取消消息、处理剩余 Op、写状态并替换返回快照。统一收尾顺序，用监听者立即读取会话的测试覆盖这个时间差。
- [ ] 通过故障测试确认持久会话在工具批次间中断后可以恢复。避免重复执行已完成的工具，保证每个工具结果能对应原调用 ID。
- [ ] 验证运行中切换模型、切换思考档位、注入、清空和压缩在安全边界生效。验证父会话写入冲突时不会创建空的子目录。

### 3. 完成 Python 与 SDK 迁移

上一次 Python 回归发生在最后一轮 Turn 改动之前，结果为 109 通过、3 失败、2 跳过。重建绑定后优先复现 [这三个用例](../bindings/python/tests/test_bindings.py)。

| 用例 | 需要解决的问题 |
| --- | --- |
| `test_system_notes` | 工具切换已改为原地修改。明确 Python 链式调用是否保留派生语义，核对原对象的系统提示词 |
| `test_pie_subscription_close_unsubscribes` | 确定尚未绑定持久会话时能否订阅，并验证关闭订阅后不再触发回调 |
| `test_chat_then_accepts_an_async_callback` | `then` 中调用 `p.llm()` 被外层写锁挡住。允许独立模型请求，继续禁止同一会话并发写入 |

保留 `then` 的循环语义和 `max_turns` 上限。本轮不增加 `repeat`。是否删除 `on_turn` 需先核对事件能否提供等价的轮次增量和阶段索引。保留 Context 中用于回放、压缩和缓存的内部字段，后续有等价方案再精简。

### 4. 验收与文档

在仓库根目录执行。Python 部分使用项目虚拟环境，确保测试加载本次重建的绑定。

```sh
cargo fmt --all -- --check
cargo check --workspace --all-targets
cargo check --workspace --all-targets --features wasm
cargo test --workspace
(
    cd bindings/python
    . .venv/bin/activate
    maturin develop && python -m pytest -q
)
```

- [ ] 验证 CLI、TUI、Server 和 Dive 的正常回复、工具调用、中途取消与恢复。确认桌面端仍可通过 RPC 使用后续消息和用量显示。
- [ ] 对照 [事件](events.md)、[日志](session-state.md)、[SDK](sdk.md)、[Python 绑定](python-bindings.md) 和 [内部结构](internals.md) 更新示例与迁移说明，删除已失效的 `Agent`、共享会话克隆和旧返回值说明。
- [ ] 记录最终提交、测试结果、跳过项和未覆盖的平台。此前单独通过的核心测试不能替代合并后的整轮回归。
