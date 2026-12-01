> 会话开始时自动拼进 system prompt。只记**跨会话仍然有效**的东西：当前状态、用户偏好、红线、待办。
> 长文都在文档里：`docs/internals.md`（架构 + 代码约定，**改代码前读**）、`docs/build.md`（构建 / 环境 / 踩坑）、
> `docs/CHANGELOG.md`（历史与来龙去脉）。与代码冲突时**以代码为准**，过时条目就地改或删。

## 用户偏好（会改变行为的）

- 信奉 YOLO：不要权限确认、不要沙箱，工具直接执行。
- 极简、可扩展；能不引依赖就不引（自写 SSE / `Cancel` / 折行；除 TUI 高亮那条外零 C 依赖）。
- **功能尽量内联**：不给单一消费者写私有辅助函数；**也别为了方便测试而拆功能**（判据只有「有没有第二个消费者」）。
- 工具名 `writ` / `bash`（不是笔误，别「修」回去）。
- 要 pie 更多用 `repl`（多段 Python / 贵的准备 / 画图 / 反复试），别用 `bash` 反复 `python3 -c`。
- TUI 形态参考 codex：状态栏在最下方，消息流从第一行开始。
- 内置提示词正文用**小写文件名**（`prompts/system.md`），与运行时按名找的 `SYSTEM.md` 区分开。
- 命名：`Config` 当参数就叫 `config`（**不是** `cfg`）；绑定的核心配置叫 `core_config`；
  长活 Python 宿主模块叫 `pyplugin`（旧名 `pytool`）。
- **别擅自扩大改动范围**：全仓格式化、搬目录、改一堆无关文件这类「一次性大 diff」先问。
- ⛔ **绝对不许 push**（2026-11-22 强调）：远端只能 `ls-remote` / `remote -v`；只有用户当次明确说「push」才推他指定的那一个引用。
- ⛔ **不许运行会真上传 / 真花钱的测试**（2026-11-24 强调：「可以写这种测试，但绝对不准跑」）：Files API 上传（尤其文档，按页计费）只能写不能执行，测试一律离线。

## 项目现状（一句话版）

- 纯 Rust 的 agent harness（TS 版 `pi` 的 Rust 重实现）：bin `pie` + lib `pie` + `bindings/pie-py`（独立 workspace）；
  两个 `Cargo.toml` 都是 edition 2024。本机树 `/Users/luxrck/Projects/pie`，远端 `git@github.com:luxrck/pie.git`（只能 SSH）。
- 内置 5 个工具（read / edit / writ / bash / repl；**默认集只有前 4 个**——`repl` 要显式点名，
  `--tools read,edit,writ,bash,repl` / `p.tools("repl")`）+ 两种插件：`<数据根>/plugins/*.py`（长活 Python 宿主）、
  `*.sh`（一个脚本 = 一个工具，零解释器依赖）。
- 会话 = 一个目录（`session.jsonl` 条目流，首行是 `__meta__`；旧 `sessions/*.jsonl` 不再读）；`-r` 无历史时新开一个。
- **目录三兄弟互不相等**（2026-11-30，照 Codex 重做）：`cwd` = 进程 cwd（`$PWD`，**没有 `--cwd` 了**）；
  项目根 = `-w/--workspace` 或从 cwd 往上找 `project_root_markers`（默认 `[".git"]`，**`.pie` 不再算边界**）；
  数据根 = `PIE_HOME` → `<cwd>/.pie` → `~/.pie`（`-c` 可换）。提示词按层取：`workspace → … → cwd`，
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
- `reserved_tokens` **就是发出去的 `max_tokens`**（也是窗口预留），服务端只认 `[1, max_output_tokens]`；
  从 `/models` 拿到上限就夹住并告警。`context_window = "auto"` = 问服务端（拿不到回退 1,048,576）。
