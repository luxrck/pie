# 会话落盘布局、`state` 与 subagent

状态：**已实现**（2026-10-31；提交 `3aeb5dc` 目录化 / `2c6ce3d` state / `99eea76` 插件通道 /
`0afb027` subagent）。逐条演进记在 `docs/CHANGELOG.md`。

## 实现时改掉的几处（**以实现为准**）

| 原设计 | 实际落地 |
|---|---|
| 会话内 `state/` 目录，一条目一文件 | **并进 `meta["state"]`**（扁平键）；**不设大小预算**（用户明确不要） |
| `Persisted` trait + 静态注册表 | **不做**：内置条目只有 `repl`，`Session::save`/`load` 里写死两段 |
| `SessionDirs` 类型 | **不做**：路径全由 `Storage::{session_dir, session_meta, session_messages, session_context, session_windows}` 出 |
| `files` 表落 `meta` | **运行时缓存、不落盘**；首次用图时 `GET /files` 对一次账。上传名必须是 `img-<hash><ext>`（服务端要靠名字反解回 hash） |
| `context/` / `windows/` 的会话内修剪 | **不做**（用户：别管磁盘） |
| 删父会话时级联删子 | **不做**（父删了子留成孤儿；`sessions --all` 能看到） |
| `files gc` | **删掉**（引用索引已无人维护，留着会误删）→ `files rm <id>`（只看云端） |
| subagent 嵌在 `agents/<tool>/` 下 | **平级**（`meta.parent`）+ `-l`/`-r` 过滤 + `-s` 显式打开即接管 |
| 工具 state 的三条通道 | Rust：`ToolCtx.state` 的类型；Python：`S` 作**第一个位置参数** + `S.state`（调用返回时提交）；Shell：stdin `{"args","state"}` 进 / `header! { "state": … }` 出 |

## 0. 一句话

会话从「一个 `<root>/sessions/chat-*.jsonl` 文件」变成「一个目录」：`context/`（压缩原文）与
`windows/`（`/clear` 归档）跟着会话走，`files/`（图片副本）仍是全局池；`__meta__` 从
`messages.jsonl` 首行拆成 `meta.json`；那些「某个子系统自己的记账」收进正式的 `state/`；
压缩流水退化成三个计数器；`context` 子命令与 `files gc` 退场。

**这是一次破坏性更新**：不读旧格式、不做迁移。

---

## 1. 磁盘布局

```text
<root>/
├── sessions/
│   └── chat-<unix 秒>-<微秒>/          # 一个会话 = 一个目录（id = 目录名）
│       ├── meta.json                   # 会话核心元数据（见 §3）
│       ├── messages.jsonl              # 纯消息，一行一条（不再有 __meta__ 首行）
│       ├── state/                      # 会话级持久状态（见 §4）
│       │   ├── images.json             #   图片上传缓存 / 画布索引（ImageStore）
│       │   └── repl_blocks.json        #   解释器代码块日志
│       ├── context/                    # 压缩原文 <prefix>-<hash>（内容寻址，会话内去重）
│       ├── windows/                    # /clear 归档 window-<hash>（内容寻址）
│       └── agents/                     # 子会话（见 §8，可选）
│           └── <tool-name>/
│               ├── meta.json
│               └── messages.jsonl
├── files/                              # 图片副本（**全局**，内容寻址 img-<hash><ext>）
├── extensions/                         # 工具 / 扩展（混装，按 artifact 分派；pie setup 建）
├── state/<tool>/                       # 进程级 / 工具级缓存（shplugin 的 PIE_STATE_DIR，不变）
└── envs/base/                          # 只有 `--features repl` 的构建才有（pie setup 用 uv 建）
```

| 目录 | 作用域 | 谁回收 |
|---|---|---|
| `sessions/<id>/context/` | 会话 | 删会话目录即回收（**不再有引用扫描**） |
| `sessions/<id>/windows/` | 会话 | 同上（今天它**根本没人回收**，是永久泄漏） |
| `sessions/<id>/state/` | 会话 | 同上 |
| `sessions/<id>/files/` | 会话 | 同上（附件副本，跟会话一起被删） |
| `files/` | 全局 | 只剩「没有会话语境的兜底」（ephemeral / 单测），没人回收 |
| `state/<tool>/` | 进程 / 工具 | 人工（可丢弃的缓存） |

