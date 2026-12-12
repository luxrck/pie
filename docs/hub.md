# `hub`：跨 agent 的共享状态与通信

> **状态**：三个工具已落地（`src/tools/hub/`），读端也已闭环（`drain_inbox` 读 `inbox.jsonl`）。

## 0. 一句话

两个工具、一个库、两种语义 —— **推的要点对点且小，拉的可以大**。

| 工具 | 语义 | 方向 | 谁消费 | 对应传统形态 |
| --- | --- | --- | --- | --- |
| `board` | 共享事实（约定 / 已知坑 / 结论），同 key 覆盖，每条带单调 `seq` | **pull** | agent 主动 `get` / `list` / `list since=` | BBS / 维基 |
| `task` | 派一个 subagent（独立 `pie` 子进程）并管理它；`send` 也能给 `lead` / 兄弟 / 任意会话递话 | **push**（`send`） | 父 agent 用 `list` / `status` / `wait`；目标会话的 `drain_inbox` | — |

> **`mail` 已并入 `task send`（2026-12-08）**：两者原本各自实现寻址（`mail` 还不认识 `lead`
> 与兄弟，`task send` 又只认自己管辖的 task），投递却是同一份 `inbox::deliver_to_file`。
> 现在寻址与投递各只有一份（`inbox::resolve` / `inbox::send`），工具面少一个：
> `task send ids=[<task id | lead | 兄弟名 | 会话 id | 路径>] text=…`。

**为什么不做「聊天室」**：广播 = 每个 agent 的上下文都塞进所有人的话 → token 翻几倍，
而且 agent 之间互相模仿会让产出**趋同**（合成数据最怕这个）。共享信息用“事实 + 按需读”，
不用“消息 + 全量推”。

**为什么没有「公告 / 事件流」**：那个工具（`announce`，append-only + 每 agent cursor）曾经在，
但**没有任何消费者** —— 它是 pull 的，却要求 agent 记得去读；而它折叠时还会说“用 board 取完整事实”，
而那些被折叠的条目并不在 board 里。现在「**变了什么**」由 `board list since=<上次的 seq>` 回答
（同一条 upsert 也是变化，所以“同一个键改了值”同样能被看见），
“某个 agent 发生过什么”由它自己的 `session.jsonl` 回答。少一张表、少一个模型要选的东西。

## 1. 怎么开

**默认不装**（不是每个会话都需要协作能力）。四个工具是一个**组**，与 `core` 同形：

```bash
pie "..." --tools "hub"                      # 协作两件（board / task）
pie "..." --tools "core,hub"                 # 核心四件 + 协作两件（= 全部）
pie "..." --tools "core,task"                # 只给派活/递话
pie "..." --tools "core,board,task"          # 逐个点名
```

组名在 token 级处理（`"hub"` 不会被当成 shell 子命令）；未点名的不会出现
（有测试钉住：`hub_tools_are_opt_in_via_spec` 与 `tools_from_spec_selects_and_restricts` 里的
`hub` / `core,hub` 断言）。

## 2. 存储：redb

**作用域根**下的 `hub.db` —— 有 workspace 就是 `<ws>/.pie/hub.db`（子目录共用），没有则按作用域根规则；可用私有参数 `_db` 覆盖。选 redb 而不是 SQLite：**纯 Rust、零 C 依赖**、
单文件、ACID。⚠ **redb 5 不支持多进程同时打开**：`Database` 一打开就持有整文件的排他锁，直到
`drop`。所以“几个 pie 进程共用一个黑板”不是靠共享句柄，而是**一次工具调用 = 一次开-用-关**
（持锁窗口毫秒级）+ 短重试（40 × 25ms）。
→ 别再按路径缓存 `Database`：那样谁先开过谁就占着锁到进程退出，**十个 subagent 里只有先开的
那个能用黑板**（2026-12-05 实测：10 个里 6 个写进、4 个一次都没成，报
`Database already open. Cannot acquire lock.`）。

- **进程内**：同一个库文件只能有一个 `Database`（redb 5.0 第二次 `create` 会报
  `Database already open`），所以 `hub::db::open` 按路径缓存 `Arc<Database>`；
- **跨进程**：由 redb 自己用文件锁协调，我们不管；
- 两张表：`board`（key → JSON，含 `seq`）、`meta`（`board_seq`，序号来源）。
  老库里可能还留着 `announce` / `cursor`（那个工具已删）：不读不写，redb 不会因此报错。

