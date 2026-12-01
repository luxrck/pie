# pie 内部结构与本仓约定

> **长文**：改代码前读这一份。历史决策与来龙去脉见 `docs/CHANGELOG.md`；构建 / 环境 / 踩坑见
> `docs/build.md`；当前状态、用户偏好与待办见根目录 `MEMORY.md`（会话开始时自动注入）。

## 项目概述

pie 是一个极简的 agent harness，**纯 Rust 实现**（[`pi`](https://github.com/earendil-works/pi) 的 Rust 重实现，名字取自 π 的谐音）：
内置 read / edit / **writ** / **bash** / **repl** 五个工具（`writ` / `bash` 的名字是用户点名的，**不是笔误**）、YOLO 模式（无权限确认、
不做沙箱）、模型走 OpenAI 兼容接口（DeepSeek / Qwen / vLLM / Ollama…）。

本仓库对外有三样东西：可执行文件 `pie`（CLI + TUI）、库 `pie`（核心层，lib 名 `pie`）、
Python 绑定的原生产物（`bindings/pie-py`，`import pie`）。**TUI 与 CLI 参数结构不算对外 API。**

## 目录结构

```text
pie/
├── src/
│   ├── lib.rs        # 核心库入口（模块边界在这里声明）
│   ├── main.rs       # CLI：一次性（子 agent）/ TUI 入口 + sessions/context/files 子命令
│   ├── config.rs     # ~/.pie/config.toml + 数据存储（Storage：目录 + 落盘）+ **system prompt 的分节组装**
│   │                 #   （`SystemPrompt`：preamble / project_context / memory / addendum / runtime）
│   │                 #   + 全局记忆种子 + 项目根/时间工具
│   ├── llm.rs        # OpenAI 兼容客户端（reqwest + 手写 SSE，**无 SDK**）+ 重试 + Files API + 余额
│   ├── state.rs      # 会话级状态：`SessionState` 槽表（工具的长活对象）+ `ReplBlocks`（唯一落盘条目）
│   ├── tools.rs      # 工具层：Tool trait + Registry + read/edit/writ/bash + 子进程管线（grouped / collect）
│   ├── header.rs     # 工具结果的头区：`header! { … }` 块（render / split_header_body / strip_headers）
│   ├── repl.rs       # repl 工具：会话内持久的 IPython（驱动在 src/repl_driver.py）
│   ├── pyhost.rs     # 长活 Python 宿主的传输 + 进程生命周期（repl / pyplugin 共用：一行一 JSON、id 配对、懒重启、按进程组杀）
│   ├── pyplugin.rs   # Python 插件：长活宿主子进程，把 `@tool` 与 `session.on(…)` 装进 Registry / 事件总线
│   ├── shplugin.rs   # shell 插件：一个 `*.sh` = 一个工具（schema 住 shebang 后的注释；标量走 argv、数组/对象走 stdin JSON；零解释器依赖）
│   ├── session.rs    # 会话 JSONL + resume + 回合循环（Session::aturn）+ 附件投递（Files API / 内联 base64）
│   ├── entry.rs      # 会话文件（format 3）：append-only 的 entry 树（第 1 行 header，其余带 id / parent_id）；
│   │                 #   9 种 entry：message / llm_change / cwd_change / title / compaction / system / usage / compaction_event / custom / custom_message
│   │                 #   （`custom` 只剩动态的 `tool:<owner>`；`custom_message` 是扩展注入的上下文；老文件读时归一）
│   │                 #   消息上的本地字段（只进文件、不进 API）：usage / model / effort / thought_ms / source / sections / hidden / synthetic / compaction
│   ├── event.rs      # 事件词汇表（TurnEvent / CompactEvent / SessionEvent…）+ 观察信封 Event + 事件总线
│   ├── action.rs     # 扩展「改实例」的动作通道（Actions 队列 + drain_actions 这个唯一 apply point）
│   ├── pie.rs        # 高层 SDK 面：Pie（配置 + 共享资源 + 默认参数）/ Chat / Batch；无状态调用是 `Pie::llm`
│   ├── dedup.rs      # 去重器（Exact / Simhash / Minhash），喂给 Batch::dedup
│   ├── judge.rs      # 按 rubric 给「回答 + 证据」打分（入口 `Pie::judge`，复用它的重试 / 记账）
│   ├── ledger.rs     # append-only 的 jsonl 数据集（主键去重 + provenance，重跑幂等）
│   ├── cli.rs        # 磁盘维护：会话 / 压缩原文的列表与 GC（`pie sessions` /
│   │                 #   `sessions -l` 的数据源；只读磁盘，不改会话状态。TUI 与绑定同样用它）
│   ├── context.rs    # 三级压缩 + 落盘指针 + gc + 窗口归档目录
│   ├── cancel.rs     # 取消信号（Esc / Cancel）
│   ├── log.rs        # 告警出口（TUI 期间不能直接写 stderr）
│   ├── arch/         # 平台专场（SELinux/内核拒 syscall 时的兜底；按 target_env 分，目前只有 ohos）
│   │   └── ohos/     #   net.rs（getsockopt(SO_ERROR) 同名定义）/ tty.rs（raw 模式 + 窗口大小，要 tui feature）
│   └── tui/          # ratatui 界面（模块划分见 src/tui/mod.rs 顶部注释）
│       ├── app.rs        # 状态机 + 事件循环 + 全部渲染（最大的文件）
│       ├── pane.rs       # 消息流面板：每消息一条 Cell + **自己折行** + 选区切片
│       ├── repl.rs       # REPL 画布（tab 视图：repl 工具的 code / 输出 + matplotlib 图的固定渲染区）
│       ├── markdown.rs   # markdown → Text（按宽度缓存；表格宽度交上游 table_width）
│       ├── palette.rs    # `/` 命令补全（候选表是唯一事实来源，/help 由它生成）
│       ├── files.rs      # `@` 文件路径补全（gitignore-aware 索引，后台建；`@..`/`@/`/`@~/` 实时列目录）
│       ├── input.rs      # 输入框（ratatui-textarea，多行 + 软换行）
│       ├── status.rs     # 底部状态栏 + 输入框 placeholder 文案
│       ├── theme.rs      # 语义色板 / 图标 / spinner 帧
│       └── clipboard.rs  # 读剪贴板图片 + 写剪贴板（长活 Copier）
├── prompts/          # 内置提示词正文（**小写文件名**，`include_str!` 编译期嵌入）
├── bindings/pie-py/  # PyO3 绑定（**自己的 Cargo workspace**，被根 workspace exclude）
├── docs/             # 长文：internals.md（本文件）/ build.md（构建·环境·踩坑）/ CHANGELOG.md（历史决策）
│                     #   + extension.md / sh-plugins.md / python-bindings.md / repl-tool.md / session-state.md
├── MEMORY.md         # 项目持久记忆（运行时被拼进 system prompt；只留当前状态与红线）
└── README.md         # 面向人的总说明
```

## 常用命令

```bash
export PATH="$HOME/.cargo/bin:$PATH"                  # 本机 cargo 不在默认 PATH
export CARGO_TARGET_DIR=$HOME/.cache/pie-target       # 可选：产物放大盘（源码在 9p 盘时才必要）
cargo test                                            # 552 例（lib 533 + bin 5 + 集成 14），不联网
cargo build && cargo run -- --models                  # 端点可用模型
cargo run                                             # 真 TTY + 无任务 → 进 TUI
cargo run -- "任务"                                   # 一次性（子 agent；不落盘、stderr 静音）
cargo run -- -r "接着聊"                              # 恢复最近会话；-s <id|路径> 指定会话
cargo run -- setup                                    # 补齐默认配置文件 + 全局记忆（缺什么写什么）
cargo run -- sessions -l 5 | files list                  # 维护类子命令（另有 files rm / upload）

cd bindings/pie-py                                    # Python 绑定（不联网测试，本地假 SSE 端点）
VIRTUAL_ENV=$PWD/.venv .venv/bin/maturin develop && .venv/bin/python -m pytest tests -q
```

## 约定

### 语言与格式（edition 2024）

- 两个 `Cargo.toml`（根 + `bindings/pie-py`）都是 **edition 2024**（2026-10-07 从 2021 升上来）。
- **条件连写用 let chains**（2024 才解锁）：`if let Some(x) = a && cond { … }`，别写两层嵌套 `if`
  —— clippy 的 `collapsible_if` 会直接指出来。
- 测试里改进程级 env 一律走 `config::set_env` / `config::unset_env`（持 `ENV_LOCK`）：2024 起
  `std::env::set_var` / `remove_var` 是 `unsafe`，直接调**编译不过**（unsafe 那层收在 helper 里）。
- **rustfmt：改完代码顺手 `cargo fmt`**。⚠ 它的 **style edition 默认跟随 crate edition**（现在是 2024）
  → 换 edition 会带来一次全仓格式 diff；仓库保持 `cargo fmt --all --check`（根与绑定各一遍）干净。

### 分层与 feature

- 核心层（`config` / `llm` / `tools` / `session` / `context` / `cli` / `cancel` / `log`）放 lib；
  `src/tui/` 在 `tui` feature 后面，clap 在 `cli` feature 后面。绑定侧用 `default-features = false`
  依赖本库 → TUI 那堆依赖**真的**不进依赖图。
- `main.rs` 只 `use pie::…`，**不要**再写 `mod xxx;`（那会变成第二份编译单元）。模块声明只住 `src/lib.rs`。
- TUI / CLI 参数结构不进 lib 的对外承诺；lib 目前**全 pub**（M0 的临时状态，收紧要等绑定 API 稳定）。
- **命名**：拿 `Config` 当参数 / 变量就叫 `config`（**不要 `cfg`**）；绑定内部从 `PyConfig` 里取出的核心配置叫 `core_config`。

### 工具层

- **一个工具 = 一个结构体**：字段即参数、doc 首行即 `function.description`、非 `Option<T>` 即必填、
  `#[schemars(skip)]` 即私有参数；schema 由 `#[derive(Deserialize, JsonSchema)]` 派生，**没有自写宏**。
  加工具 = 写结构体 + `impl Tool` + `Registry::new()` 里加一行 `.with_tool::<T>("名字")`。
- 实现**直接写在 `impl Tool` 的 `call` 里**（`let Self { .. } = self;` 解构，没有 `_impl` 转发层）；
  只服务单个工具的辅助逻辑（图片嗅探、字节预算、头部截断、全文落盘、edit 诊断）都就地写，
  模块级只留 `head_prefix` / `tail_lines` / `format_*` 这类被多个工具共用的小事（头区的渲染/解析住 `header.rs`，不在这里）。
- **会话级状态只有一处容器**：`state.rs` 的 `SessionState`（`TypeId → Arc<T>` 槽，`ToolCtx.state` 下发；
  `repl` 的 IPython 宿主、`read`/`edit` 的读快照、`ReplBlocks` 都住这儿）。`Session` 建一份、
  每次工具调用 clone 进去。⚠ **落盘的键仍写在 `Session::save` / `load` 里**（`meta["state"]`）：
  会话文件是对外契约，不该随「槽里有什么」漂移；目前只有一个可落盘条目，所以**没有**注册表那套。
  有状态的工具（`repl` 的长活 IPython）用 `ctx.state.get_or_init::<T>(…)` 存长活对象——同一 `Session`
  共享、不同 `Session` 各一份。**别把它放 `Registry`**：registry 会被多个 session 复用（绑定的常见用法）
  → 状态会串台。目前两个用户：`repl` 的长活 IPython；`read` 写、`edit` 读的 `ReadSnapshots`
  （会话级 read 快照：路径 → 整文件 hash + **读过的行区间**（多次局部 read 合并、文件一变就重置），
  用来把 `oldText` 找不到分成「你抄错了 / 你手上那份是旧的 / 你压根没读过这一段」—— **只记行号与 hash，不存内容**）。
- **`repl` 的输出头区总报解释器状态**（`repl.rs::headers`，数据来自 driver 的 `Namespace`）：
  头区的 `repl`（变量数）/ `defined`（名字清单）/ `new`（本次新增）。为什么每帧都报：模型看不到
  解释器内部，而**压缩会把那些代码块一起卷走** —— 状态得由每次执行自己带回来（让模型另发一次
  询问 = 白搭一次往返）。
  为什么放**头区**：`head_prefix` 保留的是开头，超限截断/落盘时它得跟着走。
  ⚠ driver 没上报（`state: None`）就不加那些键 —— 与「上报了、是空的」（`repl: 0`）是两回事。
  ⚠ `repl` 的 `function.description` 走 **`#[schemars(description = …)]` 显式给**（不再加 doc 注释）：
  schemars 会把 doc 里的单换行**合并成空格**，而那份描述要多行（同 `Edit`）。改它 = 改模型选工具时的判据 ——
  往「什么时候该用 repl」的方向写（多段 Python / 贵的准备 / 画图 → repl；一次性命令 → bash）。
- **解释器里有 `history()`（历史即数据）**：读的是 `Session::write_transcript` **每轮开头**
  重写的转录快照（临时目录 + 会话路径 hash，经 `PIE_TRANSCRIPT` 交给 driver）。
  ⚠ 它同时同步进 `user_ns_hidden`（IPython 藏 `exit` / `quit` / `open` 的同一招）→ 不出现在
  `defined` / `new` 的名字清单里（发现渠道是工具描述）；⚠ 只管**显示**，`history = 5` 照样盖掉它。
  为什么不直接读会话文件：
  它**只在退出 / `/save` 时**落盘，会话进行中根本不存在（一次性会话更是永远不落盘）。
  压缩指针（`turn` / `session`）在 **Python 侧展开**（`_read_records` 认 JSONL 与 JSON 数组两种形状）；
  工具输出只给 `full_output_path`、**不**把全文塞回来（那正是它当初落盘的原因）。
  为什么值得做：我们的压缩本来就**无损**（原文都在盘上），缺的是**可达性** ——
  `[轮次原文已保存: path]` 是散文里的一个路径，要模型记得去 `read`；`history()` 把引用变成**可编程遍历的数据**。
- **`repl` 跑过的代码住进 system prompt 末尾那节（`<runtime>`）**（`meta["state"]["repl"].blocks`）：压缩会把 `tool_calls` 删掉，
  所以 `Session` **每轮开头**把消息里新增的 repl cell 收进 `repl_blocks`（**独立于压缩**、按 call id 去重、
  上限 `REPL_BLOCKS_MAX`=24 个 / 每个 `REPL_BLOCK_MAX_CHARS`=2000 字符）；而**那节只列
  id 已不在 `messages` 里的那些**（= 被压缩带走的），还在对话里的不重复列。
  两条性质因此白拿：两次压缩之间那节**逐字不变**（前缀缓存不受影响）；只有真被压走东西的那一刻才变
  —— 而那一刻缓存本来就全废了（`compact_turns` 一次压掉所有已完成轮，失效点紧跟最后一条幸存摘要）。
  ⚠ 重拼点在两处：`aturn` 开头 + 每次 `maybe_compact` 之后（`stats` 全 0 就不动，别白打缓存）；
  它住在 `system_prompt::runtime_state()` 里 → 是提示词的最后一节 `RUNTIME`
  （`refresh_runtime_state` 只 `set` 这一节，放前面会被后加的节顶掉顺序）。cap 之外还有窗口成比例的字符预算。
- 两条编译器定的规矩：trait 里必须写 `-> impl Future<Output=…> + Send`（`async fn` 表达不出 `Send`；
  impl 里仍可写 `async fn`）；`#[schemars(...)]` 必须写在 `#[derive(JsonSchema)]` **之后**。
  schemars 另有两个坑：doc 的单换行会被合并成空格（多行描述用 `#[schemars(description=…)]`）、
  嵌套结构体**不能**加 doc。
- **输出协议**：`header! { … }` 块（可选）+ 空行 + 正文。头区的语法与解析只有一处定义
  `src/header.rs`（严格 JSON object、0 键不输出、1 键单行、多键多行；`render` / `split_header_body` /
  `strip_headers`）—— 它是**给模型与程序的元数据**（`lines/total/next` / `replaced` / `wrote` /
  `saved` / `repl` / `status`），不是散文；给人看的界面用 `strip_headers` 剥掉。宿主消费的键
  （`state` / `attachments`）用 `header::take` 在读的那一头就摘掉 —— 它们不是给模型看的。
  **结局是结构化的**：`ToolOutput.status: Status`（`Success` / `Failed` / `Cancelled` /
  `Timeout { secs }`）→ `TurnEvent::ToolResult.status`（界面画 ✓/✗/⏹/⏱）→ tool 消息的
  `Message.status`（`-r` 回放用）。取消与超时**不再**靠「正文 == `CANCEL_TEXT`」或 `128+信号号`
  去猜（后者与「程序自己 exit 137」不可区分，已删）。
  唯一会自动补的头：**零输出失败**（`grep -q` / `test` / `false`）→ `status: "failed"`，
  否则模型只拿到空串、分不清成败。旧会话的布尔 `Message.failed` 靠 `legacy_failed` 兼容读。
- **落盘判据：不可再生才落盘**。bash 的 stdout 进程一结束就没了 → 全文落盘 + 头区 `saved`
  （文件在就再加 `bytes`）指针（超限只留开头）；read 的内容可再生（原文件还在、自带 offset
  分页）→ 头区给 `next`（下一段的 offset），**不落盘**。
- **落盘路径是结构化的**：`Tool::call` 返回 `ToolOutput { headers, body }`（`body.spill` 只有 bash / repl / pyplugin
  超限时给），消息层**进历史前**就把压缩元数据设好（`msg.compaction = Some(Compaction::tool(&path))`
  —— 变体即级别，与 `CompactEvent` 的 Tool / Turn / Session 一一对应）
  —— 别再拿正文里那行指针去嗅探（`extract_spill_path` / `mark_tool_spill` 已删，连带那个
  「read 回来的源码字面量会被误判」的坑一起没了）。⚠ **没落盘就别设**：`Compaction::Tool` 的定义就是
  「输出已落盘」，而 `compact_tools` 靠 `>= 1` 跳过已压过的消息 → 乱标会让工具级压缩永远压不动。
  **序列化只有一个出口 `ToolOutput::to_text()`**（头区 → `saved` 指针 → 正文）：`saved` / `bytes`
  由它从 `body.spill` 生成、`status` 镜像也由它注入，**工具里不再手写**（以前同一件事两处表达）；
  `ToolBody::fit(ctx, full, limits)` 是截断/落盘/前缀的唯一入口（前缀 = `ctx.name` = 工具名，
  由 `Session` 分发时填）。没有 `Deref<Target = str>` 了：要文本调 `out.to_text()`（旧的
  `out.starts_with(…)` 得改成 `out.to_text().starts_with(…)`）。
- bash 起进程必须独立进程组（`process_group(0)`）+ 取消/超时按组杀：只杀 `bash` 会让
  孙进程变孤儿并持有管道写端，等待被卡到子孙自然退出。**原语只有一份**：
  `cancel::kill_group(pid, sig)` + `cancel::{SIGINT, SIGKILL}`（bash / `pyhost` 都调它）。
  shell 名/选项只住 `impl Bash` 的 `const SHELLS` / `SHELL_FLAG`（Unix `["bash", "sh"]` + `-c`；否则 `["cmd"]` + `/C`），
  起进程一律走 `tools::spawn_shell`（`bash` 工具与 TUI 的 `!cmd` 共用），别在别处再写字面量。
  ⚠ 候选要逐个试：**没有 bash 的系统（OHOS / busybox / alpine）上 `execvp("bash")` 报的是
  `EACCES` 而不是 `ENOENT`**（PATH 里那个目录不可读）→ 两种错都得换下一个候选，否则模型一跑
  `bash` 工具就只得到一句 `Permission denied`。
  ⚠ **两根流都得读**：unix 上 stderr 被 `dup2(1, 2)` 并进 stdout（顺序稳定），Windows 上没有
  `pre_exec` / dup2 → stderr 是**另一根管道**，不读就会在命令写满缓冲（约 64KB）时把它卡死、
  而那些字一个也看不到。起进程的公共 configure 是 `tools::grouped`（独立进程组 + stderr 并进
  stdout）、收输出是 `tools::collect`（读两根流 + 超时 + 取消；`Ended` 三态**都保留已读输出**）
  —— `Bash::call` / shell 插件 / TUI 的 `!cmd` 共用这一份；Windows 上按「stdout 之后接 stderr」
  拼（顺序不保证，但字不丢、不卡）。
- **Python 插件 = `<root>/plugins/*.py`**（`~/.pie/plugins/`，存在即加载；一个文件可只写 `@tool`、只写
  `session.on(…)`、或两者都写）。宿主在首行清单里报 `extensions.subscribe`；Rust 侧读成
  `Registry.extensions`（`ExtensionHook`），由 `Session::attach_extensions` 挂到会话事件总线上。
  `tool_call` 前那一下走 `bus.ask` → `pyplugin::deliver`（写帧 + `block_in_place` 等回话）→ `deny` 落成
  `[策略拒绝] <理由>`；**失败一律 fail-open**（异常/超时/宿主没了 → 放行 + 告警）。
- **shell 插件 = `<root>/plugins/*.sh`**（同一个约定目录，`.py` / `.sh` 各归各家）：**一个脚本 = 一个工具**，
  一次调用 spawn 一个进程（无长活宿主、无解释器依赖；契约见 `docs/sh-plugins.md`，示例 `examples/*.sh`）。
  进程管线只用 `tools::{grouped, collect}`（进程组 / stderr 归并 / 超时与取消杀组都在那儿），
  本模块只负责 exec 认 shebang（退 `sh`）、参数投递与 schema 解析；名字规则走 `tools::valid_tool_name`
  （两个插件后端共用）。
  - **schema 住 shebang 后面那段注释里**（`# schema! { … }`，括号配平即止，每行剥 `#` + 一个空格）：
    脚本自己就是全部事实 —— `./tool.sh` 与「被 pie 加载」看到同一份文件，不需要清单文件。
    认四个键：`description`（字符串或数组）/ `parameters` / `timeout_seconds`（默认 120）/ `name`（默认文件名主干）。
  - **参数三条投影（同一个 args）**：① argv `--键名=值`（顶层标量各一个：bool → `1`/`0`、数字按
    JSON 字面量、字符串原样；不经 `sh -c`，所以引号 / 空格 / 换行都安全）；② **stdin 一行 compact
    JSON**（数组 / 对象只能从这儿拿，脚本 `$(cat)` 或 `jq` 自取）；③ `PIE_ARG_<键名>` 环境变量
    （老脚本兼容，新脚本别依赖）。**私有参数 `_` 开头**照样 `--_file=…` 送（另给 `PIE_ARG__file`）。
  - 环境只有：`PIE_HOME` / `PIE_TOOL`（工具名）/ `PIE_STATE_DIR`（`$PIE_HOME/state/<工具名>`，
    存在即建 —— 跨调用状态**唯一**的去处）/ `PIE_PLUGIN_DIR` / `PIE_ARG_*`。
  - **stdout = 正文**；stderr **并进正文**（`grouped` 的 `dup2`，与 bash 一致）；`status` 走结构化
    字段；超限落盘走 `ToolBody::fit`（同一份截断 / 落盘 / `saved` 规矩）。
  - 头区的 `attachments`（路径 / 路径数组 / `{"path","purpose"}`）= 要交给模型的图与文档
    （脚本截图**不必**让模型再 `read` 一遍）：宿主消费的键，`Session::settle_output` 投递前摘走、
    按扩展名解析成 `Attachment::{Image,File}`，与 `read` 同一条投递路。
  - **一次调用一个进程**：临时件走 `mktemp -d` / `$TMPDIR`，产物才进**会话目录**的 `files/`（内容寻址，
    会话删了副本跟着走）；会话级的那几行走 stdin / `header! { "state": … }`，工具级缓存写 `$PIE_STATE_DIR`。
- **工具的会话级状态 = `meta["state"]`（扁平键）**：内置 `repl`（`{blocks, images}`）+ 插件工具
  （键 = 工具名，值是**裸 JSON**，形状由工具自己定）。三条通道：Rust 拿 `ToolCtx.state` 的类型；
  Python 工具声明 `S: SessionProxy` 作**第一个位置参数**、读写 `S.state`（调用返回时整份提交）；
  shell 插件 stdin 进 `{"args","state"}`、头区 `header! { "state": … }` 出（宿主摘掉，模型看不到）。
  ⚠ **没有注册表 / `Persisted` trait**（内置条目就 `repl` 一个，`Session::save`/`load` 里写死两段）。
  事件回调签名是 **`fn(S, event)`**（`S` 永远在第一位，工具与事件一致）；事件帧按事件分级带 `state`
  （`tool_call` 带该工具那份、delta 不带、其余带全量），事件里 `S.state` 只读。
- **长活 Python 宿主只有一套传输**：`src/pyhost.rs`（`repl` / `pyplugin` 都用它；扩展宿主也走这条）。协议是
  **一行一条 JSON + 首行清单**（启动失败在 `start` 就暴露）+ `id` 配对（应答可乱序）+ 读线程
  独占 stdout（`read_line` 不是 cancel-safe，进了 `select!` 会留半行）+ 进程代防串台 + 懒重启。

### 会话、上下文、模型层

- **一个会话 = 一个目录** `~/.pie/sessions/chat-<unix 秒>-<微秒>/`：`meta.json`（usage / windows /
  title / cwd / 压缩流水 / `state`）+ `messages.jsonl`（无 `__meta__` 首行）+ `context/` + `windows/`；
  首次 `save` 才建目录，顺序 `meta → messages`（宁可重复不可丢失）。resume 时按 `windows` 重建窗口摘要。
- **JSONL 落盘要转义「行分隔类」字符**（`session::json_line` / `escape_control_chars`）：serde_json 只转义 C0，
  C1（U+0080–U+009F）与 U+2028/U+2029 会裸着落盘——JSON 里合法，但 `splitlines()` 那一类读者会把
  **U+0085 当换行**，一条消息被劈成两半、整份会话读不出来。session 文件与 `/clear` 的窗口块都走 `json_line`。
- 本地专有字段（`compaction` / `synthetic` / `thought_ms`）
  **绝不能进 API 请求体**：发给模型前统一过 `Message::to_api()`。⚠ 它的 `tool` 分支必须**原样
  透传 `Content::Parts`**（`read` 读到的图就挂在那儿 = `[{text}, {type:file, file_id}]`）——只取
  `Text` 会把整条 content 吞成空串，模型收不到图（2026-10-27 修过一次）。`thought_ms` = 这条回复「思考」了多久
  （`session::ThoughtClock` 量：首个 reasoning 增量起算、首个正文增量停下）；**回放靠它还原**
  `• Thought for 3.4s` 那行——不落盘的话退出再 `-r` 就没了（非流式没有增量事件 → None）。
- 目录分工别混：压缩原文与 `/clear` 窗口块都在**会话目录**里（`context/` / `windows/`，删会话即回收）；
  附件副本（图 / 文档）也在会话里（`files/`，内容寻址，跟会话一起被删）；全局 `~/.pie/files/` 只剩
  「没有会话语境的兜底」（ephemeral 会话 / 单测）。
- **压缩水位只认服务端上报，不做 token 估算**：`maybe_compact(messages, config, reported)` 只看上一次
  `usage.prompt_tokens`（`reported` ≥ `soft_limit()` 就压，工具级 → 轮次级，各级压到不能再压）；
  `reported` 为 `None`（本次会话还没发过请求）就**不压**。**整窗口归档（`/clear`）不在自动路径里**：
  换窗口会让当前轮的工作记忆只剩摘要（模型「失忆」），**只由用户手动触发** —— `Session::clear_window`
  调 `context::compact_session(messages, config, storage)`（`config` 就是 `&SessionCompaction`，head/tail 在它里；
  整窗口 → `windows/`，重开成 system + 摘要链；返回 `std::io::Result`——错误上下文由 `Storage::write_atomic` 统一带上路径）。
  `message_tokens` / `messages_tokens` / `Message.raw_len` / `raw_tokens` 已全删；单条消息的有界由工具层负责
  （`read` / `bash` 的 `_max_lines` / `_max_bytes` + 超限落盘），判据失手由「400 上下文超限 → 再强压一次工具级/轮次级
  再发，压不动就报错（提示 `/clear`）」兜底（`LlmError::is_context_overflow`）。
- **压缩事件是类型化的 `context::CompactEvent`**：落盘 `{kind, ts, path, hash, summary?}`
  （`#[serde(tag = "kind", rename_all = "lowercase")]`，variant `Tool` / `Turn` / `Session` ↔ `kind` 值）；
  `level` 与 `raw_` 前缀都已去掉（旧会话靠 serde alias 读回；`referenced_raw_paths` 裸读 `Value` → `path` 优先 / `raw_path` 回退）。
  `maybe_compact` / `compact` 返回 `(CompactStats, Vec<CompactEvent>)`（**没有回调参数**），
  `Session.compaction_events: Vec<CompactEvent>` 随 `__meta__.compaction_events` 落盘 ——
  它是**内部记账**（gc 保护原文 / `/stat` 计数 / resume 登记窗口），**别往 `TurnEvent` 里塞**（那是可丢的展示流）。
- **磁盘布局与落盘都住 `config::Storage`**（一个 root + `sessions()` / `context()` / `files()` / `windows()` + `store(StoreType)`；
  `StoreType::{Blob,Raw,Window}` 分别对应图片副本 / 压缩原文 / 窗口块，目录、命名、0o600、原子写都在那儿）。
  `Config.storage` 是默认值（`PIE_HOME` → `./.pie` → `~/.pie`），`ToolCtx.storage` 把它带进工具层（bash 全文落盘要用）。
  **别再读环境变量、别再拼目录字面量**；测试用 `Storage::at(临时目录)` 注入，不必改进程级 `PIE_HOME`。
  真要给某一档喂进程级 env（如 `PIE_HOME` / `OPENAI_API_KEY`）→ 持 `config::ENV_LOCK`，并用
  `config::set_env` / `config::unset_env`（2024 edition 起 `std::env::set_var` / `remove_var` 是 `unsafe`，
  那层 unsafe 收在 helper 里；直接调 `std::env::…` 编译不过）。
- **执行旋钮按次传**：`Session::aturn(input, max_steps, parallel_tools, request_options)`
  （`on_event` / `cancel` / `stream` 都已不在形参里：前两者改走会话级 —— 事件走 `Session::on(kind, f)`
  订阅（`aturn` 不再按次收回调），取消信号是 `Session` 的字段；`stream` 进了 `RequestOptions`）；
  `--max-steps` / `--no-stream` **不进 Config**（CLI 直接传，TUI 经 `tui::run` 带下来）。
  `request_options: llm::RequestOptions<'_>`（2026-10-04 加；**参数名就叫 `request_options`**，别缩写回
  `options` —— 同「`Config` 当参数就叫 `config`」）是**按次的请求覆盖**，而且是**按协议分的 enum**：
  现在只有 `ChatCompletions { reasoning_effort, response_format }`（将来支持 Responses API 就是加一个变体，
  调用点那串参数不动）；`LlmClient::complete` / `stream` 也各收一个（同义）。
  `reasoning_effort: Option<&str>`（`None` = 用客户端的，空串 / `none` = 关闭思考）、
  `response_format: ResponseFormat`（`Text` 默认 = **不发**该字段）；`Default` 是**手写**的
  （`#[default]` 只能标在 unit 变体上）→ 调用点写 `RequestOptions::default()`。绑定侧
  `turn` / `aturn` / `turn_future` / 模块级 `run` / `arun` 都透传（字符串 `response_format` 走
  `crate::parse_response_format`，在持 GIL 那层调）。
- 重试收敛成唯一驱动器 `LlmClient::with_retry(what, op, decide)` + `Retry::{Backoff, Now, Give}`；
  流式只在**还没吐过增量**时重试；400 拒 `stream_options` → 摘参数立刻重来（不占重试额度）。
  `Retry-After` 优先，夹在 `[1.0, 60.0]`。
- 附件投递在**构造消息之前**定：`read` 直接造、插件（`*.sh` / `*.py`）从头区的 `attachments` 交 →
  `Attachment::{Image,File}` → `Session::settle_output` 备齐附件（顺手摘掉那个键）、
  `Message::user_with_attachments` 一次成型
  （`[{type:text}, {type:file, file_id}]` 或 `[{type:text}, {type:image_url, …}]`）。
  ⚠ **附件不挂 tool 消息**（2026-11-29 实测：tool 消息里的 `file` 块服务端只当图片，文档会被
  `uploaded for OCR and cannot be used as images` / `unsupported image` 顶回来）→ 图与文档
  **同一条路**：紧随 tool 消息的一条 `synthetic` user 消息（不计轮次、不是压缩边界、TUI 不画）。
  图的两条路：`files.api` 上传拿 `file_id`（历史里只存 id）；否则 / 上传失败且 `image_fallback` →
  **内联 base64**（`INLINE_MAX_BYTES` = 8MB，超了只告警不内联）；都不行就不送。
  文档只有上传一条路。`file_id` 中途失效 → `downgrade_file_blocks` 换成文本占位 + 重试一次
  （带 `cannot be used as images` 的老会话也走它自愈）。
  `expires_after[anchor]=created_at` + `expires_after[seconds]=N`（发 JSON 串会被当永久件收下）。
  ⚠ `compact_tools` 目前只压 `Content::Text` → 带图的 tool 消息（正文只有一行标记）会整条跳过，
  这是有意的（本来就短）；将来出现「长正文 + 图」再在那儿支持。
- 取消：`cancel::Cancel`（`AtomicBool` + `Notify`，`notify_waiters` 不补发 → 先查标志再 await）。
  收尾必须保证序列合法：未执行的 `tool_call` 补 `CANCEL_TEXT` 的 tool 消息 + 历史写一条 `CANCEL_TEXT`
  的 assistant 消息，并作为本轮答复返回。
- **扩展的「改实例」走动作通道**（`src/action.rs`）：宿主发 `{"call":N,"session":…,"method":…,"args":…}`
  → `Registry` 按 `session_id` 路由到那个会话的 `Actions`（`Session::attach_extensions` 里登记）；
  **立即档**（不碰 `&mut self` 的，如 `cancel`）当场办，**排队档**入队，由 `Session::drain_actions()`
  在 `aturn` **每步开头**执行（唯一 apply point —— 那里上一批工具已回填、无悬挂 `tool_call`）。
  ⛔ 白名单只有 `Session` 上**已有**的公开方法（不给扩展加新 API，见 `docs/extension.md` §3）；
  ⚠ 帧的两个方向各用各的键（`id` = Rust 发起，`call` / `call_reply` = 宿主发起）。
- **失败也要留一条 assistant**：模型请求出错（网络 / 服务端 / 协议）时不直接 `return Err`，
  先 `push_error_turn` 把 `[请求失败] <错误>` 写进历史再抛——`push_user` 已经进了一条 user，
  不补就留下「没人应答的提问」。CLI 的会话模式（`-r` / `-s` + 任务）在 `Err` 上**也要 `save()`**
  再 `return 1`；TUI 本来就是退出时一定存。

### TUI

- **视图是 tab**（`Chat` / `Repl`）：`←`/`→` 在**输入框为空时**切（非空时它们是输入框的光标键）、`/repl` 进、
  `Esc` 回、`PgUp`/`PgDn`/滚轮滚**当前**视图；状态栏最左是 `cr` 视图指示（`Tab::label()` 各一个字符，
  `c`=对话 / `r`=画布；当前那档 accent+bold、另一档 muted）。
  REPL 画布 = `src/tui/repl.rs`（`Repl`；记录 `repl` 工具的 code/output），`App::render` 在 Repl tab **整块跳过**
  消息流那条渲染路径（`else` 分支里）。**别把画布塞回消息流**：独立 Rect 是固定的 → 贴图
  （ratatui-image）不会被滚动反复重传。
- **REPL 画布能贴图**：`repl` 里 matplotlib 出的图走**结构化通道**（`repl_driver.py` 在 `post_execute`
  扫还开着的 figure（⚠ 判重按**内容 sha256**，**别**再 `plt.close("all")`：关闭会把 figure 从 pyplot 注销
  → `get_fignums()` 看不到它，跨 cell 增量改同一个 `fig` 就永远抓不到） → `Reply.images` → `ToolOutput.attachments`（`Attachment::Canvas`）→ `TurnEvent::ToolResult.images` → **浮在画布右下角**的**固定 Rect**
  （文本仍占**整块**画布；浮层默认占画布 40%（`IMAGE_RATIO_DEFAULT`）、上限 60 行，`Image` 贴到该区右下角；`Repl::zoom` 调比例
  —— **滚轮悬在图上**就是缩放，见下面鼠标那条），
  `ratatui-image` 渲染；显示的是**跟随滚动位置**的那张（滚到哪条记录就显示那条的图，那条没图就往前找最近
  一张，见 `Repl::pick_image`）——固定 Rect 才不会因滚动重传，而 `Protocol` 编码一次、区域变了才重编）。⚠ 协议档位**只按环境变量定**
  （`tui::pick_terminal_protocol`）：**别用 `Picker::from_query_stdio`** —— 它把「读终端回应」丢到独立
  线程，超时后那个线程杀不掉、会跟 crossterm 抢 stdin（实测 `←`/`→` 直接失效）。WezTerm 系（含 Kaku）
  只有 iTerm2 无 bug。**图能活过重启**：driver 的临时 PNG 由 `repl.rs::format_reply` 转存成内容寻址副本
  `files/img-<hash>.png`，`Session::settle_output` 把 `call_id → 路径` 记进 `meta["state"]["repl"].images`，
  `Repl::from_messages(messages, &images)` 按它把图填回对应记录（**画布图不上传**，所以不在
  `Session.files` 那张上传缓存里）。
- **贴图的 `FontSize` 必须等于终端真实字符格**（`pick_terminal_protocol` 用 `crossterm::terminal::window_size()`
  的 `xpixel/ypixel ÷ 列/行` 现问，问不到才退回 10×20）：iTerm2 协议是按**像素**发图的
  （`1337;File=…;width=Npx`），终端就照这个像素数 1:1 画 —— 猜错多少，图就按那个比例缩错多少
  （本机 Kaku 是 20×58，用默认 10×20 算 → 图只有应有尺寸的一半，还顶在浮层左上角，看上去像「小图浮在画布中间」）。
- **告警不能直接写 stderr**：raw mode + 交替屏下写 stderr 会砸花屏幕（ratatui 只重画变化的单元格，
  那些行永不恢复）。一律走 `log::warn`（`App::run` 装了出口就是消息流里一条 `· …`，没装就 `eprintln!`）。
- **终端开关走 `tui::init_terminal()` / `restore_terminal()`（别直接叫 `ratatui::init()` / `restore()`）**：
  一般平台它就是 `try_init()` / `restore()`；OHOS 走 `src/arch/ohos/tty.rs`（`target_env = "ohos"` + `tui` feature）
  —— 那里的 SELinux 对继承的 pty fd 只放行 `TCSETSW`/`TCSETSF`（crossterm 的 `TCSANOW` 回 `EACCES`，
  `ratatui::init()` 当场 panic），而且 `hdc` 的 pty 恒报 0×0 → 退 `Viewport::Fixed`（`COLUMNS`/`LINES`，缺省 80×24）。
  同目录的 `net.rs` 是另一层（`getsockopt(SO_ERROR)`）；两者都是「OHOS 上跑起来」的必要条件，住 `src/arch/ohos/`。
- **「聚焦才亮」的样式只在色板里定义一次**（`Palette::style_emphasis` / `style_caret` / `style_selection`）：
  `tui::run` 开 `EnableFocusChange` → `Event::FocusGained/FocusLost` 进 `App::focused`（初值 `true`），
  再一路传给各视图；各视图**不该**自己再写一遍「失焦就 muted」。
- **宽字符的后半格得自己擦**：`BufferDiff` 不重画宽字形后面那格 → `Input::render` 每帧用 `StaleTail`
  把「已写区间右边、上一帧写过的那段」标 `CellDiffOption::AlwaysUpdate` 强制重画（只在**行变短**那帧，
  静止帧零开销；且**只标已写区间之外**——写正文里那格会把汉字擦掉半个）。
- **终端光标位置 = 输入法的锚点**：每帧 `App::run` 在 `terminal.draw` **之后** `terminal.set_cursor_position(插入符)`，
  否则 IME 候选框会停在「上一帧 diff 最后写入的那一格」（点一下消息流候选框就会跑过去）。
- 消息流**自己折行**（`Pane::layout` **增量**重排：`frame_key`（宽度/简洁/配色）+ 每条 cell 的 `cell_key` 都没变就整块复用；每条消息一个 `Cell`，`CellBlock::rebuild(&Cell, palette, width, lean)` 重建这一块）：折行**只有一份出口**
  `CellBlock::push_line` → `pane::wrap_segments`（`WrapMode` 两档，**生产走 `WordOrGlyph`**：词级断行 + 超长词退回逐字硬断，规则对齐
  `ratatui-textarea` 的 `wrap_word_chunks`；`Glyph` = 纯逐字硬断。没有 `WRAP_MODE` 常量，档位就是调用点那个字面量），`PREFIX_CELLS` / `char_width` 也在那儿；用户消息只交代 `indent = PREFIX_CELLS` + 首行 `› `（续行与其余逻辑行
  由 `CellBlock` 补等宽空白），折行宽度 = `width - indent`。`Row` 自描述：`indent`（复制时跳过）+ `continues`（软换行的续行，复制时拼成一行，
  `Pane::slice_text` 按它决定插不插换行）。**`Cell` 是纯数据**（`&[Cell]` 就能排）：markdown 渲染缓存不住 cell 里，而是与
  **per-cell 的显示行 + 它自己的 markdown 缓存**（`blocks: Vec<CellBlock{rows,key,md}>`，与 `cells` 下标一一对应）同居 `App.pane`；`Pane::total()` 是显示行总数、`Pane::iter()` 按顺序迭代、越界项每次 `layout` 清掉。滚动偏移按折行后的
  显示行算（`scroll_from_bottom` 两端都夹：0 = 贴底跟随、`max_scroll()` = 贴顶；`render` 里再按当帧夹一次，内容变短也不留旧偏移）。
- **输入框是普通编辑器**（`input.rs`）：软换行固定 `WrapMode::Glyph`（逐字断，**不跟消息流的档位对齐**——它复刻的是控件那份折行）、左边不留 gutter / `› `；
  边框交控件渲染（`set_block`），内容区（`inner_rect()`）就是渲染时从同一个块里取的那块（记在 `Input::inner`，不再手推边框）；插入符位置问控件 `screen_cursor()`。它的 `screen_rows`
  是**控件 Glyph 折行的复刻**（鼠标命中 / 框高 / 残影擦除 / 视口滚动复刻用），钉在 `input::screen_rows_matches_the_widget_wrapping`。
  滚轮**按位置分派**：悬在输入框上且它真能滚（`Input::overflows`）→ 滚输入框；REPL 画布下悬在
  **图浮层**上（`Repl::image_area()` 是上一帧记的矩形）→ **缩放那张图**（`Repl::zoom`，`ScrollUp` = 放大，20%–100%）；否则滚当前视图。
  鼠标捕获为滚轮常开 → 框选/拖选都得自己做，写完剪贴板用长活 `Copier`（每帧新建再 drop 会砸屏 + 复制不生效）。
- **滚动条（消息流与 REPL 画布各一份）**：当前视图右缘**固定**留 1 列（`bar_w = body.width > 2`）——因为折行宽度与 markdown 缓存键都吃 `width`，
  「有溢出才留」会让跨阈值那一下换宽度 → 整段重排 + 缓存全失效；因此没溢出时**只是不画**（`ScrollbarState` 的 thumb 会铺满，很难看）。
  画法只有一份 `App::render_scrollbar`——⚠ 它的 `ScrollbarState::new(...)` 传的是「**可滚位置数**」`total - height + 1`，
  **不是总行数**：ratatui 的 `position` 满量程是 `content_length - 1`（`thumb_start = position*track/(content-1+viewport)`），
  传总行数会让分母多算 `height - 1` → 滚到底 thumb 也只到轨道 `total/(total+height-1)` 处、永远贴不到底。
  换算只有一份 `App::scrollbar_jump`（线性映射，不按 thumb 尺寸抓取），它按 tab 分派：
  消息流改 `scroll_from_bottom`，画布交给 `Repl::jump_to_row`（行数/顶部行是 `Repl` 上一帧渲染时记的 `total` / `top`：
  画布视图下 `App.body` 是空的，滚动条只能问它自己）。
  `surface_at` 有三种面：输入框 > 滚动条 > 消息流（`body` 已经是**不含**滚动条列的那块；画布视图下 `body` 为空 → 画布本身不成框选面）
  → 输入框与状态栏在垂直布局的下面几行，完全不受影响。
- 多行粘贴必须自己 `EnableBracketedPaste`（`ratatui::init()` 不开）。
- ⚠ `App::render` **每帧全量重排**：`Pane::layout` 走完全部 cells，再把全部行克隆给 `Paragraph`（唯一缓存是 markdown 渲染与 per-cell 显示行，住 `App.pane`）。
  每个终端事件 / 每个流式 delta / 每 66ms tick 都跑一帧，**没有 dirty 标记**（ratatui 的 diff 只省终端写入）；长会话是已知瓶颈
  （实测与三条治法、以及「改用终端 scrollback」的取舍见 `docs/CHANGELOG.md` 2026-09-28）→ 别往 `render` 里再加 O(历史) 的活。
- lean 模式（`[tui] lean`，默认 true）只压工具活动那一行；`/help` 文案由 `palette::COMMANDS` 生成。
- **`/cd <路径>`**（切换工作目录）：`set_current_dir` + 重算提示词层（数据根**不动**，启动时定死：
  `PIE_HOME` 优先 → 新 cwd 下的 `.pie` → `~/.pie`）+ 消息流一条 Notice + 作废 `@` 补全索引；`~` 会展开。
  ⚠ **不往会话历史里插消息**：模型看到的 cwd 来自 system prompt 末尾那节 `<runtime>`
  （`system_prompt::runtime_state`，由 `Session::aturn` 每轮 `set(RUNTIME, ..)` 重拼那一节）——
  往历史里插一条 system 会被轮次级压缩卷进 `[轮次原文已保存]` 摘要（span 就是「两个 user 之间的**一切**」），
  模型就再也看不见了。`messages[0]` 是**压缩免疫**的（轮次级只在 user 之间动手、会话级「system 不动」）。
  同一套将来也给 repl 的状态摘要用。

### 配置、提示词、记忆

- 配置只从 `~/.pie/config.toml` 读（`-c` / `PIE_CONFIG_FILE` / `PIE_HOME` 可重定向）；加字段就写进
  `Default`（默认值一处定义，别另开 `DEFAULT_*` 常量）；`Config.tools` 按下划线私有参数注入工具默认值。
- **思考档位只有一张表**：`config::THINKING_LEVELS`（8 个写法，`-t` 的 clap 合法值）是唯一事实来源，
  `/thinking` 的候选由 `config::reasoning_levels()` 派生（去掉别名）= 配置口径的四档
  （`none`/`low`/`high`/`max`）。别名（`off` 是人写法，`minimal`/`medium`/`xhigh` 是服务端兼容名）
  **照样收、照样原样透传**给服务端，只是不列进候选；别再在别处另开一张档位表。
- **配置文件优先，环境变量只兜底**：`Config::load` 里 `api_key` / `base_url` 在配置文件里显式给了
  非空值（原始 TOML 里这一项存在且非空白）就用文件里的；缺键 / 空串 / 全空白才用
  `OPENAI_API_KEY` / `OPENAI_BASE_URL`。只改内存、不写回文件。`Config::default()` 不受影响。
- 提示词分两类，**别搞混**：`prompts/system.md` / `prompts/memory.md` 是**编译期嵌入**的内置正文
  （小写文件名，`include_str!`），`SYSTEM.md` / `AGENTS.md` / `MEMORY.md` 是**运行时**文件：解析与
  读取只在 `Storage::prompt_file` 一处（绝对 → 项目根 → cwd，返回 `PromptFile { path, text }`），
  项目记忆拼进 prompt 时带**完整路径**（项目根可能不在 cwd 上）。
  本仓根没有 `SYSTEM.md` / `AGENTS.md` → 走内置那份；只有 `MEMORY.md` 会被拼进 system prompt
  ——**改它等于改 agent 的行为**。
- 记忆分工（2026-11-29 重排）：`MEMORY.md` 只留**当前状态 + 红线 + 待办**；本文件装代码约定与
  架构细节；`docs/build.md` 装构建 / 环境 / 踩坑；`docs/CHANGELOG.md` 装历史与来龙去脉；
  跨项目习惯写 `~/.pie/memory.md`。与代码冲突时**以代码为准**，过时条目就地改或删。

## 已知限制

- **工具 panic 未文本化**：只捕 `Err(ToolError)`，工具里 panic 会带崩整个回合。
- **无工具执行进度**：bash 跑到一半看不到输出（丢的只是实时性，结果本身完整）；`Tool::call` 已有
  `ToolCtx`，要加就在那里挂回调。
- 没有交互式配置向导：`pie setup` 只把缺的默认件补上（`~/.pie/config.toml` + `~/.pie/memory.md`，非交互、已存在不覆盖），模型/地址/key 靠手改。
- TUI 代码块**有**语法高亮（`tui-markdown` 的 `highlight-code`）：代价是带回 syntect → oniguruma（C 库，要 `cc`）。
- `Config.theme` **已接线**（启动时 `Palette::resolve(&config.theme)`，认 `catppuccin` / `catppuccin-<flavor>` / 裸 flavor 名）；**仍缺**明暗自适应（无 OSC 11 探测）与 `/theme` 运行中热切。
- Python 绑定：abi3 已开（`pyo3/abi3-py39` → `cp39-abi3` wheel 覆盖 3.9+），M4 只剩 README 示例与 CI / manylinux；`docs/python-bindings.md` 是它的规划与进度。

## 附：当前实现细节（状态存档）

### 扩展（plugin）：只有一件东西 —— `S`（会话代理）

- **扩展 = 订阅事件 + 用 `S` 改当前实例**：`session.on(kind, fn)`，`fn(event, S)`。Python 侧唯一 API。
  进程内同一套：`Session::on(kind, f)`（`kind` = `Event::name()` / 线上 `type`，`"*"` = 全部）。
- **`S` 的属性 = 事实**（`Session` 现有 pub 字段的投影）；**`S` 的方法 = 已有的 `Session` 方法**
  （`&self` 的立即执行、`&mut self` 的排队到 apply point）。**判据就这一条。**
- ⛔ **已废弃的概念（别再提、别再实现）**：`Decision` / `Reply` / `on_decide` / `Hooks` trait /
  `Ctx{facts,caps}` / `CtxFacts` / `Action` 枚举 / hooks 清单 / 同步拦截。
  它们都被 `S` 一件事吃掉了；线上形状就是「方法名 + 参数」。
- ⛔ **冻结：不给 `Session` 加新方法**（`note` / `set_cwd` / `replace_tool` / `rewrite_tool_output`
  等等都不加）。当前只打通**链路**：宿主起来 → 订阅事件 → 发方法调用 → 在 apply point 生效。
- ⛔ **同步拦截只剩一条通道**（2026-10-11 落地）：**同步订阅的回调返回值** ——
  `Session::on(kind, f)` 里 `f` 返回 `Result<(), String>`（`Ok(())` 通过 / `Err(理由)` 否决）；
  Python 侧 `Session.on(kind, cb)` 回调 `return "理由"`。**只有 `tool_call`** 会被真正拦下
  （那次调用不执行，回一条 `[策略拒绝] 理由` 的 tool 消息，配对不破）；别的 kind 返回理由 → 忽略 + 告警。
  多订阅者：任一否决即否决、理由全收（不短路）。宿主/回调抛异常 → 当通过（fail-open）。
- **M1（宿主协议）已落地**：插件放 `<root>/plugins/*.py`（`~/.pie/plugins/`，存在即加载；
  **目录空 / 没 `*.py` = 没插件 → 静默不告警**（2026-10-12 修，以前每次启动刷一句；
  路径不存在或目录读不了仍告警）；
  插件里 `session.on("tool_call", fn)`（`session` 由宿主注进 globals）→ 宿主在首行清单里报
  `extensions.subscribe` → Rust 侧 `pyplugin::load` 把它读成 `Registry.extensions`（`ExtensionHook`）
  → **`Session::attach_extensions`** 在会话建好时挂到自己的事件总线上（凭据存 Session 保活）
  → `tool_call` 前那一下 `bus.ask` 走 `pyplugin::deliver`：写帧 + `block_in_place` 等回话
  （⚠ 只在**多线程 runtime** 上有用 —— CLI/TUI 与绑定都是），`deny` → `Err(理由)` → `[策略拒绝] …`。
  失败一律 **fail-open**（回调抛异常 / 超时 5s / 宿主没了 / 单线程 runtime → 放行 + 告警）。
  事件→JSON 的**唯一出口**是 `event::to_wire`（绑定与宿主同吃它，两个 Python 面逐字同形）。
- **M2（动作通道）已落地**（2026-10-11）：插件**能改当前实例** —— `S.cancel()` / `S.set_model(…)` /
  `S.set_reasoning_effort(…)` / `S.compact(mode)` / `S.clear_window()` / `S.reset()`。
  - `src/action.rs` 的 `Actions`（`Session` 持一份）：**立即档**（`cancel`，不碰 `&mut self`）当场办，
    **排队档**入队；`Session::drain_actions()` 在 `aturn` **每步开头**（= 唯一 apply point）执行。
  - 协议：**两个方向各用各的键** —— host→rust 动作帧 `{"call":N,"session":…,"method":…,"args":…}`，
    rust→host 回执 `{"call_reply":N,"result":{…}}`（`id` 归 Rust 发起的请求，别混）。动作帧带
    `session`：宿主是进程级共享的 → `Registry.actions_handle()` 按 `session_id` 路由
    （`Session::attach_extensions` 里 `route_actions` 登记）。
  - `PyHost` 为此加了 `set_call_handler`（宿主主动发的帧由**读线程**算回执并写回；`stdin` 转 `Arc`）。
  - 回执的 `ok` 只是**已受理**（`effective: "now" | "next_step"`）；Python 侧 `_Proxy` 只实现白名单里
    那几个方法（拼错名字 → **本地 `AttributeError`**，比远程往返更早报错）。
- 详设见本地 `docs/extension.md`（已按这个收敛重写；`docs/` 与 AGENTS/MEMORY 都不进 git）。

### 分层与工具层

- lib（`pie`）＝ 核心层：`config` / `llm` / `tools` / `session` / `context` / `cancel` / `log`；`tui` 在 `tui` feature 后面，clap 在 `cli` feature 后面（绑定 `default-features = false` → TUI 依赖不进依赖图）。`src/lib.rs` 是唯一声明模块的地方；原独立 `loop.rs` 已并入 `Session::aturn`。
- 内置 5 个工具：`read` / `edit` / `writ` / `bash` / `repl`。**一个工具 = 一个结构体**（字段即参数、doc 首行即 description、非 `Option` 即必填、`#[schemars(skip)]` = 私有参数），实现直接写在 `impl Tool` 的 `call` 里，模块级只留共用的 `head_prefix` / `tail_lines`（头区渲染/解析在 `header.rs`）。
- **`repl`（2026-10-01，路线 B）**：一个**会话内持久**的 IPython——变量/import/定义跨调用保留。实现：`src/repl.rs` + 驱动 `src/repl_driver.py`（`include_str!` 嵌入，用 `InteractiveShell.run_cell`；关掉 displayhook 的 `Out[n]:` 前缀与自带 traceback，输出 = stdout/stderr + 纯文本 traceback）。**传输与进程生命周期全在 `src/pyhost.rs`**（一行一条 JSON、`id` 配对、**首行必是清单**、应答可乱序、读线程 + oneshot、懒重启、按进程组杀）——**`repl` 与 `pyplugin` 都用它**（各自的传输实现已删），将来的扩展宿主也走这条。**状态放 `Session` 上的 `state::SessionState`（`TypeId → Arc<T>` 槽，`ToolCtx.state` 下发；它同时装 `read`/`edit` 的读快照与唯一落盘条目 `ReplBlocks`）**——同一会话共享、不同会话各一份，**别放 `Registry`（会被多 session 复用 → 串台）**。取消/超时给进程组发 `SIGINT`（保状态）、宽限 3s 停不住再 `SIGKILL`；`kill_on_drop(true)` 防孤儿。空代码不启动解释器；缺 IPython 时把子进程 stderr 文本化回给模型（不崩）；超限输出走 `head_prefix` + 落盘（与 bash 同款）。`--tools` 里是内置名（**默认集是四件，`repl` 不在里头**——要它得在名单里点名，如 `read,edit,writ,bash,repl`）。`_python` 支持开头 `~` → $HOME。**输出头区总报解释器状态**（2026-10-03）：driver 每帧回 `state`（`{names, total, defined}`，`_namespace()` = `user_ns` 里非 `_` 开头、且不在 `user_ns_hidden` 的；`defined` = 与执行前那份的差集），`repl.rs::headers` 拼成头区的 `repl`（变量数）/ `defined`（名字）/ `new`（本次新增）三个键。两个理由：**压缩会把 repl 的代码块一并卷走** → 状态得由每次执行自己带回（让模型另发一次询问 = 白搭一次往返）；**必须放头区**（`head_prefix` 保留开头，超限截断/落盘时它得跟着走）。`state: None`（假驱动/老 driver）就不加那些键 —— 与「上报了、是空的」（`repl: 0`）是两回事。 **解释器里还有 `history()`**（2026-10-03，「历史即数据」）：读的是 `Session::write_transcript` 每轮开头重写的**转录快照**（临时目录 + 会话路径 hash，经 `PIE_TRANSCRIPT` 给 driver）—— **不能直接读会话文件**（那个只在退出 / `/save` 时落盘，会话进行中根本不存在）；**快照在 `Session` drop 时删掉**（否则一个会话一份、临时目录又不一定被清：OHOS 的 `TMPDIR` = `/data/local/tmp` 永不自动清，2026-10-22 修）；压缩指针（`turn` / `session`）在 **Python 侧展开**（`_read_records` 认 JSONL 与 JSON 数组两种形状），`tool` 落盘只给 `full_output_path`（全文仍在盘上，不塞回上下文）。 **跑过的代码还住进 system prompt 末尾那节**（`__meta__.repl_blocks`，2026-10-03）：`Session` 每轮开头把新增的 repl cell 收进日志（**独立于压缩**；压缩会把 `tool_calls` 删掉、事后就查不到了），而那节**只列 id 已不在 `messages` 里的**（= 被压缩带走的）→ 两次压缩之间逐字不变（缓存）、压走那一刻才变（那会儿缓存本来就废了）；`aturn` 开头 + 每次 `maybe_compact` 之后重拼（`stats` 全 0 不动）；cap：24 个 cell / 每个 2000 字符 + 窗口成比例的字符预算；`-r` 之后从 `__meta__` 读回重建。
- 输出统一 `header! { … }` 块（可选）+ 空行 + 正文（2026-10-27；语法与解析住 `src/header.rs`：严格 JSON object、0 键不输出、1 键单行、多键多行，`render` / `split_header_body` / `strip_headers`）。头区是**给模型与程序的元数据**：`lines/total/next`（read 分页）、`replaced`、`wrote/lines`、`saved`（+`bytes`，落盘指针）、`image`（shell 插件截图）、`repl/defined/new`、`status`；展示层（TUI 消息流 / 画布 / 旧会话回放）`strip_headers` 剥掉它给人看。**结局是结构化的四态**：`ToolOutput.status`（`Success` / `Failed` / `Cancelled` / `Timeout{secs}`）→ `TurnEvent::ToolResult.status`（TUI 画 ✓/✗/⏹/⏱）→ tool 消息的 `Message.status`（`-r` 回放用）；旧会话的布尔 `failed` 靠 `Message.legacy_failed` 兼容读。**取消/超时不再靠文本猜**（不比 `CANCEL_TEXT`、不再用 `128+信号号` 当退出码）；唯一自动补的头是**零输出失败** → `status: "failed"`（否则模型只拿到空串）。
- **落盘判据：不可再生才落盘**。bash 的 stdout → 全文落盘 + 头区 `saved` 指针（超限只留**开头**）；read 可再生 → 头区给 `next`（下一段 offset），不落盘。**落盘路径是结构化的**（2026-09-30；2026-10-08 改成 `ToolOutput { headers, body }`：正文与落盘指针都住 `ToolBody`，`saved`/`bytes` 由 `to_text()` 唯一生成）：`Tool::call` 返回的 `body.spill` 给出路径，消息层用 `Compaction` 设元数据 —— `msg.compaction = Some(Compaction::tool(&path))`，**只有真落盘才设**（`Compaction::Tool` 的定义就是「输出已落盘」，而 `compact_tools` 靠 `compaction.is_some()` 跳过已压过的消息；没落盘乱设会让工具级压缩永远压不动，2026-10-03 修）。**没数字级别了**（2026-10-03）：`compress_level: u8` + `raw_path` 两个字段合成 `compaction: Option<Compaction>`（`Tool{path}` / `Turn{path: Option<String>}` / `Session{path}`，serde `tag="kind"`）——变体即级别（要数字用 `level()` 同口径），与 `CompactEvent` 同形；**非法状态（「1 却没有指针」）构造不出来**；`extract_spill_path` / `mark_tool_spill` 已删（文本嗅探 + 工具名 gate + `exists()` 双保险一起没了）。
- bash：`process_group(0)` + 取消/超时 `killpg(SIGKILL)`（只杀 `bash` 会被孙进程持有的管道卡住）；
  shell 候选/选项只住 `impl Bash` 的 `const SHELLS` / `SHELL_FLAG`，起进程统一走 `tools::spawn_shell`
  （`bash` 工具与 TUI 的 `!cmd` 共用）。**两根流都得读**（2026-10-26 修）：unix 上 stderr 被
  `dup2(1, 2)` 并进 stdout（顺序稳定），Windows 上没有 dup2 → stderr 是**另一根**管道，不读就会在
  命令写满缓冲（约 64KB）时卡死、那些字也全丢；起进程的公共 configure 是 `tools::grouped`、
  收输出是 `tools::collect`（`Ended` 三态**都保留已读输出**，2026-10-27），`Bash::call` / shell 插件 /
  TUI 的 `!cmd` 共用这一份；Windows 上按「stdout 后接 stderr」拼（顺序不保证，但字不丢、不卡）。**Unix 是 `["bash", "sh"]` 逐个试**：没有 bash 的系统
  （OHOS / busybox / alpine）上 `execvp("bash")` 回的是 `EACCES` 而不是 `ENOENT`（PATH 里目录不可读）
  → 只认 `NotFound` 会把「没有 bash」变成「模型一跑 bash 工具就 Permission denied」（2026-10-22 修）。`--tools read,ls,grep` = read + 只允许 ls/grep 的受限 bash（复用 `_allow_cmds`，白名单在启动进程前校验）。
- edit 诊断齐（级联引用 / 出现多次 / 重叠 / 只差空白 + 最接近位置 + 简版 diff，自写不引依赖；2026-10-04 补：**重复时列出每一处的行号+上下文**、**会话级 read 快照** `ReadSnapshots` 把 `not_found` 分成四态 ——「没读过（`bash` 看的不算）/ 内容一致（附**读过的行区间**）/ 文件已变」；依据：失败里 34% 是「本会话没读过该文件」、有 read 的里 77% 只局部读过）；图片识别用 `image` crate 只读头部，**必须过格式白名单**（TIFF/ICO 它也认得，不该当图片）。
- **edit 的前置纪律**（2026-10-04 写进 `Edit` 的 description 与 `prompts/system.md`）：**改前先 read 你要改的那一段**（oldText 从**最近一次** read 的输出整段复制，别凭记忆写；`bash`/`grep` 看到的内容不算）、oldText **至少 3 行上下文**、别用单行或高重复片段。
- **shell 插件 / `shplugin`（2026-10-26，契约 v2 2026-10-27）**：`<root>/plugins/*.sh`，一个脚本 = 一个工具，
  **零解释器依赖**（环境受限时的唯一定位：不要装任何 python）。schema 住 shebang 后面那段注释
  （`# schema! { … }`，括号配平即止）。**参数三条投影**：① argv `--键名=值`（顶层标量各一个：bool → `1`/`0`、
  数字按 JSON 字面量、字符串原样）；② **stdin 一行 compact JSON**（数组/对象只能从这儿拿）；③ `PIE_ARG_<键名>`
  环境变量（老脚本兼容）。私有参数 `_` 开头照样 `--_file=…` 送（另给 `PIE_ARG__file`）。环境其余只有
  `PIE_HOME` / `PIE_TOOL` / `PIE_STATE_DIR`（`$PIE_HOME/state/<工具名>`，存在即建 —— 跨调用状态唯一去处）/
  `PIE_PLUGIN_DIR`。**stdout = 正文、stderr 并进正文**（`grouped` 的 `dup2`，与 bash 一致）；超限落盘走
  `ToolBody::fit`；**头区 `attachments` = 要交给模型的图 / 文档**（宿主消费的键 → `Session::settle_output`
  解析成 `Attachment::{Image,File}`，与 `read` 同一条投递路）；
  进程管线只用 `tools::{grouped, collect}`（exec 认 shebang / 退 `sh` 住本模块）。契约：`docs/sh-plugins.md`；
  示例：`examples/ohos_vision.sh`。
  `Storage::python_plugins()` 为此改名 `plugins()`（同一个约定目录装两种插件）。

### 会话 / 上下文 / 图片

- **`cli.rs` = 磁盘维护的批量逻辑**（只读、不改会话状态）：`list_sessions` / `iter_session_files` / `file_id_index` / `collect_file_garbage` / `SessionInfo` / `GC_PROTECT_HOURS`（2026-09-29 从 `session.rs` 搬出来）+ **`referenced_raw_paths` / `collect_context_garbage`**（2026-09-30 从 `context.rs` 搬来，`context verify|gc` 的数据源；`absolutize` 是它的私有辅助）。模块名是**按用途**取的（CLI 子命令的数据源），TUI（同一二进制）与 Python 绑定也在用；`session.rs` 里留的是会话本身（加载 / 落盘 / 回合循环 / 图片上传）。
- **会话 = 一个目录** `~/.pie/sessions/chat-<unix 秒>-<微秒>/`（`meta.json` + `messages.jsonl` + `context/` + `windows/`；首次 `save` 才建，顺序 `meta → messages`；按 `messages.jsonl` 的 mtime 选最新）。旧 `sessions/*.jsonl` **不再读**。`UsageTracker`：token 字段是**最近一次上报值**（不求和），只有 `calls` 累加。
- **JSONL 落盘统一走 `session::json_line`**（= serde_json + `escape_control_chars`）：只转义「行分隔类」字符——C1（U+0080–U+009F）+ U+2028/U+2029（serde_json 只转 C0），否则 `splitlines()` 那类读者会把 U+0085 当换行、一条消息被劈成两半（session 文件与 `/clear` 的窗口块都这么写）。
- resume 时按 `__meta__.windows` 重建窗口摘要（**不重建模型就看不到归档历史**）。`full_history()` 把压缩指针展开成完整转录（工具级回到落盘全文，并把原消息头区拼回去——`header! { "saved": … }` 在头区、不在落盘件里）。
- 三级压缩（`context.rs`）：工具级（head/tail 指针）/ 轮次级 / 会话级（整窗口归档）；级别只升不降、内容 hash 落盘、`keep_last_steps`（住在 `[compaction.tool]`）保护最近 N 个 step 批次。消息是扁平 `Vec<Message>`（靠 `role` + `compaction` + `synthetic` 判定），压缩就地改写列表。**水位只认服务端上报**（2026-09-30 起：`maybe_compact(messages, config, reported)` 只看上一次 `usage.prompt_tokens`，`None` = 本次会话还没发过请求 → 不压），**不做 token 估算**（`message_tokens` / `messages_tokens` / `content_tokens` / `Message.raw_len` / `raw_tokens` 全删）。**自动压缩只做工具级/轮次级**（A+，2026-09-30）：**第三级（会话级）只由用户手动 `/clear` 触发**（`Session::clear_window` → `context::compact_session(messages, config, storage)`：`config` 就是 `&SessionCompaction`；整窗口 → `windows/`，重开成 system + 摘要链）—— 换窗口会让当前轮的工作记忆只剩摘要（模型「失忆」），自动做不合适。判据失手靠「400 上下文超限 → 再强压一次工具级/轮次级再发；压不动就报错（提示 `/clear`）」兜底（`LlmError::is_context_overflow`）。
- 本地专有字段（`compaction` / `synthetic` / `thought_ms`）**绝不能进 API 请求体** → 发模型前统一过 `Message::to_api()`。`thought_ms` = 这条 assistant 回复前「思考」了多久（**只进会话文件**：实时视图那行 `• Thought for 3.4s` 靠它才能在 `-r` 之后还原；非流式量不到 → None）。
- 目录分工：压缩落盘 `~/.pie/context/`（`context gc` 的地盘）、`/clear` 归档的窗口块 `~/.pie/windows/`（gc 不碰）、图片副本 `~/.pie/files/`。压缩事件流水**住在会话文件首行**（`__meta__.compaction_events`，与消息里的 `raw_path` 同一趟车落盘；2026-09-29 起不再单独写 `context/*.manifest.jsonl`）→ `pie context info` / `verify` / `gc` 只统计 `sessions/` 里的会话（`-s <其它路径>` 存在别处的会话不在内，命令输出里会写明这一步）。`clear_window()` 写盘失败就不动窗口（宁可不清也不丢历史）。
- **压缩事件是类型化的 `context::CompactEvent`**（2026-09-30）：落盘形状 `{kind, ts, path, hash, summary?}`（`#[serde(tag = "kind", rename_all = "lowercase")]`，variant `Tool` / `Turn` / `Session` ↔ `kind` 值）。`level` 与 `raw_` 前缀**都已从落盘移除**（要数字用 `level()`、路径用 `raw_path()`；旧会话里的 `level` 被忽略、`raw_path`/`raw_hash` 靠 `#[serde(alias)]` 读回——`referenced_raw_paths` 是裸读 `Value`，那里 `path` 优先 / `raw_path` 回退）。`maybe_compact` / `compact` 返回 `(CompactStats, Vec<CompactEvent>)`，**没有 `on_compact` 回调参数**（事件是内部记账：gc 保护原文 / `/stat` 计数 / resume 登记窗口；不走 `on_event` 展示流）。`Session.compaction_events: Vec<CompactEvent>`；`/clear` 归档也走 `CompactEvent::session(...)`（不再手搓 JSON）。
- **`meta["state"]`**：内置 `repl`（`{blocks, images}`）+ 插件工具的裸 JSON（键 = 工具名）。无注册表 / `Persisted`；`reset` 清、`/clear` 不动。`Session.files` 是**运行时缓存**（不落盘，首次用图时 `GET /files` 对账；上传名 `img-<hash><ext>`）。
- **插件 state 三条通道**：Rust `ToolCtx.state`；Python `S: SessionProxy` 作第一个位置参数 + `S.state`（返回时提交）；Shell stdin `{"args","state"}` 进 / `header! { "state": … }` 出。事件签名 `fn(S, event)`。
- **磁盘布局 + 落盘都在 `config::Storage`**：`root` + `sessions()` / `context()` / `files()` / `windows()` + **`store(StoreType) -> PathBuf`**（只返回路径；`config` 那边三个一队：`hash_id(data)` 内容→hash、`name_of(path)` 路径→文件名主干（= id）、`hash_of(path)` 路径→hash 段）。`StoreType` 三形态**全是内容寻址**（名字里都是 sha256 前 16 位，同内容只落一份、已存在则不动）：`Blob`（图片副本，`files/img-<hash><ext>`，0o600 + 原子写；**只有它留扩展名**——那是用户数据，双击要能打开）/ `Raw`（压缩原文，`context/<前缀>-<hash>`）/ `Window`（`/clear` 窗口块，`windows/window-<hash>`；2026-09-29 起也内容寻址，不再带 unix 秒）。`Config.storage` 是默认值，`ToolCtx.storage` 把它带进工具层（bash 全文落盘用）。旧名 `context::write_raw` / `context::write_window_block` / `session::store_blob` **已删**（调用点直接 `storage.store(...)`）；`content_hash` / `image_hash_id` 已合并成 `config::hash_id(data)`（2026-09-29）；取 id / hash 段用 `config::name_of(path)` / `config::hash_of(path)`（2026-09-29 从 `session.rs` 搬进 `config` 并改名，三个函数挨着放）；四个 `config::*_dir()` 自由函数已删。`Message.raw_hash` 是无读者的死字段，已删（流水里的 `raw_hash` 保留：`context info` 会打印给人看）。
- **数据根搜索顺序**（`config::pie_dir`）：`PIE_HOME` → 当前目录下的 `.pie`（**存在**才算，不凭空造）→ `~/.pie`；顺序住纯函数 `pick_root(env, cwd, home)`（测试不必改进程 cwd）。`Storage::default()` / `Config::default()` 只解析一次，之后一路显式传。
- **附件投递在构造消息之前定**（2026-10-27 定形，2026-11-29 改投递位置）：`read` / shell 插件的
  附件 → `Session::settle_output` 备齐、`Message::user_with_attachments` 成型。⚠ **不挂 tool 消息**：
  tool 消息里的 `file` 块服务端只当图片，文档会被 400（实测文案见 `docs/sdk.md` §4）→ 图与文档
  统一走紧随其后的一条 `synthetic` user 消息。三条路：`files.api` 上传（历史只存 `file_id`）→
  否则 `image_fallback` 回退内联 base64（`INLINE_MAX_BYTES` = 8MB）→ 都不行就不送。
  ⚠ **副本与投递是两件事**（`Session::store_copy`）：图 / 文档先落一份会话副本（`<会话>/files/`，
  ephemeral 回落全局池），**跟传不传无关**；上面三条决定的是「模型能不能看到」。
  ⚠ `Message::to_api` 的 **`user` / `tool` 两个分支都要原样透传 `Content::Parts`**（附件就挂在那儿）——
  只取 `Text` 会把它吞成空串。传图决策**不看模型名**（`model_supports_files` 白名单已删，2026-11-29）。
- **每个请求最多 20 个文档块**（服务端硬限制；21 个实测 400：`Too many documents: max 20 file parts
  per request`，**重复引用同一 `file_id` 也计数**，图片不计数）→ 历史多出来的那些在本地降级成占位文本
  （`Session::enforce_document_budget`，`doc_files` 集合认哪些 id 是文档；认不出时按 400 兜底全算上）。
- 事件形状（**词汇表一处定义**：`event.rs` 的 serde `tag = "type"` + `rename_all = "snake_case"`，
  `Event::name()` 与之一致、有契约测试钉住）：`TurnEvent::{ContentDelta{text}, ReasoningDelta{text},
  ToolCall{name, arguments}, ToolResult{name, text, arguments, images}, Message{message}, Answer{text}}`
  （`content_delta` / `reasoning_delta` / … 就是线上 `type` 值）；会话侧 `SessionEvent::{TurnStart, TurnDone,
  Compacted, Cleared, ModelChanged, CwdChanged, Start, Close}`。**订阅按名字**：`Session::on(kind, f)` / 绑定的
  `Session.on(kind, cb)`，`"*"` = 全部；Rust 侧不会为没订的事件建 dict。
  ⚠ `message`（一条完整消息组装好了）与 `close`（会话销毁，`Drop`）是后加的两个：前者与 `messages`
  里那条**一一对应**（`push_message` 是唯一写入口，user / assistant / tool / 取消与失败的收尾回执都走它）；
  后者的触发点就是 `Session` 的 `Drop`（发事件的线程＝drop 的那条）。
- 取消（`cancel.rs`）：`AtomicBool` + `Notify`（**`notify_waiters` 不补发** → 先查标志再 await）。取消点：`aturn` 每步开头、模型请求 `select!` race、shell 等待时 race + `killpg`。收尾保证 API 序列合法：未执行的 `tool_call` 补 `CANCEL_TEXT` 的 tool 消息 + 历史写一条 `CANCEL_TEXT` 的 assistant。TUI 侧取消只有 `Esc`（`/stop` 已移除）。
- **失败也要留一条 assistant**：两处 `model_call` 出错的退出路径都先 `push_error_turn`（内容 `[请求失败] <错误>`，常量 `ERROR_TURN_PREFIX`）再 `return Err` —— 不补就留下「没人应答的提问」。调用方仍拿到 `Err`。

### 模型层（llm.rs）

- reqwest + **手写 SSE**，不含任何 SDK；`GET /user/balance` 查余额（金额是字符串）、`GET /models` 列模型。
- **请求体只有一处出口** `request_body`（`complete` / `stream` 共用）：`model` + `messages`，可选 `tools` / `reasoning_effort` 或关闭思考的 `thinking:{type:disabled}` / `max_tokens` / `stream`+`stream_options`。**按次覆盖**走 `llm::RequestOptions`（enum、按协议分：现在只有 `ChatCompletions { reasoning_effort: Option<&str>, response_format: ResponseFormat }`，将来 Responses API = 加一个变体；`Default` 手写）—— 从 `LlmClient::complete`/`stream` 一路透到 `Session::aturn` 与绑定的 `turn`/`aturn`/`turn_future`/`run`/`arun`（CLI/TUI 不暴露、传 `RequestOptions::default()`）；`reasoning_effort` 的 `None` = 客户端自身的，空串/`none` = 关闭思考，`response_format` 的 `Text` 默认 = **不发**该字段。归一逻辑住 `config::normalize_reasoning_effort`（`Config` 那个方法也调它）。对照文档**没补**的：`temperature`/`top_p`/`stop`/`tool_choice`/`logprobs`/`user_id`（两个 `*_penalty` 已 deprecated、不发是对的）。
- 重试收敛成**唯一驱动器** `LlmClient::with_retry(what, op, decide)` + 枚举 `Retry::{Backoff, Now, Give}`：`complete`/`list_models` 用 `default_retry`（额度 = `1 + max_retries`，只认 408/409/429/5xx 与传输层异常），`stream` 的两条特例写在它自己的 `decide` 里（**已吐过增量 → Give**；400 拒 `stream_options` → 改写开关 + `Now`，不占额度）。`Retry-After` 优先并夹在 `[1.0, 60.0]`。重试进度走 `log::progress(key, …)` 分组，TUI 侧**就地更新同一块**。
- **超时按「等不到数据」算，不按总时长**（2026-10-17）：client 只设 `connect_timeout`；非流式 `send_json` 整体限时；流式 `send` 限响应头、`stream_once` 对每个 `stream.next()` 按**静默期**限时（`timeout_seconds`）。reqwest 的 client 级 `.timeout()` 覆盖整个 body（长回答必被砍），且 body 阶段错误被包成 `Kind::Decode` → 误报 `error decoding response body`。新增 `LlmError::Timeout { what, secs }`；`Transport` 的 Display 带 `source()` 链（`chain`，四层 / 300 字）。
- **上下文两笔账，别搞混**（2026-11-29 实测确认）：

  | 名字 | 含义 | 实测 |
  | --- | --- | --- |
  | `context_window` | **输入 + 输出合计**的窗口 | `/models` 报 1,048,576 |
  | `max_tokens`（= 我们的 `reserved_tokens`） | **本次输出**的上限 | 同一段 `prompt_tokens=2037` 的输入，`max_tokens=1` 照样 200、`completion_tokens=1`（所以它**不是**"输入+输出"） |
  | `total_tokens` | 服务端回报的实际用量（`prompt + completion`），不是限制 | — |

  所以 `context_budget = context_window − reserved_tokens` 的含义是"窗口减去留给输出的额度 = 输入还能塞多少"；服务端按「输入 + max_tokens ≤ 窗口」**预检**，超了直接 400（这条是 2026-09-30 那轮测的，之后没变）。
- **`reserved_tokens` 就是请求体里发的 `max_tokens`**（`LlmClient::new` 拿它初始化，`request_body` 每次发出去）—— 所以它同时是「回复长度上限」和「窗口预留」。**服务端只认 `[1, max_output_tokens]`**（实测 `400000 → 400 Invalid max_tokens value, the valid range of max_tokens is [1, 393216]`）→ 从 `/models` 解析到上限后**夹住**（`effective_reserved_tokens`，只告警一次，不改用户配置）。
- **窗口 / 输出上限 / 思考档位都从 `GET /models` 来**（2026-11-29 起）：`llm::ModelInfo { context_window, max_output_tokens, input_modalities, effort{supported_levels, default_level} }`。`context_window = "auto"`（`0` 也算）＝问服务端，拿不到回退 `DEFAULT_CONTEXT_WINDOW`（1,048,576）+ 告警一次；显式写了数字就不发这次请求（省一次往返，TUI 顺手拉到也一样应用）。`/thinking` 的候选 = `none` + 当前模型 `effort.supported_levels`（拉不到回退本地四档；`supported_levels` **只当提示**，`xhigh`/`minimal` 实测服务端照收，所以不拿它拦 `-t`）。

### CLI（main.rs）

- 模式判定：**真 TTY 且无任务 → TUI**；有任务 → 一次性（子 agent，不落盘，stdout 只有答案、工具活动不打印；**带 `-r`/`-s` 就是会话模式**：载入 → 跑一回合 → 存回同一文件）；非 TTY 且无任务 → 提示 + 退出码 2；无任务时从 stdin 读。会话模式**失败也落盘**：`Err` 时先 `let _ = session.save()` 再 `return 1`（`aturn` 已补一条 `[请求失败] <错误>`）；成功路径照旧 `save()` 后返回 0。
- 覆盖项集中在 `apply_overrides`（只改内存 cfg、不写回文件）：`-m/-t/--reserved-tokens(--max-tokens)/--auto-compact-threshold/--timeout-seconds/--max-retries/--max-retry-delay-seconds/--system-prompt/--append-system-prompt/--stat/--mode {text,json,transcript}`；`-t` 校验七档 + `none`（`off` 归一到 `none`）。
- **`--cwd` 已移除**（2026-11-30）：cwd 永远是进程 cwd（`$PWD`），数据根/配置文件在 `Config::load` 之前就按它定型；「在别处干活」拆成两件事 —— 项目根 `-w/--workspace`（进 `apply_overrides`），数据根 `PIE_HOME` / `-c <目录>`。留一个 hidden `--cwd` 只为给一句人话报错。
- `setup`（`config::ensure_config_file` 写 `Config::default()`，`config::ensure_global_memory_file` 写 `prompts/memory.md` 种子）在 `run()` 里**早于** `Config::load` 与启动时那发记忆种子（配置缺失/坏掉正是它要修的情形）；两助手都幂等、已存在一律不覆盖。
- ⚠ `--max-steps` / `--no-stream` **不进 Config**：按次旋钮，直接传给每个 `Session::aturn`（TUI 经 `tui::run(session, max_steps, stream)` 带下来）。
- 子命令：`setup`、`sessions [-l/--all/--json]`、`context info|verify|gc [--delete]`、`files list` / `files rm <id>` / `files upload`（前两个只看云端），另有 `--models`、`--stat`、`-r/--resume`、`-s/--session <id|路径>`（存在则载入否则新建）。

### TUI（src/tui/）

- 依赖：`ratatui 0.30` + `crossterm 0.29`（`event-stream`）+ `ratatui-textarea 0.9`（多行 + 软换行）+ `tui-markdown 0.3.10`（默认特性 `highlight-code` 开着 = syntect 高亮，代价是 oniguruma/`cc`；**表格折行交上游** `Options::table_width(w)`，默认 `None` = 自然宽度）+ `catppuccin 2.8`（开 `ratatui` feature）+ `ratatui-image 11.1`（**默认特性关掉**：`chafa-dyn` 要 pkg-config/libchafa，只开 `crossterm`）+ `arboard` + `ignore`（`@` 索引）+ `unicode-width`（显示宽度）+ `unicode-segmentation`（**词级折行**的词边界：只给 `WrapMode::WordOrGlyph` 档用）。全在 `tui` feature 下。
- 状态栏在**最下方**：左侧常驻 `<模型> · <思考深度> · <目录> │ 用量 │ 余额`（千分位 + 百分比、不带 `tok`），右侧只有活动指示（spinner + 计时）贴右缘。余额查不到（非 DeepSeek 端点常见 404）就不显示且不再每回合白试。快照结构 `Snapshot::capture(&Session)` 是字段唯一来源。
- **两个视图（tab）**：`Chat`（消息流）/ `Repl`（REPL 画布，`src/tui/repl.rs` 的 `Repl`；原 `repl_view.rs` / `ReplView`）。`←`/`→`（**输入框为空时**）切、`/repl` 进、`Esc` 回、`PgUp/PgDn` 滚当前视图；状态栏最左是 `cr` 视图指示（`c`=对话 / `r`=画布 `Tab::label()` 各一个字符、挨着显示；当前那档 accent+bold、另一档 muted）。画布的数据来自 `TurnEvent::ToolCall/ToolResult` 里 `name == "repl"` 的事件（消息流里仍保留一行摘要），折行复用 `pane::wrap_segments`。**不嵌消息流**：独立固定 Rect → 将来贴图不会被滚动重传；画布右缘也有自己的滚动条（与消息流同一套画法/换算）。
- **画布能贴图（2026-10-01）**：`repl` 里 matplotlib 的图走**结构化通道**（driver 的 `post_execute` 扫还开着的 figure，**判重按内容 sha256、不再 `plt.close("all")`**（2026-10-03 修：关闭会把 figure 从 pyplot 注销 → 跨 cell 增量改同一个 `fig` 永远抓不到） → `Reply.images` → `ToolOutput.attachments`（`Attachment::Canvas`）→ `TurnEvent::ToolResult.images` → 画布**右下角**的固定浮层（文本仍占**整块**画布；浮层默认占画布 40%（`IMAGE_RATIO_DEFAULT`）、上限 60 行；`Image` 靠右下贴，图被缩/放到**刚好装进**浮层（`fit_to_cells` 补上了 `Fit` 缺的「放大」那半——滚到 100% 就占满画布）；**滚轮悬在图上 = 缩放**（2026-10-12）：`Repl::zoom` 调比例 20%–100%，`Repl::image_area()` 记上一帧矩形供 `App::wheel` 命中——只改比例，`Cached` 的 cells 缓存自动让它重编）；`ratatui-image` 渲染**跟随滚动位置**的那张（滚到哪条记录就显示那条的图，那条没图就往前找最近一张；固定 Rect 才不会因滚动重传），`Protocol` 编码一次、区域变了才重编；无状态 `Image` widget，不用阻塞渲染线程的 `StatefulImage`）。⚠ 协议档位**只按环境变量定**（`tui::pick_terminal_protocol`）——**别用 `Picker::from_query_stdio`**：它的读终端线程超时后杀不掉，会跟 crossterm 抢 stdin（`←`/`→` 直接失效）。WezTerm 系（含 Kaku）只有 iTerm2 无 bug。**图活过重启（2026-10-01）**：driver 的临时 PNG 由 `repl.rs::format_reply` 转存成内容寻址副本 `files/img-<hash>.png`，`Session::record_repl_images` 把 `{local, calls, src:"repl"}` 登记进 `__meta__.files`（`local` = `files gc` 的引用判据、`calls` = `-r` 复原的线索），`Repl::from_messages(messages, files)` 按 `calls` 把图填回；与 `read` 那条路共表 → `ensure_image_file` **按字段合并**。⚠ **`Picker` 的 `FontSize` 必须等于终端真实字符格**（`window_size()` 的 `xpixel/ypixel ÷ 列/行` 现问；本机 Kaku = **20×58**）——iTerm2 协议按 `Npx` 发图、终端就 1:1 画，拿 `halfblocks()` 默认的 10×20 算会让图只有一半大、还顶在浮层左上角（2026-10-01 修）。
- 输入框：`ENTER` 发送、`Shift+Enter`/`Ctrl+J` 换行、`Ctrl+A` 全选、`Ctrl+C`/`Ctrl+D`（空输入）退出、`Ctrl+G` **只认图片**；高度 = 文本行数 + 1 且 `MIN_H = 3`、上边框与光标**都跟随窗口焦点**（规则住在色板 `Palette::style_emphasis` / `style_caret`）：聚焦 = accent，失焦 = muted（**状态栏也一起变灰**）。边框交控件渲染（`set_block`），内容区（`inner_rect()`）就是渲染时从同一个块里取的那块（记在 `Input::inner`）；插入符位置问控件 `screen_cursor()`；滚轮悬在输入框上且它能滚时滚输入框，REPL 画布下悬在图上则缩放图，否则滚当前视图。
- **宽字符后半格的 diff 盲区**：`BufferDiff` 不重画宽字形后面那格（模型里它就是普通空格，与真空格全等）→ 被删汉字右半边 / placeholder 里 `⏎`·`⇧` 的碎片会**永久残留**。`input.rs` 的 `StaleTail` 每帧把「已写区间右边、上一帧写过的那段」标 `AlwaysUpdate` 强制重画（只在行变短那帧；静止帧零开销）；⚠ **只标已写区间之外**——写正文里那格会把汉字擦掉半个。光标压在宽字符上 = 2 格 accent **有意保留**。
- **终端光标每帧都摆到插入符上**（`App::run`：`draw` 之后 `terminal.set_cursor_position(Input::caret_position())`，光标本身仍隐藏）：IME 候选框的锚点是**终端光标单元格**，不摆就停在「上一帧 diff 最后写入的格子」——点一下消息流就会把候选框带到点击处。
- `/` 命令候选表 `palette::COMMANDS` 是唯一事实来源（`/help` 由它生成）；已移除的旧命令在 `palette::REMOVED`。`/cd <路径>` = **切工作目录**：`set_current_dir` + `Session::resync_after_cd()`（cwd 层换到新目录；项目根**没被 `-w`/`Pie::at` 显式指定**时按新 cwd 重找）+ 消息流一条 `Notice`（含新的项目根与提示词层）+ 作废 `@` 索引（`file_index = None`）；`~` 会展开；数据根不动。⚠ **不往会话历史里插消息**（2026-10-03 改）：模型看到的 cwd 来自 system prompt 的**最后一节 `<runtime>`** —— `system_prompt::runtime_state()` 产内容，`Session::refresh_runtime_state` 在**每个 `aturn` 开头** `set(RUNTIME, ..)` 后重渲染 `messages[0]`（幂等：内容没变就逐字相同，服务端前缀缓存不失效）。为什么不住历史里：往历史插一条 system 会被轮次级压缩卷进 `[轮次原文已保存]` 摘要（span = 相邻两个 user 之间的**一切**，不按 role 过滤）→ 模型再也看不见；`messages[0]` 则压缩免疫（轮次级只在 user 之间动手、会话级明确「system 不动」）。`@` 路径补全用 `ignore`（`require_git(false)` + `git_global(false)` + `hidden(true)`）建 cwd 索引（`MAX_ENTRIES=20000`、`spawn_blocking`、回合结束后标 stale + 60s TTL）；接受目录时留「路径补全会话」可逐层钻。索引之外的目录也能列：`@..`/`@/`/`@~/` 走实时 `read_dir`（只列一层、不依赖索引；`~` 插入时展开成绝对路径，因为 `read` 不认 `~`）。
- 消息流**自己折行**（`Pane::layout`，每条消息一个 `Cell`，`CellBlock::rebuild(&Cell, palette, width, lean)` 重建自己的显示行（`CellBlock::render` 里那个 match 就是"这条消息长什么样"）；**增量**：宽度/简洁/配色没变且某条 cell 的指纹没变 → 那条整块复用，只有变了的才重折）：滚动偏移按折行后的显示行数、复制按源文本切（`Pane::slice_text`：软换行不产生换行、宽字符不劈开、行首装饰按 `Row::indent` 跳过）。**消息流的折行与行首宽度都只住 `pane.rs` 一处**：`CellBlock::push_line` 是唯一折行出口（折行宽度 = `width - indent`），`WrapMode`（两档：**生产走 `WordOrGlyph`** = 词级断 + 超长词退回逐字断，规则对齐 `ratatui-textarea`；`Glyph` = 纯逐字硬断。没有 `WRAP_MODE` 常量，档位就是 `CellBlock::push_line` 里那个字面量）、`wrap_segments`、`PREFIX_CELLS`（用户消息 `› ` 悬挂缩进宽度）、`char_width` 都在那儿；`Row` 自描述（`indent` + `continues`）；`Cell` 是**纯数据**（`&[Cell]` 即可排版），`App.pane: pane::Pane` 只持 `frame_key` + **`blocks: Vec<CellBlock>`**（与 `cells` 下标一一对应）；每块 = 那条 cell 的显示行 + 指纹 + **它自己的 markdown 缓存**（三样捆一起，不可能错位），`is_stale` / `rebuild` / `render` / `push_line` / `end_cell` / `markdown_lines` 都是它的方法——**拿到 `&mut CellBlock` 就物理上只能写这一条**。`Pane::total()` = 行总数、`Pane::iter()` = 按序迭代（`App` 只用这三个接口）。**输入框是普通编辑器**：软换行固定 `WrapMode::Glyph`（**不跟消息流对齐**：它复刻控件的字素级逐字折行）、不带 `› `；**几何不共用**（它的 `screen_rows` 只复刻控件那份，供命中 / 框高 / 残影 / 视口滚动用）。鼠标捕获为滚轮常开 → 框选/拖选自算；写完剪贴板用长活 `Copier`（drop 就砸屏 + 复制不生效）；复制后右下角 Toast（`TOAST_TTL=3s`）。`Esc` 先收选区/面板再当停止键。消息流与 REPL 画布**各有自己**的滚动条（当前视图右缘**固定**留 1 列；只有溢出才画 thumb；点/拖只滚当前视图，输入框/状态栏不受影响）——固定留是因为折行宽度与 md 缓存键都吃 `width`。画法只有一份 `App::render_scrollbar`，它给 `ScrollbarState::new(...)` 传的是「可滚位置数」`total - height + 1`（**不是总行数**：ratatui 的 `position` 满量程 = `content_length - 1`，传总行数会让滚到底也贴不到轨道底；2026-10-01 修）。
- ⚠ **主循环一轮 = 一帧 × 一整队回合事件**：`run` 的 `select!` 收到一个 `UiEvent::Turn` 后立刻 `drain_turn_events` 把积压的整队吃掉（**别退化成一帧一个事件**：长思考一次几百上千个增量，会被帧率钉死成每秒几十个 → 界面落后现实几十秒；实测 debug 构建、19k 行时一帧 ≈ 13ms）。事件的状态更新很便宜（`push_str` / 压 cell），贵的是**渲染**（那一帧），所以「消化整队 + 一帧只画一次」还顺带省掉中间的 markdown 重解析。
- ⚠ **渲染是每帧全量重排**（`Pane::layout` 走完全部 cells + 全量克隆行给 `Paragraph`；唯一缓存是 markdown 渲染，住 `App.pane.md`）：每个终端事件 / 流式 delta / 66ms tick 都一帧，无 dirty 标记（ratatui diff 只省终端写入）。实测与治法（① 复用上一帧排版——`rows` 与缓存在 `Pane` 里同住，最容易做 ② 只重排尾部 cell ③ 只克隆可见行）见 `docs/CHANGELOG.md` 2026-09-28。
- lean 模式（`[tui] lean`，默认 true）只压工具活动那一行（失败/取消才跟正文块，`TOOL_BODY_LINES=12` 截断）；`!cmd` 手动 shell **不吃** lean。多行粘贴必须自己 `EnableBracketedPaste`（`ratatui::init()` 不开）。
- Markdown 表格的宽度预算交给上游（`tui-markdown 0.3.10` 的 `Options::table_width`，含边框/内边距/外层引用前缀；pie 自写的 `fit_tables` 已删）；`MarkdownCache` 的缓存键**要带宽度**（表的折行结果依赖宽度）；`markdown.rs` 截断/指纹类字符串操作必须先退到字符边界（`floor_char_boundary`，裸切片遇中文会 panic 崩整屏）；`Line`/`Span` 里的 `\n` **不是换行**（会被挤掉）→ 多行提示要按 `text.lines()` 逐行 push。
- `Config.theme` **已被读取**（启动时 `Palette::resolve(&config.theme)`，认 `catppuccin` / `catppuccin-<flavor>` / 裸 flavor 名，认不出回 mocha + `[theme] …` 告警）：语义色板取自 `catppuccin` crate（槽位映射只有 `Palette::from_flavor` 一处；四个 flavor 快捷构造；不再手写 RGB）。映射 accent=blue / accent_text=crust / user=ok=green / assistant=text / tool=teal / fail=red / cancelled=overlay2 / muted=overlay0 / warn=yellow / code_bg=base。**仍缺** OSC 11 明暗自适应与 `/theme` 热切。视图层只认 `Palette` 字段名；**聚焦那几档样式也住在那儿**。

### 配置 / 提示词 / 记忆

- 配置只从 `~/.pie/config.toml` 读（`-c` / `PIE_CONFIG_FILE` / `PIE_HOME` 可重定向）。默认值只写在各自 `impl Default` 里（不再有 `DEFAULT_*` 常量）；整数字段统一 `usize`；`reserved_tokens` 认不出的字符串按「不发 max_tokens」处理；未知键忽略。`Config::load` 读完后：**配置文件优先，环境变量只兜底**——文件里显式给了非空值（原始 TOML 里这一项存在且非空白）就用文件里的，缺键/空串/全空白才用 `OPENAI_API_KEY` / `OPENAI_BASE_URL`（2026-10-27 改；以前是无条件覆盖）。**`api_key` 默认值是空串**（2026-10-27：不再内置本部署 key）→ `pie setup` 写出的默认件里也是 `api_key = ""`，实际 key 靠 `OPENAI_API_KEY` 兜底或手填。`context_window` 可写数字或 `"auto"`（`None` = 问服务端）；`Config.tools`（`[tools.read]` 这种）按下划线私有参数注入，只注入下划线且不覆盖显式传参。`Config.storage: Storage` 是**运行时属性**（`#[serde(skip)]`，与 `config_file` 同批）——默认 root 住 `config::Storage::from_env()`（搜索顺序见「会话 / 上下文 / 图片」那条）。
- 提示词分两类：`prompts/system.md` / `prompts/memory.md` 是**编译期 `include_str!`** 的内置正文（**小写文件名**），`SYSTEM.md` / `AGENTS.md` / `MEMORY.md` 是**运行时**文件：按**层**取（`config::prompt_layers` = `workspace` → … → `cwd`，含两端；CLI 的 cwd 层 = `$PWD`，SDK 不设），每层用 `Storage::prompt_file_at` 读 → `PromptFile { path, text }`；**取法不同**：`SYSTEM.md` / `MEMORY.md` 取**最深一份**（覆盖），`AGENTS.md` **逐层叠加**（根在前）。项目根 = 从 cwd 往上最近的含 `project_root_markers`（默认 `[".git"]`）的目录，**没有就没有**（不再拿 cwd 兜底、`.pie` 也不再是边界）；`AGENTS.md` 的候选名照 pi：`AGENTS.override.md` > `AGENTS.md` > `AGENTS.MD` > `CLAUDE.md` > `CLAUDE.MD`（一个目录只取命中第一份）；每份 `AGENTS.md` / `MEMORY.md` 拼进 prompt 时都带 `<… path="…">` 标签（2026-11-30 分节化）。本仓根没有 `SYSTEM.md` / `AGENTS.md` → 实际走内置那份；只有 `MEMORY.md` 会被拼进 system prompt（改它 = 改 agent 行为）。`ensure_global_memory()` 首跑写 `~/.pie/memory.md` 种子（已存在不覆盖）。
  **改提示词的唯一入口是 `chat(messages)` 开头的 `system`**（2026-11-29）：`Session::push_messages` 见到开头的 `system` 就 `set_system_override` —— 它**就是**发出去的那条 system（**照抄**：不拼 `SYSTEM.md` / `AGENTS.md` / 记忆 / `append_system_prompt` / 运行时状态，一个字都不加，`refresh_runtime_state` 也跳过；照抄的语义可预测，要那些层的人别传 `system` 就行）。多条按 `\n\n` 合成一条；中段 `system` 仍是普通消息。覆盖落成 `system` 条目（`verbatim: true` + 一个 `preamble` 节，last-wins）→ `-r` 载入、`/clear`、`rebuild_log`（压实）都认它，**不落这一条的话注入的提示词会在恢复会话时静默消失**。
  同一条 `system` 条目还是**增量 patch**（对齐 pi 的 `diffSystemPromptSections`）：只在提示词**真变了**时写，而且**只写变了的节**（`/cd` 就只写 `runtime` 一节），回放时按 `name` 折叠到配置基线之上 —— 所以 `-r` 之后改 `AGENTS.md` 依旧生效（配置是期望值，差别再追加一条 patch）。压实（`rebuild_log`）会写一条**全量**当新基线。
  而 `messages[0]` 那条消息自己带 `sections`（`Message::sections`，**只进会话文件、不进 API**，对齐 pi 的 `SystemMessage.sections`）：`content` 是渲染后的文本（发出去的就是它），`sections` 让复盘能答"模型当时看到的是哪几节、各是什么"。`Config.system_prompt` 仍是「进程级默认」，只在不传 `system` 时生效。
- **时间只有一个时钟出口**（`config.rs`）：`config::now() -> Duration` 是唯一碰 `SystemTime` 的地方，其余是**纯函数**——`fmt_local`（展示，本地偏移走 `localtime_r`）、`civil`（Hinnant 的 civil_from_days，私有）。**落盘统一 unix 秒数字**（压缩事件的 `ts` / `uploaded_at`），显示层才格式化；旧会话里的 ISO `ts` 只被原样打印，不解析。

### Python 绑定（bindings/pie-py）

- PyO3 0.29 + maturin，包名 **`pie`**（`import pie`；扩展模块 `pie._pie_rs`），TUI 不进绑定；规划/进度见 `docs/python-bindings.md`。
- 已落地 M0–M3 + M5：`Config` / `LlmClient` / `Registry`（含 `@pie.tool` 注册 Python 工具）/ `Session` / `Cancel` / `run()` / `arun()` / `list_sessions()` + 事件回调 + 异常层级 + 类型存根（`mypy --strict` 干净）+ `events()`。**M4 部分**：abi3 已开（`pyo3/abi3-py39`，2026-10-27）→ 一条 `cp39-abi3` wheel 覆盖 3.9+（实测 3.12 / 3.14 同一份文件均过 39 例 pytest）；还差 README 示例与 CI / manylinux。
  ⚠ `cargo build` 直接编 cdylib 必报 Python 符号 undefined（abi3 也一样）→ 一律走 `maturin build --release --interpreter <目标 python>`；把轮子装进某个 venv 用 `uv pip install --python <venv>/bin/python --no-deps <wheel>`（uv 建的 venv 没 pip）。
- **命名：同步 / 异步两套**（2026-10-04 对齐）：`Session.turn` / `pie.run` 阻塞（期间**释放 GIL**，要并发也可以 `asyncio.to_thread`）；`Session.aturn` / `pie.arun` 返回可 await 的对象（真异步：`future_into_py` + 进程级 runtime，不绕线程）。旧名 `Session.aturn_async` **已删**（不留别名）；**旧的同步 `aturn` 改名叫 `turn`**（同名反向，无法兼容 —— docstring 里写明了）。
- 另外两条约定：**一个 Session 同时只跑一个回合**（事件回调里别碰同一个 Session，要停就另线程 `stop()`）；`messages` / 事件都是 dict，字段名与 JSONL 一致。
- 构建/测试：`maturin develop`（`cargo build` 直接编 cdylib 会报一堆 Python 符号 undefined）+ `pytest tests`（本地假 SSE 端点，不联网；当前 30 例全绿）。asyncio 胶水在 `pie/_async.py`（事件从 tokio 线程经 `call_soon_threadsafe` 入队；`task.cancel()` 后要调 `session.stop()`）。
- ✅ 本机 `bindings/pie-py/.venv` 已用 uv 重建可用（CPython 3.12 + maturin/pytest，editable 安装）——直接 `.venv/bin/python -m pytest tests -q`（27 例全绿）。重建法：`uv venv --python 3.12 .venv` → `VIRTUAL_ENV=$PWD/.venv uv pip install maturin pytest` → `VIRTUAL_ENV=$PWD/.venv .venv/bin/maturin develop`。改 Python 外壳（`python/pie/*.py`）即时生效，改 Rust 要重跑 `maturin develop`（默认 debug；要快就 `--release`）。
- 陈旧残留：`python/pie_rs/`（无 `__init__.py`）是旧 module-name 时期的未跟踪 `.so`，被当 namespace package 收进来，`import pie_rs._pie_rs` 会加载过期二进制——与本包无关，别被它误导。