- 自动压缩只做工具级 / 轮次级；**会话级（整窗口）只由用户 `/clear` 触发**（换窗口 = 模型失忆）。
- TUI 期间写 stderr = 砸屏 → 一律 `log::warn`；终端开关走 `tui::init_terminal()` / `restore_terminal()`。
- **system prompt 只有一处组装**：`config::SystemPrompt`（`src/config.rs` 里的分节：
  preamble / project_context / memory / addendum / runtime）；别在 `session.rs` 里另拼一份。`runtime` 那节靠 `set(RUNTIME, ..)`，
  **没有**字符串锚点（旧的 `RUNTIME_STATE_HEADING` 已删）。`chat(messages)` 的 system 仍是整份照抄。
- 消息流的折行与行首宽度只住 `tui/pane.rs`（`CellBlock::push_line` 是唯一出口）；滚动条换算只有 `App::scrollbar_jump`。
- 按字节切字符串前先退到字符边界（`floor_char_boundary`），否则中文 panic 崩整屏、会话都落不了盘。
- 测试改进程级 env 一律走 `config::set_env` / `config::unset_env`（2024 edition 起直接调是 `unsafe`，编译不过）；
  目录隔离用 `Config { storage: Storage::at(临时目录), .. }`，别用 `PIE_HOME` 抢进程级状态。
- 修测试时警惕两类**假失败**：并行 spawn 偶发 `[exit=137]`（单跑必过）、`log` 的进程级 sink 被别的用例污染
  （断言要按自己的标记过滤）。
- 测试里**别拿相对路径当会话目录**（`Session::new(.., Some(Path::new("x")))` 会在跑测试的 cwd 建出目录）——
  一律用 `Fixture` / tmp 的临时目录。
- fmt：跑 `cargo fmt --all` 前先 `--check` 看规模（换工具链会漂，别混进逻辑提交）。
  仓库现在 fmt 干净（`6ce1bb1`），但**没有** CI 闸门、也**没有** `rust-toolchain.toml`。
- 本机 `pie` 命令是 `cargo install --path .` 装进 `~/.cargo/bin` 的拷贝：改完代码不重装，跑的仍是旧版
  （先 `lsof -p <pid> | grep txt` 确认在跑哪个）。

## SDK 面（`Pie`）：现状与红线

> 完整决策与踩坑（Files API 文档支持、观测、fork bug、hold 清单）见 `docs/sdk.md`。

- 对外**只有一个类型 `Pie`** + 两个惰性 builder（`Chat` / `Batch`；**`Spawn` 已删**）+ 值类型（`LlmOptions` 等）；
  `Agent` 只是 `pub type Agent = Pie`（`Pie::agent()` / `new_session()` 已删）。**`Session` 保持 `pub`**（别提私有化）。
- **`Llm` 句柄已删**（2026-11-29）：无状态调用是 `Pie::llm(prompt, LlmOptions) -> Completion`，
  外加 `Pie::json::<T>` / `choose(.., choices)` / `judge(..)`；`LlmOptions` 是值类型（**无链式 setter**）。
  要 `tool_calls` 但不执行 → 用底层 `llm::LlmClient::complete(msgs, tools, ..)`。
- **`Chat::then` 收 async 闭包**：`Fn(Pie, Round) -> impl Future<Output = Option<String>>`，
  `Some` = 注入一条 user 继续、`None` = 这一段结束；每段循环到 `None`，**含 `then` 的链必须配 `max_turns`**。
  `Round { index, stage_index, answer, messages }`（两个 index 0 起；`messages` = 本轮增量）。
  `until` / `json` / `Verdict` / `IntoUntil` 已删。
- **tape / cache 已删**（同一个拍板）：不再有请求中间层与指纹；测试用按顺序回话的假端点。
- 身份面 = `at` / `load` / `open`（会话落 `ws/.pie_session/`，不能换成 `.pie/`）；`persist` / `resume` **只认目录**；
  `id → 目录` 只有 `Storage::session_dir`。派生只有一个入口 `Pie::fork(&self, Inherit)`（`Inherit` = 只回答带什么上下文）。