## 3. 三个工具的参数

```jsonc
// board
{"action":"put","key":"fixtures.no-network","value":"所有 HTTP 必须 mock","tags":["fixtures"]}
// → ok: fixtures.no-network (#7)

{"action":"get","key":"fixtures.no-network"}
{"action":"list","tags":["fixtures"]}          // 现在的事实

{"action":"list","since":7}                    // 变了什么（#7 之后的写入/改动）
// → [2 条新条目 · 现在到 #9]
//    env.pytest — …  (by t-0003)
//    fixtures.no-network — …  (by lead)

// task send（递话；原来那个 `mail` 就是它）
{"action":"send","to":"t-0013","text":"别改 tests，只补边界"}
{"action":"send","id":"lead","text":"我修好了 3 条"}          // 子 → 父
{"action":"send","id":"c04","text":"c05 我占了，你别动"}      // 兄弟
```

`send` 的 `id` 四档解析（全仓只有一份：`inbox::resolve`）：
`lead`（父会话）→ `<树根>/children/<名>`（兄弟）→ `<sessions 根>/<会话 id>` → **看起来像路径才**当路径。
纯名字**绝不**被当成相对路径（否则 cwd 里有同名目录就会静默误投）。

## 4. 上限与纪律

| 项 | 上限 | 为什么 |
| --- | --- | --- |
| `board` value | 4 KiB | 黑板是“事实”，不是仓库：长内容写文件，板上放路径 |
| `board` `list` 一次回 | 50 条 | 再多就只报总数（列表是索引，不是全文） |
| `task send` 正文 | 2 KiB | 留足 JSON 转义余量后仍 < 4 KiB ⇒ `O_APPEND` 单次写入是原子的 |
| `inbox.jsonl` 的 `hops` | 字段预留（默认 0） | 将来防“互相通知”风暴 |

`list since=` 的水位由**调用方自己记**（`put` 会回 `#seq`，`list since=` 的首行给新水位）——
pie 不替你存“读到哪了”，因为那属于调度层的账（一个 agent 一个 cursor，或编排层一份全局的）。

## 4.1 读端：`drain_inbox` 怎么消费这个文件

`Session::drain_inbox`（每步开头）在 drain 完内存收件箱后，再读一次
`<会话目录>/inbox.jsonl` 的新增量：

- **只消费以 `\n` 结尾的完整行**：写方 `O_APPEND` 的单次写入是原子的，但读方可能正好洽在
  一次写的中途（跨进程没锁）—— 半行留着下次再读；
- **偏移记在 `<会话目录>/inbox.pos`**，消息真的进了历史才推进（写失败宁可下次重复消费，
  不能丢）；
- 一行非 UTF-8 / 非 JSON / 缺 `text` **跳过并告警**（pos 照旧前进，不让一行垃圾卡住信箱）；
- 变成的是一条**带 `source` 的 user 消息**（`source.session` = 发送方会话 id）；
  与内存收件箱**同一套语义**（回合边界生效、agent 之间的话不计轮次）；
- 防御：一次最多读 1 MiB（一条投递 ≤ 2 KiB，这里只是兜底）。

所以递话现在是**闭环**的：投递 → 目标会话的下一个回合边界生效。

## 4.2 白板：`status.*` 前缀

**不另做工具** —— 白板就是黑板的一个前缀约定：

```jsonc
// 写（agent 自己 / 编排器每 N 秒 upsert 一次）
{"action":"put","key":"status.t-0013",
 "value":"{\"stage\":\"solution\",\"state\":\"running\",\"tok\":12000}",
 "tags":["status"]}

// 读（监控面板）
{"action":"list","prefix":"status."}
```

- **谁写**：agent 自己（“我到 solution 了”）、或编排器（统一的进度）；
- **谁读**：监控面板 —— 一个文件都不用引入，直接 `board list prefix="status."`；
- **为什么不内建 `status` 工具**：看板长什么形状（哪些字段、多久刷一次）属于**编排层**；
  pie 只提供“按前缀取”这个能力（`prefix`，与 `tags` 可叠加）。

## 5. `task`：派 subagent

与 hub 配套的可选工具（`--tools "core,hub"` 或 `"core,task"`）：起一个**独立的 `pie` 子进程**跑任务，
再用句柄管它。

