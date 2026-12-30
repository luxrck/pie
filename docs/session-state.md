# 会话日志 V4

每个会话目录有一份 `session.jsonl`。它记录已接受的输入、已完成的消息、状态变更和压缩结果。事件总线继续负责增量、进度和交互。即使同名，JSON-RPC 方法和落盘条目也有各自的字段约定。

**V4 是破坏性更新。** 显式打开 V3 日志或仅含 `messages.jsonl` 的旧会话会报错。列表与自动恢复只选择 V4，程序不做原地迁移。

## 1. 文件与父链

首行是 `session/header`，包含 `format: 4`、会话 ID、时间和初始工作目录。可选的 `parent` 标识所属主会话，`fork` 固定继承点，`brief` 引用经验包。后续每条记录都有 `type`、`id`、`timestamp`，用 `parent_id` 指向前一条。默认从最后一条记录沿父链回放。

```jsonl
{"type":"session/header","format":4,"id":"demo","timestamp":"2026-12-28T09:00:00.000","cwd":"/work"}
{"type":"message/system","id":"e1","timestamp":"2026-12-28T09:00:00.001","content":"你是项目助手。"}
{"type":"message/user","id":"e2","parent_id":"e1","timestamp":"2026-12-28T09:00:01.000","content":"测试结果如何？"}
{"type":"message/context","id":"e3","parent_id":"e2","timestamp":"2026-12-28T09:00:02.000","source":"checks","text":"3 项测试通过","display":false}
{"type":"message/assistant","id":"e4","parent_id":"e3","timestamp":"2026-12-28T09:00:03.000","content":"3 项测试通过。"}
{"type":"session/state","id":"e5","parent_id":"e4","timestamp":"2026-12-28T09:00:04.000","owner":"checks","data":{"hooks":{"last_run":7}}}
```

## 2. 状态

| 类型 | 回放用途 |
| --- | --- |
| `session/title` | 标题和是否自动生成 |
| `session/model`、`session/cwd` | 记录模型、思考档位和工作目录变化。打开时仍遵循调用方的配置策略 |
| `session/system` | 用 `verbatim` 和 `sections` 保存提示词覆盖或分节更新 |
| `session/state` | 按 `owner` 保存状态快照，`data.tools` 按工具名分组，`data.hooks` 保存插件级状态。值不变时不重复写入 |

每个 owner 恢复最后一份快照。`State` 只跟踪本批改动的键，提交时为有变化的 owner 生成完整快照。写入失败时快照留在待写记录中。删除最后一个键也会写入空快照，恢复时不会重新出现已删内容。`State::get_or_init` 保存的解释器、读缓存等进程内对象不进入日志。

状态不进入模型对话。运行进程也用 `session/state` 记录 `owner=runtime` 的启动信息，`.runtime` 是快速查询缓存，进程是否存活由 `.running` 租约判断。`exec` 子目录的执行记录使用 `owner=exec`。

### 模型用量

`message/assistant` 的 `usage` 来自普通回复。`compaction/summary` 的 `usage` 只记录生成摘要的开销。手动压缩或归档后，测量请求的用量保存在同一条压缩记录的 `context_usage` 里。恢复时沿父链更新窗口占用，遇到压缩记录只读取 `context_usage`。没有测量结果时窗口占用为空，等下一次普通回复上报。

离线统计时，按 `parent_id` 选取分支，累加 `usage` 和 `context_usage` 中已上报的 `total_tokens`，另列缺失数。累计值包含重复发送的上下文。失败尝试、无状态请求和其他会话的请求不会出现在这份日志中。

日志不再写入或识别 `session/usage` 条目。含该旧条目的日志无法直接恢复。RPC 方法 `session/usage` 仍提供当前用量报告。

## 3. 消息

`message/user`、`message/assistant`、`message/tool`、`message/system` 直接携带对应角色的字段。工具结果用 `call_id` 关联助手消息的 `tool_calls[].id`，可带 `status`、附件和输出全文路径 `spill`。首条系统提示词会按配置重建，中途插入的系统消息保留原位置。

新附件在 `content` 数组中按原顺序记录为 `type: "attachment"`，带 `path`、`name`、`mime`、`size` 和 `purpose`。路径采用 `files/file-<hash>.<ext>`，相对于会话目录。运行时按会话目录恢复路径，读取时检查大小和哈希。新附件的远端 ID 和内联 Base64 仅在请求中生成。旧版 `file`、`image_url`、内联文本和仅有元数据的预览仍可回放，缺少副本的失效文件无法重传。

含本地附件的派生会话会复制继承消息及其文件，父会话删除后仍可读取。无附件的会话仍可通过 `header.fork` 引用父日志前缀。

- 本地生成的助手终止消息带可选的 `status` 字段，取值为 `cancelled` 或 `failed`。该字段不发送给模型。回放旧日志时，仅对未记录模型和状态的助手消息按错误前缀识别失败。
- 每条用户输入单独记录。已接受的追问保留 `input_id` 和 `follow_up`。`steer` 可以在一次执行内产生新的用户输入，`queue` 等待下一次执行。待发送队列只在内存中保存。
- `inject` 写入 `message/context`。来源、正文和显示开关分别为 `source`、`text`、`display`。模型收到合成的用户消息。SDK 通过 `source.session = context:<来源>` 识别，`display=false` 时界面隐藏。注入不计轮数，也不生成标题。
- `message/drop` 用 `target` 撤销一条消息，例如重试前移除上次的失败记录。原始日志保留。

