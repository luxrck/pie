# `hub`：跨 agent 的共享状态与通信

> **状态**：三个工具已落地（`src/tools/hub/`）；**读端还差一半** —— `mail` 只负责投递，
> 消费端（pie 的 `drain_inbox` 读 `inbox.jsonl`）**还没接**，见文末「未做」。

## 0. 一句话

三个工具、一个库、三种语义 —— **推的要少而准，拉的可以大**。

| 工具 | 语义 | 方向 | 谁消费 | 对应传统形态 |
| --- | --- | --- | --- | --- |
| `board` | 共享事实（约定 / 已知坑 / 结论），同 key 覆盖 | **pull** | agent 主动 `get` / `list` | BBS / 维基 |
| `announce` | 公告（append，topic 过滤，cursor 推进） | push（合并成一句） | agent 主动 `read` | 邮件列表（digest） |
| `mail` | 点对点指令，追加到目标会话的 `inbox.jsonl` | push | pie 的 `drain_inbox`（回合边界） | 邮件 |

**为什么不做「聊天室」**：广播 = 每个 agent 的上下文都塞进所有人的话 → token 翻几倍，
而且 agent 之间互相模仿会让产出**趋同**（合成数据最怕这个）。共享信息用“事实 + 按需读”，
不用“消息 + 全量推”。

## 1. 怎么开

**默认不装**（不是每个会话都需要共享能力）。点名才加：

```bash
pie -p "..." --tools "builtin,board,announce,mail"
pie -p "..." --tools "read,edit,writ,bash,mail"     # 只给点对点
```

未点名的不会出现（有测试钉住：`hub_tools_are_opt_in_via_spec`）。

## 2. 存储：redb

`<cwd>/.pie/hub.db`（可用私有参数 `_db` 覆盖）。选 redb 而不是 SQLite：**纯 Rust、零 C 依赖**、
单文件、ACID，且官方声明支持**多进程访问同一个库**（单写或多写）。

- **进程内**：同一个库文件只能有一个 `Database`（redb 5.0 第二次 `create` 会报
  `Database already open`），所以 `hub::db::open` 按路径缓存 `Arc<Database>`；
- **跨进程**：由 redb 自己用文件锁协调，我们不管；
- 四张表：`board`（key → JSON）、`announce`（自增序号 → JSON）、`cursor`（`<agent>:<feed>` → 序号）、
  `meta`（`announce_seq`）。

## 3. 三个工具的参数

```jsonc
// board
{"action":"put","key":"fixtures.no-network","value":"所有 HTTP 必须 mock","tags":["fixtures"]}
{"action":"get","key":"fixtures.no-network"}
{"action":"list","tags":["fixtures"]}

// announce
{"action":"post","topic":"env","text":"pytest-asyncio 要加 marker"}
{"action":"read","topics":["env"]}          // 只取订阅的话题

// mail
{"action":"send","to":"t-0013","text":"别改 tests，只补边界"}
```

`mail` 的 `to`：会话 id（走 `storage.session_dir`）/ 绝对路径 / 含 `/` 的相对路径（相对 cwd）。

## 4. 上限与纪律

| 项 | 上限 | 为什么 |
| --- | --- | --- |
| `board` value | 4 KiB | 黑板是“事实”，不是仓库：长内容写文件，板上放路径 |
| `announce` 一次回 | 5 条 / 400 字 | 公告是推给人的，合并成一句（邮件列表的 digest） |
| `mail` 正文 | 2 KiB | 留足 JSON 转义余量后仍 < 4 KiB ⇒ `O_APPEND` 单次写入是原子的 |
| `mail` 的 `hops` | 字段预留（默认 0） | 将来防“互相通知”风暴 |

`announce` 的 cursor 按 **feed** 推进（不按 topic）：公告是“新消息”，订阅前的历史不重放；
要完整事实用 `board`。

## 5. 未做

1. **读端**：`drain_inbox` 还不读 `<session_dir>/inbox.jsonl` —— 所以 `mail` 投出去的消息
   目前只有“写”这一半，跨进程 steer 还没通（同进程仍是 `Pie::send`）；
2. **索引注入**：`brief()` 里带一句“板上有 N 条相关”还没做 —— 纯 pull 的黑板没有它就会饿死
   （agent 不主动 `get` 就永远不知道有东西）；
3. **ownership**：`env.*` 只允许 lead 写、`fx.*` 各 task 写自己前缀 —— 还没在工具里强制。
