# Pie Server 与 JSON-RPC

内置 TUI、CLI、Rust 和 Python 继续直调 Session。桌面宿主和浏览器通过同一套 RPC 使用它。
[事件与操作](events.md) 说明领域词表和进程内扩展接口。[桌面 GUI](gui.md) 说明运行方法。

## 运行方式

```sh
cargo run -- server
cargo run --features web -- server 0
```

第一条命令只在 stdin/stdout 上收发 UTF-8 JSONL，支持 CRLF。诊断写到 stderr。
全局选项写在子命令前，如 `pie --tools core,exec --max-steps 6 server`。
第二条启动本机 HTTP 页面和 WebSocket。打开 stderr 输出的完整链接。
`pie server [host:][port]` 无参数时始终走 stdio。使用 `web` 构建后可指定端口或回环地址。
`pie server 8080` 默认绑定 `127.0.0.1`，也可写 `pie server localhost:8080` 或 `pie server '[::1]:8080'`。
`pie server 0` 和 `pie server 127.0.0.1:` 都由系统分配端口。

每条连接可以打开多个会话。一个进程沿用启动时的配置和工作区，列表遵守 CLI 的同名覆盖规则。
跨项目使用不同的 `pie -w <目录> server` 进程。恢复只接受 `session/list` 返回的 ID。
服务端在加载前获取 `.running` 租约，并使用 inline 标记保护多会话宿主进程。
同一服务内，多条连接可以通过 `session/resume` 查看同一运行中的会话，共享回合和输入队列。每条连接单独初始化和订阅，思考内容、问题、附件上传和子任务预览权限按连接处理。交互问题只接受第一个有效回答，随后向其他界面发送 `ui/dismissed`。
连接断开只移除自身订阅，最后一个交互客户端离开时撤销待答问题。宿主退出时取消回合、保存并释放租约。其他独立 Server 和 TUI 进程仍需取得独占租约。

## 协议版本 1

每行一个 JSON-RPC 2.0 对象，请求带字符串或数字 `id`。使用命名参数，暂不支持批请求。
先发 `initialize`。结果包含版本、服务名、可订阅的事件列表和实际能力。
`defaults` 给出启动配置的 `model`、`cwd`、`thinking_levels` 和 `thinking`（关闭时为 `null`），客户端无需新建会话就能显示默认值。打开会话后以会话快照为准。
未声明 `ui` 时立即释放问题回执。未声明 `reasoning` 时不发送思考正文，也不在快照和历史里保留它
（`message/completed`、`session/history`、`task/history` 的 `messages[].reasoning` 同一口径）。

```jsonl
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":1,"capabilities":{"ui":true,"reasoning":false}}}
{"jsonrpc":"2.0","id":2,"method":"session/new"}
```

以下用 `s1` 代替新建响应中的 `result.session_id`。通知可以先于发起操作的响应到达，客户端要按 ID 配对。

```jsonl
{"jsonrpc":"2.0","id":3,"method":"event/subscribe","params":{"session_id":"s1","events":["turn/*","message/*","tool/*"],"coalesce_ms":35}}
{"jsonrpc":"2.0","id":4,"method":"session/state","params":{"session_id":"s1","include_history":true}}
{"jsonrpc":"2.0","id":5,"method":"turn/start","params":{"session_id":"s1","input":"介绍这个项目"}}
```

受理响应在取消信号重置后送出，随后是一条启动通知。若 `turn/before` 拒绝，则只返回错误。

```jsonl
{"jsonrpc":"2.0","id":5,"result":{"turn_id":"t1"}}
{"jsonrpc":"2.0","method":"turn/started","params":{"session_id":"s1","turn_id":"t1","seq":2,"step":0,"retry":false}}
{"jsonrpc":"2.0","id":6,"method":"turn/cancel","params":{"session_id":"s1","turn_id":"t1"}}
```

## 方法

除初始化、列出会话、新建会话、列出模型和命令目录外，均传 `session_id`。工作区文件补全也可省略该字段，使用启动目录。