### 1.1 为什么 `files/` 留全局、`context/`+`windows/` 进会话

判据三条（缺一条就该进会话）：

| | 体积 | 跨会话共享概率 | gc 成熟度 |
|---|---|---|---|
| `files/`（图片副本） | 最大（MB 级） | 高（同一张截图反复读） | 已有 24h 保护窗 + 引用索引 |
| `context/`（spill） | 小 | 低 | **没有**保护窗，且靠文件名形状认自己 |
| `windows/`（归档） | 小 | 极低 | **完全没有**回收 |

推论：全局池的回收必须靠「引用索引 + 无状态扫描 + 保护窗」；而会话自己的东西靠**目录边界**
就能管住生命周期，不需要任何引用追踪。`rm -r sessions/<id>` 就是「删这个会话的一切」。

---

## 2. 读侧的枚举 choke point

`cli::iter_session_files(sessions_dir)` 是唯一的枚举入口（`list_sessions` / `file_id_index` /
`resume` 都从它派生），改成遍历 `sessions/*/messages.jsonl` 之后，上游自动跟随。

⚠ **`resume` 必须按 `messages.jsonl` 的 mtime 排序**，不能按目录 mtime —— 目录的 mtime 只在
增删条目时变，改文件内容不动它，否则「最近的会话」会选错。

⚠ **首次 `save` 才建目录**（现在的语义是不落盘就没有文件）。`Session::new` 不建目录，避免
`sessions/` 里堆空目录；`list_sessions` 也要跳过「没有 `messages.jsonl`」的目录（崩溃残留）。

---

## 3. `__meta__` → `meta.json`

### 3.1 现在 `__meta__` 里有七样，分流如下

| key | 判定 | 理由 |
|---|---|---|
| `windows` | **留** | `load` 要据此重建窗口摘要 —— 会话自举所需 |
| `usage` | **留** | `/stat`、压缩水位提示 |
| `title` | **留** | TUI / `sessions -l` |
| `cwd` | **留** | `resume` 的第一级匹配依据（同 cwd → 同 workspace 之内 → 新建） |
| 压缩计数（新，替代 `compaction_events`） | **留** | 三个 `usize`，见 §5 |
| `repl_blocks` | **搬** → `state/repl_blocks.json` | 生产者是 `repl` 工具、消费者是 prompt 构造；它本来就在 `SessionState` 槽里，落盘只是特例 |
| `files` | **搬** → `state/images.json` | 见 §4.2 |

判据：**`Session::load` 必须先读到、才能把自己构造出来的东西，留在 `meta.json`**。把「构造自身
所需」塞进「按需懒建的槽表」是循环依赖（要先有 Session 才能拿到 state，而 state 的内容决定
Session 怎么建）。顺带说明这条线早就在：`Session.available_models` 上就写着「不持久化」。

### 3.2 拆分的真理由 / 真成本

**真理由**（按硬度）：

1. **append-only 的前置条件** —— 想只往 `messages.jsonl` 追加，首行就必须挪走（否则每次追加都要
   重写首行，不可能）；
2. **首行瘦身** —— `sessions -l` 那条「只读第一行」的优化才真的便宜（`files` 表仍会随图片数增长）；
3. **独立的原子写单位** —— `meta.json` 小到可以随时写。

**真成本**：原子性从「一次 rename」变成「两次」。化解办法是钉死写入顺序（§7），而不是做事务。

### 3.3 决策表

| 曾讨论的方案 | 结论 | 原因 |
|---|---|---|
| `__meta__` 留在 `messages.jsonl` 首行 | 否 | 与 append-only 互斥；且一首行无限增长会把 `-l` 的「只读首行」优化作废 |
| `events.jsonl`（把压缩流水单独落一个文件） | **否** | 正是 2026-09-29 删掉的 `manifest` 设计：账与指针不同车落盘 → 「账记了、指针没记」= 永久泄漏，反过来 = 死链 |
| `meta.json` + `messages.jsonl` | **是** | 见 §3.2；顺序纪律见 §7 |
| 一个 `session.json` 装全部 | 否 | 又回到巨型首行，且没法做 append-only |

---

## 4. `state` 机制