| action | 干什么 |
| --- | --- |
| `spawn` | `pie <text> -s <dir> --mode json`（任务描述是**位置参数**），**立刻返回 id**（不阻塞回合）。池子满了就**排队** |
| `list` | 手上所有 task：第一行是池子（`在跑/上限 · 排队 · 共几条`），下面 `id / state / time / src / what` |
| `status` | **现在什么样**（不阻塞）：state / 耗时 / mode / 任务 / 进度；已结束则附最终答复 + usage |
| `send` | 往它的 `inbox.jsonl` 递一句话（下一个回合边界变成一条 user 消息）；`ids` 多个 = **每个都递一份** |
| `wait` | **等下一步**：`once` = 等退出（返回答案 + usage）；`resident` = 等下一轮回答。目标只看 `ids`（空 = 手上任意一条）；多个目标默认“谁先到位先说谁”，`all: true` 则等全部 |
| `cancel` | **打断当前回合**（SIGINT）：进程不退，可继续 `send`；**排队中的 = 出队**。`ids` 多个 = 逐个打断 |
| `exit` | **结束进程**（SIGKILL）；排队中的 = 出队。`ids` 多个 = 逐个收摊 |

`action` 在 schema 里是**枚举**（六个值之一），`mode` 也是（`once` / `resident`）—— 拼错在参数
校验阶段就被拒，不再等运行时。

`text` 只有一个：`spawn` 时是**初始任务描述**（子 agent 的第一条 user 消息），`send` 时是递给
**已经在跑**的会话的下一句话（下一个 step 边界插进去）。两者不是两个字段 —— 同一段文本，一进一出。

**`wait` 与 `status` 的分工**：同一份内容（state / 进度 / 答复 / usage），一个**等**一个**不等**。
所以 `wait` 超时的时候也会把进度带上（省一次往返），`status` 对已结束的 task 也会给出最终答复。

**`wait` 的四种目标形状**（只认 `ids`：给 `wait` 带 `id` 会直接报错，不会默默退化成“等任意一条”）：

| 给的参数 | 等什么 | 超时/全错时 |
| --- | --- | --- |
| `ids` 不给（或空） | 手上**任意一条**到下一步（等的是“变化”） | 超时带进度；手上没 task 直接报错 |
| `ids: ["x"]` | 就等 `x` | 超时带进度 |
| `ids: ["x","y"]` | 这**几个里**先到的那一条（已经到位的立即返回） | 一个都不存在就报“没有这些 task”；全没过就逐条带进度 |
| `ids: […]` + `all: true` | **全部**到齐 | **不是失败**：返回“已完成 N/M + 还没到”两段，可以接着 `wait` 剩下那几条 |

### 5.0 池子：`[tools.task] _max_workers`（默认 8）
满了**排队，不失败**：对调用方（多半是模型）来说，排队的代价是时间（而且能取消），失败的代价是
**一个回合**去参悟“我是不是该重试” —— 资源保护不该变成 prompt 里的调度逻辑。

```jsonc
{"action":"spawn","text":"修 by-extension-hard-03","name":"c03","tools":"read,edit,writ,bash,odata"}
// → 有位置： "c03 started（pid 1234, once）→ …"
// → 满了：   "c03 queued（第 2 位；池子上限 8，现在有位置空出来就自动起）…"
```

- **排队项只在内存里**：不建目录、不经账本、**不花 token**。父进程重启后它们消失 —— 这是故意的：
  写进账本会留下一个“只有半个 runtime 记录”的目录，`scan()` 会把它当 succeeded/ended，列表就开始骗人。
- **有槽位就自己起来**：一条跑完（watcher）/ 被 `cancel` / spawn 之后都会 `pump()` 一次；FIFO 按
  入队序号（不是 id 字典序，`task-10` < `task-9`）。
- **`resident` 也占槽位**（它是活进程）；`cancel` 只打断这一轮，**不让位** —— 要收摊用 `exit`。
- **`wait ids=[<排队的>]` 也能等**：它会一直等到“起来 → 跑完”（同一个句柄）。
- 池子是**每个 agent 进程各自一份**（`Tasks` 住 `SessionState`）：子 agent 再 fan-out 不受父的上限约束；
  但**账本是整棵树一个目录**（`children/`），所以 `/task` 看得到别人的 task。

