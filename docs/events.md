# Pie 的事件与操作

扩展通过 `pie.on(filter, callback)` 订阅事件，通过 `ctx.submit(method, params)` 请求宿主执行操作。
工具和事件处理器共享 [Ctx](../crates/core/src/ctx.rs)，其中 `ctx.session` 是当前会话的只读快照。
调用方不需要持有可写会话，也不应从回调重新获取同一个 Pie 的锁。

## 执行上下文

Rust 工具和监听器共用 `Ctx`。保留上下文的克隆不会使快照自动更新。需要最新信息时，读新回调传入的上下文。

| 字段 | 内容 |
| --- | --- |
| `session` | `SessionView` 快照，含 ID、会话目录、工作目录、标题、`model` 和 `reasoning_effort` |
| `storage` | 与当前 Pie 相同的数据根和文件读写能力。独立工具可用 `ctx.storage = storage` 指定目录 |
| `state` | 按会话和扩展隔离的 JSON 字典。待执行操作由 Pie 单独管理 |
| `cancel` | 通过 `ctx.is_cancelled()` 查询，或等待 `ctx.cancelled()` |
| `call` | 工具调用信息 `name`、`id`、`origin`、`depth`。普通事件监听器从事件本身读取工具名和 `call_id` |
| `owner()` | 宿主分配的扩展名，Python 使用 `ctx.owner` |

`ctx.session.dir()` 从 `ctx.session.path` 取值，空路径返回 `None`，不会向进程工作目录写入会话产物。
WASM 的当前事件与超时计时独立保存在各自的 `Store` 中。详见 [WASM 扩展](wasm-extension.md)。

## 回合与步骤

[Pie::turn](../crates/core/src/pie.rs) 通过 [Turn::run](../crates/core/src/turn.rs) 调度一轮。Turn 负责模型请求和工具执行，Pie 处理变更会话的操作，[Session](../crates/core/src/session.rs) 维护日志和当前快照。每条会话串行写入，回合结束返回 `TurnOutput`。

- 用户输入通过 `input/submitted` 校验后才触发 `turn/started`。初始输入被拒绝时不会创建回合。
- 每个模型步骤触发一次 `step/started`。模型要求调用工具时，整批工具结果提交后才触发 `step/completed`。恢复历史中尚未执行的工具批次会占用一次循环预算，但不增加模型步骤数。
- `steer` 在步骤之间加入当前回合，`queue` 留给下一回合。取消时尚未消费的引导转为排队，等待主动恢复。
- 已开始的步骤在回合结束前收尾。会话提交剩余操作和状态后发出 `turn/completed`，失败与取消也遵循这个顺序。

## 订阅

```rust,ignore
let _sub = pie.on("tool/requested", |event, ctx| {
    if event.data["name"] == "bash" && ctx.submit("ui/confirm", serde_json::json!({"prompt":"允许执行这个命令吗？"}))?.ready().is_none_or(|r| r.body() != "true") {
        return Err("用户拒绝执行".into());
    }
    Ok(())
})?;

let _status = pie.on("turn/completed", |_, ctx| {
    ctx.submit("ui/notify", serde_json::json!({"text":"本轮已结束"}))?;
    Ok(())
})?;
```

支持精确路径、单域通配 `tool/*` 和全部 `*`，注册时校验。保留 `Pie::on` 返回的订阅，丢弃凭据或调用 `close()` 会退订。
回调在发事件的线程上同步运行。单次派发按注册顺序进行，后一个回调能看到前一个提交的有效改动。
并行工具或后台任务可从不同线程发事件。宿主不会拿着监听器列表锁执行回调。

### 异步扩展