| 方法 | 额外参数与结果 |
| --- | --- |
| `command/list` | 返回 `commands` 和 `removed`。每条命令有 `name`、`description`、`completion`、`allow_busy` 和可空的 `operation` |
| `command/run` | 空闲会话传 `input`（完整斜杠命令），只执行目录中 `operation` 非空的命令。返回快照和 `output`（`content`、`text`、`status`），压缩或归档同时返回 `folded` |
| `account/balance` | 查询当前端点余额，返回 `is_available` 和 `balance_infos` |
| `session/usage` | 返回与 TUI 一致的用量报告 `report` |
| `session/list` | 返回 `sessions`，按 `activity_at` 倒序排列，每项含 `session_id`、`title`、`activity_at`、`mtime`、`open`、`running`、`pinned` |
| `session/pin`、`session/unpin` | 在会话目录创建或移除 `.pinned` 标记，不影响会话最后修改时间 |
| `session/delete` | 永久删除会话目录。回合执行中、有排队任务或后代持有运行租约时返回 `busy`。删除成功后才发送 `session/deleted` 并关闭会话 |
| `session/new`、`session/resume` | 打开并返回状态快照 |
| `session/fork` | 从父会话可继承的文本历史创建独立会话，返回子会话快照。可选 `after_message` 是 `session/history.messages` 中从 0 开始的下标，须指向无工具调用的助手文本回复。派生包含该回复，省略时继承全部可继承历史。父会话可以未打开，派生后仍保持关闭 |
| `session/rename`、`session/save` | 重命名传 `title`，成功后新标题已落盘，其他设备可通过 `session/list` 直接读取。未打开的会话会在短暂持有独占租约时更新，返回 `session_id` 和 `title`。显式保存成功才发 `session/saved` |
| `session/detach` | 移除本连接的订阅和暂存上传，保留主机回合 |
| `session/close` | 忙时先取消，收尾、保存、释放租约后回执 |
| `session/state` | 含 `seq`、`status`、`turn_id`、`draft`、`calls`、`pending`、`outbox`、`follow_up`、`tabs`、配置摘要和最近一次请求的用量。`calls` 保存正在执行的工具调用，按调用 ID 索引。`include_history: true` 同时返回当前序号的 `messages` |
| `session/history` | 返回 `seq` 和可见 `messages`，每条含 `role`、`text`、`reasoning`（仅声明 `reasoning` 能力时）、可选调用信息等。`tool_calls[].summary` 与 `tool/requested`、`tool/started` 的 `summary` 共用 TUI 的单行参数摘要规则，完整参数仍在原字段中。历史会展开压缩归档，隐藏 system、隐藏注入、合成附件和工具头 |
| `turn/start`、`turn/retry` | 开始传 `input` 和可选的 `attachments`、`workspace_files`，重试沿用已有问题。各返回新的 `turn_id` |
| `turn/steer`、`turn/queue` | 传当前 `turn_id`，其余输入和附件同 `turn/start`，返回 `input_id`。过期回合返回 −32003 |
| `turn/dequeue` | 传 `input_id`，撤回仍在等待的引导或排队消息 |
| `turn/resume` | 空闲时继续处理暂停的队列，返回新 `turn_id` |
| `turn/cancel` | 传 `turn_id`。取消受理后以 `turn/completed` 为准 |
| `event/subscribe` | `events` 数组整体替换当前过滤器。默认全量，空数组关闭领域通知。可设 `coalesce_ms` 为 0–1000，默认 35 |
| `event/unsubscribe` | 从当前范围减去 `events` 匹配的事件，包括从通配符中排除单个事件 |
| `model/list`、`tool/list` | 前者请求已配置端点，返回模型 ID 数组 `models` 和按 ID 索引的 `thinking_levels`。仅包含端点声明的非空档位列表。后者返回本会话的工具名数组 |
| `model/set`、`thinking/set`、`cwd/set` | 分别传 `model`、`thinking`、`cwd`。仅修改当前会话，恢复时沿用 CLI 的加载规则，包括启动配置中的模型 |
| `context/compact`、`context/clear` | 传 `session_id`，分别执行语义摘要或本地归档。共用 `compaction.keep_last_turns`。有变化时额外请求模型测量上下文占用，失败时 `context_tokens` 为空。返回更新后的快照，`folded` 是本次折叠的消息数，0 表示无变化 |
| `task/list`、`task/cancel`、`task/exit` | 列表返回 `tasks`。操作传直属 `task_id` 或本树的 `target`，支持通配。打断当前回合与结束进程的区别见 [任务](task.md) |
| `task/create` | 传 `input` 和可选 `name`、`agent`、`tools`、`mode`，或传 `arguments` 复用 TUI 的任务参数解析。返回 `text` 和 `unrecognized_option` |
| `task/info` | 返回 `agents`，默认整棵树，传 `target` 可按名称或通配符过滤 |
| `task/history` | `target` 指向一个子任务，返回 `full`、`messages`、`alive`、`version`。带上次 `version` 且日志未追加时省略 `messages` |
| `inbox/send` | 传 `input` 投递给该会话，返回收件 ID，不自动开启回合。指定单个子任务 `target` 时返回 `text`、`resumed` 和用于关联子任务历史的 `input_id`，重启已结束的直属任务时 ID 为空 |