- 取消只有一个方法 `p.cancel()`（不粘滞、只往下传）；记账只有一个口径：token = **最近一次上报**，只有 `calls` 累加。
- 工具集：`p.tools(..)` 设定 / `Chat::tools`（从这一步起）/ `Batch::tools`（只这批）；**没有** `with_tools`。
  **空与不给分开**：`""` = 无工具、`"builtin"` = 全量；`Pie::tools` 每回合同步进会话（否则对已有会话静默无效）。
- SDK 默认 `stream = true`；`timeout_seconds` 的唯一口径是**静默期**（还在进字节就不算超时）。
- SDK 的 `chat()` **不自动落盘**，要显式 `p.save()`；子任务默认带全套工具（写数据时给空 `Registry`，否则模型会去 `ls`/`read` 整仓）。
- 插件状态只有一个写法 `S.state["k"] = v`（`S.state_put` 已删）；动作名 = `Session` 公开方法名（`set_hook_state`）。
- Python 绑定 = 薄封装：可以少绑，**不能自己长新函数/新语义**（`_flow.py` / `_ledger.py` 已删，`_batch.py` 待决）。
- 已知 bug：`Pie::fork` 的子会话 key 只有毫秒精度 → 同毫秒内兄弟撞同一目录（Python 扇出已绕过；根修 = 加进程级序号）。

## 待办 / 已知缺口

- 工具 panic 未文本化（只捕 `Err(ToolError)`，panic 会带崩整个回合）。
- 工具执行进度未做（TUI 看不到 bash 跑到一半的输出）；`Tool::call` 已有 `ToolCtx`，加就挂那儿。
- 无 CI（fmt / clippy / test 都没闸门）、无 `rust-toolchain.toml`、`pie setup` 没有交互式向导。
- 工具 schema 没有逐字对拍契约测试（只有 `builtin_tool_names` 钉注册名与顺序）。
- 扩展想「拦下 + 暂停回合」只能用 `S.cancel()`（答复会变成 `CANCEL_TEXT`，看着像用户按了 Esc）；
  语义更准的做法要改核心层（当初显式砍掉的地方），**先问**。
- `-s <外部路径>` 的会话不在 `context gc` / `verify` 统计里 → 其引用原文会被回收（用户拍板：先记 TODO）。
- TUI：`Config.theme` 已接线，仍缺明暗自适应（无 OSC 11 探测）与 `/theme` 运行中热切。
- **SDK 侧**（细见 `docs/sdk.md`）：`python/pie/_batch.py`（Rust `Batch` 的 Python 重写）与「不搞两套」冲突，删还是绑 Rust 版待拍板；
  `examples/scenes_workflow.py` 端到端等用户真跑一次（会花钱）；`Reply::Ask`（插件向用户提问）是候选；
  `Pie::fork` 的毫秒 key 待加序号根修。

## 文档地图

| 想知道 | 读 |
| --- | --- |
| 模块职责 / 数据流 / 代码约定 / 已知限制 | `docs/internals.md` |
| 构建、cargo 与 target、代理与 rustls、OHOS 交叉编译与 TUI、踩坑 | `docs/build.md` |
| 为什么这么设计（历史与来龙去脉） | `docs/CHANGELOG.md` |
| 扩展（`S` 代理 / 事件订阅 / 动作通道） | `docs/extension.md` |
| shell 插件契约（`*.sh`） | `docs/sh-plugins.md` |
| `repl` 工具（长活 IPython / history / 画布图） | `docs/repl-tool.md` |
| 会话级状态（`meta["state"]` / `SessionState`） | `docs/session-state.md` |
| SDK（`Pie` / `Chat` / `Batch` / `Llm`）：API 面、设计原则、架构决策、Files API 文档支持、SDK 踩坑 | `docs/sdk.md` |
| Python 绑定 | `docs/python-bindings.md` |
