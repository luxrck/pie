# `hub`：跨 agent 的共享状态与通信

> **状态**：三个工具已落地（`src/tools/hub/`），读端也已闭环（`drain_inbox` 读 `inbox.jsonl`）。

## 0. 一句话

三个工具、一个库、两种语义 —— **推的要点对点且小，拉的可以大**。

| 工具 | 语义 | 方向 | 谁消费 | 对应传统形态 |
| --- | --- | --- | --- | --- |
| `board` | 共享事实（约定 / 已知坑 / 结论），同 key 覆盖，每条带单调 `seq` | **pull** | agent 主动 `get` / `list` / `list since=` | BBS / 维基 |
| `mail` | 点对点指令，追加到目标会话的 `inbox.jsonl` | **push** | pie 的 `drain_inbox`（回合边界） | 邮件 |
| `task` | 派一个 subagent（独立 `pie` 子进程）并管理它 | — | 父 agent 用 `list` / `status` / `wait` | — |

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
pie "..." --tools "hub"                      # 协作三件（board / mail / task）
pie "..." --tools "core,hub"                 # 核心四件 + 协作三件（= 全部）
pie "..." --tools "core,mail"                # 只给点对点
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

// mail
{"action":"send","to":"t-0013","text":"别改 tests，只补边界"}
```

`mail` 的 `to`：会话 id（走 `storage.session_dir`）/ 绝对路径 / 含 `/` 的相对路径（相对 cwd）。

## 4. 上限与纪律

| 项 | 上限 | 为什么 |
| --- | --- | --- |
| `board` value | 4 KiB | 黑板是“事实”，不是仓库：长内容写文件，板上放路径 |
| `board` `list` 一次回 | 50 条 | 再多就只报总数（列表是索引，不是全文） |
| `mail` 正文 | 2 KiB | 留足 JSON 转义余量后仍 < 4 KiB ⇒ `O_APPEND` 单次写入是原子的 |
| `mail` 的 `hops` | 字段预留（默认 0） | 将来防“互相通知”风暴 |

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
- 防御：一次最多读 1 MiB（`mail` 单条 ≤ 2 KiB，这里只是兜底）。

所以 `mail` 现在是**闭环**的：投递 → 目标会话的下一个回合边界生效。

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
| `spawn` | `pie <prompt> -s <dir> --mode json`（任务描述是**位置参数**），**立刻返回 id**（不阻塞回合） |
| `list` | 手上所有 task：`id / state / time / src / what`（最后一列是任务的一行摘要） |
| `status` | **现在什么样**（不阻塞）：state / 耗时 / mode / 任务 / 进度；已结束则附最终答复 + usage |
| `send` | 往它的 `inbox.jsonl` 递一句话（下一个回合边界变成一条 user 消息） |
| `wait` | **等下一步**：`once` = 等退出（返回答案 + usage）；`resident` = 等下一轮回答 |
| `cancel` | `killpg` 整个进程组 |

**`wait` 与 `status` 的分工**：同一份内容（state / 进度 / 答复 / usage），一个**等**一个**不等**。
所以 `wait` 超时的时候也会把进度带上（省一次往返），`status` 对已结束的 task 也会给出最终答复。

### 5.1 两种生命周期：`once`（默认）/ `resident`

```jsonc
{"action":"spawn","prompt":"盯一下 t-0013","mode":"resident","tools":"core,mail"}
```

| | `once` | `resident`（`pie --resident`） |
| --- | --- | --- |
| 跑完首轮 | 退出 | **不退出**，等 `inbox` 消息继续跑 |
| `wait` | 等进程退出（答案 + usage；**默认不限时**） | 等**下一轮回答**（基线 = 调用时最后一条 assistant；**默认 600s**，idle 则回“现在 idle”） |
| `status` | 进度（已结束则带答复） | 进度（每轮回答落轨迹） |
| 停 | 自然结束 | `cancel` |

常驻的 `wait` **必须有界**（默认 `RESIDENT_WAIT_SECS = 600`）：它等的是“一次变化”，
而一个 idle 的常驻 agent 永远不会自己动 —— 不限时就会把调用方挂到死。

**谁给它发 “user message”**：任何能写 `<会话目录>/inbox.jsonl` 的东西 —— 父 agent 的
`task send`、`mail`、TUI 里的 `/task send`、外部脚本。它在回合边界读进来，和人工打字进入的
效果一样。**输出**也不需要新协议：每轮回答落 `session.jsonl`，订阅方 tail 或 `/task follow`。

⚠ 常驻的真实代价是**上下文会一直长**（靠 `[compaction]` 兜）；要它长期记住事实，让它写 `board`。

### 5.2 账本（`custom{runtime}`）

子进程启动时**自己**写（父不写子目录）：`pid` / `started` / `mode` / `prompt` / `tools` ——
所以父重启后 `list` 仍能显示“谁在干什么”。`prompt` 存完整（列表显示时截断）。

- **子会话目录**默认 `<当前会话目录>/children/<name>`（与 `Pie::fork_named` 同一形状）→
  事后 `pie -r <目录>` 能接管；
- **父重启后照样能管**（`list` / `status` / `wait` / `cancel` 都会从磁盘恢复）：账本**不是**父的内存表，
  而是子会话目录里的两样东西 —— `session.jsonl` 的 `custom{runtime}`（pid / started）与
  `.running` 的**租约锁**（子进程持独占锁到退出，内核保证 SIGKILL 也释放）。
  → **判活只看锁，不看 pid**（pid 会被系统复用；`cancel` 前必须先确认锁在，否则可能误杀）；
  → `wait` 的结果也从 `session.jsonl` 的最后一条 assistant 读回来，不依赖父的管道；
- **递话**：`task send id=<id> text=…`（写它的 `inbox.jsonl` → 子进程的 `drain_inbox_file`）；
  `mail to=<id>` 是同一个底层（面向“给任意会话发消息”）。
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
  - ⚠ 子 agent 也可以用 `mail to=<父>` 主动汇报，但**父正在 `wait` 时回合被占**，
    消息要等它下一个回合边界才生效 —— 所以“父看进度”首选 `status` / 黑板。

### 5.3 TUI 里的 `/task`：代码表 + **模型渲染**

`/task` 是热键，**不经过主 agent 的回合**（所以回合跑着的时候照样能用）：

| 命令 | 内容 |
| --- | --- |
| `/task` | 只列**还在跑**的；优先显示**模型渲染**的 markdown 表，没有就退回代码表 |
| `/task all` | 全部（含已结束），纯代码表 |
| `/task info <id>` | 单个详情（含它的最终答复） |
| `/task follow <id>` | 实时 tail 它的轨迹 |
| `/task cancel [<id>]` | 无参 = 杀掉所有在跑的 |
| `/task <prompt>` | 手动 spawn |
| 面板开着时按 `R` | 强制重渲模型视图（TTL 内也重来） |

`time` 列是「**一共花了多久**」：在跑的 = `now - started`，已结束的 = **`ended - started`**（定住）。
磁盘恢复出来的 task 拿 `session.jsonl` 的 mtime 当结束时刻（子进程最后一次写轨迹≈退出）。

**模型视图怎么来**（一次模型调用，`/task` 按 TTL 缓存 10s；过期时先画旧表再后台刷新）：

1. pie **先算好事实**：每行 `{id, state, time, task, status}` —— `state` 靠 `.running` 的租约锁判定，
   `status` 来自黑板上的 `status.<id>`（见 §4.2）；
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

**已接**：`drain_inbox` 读 `inbox.jsonl`（见 §4.1）—— `mail` 不只投递，已经被消费。

**未做（都不在 pie 里）**：

1. **索引注入**属于调用方（编排层的 `brief()`）：`board list tag=…` 就是那个摘要，在 brief 里
   调一次即可。pie 核心不该为“黑板有没有东西”去读库 —— hub 默认不装，没板子时那句话是噪声。
2. **ownership**（`env.*` 只 lead 能写）住在编排层：pie 不该懂“lead”这个角色。工具侧只保证
   upsert 原子与同 key 覆盖，不做角色判断。
