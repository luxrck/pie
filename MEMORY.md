> 会话开始时自动拼进 system prompt。只记**跨会话仍然有效**的东西：当前状态、用户偏好、红线、待办。
> 长文都在文档里：`docs/internals.md`（架构 + 代码约定，**改代码前读**）、`docs/build.md`（构建 / 环境 / 踩坑）、
> `docs/CHANGELOG.md`（历史与来龙去脉）。与代码冲突时**以代码为准**，过时条目就地改或删。

## 用户偏好（会改变行为的）

- 信奉 YOLO：不要权限确认、不要沙箱，工具直接执行。
- 极简、可扩展；能不引依赖就不引（自写 SSE / `Cancel` / 折行；除 TUI 高亮那条外零 C 依赖）。
  **例外（2026-12-13）**：TUI 的 ANSI 解析用现成的 `ansi-to-tui`（终端转义序列自己写容易漏形状，
  而它已经在 ratatui 组织下、依赖树跟 ratatui 0.30 同源）；核心侧（发模型前的剥离）仍是手写（`crates/core/src/text.rs`）。
- **有成熟生态就先看它，不要什么都自己造**（2026-12 强调）：先问「有没有接受度高、维护良好的现成实现」→ 有就用；
  只有「生态真没有」或「引它比自己写还贵」才手写。**先例**：手写 `LlmClient` 是因为 **Rust 没有成熟的类
  Python `openai` 库**，不是「不想引依赖」。这条与上一条不冲突 —— 后者是成本偏好，前者是先问一句「轮子存在吗」。
  协议层同理：要接 MCP 就用 `rmcp`（官方 SDK），不要自造 JSON-RPC 客户端。
- **功能尽量内联**：不给单一消费者写私有辅助函数；**也别为了方便测试而拆功能**（判据只有「有没有第二个消费者」）。
- 工具名 `writ` / `bash`（不是笔误，别「修」回去）。
- 要 pie 更多用 `exec`（多段 Python / 贵的准备 / 反复试），别用 `bash` 反复 `python3 -c`。
- TUI 形态参考 codex：状态栏在最下方，消息流从第一行开始。
- 内置提示词正文用**小写文件名**（`prompts/system.md`），与运行时按名找的 `SYSTEM.md` 区分开。
- 命名：`Config` 当参数就叫 `config`（**不是** `cfg`）；绑定的核心配置叫 `core_config`；
  长活 Python 宿主模块叫 `pyplugin`（旧名 `pytool`）。
- **别擅自扩大改动范围**：全仓格式化、搬目录、改一堆无关文件这类「一次性大 diff」先问。
- ⛔ **从不做向后兼容**（2026-12-11 用户明确强调）：改名/改形状/改 wire 契约就直接改，不留 alias、不加
  `#[deprecated]` 转发、不写“旧名仍认”。旧会话/旧扩展读不了就报清楚错——这条适用于
  **扩展的动作名**（如 `inject_context` → `inject`）、绑定方法名、`pub` 字段名。
- ⛔ **绝对不许 push**（2026-11-22 强调）：远端只能 `ls-remote` / `remote -v`；只有用户当次明确说「push」才推他指定的那一个引用。
- ⛔ **不许运行会真上传 / 真花钱的测试**（2026-11-24 强调：「可以写这种测试，但绝对不准跑」）：Files API 上传（尤其文档，按页计费）只能写不能执行，测试一律离线。

## 项目现状（一句话版）

- 纯 Rust 的 agent harness（TS 版 `pi` 的 Rust 重实现）：根包 `pie` 提供 CLI 和 SDK，`crates/{core,tui,server,app,cu}` 与 `bindings/python` 共用一个 edition 2024 的 Cargo workspace。
  本机树 `/Users/luxrck/Projects/pie`，远端 `git@github.com:luxrck/pie.git`（只能 SSH）。
- 内置 5 个工具（read / edit / writ / bash / exec；**默认集只有前 4 个**）。`exec`（会话内持久的
  Python/IPython 解释器，原名叫 `repl`）**2026-12-09 起是基础能力**：没有 cargo feature 门，
  默认构建就编（运行时缺 IPython 才报错）；要装进工具集得显式点名 `--tools core,exec`。
  同一天**REPL 画布整个删了**：`Tab::Repl` / `src/tui/repl.rs` / `/repl` / `pick_terminal_protocol` /
  `ratatui-image` / `Attachment::Canvas` / `state.*.images` 全消失 —— 图现在存成 PNG，
  路径写进工具结果正文（模型和人都能 `read`）。
