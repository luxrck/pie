# Pie 核心重构

本轮从 `60b9cf5` 的编译阻塞处继续，已完成单轮执行、持久化和各调用端的迁移。

## 目标与边界

一个 `Pie` 独占一个 `Session`。CLI、TUI、Server、Dive 和 Python 共用同一条单轮执行路径。桌面端继续通过 Server 通信。SDK 的 `Chat` 负责多轮编排，交互式前端可以直接调用 `Pie::turn`。

| 对象 | 职责 | 代码入口 |
| --- | --- | --- |
| `Pie` | 持有配置、模型客户端、工具表、会话和状态，执行模型请求、工具调用和会话变更 | [pie.rs](../crates/core/src/pie.rs) |
| `Turn` | 调度一轮内的步骤，处理引导、恢复、取消、预算和事件顺序 | [turn.rs](../crates/core/src/turn.rs) |
| `Chat` | 独占借用 `Pie`，用 `chat`、`then` 和 `max_turns` 编排多轮 | [sdk.rs](../crates/core/src/sdk.rs) |
| `Session` | 持有日志头、待写条目、文件锁、用量和当前上下文，负责增量写入、保存和恢复 | [session.rs](../crates/core/src/session.rs)、[entry.rs](../crates/core/src/entry.rs) |
| `Context` | 保存当前消息序列，维护系统消息、工具调用配对、轮次边界和压缩范围 | [context.rs](../crates/core/src/context.rs) |
| `State` | 每个 Pie 初始化一份。按键保存可持久化的 JSON，按类型保存仅在进程内有效的对象 | [state.rs](../crates/core/src/state.rs) |
| `Storage` | 与 `Config` 平级，由 Pie 持有。管理全局和项目数据根、内容寻址与文件写入 | [storage.rs](../crates/core/src/storage.rs) |
| `Ctx` | 给工具和扩展提供会话与配置快照、存储、共享状态和 `submit(Op)` 入口 | [ctx.rs](../crates/core/src/ctx.rs)、[op.rs](../crates/core/src/op.rs) |

本轮保留 `Ctx.session: SessionView`。回调只需要 ID、路径、工作目录、标题和轮次，不应延长文件锁和临时会话目录的生命周期。配置与数据根分别从 `pie.config` 和 `pie.storage` 读取。保留系统提示词和 [V4 会话日志](session-state.md) 的语义。

## 单轮接口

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

`status` 区分正常回答、取消和达到预算。请求失败返回 `Err`，相应的 `turn/completed` 事件携带失败状态。TUI 用 `message.status` 区分本地提示和模型正文。即使模型原样引用取消或失败提示，也会正常显示并保留在历史里。

| 返回字段 | 含义 |
| --- | --- |
| `context` | 完成收尾后会话持有的同一份只读快照。调用方可以继续持有，后续写入按需复制 |
| `answer` | 当前轮的回答。预算为零时不会带回上一轮的答案 |
| `steps` | 已启动的模型步骤数。同一步中的请求重试和恢复工具不额外计数 |
| `calls` | 本轮成功提交的模型回复数 |
| `usage` | 本轮最后一次成功请求上报的用量。没有成功请求时取默认值 |

## 一轮如何执行

1. `Pie::turn` 合并请求选项。调用方显式提供的选项优先。`Turn::run` 调度步骤，通过异步回调取得每一步提交后的 `Arc<Context>`。`Turn` 自身只持有事件总线、取消句柄、后续消息入口和步数上限。
2. `Input` 接受文本、附件、排队消息、结构化消息或重试。附件失败时不留下空的用户消息。重试沿用已有提问。
3. `Recovery` 处理历史中未完成的工具调用。整批结果提交后，`Steer` 才把引导消息加入当前轮。排队消息由下一轮领取。
4. `Model` 使用当前快照发起请求。上一步完成时提交的操作会在请求前生效。扩展可通过 `step/started` 临时追加或替换请求消息。Dive 用这一机制只发送当前画面。工具可并行执行，结果按原调用顺序写入会话。
5. 已启动的步骤都发出 `step/completed`。`Finish` 处理取消记录、剩余操作、状态和用量，并在开启自动保存时尝试写入日志。随后发出 `turn/completed`。保存失败沿用会话的警告机制。

### 中断和续跑

打开持久会话只恢复现场，不会主动发请求。用户提问后没有收到回复、工具结果只写了一部分、工具全部完成但模型还没回答，这三种情况都可以继续。

- 显式续跑按调用 ID 排除已有结果，仅补齐缺失的调用。恢复一批工具消耗一次 `max_steps` 预算。若结果已齐，直接请求模型。
- 新提问将未完成的工具记为取消。这样用户可以放弃旧任务，不会因另一个问题触发旧动作。
- 工具可能在产生外部副作用之后、写入结果之前中断。此时日志无法证明动作是否完成，手动续跑前应核对现场。

## 接口迁移

- `Pie::new(config, storage)` 使用显式配置与数据根。`open` 负责工作区发现，`attach` 将已配置的 Pie 关联到会话。派生使用 `fork` 或 `ephemeral`。同一会话串行写入，取消、后续消息和订阅各有独立句柄。
- `model`、`reasoning_effort` 和 `tools` 原地修改当前 Pie。当前值从配置读取。切换模型会应用缓存的能力信息。Python 链式调用返回原对象，需要隔离时先调用 `p.ephemeral()`。
- `Chat` 独占借用 Pie。`then` 保留循环语义，必须指定 `max_turns`。`on_turn` 提供本轮消息增量和阶段索引。Python 的异步 `then` 回调可调用 `llm`、`json`、`choose` 和 `judge`，向同一会话嵌套写入会立即报忙。
- Session 直接管理日志和用量。`session.context()` 用于模型快照，`session.history()` 用于完整转录。`session.compactions()` 提供历次压缩的元数据，`session.windows()` 按归档顺序返回路径。State 的持久数据按所属工具或扩展隔离，解释器和读缓存只留在进程内。

详见 [SDK](sdk.md)、[Python 绑定](python-bindings.md)、[事件](events.md)、[日志](session-state.md) 和 [内部结构](internals.md)。

## 验收

在仓库根目录执行，使用 Python 项目的虚拟环境以便 Dive 测试找到 IPython。

```sh
. bindings/python/.venv/bin/activate
cargo fmt --all -- --check
cargo check --workspace --all-targets
cargo check --workspace --all-targets --features wasm
cargo test --workspace
cargo test --workspace --all-features
(cd bindings/python && maturin develop && python -m pytest -q)
cargo build --features web
node --test tests/web.cjs
```

本轮在 macOS 上完成以下验证。两组 Rust 测试覆盖范围重叠，分别统计。

| 检查 | 结果 |
| --- | --- |
| Rust 工作区默认功能 | 920 通过，3 忽略 |
| Rust 工作区全部功能 | 932 通过，3 忽略 |
| Python 重建绑定后测试 | 112 通过，2 跳过 |
| Chromium Web 回归 | 3 通过 |
| Windows GNU 目标 | 默认成员交叉编译检查通过 |

Rust 忽略了两个文档示例和一项真实窗口测试。Python 跳过了两项需要桌面权限的测试。Web 回归使用模拟服务。未在 Windows 真机上运行，也没有连接真实模型进行桌面操作。