`Registry::new("memory")` 创建具名注册表。`typed::<Search>("search", exports)` 从结构体推导参数。`exports` 为出口名到 `Export::Default` 或 `Export::Alias(String)` 的映射，整组校验通过后生效。宿主用 `registry.merge(memory)?` 合并定义、监听器与提示。Python 见[绑定示例](python-bindings.md#具名扩展)，WASM 见[组件契约](wasm-extension.md)。

| 规范名 | 默认工具名 | 默认命令 | MCP 候选名 |
| --- | --- | --- | --- |
| `memory/search` | `memory_search` | `/memory search` | `memory__search` |

只启用已声明的出口。`[expose]` 的 `tools`、`commands` 和 `[mcp]` 的 `spec` 各自筛选对应出口，`memory/*` 选择整组，`memory/search as find` 设置别名。命令别名会自动补 `/`。用 [`pie mcp`](extension.md#stdio-mcp-服务) 启动独立的 stdio 服务。TUI 和 Web 都使用宿主的命令目录。`/memory search "架构设计" --limit 10` 将唯一必填字符串作为位置参数，其他字段用具名参数，复杂输入可直接跟 JSON 对象。Web 通过 [command/run](rpc.md) 调用，不能借此访问未导出的操作。

`registry.on(topic, listener)` 随每个 Pie 绑定。可编辑事件按顺序等待，普通通知按会话排队，最多缓存 256 次回调，每次最多执行 30 秒。队满时拒绝新通知并报告。会话关闭时取消正在等待的普通通知、丢弃积压，在异步运行时内单独投递关闭事件。扩展用 `ctx.emit("memory/updated", data)` 发布本域的 JSON 对象。发布者身份由宿主确定，不能伪造内核或其他扩展的事件。

## 改写与否决

| 事件 | 可写部分 | 返回拒绝理由的效果 |
| --- | --- | --- |
| `input/submitted` | `data.input` | 拒绝这条输入。初始输入和队列输入不启动回合，steer 输入被移除 |
| `step/started` | `messages` 和 `replace_history`，可追加临时 user 消息或替换本步完整输入 | 停止本步，回合报告失败 |
| `tool/requested` | `data.name`、`data.arguments` | 跳过这次执行，回填有对应 call_id 的拒绝结果 |
| `tool/completed` | 实际执行后返回的 `data.text` | 不能撤销已完成的操作 |

其余字段和事件只供读取。宿主忽略对身份、状态、已落盘消息等字段的修改。回调返回错误时丢弃其改动，
多条拒绝理由会合并。同步回调 panic 会记录诊断。异步监听器返回错误（包括 Python 异常和 WASM trap）时按表中规则处理。
手动执行的命令只发观察通知。工具策略作用于模型发起及恢复历史时补跑的工具批次。

工具先报告原始请求，改写生效后才执行。`tool/started` 带有效参数，`tool/completed` 带正文和状态。扩展处理完成后，每个结果单独提交。可展示消息在提交成功后发出 `message/completed`。
被拒绝、参数解析失败或工具不存在时没有 started，仍会有 completed。批量工具按完成顺序报告，
历史按原调用顺序回填。客户端依靠 `call_id` 配对。

## 只给下一次请求看的信息

```python
def observe(event, ctx):
    event["messages"].append({
        "role": "user",
        "content": [
            {"type": "text", "text": latest_tree()},
            {"type": "image_url", "image_url": {"url": latest_image_data_url()}},
        ],
    })

subscription = session.on("step/started", observe)
```

示例中的两个函数由应用提供。每个逻辑步骤从空的 `messages` 开始，Rust 回调操作 `event.messages`。
宿主在这一批工具结果全部回填后、下一次模型请求前派发该事件。并发工具共用一个批次。
同一步的重试沿用这份输入。临时消息不进入会话上下文、JSONL、历史压缩或 RPC 通知。
Python 用 `session.messages` 读取当前上下文里的消息，Rust 用 `session.context().messages()`。
若工具自己把截图放进普通工具结果，它仍会保存在历史中。要只保留最新帧，工具应只返回动作结果，
观察数据从这里附加。

默认 `replace_history = false`，宿主将临时 user 消息接在会话历史后。要独立构造本步的完整输入，
设置 `event["replace_history"] = True`，再给 `event["messages"]` 赋一个非空消息列表。
Rust 对应 `event.replace_history = true`。替换范围包括原 system 消息，模型、工具定义和请求参数仍由宿主提供。
扩展需自行保留任务目标和必要的行为约束。下一步恢复默认行为，除非回调再次指定替换。
[Pie Dive](../crates/dive/src/main.rs) 用此方式只发送最新一帧和有限的动作记录。

## 操作

[Op](../crates/core/src/op.rs) 描述操作和参数。Rust 使用 `Op { method, params }`，Python 使用 `ctx.submit("model/set", model="…")`，
WASM 使用异步 `host.submit(method, params_json)`，等待后得到 JSON 编码的执行结果。Python 工具的第一个位置参数
标注为 `ctx: pie.Ctx` 即可由宿主注入，不会出现在工具 schema 中。

| 时机 | 操作 | 回执 |
| --- | --- | --- |
| 立即 | `turn/cancel`、`ui/notify`、`ui/status`、`ui/progress`、`tab/open`、`tab/update`、`tab/focus`、`tab/close` | `applied`，UI 表示已投递 |
| 等待前端回答 | `ui/confirm`、`ui/input`、`ui/select` | 回执返回回答，前端缺失或取消会报错 |
| 步骤之间或回合收尾 | `model/set`、`thinking/set`、`context/compact`、`context/clear`、`context/inject`、`inbox/send` | `queued`，实际生效看事件或诊断 |

原生 Rust 的 `ctx.submit` 在返回 `Receipt` 前已经提交，丢弃回执不撤销操作。普通扩展操作返回 `pending`，可直接等待。工具和同步等待中的监听器提交会话写操作得到 `queued`，此时等待立即报错，切勿重提。外部调用方可用 `Ctx::client(&pie).await` 获取可唤醒空闲会话的上下文，等待最终结果。已持有可写 Pie 的宿主使用 `pie.apply(op).await`。Python 可用 `await receipt` 或 `receipt.result()`。执行失败、取消和超时时，Python 的 `pie.OpError.output` 与 WASM v3 的 `ok` 都保留原始输出。无法调用时，Python 异常的 `output` 为 `None`，WASM 返回 `err`。详见 [Python 绑定](python-bindings.md) 和 [WASM 扩展](wasm-extension.md)。

队列按会话隔离，独立构造的上下文和已释放会话的上下文无法提交排队操作。宿主一次取走一批，释放队列锁后再执行。`context/inject` 向本会话追加持久化的合成消息，
`inbox/send` 给会话树中另一个目标递话。Rust 扩展通过 `ctx.state.get(key)` 和 `ctx.state.insert(key, value)` 读写 JSON 状态。Python 使用 `ctx.state[key] = value`。读取列表或对象得到副本，修改后需赋回。状态按扩展隔离，沿用 V4 的 `session/state` 与 `data.hooks`。
纯内存状态可以使用 Rust 的 `ctx.state.get_or_init`。

## 词表与 RPC

[Topic::ALL](../crates/core/src/event.rs) 与 Python 的 `pie.event_names()` 列出完整词表。Server 用
`Topic::public()` 生成可订阅清单，排除扩展私有的 `input/submitted`。RPC 的 `tool/requested` 保留
原始请求。前端收到的 `step/started` 只有步骤信息。Server 负责路由、租约、忙碌检查、合并增量及用户回执。
模型、思考档位、摘要和归档复用同一套操作解析与执行。RPC 的查询、会话管理和反向请求详见 [RPC](rpc.md)。

| 事件域 | 事件 | 触发条件和用途 |
| --- | --- | --- |
| 会话 | `session/opened`、`session/closed` | 注册、订阅和租约就绪后报告打开，附 `mode = new / resume / fork`。关闭前完成收尾，避免和旧 `close` 重复 |
| 会话列表 | `session/pinned`、`session/unpinned`、`session/deleted` | Server 修改置顶或删除会话后发出。未打开会话的通知见 [RPC](rpc.md#通知与反向请求) |
| 会话属性 | `session/renamed`、`session/forked`、`session/saved` | 含首次自动命名。派生通知发给父会话，子会话收到 opened。显式保存成功才发 saved |
| 回合 | `turn/started`、`turn/completed` | 一次用户提交、重试或 SDK 回合。终态带状态、步数、耗时和错误信息 |
| 步骤 | `step/started`、`step/completed` | 一次逻辑模型决策及它产生的工具批次。网络重试沿用同一步 |
| 消息 | `message/started`、`message/delta`、`message/completed` | 生成中的消息按 ID 增长，完整消息覆盖临时内容。用户、注入、非流式消息允许直接完成。助手的本地取消和失败记录用 `message.status` 标识 |
| 思考 | `reasoning/started`、`reasoning/delta`、`reasoning/completed` | 关联正在生成的消息和请求尝试，结束时报告耗时。仅向允许接收该内容的订阅者发送正文 |
| 工具 | `tool/requested`、`tool/started`、`tool/delta`、`tool/completed` | 分开记录原始请求、实际执行、输出和最终结局 |
| 配置 | `model/changed`、`thinking/changed`、`cwd/changed` | 生效值变化时发，带 `previous`、`current`。思考档位按归一化后的值比较 |
| 上下文 | `context/compacted`、`context/cleared` | 摘要完成时报告 `kind=summary`、`trigger`、`folded` 和 `tokens_before`。本地归档成功后报告 `count`。工具输出落盘不触发这两个事件 |
| 历史 | `history/changed` | 已发布的历史发生删除、替换等变化，附版本或原因，客户端重新取历史 |
| 用量 | `usage/updated` | 携带本次请求的 `usage` 和当前窗口的 `context_tokens`，手动摘要或归档完成后报告测量结果，未测量或测量失败时窗口占用为 `null` |
| 请求重试 | `retry/scheduled`、`retry/started`、`retry/completed` | 分别表示安排退避、发起下一次尝试和结束重试。取消时也结束进度 |
| 子任务 | `task/queued`、`task/started`、`task/changed`、`task/completed` | 排队、进程启动、活动状态变化、任务终结。常驻任务进入 idle 只发 changed |
| 递话 | `inbox/received`、`inbox/consumed` | 接收方发现来信，以及取走处理。写方投递成功只由请求回执说明 |
| 输入 | `input/submitted`、`input/queued`、`input/removed`、`input/consumed` | submitted 在消费时执行，队列状态由其余三个事件同步 |

## 迁移

原 `observe` 和 `hook` 统一改用 `on`。`input/before` 和 `turn/before` 的输入干预改为 `input/submitted`，
`tool/before` 和 `tool/after` 分别改用 `tool/requested` 和 `tool/completed`。扩展回调接收 `(event, ctx)`。
原 `actions.submit` 改为 `ctx.submit`。

CLI、TUI、Server 和 Python 单轮接口共用 `Topic`。旧的 `Frame`、`TurnEvent`、`SessionEvent`
及其订阅接口已移除，不再派发旧名。扩展用 `session.on` 处理事件，前端接收同一次派发产生的公开结果 `Fact`。
Python 的 `turn(on_event=...)` 和异步 `events()` 仍返回 `pie.Event`，在这两个接口里修改它不会影响执行。

| 旧事件 | 现在的读法 |
| --- | --- |
| `content_delta`、`reasoning_delta` | `message/delta`、`reasoning/delta` 的 `delta` 字段 |
| `message`、`answer` | `message/completed` 的 `message.text`。只需最终答案时直接用回合返回值 |
| `tool_call` | `tool/requested` 记录模型原始参数串，`tool/started` 记录实际参数对象。以 `call_id` 关联 |
| `tool_result` | `tool/completed` 的 `text` 和 `status`。被拒绝的调用没有 `tool/started` |
| `turn_start`、`turn_done` | `turn/started`、`turn/completed`。输入和答复从消息事件获取 |

流式正文按 `message_id` 拼接，完成后用完整消息替换草稿。非流式消息可直接完成。丢弃的草稿会带
`message: null`，不能当作新消息追加。`input/submitted` 和 `step/started` 的临时消息只对扩展可见。