- **`task`（唯一的协作工具，2026-12-08 收口）**：`crates/core/src/tools/task/`（2026-12-13 从 `tools/hub/task/`
  搬出来）。⚠ **同一天 `board`（共享黑板）+ `redb` 依赖一起删了**：实测全仓只被调过 3 次
  （全是人工记“worktree 分派表”），它跟面板之间的 `status.<id>` 热线**从没被写过**，而
  `task list` 本来就硬编码传空表（写了模型也看不到）。那块“到哪一步了”现在**读轨迹**
  （`task info` 整份读，面板的 `最近` 列只读尾巴 64 KiB）。**没有板的替代品就是文件。**
  ⚠ `--tools` 里写旧名不会静默出问题：`hub` 打 warn 并按 `task` 处理，`board` 打 warn 并忽略
  （否则会掉进“shell 子命令白名单”那一档，静默变成受限 bash）。组名 `hub` 已不存在。
  ⚠ **`mail` 已删**：它和 `task send` 都在写 `inbox.jsonl`（同一份 `deliver_to_file`），但各自
  实现寻址（`mail` 不认 `lead`/兄弟，`task send` 只认自己管辖的 task）。现在寻址与投递各一份
  （`inbox::resolve` / `inbox::send`），`task send` 的 `id` 接受 `task id | lead | 兄弟名 |
  会话 id | 路径`：池子/账本里的 task **做存活检查**（排队拒、已结束拒），其余只投递不判活。
  纯名字**绝不**当相对路径解析（否则 cwd 里有同名目录就静默误投 —— 实测投进了 `<repo>/target/`）。
  ⚠ **原来的 `announce` 已删**（2026-12-05）：append-only + 每 agent cursor，但**没有任何消费者**
  （pull 却要求 agent 记得读）。「某个 agent 发生过什么」由它自己的 `session.jsonl` 回答。
  **判据：没有消费者的原语是负债**（`board` 就是第二次按这条判死的）。
  **默认不装**：`--tools "core,task"` 点名才加。设计/上限见 `docs/task.md`。读端**已接**：
  `Session::drain_inbox_file` 每步开头读 `<会话目录>/inbox.jsonl`（只消费完整行 +
  `inbox.pos` 记进度）；所以递话是闭环的。同一个文件也是 `Pie::send` 的**跨进程回退**
  （进程内找不到活着的收件人 → 追加到它的 `inbox.jsonl`，返回 `0`）；同进程仍是内存队列。
  **TUI 命令**（`/task`，2026-12-09 收口成**只管「列」和「创建」**）：无参**只列在跑的**（`/task all` = 全部；
  `id/state/time/src/最近/what`；在跑的那列 `最近` = 最后调的工具 + 距最后一次活动多久，
  读的是轨迹尾巴）/ `<prompt>` = 手动 spawn（可带 `agent=` `tools=` `name=` `mode=`）。
  ~~`info` / `send` / `cancel` / `follow`~~ 四个子命令**已删**，分别改走 `/info` `/send` `/cancel` `/tab task:<id>`。状态栏只显示在跑的（`2 running`）；回合进行中这些只读命令照常可用
  （`palette::allowed_while_busy`）。
  **agent 级命令（2026-12-09）**：`/info [id]` / `/cancel [id]` / `/exit [id]` / `/send <id> <text>`，
  四条共用一份解析 `crates/tui/src/agents.rs`（`main` / 绝对 `/会话/a1` / 相对当前 tab / `*` `?` `**`）。
  **参数补全按 `AgentRef::rank()` 排**（2026-12-13）：running → idle → 已结束，`main` 永远第一；
  **`/cancel` 只列 running**（idle 没回合可打断、已结束的连进程都没了），`/exit` 留 idle
  （还能收摊），`/info` `/send` 不筛（看结果 / 重启一个结束的都是正常用法）。
  **名字树内唯一 = 身份**：同名 spawn 接着那份历史跑（**不再归档**，`archive_previous` 已删）；
  **账本是真嵌套的**（2026-12-10 改）：`a1` 的工人在 `a1/children/`，与 `/chat-1/a1/b2` 这个全名、
  和 SDK 的 `Pie::fork(name=…)` 一致（`ledger_root` 就是 `session_dir.join("children")`，**不搞扁平兼容**）。
  看全树靠 `scan::walk` 递归（深度 ≤8，按目录下钻 —— 没有 runtime 记录的中转目录也会往下走），
  所以根仍看得到孙子辈。层级 ID 靠账本的 `custom{runtime}.parent`（`PIE_TASK_PARENT`）重建。
  **显示名 = 最短唯一后缀**（`render::shortest`）：`/t1/a/b` 与 `/t2/a/c` → `b`、`c`；
  两个 `a` 撞了才退到 `t1/a`、`t2/a`。同名分叉时 `dir_of` **报歧义**（列全名，不猜）。
  ⚠ `parent` 必须是**当前会话目录**算出来的（`ctx.session.path`），不能从 `children` 反推：
  账本扁平，子 agent 的 `children` 也指向根那一份，反推出来永远是根（2026-12-10 修）。
  给**已结束**的 agent 递话：模型那条路（`task send`）**拒**；人（TUI 的 `/send`、tab 里回车）
  会**重启它**（同名 = 接续历史，角色/工具从账本恢复；**不设次数上限** —— 只有人能触发，
  要不要停由人判断）。
  **`/cancel` = 打断当前回合（SIGINT，进程不退，可继续 `/send`）**，`/exit <id>` = SIGKILL；
  被 cancel 的 `once` 也不退出（写 `.idle`，转等消息），`wait` 见到 `.idle` **立刻返回**。
  `pie` 现在装了 SIGINT 处理器（`tokio::signal::ctrl_c` → `session.cancel()`，不退出）——
  没有它 SIGINT 就是直接死，`/cancel` 与 `/exit` 没区别。
  **TUI 视图只有两块东西**（2026-12-09，`crates/tui/src/tabs.rs`）：`Transcript`（正文的唯一实现：
  `cells` + `Pane` 排版缓存 + 滚动 + 拖选 + 滚动条——**主界面持一个、每个 tab 也持一个**）
  与 `Tab { label, body: Transcript, follow: Option<Follow> }`；`active == None` 就是对话。
  `follow = Some`（`task:<id>`，200ms 增量读 `session.jsonl`）与 `None`（`ext:<owner>:<id>`，
  扩展 `ui.tab-push` 整份替换）——`/tab <key>` 是唯一入口（`/tab` 列全部；**退出 tab 只走 `Esc`**：
  一下就退，不打断里面那个 agent —— 停它用 `/cancel`，空参就是当前 tab 的那个；`/tab off` 已删）。**key 就是名字**：
  agent 用 id（`c03` / `chat-1/c03`），扩展用 `<owner>/<id>`（`ui::key`）；
  **没有 `/tab chat` / `/tab close`**（对话不是 tab；视图没有要销毁的状态）。能同时 tail 多个 task。
  **在 `task:<id>` tab 里回车 = 给那个子 agent 递话**（同一个 `send_to`；回合跑着也能发，不拿会话锁）：
  投出去的句子**先不进正文区**，而是画在**面板区**（`› ` + 与用户消息同款样式）当“待读队列”；
  它真读到（轨迹里出现同文本 user 消息）就从队列摘掉 —— 所以不需要“回显+去重”。
  **`time` 列 = 一共花了多久**：在跑的 `now-started`，结束的 `ended-started`（`Handle.ended`；
  磁盘路径用 `session.jsonl` 的 mtime）—— 不这么算，一小时前跑完的会显示 `1.0h`。
  **`/task` 直接列账本，不经模型**（2026-12-13 删了 2026-12-05 那版的模型视图）：五列
  `id / state / time / src / what`，在跑的再多一列 `最近`（最后调的工具 + 距最后一次活动多久
  = `scan::recent_of`，只读轨迹尾巴 64 KiB）。“到哪一步了”一律**读轨迹**，不要求谁上报。
  **面板开着时每秒自己重算**（`App::refresh_task_hint` 那一拍，只刷在跑视图：`/task all` 是
  历史列表，不跟着变），所以没有 `R` 键、也不会把 `scroll` 打回顶部。
  删掉的理由：模型只能干“排版”这一件事，而事实（谁在跑 / 多久 / 到哪一步）必须由 pie 先算
  —— 判活要拿 `.running` 的租约锁，`flock(1)` 在 macOS 上根本不存在，让 guest 自己算就是错
  （实测漏报在跑的）。换来的只是一张“好看一点的表”，却要一次模型调用 + TTL 缓存 + 超时兜底。
  ⚠ 以后别再为了“好看”把展示层接到模型上：先把形态定成代码能排的，排不了再说。