**worker pool 的标准用法**：`spawn` N 条（超了自然排队）→ 反复 `wait`（不给目标）逐条收 →
每条收完自然补位。不需要自己写重试循环，也不需要“按波 spawn”。

要盯住**特定几条**就用 `ids`：`wait ids=["a","b"]`（谁先好先说谁）、或 `all: true` 等两个都完。
`all` 超时不会失败，所以“等一批、但别被一条卡死的拖住”也不需要自己拼循环：

```jsonc
{"action":"wait","ids":["c03","c04","c05"],"all":true,"timeout_seconds":600}
// → 全到： “3 条都到下一步” + 每条的答复/usage
// → 超时： “等满 600s：2/3 条到齐” + 已完成的两段 + “还没到：c05”
```

### 5.0.1 角色：`agent=<名字>`（定义住 `<作用域根>/agents/*.md`）

`spawn` 可以点名一个 **agent 定义**（照 pi 的子 agent 形状，2026-12 加）：

```markdown
<!-- <ws>/.pie/agents/case-fixer.md —— frontmatter 就是 TOML；**文件名就是类型** -->
---
description = "修一条 case 到两门都过"        # 可选：写错名字时用它列可选项
tools = ["read", "edit", "writ", "bash", "odata_case"]   # 或 "read,bash"
model = "deepseek-flash"
memory = false
compaction = false
timeout_seconds = 900
---
你是修复者。先读 `eval/vet/solution/tests.*.error.log`…
```

```jsonc
{"action":"spawn","agent":"case-fixer","text":"<一段任务描述>","name":"c03",
 "workspace":"/abs/ws"}
```

怎么生效：

| 定义里的 | 变成 |
| --- | --- |
| **正文**（frontmatter 之后的部分） | 写 `<子会话>/agent-system.md`（`0600`）→ `--append-system-prompt <文件>` |
| `tools` | `--tools …`（**不是**配置键，而是这个子 agent 的工具装载表；调用方显式给 `tools` 就听调用方的） |
| **其它每一个键** | **配置覆盖**：子进程的 `config.toml` = **父会话的生效配置** + 这些差异 → `-c <文件>` |

### 配置：默认继承父会话，frontmatter 只放差异

子 agent **默认继承父的生效配置**（包括 `-m` / `-t` / `--no-memory` / `-c` 这类**命令行覆盖**，
不只是配置文件里的值）。实现方式是：父把自己那份配置序列化成 TOML，叠上 frontmatter 的覆盖，
写进 `<子会话>/config.toml`（`0600`），子进程用 `-c <文件>` 读。

所以 frontmatter 里可以写**任意合法配置键**，不只是 `memory` / `compaction`：

```markdown
---
tools = ["read", "edit", "writ", "bash", "odata_case"]
model = "deepseek-flash"
memory = false               # MEMORY.md / 全局记忆不进提示词
compaction = false           # 整块不压
timeout_seconds = 600
max_retries = 2

[compaction]                 # 表 / 点号都是 TOML 原生写法
auto = false

[config.tools.task]          # 键名跟保留键 `tools` 撞了 → 写进 [config]
_max_workers = 2
---
```

三条规矩：

1. **frontmatter 是 TOML**（与 `config.toml` 同一套语言）：值有类型，字符串**必须加引号**
   （`model = "fast-1"`，不再是 YAML 那种裸写）。
   **类型 = 文件名主干**（`agents/case-fixer.md` → `agent = "case-fixer"`）：文件里写 `name` 会被
   **忽略并告警**（一处真相；要换名字就改文件名）。保留键只剩两个：`description`（可选，纯说明，
   唯一用途是写错名字时报错里列出它）/ `tools`（工具装载表，只能是字符串或字符串数组）——
   要配 `[tools.<name>]` 就写 `[config.tools.<name>]`（`[config]` 是显式覆盖表，同名时顶层优先）。
2. **写错的键不会静默失效**：合并后先反序列化一次（类型不对 → `spawn` 直接失败，报
   “agent 定义的配置覆盖不合法”），再跟“反序列化回去的生效配置”比对 —— 对不上的键
   （`Config` 没有 `deny_unknown_fields`）报警。
3. **append 不是 replace**：子 agent 仍然看到它自己那套 `SYSTEM.md` / `AGENTS.md`（域知识、红线），
   角色只是叠在上面的一段 —— 替换整份提示要靠 CLI 的 `--system-prompt`，工具里没这个口子。