带 `target` 的任务操作限定在当前会话树内。`relative_to` 可设为当前 Agent 全名，用于解析相对路径。主会话的中止和关闭仍使用 `turn/cancel` 与 `session/close`。

`activity_at` 使用日志的本地 ISO 时间，取最后一条可见、非合成、非收件箱的用户消息。没有用户输入时取会话创建时间。`mtime` 仍是日志文件的 Unix 修改时间（秒）。

会话忙时仍可读取状态和历史、取消、处理交互、投递和查看任务。需要独占会话的修改直接返回忙。
错误码包括 `-32700` 解析失败、`-32600` 无效请求、`-32601` 未知方法、`-32602` 参数错误、
`-32000` 未初始化、`-32001` 忙或租约冲突、`-32002` 未打开、`-32003` 过期回合、
`-32004` 未能启动回合、`-32005` 保存或远端请求出错。

## 后续消息

`initialize.defaults.follow_up` 和 `session/state.follow_up` 指定默认发送方式。运行中可用 `turn/steer` 或 `turn/queue` 单次覆盖。前者在工具结果全部回填后、下次模型请求前追加用户输入，沿用当前 `turn_id`。后者在正常结束后依次开启独立回合。停止、失败或达到步数上限时，尚未消费的输入留在内存，按新回合排队，需主动恢复。关闭会话或服务后不保留。

订阅 `input/*` 接收 `input/queued`、`input/consumed` 和 `input/removed`。按 `input_id` 关联临时气泡和 `message/completed` 中的用户消息。撤回或输入校验失败会触发 `input/removed`，失败时附带 `error`。`session/state.outbox` 返回待处理项。只有实际进入上下文的输入才写入 `session.jsonl`，引导消息不会另计轮次。

`input/before` 在消费时检查或修改用户正文，`mode` 为 `steer`、`queue` 或普通输入的 null。新回合再执行 `turn/before`。每会话最多等待 64 条，附件数据合计最多 32 MiB。

App 和 Web 悬停在待处理气泡上，点击左侧的 × 撤回，暂停后点击「继续」。TUI 在主会话输入框为空时用 Alt Backspace 取回最后一条待处理消息，空输入按 Enter 继续暂停的队列。子任务仍通过 `inbox/send` 递话。

## 用户附件

文件选择、粘贴和拖放阶段由客户端保留原件。发送时，客户端通过当前连接向已打开的会话传送分块。
`attachment/upload` 首块传 `session_id`、`name`、`size`、`offset: 0`、`data`，后续传 `session_id`、`attachment_id`、`offset`、`data`。
每块独立编码为标准 Base64，原始字节不超过 384 KiB。`offset` 和 `size` 均以原始字节计。每次响应给出 `attachment_id`、下一块的 `offset` 及 `complete`。不允许空文件、乱序或重复分块。

```jsonl
{"jsonrpc":"2.0","id":6,"method":"attachment/upload","params":{"session_id":"s1","name":"demo.txt","size":3,"offset":0,"data":"YWJj"}}
{"jsonrpc":"2.0","id":6,"result":{"attachment_id":"att_1","offset":3,"complete":true}}
{"jsonrpc":"2.0","id":7,"method":"turn/start","params":{"session_id":"s1","input":"解释这个文件","attachments":["att_1"]}}
```