### 4.1 定义（三条判据，缺一条就不该进去）

1. **生产者和消费者都不是会话核心**（是工具 / 某个子系统）；
2. **丢了只是退化，不是丢历史**；
3. **形状由生产者定**，会话只负责「装进文件、拿回来」。

### 4.2 最小形状

```rust
pub trait Persisted {
    const KEY: &'static str;      // 落盘到 state/<KEY>.json
    fn snapshot(&self) -> Value;
    fn load(&self, v: Value);     // 坏数据当空，绝不失败整份
}
```

- 住在 `SessionState` 的槽表旁，但落盘**一条目一文件**（不挤 `meta.json`）；
- ⚠ **注册表必须是静态的**（`SessionState::default()` 里登记，或 Session 持一份 `&'static [...]`）。
  **不能**靠 `get_or_init` 懒注册 —— 那样「这一轮没被碰过」的条目会静默不落盘/不装载，而且这个
  bug 只在「这轮没跑 repl、但上轮跑过」时才出现，极难查。

### 4.3 第一个与第二个公民

- `repl_blocks`：已在 `SessionState` 槽里，迁移是零风险的，先做。
- `images`：`files` 表的正式化，见下。

### 4.4 `files` 表 → `ImageStore`

现状是 `HashMap<String, Value>`（key = `img-<hash>`），12 个字符串键字段，两个写入口**按字段合并**：
`read` 那条路写全量（`file_id`/`base_url`/`key_fp`/`expires_at`/…）、`repl` 那条路只补
`local`/`src`/`calls`。

**它的本质**：本会话的**图片上传缓存 + 画布/运维索引**，**不是历史**（消息里的 `file` 块自带
`file_id`，所以整表丢了历史照常可用，最坏是重传 + 画布没图）。

真消费者（逐字段 grep 过）：

| 字段 | 消费者 | 用途 |
|---|---|---|
| `file_id` + `base_url` + `key_fp` + `expires_at` | `entry_is_usable` → `ensure_image_file` | 上传缓存（服务端**不**去重，同一张图传两次得两个 id） |
| `file_id` | `invalidate_file`（`downgrade_file_blocks` 调） | 400 之后标失效，同图重传 |
| `calls` + `local` | **`tui::repl::Repl::from_messages`** | `-r` 后把 repl 出的图配回那次调用（画布回放的唯一线索） |
| `file_id` | `file_id_index` → `files list` | 标注「哪个会话记的」 |
| `size`/`mime`/`src`/`expires_at` | `files list` | 展示 |

**只写不读的死字段（搬的时候删掉）**：`hash_id`（与 map key 重复）、`filename`、`uploaded_at`。

收成一个 typed struct（字段全 `Option` + 一个 `merge()`）之后，`Session` 不再做
`entry["file_id"] = json!(…)` 这种手术，只剩「调它、把 `file_id` 挂进消息」。
这其实是**请回原设计**：Python 版的 `files.py::ImageStore` 在 Rust 移植时被内联进了 `Session`
（见 `CHANGELOG.md` 2026-10-08 那条），现在有了正式的落盘位置再请回来。

---

## 5. 压缩流水 → 计数器

`__meta__.compaction_events` 的消费者只有三个，改造后：

| 消费者 | 结局 |
|---|---|
| `/stat`（按 level 数 1/2/3 + 「落盘原文 N 字节」） | **留**，改用计数 |
| `pie context info`（逐条审计） | 删（见 §6） |
| `referenced_raw_paths` → `context gc`（保护原文） | 删（目录边界替代了引用追踪） |

于是：`Session.compaction_events: Vec<CompactEvent>` → `compaction_counts: [usize; 3]`（落
`meta.json`）；「落盘原文 N 字节」改成**扫 `context/` 目录求和**（更准，也不漏没有流水的文件）。

- ⚠ `CompactEvent` **类型留着**：它还是 `SessionEvent::Compacted`（TUI 那条「已压缩」提示）的
  载荷，只是**不再落盘**。
- 这条是**止血**，与拆不拆文件无关，应该先做：`__meta__` 里唯一「随时长线性膨胀」的东西没了。
- 不做「按上限裁剪最老的事件」：计数方案下没有事件可裁。

---

## 6. CLI 表面积

