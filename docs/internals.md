# pie 内部结构与本仓约定

> **长文**：改代码前读这一份。历史决策与来龙去脉见 `docs/CHANGELOG.md`；构建 / 环境 / 踩坑见
> `docs/build.md`；当前状态、用户偏好与待办见根目录 `MEMORY.md`（会话开始时自动注入）。

## 项目概述

pie 是一个极简的 agent harness，**纯 Rust 实现**（[`pi`](https://github.com/earendil-works/pi) 的 Rust 重实现，名字取自 π 的谐音）：
内置 read / edit / **writ** / **bash** 四个工具（`exec` 是第五个：基础能力、默认集不含它，要 `--tools core,exec`）、YOLO 模式（无权限确认、
不做沙箱）、模型走 OpenAI 兼容接口（DeepSeek / Qwen / vLLM / Ollama…）。

根包 `pie` 提供 CLI 和 Rust SDK。外部代码继续通过 `pie::Pie`、`pie::session` 等路径使用 SDK。
TUI 和 Server 直接依赖 `pie-core`。桌面端通过子进程运行 `pie server`，使用 stdio JSON-RPC。
Python 绑定直接依赖 `pie-core`，导入名仍为 `pie`。

## 目录结构

```text
pie/
├── Cargo.toml        # Rust workspace 与根包 pie，共用 Cargo.lock 和 target/
├── src/
│   ├── lib.rs        # 对外重导出核心 SDK，按 feature 提供 tui、server、cu
│   └── main.rs       # pie 命令入口，负责配置、子命令与启动外部程序
├── crates/core/src/  # pie-core
│   ├── lib.rs        # 核心库入口
│   ├── config.rs     # ~/.pie/config.toml + 数据存储（Storage：目录 + 落盘）+ **system prompt 的分节组装**
│   │                 #   （`SystemPrompt`：preamble / project_context / memory / addendum / runtime）
│   │                 #   + 全局记忆种子 + 项目根/时间工具
│   ├── llm.rs        # OpenAI 兼容客户端（reqwest + 手写 SSE，**无 SDK**）+ 重试 + Files API + 余额
│   ├── state.rs      # 会话级状态：`SessionState` 槽表（工具的长活对象）+ `ReplBlocks`（唯一落盘条目）
│   ├── tools/        # 工具层：Tool trait + Registry + 核心工具 + 子进程管线（grouped / collect）
│   │   ├── mod.rs    #   模块根：`pub use self::core::*` 兜住旧路径（`crate::tools::X` 不变）
│   │   ├── core.rs   #   类型 / `Ctx` / `Registry` / `tools_from_spec`（原 `crates/core/src/tools.rs`，模块根）
│   │   ├── core/     #   核心工具：read / edit / writ / bash 各一个文件 + `text.rs`（跨工具共用）
│   │   ├── exec/         # exec 工具（会话内持久的 Python 解释器）**连同它独占的两块**住这个目录：
│   │   │   ├── mod.rs    #   工具本体
│   │   │   ├── host.rs   #   长活宿主传输 + 进程生命周期（一行一 JSON、id 配对、懒重启、按进程组杀）
│   │   │   └── driver.py #   嵌进二进制的驱动（`include_str!`）
│   │   ├── task/    #   派生 subagent（独立 `pie` 子进程）并管它（**默认不装**）
│   │   │            #   pool（句柄/池子）/ spawn / scan（读盘）/ ops（四个动作）/ render / agents
│   │   └── bintool.rs #  bin 工具（L1：`--schema` 自报 manifest + stdin/stdout JSON）
│   ├── header.rs     # 工具结果的头区：`header! { … }` 块（render / split_header_body / strip_headers）
│   ├── wasm.rs       # wasm 扩展执行器（v1：tool facet，JSON 串边界；`wasm` feature，默认不开）
│   ├── session.rs    # 会话 JSONL + resume + 回合循环（Session::aturn）+ 附件投递（Files API / 内联 base64）
│   ├── entry.rs      # 会话文件（format 3）：append-only 的 entry 树（第 1 行 header，其余带 id / parent_id）；
│   │                 #   9 种 entry：message / llm_change / cwd_change / title / compaction / system / usage / compaction_event / custom / custom_message
│   │                 #   （`custom` 只剩动态的 `tool:<owner>`；`custom_message` 是扩展注入的上下文；老文件读时归一）
│   │                 #   消息上的本地字段（只进文件、不进 API）：usage / model / effort / thought_ms / source / sections / hidden / synthetic / compaction
│   ├── event.rs      # Topic / Fact、Hook、原有 Event 和会话总线
│   ├── server/       # server 的 stdio / WebSocket、方法分派、会话租约与投影
│   ├── action.rs     # 扩展「改实例」的动作通道（Actions 队列 + drain_actions 这个唯一 apply point）
│   ├── pie.rs        # 高层 SDK 面：Pie（配置 + 共享资源 + 默认参数）/ Chat；无状态调用是 `Pie::llm`
│   ├── judge.rs      # 按 rubric 给「回答 + 证据」打分（入口 `Pie::judge`，复用它的重试 / 记账）
│   ├── ledger.rs     # append-only 的 jsonl 数据集（主键去重 + provenance，重跑幂等）
│   ├── cli.rs        # 磁盘维护：会话 / 压缩原文的列表与 GC（`pie sessions` /
│   │                 #   `sessions -l` 的数据源；只读磁盘，不改会话状态。TUI 与绑定同样用它）
│   ├── context.rs    # 三级压缩 + 落盘指针 + gc + 窗口归档目录
│   ├── cancel.rs     # 取消信号（Esc / Cancel）
│   ├── notice.rs     # 一行文本通知/诊断：`warn` / `debug` / `line` —— 出口是 `tracing`（`pie::notice` / `pie::debug`）
│   ├── ui.rs         # **前端才需要**的东西（没前端就退化/丢弃）：结构化消息（tab/状态段/ask）
│   │                 #   + 叙事（进度块/流式输出/重试）—— **只交给装了 sink 的前端**，没装就丢（CLI 在 main.rs 画）
│   └── arch/ohos/    # getsockopt(SO_ERROR) 兜底
├── crates/tui/src/   # pie-tui，ratatui 界面与 OHOS 终端兼容
│       ├── app.rs        # 状态机 + 事件循环 + 全部渲染（最大的文件）
│       ├── pane.rs       # 消息流面板：每消息一条 Cell + **自己折行** + 选区切片
│       ├── tabs.rs       # 正文区的标签页（`Transcript` 唯一实现 + `Tab`）+ agent tab / 扩展 tab
│       ├── markdown.rs   # markdown → Text（按宽度缓存；表格宽度交上游 table_width）
│       ├── commands.rs   # `/` 命令补全的**候选表 + 匹配规则**（唯一事实来源，/help 由它生成）
│       ├── popover.rs    # 输入框上方那块「用完就收」的区域：候选 / 选项的渲染（高亮 + 滚窗 + 折行）
│       ├── files.rs      # `@` 文件路径补全（gitignore-aware 索引，后台建；`@..`/`@/`/`@~/` 实时列目录）
│       ├── input.rs      # 输入框（ratatui-textarea，多行 + 软换行）
│       ├── status.rs     # 底部状态栏 + 输入框 placeholder 文案
│       ├── theme.rs      # 语义色板 / 图标 / spinner 帧
│       └── clipboard.rs  # 读剪贴板图片 + 写剪贴板（长活 Copier）
├── crates/server/    # pie-server，stdio JSON-RPC 和可选的 HTTP / WebSocket
├── crates/app/       # pie-app，Tauri 桌面程序
├── crates/cu/        # pie-cu，库 pie_cu 和同名命令行程序
├── web/              # 浏览器与桌面共用页面
├── prompts/          # 内置提示词正文（**小写文件名**，`include_str!` 编译期嵌入）
├── bindings/python/  # PyO3 绑定（pie-py，使用 maturin 构建）
├── docs/             # 长文：internals.md（本文件）/ build.md（构建·环境·踩坑）/ CHANGELOG.md（历史决策）
│                     #   + extension.md / tool-contract.md / wasm-extension.md / rpc.md
│                     #   + python-bindings.md / exec-tool.md / session-state.md / sdk.md
├── MEMORY.md         # 项目持久记忆（运行时被拼进 system prompt；只留当前状态与红线）
└── README.md         # 面向人的总说明
```

## 常用命令

```bash
export PATH="$HOME/.cargo/bin:$PATH"                  # 本机 cargo 不在默认 PATH
export CARGO_TARGET_DIR=$HOME/.cache/pie-target       # 可选：产物放大盘（源码在 9p 盘时才必要）
cargo test                                            # 默认测试 pie、pie-core、pie-tui、pie-server
cargo test --workspace --all-features                   # 含桌面、CU 和绑定，需要对应的开发环境
cargo build && cargo run -- --models                  # 端点可用模型
cargo run                                             # 真 TTY + 无任务 → 进 TUI
cargo run -- "任务"                                   # 一次性（子 agent；不落盘、stderr 静音）
cargo run -- -r "接着聊"                              # 恢复最近会话；-s <id|路径> 指定会话
cargo run -- setup                                    # 补齐默认配置文件 + 全局记忆（缺什么写什么）
cargo run -- sessions -l 5 | files list                  # 维护类子命令（另有 files rm / upload）

cd bindings/python                                    # Python 绑定（不联网测试，本地假 SSE 端点）
VIRTUAL_ENV=$PWD/.venv .venv/bin/maturin develop && .venv/bin/python -m pytest tests -q
```

## 约定

### 语言与格式（edition 2024）

- 各包从根 workspace 继承 Rust **edition 2024**。
- **条件连写用 let chains**（2024 才解锁）：`if let Some(x) = a && cond { … }`，别写两层嵌套 `if`
  —— clippy 的 `collapsible_if` 会直接指出来。
- 测试里改进程级 env 一律走 `config::set_env` / `config::unset_env`（持 `ENV_LOCK`）：2024 起
  `std::env::set_var` / `remove_var` 是 `unsafe`，直接调**编译不过**（unsafe 那层收在 helper 里）。
- **rustfmt：改完代码顺手 `cargo fmt`**。⚠ 它的 **style edition 默认跟随 crate edition**（现在是 2024）
  → 换 edition 会带来一次全仓格式 diff；仓库保持 `cargo fmt --all --check`干净。

### 分层与 feature

- `pie-core` 负责会话、模型、工具、配置与事件。TUI、Server 和 Python 绑定分别依赖它。
- 根包的 `cli` 启用命令行和 stdio 服务，`web` 增加 HTTP / WebSocket，`tui` 启用终端界面。构建 `pie` 可执行文件需要 `cli` 和 `tui`，默认均已开启。
- `cargo check -p pie --no-default-features` 检查纯 SDK。库使用方可以单独开启 `server`、`tui`、`wasm` 或 `cu`。
- `src/main.rs` 通过 `pie::…` 使用库。模块声明在各包的 `src/lib.rs`。
- **命名**：拿 `Config` 当参数 / 变量就叫 `config`（**不要 `cfg`**）；绑定内部从 `PyConfig` 里取出的核心配置叫 `core_config`。

### 工具层

- **一个工具 = 一个结构体**：字段即参数、doc 首行即 `function.description`、非 `Option<T>` 即必填、
  `#[schemars(skip)]` 即私有参数；schema 由 `#[derive(Deserialize, JsonSchema)]` 派生，**没有自写宏**。
  加工具 = 写结构体 + `impl Tool` + `Registry::new()` 里加一行 `.with_tool::<T>("名字")`。
- 实现**直接写在 `impl Tool` 的 `call` 里**（`let Self { .. } = self;` 解构，没有 `_impl` 转发层）；
  只服务单个工具的辅助逻辑（图片嗅探、字节预算、头部截断、全文落盘、edit 诊断）都就地写，
  模块级只留 `head_prefix` / `tail_lines` / `format_*` 这类被多个工具共用的小事（头区的渲染/解析住 `header.rs`，不在这里）。
- **`read` 是流式扫的**（`TextScan`，2026-12-04）：逐块读 64 KiB，只留窗口里的行、边扫边数行数
  （`total` 精确）并顺手算整文件 hash（快照用）—— **内存 O(窗口)**，不随文件大小涨。任何一行都不
  整行驻留：窗口外的行只计数，超预算的行切出前 `max_bytes` 字节就跳过。UTF-8 增量校验，口径与
  `read_to_string` 一致（任何一处非法 → 「二进制文件」）。⚠ 别改回 `read_to_string` + `lines()`。
- **`edit` 在 LF 归一化文本上匹配、写回时还原行尾**（2026-12-04）：`read` 用 `lines()` 显示，
  CRLF 在模型眼里就是 LF，它照抄的 `oldText` 只有 `\n` → 不归一化的话「跨行 oldText」在 CRLF 文件上
  必然找不到。BOM 也先剥掉（模型看不见它）、写回时原样加回。`splice_text` 里 `new` 的 `\n` 换成
  **匹配处那一行自己的**行尾，没动到的行保持原样（混行尾文件不会被洗成全 LF）。
- **`Registry` 里的一条 = 一个工具**（`ToolDef`：名字 / 描述 / schema / 调用体），**不再叫 `Plugin`**
  （2026-12 改名，字段 `plugins` → `tools`）。归属（哪个插件/脚本注册的）仍住 `Registry.owners`，
  **没有折进 `ToolDef`**：`with_owner` 有「只声明归属、工具根本没注册」的合法用法
  （纯钩子插件的 `hooks` 状态、`Session` 的落盘分组），折进去要等扩展实例模型。
- **`Ctx` 是工具 / 扩展共用的执行上下文**（`tools/core.rs`）：一个类型、能力用 `Option` 表达（**不是权限**：
  `ui` 为 `None` 只因为 `-p` 一次性模式没有 TUI）。字段分四类：身份与落地（`name` / `cancel` /
  `storage` / `session_dir` / `state`）、会话只读投影（`session: SessionView`）、
  排队动作（`actions`）、未来扩展面（`tools` / `ui`）。**不持有 `Session`/`Pie` 引用** —— 跨 wasm
  边界传不了，in-tree 里回合中也借不出去（`docs/wasm-extension.md §3.3`）；要写会话走 `actions` 的
  立即/排队两档。旧名 `ToolCtx` 已改（2026-12，纯改名 + `SessionView`/`actions` 两个字段）。
- **会话级状态只有一处容器**：`state.rs` 的 `SessionState`（`TypeId → Arc<T>` 槽，`Ctx.state` 下发；
  `exec` 的 IPython 宿主、`read`/`edit` 的读快照、`ReplBlocks` 都住这儿）。`Session` 建一份、
  每次工具调用 clone 进去。⚠ **落盘的键仍写在 `Session::save` / `load` 里**（`meta["state"]`）：
  会话文件是对外契约，不该随「槽里有什么」漂移；目前只有一个可落盘条目，所以**没有**注册表那套。
  有状态的工具（`exec` 的长活 IPython）用 `ctx.state.get_or_init::<T>(…)` 存长活对象——同一 `Session`
  共享、不同 `Session` 各一份。**别把它放 `Registry`**：registry 会被多个 session 复用（绑定的常见用法）
  → 状态会串台。目前两个用户：`exec` 的长活 IPython；`read` 写、`edit` 读的 `ReadSnapshots`
  （会话级 read 快照：路径 → 整文件 hash + **读过的行区间**（多次局部 read 合并、文件一变就重置），
  用来把 `oldText` 找不到分成「你抄错了 / 你手上那份是旧的 / 你压根没读过这一段」—— **只记行号与 hash，不存内容**）。
- **`exec` 在账本里是一个节点，但不注入 `p`**（2026-12-09；2026-12-22 改）：
  `Spec.env` 传 `PIE_RUN_DIR`（`<会话目录>/children/exec`）与 `PIE_PARENT`（宿主会话逻辑全名）；
  driver 自己写一条 `custom{runtime}`（不依赖 pie 绑定）——于是 `/tab exec`、`/info`、`/task` 看得见它。
  `pid` = 解释器进程，`inline: true`（不是能用 `killpg` 调度的 task）。
  **不预置 `p`**（也没有 `progress()`）：命名空间里只有 IPython 自己的东西 + `history()`；
  要写编排就自己 `import pie`（标准 SDK）。
  **地基**：`Pie::fork` / `attach` 建出的会话都会 `announce_inline()`（写
  `custom{runtime}` + 持 `.running` 租约，租约挂在 `Session` 上），`walk`/`tree` 才看得见它们。
  ⚠ `inline` 的节点 `signal()` **拒绝** `killpg`（否则会把宿主打死）。
- **Python 环境不再预设**（2026-12-09）：`pie setup` 不建 `envs/`、不找 `uv`；解释器只有
  `[tools.defaults.exec] _python` → `[python] interpreter` → `python3` 三档。缺库就把真实报错回给模型。
- **`exec` 不带头区**（2026-12-09 改）：以前每次调用都拼 `exec` / `defined` / `new` 三行
  （解释器里有什么），现在**删了**——没信息量（代码是模型自己写的），还每轮吃上下文。
  想看就用 IPython 自带的 `%who`。`to_text` 仍会自动补 `status`（取消/超时/失败且正文为空），
  以及超限落盘时的 `saved`/`bytes` —— 那几行是有信息量的。
  ⚠ `exec` 的 `function.description` 走 **`#[schemars(description = …)]` 显式给**（不再加 doc 注释）：
  schemars 会把 doc 里的单换行**合并成空格**，而那份描述要多行（同 `Edit`）。改它 = 改模型选工具时的判据 ——
  往「什么时候该用 exec」的方向写（多段 Python / 贵的准备 / 画图 → exec；一次性命令 → bash）。
- **进度 / 流式输出**（2026-12-09；2026-12-13 补上 `bash` + 改成按 call id 配）：
  - `exec`：driver 在 `capture_output()` 里再包一层 tee（`_Tee`），把 `stdout`/`stderr` 的增量
    按 80ms / 4KB 节流发 `{"event":"stream"}` 帧（**只有** stream 帧：没有 progress API，
    跑得久就 `print`）。
  - `bash`：`collect()` 边读边推（`Streamer`：≥100ms 或 ≥8 KiB 发一次，总量封顶 256 KiB），
    两个 reader（stdout/stderr）各一个 `Streamer`（不抢 `&mut`、不加锁）。
  - 两者的 key 都是 **`ctx.stream_key()`**：优先 `tool_calls[].id`（`Ctx.call_id`，由 `Session` 分发时填），
    没有就退回工具名 —— 同一批里两个同名工具并行时，只有 id 能分开谁是谁。
    TUI 侧（`UiEvent::ToolStream`）先按 cell 的 `id` 配、对不上再退回名字；正文尾部只留 8 KiB。
    工具**结果**也按 id 配回那一行（`Cell::finish_tool`，同名并行以前会配错）。
  - 非 TUI 形态：流式输出**丢掉**（不是日志），进度照旧走 stderr 的就地刷新。
  - `!cmd`（手动 shell）不推流：它的输出直接写到终端上（不捕获），再推一份到消息流是重复。
- **解释器里有 `history()`（历史即数据）**：读的是**活的会话文件** `<会话目录>/session.jsonl`
  （每来一条消息就 append 落盘），路径经 `PIE_TRANSCRIPT` 交给 driver。
  ⚠ 它同时同步进 `user_ns_hidden`（IPython 藏 `exit` / `quit` / `open` 的同一招）→ 不出现在 `%who` 里
  （发现渠道是工具描述）；⚠ 只管**显示**，`history = 5` 照样盖掉它。
  路径**不存字段**：`Ctx::transcript()` 从 `Ctx::session_dir` 派生（`<会话目录>/session.jsonl`，存在才算）——
  一份文件、一个真相，两份状态只会对不上。没有会话语境 / 还没写过消息（含未 `save` 的暂存会话）→ `None`
  （不传 `PIE_TRANSCRIPT`，`history()` 返回 `[]`）；fork 子会话给的是它自己的增量文件
  （父前缀在父文件里、`header.fork` 指过去，不替你拼回去）。
  压缩指针（`turn` / `session`）在 **Python 侧展开**（`_read_records` 认 v3 日志 / 裸消息 JSONL / JSON 数组三种形状）；
  工具输出只给 `full_output_path`、**不**把全文塞回来（那正是它当初落盘的原因）。
  为什么值得做：我们的压缩本来就**无损**（原文都在盘上），缺的是**可达性** ——
  `[轮次原文已保存: path]` 是散文里的一个路径，要模型记得去 `read`；`history()` 把引用变成**可编程遍历的数据**。
- **`exec` 跑过的代码住进 system prompt 末尾那节（`<runtime>`）**（`meta["state"]["exec"].blocks`）：压缩会把 `tool_calls` 删掉，
  所以 `Session` **每轮开头**把消息里新增的 exec cell 收进 `repl_blocks`（**独立于压缩**、按 call id 去重、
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
- **输出协议**（模型看到的那一侧，**只由宿主生成**）：`header! { … }` 块（可选）+ 空行 + 正文。
  动态工具（bin / wasm）交回来的是 JSON（`tools::Reply`，`docs/tool-contract.md §8`），
  `header!` 由 `ToolOutput::to_text()` 渲染。头区的语法与解析只有一处定义
  `crates/core/src/header.rs`（严格 JSON object、0 键不输出、1 键单行、多键多行；`render` / `split_header_body` /
  `strip_headers`）—— 它是**给模型与程序的元数据**（`lines/total/next` / `replaced` / `wrote` /
  `saved` / `exec` / `status`），不是散文；给人看的界面用 `strip_headers` 剥掉。宿主消费的键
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
- **落盘路径是结构化的**：`Tool::call` 返回 `ToolOutput { headers, body }`（`body.spill` 只有 bash / exec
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
  `cancel::kill_group(pid, sig)` + `cancel::{SIGINT, SIGKILL}`（bash / `exec::host` 都调它）。
  shell 名字 → 起法只有一份：`tools::core::bash::Shell::by_name`（`bash`/`sh`/`zsh` → `-c`；`cmd` → `/C`；
  `powershell`/`pwsh` → `-NoProfile -NonInteractive -Command`）；候选表默认值在 `Bash::DEFAULT_SHELLS`
  （Unix `["bash", "sh"]`；Windows `["pwsh", "powershell", "cmd"]`），可由配置 `_shells` 覆盖
  （`resolve_shells`，见 `[tools] defaults.bash._shells`）。
  起进程一律走 `tools::spawn_shell`（`bash` 工具与 TUI 的 `!cmd` / `!!cmd` 共用，候选表作参数传进去），
  别在别处再写字面量。
  PowerShell 系的输出编码：`[Console]::OutputEncoding` 跟控制台输出代码页走（中文 Windows = 936 = GBK，
  重定向出来的字节就是 GBK）→ `shell_command` 在**控制台代码页不是 65001 时**给命令拼上
  `[Console]::OutputEncoding=[Text.Encoding]::UTF8; `（探针 `output_is_utf8`：挂控制台看
  `GetConsoleOutputCP()`、没挂看 `GetOEMCP()`；全局「Beta: Unicode UTF-8」开了就不拼）。
  ⚠ `-Command` 的退出码只到 0/1（`exit N` 除外）；`pwsh` 7 的 UTF-8 默认只管 `$OutputEncoding`，不管重定向。
  ⚠ 候选要逐个试：**没有 bash 的系统（OHOS / busybox / alpine）上 `execvp("bash")` 报的是
  `EACCES` 而不是 `ENOENT`**（PATH 里那个目录不可读）→ 两种错都得换下一个候选，否则模型一跑
  `bash` 工具就只得到一句 `Permission denied`。
  ⚠ **两根流都得读**：unix 上 stderr 被 `dup2(1, 2)` 并进 stdout（顺序稳定），Windows 上没有
  `pre_exec` / dup2 → stderr 是**另一根管道**，不读就会在命令写满缓冲（约 64KB）时把它卡死、
  而那些字一个也看不到。起进程的公共 configure 是 `tools::grouped`（独立进程组 + stderr 并进
  stdout）、收输出是 `tools::collect`（读两根流 + 超时 + 取消；`Ended` 三态**都保留已读输出**）
  —— `Bash::call` / shell 插件 / TUI 的 `!cmd` 共用这一份；Windows 上按「stdout 之后接 stderr」
  拼（顺序不保证，但字不丢、不卡）。
- ~~**Python 插件 / shell 插件**~~ **已于 2026-12 退役**（`pyplugin.rs` / `shplugin.rs` / `docs/sh-plugins.md`
  全部删除；宿主传输只剩 `exec` 用，搬进 **`crates/core/src/tools/exec/host.rs`**，默认构建包含该工具）。
  替代品是两份设计稿：**bin tool**（`docs/tool-contract.md`）与 **wasm 扩展**（`docs/wasm-extension.md`）。
  下面几条是它们还在时的约定，保留作为「为什么那么设计」的脉络：
  - 事件订阅曾经走 `Registry.extensions`（`ExtensionHook`）+ `Session::attach_extensions`；动作曾经走
    `Registry` 里的 `session_id → Actions` 路由表。两者都随 pyplugin 一起删了 —— 它们的共同前提是
    「宿主进程级、会话级订阅」，而 in-process wasm 实例按会话持有，不需要这层绕路。
  - `Registry.owners`（工具 → 归属）**留下了**：它还有「只声明归属、工具没注册」的用法
    （纯钩子插件的 `hooks` 状态、`Session` 的落盘分组）。
- **驱动落文件时必须带 coding cookie**（2026-12 修）：`exec/host.rs` 把超过 8KB 的驱动写临时文件再
  `python <文件>`（Windows 命令行 32767 字符上限）。macOS 自带的 Python 3.9 有个 tokenizer
  缓冲区边界 bug：**一行里多字节字符超过几百字节**就误报
  `SyntaxError: Non-UTF-8 code starting with '\xe5'`（`-c` 那条路不会踩，源码是已解码的 str）。
  修法是在文件头补 `# -*- coding: utf-8 -*-`。`exec` 的驱动 12KB 里有长中文行，不补直接起不来；
  `exec::host::tests::a_long_driver_goes_through_a_temp_file` 里放了一段 400×"中文" 当守卫。

- **磁盘布局 + 落盘都在 `config::Storage`**：`root` + `sessions()` / `context()` / `files()` / `windows()` + **`store(StoreType) -> PathBuf`**（只返回路径；`config` 那边三个一队：`hash_id(data)` 内容→hash、`name_of(path)` 路径→文件名主干（= id）、`hash_of(path)` 路径→hash 段）。`StoreType` 三形态**全是内容寻址**（名字里都是 sha256 前 16 位，同内容只落一份、已存在则不动）：`Blob`（图片副本，`files/img-<hash><ext>`，0o600 + 原子写；**只有它留扩展名**——那是用户数据，双击要能打开）/ `Raw`（压缩原文，`context/<前缀>-<hash>`）/ `Window`（`/clear` 窗口块，`windows/window-<hash>`；2026-09-29 起也内容寻址，不再带 unix 秒）。`Config.storage` 是默认值，`Ctx.storage` 把它带进工具层（bash 全文落盘用）。旧名 `context::write_raw` / `context::write_window_block` / `session::store_blob` **已删**（调用点直接 `storage.store(...)`）；`content_hash` / `image_hash_id` 已合并成 `config::hash_id(data)`（2026-09-29）；取 id / hash 段用 `config::name_of(path)` / `config::hash_of(path)`（2026-09-29 从 `session.rs` 搬进 `config` 并改名，三个函数挨着放）；四个 `config::*_dir()` 自由函数已删。`Message.raw_hash` 是无读者的死字段，已删（流水里的 `raw_hash` 仍保留：审计 / 对账用）。
- **两个根：作用域根（写）+ 全局根（兜底）**（2026-12-05 定形）。`Storage { root, global }`：
  - **全局根** = `PIE_HOME` → `~/.pie`（`config::global_dir`）。`config.toml` / `memory.md` 的兜底、
    全局记忆都在这儿。
  - **作用域根** = 写落点 + 第一查找顺位（`config::scope_dir`）：`PIE_HOME` 给了 → 单根；
    cwd 在 workspace（项目根）里 → **`<ws>/.pie`**（没有就建，**不看 cwd**）；否则 `<cwd>/.pie`
    **存在**才用；否则 → 全局根。所以仓库任一子目录跑 pie 都是同一份历史、同一块黑板。
  - **`config.toml` 是覆盖式**：`Storage::config_layers()` = `[<全局根>/config.toml, <作用域根>/config.toml]`
    （只含存在的），`Config::load_overlay` 依次深合并 —— **同一个 key 后层赢**，嵌套表递归合并，
    数组整体替换（所以「全局配端点、仓库只改 model」成立）。`-c` 是显式指定，只读那一个（不合并）。
    回写落点（`config.config_file`）= 最后一层；一层都没有 → `<全局根>/config.toml`。
  - **其余仍是“先找到先用”**（不合并），顺序 = `Storage::lookup_roots()`（作用域根 → 全局根）：
    `memory.md` 取第一个存在的；`-s <纯名字>`、`-r` 也是这个顺序（都没有才新建，且建在**作用域根**）；
    `extensions/` 是**两处都扫、同名以作用域根为准**。
  - `workspace` 是 `Config` 算的（`project_root_markers` 默认 `.git`，或 `-w` 显式），而配置本身要
    先知道存储位置 → `Storage::from_env` 先用默认 markers 猜一次，`Config` 定了 workspace 再
    `resync_scope` 纠正（`/cd` **不**纠正：切目录不搬历史、也不重拼提示词）。
  - `sessions/` / `files/` / `envs/` 全跟作用域根；`pie setup` 只在**没有**本地
    `config.toml` / `memory.md` 时补**全局**那份（否则会在仓库里种一份默认配置，用“先找到先用”
    把 `~/.pie` 的真配置挡住）。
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
  （`Session::enforce_document_budget`，`FileEntry.kind == Doc` 认哪些 id 是文档；认不出时按 400 兜底全算上）。
- 事件形状（**词汇表一处定义**：`event.rs` 的 serde `tag = "type"` + `rename_all = "snake_case"`，
  `Event::name()` 与之一致、有契约测试钉住；字段以 `event.rs` 为准，本节只列形）：
  `TurnEvent::{ContentDelta{text}, ReasoningDelta{text}, ToolCall{id, name, arguments},
  ToolResult{id, name, text, arguments, status}, Message{message}, Answer{text}}`
  （`content_delta` / `reasoning_delta` / … 就是线上 `type` 值）；会话侧 `SessionEvent::{TurnStart{input},
  TurnDone{answer, error, elapsed_ms}, Compacted{level, path, hash}, Cleared{archived, count},
  ModelChanged{previous, current}, CwdChanged{to}, Close{id}}`。
  **订阅按名字**：`Session::on(kind, f)` / 绑定的 `Session.on(kind, cb)`，`"*"` = 全部；
  Rust 侧不会为没订的事件建 dict。**派发一律同步**（无后台队列）：发事件那条线程挨个调监听者，
  慢监听者拖的就是它；要异步自己在监听者里往 channel 一丢。（`cwd_changed` 由
  `Session::set_cwd` / `adopt_process_cwd` 发；目录没变不发。）
  **监听者拿 `&mut Event`（按注册顺序链式）**：动作前的事件可以在里面**改写**，后面注册的看到的是
  改过的值。白名单在 `event::apply_rewrite` —— 现在只放 `tool_call` 的 `name` / `arguments`
  （换工具、改参数），其余只读。`aturn` 的 `tool_call` 流程是「先 ask（改写 + 否决）→ 用改后的参数
  执行 → `ToolResult.arguments` 给**实际执行**那份 → 改写时打一条 `notice::debug`」。
  ⚠ **Python 面不能改写**（回调拿到的是 dict 副本，改不回宿主）：只能观察 + 否决。
  ⚠ 曾经的 `Start{id, resume}` 删了（2026-12-13）：它描述的是「会话构造完那一瞬」这种
  **一次性边界**，而订阅最早也在构造返回之后 —— push 型事件对边界时刻无能为力。
  ⚠ `message`（一条完整消息组装好了）与 `close`（会话销毁，`Drop`）是后加的两个：前者与 `messages`
  里那条**一一对应**（`push_message` 是唯一写入口，user / assistant / tool / 取消与失败的收尾回执都走它）；
  后者的触发点就是 `Session` 的 `Drop`（发事件的线程＝drop 的那条）。
- 取消（`cancel.rs`）：`AtomicBool` + `Notify`（**`notify_waiters` 不补发** → 先查标志再 await）。取消点：`aturn` 每步开头、模型请求 `select!` race、shell 等待时 race + `killpg`。收尾保证 API 序列合法：未执行的 `tool_call` 补 `CANCEL_TEXT` 的 tool 消息 + 历史写一条 `CANCEL_TEXT` 的 assistant。TUI 侧取消只有 `Esc`（`/stop` 已移除）。
- **失败也要留一条 assistant**：两处 `model_call` 出错的退出路径都先 `push_error_turn`（内容 `[请求失败] <错误>`，常量 `ERROR_TURN_PREFIX`）再 `return Err` —— 不补就留下「没人应答的提问」。调用方仍拿到 `Err`。

### 模型层（llm.rs）

- reqwest + **手写 SSE**，不含任何 SDK；`GET /user/balance` 查余额（金额是字符串）、`GET /models` 列模型。
- **请求体只有一处出口** `request_body`（`complete` / `stream` 共用）：`model` + `messages`，可选 `tools` / `reasoning_effort` 或关闭思考的 `thinking:{type:disabled}` / `max_tokens` / `stream`+`stream_options`。**按次覆盖**走 `llm::RequestOptions`（enum、按协议分：现在只有 `ChatCompletions { reasoning_effort: Option<&str>, response_format: ResponseFormat }`，将来 Responses API = 加一个变体；`Default` 手写）—— 从 `LlmClient::complete`/`stream` 一路透到 `Session::aturn` 与绑定的 `turn`/`aturn`/`turn_future`/`run`/`arun`（CLI/TUI 不暴露、传 `RequestOptions::default()`）；`reasoning_effort` 的 `None` = 客户端自身的，空串/`none` = 关闭思考，`response_format` 的 `Text` 默认 = **不发**该字段。归一逻辑住 `config::normalize_reasoning_effort`（`Config` 那个方法也调它）。对照文档**没补**的：`temperature`/`top_p`/`stop`/`tool_choice`/`logprobs`/`user_id`（两个 `*_penalty` 已 deprecated、不发是对的）。
- 重试收敛成**唯一驱动器** `LlmClient::with_retry(what, op, decide)` + 枚举 `Retry::{Backoff, Now, Give}`：`complete`/`list_models` 用 `default_retry`（额度 = `1 + max_retries`，只认 408/409/429/5xx 与传输层异常），`stream` 的两条特例写在它自己的 `decide` 里（**已吐过增量 → Give**；400 拒 `stream_options` → 改写开关 + `Now`，不占额度）。`Retry-After` 优先并夹在 `[1.0, 60.0]`。重试进度走 `ui::retry(key, Retry{attempt,total,delay}, …)`（带结构信息，不是拼好的字符串）：TUI 侧显示在**状态栏右下角**、**不进消息流**；其它进度（扩展的 `ui.progress`）仍走 `ui::progress` → 消息流里同 `key` 就地更新的一个块。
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
- 子命令：`setup`、`sessions [-l/--all/--json]`、`files list` / `files rm <id>` / `files upload`（`list`/`rm` 只看云端），另有 `--models`、`--stat`、`-r/--resume`、`-s/--session <id|路径>`（存在则载入否则新建）。
  ⚠ **没有 `context info|verify|gc`，也没有 `files gc`**：引用追踪那一层已退场（`docs/session-state.md §6`），
  `context/` / `windows/` 的落盘原文不过期、不回收（要清理只能手工删目录）。

### TUI（crates/tui/src/）

- 依赖：`ratatui 0.30` + `crossterm 0.29`（`event-stream`）+ `ratatui-textarea 0.9`（多行 + 软换行）+ `tui-markdown 0.3.10`（默认特性 `highlight-code` 开着 = syntect 高亮，代价是 oniguruma/`cc`；**表格折行交上游** `Options::table_width(w)`，默认 `None` = 自然宽度）+ **`ansi-to-tui 9`（工具正文里的 ANSI → 带样式的 `Text`；依赖 `ratatui-core 0.1`，与 ratatui 0.30 同一棵树）** + `catppuccin 2.8`（开 `ratatui` feature）+ `arboard` + `ignore`（`@` 索引）+ `unicode-width`（显示宽度）+ `unicode-segmentation`（**词级折行**的词边界：只给 `WrapMode::WordOrGlyph` 档用）。全在 `tui` feature 下。（`ratatui-image` 已随 REPL 画布于 2026-12-09 删除。）
- 状态栏在**最下方**：左侧常驻 `<模型> · <思考深度> · <目录名> │ 用量 │ 余额`（千分位 + 百分比、不带 `tok`），右侧只有活动指示（spinner + 计时）贴右缘。**目录只显示 basename**（2026-12-13；全路径 `/Users/…/pie` 占 27 列，而状态栏宽度固定 —— 要看全路径用 `/cd` 空参或 `/status`），而且取的是**会话的** `effective_cwd()`（`config.cwd` > 进程 cwd）—— 与工具解析相对路径读的 `SessionView.cwd` 同一个口径（以前这里裸用 `std::env::current_dir()`，SDK `Pie::open(dir)` 下会跟工具不一致）。**退避重试也画在那里**（`⠹ Retry 1/5 after 2.1s`，倒计时；`Activity::Retry`）：它不属于消息流，而属于“这一回合在等”；倒计时归零就退回 `Waiting…`。余额查不到（非 DeepSeek 端点常见 404）就不显示且不再每回合白试。快照结构 `Snapshot::capture(&Session)` 是字段唯一来源。
- **正文区只有一块实现**（`tabs.rs` 的 `Transcript`）：`cells` + `Pane` 排版 + 滚动 + 拖选复制 + 滚动条。主界面持一个、每个 tab 也各持一个（agent 轨迹 / 扩展推的行都是 `Cell::Plain`）。tab 只多两样：`label` 与 `follow: Option<Follow>`（正在跟哪个子会话的 `session.jsonl`）。`/tab <key>` 进、`Esc` 出（滚上去时先回底，贴底再一下才退；退出不打断里面那个 agent：tab 是只读窗口，停它走 `/cancel`）。REPL 画布已于 2026-12-09 删除。
- 输入框：`ENTER` 发送、`Shift+Enter`/`Ctrl+J` 换行、`Ctrl+A` 全选、`Ctrl+C`/`Ctrl+D`（空输入）退出、`Ctrl+G` **只认图片**；`↑`/`↓` 翻输入历史（输入为空或正在翻历史时），**`PgUp`/`PgDn` 同口径**（有历史且输入框空着/正在翻历史 → 翻历史，否则滚当前视图）—— 历史在启动时按 messages 回填（`Input::seed_history`，只收非 `synthetic` / 非 `hidden` 的 user 消息，相邻重复只留一份、上限 200 条），所以 `-r` 回来就能把当初的提问一条条提上来；高度 = 文本行数 + 1 且 `MIN_H = 3`、上边框与光标**都跟随窗口焦点**（规则住在色板 `Palette::style_emphasis` / `style_caret`）：聚焦 = accent，失焦 = muted（**状态栏也一起变灰**）。边框交控件渲染（`set_block`），内容区（`inner_rect()`）就是渲染时从同一个块里取的那块（记在 `Input::inner`）；插入符位置问控件 `screen_cursor()`；滚轮悬在输入框上且它能滚时滚输入框，否则滚当前正文块。
- **宽字符后半格的 diff 盲区**：`BufferDiff` 不重画宽字形后面那格（模型里它就是普通空格，与真空格全等）→ 被删汉字右半边 / placeholder 里 `⏎`·`⇧` 的碎片会**永久残留**。`input.rs` 的 `StaleTail` 每帧把「已写区间右边、上一帧写过的那段」标 `AlwaysUpdate` 强制重画（只在行变短那帧；静止帧零开销）；⚠ **只标已写区间之外**——写正文里那格会把汉字擦掉半个。光标压在宽字符上 = 2 格 accent **有意保留**。
- **终端光标每帧都摆到插入符上**（`App::run`：`draw` 之后 `terminal.set_cursor_position(Input::caret_position())`，光标本身仍隐藏）：IME 候选框的锚点是**终端光标单元格**，不摆就停在「上一帧 diff 最后写入的格子」——点一下消息流就会把候选框带到点击处。
- `/` 命令候选表 `commands::COMMANDS` 是唯一事实来源（`/help` 由它生成）；已移除的旧命令在 `commands::REMOVED`。候选渲染在 `popover::panel_lines`（它也给对话框选项和 `@` 文件候选用）。`/cd <路径>` = **只切工作目录**（2026-12-13 改）：`set_current_dir` + `Session::adopt_process_cwd()`（只改 `config.cwd`；**不重拼提示词**、也不动项目根） + 消息流一条 `Notice`（**只一行**：`已切换工作目录：<新路径>`；只有新目录带 `.pie/` 时补一句「重启 `pie` 才用」）+ 作废 `@` 索引（`file_index = None`）；`~` 会展开；数据根不动。⚠ 为什么不再重拼：切到一个目录就默默换 `SYSTEM.md` / `AGENTS.md` / `MEMORY.md` 那几层，比“规则陈旧一点”难查得多（而且 `prompt_layers` 在 cwd 落到 ws 之外时会把**旧项目**那层也拼进来 —— `/cd` 不会去重找项目根，`project_root_at` 只在启动 / `Pie::open` 跑）。⚠ **不往会话历史里插消息**（2026-10-03 改）：模型看到的 cwd 来自 system prompt 的**最后一节 `<runtime>`** —— `system_prompt::runtime_state()` 产内容，`Session::refresh_runtime_state` 在**每个 `aturn` 开头** `set(RUNTIME, ..)` 后重渲染 `messages[0]`（幂等：内容没变就逐字相同，服务端前缀缓存不失效）。为什么不住历史里：往历史插一条 system 会被轮次级压缩卷进 `[轮次原文已保存]` 摘要（span = 相邻两个 user 之间的**一切**，不按 role 过滤）→ 模型再也看不见；`messages[0]` 则压缩免疫（轮次级只在 user 之间动手、会话级明确「system 不动」）。`@` 路径补全用 `ignore`（`require_git(false)` + `git_global(false)` + `hidden(true)`）建 cwd 索引（`MAX_ENTRIES=20000`、`spawn_blocking`、回合结束后标 stale + 60s TTL）；接受目录时留「路径补全会话」可逐层钻。索引之外的目录也能列：`@..`/`@/`/`@~/` 走实时 `read_dir`（只列一层、不依赖索引；`~` 插入时展开成绝对路径，因为 `read` 不认 `~`）。
- 消息流**自己折行**（`Pane::layout`，每条消息一个 `Cell`，`CellBlock::rebuild(&Cell, palette, width, lean)` 重建自己的显示行（`CellBlock::render` 里那个 match 就是"这条消息长什么样"）；**增量**：宽度/简洁/配色没变且某条 cell 的指纹没变 → 那条整块复用，只有变了的才重折）：滚动偏移按折行后的显示行数、复制按源文本切（`Pane::slice_text`：软换行不产生换行、宽字符不劈开、行首装饰按 `Row::indent` 跳过）。**消息流的折行与行首宽度都只住 `pane.rs` 一处**：`CellBlock::push_line` 是唯一折行出口（折行宽度 = `width - indent`），`WrapMode`（两档：**生产走 `WordOrGlyph`** = 词级断 + 超长词退回逐字断，规则对齐 `ratatui-textarea`；`Glyph` = 纯逐字硬断。没有 `WRAP_MODE` 常量，档位就是 `CellBlock::push_line` 里那个字面量）、`wrap_segments`、`PREFIX_CELLS`（用户消息 `› ` 悬挂缩进宽度）、`char_width` 都在那儿；`Row` 自描述（`indent` + `continues`）；`Cell` 是**纯数据**（`&[Cell]` 即可排版），`App.pane: pane::Pane` 只持 `frame_key` + **`blocks: Vec<CellBlock>`**（与 `cells` 下标一一对应）；每块 = 那条 cell 的显示行 + 指纹 + **它自己的 markdown 缓存**（三样捆一起，不可能错位），`is_stale` / `rebuild` / `render` / `push_line` / `end_cell` / `markdown_lines` 都是它的方法——**拿到 `&mut CellBlock` 就物理上只能写这一条**。`Pane::total()` = 行总数、`Pane::iter()` = 按序迭代（`App` 只用这三个接口）。**输入框是普通编辑器**：软换行固定 `WrapMode::Glyph`（**不跟消息流对齐**：它复刻控件的字素级逐字折行）、不带 `› `；**几何不共用**（它的 `screen_rows` 只复刻控件那份，供命中 / 框高 / 残影 / 视口滚动用）。鼠标捕获为滚轮常开 → 框选/拖选自算；写完剪贴板用长活 `Copier`（drop 就砸屏 + 复制不生效）；复制后右下角 Toast（`TOAST_TTL=3s`）。`Esc` 先收面板/停回合，再收选区。滚动条画法只有一份（`Transcript::render`），它给 `ScrollbarState::new(...)` 传的是「可滚位置数」`total - height + 1`（**不是总行数**：ratatui 的 `position` 满量程 = `content_length - 1`；2026-10-01 修）。
- ⚠ **主循环一轮 = 一帧 × 一整队回合事件**：`run` 的 `select!` 收到一个 `UiEvent::Turn` 后立刻 `drain_turn_events` 把积压的整队吃掉（**别退化成一帧一个事件**：长思考一次几百上千个增量，会被帧率钉死成每秒几十个 → 界面落后现实几十秒；实测 debug 构建、19k 行时一帧 ≈ 13ms）。事件的状态更新很便宜（`push_str` / 压 cell），贵的是**渲染**（那一帧），所以「消化整队 + 一帧只画一次」还顺带省掉中间的 markdown 重解析。
- ⚠ **渲染是每帧全量重排**（`Pane::layout` 走完全部 cells + 全量克隆行给 `Paragraph`；唯一缓存是 markdown 渲染，住 `App.pane.md`）：每个终端事件 / 流式 delta / 66ms tick 都一帧，无 dirty 标记（ratatui diff 只省终端写入）。实测与治法（① 复用上一帧排版——`rows` 与缓存在 `Pane` 里同住，最容易做 ② 只重排尾部 cell ③ 只克隆可见行）见 `docs/CHANGELOG.md` 2026-09-28。
- **提示消息的四个出口**（2026-12-04 整理）：消息流（`Cell::Notice`）只放「发生过的事」——
  真实结果 + 用户能行动的告警；一次按键没生效 → 右下角 toast；补全降级 / `/help` → 面板；
  工具契约、历史修复这类诊断 → `notice::debug`（默认关；`PIE_LOG=pie::debug=debug` 才落盘/上屏）。
  通知的正文不带 `[warn] ` 前缀（来源标记保留）。
- 输入历史（`↑` / `PgUp`）住内存：`[tui] histsize`（默认 **65536**，`0` = 不留）既是 `-r` 回填的上限、
  也是本会话新敲的上限，超了丢最旧的（`Input::with_history_size`）。**只收真提问**（2026-12-27）：
  `Input::take` 自己不再记历史，由 `App::submit` 确认不是 TUI 层输入后再 `Input::remember`
  —— `/` 开头被 TUI 吃掉的那几类（`commands::is_local_command` = 已知命令 / 已移除 / 长得像命令）
  不进：它们不进会话（`-r` 回填的历史里本来也没有），留着会在翻历史时弹出补全面板。
- lean 模式（`[tui] lean`，默认 true）只压工具活动那一行（失败/取消/超时才跟正文块，`TOOL_BODY_LINES=200` 截断；2026-12-13 从 24 抬上来的：24 行看不下一次 `ls -l`，而再往上放开只会让最长那条吃掉整屏）；`!cmd` 手动 shell **不吃** lean。**单条可点开**（2026-12-13）：点一下带正文的工具行就展/收；默认看 `tool_body_shown`（`manual || !lean || 失败/取消/超时 || (live_output && 在跑)`）—— 默认（`live_output = false`）时**跑着的行也收成一行**，实时输出要**点开**才看（用户要求：默认不刷屏）；`[tui] live_output = true` 则跑时就展开。三态 `Cell::Tool.expanded: Option<bool>`（`None` = 跟默认，`Some` = 用户明确要开/关；切换看的是当前**实际可见性**取反）；思考行同理（`None` = 收起）。重排后把那一行钉在原位（贴底时则继续贴底）；裸点一下不当“选中 1 个字符”复制（**判据是“选区还是个单点”**，不是按下/松开坐标相等 —— 真终端手抖 1 格很常见）。多行粘贴必须自己 `EnableBracketedPaste`（`ratatui::init()` 不开）。
- Markdown 表格的宽度预算交给上游（`tui-markdown 0.3.10` 的 `Options::table_width`，含边框/内边距/外层引用前缀；pie 自写的 `fit_tables` 已删）；`MarkdownCache` 的缓存键**要带宽度**（表的折行结果依赖宽度）；`markdown.rs` 截断/指纹类字符串操作必须先退到字符边界（`floor_char_boundary`，裸切片遇中文会 panic 崩整屏）；`Line`/`Span` 里的 `\n` **不是换行**（会被挤掉）→ 多行提示要按 `text.lines()` 逐行 push。
- **工具正文的 ANSI 在 TUI 里是真的颜色**（`pane::styled_lines` → `ansi-to-tui::IntoText`）：`cargo fmt --check` / `git diff` 那种彩色输出不再是一堆可见的 `[31m`。行级样式用 **muted 打底**（`Line::style`）→ ANSI 显式设的颜色 / 修饰盖在上面；`\t` 由 `pane::expand_tabs` 补到下一个 tab stop（`unicode-width` 给 `\t` 的宽度是 0）。折行不用改：`wrap_line_into` 本来就是**逐字符带样式**展开再重新合成 span 的。⚠ 只解析**要显示的前 `TOOL_BODY_LINES` 行**（流式期间这个函数每帧都跑），行数仍按原文数（省略提示不变）；`ansi-to-tui` 把 `\r` 当**换行**（终端里是回行首覆盖）→ 进度条在 TUI 里占多行，而发给模型的版本由 `text::sanitize` 取**最后一段**。
- **发给模型的那份是剥过的**（`text::sanitize`）：历史与事件里存的是**原文**（TUI 要靠它渲染颜色，外部观察者也可能要样式），只有 `Message::to_api` 这一个出口清洗 —— tool / user 的 `Text`，以及 `Parts` 里 `type == "text"` 的块（附件一个字节不动）。`context::summarize_turns` 同样过它。
- `Config.theme` **已被读取**（启动时 `Palette::resolve(&config.theme)`，认 `catppuccin` / `catppuccin-<flavor>` / 裸 flavor 名，认不出回 mocha + `[theme] …` 告警）：语义色板取自 `catppuccin` crate（槽位映射只有 `Palette::from_flavor` 一处；四个 flavor 快捷构造；不再手写 RGB）。映射 accent=blue / accent_text=crust / user=ok=green / assistant=text / tool=teal / fail=red / cancelled=overlay2 / muted=overlay0 / warn=yellow / code_bg=base。**仍缺** OSC 11 明暗自适应与 `/theme` 热切。视图层只认 `Palette` 字段名；**聚焦那几档样式也住在那儿**。

### 配置 / 提示词 / 记忆

- 配置只从 `~/.pie/config.toml` 读（`-c` / `PIE_CONFIG_FILE` / `PIE_HOME` 可重定向）。默认值只写在各自 `impl Default` 里（不再有 `DEFAULT_*` 常量）；整数字段统一 `usize`；`reserved_tokens` 认不出的字符串按「不发 max_tokens」处理；未知键忽略。`Config::load` 读完后：**环境变量优先**——`OPENAI_API_KEY` / `OPENAI_BASE_URL` 设了（非空、非全空白）就用它，**盖掉**配置文件里的 `api_key` / `base_url`；没设才用文件里的（2026-12-02 改；2026-10-27 起那一版是反过来的「文件优先，环境变量只兜底」）。**`api_key` 默认值是空串**（2026-10-27：不再内置本部署 key）→ `pie setup` 写出的默认件里也是 `api_key = ""`，实际 key 靠环境变量 `OPENAI_API_KEY`（优先于文件）或在文件里手填。`context_window` 可写数字或 `"auto"`（`None` = 问服务端）；`[tools]` 段三个保留键：`spec`（装哪些工具，`--tools` 同语法；不写 = 默认集、`[]` = 一个都不装；优先级 `--tools` > 配置 > 默认） / `parallel`（同批 `tool_calls` 是否并发，缺省 `true`） / `defaults.<工具名>`（每工具的默认参数：`_` 开头的私有参数一律注入、其余要 schema 里真有这个参数名才注入，不覆盖显式传参）；`tools = ["core","task"]` 是数组简写（= 只给 `spec`），内存与落盘一律表形态，落盘的 `defaults` 是**行内表**（`defaults = { bash = { _max_lines = 200 } }`）；老写法（`[tools.<工具名>]` / 顶层 `parallel_tools`）在 `Config::load` 里先搬到新位置并发 warn（`migrate_legacy_tools`），新键优先。`Config.storage: Storage` 是**运行时属性**（`#[serde(skip)]`，与 `config_file` 同批）——默认 root 住 `config::Storage::from_env()`（搜索顺序见「会话 / 上下文 / 图片」那条）。
- 提示词分两类：`prompts/system.md` / `prompts/memory.md` 是**编译期 `include_str!`** 的内置正文（**小写文件名**），`SYSTEM.md` / `AGENTS.md` / `MEMORY.md` 是**运行时**文件：按**层**取（`config::prompt_layers` = `workspace` → … → `cwd`，含两端；CLI 的 cwd 层 = `$PWD`，SDK 不设），每层用 `Storage::prompt_file_at` 读 → `PromptFile { path, text }`；**取法不同**：`SYSTEM.md` / `MEMORY.md` 取**最深一份**（覆盖），`AGENTS.md` **逐层叠加**（根在前）。项目根 = 从 cwd 往上最近的含 `project_root_markers`（默认 `[".git"]`）的目录，**没有就没有**（不再拿 cwd 兜底、`.pie` 也不再是边界）；`AGENTS.md` 的候选名照 pi：`AGENTS.override.md` > `AGENTS.md` > `AGENTS.MD` > `CLAUDE.md` > `CLAUDE.MD`（一个目录只取命中第一份）；每份 `AGENTS.md` / `MEMORY.md` 拼进 prompt 时都带 `<… path="…">` 标签（2026-11-30 分节化）。本仓根没有 `SYSTEM.md` / `AGENTS.md` → 实际走内置那份；只有 `MEMORY.md` 会被拼进 system prompt（改它 = 改 agent 行为；⚠ **记忆默认关**，`memory = true` 才会拼）。`ensure_global_memory()` 首跑写 `~/.pie/memory.md` 种子（已存在不覆盖）。
  **改提示词的唯一入口是 `chat(messages)` 开头的 `system`**（2026-11-29）：`Session::push_messages` 见到开头的 `system` 就 `set_system_override` —— 它**就是**发出去的那条 system（**照抄**：不拼 `SYSTEM.md` / `AGENTS.md` / 记忆 / `append_system_prompt` / 运行时状态，一个字都不加，`refresh_runtime_state` 也跳过；照抄的语义可预测，要那些层的人别传 `system` 就行）。多条按 `\n\n` 合成一条；中段 `system` 仍是普通消息。覆盖落成 `system` 条目（`verbatim: true` + 一个 `preamble` 节，last-wins）→ `-r` 载入、`/clear`、`rebuild_log`（压实）都认它，**不落这一条的话注入的提示词会在恢复会话时静默消失**。
  同一条 `system` 条目还是**增量 patch**（对齐 pi 的 `diffSystemPromptSections`）：只在提示词**真变了**时写，而且**只写变了的节**（`/cd` 就只写 `runtime` 一节），回放时按 `name` 折叠到配置基线之上 —— 所以 `-r` 之后改 `AGENTS.md` 依旧生效（配置是期望值，差别再追加一条 patch）。压实（`rebuild_log`）会写一条**全量**当新基线。
  而 `messages[0]` 那条消息自己带 `sections`（`Message::sections`，**只进会话文件、不进 API**，对齐 pi 的 `SystemMessage.sections`）：`content` 是渲染后的文本（发出去的就是它），`sections` 让复盘能答"模型当时看到的是哪几节、各是什么"。`Config.system_prompt` 仍是「进程级默认」，只在不传 `system` 时生效。
- **时间只有一个时钟出口**（`config.rs`）：`config::now() -> Duration` 是唯一碰 `SystemTime` 的地方，其余是**纯函数**——`fmt_local`（展示，本地偏移走 `localtime_r`）、`civil`（Hinnant 的 civil_from_days，私有）。**落盘统一 unix 秒数字**（压缩事件的 `ts` / `uploaded_at`），显示层才格式化；旧会话里的 ISO `ts` 只被原样打印，不解析。

### Python 绑定（bindings/python）

- PyO3 0.29 + maturin，包名 **`pie`**（`import pie`；扩展模块 `pie._pie_rs`），TUI 不进绑定；规划/进度见 `docs/python-bindings.md`。
- 已落地 M0–M3 + M5：`Config` / `LlmClient` / `Registry`（含 `@pie.tool` 注册 Python 工具）/ `Session` / `Cancel` / `run()` / `arun()` / `list_sessions()` + 事件回调 + 异常层级 + 类型存根（`mypy --strict` 干净）+ `events()`。**M4 部分**：abi3 已开（`pyo3/abi3-py39`，2026-10-27）→ 一条 `cp39-abi3` wheel 覆盖 3.9+（实测 3.12 / 3.14 同一份文件均过 39 例 pytest）；还差 README 示例与 CI / manylinux。
  `bindings/python/build.rs` 用 PyO3 配置链接参数，支持直接构建 workspace。安装扩展用 `maturin develop`，打包用 `maturin build --release`。
- **命名：同步 / 异步两套**（2026-10-04 对齐）：`Session.turn` / `pie.run` 阻塞（期间**释放 GIL**，要并发也可以 `asyncio.to_thread`）；`Session.aturn` / `pie.arun` 返回可 await 的对象（真异步：`future_into_py` + 进程级 runtime，不绕线程）。旧名 `Session.aturn_async` **已删**（不留别名）；**旧的同步 `aturn` 改名叫 `turn`**（同名反向，无法兼容 —— docstring 里写明了）。
- 另外两条约定：**一个 Session 同时只跑一个回合**（事件回调里别碰同一个 Session，要停就另线程 `stop()`）；`messages` / 事件都是 dict，字段名与 JSONL 一致。
- 在 `bindings/python` 中运行 `maturin develop` 和 `python -m pytest tests -q`。asyncio 胶水在 `pie/_async.py`（事件从 tokio 线程经 `call_soon_threadsafe` 入队；`task.cancel()` 后要调 `session.stop()`）。
- ✅ 本机 `bindings/python/.venv` 已用 uv 重建可用（CPython 3.12 + maturin/pytest，editable 安装）——直接 `.venv/bin/python -m pytest tests -q`。重建法：`uv venv --python 3.12 .venv` → `VIRTUAL_ENV=$PWD/.venv uv pip install maturin pytest` → `VIRTUAL_ENV=$PWD/.venv .venv/bin/maturin develop`。改 Python 外壳（`python/pie/*.py`）即时生效，改 Rust 要重跑 `maturin develop`（默认 debug；要快就 `--release`）。
- 陈旧残留：`python/pie_rs/`（无 `__init__.py`）是旧 module-name 时期的未跟踪 `.so`，被当 namespace package 收进来，`import pie_rs._pie_rs` 会加载过期二进制——与本包无关，别被它误导。