另外两条：

- **名字不存在就报错并列出可选项**，绝不静默跑成一个没角色的 agent（那种错最难查）。
- **查找顺序**：`<作用域根>/agents/<类型>.md`（优先）→ `<全局根>/agents/<类型>.md`（兜底），与
  `extensions/` 一致。**按路径直取，不扫目录** —— 类型就是文件名，扫一遍只会把每个文件都解析一遍；
  只有在“类型写错”要列可选项时才扫目录。
人手跑也能用同名 CLI 开关：`--memory` / `--no-memory`、`--compaction` / `--no-compaction`
（它们改的是**父自己的**配置，所以子孙自然继承）。一次性的子 agent 通常记忆与压缩都关 ——
开着只是烧 token。

### 5.1 两种生命周期：`once`（默认）/ `resident`

```jsonc
{"action":"spawn","text":"盯一下 t-0013","mode":"resident","tools":"core,task"}
```

| | `once` | `resident`（`pie --resident`） |
| --- | --- | --- |
| 跑完首轮 | 退出 | **不退出**，等 `inbox` 消息继续跑 |
| `wait` | 等进程退出（答案 + usage；**默认不限时**） | 等**下一轮回答**（基线 = 调用时最后一条 assistant；**默认 600s**，idle 则回“现在 idle”） |
| `status` | 进度（已结束则带答复） | 进度（每轮回答落轨迹） |
| 停一轮 | 自然结束 | `cancel`（进程还在）/ `exit`（SIGKILL） |

常驻的 `wait` **必须有界**（默认 `RESIDENT_WAIT_SECS = 600`）：它等的是“一次变化”，
而一个 idle 的常驻 agent 永远不会自己动 —— 不限时就会把调用方挂到死。

**谁给它发 “user message”**：任何能写 `<会话目录>/inbox.jsonl` 的东西 —— 父 agent 的
`task send`、TUI 里的 `/task send`、外部脚本。它在回合边界读进来，和人工打字进入的
效果一样。**输出**也不需要新协议：每轮回答落 `session.jsonl`，订阅方 tail 或 `/tab task:<id>`。

⚠ 常驻的真实代价是**上下文会一直长**（靠 `[compaction]` 兜）；要它长期记住事实，让它写 `board`。

### 5.2 账本（`custom{runtime}`）

子进程启动时**自己**写（父不写子目录）：`pid` / `started` / `mode` / `prompt` / `tools` ——
所以父重启后 `list` 仍能显示“谁在干什么”。`prompt` 存完整（列表显示时截断）。

- **子会话目录**默认 `<当前会话目录>/children/<name>`（与 `Pie::fork(.., Name::Id(..))` 同一形状）→
  事后 `pie -s <目录>` 能接管；
- **默认名 = `<agent 或 task>-<prompt 的 hash 前 8 位>`**（不再用 `task-1` 这种序号）：
  同一个 prompt 重跑 = 同名 → 旧会话归档；只有撞上**活着的**同名才加 `-2`。
- **同名重建 = 换一个新会话**：`name` 复用（上一条已结束）时，旧目录会被挪到
  `<children>/.prev/<名字>-<戳>/`，新那条从**干净历史**开始。为什么不直接复用目录：`-s <目录>`
  的语义是“已存在就**载入**”，不挪的话新 agent 会接着旧 agent 的历史说下去（上下文污染，
  `wait` 甚至可能读到旧答复）。归档目录不在 `list` 里（它没有 `session.jsonl`），但还能 `read` /
  `pie -s` 打开；
- **父重启后照样能管**（`list` / `status` / `wait` / `cancel` 都会从磁盘恢复）：账本**不是**父的内存表，
  而是子会话目录里的两样东西 —— `session.jsonl` 的 `custom{runtime}`（pid / started）与
  `.running` 的**租约锁**（子进程持独占锁到退出，内核保证 SIGKILL 也释放）。
  → **判活只看锁，不看 pid**（pid 会被系统复用；`cancel` / `exit` 前必须先确认锁在，否则可能误杀）；
  → `wait` 的结果也从 `session.jsonl` 的最后一条 assistant 读回来，不依赖父的管道；