| 现在 | 之后 |
|---|---|
| `pie context info` | **删**（信息并进 `sessions -l`） |
| `pie context verify` | **删**（降级成 `sessions -l` 的一列「指针落空 N 个」，可选） |
| `pie context gc [--delete]` | **删** |
| `pie files gc [--delete] [--all]` | **删** → `pie files rm <id> [--all]` |
| `pie files list [--all]` | 保留，但**以磁盘为准**（见下） |
| `pie files upload <路径>` | 保留（账号级运维命令，与会话无关） |
| `pie sessions [-l/--all/--json]` | 保留，加体积列 |

### 6.1 `files rm <id> [--all]`

- `<id>` = 图片 id（`img-<hash>`，即 `files list` 打出来的第一列，也是 `state/images.json` 的 key）。
- **默认只删本地副本**：**无害** —— 历史里那条 tool 消息的 `file` 块带的是 `file_id`，服务端那份
  还在；下次同图 `read` 会从源文件重新落一份副本（内容寻址，幂等）。唯一损失是源文件没了时的那份备份。
- **`--all` = 连云端一起删**：`file_id` 失效 → 下一条请求 400 → `downgrade_file_blocks` 把历史里的
  图就地降级成占位文本（回合继续，自愈，但模型从此看不到那张图）。**这一档会改变历史效果**，help 里要写清。

### 6.2 `files list` 改成以磁盘为准

今天它的数据源是各会话的 `__meta__.files`，所以**删掉会话后那批图片在列表里直接消失** —— 那样
`files rm <id>` 连 id 都拿不到。改成：列出 `files/` 目录的实际文件，用
「扫各会话 `state/images.json` 建的反向索引」标注「被哪个会话记着 / 未记录」。
这也是唯一还需要跨会话扫描的地方（只为标注）。

### 6.3 `-s` 与破坏性更新

```
不存在的路径 / 不含分隔符的 id  → sessions/<id>/（新建）
已存在的目录                    → 它就是会话目录（没有 messages.jsonl 就是新会话）
路径末段是 messages.jsonl       → 取它的 parent（方便从目录里点文件）
其他已存在的文件                → 直接报错：「旧格式会话，本版本不再支持」
```

**破坏性更新的三条注意事项**：

1. 旧 `sessions/*.jsonl` 会**静默隐身**：`-r` 选不到、`sessions -l` 不列，而它们登记的图片也不再
   出现在反向索引里（`files list` 看不到）。CHANGELOG / README 要写一句「升级前备份或清空旧文件」。
2. `-s <旧 jsonl>` 如果不报错，就会「在那儿新建一个空会话目录」→ 用户以为打开了旧会话，实际是新建。
   所以 §6.3 那条「其他已存在的文件 → 报错」是**必需的**，成本一行。
3. `PIE_HOME` 指到旧数据根的机器同理。

---

## 7. 写入顺序与原子性

`save()` 的顺序固定为：

```
state/*.json  →  meta.json  →  messages.jsonl
```

理由：**先写可退化的派生层，最后写唯一真相**。

- `/clear` 是唯一让 `meta.json` 与 `messages.jsonl` 同时大改的操作：
  - meta 超前（登记了归档块、消息还没清）→ resume 会重建摘要 + 还留着完整历史 = **重复**，数据都在；
  - meta 落后（消息已清、归档块没登记）→ 那段历史**静默丢失**。
- 所以宁可重复，不可丢失。这条要写进 `save()` 的注释里，否则半年后一定会被改反。

各自的原子性仍是「同目录临时件 + rename」（`Storage::write_atomic` 那套），不做跨文件事务。

`Storage::store` 的签名把作用域写死：

```rust
/// `session`：`Raw`/`Window` **必须**给（会话目录）；`Blob` **必须**不给（全局 files/）。
pub fn store(&self, session: Option<&Path>, what: StoreType<'_>) -> io::Result<PathBuf>
```

给错方向直接 `Err`，不要静默写到全局；也不要拆成两个函数（`write_atomic` / 内容寻址 / 0o600 /
扩展名那一套一分叉就是两份）。

---

## 8. subagent_with_memory

> 落地形态：**插件形式**（`examples/subagent.py`）—— 核心层不感知；子会话与主会话平级
> （`meta.parent`）。「插件里怎么给子会话配工具集、宿主会不会管」见 `docs/extension.md` §4.6。