- **`task` 工具（2026-12-05）**：派 subagent = 起一个**独立的 `pie` 子进程**
  （`pie <prompt> -s <父会话>/children/<name> --mode json`，**任务描述是位置参数，没有 `-p`**），七个 action：`spawn`（立刻返回 id，可带 `mode=once|resident`；**池子满了排队**，不失败）/ `list`（首行池子，下面 `id/state/time/src/最近/what`）/ **`info`**（读痕迹尾巴：最近调了什么工具；叫 `info` 不叫 `status` —— TUI 里 `/status` 是**本会话**的用量，`/info` 才是看 agent 的）/ `send`（递话；排队中的拒收）/ `wait`（**不给 id = 等任意一条**到下一步；默认不限时；`0` 同义）/ **`cancel` = 打断当前回合（SIGINT，进程不退，可继续 `send`）** / **`exit` = 结束进程（SIGKILL）**；排队中的两者都是出队。
  **worker pool（2026-12-06）**：`[tools.defaults.task] _max_workers`（默认 8），满了入**内存队列**（不建目录、不花 token、父重启就没了 —— 写进账本会留下半个 runtime 记录，`scan()` 会当 ended），
  一条跑完/被 cancel 时 `pump()` 按入队序号 FIFO 起下一条；`resident` **也占槽位**。
  ⚠ 池子是**每个 agent 进程一份**（`Tasks` 住 `SessionState`），账本却是整棵树一个 `children/` —— 子 agent 的 fan-out 不受父的上限约束，但 `/task` 看得到别人的 task。
  ⚠ 排队句柄 `pid = 0`，**任何 `killpg(pid)` 前必须判 0**（`killpg(0, …)` 杀自己这一组）。
  TUI 的 `/task [key=value …] <文本>` 与工具 `spawn` 走**同一条** `spawn()`（解析 agent 定义 +
  拼 system/配置 + 定名字），只差“拿不拿得到父会话的 Config”（TUI 给 None）。
  **一份参数（2026-12-08）**：`Spawn` 是**唯一**的 spawn 参数（owned，`system`/`config` 是
  `spawn()` 填的派生字段）——以前那三份 `Spawn` / `SpawnReq<'a>` / `Pending` 已删；
  `Handle.pending` 就存这一份。加旋钮只需改 `Spawn`（构造点只有 `TryFrom<Task>` 和 TUI 两处）。
  **模块**（2026-12-08 从单文件 `task.rs` 拆开，对外路径不变）：`task/mod.rs`（schema + `impl Tool`）/
  `pool.rs`（句柄与调度：`enqueue` 有槽就起、满了排队；`pump`）/ `spawn.rs`（参数与进程：`Spawn`、
  `child_config`、`launch`）/ `scan.rs`（只读磁盘）/ `render.rs`（排版）/ `ops.rs`（七个动作）/ `agents.rs`（角色定义）。
  旋钮只吃**开头连续**的 `agent=` / `tools=` / `name=` / `mode=`（就这四个；`per=` 之类是
  **域命令**的参数、不是 `/task` 的）—— 认出来但不接受的 token 留在正文里 + 弹 toast。
  **默认名 = `<agent 或 task>-<prompt hash 前 8 位>`**（不再是 `task-1`）：同 prompt 重跑 = 同名重建
  （归档旧会话），只有撞上活着的同名才加 `-2`；  `a_held_lease_means_the_task_is_still_running` 在本机并行跑时**本来就偶发失败**（同进程 fork 期间子进程短暂共享那份 OFD 的锁）——已改成轮询 1s。
  **入参两层（2026-12-07）**：`Task` 是**平铺**的（出 schema、反序列化；`action: Action` 六值、
  `mode: Option<Mode>` 两值），`TaskOp` 是内部 enum（`TryFrom<Task>` 校验必填后得到），
  `Tool::call` 对它穷尽 match。**不要**把 `Task` 改成 `#[serde(tag)]` 的 enum：schema 会变
  `oneOf`，模型侧更难选（契约 §9 也不支持 `oneOf`）。六条动作说明写在 `Action` 的**类型文档**上
  （写变体文档会让 schemars 生成 `oneOf`+`const`）。
  **同名重建**：`name` 复用（上一条已结束）时旧目录挪到 `<children>/.prev/<名字>-<戳>/`，
  新的从干净历史开始 —— 不挪的话 `-s <目录>` 会**载入**旧历史（上下文污染，`wait` 可能读到旧答复）；
  挪不动就失败。`.prev` 不进 `list`（没有 `session.jsonl`），但能 `pie -s` 打开。
  **父重启后照样能管**：账本在子会话目录里 —— `custom{runtime}`（pid / mode / prompt / tools）+
  `.running` 租约（`Session::announce_running`，`File::lock`，内核保证 SIGKILL 也释放）；
  **判活只看锁不看 pid**（pid 会复用，`cancel` 前必须确认锁在）。
  **两种生命周期**：`once`（跑完退出，`wait` 拿结果）/ `resident`（`pie --resident`：跑完首轮不退出，
  继续等 `inbox` 消息；对它的 `wait` = **等下一轮回答**（默认 600s，基线=调用时最后一条
  assistant；idle 回“现在 idle”），停用 `cancel`）。
  **角色（2026-12-07）**：`spawn agent=<名字>` → 读 `<作用域根>/agents/<名字>.md`
  （优先）→ `<全局根>/agents/`（兜底）：正文写 `<子会话>/agent-system.md`（0600）→
  `--append-system-prompt`（**append 不是 replace**，域知识保留）；`tools` → `--tools`；
  **其余每个键都是配置覆盖**，而**基础值是父会话的生效配置**（连 `-m`/`--no-memory` 这类 CLI
  覆盖一起继承）：父把配置序列化（`Config::to_table`，先过 JSON 剪掉 None —— TOML 没 null）
  → 叠 frontmatter → `<子会话>/config.toml`（0600）→ `-c <文件>`。
  名字不存在 → 报错 + 列可选项；配置类型错 → `spawn` 直接失败；对不上的键 → 告警
  （`Config` 没有 `deny_unknown_fields`）。**frontmatter 就是 TOML**（不是 YAML）；
  **类型 = 文件名主干**（`agents/case-fixer.md` → `agent="case-fixer"`；写 `name` 会被忽略+告警）；
  保留键只剩 `description`（可选，报错列可选项时用）/ `tools`（只能字符串或数组；
  `[tools.defaults.<name>]` 这类写进 `[config.tools.defaults.<name>]`），其余键 = 配置覆盖。
  查找是**按路径直取**（`<root>/agents/<类型>.md` → `<global>/agents/<类型>.md`），不扫目录
  （类型 = 文件名，扫一遍反而每个文件都解析一次）；`Lookup::{Found, Missing{available,problems}}`
  让“找不到”和“文件写坏了”都能进 spawn 的报错。
  `Ctx.config: Option<Arc<Config>>` 是这条链的入口（`Session` 每次分发时填）。
  往 system prompt 追加的正文**只有 `agent` 一个来源**（原来的 `system` 参数删了：它和 `prompt`
  是同一件事，而角色该住文件）。**`text` 也只有一个**（`prompt` 并入）：`spawn` 时是初始任务
  （子 agent 的第一条 user 消息），`send` 时是递给运行中会话的下一句。
  `wait` / `info` 是**同一份内容（state/进度/答复/usage），一个等一个不等**：所以 `wait` 超时
  带进度、`info` 对已结束的会给最终答复（限 20 行/1200 字）。
  递话统一走 `inbox.jsonl`（`task send` / TUI 的 `/task send` / SDK 的 `Pie::send` / 外部脚本都行）。
  ⚠ 常驻循环等不到消息时**必须清空 input**——否则上一轮的 prompt 会被当成新输入反复重跑（真踩过，
  12 秒烧了 20+ 次模型调用；`next_resident_input` 有回归测试）。
  子进程**不随父退出而死**。⚠ 设进程组别用 `tools::grouped()`（它 `dup2(1,2)` 会污染 stdout 的
  JSON），用 `process_group(0)`。与 `exec` 一样属**可选集**（`--tools "core,task"`）。
- **插件系统已退役（2026-12）**：`pyplugin` / `shplugin` / `pyhost` 的插件那一半 / `docs/sh-plugins.md`
  全部删除，json 行协议在**工具与扩展**这两条路上不再使用。替代品：`docs/tool-contract.md`（bin tool，
  **未实现**）与 `docs/wasm-extension.md`（wasm 扩展，**执行器骨架已落地**）。
  宿主传输保留、只服务 `exec`，住在 **`crates/core/src/tools/exec/host.rs`**（与驱动 `driver.py` 一起）。