## 4. 上下文归档与语义摘要

`/clear` 和 `/compact` 共用 `keep_last_turns`。默认原样保留最近 1 轮完整对话，设为 `0` 可以处理全部已完成轮次。待回答的提问和正在执行的工具调用始终保留，不计入这个数字。系统提示词、父会话前缀和已有的本地归档指针也会保留。

```toml
[compaction]
keep_last_turns = 1
auto = false
```

不写 `[compaction]` 时仅支持手动操作。写了该表时 `auto` 默认为 `true`，达到输入预算的 `soft_ratio`（默认 0.8）或遇到上下文超限时尝试生成语义摘要。只想调整保留轮次时可按上例关闭自动摘要。

| 命令 | 日志条目 | 较早的消息 |
| --- | --- | --- |
| `/clear` | `compaction/session` | 原文存入 `windows/`，模型看到归档指针 |
| `/compact` | `compaction/summary` | 当前模型生成交接摘要，原文存入 `context/`，模型看到摘要和原文指针 |

手动操作改变上下文后，Pie 会把新的消息列表（含系统提示词和保留的附件）与工具定义发给当前模型，设置 `max_tokens=1`，只读取用量。返回内容不会进入历史，也不会触发工具。请求会产生输入费用。测量失败或取消时仍保留摘要或归档。自动摘要直接使用随后的普通请求来获得用量。

两条命令都不接受模式参数。没有可处理的消息时不改动会话，也不发请求。摘要请求只使用文本、工具调用和附件信息，不执行工具或重新上传附件。生成失败时保留原消息。工具对超长输出自行截断并保存全文的行为独立于这两条命令。

`range` 是当时有效的首尾记录 ID，包含两端。`folded` 是折叠的消息数，`text` 和 `path` 保存替换正文和原文路径。恢复时直接重放记录，不重新调用模型或按新配置重算。工具输出写入 `message/tool.spill`，不计入压缩次数。使用旧工具压缩、轮次压缩条目的日志无法直接恢复。

## 5. 恢复与派生

Rust 端用 `session.context().clone()` 保留当前上下文快照，用 `let usage = session.usage` 保存同一时刻的用量。多个快照共享数据，后续写入时按需复制。`Context` 只保存当前消息序列。`Context::system()` 只识别首条非归档的系统消息，缺少时返回 `None`。更新提示词会保留原 ID，`session/system` 只记录变化的分节。若原始日志没有首条系统消息，恢复会话时补入的提示词没有本地 ID。每条消息的 `Message.id` 取自本地记录的 ID，跨会话引用的父消息没有本地 ID。这个字段不会重复序列化到消息正文，也不会发给模型。

如果日志末尾只写入了部分工具结果，显式续跑会按 `call_id` 排除已有结果，再按原顺序执行剩余调用。若所有结果已写齐但模型尚未回答，续跑会直接请求模型。直接提交新提问时，缺失的结果记为取消。工具已经产生外部副作用但尚未写入结果时，日志无法判断该动作是否完成，续跑前应先核对现场。

每次模型请求只读上下文。`step/started` 追加或替换的临时消息只在该步生效。若上下文超限触发压缩，重试沿用该步的临时消息，并读取压缩后的历史。成功后由会话提交用量和回复。

`entry::project` 按父链应用压缩和撤销，得到模型上下文。`entry::history` 保留压缩前的原始消息，同时应用撤销。`Session::history` 还会展开可读取的工具输出，派生会话按固定的父日志位置继承前缀。Server 读取子任务历史时，直接把目录、文件头和日志记录交给 `Session::history_from_log`，无需创建运行中的会话。`exec` 的 `history()` 只读取当前日志，`expand=False` 可查看压缩后的消息。

## 6. 写入与归档

`Header` 保存会话身份、创建信息和派生关系。文件首行的 `type` 和 `format` 由日志读写层添加和校验。

`Session` 只暂存尚未提交的记录。写入成功后释放这一批记录，保留文件位置、末条 ID 和分配新 ID 所需的序号。写入失败时保留待写记录，重试仍使用原 ID。恢复时从日志建立上下文、最近用量和压缩索引，完成后释放日志条目。

没有压缩时，完整历史可以直接从当前消息展开。压缩后按需读取已提交的日志并合并待写记录。每次调用 `history()` 都独立展开工具输出。SDK 的 `on_turn` 和 `then` 按轮次开始时的文件位置和待写条数读取本轮新增消息。

`record` 给日志条目分配 ID 并暂存。`append` 把消息加入上下文，普通对话消息会触发 `flush`。压缩完成和回合结束时也会调用 `flush`。自动写入跳过暂存会话和空批次，失败时报告警告。手动保存和确定派生点时直接调用 `commit`，即使没有新记录也要核对文件游标，失败时向调用方返回错误。暂存会话在首次保存时写入。

提交时加短写锁，允许修复未写完的尾行。中间损坏、重复 ID、缺失父节点和无效压缩区间会报错。

`context/` 和 `windows/` 随会话一起管理，程序不自动清理原文。工具主动截断时，完整输出可能只保存在 `spill` 指向的文件中。若该文件丢失，只能显示日志里保存的预览。