先分两种，别混：

| | 形态 | 存储 |
|---|---|---|
| **A. 纯对话记忆** | 只是「这个工具记得前面聊过什么」，模型调用一发一收 | `sessions/<id>/state/<tool>.json` 里一段 `[{role, content}]`，自己截断（保留最近 N 条） |
| **B. 真 subagent** | 自己有工具循环、多步推理、自己的 system prompt | **另一个 Session**，见下 |

判据一句话：**它需不需要「多步工具循环 + 自己的压缩」？**

### 8.1 B 的存储：嵌在父会话目录里的子会话

```text
sessions/<parent>/agents/<tool-name>/{meta.json, messages.jsonl, context/, state/, windows/}
```

**为什么不放 `state/<tool>.json`**：那等于把 Session 已有的三样东西重新发明一遍 —— 自己的压缩水位
（子对话同样撞上下文上限）、自己的多步工具循环、自己的用量。`state` 是用来存**小状态**的，存一段
会自己增长的对话会让它变成第二个 Session 的劣质仿制品。

**为什么不能是顶层 `sessions/<child-id>/`**（四条都是真问题）：

1. `pie sessions -l` 会把内部对话列出来；
2. **会抢 `-r`**：resume 按 mtime 选最近，子会话每被调用一次就更新 → 用户 `pie -r` 打开的是
   subagent 的内部对话；
3. `files` 的反向索引会把它当独立会话；
4. 删父会话后它成孤儿。

嵌在父目录下这四条全免：`sessions/*/messages.jsonl` 的一层枚举天然不匹配它，
**目录本身就是状态**（不需要在 `state` 里存任何索引），父亡子亡。

**为什么不能塞父的 `messages.jsonl`**：

1. 父的压缩会吃掉它（工具级截断、轮次级摘要）—— 而「记忆」的意义正是它要能扛过父上下文的压缩；
2. 子会话的内部过程（5 步工具调用、reasoning、usage）本来就不在父消息里，只有最后那句答复。
   父历史里它永远只占「一问一答」，**子历史的膨胀不传染给父上下文** —— 这正是想要的隔离。

### 8.2 落地时必须一起回答的四件事

1. **用量进账**：子会话的 token 必须累加进父的 `UsageTracker`（最好标出「其中 nested N 次」），
   否则 `/stat`、状态栏、压缩水位全部失真 —— 这是 `computer_use` v2 被退掉的三条理由之一。
2. **取消共享**：子 `Session` 的 `Cancel` 直接用父的 `clone()`（内部是 `Arc`）→ 一次 `Esc` 父与子一起停。
3. **事件不刷屏**：子会话的 `TurnEvent`（增量、reasoning）**不进**父的消息流，父这边只留一条
   `log::progress`（`subagent 第 3 步`）+ 那个 spinner。
4. **工具集防递归**：子 `Registry` 不能含 `subagent` 自己（否则无限套娃）；用父的 registry 减掉自己，
   或在 `[tools.subagent]` 里给白名单。

其余约定：子会话的压缩参数沿用父的 `Config` 快照（不另开一套 `[compaction]`）；子会话 `context/`
里 spill 的原文跟父的一起被 `rm` 带走，不需要单独回收；一个工具要并存多份记忆时，用
`agents/<tool-name>/<实例名>/`（实例名默认取自参数里的 `_session` 之类的私有键，留给将来）。

---

## 9. 落地顺序（五步，各自可编译可绿）

1. **压缩流水 → 计数**（止血，独立收益）：`compaction_events` → `compaction_counts`，
   `/stat` 的字节数改扫目录，`CompactEvent` 只留作事件载荷。
2. **`state` 机制**：`Persisted` + 静态注册表 + `state/<KEY>.json`；把 `repl_blocks` 迁进去（零风险）。
3. **会话目录化**：`SessionDirs` + `store(session, what)` + 首次 `save` 建目录；
   `context::*` 改收会话目录；`iter_session_files` 改成遍历 `sessions/*/messages.jsonl`；
   `-s` 双形态 + resume 按 `messages.jsonl` 的 mtime。