- 会话 = 一个目录（`session.jsonl` 条目流，首行是 `__meta__`；旧 `sessions/*.jsonl` 不再读）；`-r` 无历史时新开一个。
- **目录三兄弟互不相等**（2026-11-30，照 Codex 重做）：`cwd` = 进程 cwd（`$PWD`，**没有 `--cwd` 了**）；
  项目根 = `-w/--workspace` 或从 cwd 往上找 `project_root_markers`（默认 `[".git"]`，**`.pie` 不再算边界**）；
  **两个根**（2026-12-05 定形，`Storage { root, global }`）：
  - **全局根** = `PIE_HOME` → `~/.pie`（`global_dir`）：`config.toml` / `memory.md` 的兜底、全局记忆；
  - **作用域根** = 写落点（`scope_dir`）：`PIE_HOME` 给了 → 单根；cwd 在 workspace 里 →
    **`<ws>/.pie`**（没有就建，不看 cwd）；否则 `<cwd>/.pie` **存在**才用；否则 → 全局根。
  **`config.toml` 是覆盖式（2026-12-07）**：`<全局根>/config.toml` 打底 → `<作用域根>/config.toml` 盖上去
  （同一个 key 后层赢，嵌套表**递归**合并、数组整体替换 —— 所以「全局配端点 / 仓库只改 model」成立）；
  `-c` 是显式指定，仍只读那一个文件（不合并）。回写落点 = **最后一层**（层都没有 → 全局根）。
  **`[tools]` 段（2026-12-26）**：`spec`（装哪些工具，`--tools` 同语法；优先级 `--tools` > 配置 > 默认集；
  `[]` = 一个都不装）/ `parallel`（同批 `tool_calls` 是否并发，缺省 `true`，读 `Config::parallel_tools()`）/
  `defaults.<工具名>`（每工具的默认参数，落盘是**行内表** `defaults = { bash = { _max_lines = 200 } }`）；
  `tools = ["core","task"]` 是数组简写（= 只给 `spec`），内存与落盘一律表形态。老 `[tools.<name>]` /
  顶层 `parallel_tools` 在 load 时搬到新位置 + warn（`migrate_legacy_tools`），新键优先；配置 `spec` 里认不出的
  token 发 warn（否则静默变成 shell 子命令白名单）。
  **bash 的 shell 候选（2026-12-26）**：Windows 默认换成 PowerShell（`pwsh → powershell → cmd`），
  Unix 仍 `bash → sh`；名字 → 参数只有 `Shell::by_name` 一份（`powershell`/`pwsh` 带
  `-NoProfile -NonInteractive -Command`），可用 `[tools] defaults.bash._shells = ["pwsh", "cmd"]` 改
  （`resolve_shells`：认不出的名字 warn + 跳过，全认不出/没配 → 平台默认）。`!cmd` / `!!cmd` 也吃同一份。
  PowerShell 的输出编码：中文 Windows 重定向出来是 GBK（pwsh 7 也一样）→ 控制台 CP 不是 65001 时
  命令前拼 `[Console]::OutputEncoding=[Text.Encoding]::UTF8; `（探针看 `GetConsoleOutputCP()` /
  `GetOEMCP()`）；`-Command` 退出码只到 0/1（`exit N` 除外）。
  其余**仍是“先找到先用”（不合并）**，顺序 = 作用域根 → 全局根：`memory.md`、`-s <纯名字>` / `-r`
  （都没有才新建，且建在作用域根）；`extensions/` 两处都扫、**同名以作用域根为准**。
  `sessions/` / `files/` / `envs/` 全跟作用域根；`process` 不共享会话。
  `/cd` **不换作用域根**（切目录不搬历史）。**`pie setup` 的落点跟配置层级同一条优先级
  （2026-12-08）**：默认落**作用域根**；两个根不同时 → 全局那份写**完整默认**（底座）、作用域那份
  只写**全注释的覆盖层样板**（否则完整默认会把全局真配置整份盖掉）；`--global` 强制全局根；
  `-c`/`PIE_CONFIG_FILE` 给了就只写那一份。`memory.md` 永远在全局根。
  ⚠ `<ws>/.pie` 这个空目录**任何一次 pie 启动都会建**（`Storage::from_env`），不是 setup 干的。
  提示词按层取：`workspace → … → cwd`，
  `SYSTEM.md`/`MEMORY.md` 取最深一份、`AGENTS.md` 逐层叠加；cwd 层只有 CLI 有（`Config.prompt_cwd`，SDK 不设）。
- 模块清单、数据流、各层约定、已知限制 → `docs/internals.md`（改代码前扫一遍）。

## 红线（踩过的坑，改代码前对照）

- 会话级状态只放 `state::SessionState`（`ToolCtx.state` 下发）；⚠ 别放 `Registry`（多 session 复用会串台）。
- 本地专有字段（`compaction` / `synthetic` / `thought_ms`）绝不进请求体 → 一律走 `Message::to_api()`；
  `user` / `tool` 两个分支都要**原样透传 `Content::Parts`**。
- **附件不挂 tool 消息**（实测 tool 消息里的 `file` 块只当图片、文档 400）→ 图与文档统一走紧随
  tool 消息的一条 `synthetic` user 消息；**每请求最多 20 个文档块**（重复引用也计数，图片不计），
  超出时本地把最老的降级成占位文本。
- **改 system prompt 的唯一入口是 `chat(messages)` 开头的 `system`**：**照抄**（给什么发什么，
  不拼记忆/AGENTS/运行时状态）；覆盖落 `system` 条目，`-r`/`/clear`/压实都认。
  `Pie::system_prompt()` 是**只读**的（看模型到底看到什么），别加 setter / `append` 那一套。
- 消息上的**本地字段**只进会话文件、不进 API（`to_api` 不挑它们）：`usage`（这条回复自己那次调用）/
  `model` / `effort` / `thought_ms` / `source` / `sections` / `hidden` / `synthetic` / `compaction`。
  新加字段一律照这个来，别混进请求体。
- 落盘判据：**不可再生才落盘**。`Compaction::tool(path)` 只在真落盘时设（乱设 → 工具级压缩永远压不动）。
- **超时 = 公开参数 `timeout_seconds`**（2026-12-04）：四个执行器（bash / exec / bin / wasm）都有，
  `tools::effective_timeout(param, manifest)` 一处解析 —— 参数（模型给的 / `[tools.defaults.<name>] timeout_seconds`
  注入的默认值）> 工具自报的 manifest `timeout_seconds` > 120s；`0` / 负数 = 不限时。动态工具的
  `timeout_seconds` 由宿主加进 schema、**不进工具**（`take_timeout_param` 摘掉）。私有 `_timeout` 已删。
  ⚠ wasm 的「不限时」落到 24h：epoch 是唯一能打死死循环 guest 的手段。
- **配置注入 = 参数默认值**（2026-12-04）：`[tools.defaults.<name>]` 的键按**参数名**注入 `args`（模型显式给的优先），
  但只注入 schema 里真有的参数；`_` 开头是私有参数（不进 schema、一律注入，内置工具用私有字段接）。
  动态工具的 `_` 键注入后又被摘掉（等于没写），站点配置走载荷里的 `config`。