- 每连接最多暂存 12 个文件、合计 32 MiB。每条消息的上传件和工作区引用合计不超过 12 个。有附件时允许 `input: ""`。
- `workspace/files` 返回会话当前目录下的 `files` 相对路径和 `truncated`，遵守忽略规则，最多 20,000 项。将所选路径放进 `turn/start` 的 `workspace_files` 数组。引用只传路径，读内容仍由模型调用工具。
- `attachment/remove` 传 `session_id` 和 `attachment_id`，释放未发送的暂存件。关闭会话或断连也会释放。启动回合会消费暂存 ID，失败后再次发送需重新分块。客户端等收到用户的 `message/completed` 再清除草稿。
- `turn/before` 检查用户正文后才投递附件。真实用户消息的 `attachments` 包含 `id`、`name`、`mime`、`size`。`id` 是会话副本文件名，与远端文件 ID 分开。工作区引用以 `mime: "workspace"` 和空 `id` 表示。原始字节不随历史快照返回。
- 工具结果的 `attachments` 也使用这四个字段。客户端按 `call_id` 关联 `message/completed` 和历史里的工具结果。图片可按需加载，文档显示文件名和大小，空 `id` 仅代表文件信息。预览可用不代表模型已收到文件。
- 子任务预览先调用 `task/history`，再把返回的 `full` 作为 `attachment/preview` 的 `target`，仍传主会话的 `session_id`。仅能读取该子任务可见历史中的图片。
- `attachment/preview` 传 `session_id`、`attachment_id`、可选的 `offset`，使用传完的临时 ID 或历史中的图片 ID。响应含 `mime`、`size`、下一次的 `offset` 和 Base64 `data`，读取至 `offset == size`。

## 通知与反向请求