4. **拆 `meta.json`**（与第 3 步同一次格式变更即可）：写入顺序 state → meta → messages。
5. **CLI 收口**：删 `context *`、删 `files gc`，`files list` 改磁盘口径，新增 `files rm <id> [--all]`，
   `sessions -l` 加体积列。

### 9.1 必须补的测试

- 两个会话各自落 `context/`（去重只在会话内）；`files/` 里同一张图仍只有一份。
- 首次 `save` 才建目录；`sessions -l` 跳过没有 `messages.jsonl` 的目录（崩溃残留）。
- `/clear` 之后：本会话 `context/` 里未被引用的原文可删；`windows/` 里那块**不能**删。
- `-s <目录>` / `-s <目录里的 messages.jsonl>` / `-s <旧 jsonl>`（报错）三种。
- 两个会话只有后者改过 `messages.jsonl`（目录 mtime 都没动）→ `resume` 选对。
- `state` 条目：坏 JSON 只丢那一条、不连坐；「这一轮没碰过」的条目也照样落盘（静态注册）。
- `files rm` 只删本地时历史不受影响；`--all` 后 400 → 降级占位、能继续跑。

---

## 10. 明确不做

| 不做 | 原因 |
|---|---|
| `state` 用 sqlite / 任何 DB | 引入 C 依赖；一个会话几十 KB 的状态用不上事务与索引；文件可读可 grep 可手修。要查询能力的话 Python 侧 stdlib 就有 `sqlite3`，工具自己开 |
| 把 `<root>/state/<tool>/` 改成会话级 | 那是**缓存**语义（索引、token，可共享可丢弃），与「工具的记忆」不是一回事；`PIE_STATE_DIR` 保持现状，会话级记忆走 `sessions/<id>/state/` |
| `messages.jsonl` 改 append-only | 压缩会就地改写历史消息，真正的 append-only 需要 checkpoint / generation 那一套，是另一次重构 |
| 路径改相对（会话目录可搬运） | 现在 `Message` / `compaction` / `windows` 里的路径都是绝对的；要改就得让所有读者带上会话根，另开一刀 |
| 独立 `events.jsonl` / `manifest` 复活 | 见 §3.3 |
| legacy 兼容 / 迁移代码 | 用户明确：破坏性更新 |

---

## 11. 被否的方案一览（避免重提）

| 方案 | 结论 | 原因 |
|---|---|---|
| 把「上传图片」做进 `Storage`（于是 `config → llm`） | 否 | `LlmClient::new(&Config)` 吃 `&Config`、而 `Storage` 是 `Config` 的字段 → **构造顺序成环**；且 `Storage` 今天零异步零网络，27 处调用点全是同步；真正绑在一起的那一半（`entry_is_usable` 的缓存判定、`__meta__` 记账）搬不过去 |
| `ToolCtx` 加 `llm` 字段 | 否 | 消费者为空：内置 4 个不需要，`repl`/`pyplugin`/`shplugin` 都在子进程里拿不到 ctx；`pyplugin` 的糖也不再依赖绑定（宿主注入 `_tool.py`，要 `pie.llm()` 的插件自己装包）。真需求（扩展要调模型）用 `Session::llm_handle()` 那种句柄即可 |
| `read` 读到图时 tool 消息只留 `file` 块、去掉 text part | 否 | 那行 text **不是新增的**，它就是这条 tool 消息的正文；`dim=` 是唯一来源，`path=` 在降级/压缩后是唯一线索，且它是上传失败路径的正文 |
| `context/`、`windows/` 留全局 | 否 | 全局池必须靠引用索引 + 文件名形状判据 + 保护窗；会话目录让「删会话 = 删数据」 |
| `files/` 进会话 | 否 | 失去跨会话去重（图片是最大的一类），而且「目录没了就删图」对共享副本不成立 |
| subagent 历史塞父 `messages.jsonl` | 否 | 父的压缩会吃掉它；子会话的内部过程本来就不在父消息里 |
| subagent 历史放 `state/<tool>.json`（真 subagent 场合） | 否 | 要重造压缩水位与工具循环 → 第二个 Session 的劣质仿制品（纯对话记忆这一档则**可以**） |
| 子会话放顶层 `sessions/<child-id>/` | 否 | 会列进 `sessions -l`、会抢 `-r`、删父后成孤儿 |