- **工具正文有天花板**（2026-12-04）：`bash` 1000 行 / `read` 2000 行（= `DYNAMIC_LIMITS`）/ bin·wasm 工具 2000 行，
  字节一律 128 KiB（不设上限 → 一条 tool 消息就能把请求体撑到网关 413，而且没 usage 可压）。兜底写在工具里
  （`Bash::DEFAULT_MAX_*` / `Read::DEFAULT_MAX_*`），只补配置里**没配的那一项**；单行超长也是行内切（退到字符边界）。
- `reserved_tokens` **就是发出去的 `max_tokens`**（也是窗口预留），服务端只认 `[1, max_output_tokens]`；
  从 `/models` 拿到上限就夹住并告警。`context_window = "auto"` = 问服务端（拿不到回退 1,048,576）。
- 自动压缩只做工具级 / 轮次级；**会话级（整窗口）只由用户 `/clear` 触发**（换窗口 = 模型失忆）。
  折叠**必须落一条 `compaction{kind:session, range}`** 才算数（视图只是投影）：`range` 的端点要取
  区间里**第一条 / 最后一条真消息**，别死取第 1 条 —— 换过窗口之后那一条是摘要（`ids = None`），
  会静默变成“只改内存，重开就退化”（2026-12-12 修，见 CHANGELOG `### 16.`）。
- **压缩后水位作废**（2026-12-05 修）：水位 = 服务端上报的 `prompt_tokens`，压缩只是“换表示”
  → 那个数**不会变小**。所以任何一次真压了东西的压缩（手动 `/compact` / 自动 / 超限强压）
  与 `/clear` 都把 `Session.watermark_stale` 置位，之后**先等一次新上报再判水位**（`-r` 时
  扫日志：压缩条目晚于最后一次上报也置位）。不置位的话“刚 `/compact` 完，下一句又压一次”。
- **压缩默认关**（2026-12 改）：`Config::default().compaction = None`，配置文件里**不写 `[compaction]`
  就完全不压**（手动 `/compact` 也只回“未配置”）。要压显式写 `[compaction]`（或 `compaction = true`）。
- TUI 期间写 stderr = 砸屏 → 一行文本一律 `notice::warn`（走 `tracing`，TUI 装一个只接
  `pie::notice` 的 layer 进消息流）；终端开关走 `tui::init_terminal()` / `restore_terminal()`。
- **两个出口，别再搞第三个**（2026-12-11 定）：
  - **日志**（一行一条、不可撤销、可过滤可落盘）= `tracing`，包装在 `crate::notice`：
    `notice::warn`（`target = pie::notice`，默认级别 info）/ `notice::debug`（`pie::debug`，默认关）。
    「默认只输出正文」的那个 subscriber 由**应用**装（`main::init_tracing` / Python 绑定 / TUI layer）。
  - **叙事**（会就地刷新 / 会被撤销 / 是增量）= `crate::ui`：**只服务前端**，没前端就退化成 stderr
    （`ui::progress` → 进度块；`ui::retry` → 状态栏右下角；`ui::stream` → 追加到工具行正文）。
    判断标准：**一行不能携带着“上一步画了什么”的信息都归叙事**（`tracing` 天然没有撤回）。
- **提示消息分四档，别往消息流里塞**（2026-12-04 整理）：消息流只放「**发生过的事**」——
  模型/工具/会话的真实结果 + 用户该知道且能行动的告警（附件上传失败、上下文超限、会话落盘失败）。
  其余四档各有去处：① 一次按键/命令没生效（`回合进行中`…）→ 右下角 **toast**；
  ② `@` 补全降级、`/help` → **面板**；③ 工具附件契约、历史修复记账这类**诊断** → `notice::debug`
  （默认关：`PIE_LOG=pie::debug=debug` 才能落盘/上屏；以前 TUI 下是彻底丢失的）；
  ④ 会话内长活的进度 → `ui::progress` 的就地块。
  通知的正文**不带 `[warn] ` 前缀**，来源标记（`[扩展]` / `[wasm]`）保留。
- **退避重试只画在状态栏右下角**（`Activity::Retry`，`Retry 1/5 after 2.1s` 带倒计时），**不进消息流**：
  `ui::retry` 带结构化信息 → `UiEvent::Retry.retry` 有值就是它；扩展的 `ui.progress` 走 `ui::progress`，
  仍在消息流里就地更新的一个块。回合失败后也**不再**往消息流贴「回车即重试」——那句话只在输入框的
  placeholder（`status::hint_text`）。
- **`Config::memory` 默认 `false`**（2026-12-04 改，同 compaction）：不写这个键 = system prompt 的 `memory`
  节整跳（连文件都不读；`AGENTS.md` / `SYSTEM.md` 不受影响）。要记忆写 `memory = true` / SDK 的
  `Pie::memory(true)`，⚠ **建会话前**调（提示词只在建会话 / 重建时拼）。**老配置文件里那行 `memory = true` 不动**。
- **system prompt 只有一处组装**：`config::SystemPrompt`（`src/config.rs` 里的分节：
  preamble / project_context / memory / addendum / runtime）；别在 `session.rs` 里另拼一份。`runtime` 那节靠 `set(RUNTIME, ..)`，
  **没有**字符串锚点（旧的 `RUNTIME_STATE_HEADING` 已删）。`chat(messages)` 的 system 仍是整份照抄。
- 消息流的折行与行首宽度只住 `tui/pane.rs`（`CellBlock::push_line` 是唯一出口）；滚动条换算只有 `App::scrollbar_jump`。
- 按字节切字符串前先退到字符边界（`floor_char_boundary`），否则中文 panic 崩整屏、会话都落不了盘。
- 测试改进程级 env 一律走 `config::set_env` / `config::unset_env`（2024 edition 起直接调是 `unsafe`，编译不过）；
  目录隔离用 `Config { storage: Storage::at(临时目录), .. }`，别用 `PIE_HOME` 抢进程级状态。
- **进程级状态（env / cwd）只有一把测试锁 `config::ENV_LOCK`**（`cwd_guard()` 就是它）：
  `cwd` 与 `env` 都是进程级的，用两把锁必然出现「A 持 env 等 cwd、B 持 cwd 等 env」→ **整个测试二进制挂死**
  （`cargo test --lib` 偶发卡几分钟、没有任何输出，`sample` 一看十几个线程全在 `__psynch_mutexwait`）。
  ⚠ 同一个用例**只能取一次**（取了两次 = 自己等自己）。
- 修测试时警惕两类**假失败**：并行 spawn 偶发 `[exit=137]` / `killed_shell_is_a_failure` 报
  `getcwd: cannot access parent directories`（根因：有 4 处测试 `std::env::set_current_dir` 改进程级
  cwd，并行的 spawn 用例会继承到已被删的目录 → 单跑必过、重跑多半绿）、`log` 的进程级 sink 被
  别的用例污染（断言要按自己的标记过滤）。
- 测试里**别拿相对路径当会话目录**（`Session::new(.., Some(Path::new("x")))` 会在跑测试的 cwd 建出目录）——
  一律用 `Fixture` / tmp 的临时目录。
- fmt：跑 `cargo fmt --all` 前先 `--check` 看规模（换工具链会漂，别混进逻辑提交）。
  仓库现在 fmt 干净（`6ce1bb1`），但**没有** CI 闸门、也**没有** `rust-toolchain.toml`。