- **递话**：`task send ids=["<id>"] text=…`（写它的 `inbox.jsonl` → 子进程的 `drain_inbox_file`）；
  `task send ids=[<lead|兄弟|会话 id|路径>]` 走的是同一份底层（`inbox::send`）。
- **子进程不随父退出而死**（没有 `kill_on_drop`）：父被打断时让它跑完、自己落盘更安全；
- ⚠ **坑**：设进程组别用 `tools::grouped()` —— 它带 `dup2(1, 2)`（把 stderr 并进 stdout，
  那是给 `bash` 用的），`--mode json` 的那一行就被污染了。用 `process_group(0)`。
- 出参只取 stdout 的**最后一行非空行**（`{"answer","session","turns","usage"}`）；
  失败时正文带 stderr 的尾巴（截断 500 字）。
- **进度分两档**：
  - **被动**（不需要子 agent 配合）：`task status id=…` 读 `<子会话>/session.jsonl` 的尾巴
    —— 最后一条 assistant 的工具调用 + 它说的话；
  - **主动**（结构化）：子 agent 自己 `board put key="status.<自己的 id>" value='{…}' tags=["status"]`，
    监控面板用 `board list prefix="status."` 收。这要求 spawn 时把 `board` 放进 `--tools`，
    并在 prompt 里约定什么时候写（pie 不猜）。
  - ⚠ 子 agent 也可以用 `task send ids=["lead"]` 主动汇报，但**父正在 `wait` 时回合被占**，
    消息要等它下一个回合边界才生效 —— 所以“父看进度”首选 `status` / 黑板。

### 5.3 TUI 里的 `/task`：代码表 + **模型渲染**

`/task` 是热键，**不经过主 agent 的回合**（所以回合跑着的时候照样能用）：

**agent 级四条命令**（`src/tui/agents.rs` 一份解析：`main` / 绝对 `/会话/a1` / 相对当前 tab / glob）：

| 命令 | 内容 |
| --- | --- |
| `/info [id]` | 当前 tab 的 agent（对话 tab = `main`）／指定 agent：mode、状态、目录、任务、答复、usage、**它的子 agent**、出站待读条数 |
| `/cancel [id]` | **打断当前回合**（SIGINT）：进程不退，可继续 `/send`；对话 tab 上 = 打断主回合（= Esc） |
| `/exit [id]` | 无参 = 退出 pie；带 id = **结束**那些 agent（SIGKILL） |
| `/send <id> <text>` | 给一个 agent 递一句话（单发；命中多条就拒） |

**任务面板命令**（`/task`）：

| 命令 | 内容 |
| --- | --- |
| `/task` | 只列**还在跑**的；优先显示**模型渲染**的 markdown 表，没有就退回代码表 |
| `/task all` | 全部（含已结束），纯代码表 |
| `/tab <agent-id>` | 实时 tail 它的轨迹（回车 = 给它递话，画面板区待读）；短名/全名都认 |
| `/task [key=value …] <文本>` | **起一个 subagent**（不经过模型）；开头可带 **`agent=` / `tools=` / `name=` / `mode=`** 四个旋钮，剩下的整行是任务描述。**别的 key（如 `per=`）不是旋钮** —— 留在正文里，但会弹一条 toast 提醒 |

**`/tab` 的 key 就是名字本身**（2026-12-09）：agent 用它的 id（`c03` 或 `chat-1/c03`），
扩展用 `<owner>/<id>`（`ui::key` 拼的就是这个）。没有 `/tab chat`、也没有 `/tab close`
（视图没有要销毁的状态；回对话就是 `Esc`）。

**tab 的正文与主界面是同一份实现**（2026-12-09，`Transcript`）：折行、滚动、滚动条、拖选复制
只有一份代码，所以扩展推的 tab 也能折行/滚动/拖选。tab 之间只差“内容从哪来”：
agent tab 跟一个子会话的 `session.jsonl`，扩展 tab 由 `ui.tab-push` 整份替换。

**`Esc` 在 tab 里只有一个意思：退出**（2026-12-10 改回单步）。tab 是**只读窗口**（收掉不丢任何东西），
所以退出不该以“打断里面那个 agent 这一轮”为代价 —— 那是不可逆的，也不是导航该干的事。
要停它：`/cancel`（空参 = 当前 tab 的那个）/ `task cancel ids=[…]`；“有活就先停”**不再是**退出的第一步。
（旧行为的两步已删：它还会因为孩子写下的**取消收尾**把 `stopped` 标记清掉而变成三下。）
tab 里的输入框提示**与主界面一致**（不另造一套键位提示）。**`/tab off` 已删**：退出只走 `Esc`。