领域事件名直接作为 `method`，见 [完整词表](events.md#3-事件词表)。`seq` 在本次打开期间递增。
可合并同会话、回合、步骤、消息或调用、尝试的连续增量，保留最后的序号。过滤和合并会产生跳号。
先订阅再取带历史的快照，舍弃序号不大于快照的缓存事件。收到 `history/changed` 时重新同步。
对未打开会话的重命名、派生、置顶、取消置顶、删除和恢复只通知发起连接，使用 `seq: 0`，不参与打开期间的序号比较。
出站队列有界，积压过多会断开慢连接。重新连接要再次初始化、恢复并取快照，没有按序号补发。

`ui/notice`、`ui/progress`、`ui/status` 和 `tab/opened`、`tab/updated`、`tab/focused`、`tab/closed`
走前端通道。交互回合中的 `ui/select`、`ui/confirm`、`ui/input` 带服务端分配的请求 ID。
客户端按顺序显示，用同一 ID 回答。选择传选项值，确认传布尔值，输入传字符串，放弃传 null。

```jsonl
{"jsonrpc":"2.0","id":"ask:1","result":true}
```

`ui/dismissed` 的 `request_id` 标识要关闭的弹窗。回答只交给对应请求，重复或迟到的回答会被忽略。
秘密输入不进入快照或通知。RPC 不开放注册工具、安装扩展、否决或改写调用的接口。

## App 的设备通道

桌面由 `pie server --app` 提供本机控制通道，手机使用进程内通道。普通 stdio、浏览器、SSH 和已配对端均不能调用主机的 `device/*` 管理方法。

| 本机方法 | 作用 |
| --- | --- |
| `device/list`、`device/changed` | 列出本机名称和各设备的 ID、名称、地址、连接方式、在线状态 `online`、自动重连状态 `connecting` 及连接代次。直连尝试或中继会合后建立连接时 `connecting` 为真，等待中继会合期间为假。后者是通知 |
| `device/code`、`device/expire` | 生成 6 位字符串 `code`、二维码矩阵 `cells` 和宽度 `width`、随机会合标识 `room`、中继启用标志 `relay`、地址 `address` 和可选备用地址 `fallback`。用 `room` 撤销本次邀请 |
| `device/scan` | 本地识别 400×400 灰度图，`pixels` 为 Base64 |
| `device/pair` | 手输只传 6 位数字字符串 `code`。扫码传 `address`、`room`、`secret`、`key`（出码端公钥）和可选 `fallback`。双方确认后返回 |
| `device/pairing`、`device/expired` | 本机通知。前者携带 `request`、`outgoing`、对端的 `device`、`name` 和直连地址 `address`（中继时为 `null`）。两端展示同一握手标识的前八个字符。后者通知对应请求已失效 |
| `device/confirm`、`device/cancel` | 两端各自提交完整的 `request` 和布尔值 `allow`。等待期间任一端可按 `request` 取消 |
| `device/ssh` | 仅桌面端支持。先传主机信息获取指纹，确认后带上指纹和凭据登录。已保存的主机可传 `device` 和本次凭据 |
| `device/remove` | 传 `device`，关闭连接并移除本机的信任记录 |
| `device/send`、`device/message` | 本机发送及接收通知，`params` 中的 `device` 指定对端，`message` 是原始 JSON-RPC 对象 |

**PIN** 仅允许同一局域网直连。Apple 设备优先用 Bonjour 的 `_pie-pair._tcp` 查找本地出码端。通用发现协议在 IPv4 UDP 39471 广播 `pie/4 discover`，出码端返回两字节大端端口和六字节 ASCII 公开会合号。两种发现方式均不发送 PIN。两端按实际连接的本地接口和子网掩码检查对端地址，排除回环和点对点接口。PIN 无法直连时结束，不经过中继。

**扫码** 使用 `pie://pair/v2/<地址[,备用地址]>/<room>/<secret>/<key>`，IPv6 地址写成 `[地址]:端口`。`room` 和 `secret` 各自独立随机生成 256 位，分别编码为 64 个十六进制字符。`key` 是出码端公钥的无填充 Base64URL 表示。直连在 TCP 建连或 Pie 探测失败时切换地址，直连都失败后可通过 Transit v1 中继会合。只向中继登记 `room`。扫码端必须校验公钥，身份不匹配时终止。

**首次配对** 要求两端都升级。PIN 和扫码使用不同的握手模式与 SPAKE2 身份上下文，通过 Noise XXpsk0 建立加密通道。两种凭证共用 120 秒有效期和 5 次尝试额度。双方核对字符并明确同意后才建立信任。完成、拒绝、取消确认或重新出码均使原邀请的两种凭证同时失效。

**重连** 沿用已保存的设备公钥和 Noise XX。无论首次配对方式，若双方均启用中继，出码端会在双方同意后通过加密连接交付独立的 256 位随机重连标识。重连优先直连，失败后可用该标识跨网会合。中继地址不写入对端地址字段。

每端在同一条双向连接上独立发起 RPC。全局数据目录的 `devices.json` 包含设备私钥和对端记录，不能分享。SSH 连接只转发标准 JSONL。Unix 的 `pie server --attach` 使用全局数据目录下的 `run/app.sock`。操作步骤见 [设备与远程会话](gui.md#设备与远程会话)。

## 本机浏览器

浏览器连接同源 `/ws`，以第一条文本帧提交 URL 片段中的随机令牌，之后每帧一个 JSON 对象。
服务端检查 Host 和 Origin，验证超时为 5 秒。页面把令牌移至当前标签的 sessionStorage。
启动链接持有者可以让 Pie 在本机执行工具，须保密。仅供可信本机客户端使用，不要转发端口。

## 历史方案存档

以下保留此前的多端方案比较和 pyplugin 经验。旧稿的 A′ 建议、会话锁现状、方法名和实施顺序已由上文更新。

<details>
<summary>展开旧版 RPC 讨论稿</summary>

## 0. 一句话

**RPC = 前端通道（别人驱动 pie），不是第二种扩展机制。**

| | 在 pie **内部**增加行为 | 在 pie **外部**驱动它 |
| --- | --- | --- |
| 谁 | wasm 扩展（工具 / 事件 / UI） | 前端（TUI / web / 手机 / 编辑器） |
| 用什么 | **WIT**（类型化 ABI，能拿 `resource session`、能同步回调） | **JSONL + JSON-RPC**（跨语言、跨进程、能被任何客户端接） |
| 为什么不同 | 要跨边界调内部对象，必须类型化 | 只要能发命令、收事件 |

两层都存在，**且不重叠**。让 RPC 承担扩展职责（注册工具、否决 `tool_call`、改消息流）= 复活 pyplugin。

---

## 1. 为什么要做（以及为什么现在不急）

### 1.1 每种前端只有一条可行架构

| 前端 | 可行架构 | 说明 |
| --- | --- | --- |
| **TUI** | 进程内（现状） | ratatui 直接画 |
| **web（浏览器）** | **只能协议** | 浏览器跑不了 pie（要 shell / 文件 / 子进程；编成 wasm 等于把这些全废）。必然「pie 在服务端 + 前端连上来」 |
| **Android / iOS** | ① FFI 嵌入（`uniffi`，像 `bindings/python` 那样）<br>② 连你电脑上的 pie（daemon + 协议） | 个人助理场景②更自然：手机只是遥控器，shell / 文件 / key 都在电脑上 |
| 编辑器插件 | 协议（stdio） | 与 pi 同 |

**所以协议至少要为 web 存在**；移动端取决于选「App 内嵌」还是「远程连」。

### 1.2 诚实结论：现在没有一条「非做不可」

| 理由 | 成立吗 |
| --- | --- |
| web / 移动端前端 | ❓ 取决于是否真要做（做了才成立） |
| 多 TUI backend | ❌ 渲染层的事，进程内换实现即可，**不需要协议** |
| 脚本化 | 🟡 `-p` + `--mode json` 已覆盖一次性 |
| ~~第二停止通道~~ | ❌ **已被 `on-key` 护栏消解**（扩展吞不掉 `esc`/`ctrl-c` 了） |
| 无 TTY 的集成测试 | 🟡 已有 SDK 级 `Pie` 测试，边际收益小 |
| 当 MCP server 被别的 agent 驱动 | ❓ 那时应直接做 **MCP**，别自造 RPC |

**触发条件**（命中任一才启动）：

1. 真要做一个非 TUI 的前端（web / 编辑器面板 / 网页）；
2. 要让**别的 agent** 驱动 pie（→ 直接做 MCP server）；
3. 要在无 TTY 环境跑**交互式**会话（不是一次性）。

> 协议的价值随前端数量线性增长，成本从**第一个**消费者开始全额支付 —— pyplugin 就是「一个消费者的协议」的教训。

---

## 2. pyplugin 的教训与三条红线

### 2.1 它死于四件事（不是「有协议」）

| # | 错 | 后果 |
| --- | --- | --- |
| 1 | 协议是**唯一的扩展通道** | 一切能力都要在协议里复述：工具 schema、`S` 的每个方法、事件词表 |
| 2 | **三处手写**、没有一处会因为你漏改而报错 | `docs/extension.md §7.1` 自记「两边一定会漂」 |
| 3 | 宿主**进程级** vs 订阅/动作**会话级** | 逼出 `extensions` / `owners` / `actions` 三张旁表 + `session_id` 路由 |
| 4 | **跨边界同步回调**（`tool_call` 等回话） | 超时 / fail-open / 死锁一整套 |

### 2.2 RPC 会不会重演

| # | pyplugin 的错 | RPC |
| --- | --- | --- |
| 1 | 唯一扩展通道 | **不会**：RPC 是前端通道，扩展仍只有 WIT 一条路 |
| 2 | 三处手写 | **会，但可挡**：请求/响应/事件用**一个 serde 类型** + 一份 golden JSON 同时测两端；且客户端是**我们自己的**（不像 pyplugin 要服务任意插件作者） |
| 3 | 进程级 vs 会话级 | **不会**：RPC 天然「一个进程一个会话」，没有共享宿主 |
| 4 | 跨边界同步回调 | **会，但只有一处**：客户端要弹 `select`/`confirm` 就得「服务端发请求、等应答」。**而这套我们本来就要做**（`ask`：分片阻塞 + 超时 + fail-open）→ 是「同一套复杂度，两个前端共用」（这正是 `UiBackend` 的意义） |

### 2.3 三条红线

1. **RPC 客户端不许当「扩展」**：不能注册工具、不能订阅/否决 `tool_call`、不能往消息流里插内容。那些只属于 wasm 扩展。
2. **方法集不做 `Session` 方法的一一映射**：只放「用户能做的事」，分组：
   会话生命周期（`new` / `switch` / `get_state`）· 回合（`prompt` / `steer` / `abort` / `clear_queue`）·
   配置（`set_model` / `set_thinking_level` / `compact`）· 观察（事件流）。
   每加一条都要问：**前端真的需要，还是我在暴露实现细节？**
3. **只投影已有抽象**：事件名直接用 `Event::name()`，递话用 `inbox`，控制用 `Actions`。不新造平行抽象。

> ⚠ 现实风险：pi 的 `rpc-commands.md` 有 25+ 个方法，其中 `set_model` / `cycle_model` / `get_available_models` /
> `set_steering_mode` / `set_follow_up_mode` … **已经是在复述 Config/Session 的面**。GUI 需求一上来，
> 「窄接口」很容易长成第二套 API —— 只能靠红线 2 顶住。

---

## 3. pi 是怎么做的（2026-12 查证）

**它自己造的协议，没有 `jsonrpc` 字段**（`grep -rc jsonrpc docs/*.md` 全 0），用 `type` 判别：

```jsonc
// 命令（stdin）
{"id": "req-1", "type": "prompt", "message": "Hello"}
// 应答（stdout）
{"id": "req-1", "type": "response", "command": "prompt", "success": true,
 "data": {"disposition": "started"}}        // handled | queued | started
// 事件（stdout，无 id）
{"type": "agent_start"} / {"type": "message_start", "message": {…}}
// 扩展 UI 子协议（服务端 → 客户端 → 回话）
{"type": "extension_ui_request", "id": "uuid-1", "method": "select", …}
{"type": "extension_ui_response", "id": "uuid-1", "value": …}
```

- **framing 是严格 JSONL**，它的文档有两条值得照抄的告诫：
  - 只按 LF 切、剥可选 CR；**U+2028/U+2029 在 JSON 字符串里是合法内容、不是记录边界** → 不能用 Node `readline`；
  - **stdout 只放 JSONL，诊断一律走 stderr**。
- **方法集是领域自造的**（25+）：`prompt` / `steer` / `follow_up` / `abort` / `clear_queue` /
  `new_session` / `get_state` / `get_messages` / `set_model` / `compact` / `bash` / `switch_session` …
  语义很细：`streamingBehavior: steer|followUp`、`disposition`、`abort` = **等服务真正空闲**。
- **一个必须照抄的细节**：要实现交互式 Esc，客户端先 `clear_queue`（拿到被清掉的待发文本）再 `abort`，
  再把文本还原进编辑器。**pie 现在没有「取回待发消息」的接口**（`inbox` 只有 drain）—— 做 RPC 要补。

---

## 4. 我们的选型：**信封别自造，方法集只能自造**

| 层 | pi | pie 建议 | 理由 |
| --- | --- | --- | --- |
| **framing** | 严格 JSONL | 照抄（Rust `BufRead::lines()` 天然按 `\n` 切、剥 `\r`） | 标准、无歧义 |
| **信封** | 自造 `type` 判别（≈ 省了版本头的 JSON-RPC） | **JSON-RPC 2.0**（`jsonrpc`/`id`/`method`/`params`/`error`） | ① 现成标准、客户端库遍地；② 错误语义现成；③ **MCP 的 wire 就是 JSON-RPC 2.0 + JSONL** → 将来接 MCP 复用同一层 |
| **方法集** | 自造 25+ | **必须自造**，命名照 MCP：`session/prompt`、`session/cancel`、`session/state`、`ui/request` | 领域特有，通用框架表达不了 |
| **传输** | 只有 stdio | **传输无关**：stdio（LF 分帧）/ unix socket（LF）/ **WebSocket（一条消息一帧）** | web 必须 WS |
| **能力协商** | `mode: "tui" \| "rpc" \| "json" \| "print"` | `ui/hello { capabilities: ["notify","status","ask","tab"] }` | 粗粒度枚举不够：web 可能不支持 tab |
| **事件降采样** | 扩展默认不收 token 增量 | `event/subscribe { kinds, coalesceMs }` | 跨网络收 `message/delta` 会痛；客户端自己决定增量与合并 |

---

## 5. 架构：会话归谁

| | **A：daemon 独占**（pi 的做法） | **A′：broker 在 TUI 进程里** | **B：serve 独立（不共享）** |
| --- | --- | --- | --- |
| 形态 | `pie serve` 持有会话，所有前端（含 TUI）都连它 | TUI 照旧持有 `Session`，另开 socket 给远程前端 | TUI 内嵌；另起 `serve` 服务**别的**会话 |
| 同一会话在多设备接续 | ✅ | ✅（**前提：TUI 开着**） | ❌ |
| TUI 改动 | ~450–550 行（见 §6） | **~150 行**（加一个 server 任务 + 7 个写操作经队列） | 0 |
| 新代码 | ~900–1250 行 | ~500–700 行 | ~700 行 |
| 两份实现风险 | 有（除非砍掉内嵌） | **无**（只有一条路） | 无 |
| 升级到 A | — | 协议/客户端已有，只搬 `Session` | — |

**建议**：先做 **A′** 验证手机/web 体验（成本 1/3），验证过了再决定是否升到 A。若升级，**不要保留「无 daemon 时内嵌」的 fallback** —— 那等于两份实现，长期负担远大于省的启动逻辑。

⚠ **会话锁**：现在**没有**跨进程锁，两个进程同时写会把 `session.jsonl` 写坏。daemon 化之后 `pie -s <同一个会话>` 必须**拒绝或排队** —— 这是必然要做的（不管选 A 还是 A′）。

---

## 6. TUI 侧改动量（实测，2026-12）

`App` 对 `Session` 的耦合**已收在两个 helper 里**，全清单 17 个点：

| 位置 | 现在 | 模式 A | 行数 |
| --- | --- | --- | --- |
| `with_session`（**3 个调用点**） | `try_lock` 同步读 | 读**本地缓存**（daemon 推 `session/state`） | ~60 |
| `with_session_mut`（**7 个调用点**） | `try_lock` 同步写 + 重生 `Snapshot` | 发请求，**回执里带新 state** | ~120 |
| `self.session.clone()` + `spawn` 跑 `aturn`（2 处） | TUI 里跑回合 | 发 `prompt` + 等 `turn/done` | **−40** |
| `self.session.lock().await.llm.clone()`（1 处） | 直接拿 `LlmClient`（模型列表 / 余额） | daemon 提供 `llm/models` / `llm/balance` | ~30 |
| `session_dir` 直读（1 处） | 从 `Session` 拿 | 从缓存 `SessionView.path` 拿 | ~10 |
| `Snapshot::capture(&Session)`（4 处） | 从 `Session` 构造 | 从缓存构造 | ~40 |
| **新增 `SessionClient`** | 无 | 请求/响应/事件 → 本地缓存 | ~250–350 |
| **渲染**（pane / status / input / palette / tabs / 画布） | — | **零改动** | **0** |

**TUI 合计：~450–550 行改写（净 +350~450）≈ `app.rs` 的 10%。** 比例上 **TUI : TUI 外 ≈ 1 : 2.5**。

### 6.1 三个不是行数的问题

1. **缓存一致性**：写操作现在是「改完立刻读到新值」，跨进程后是「等回执」。**做法：新 state 塞进每个回执**，客户端不额外请求 —— 漏一个就会出现「界面显示旧模型」这类 bug。
2. **别留内嵌 fallback**（见 §5）。
3. **事件量大**：TUI 现在订阅 `*`（含 delta）。跨边界必须能降采样，否则流式体验被协议拖慢。

---

## 7. 安全：**监听端口 = 按设计就是远程执行**

pie 是 YOLO（无沙箱、`bash` 全权）。一旦监听 TCP/WebSocket，能连上的人就能用你的机器和 API key。

- 默认**只绑 localhost**；
- 非 localhost 必须显式开 + **token**（或强制 SSH 隧道）；
- 移动端更现实的是**反向连接**（pie 主动连中继），不给电脑开入站端口。

这条是「能不能做成 daemon」的前置条件，不是以后再说。

---

## 8. 落地顺序（等触发条件命中后）

| 步 | 内容 | 为什么这个次序 |
| --- | --- | --- |
| 1 | **`UiBackend` 收敛**：把 `log` 里那几个 UI 语义 + 结构化 UI 合成**一条**通道，并给 `ask` 留位置 | 多前端的唯一接缝是「谁显示 UI」 |
| 2 | **协议骨架**：JSON-RPC 2.0 类型 + 传输无关 + `ui/hello` 能力协商 + `event/subscribe` 降采样 | 先把契约形状定死，再写实现 |
| 3 | **A′**（broker 在 TUI）+ 一个 web 极简页 | 最便宜的第一个非 TUI 客户端 |
| 4 | 评估是否升到 A | 那时只需把 `Session` 搬进独立 daemon |

---

## 9. 待定

1. **模式 A vs A′** —— 需求是「同一会话在多设备间接续」还是「手机/网页开自己的会话」？
2. 是否保留「无 daemon 时内嵌」（**建议不**）。
3. 方法集清单（先按 §2.3 的四组给，逐条过红线 2）。
4. 事件降采样的默认粒度（`coalesceMs` 默认值 / 哪些事件默认不推）。
5. `clear_queue` 需要先给 `inbox` 加「取回待发消息」的能力（见 §3）。

</details>