- 本机 `pie` 命令是 `cargo install --path .` 装进 `~/.cargo/bin` 的拷贝：改完代码不重装，跑的仍是旧版
  （先 `lsof -p <pid> | grep txt` 确认在跑哪个）。⚠ **装 release，别 `--debug`**：debug 的 TUI 启动
  1.32s vs release 0.32s（二进制 94MB vs 18MB；用户报过"启动慢"，就是它）。
- ⛔ **别在这个仓里用 `find .` 全树扫**（WSL，`/mnt/d` 是 drvfs，每次 stat ≈1.2 ms；`target/` 6 万多
  个文件 → 一条 `find . -name x` 能跑 70 秒）。`-not -path "./target/*"` 不是剪枝。找文件用
  `rg --files -g '<glob>'`（几十毫秒），非要 `find` 就用 `-path ./target -prune -o … -print`。

## SDK 面（`Pie`）：现状与红线

> 完整决策与踩坑（Files API 文档支持、观测、fork bug、hold 清单）见 `docs/sdk.md`。

- 对外**只有一个类型 `Pie`** + 一个惰性 builder `Chat` + 值类型（`LlmOptions` 等）；
  **`Batch` / `Sample` / `Stats` / `spawn` / 去重器已删**（2026-12-11，扇出归调用方），`Spawn` 更早就删了；
  `Agent` 只是 `pub type Agent = Pie`（`Pie::agent()` / `new_session()` 已删）。**`Session` 保持 `pub`**（别提私有化）。
- **`Llm` 句柄已删**（2026-11-29）：无状态调用是 `Pie::llm(prompt, LlmOptions) -> Completion`，
  外加 `Pie::json::<T>` / `choose(.., choices)` / `judge(..)`；`LlmOptions` 是值类型（**无链式 setter**）。
  要 `tool_calls` 但不执行 → 用底层 `llm::LlmClient::complete(msgs, tools, ..)`。
- **`Chat::then` 收 async 闭包**：`Fn(Pie, Round) -> impl Future<Output = Option<String>>`，
  `Some` = 注入一条 user 继续、`None` = 这一段结束；每段循环到 `None`，**含 `then` 的链必须配 `max_turns`**。
  `Round { index, stage_index, answer, messages }`（两个 index 0 起；`messages` = 本轮增量）。
  `until` / `json` / `Verdict` / `IntoUntil` 已删。
- **tape / cache 已删**（同一个拍板）：不再有请求中间层与指纹；测试用按顺序回话的假端点。
- 身份面 = `open(ws, Attach)`（`Attach::{New,Latest,Id,Dir}`；会话落 `<ws>/.pie/sessions/<id>/`，
  旧的 `.pie_session/` 已删）；要注入现成配置用 `Pie::from_config(cfg)?.attach(ws, attach)`；
  `id → 目录` 只有 `Storage::session_dir`。派生只有一个入口 `Pie::fork(&self, Inherit, Name)`（`Inherit` = 只回答带什么上下文）。
- 取消只有一个方法 `p.cancel()`（不粘滞、只往下传）；记账只有一个口径：token = **最近一次上报**，只有 `calls` 累加。
- 工具集：`p.tools(..)` 设定 / `Chat::tools`（从这一步起）；**没有** `with_tools`。
  **空与不给分开**：`""` = 无工具、`"core"` = 全量（旧名 `"builtin"` 仍认但 warn）；`Pie::tools` 每回合同步进会话（否则对已有会话静默无效）。
- SDK 默认 `stream = true`；`timeout_seconds` 的唯一口径是**静默期**（还在进字节就不算超时；默认 3600s，下限 1 秒、**不能写 `none`/`0`**）。
- SDK 的 `chat()` **不自动落盘**，要显式 `p.save()`；子任务默认带全套工具（写数据时给空 `Registry`，否则模型会去 `ls`/`read` 整仓）。
- 插件状态只有一个写法 `S.state["k"] = v`（`S.state_put` 已删）；动作名 = `Session` 公开方法名（`set_hook_state`）。
- Python 绑定 = 薄封装：可以少绑，**不能自己长新函数/新语义**（`_flow.py` / `_ledger.py` / `_batch.py` 均删）。
- 已知 bug：`Pie::fork` 的子会话 key 只有毫秒精度 → 同毫秒内兄弟撞同一目录（Python 扇出已绕过；根修 = 加进程级序号）。

## 待办 / 已知缺口

- 工具 panic 未文本化（只捕 `Err(ToolError)`，panic 会带崩整个回合）。
- 工具执行进度未做（TUI 看不到 bash 跑到一半的输出）；`Tool::call` 已有 `ToolCtx`，加就挂那儿。
- 无 CI（fmt / clippy / test 都没闸门）、无 `rust-toolchain.toml`、`pie setup` 没有交互式向导。
  `pie setup` 现在只建目录（`sessions/` / `files/` / `extensions/`）+ 配置 + 全局记忆 + `envs/base`
  （`exec` 用的 Python 环境；没 `uv` 就告警、不算失败）。落点：作用域根（`--global` = 全局根）。
- 工具 schema 没有逐字对拍契约测试（只有 `builtin_tool_names` 钉注册名与顺序）。
- 扩展想「拦下 + 暂停回合」只能用 `S.cancel()`（答复会变成 `CANCEL_TEXT`，看着像用户按了 Esc）；
  语义更准的做法要改核心层（当初显式砍掉的地方），**先问**。
- ⛔ **`edit` / `writ` 不是原子写**（2026-12-04 记，未做）：`std::fs::write` 就地截断重写 → 写到一半崩 /
  被 OOM 杀 / 盘满就留下一个**半截的源文件**（真丢数据）。要做的是：同目录临时件 + `sync_all` +
  `rename`（Unix 复制原 mode；Windows 对 `ERROR_ACCESS_DENIED`/`SHARING_VIOLATION` 重试、ACL 只能继承
  目录）。`config.rs::write_bytes` 已经这么写了（但没 fsync）——抽出来给两边共用。
  多进程并行写只有 **CAS**（rename 前重读比对）能兜住，**原子写/`flock` 都不解决丢更新**。
- **落盘原文没有回收路径**：`context/` / `windows/` 只涨不减（`context gc` / `files gc` 从来没实现，
  引用追踪那一层已退场，见 `docs/session-state.md §6`；`src/cli.rs` 的旧 doc 已改准）。
  要清理只能手工删目录；`-s <外部路径>` 的会话更是连自动清理都没有。
- TUI：`Config.theme` 已接线，仍缺明暗自适应（无 OSC 11 探测）与 `/theme` 运行中热切。
- **SDK 侧**（细见 `docs/sdk.md`）：`examples/scenes_workflow.py` 端到端等用户真跑一次（会花钱）；
  `Reply::Ask`（插件向用户提问）是候选；`Pie::fork` 的毫秒 key 待加序号根修。
- **MCP 支持**（2026-12 记）：用 `rmcp`（MCP 的 Rust 官方 SDK）——**排在 plugin 重构之后**再评估。
  前提是插件协议的工具面对齐 MCP（`tools/list` / `tools/call`），届时就只剩一层薄适配。