> `/task` **只管「列」和「创建」**：查/停/递话/跟轨迹分别在 `/info` `/cancel` `/exit` `/send` `/tab task:<id>`（2026-12-09 收口，子命令已删）。
| 面板开着时按 `R` | 强制重渲模型视图（TTL 内也重来） |

`time` 列是「**一共花了多久**」：在跑的 = `now - started`，已结束的 = **`ended - started`**（定住）。
磁盘恢复出来的 task 拿 `session.jsonl` 的 mtime 当结束时刻（子进程最后一次写轨迹≈退出）。
**排队中的是 `0`**（它一秒都没花过，也没花 token）。

**模型视图怎么来**（一次模型调用，`/task` 按 TTL 缓存 10s；过期时先画旧表再后台刷新）：

1. pie **先算好事实**：每行 `{id, state, time, task, status}` —— `state` 靠 `.running` 的租约锁判定，
   `status` 来自黑板上的 `status.<id>`（见 §4.2）；排队中的行 `state = queued`、`time = 0`；
2. 起一个**独立子进程**（`--tools ""`，纯排版、零工具）把这份 JSON 渲染成 markdown；
3. 面板用 `tui-markdown` 渲染它 —— **表格会按终端宽度折列**，列宽/对齐都不用约定。

**形态由配置 `[tui.task] render_prompt` 定，不限表格**：这是**界面呈现**的事，不该往
`SYSTEM.md` 里塞（那是 agent 的 system prompt，每个干活的 agent 都会背上它，还得猜是哪一节）。
它就是一段字符串，写在项目的 `.pie/config.toml` 里（跟其它项目配置一起）：

```toml
[tui.task]
# 留空 / 不写 = 内置默认（三列 `id | state | time` + `status` 的键）
render_prompt = """
形态：按两行写，不要表格。
第一行「在跑：<id 列表>」，第二行「已结束：<数量>」。
"""

# 也可以完全接管：写了 `{{data}}` 就只做占位替换，pie 不再加任何话
# render_prompt = """只把这份数据照原样缩成一行：{{data}}"""
```

两个样例（都写在 `render_prompt` 里）：表格 / 分组列表：

```toml
# 表格
render_prompt = """
只输出一张 markdown 表格：固定三列 `id | state | time`，后面接 `status` 里出现过的键
（stage → step → 其他）；一格 ≤ 12 字符，`status` 为 null 写 `—`。
"""

# 非表格：分组列表
render_prompt = """
- 在跑的每条一行：`id  时间  status 的键值  —— task`，超过 8 条只列前 8 + “还有 N 条”；
- 已结束的压成一行：`已结束（3）：a 45s · b 44s · c 46s`；
- 只输出这些内容，不要解释。
"""
```

数据形状（`rows_json` 给的，固定）：`[{id, state, time, task, status}]` —— `state` 是
`running` / `ended` / `done` / `failed` / `cancelled`，`status` 是那个 task 自己写在黑板上的
`status.<id>`（可能是 null）。

⚠ **事实不能让 guest 自己算**：判断“还活着吗”要拿 `.running` 的文件锁，而 `flock(1)` 在 macOS
上根本不存在 —— 实测让子进程自己查会把在跑的 task 判成没在跑。所以 pie 先算、模型只排版，
子进程连工具都不给。

失败/超时（45s）时：保留上一次的模型视图（面板上补一行原因），从没有过就退回代码表。

## 6. 已接 / 未做

**已接**：`drain_inbox` 读 `inbox.jsonl`（见 §4.1）—— 递话不只投递，已经被消费。

**未做（都不在 pie 里）**：

1. **索引注入**属于调用方（编排层的 `brief()`）：`board list tag=…` 就是那个摘要，在 brief 里
   调一次即可。pie 核心不该为“黑板有没有东西”去读库 —— hub 默认不装，没板子时那句话是噪声。
2. **ownership**（`env.*` 只 lead 能写）住在编排层：pie 不该懂“lead”这个角色。工具侧只保证
   upsert 原子与同 key 覆盖，不做角色判断。