- **plugin 重构**（设计已定、**在落地中**）：`docs/tool-contract.md`（bin tool）+ `docs/wasm-extension.md`
  （wasm 扩展）。✅ 已完成：① `ToolCtx → Ctx`（110 处）+ `SessionView` / `actions` 字段；
  ② `Pie::cancelled()` → `is_cancelled()`（含 Python 绑定）；③ `Plugin` → `ToolDef`、`Registry.tools`；
  ④ `src/wasm.rs` + `wit/pie-v1.wit`（tool facet，JSON 串边界，`wasm` feature 默认不开）；
  ⑤ **删掉 `pyplugin` / `shplugin`**、`exec` 变基础能力（2026-12-09：不再有 feature 门）、Registry 的 `extensions` /
  `actions` 路由表一起删；
  ⑥ **wasm 端到端跑通**：`wasmtime-wasi` 挂上（`wasm32-wasip2` 的 guest 必须有）、`bindgen!` +
  4 个 sync host import（`host.session` / `is-cancelled` / `state` / `log`）、`Store` 数据就是
  `Ctx`（无 `ctx_id` 路由表）、沙箱默认（stdout/stderr 丢弃、无 env、无网、cwd 只读预开）。
  验收：`wasm::tests` 2 条全绿（内联在 `src/wasm.rs` 末尾）（真 guest 读到会话投影；死循环 guest 被 epoch 打死）。
  ⑦ `sleep` 接上（**sync、有界**，取消提前返回）；⚠ async ABI **故意不用**：带 async 函数的接口会
  把 host trait 换成 `HostWithStore` + `&Accessor`（还要 host 实现类型自己 `HasData`），导出调用
  也全变 async；而且「无界等取消」会让 epoch 打不死。理由见 `docs/wasm-extension.md §5.1.1`。
  ⑧ **`exec` 相关的三块都住 `crates/core/src/tools/exec/`**（`mod.rs` / `host.rs` / `driver.py`，`pub mod pyhost` 没了；
  顺手删掉 pyplugin 时代的死代码：`Interrupt::Kill`、`CallHandler`/`on_call`、`PyHost::notify`/`label`）；
  `repl` 的驱动落文件 bug 修了（macOS 系统 Python 3.9 的 tokenizer 边界 bug → 补 coding cookie）。
  ⑨ `call-tool` 接上（`Ctx.tools: Option<Arc<ToolInvoker>>` + `Ctx.depth` + `MAX_TOOL_DEPTH=4`）；
  ⑩ `ui.status` / `ui.progress`：**复用 log sink**（`Kind::Status` + 既有 `Progress` → `UiEvent::Retry`），
  key 由宿主加 `<扩展名>:` 前缀；TUI 状态栏按 key 拼在 cwd 后面（挤的时候先被截掉）。
  `ui:tab` 那段是 `[短名]`（**不截断** —— 2026-12-11 之前硬砍成 2 字符，看不出是哪个 agent；
  挤的时候由状态栏自己从尾部截）。tab 里**不自造 placeholder**（用主界面那一句）。
  ⑪ **`events` facet**：`world extension` + **一套事件面**（`subscribe()` 自报名字、
  `on-event()` 回调；**读/改**用单独 import 的 `current-event` interface：
  `current_event::kind()` / `data()` / `set_data(json)`）—— 加新事件/加字段都不改 WIT
  （当初没选「每事件一个 variant」就是为了这个）；否决就是 `on-event` 返回 `some(理由)`
  （只对 `tool_call` 有含义）——**没有 verdict 枚举**。
  每个会话一份常驻实例（`Session::attach_wasm_extensions` 扫 `<root>/extensions/*.wasm`，
  实例与订阅凭据住 `SessionState` 槽）。冒烟 3 条全绿（含扩展否决 `rm`）。
  ⚠ 坑：`Store::new` 后 deadline=0 → 实例化当场 trap「interrupt」；每次进 guest 前都要 `arm()`。
  ⑫ **`tab_panel`**（`ui.tab-open/push/focus/close`）：走 `src/ui.rs` 的结构化消息那一半（`install`），
  —— 只有**一个**出口 `ui::install`（叙事帧是同一个 sink 上的 `ui::Msg::Notice`），但 tab 行带样式档，装不下纯字符串。App 侧 `ext_tabs` + `active_ext`，
  `/tab` 切换、Esc 退出；**v1 不折行不滚动**（取尾部若干行），滚动留 v2。
  ⑫b **对话框 `select` / `confirm` / `input`**（= 早期口头说的 `ask_user`）：对外三个函数、对内一套
  `Ask`；`App.asks` 是**模态队列**（`parallel_tools` 默认开 → 同批两个都问是合法的，拒绝后到的
  等于随机让一个工具失败）。`Esc` 只取消当前那个、`Ctrl+C` 撤全部 + 停回合（不退出）。
  `input` 用自己的单行缓冲（不碰主编辑框），`secret` 只改显示。
  ⚠ **等用户不算超时**：epoch 心跳不管 wasm 在不在跑都在加 → 用户想三分钟，一答完就 trap。
  `Ctx.epoch`（`EpochControl`）记三样：`rearm`（刚等完 → 给整份新预算）/ `awaiting`（续命一格）/
  `budget`；光靠 `awaiting` 救不了 —— 等待期间 wasm 没跑，回调压根不会被调用。有回归测试盯着。
  通道分工（`src/ui.rs` 模块头那张表）：`log` = 一行文本、有 stderr 形态（warn / progress）；
  `ui` = 结构化 + 要回执（status / tab / ask，没有 TUI 就静默或 `Err`）。
  ⑬ **`on-key` 收尾**（含 **护栏**）：`events.on-key(key) -> bool`；宿主在 `hotkey_input()`
  挡掉 `ctrl+c/ctrl+d/esc`（用户唯一的停止通道，pi 那边扩展**能**吞掉它们是靠它的 RPC 第二通道），
  且只喂「像快捷键」的（ctrl/alt 组合 + F1..F12），50ms 上限、fail-open、每实例只告警一次。
  进度：**v1 的 UI 面全齐**（notify / status / progress / tab / on-key）。
  ⑬b **加载入口：一个目录**（`src/extensions.rs`）—— `<数据根>/extensions/` 里 bin 工具与 wasm
  扩展**混装**，按 artifact 自己声明的 facet 分派（`.wasm` 看导出：`manifest` = 工具、`pie:ext/events` =
  扩展、两个都有就都注册；其它文件有执行位 = bin 工具；其余忽略）。**不再有 `tools/` 目录**。
  ⚠ wasm 工具的 manifest **不再是旁边的 `<stem>.json`**（2026-12 删）：组件自己 `export manifest`，
  返回 `{"contract":1,"tools":[…]}` —— 信封是**列表**（一个组件可报多个工具，`run` 按入参 `tool`
  分派），单条形状与 `--schema` 共用 `bintool::Schema`。启动时探一次（2s + epoch）。
  ⑬c **bin 工具（L1）落地**（`crates/core/src/tools/bintool.rs`）：`<exec> --schema` 自报 manifest；**入参只走 stdin**
  （`{"args","config","state","tool"}`，所以「JSON → argv」那整层转译规则不存在）；出参 = stdout 一份 **JSON**
  （`{"body","limits","state","attachments","meta"}`，`tools::Reply` —— **与 wasm 同一份**；
  `header!` 块与 `saved` 指针只由宿主渲染，`limits.lines: 0` = 全文落盘 + 正文空）+ **exit code 定成败**；
  超时/取消/杀进程组复用 `tools::collect`（`stdout`/`stderr` 分开给），正文落盘复用 `ToolBody::fit`
  （动态工具兜底 = 2000 行 / 128 KB，`tools::DYNAMIC_LIMITS`）。
  **L2（`@schema`）已废弃**：自己写的工具一律 L1，只有外部现成 CLI 走 `--help` 推导（L3，未接）。
  `[tools.defaults.<name>]` 原样进 `config`（私有参数**不再需要 `_` 前缀**）；宿主自己只消费 `timeout_seconds`
  （它同时是公开参数，见上面的红线）。
  顺手修了 **`state` 头区从没被消费**（wasm 的 state 往返其实一直没生效）：现在 `settle_output` 里收进会话槽。
  **`examples/computer_use.py` 已迁**成 L1（`--schema` 一行 JSON、stdin 载荷、stdout 一份 JSON 出参、
  `attachments` / `meta` 各归各位；配置键从 `_hdc` 变成 `hdc`，老写法仍认）。`examples/computer_use_ohos.py` 还是
  插件形态（`@tool`）—— **跑不起来了**，等你要时再迁或删。
  ⚠ 保留键 `actions` 已取消（它把 `computer_use` 自己的元数据静默吞了）；工具自定义键现在有固定的家
  （`meta`），撞上宿主保留的 6 个键只丢那一键 + 告警。
  **`examples/wasm-safe-bash/`**（wasm 工具示例，已端到端验证）：跑命令，命中 `rm` 先
  `host.confirm` 问用户；**问不到就不执行**（没有 UI / Esc / 取消都算「不问就跑」的反面）；
  转发 bash 输出时摘掉它自己的 `header!`、只把 `saved` 指针附在末尾。
  同时演示 `confirm` + `call_tool` 两样 host 能力（`docs/wasm-extension.md §10.1`）。
  **Server** 已在 `crates/server/src/` 实现。TUI 仍直调 Rust，Tauri 桌面宿主（`crates/app/`）启动
  `pie server` 子进程，以 stdio JSONL 通信。可选 `web` feature 提供本机 WebSocket，复用 `web/`。
  领域事件走 `observe`，同步策略走 `hook`，旧 `on` 词表保持兼容。见 `docs/events.md`、`docs/rpc.md`、`docs/gui.md`。
  ⚠ 工具链事实：wasmtime v51 的 `component-model-async` 是**默认 feature**（guest 可 async/await、
  有 `future`/`stream`），wit-bindgen v0.63 有 `Task` 句柄；`stackful` 明确「very incomplete」，别碰。
  OHOS：听说 wasmtime 只能用**解释器模式**（Pulley），未实测；没验之前 `.wasm` 在 `target_env = "ohos"` 上视为不可用。
  ✅ **wasip3 + async 已实测**（2026-12，结论与坑见 `docs/wasm-extension.md §11`）：p3 target 有、guest 能写
  `async func`；宿主侧异步 import 走 `HostWithStore` + `&Accessor`，调 async 导出必须 `Store::run_concurrent`；
  p3 guest 要 `wasmtime_wasi::p3::add_to_linker`；**epoch 在 run_concurrent 上照常生效**（但漏了
  `Config::epoch_interruption(true)` 就变空操作）；**async guest 里的同步 spin 会阻塞整条线程**（外层
  `tokio::time::timeout` 都不触发）→ 硬超时只能靠 epoch + 调用必须跑在阻塞线程上。
  ✅ 已确认不做：permission 分层（全开放）、常驻工具档（`repl` 是内置领域）、widget/组件树。

## 外部参考：pi（TS 版）的扩展设计（2026-12 调研）

> 源码 `/home/cc/src/pi`（`packages/coding-agent/src/core/extensions/`）。**同进程**（jiti 加载 TS 模块），
> 所以它能做的事 pie 只能「投影 + 动作通道」地做。详见当时的会话；只记结论：

- **上下文分三档**（能力递增）：`ExtensionContext`（事件）/ `ExtensionToolContext`（工具，+`executeTool`）/ `ExtensionCommandContext`（用户命令，+`newSession`/`fork`/`switchSession`/`reload`）。
  工具拿不到换会话那一档 —— pie 现在所有调用者共享一个 `QUEUED` 白名单，这是值得抄的第一样。
- **读用只读视图、写用方法**：`sessionManager: ReadonlySessionManager` + `abort()` / `compact()`（没有 `setModel`）。
  pie 学不了真引用（插件是子进程），只能 `ToolCtx { actions, …投影 }`。
- **工具只有一条注册路径**：`ToolDefinition` → `wrapToolDefinition(def, ctxFactory)` → `AgentTool`；
  内置（`createBashTool()`）与扩展注册同形，差别只在有没有 ctxFactory。
- **值得抄**：`namespace`（MCP 重名的解，不用拼名字）、`executionMode`（**按工具**声明并发）、
  `defaultActive` + `setActiveTools()`（运行期换工具集）、`promptSnippet`/`promptGuidelines`（工具影响系统提示词）。
- **别抄**：`renderCall`/`renderResult`（同进程 React 式 UI 组件，pie 的 TUI 是折行+高亮的纯文本流）；
  `ReadonlySessionManager` 真引用（跨进程传不过去）。
- 事件表 30+ 且每个 `before_*` 都带 Result（可改写请求/上下文/压缩）—— pie 只有 `tool_call` 可否决，
  差距真实存在，但跟不跟是另一个决定（`docs/extension.md §3` 当初显式砍掉的方向）。
- **派发一律同步**（2026-12-13）：pi 的 `Agent.subscribe` 也是「直接调每个监听者」，只是用 `await`
  把慢消费者变成背压（`rpc-mode` 甚至订一个空 listener 专门卡 stdout）。pie 曾有的
  `send(.., non_blocking)` 后台派发线程（无界 mpsc）**已删**：零生产点、零测试，且只是把
  「拖慢回合」换成「队列无界涨」（`Drop` 里发的 `close` 还会因线程退出而丢）。要异步 ⇒
  监听者自己一行 channel。

## 文档地图

| 想知道 | 读 |
| --- | --- |
| 模块职责 / 数据流 / 代码约定 / 已知限制 | `docs/internals.md` |
| 构建、cargo 与 target、代理与 rustls、OHOS 交叉编译与 TUI、踩坑 | `docs/build.md` |
| 为什么这么设计（历史与来龙去脉） | `docs/CHANGELOG.md` |
| 扩展（`S` 代理 / 事件订阅 / 动作通道） | `docs/extension.md` |
| 工具契约（bin / wasm tool） | `docs/tool-contract.md` |
| wasm 扩展（`Ctx` / WIT / UI / 取消） | `docs/wasm-extension.md` |
| Server / 领域事件 / 桌面和浏览器 | `docs/rpc.md`、`docs/events.md`、`docs/gui.md` |
| `exec` 工具（长活 IPython / history / 图存盘） | `docs/repl-tool.md`（设计脉络；工具已改名 `exec`） |
| 会话级状态（`meta["state"]` / `SessionState`） | `docs/session-state.md` |
| SDK（`Pie` / `Chat`）：API 面、设计原则、架构决策、Files API 文档支持、SDK 踩坑 | `docs/sdk.md` |
| Python 绑定 | `docs/python-bindings.md` |
