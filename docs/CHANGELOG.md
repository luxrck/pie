# CHANGELOG — 关键决策与变更记录

本文件按时间倒序记录 pie 的关键设计决策与实现变更。决策的「当前状态」摘要保留在仓库根目录 `MEMORY.md`。

## 2026-12-27（TUI 命令不进输入历史）

`↑` / `PgUp` 翻出来的输入历史里混着 `/help` 这类 TUI 命令：提到一条就会弹出补全面板，
而面板开着时 `↑`/`↓` 归面板（`palette_move`）→ 历史就停在那儿（实测：`PgUp`/`PgDn` 靠
`popovers.is_empty()` 那条守卫其实仍能翻，卡住的是 `↑`/`↓`；但面板抹在屏幕中间、又把
方向键抢走，一样该治）—— 而且这些命令根本不进会话，`-r` 回填的（`user_prompts` 只收 user
消息）历史里本来就没有，两边口径不一致。

- 记历史的动作从 `Input::take` 搬到 `App::submit`：`take` 只取走文本（不记），
  `Input::remember` 才记（受 `histsize` 约束、空白不记）。`submit` 在三条「TUI 自己吃掉」的
  分支前判一次 `commands::is_local_command(trimmed)`（已知命令 / 已移除 / 长得像命令），是就不记。
- 没动的：`!cmd` / `!!cmd` 照旧进历史；`↑`/`↓` 被面板抢键那条也照旧（历史里不再有 `/` 命令，
  走路时就不会再碰上）。要说一并筛掉 `!cmd`，吭一声。

验收：`cargo test` 804 lib / 9 main / 17 集成 / 3 doc-test（3 ignored）全绿；`cargo fmt --check` 干净；
clippy 与改动前同数（6 lib / 10 test）。新增用例：`tui_commands_stay_out_of_the_input_history`；
`tui::input` 那边把 `take` / `remember` 拆开验。

## 2026-12-26（Windows 的 bash 工具默认改 PowerShell；候选 shell 可配 `_shells`）

- Windows 默认候选：`pwsh`（7）→ `powershell`（5.1）→ `cmd`（保底）；Unix 仍 `bash` → `sh`。
- 名字 → 起法只有一张表 `Shell::by_name`：`bash`/`sh`/`zsh` → `-c`；`cmd` → `/C`；
  `powershell`/`pwsh` → `-NoProfile -NonInteractive -Command`（`-NonInteractive` 不是装饰：
  `Piped` 的 stdin 是空的，交互式提示会一直卡到超时）。
- `spawn_shell(command, mode, cwd, shells)`：候选表由调用方传（`resolve_shells`）——`Bash::call`
  用注入的 `_shells`，TUI 的 `!cmd` / `!!cmd` 用 `App.shells`（构造时从 `Config::bash_shells()` 算），
  两处共用同一份（`bash` 工具与人的手动命令不听成两套）。
- `Bash` 加私有参数 `_shells: Option<Vec<String>>`（`[tools] defaults.bash._shells = [...]`，
  不进 schema）：按给的顺序、去重；认不出的名字 warn + 跳过；一个都不剩 → 平台默认候选。
- 真机实测（中文代码页 936：`powershell` 5.1.26100 + `pwsh` 7.7.1）：
  - **引号**：Rust `.arg()` 的 MSVC 转义（`-Command "Write-Output \"a b\""`）在 5.1 / 7 都对（得到 `a b`）→ 不用换 `-EncodedCommand`；
  - **退出码**：`exit 3` → 3；`cmd /c exit 3` → **1**（不是 3）；cmdlet 失败 → 1 —— 失败判得出，精确码拿不到
    （没包 `exit $LASTEXITCODE`，要精确码再说）；
  - **输出编码**：两边重定向出来**都是 GBK**（`d6d0cec4`）——pwsh 7 的 UTF-8 默认只管 `$OutputEncoding`，
    不管重定向；`[Console]::OutputEncoding` 跟**控制台输出代码页**走（`chcp 65001` 之后它跟着变 65001，实测）。
    加 `[Console]::OutputEncoding=[Text.Encoding]::UTF8;` 前缀后变 `e4b8ade69687`（UTF-8），原生命令也跟着变。
- **输出编码修正**（`PS_UTF8_PREFIX` + `shell_command`）：PowerShell 系的命令前面拼那一句（**只在控制台
  代码页不是 65001 时**）。探针 `output_is_utf8()`：挂了控制台看 `GetConsoleOutputCP()`，没挂看 `GetOEMCP()`
  （系统级「Beta: Unicode UTF-8」打开时 ACP / OEMCP 一起变 65001）；非 Windows 恒 `true`（Linux 上 pwsh 本来就 UTF-8）。
  这台机器现在是 936（全局 UTF-8 没开）→ 会拼；开了之后自动不拼。

验收：`cargo test` 803 lib / 9（main）/ 17 集成 / 3 doc-test（3 ignored）全绿；
`cargo clippy --all-targets` 与改动前同数（6 lib / 10 test）；`cargo fmt --check` 干净。
新增用例：名字→参数对照表、`_shells` 解析/去重/回退、候选链回退（`ENOENT` 换下一个 + 报错带名字）、
`[tools] defaults.bash._shells` 注入进 bash 且不进 schema、`Config::bash_shells()`、
UTF-8 前缀只在（PowerShell 系 × 控制台非 UTF-8）时拼。

## 2026-12-26（`config.toml` 的 `[tools]` 段：清单 + parallel + 每工具默认参数）

把散在三个地方的「工具怎么配」收到一段：**装哪些工具** / **同批是否并发** / **每工具默认参数**。

**形状**（`#[serde(untagged)]`：数组简写 或 表）：

```toml
tools = ["core", "task"]          # ① 数组简写：只给清单

# ② 表形态：清单 + 开关 + 每工具默认参数
[tools]
spec = ["core", "task"]
parallel = false
defaults = { bash = { _max_lines = 200 } }
```

- 保留键只三个（`spec` / `parallel` / `defaults`），工具名全住在 `defaults` 下 —— 不抢命名空间；
  表形态能被 `merge_tables()` 递归合并（全局配 `defaults.bash` + 项目只改 `defaults.read` → 两者都在）。
- **内存与落盘一律表形态**：数组简写读进来也折成 `spec = [...]`；落盘时 `defaults` 是**行内表**
  （`config/render` 的 `inline` 名单多了 `defaults`，`config_inline_table` 带上递归：两层 `{ bash = { … } }`）。
  `spec` 没配不写（= 默认集）、`defaults` 空不写，`parallel` 总写（缺省值也让人知道有这个键）。
- `spec` 收数组或逗号串（两边都 trim / 拆 comma / 丢空 token）；`None` = 默认集、`Some([])` = **一个都不装**
  （与 `--tools ""` 同一条路）。优先级：**`--tools` > 配置 `spec` > 默认集**（`main.rs::effective_spec`），
  SDK 侧 `Pie` 的默认工具集也走同一份（`pie.rs::configured_tools`，`Pie::tools(..)` 显式给的仍盖它）。
- **拼错保护**：配置是静态的，`--tools` 的语法会把不认识的名字落进 shell 子命令白名单
  （`["core","tsak"]` 静默变「只有受限 bash」）→ `unknown_spec_tokens` + `notice::warn`（CLI 启动时一次）。
- **搬家**（`migrate_legacy_tools`，与 `migrate_legacy_files` 同一层、反序列化之前跑）：
  顶层 `parallel_tools` → `[tools] parallel`；`[tools.<name>]` → `tools.defaults.<name>`；
  数组简写遇到 `parallel_tools` 先摊成表形态。**新键优先**（两边都写就听新的，并 warn）；
  老键生效中也会 warn 一句「请改配置」。
- `Config.parallel_tools` **字段没了** → `Config::parallel_tools()` / `set_parallel_tools()`（唯一来源在 `tools.parallel`）；
  `session.rs` 与 Python 绑定的 getter/setter 跟着换；`Config.tools`：`HashMap<String, toml::Value>` → `ToolsConfig`。
- 落盘/继承（`to_toml()` / `Serialize`）同形：`[tools]` 恒有 `parallel`，`spec` / `defaults` 按需。

验收：`cargo test` 797 lib / 9（main）/ 17 集成 / 3 doc-test（3 ignored）/ 95 pytest 全绿；
`cargo clippy --all-targets` 与改动前同数（6 lib / 10 test）；`cargo fmt --check` 干净。
新增用例：数组/表/逗号串三形态、`[]` vs 不写、层叠合并 + 读文件路径上的搬家、
老键与 `parallel_tools` 的优先、`defaults` 行内表落盘与往返、`spec` 优先级、未知 token。

## 2026-12-13（终端彩色输出：TUI 上色，模型拿到的是剥净的文本）

用户报：`cargo fmt --check` 的彩色 diff 在消息流里是一堆可见的 `[31m` / `[32m`（ratatui 不解析 ANSI，
ESC 宽度 0 被丢掉，剩下的参数字节就成正文）。而且那串字节**模型也在吃** —— `bash` 的输出原样进历史。

两头分开治：

**1. TUI：ANSI → 真颜色**（`pane::styled_lines`）

- 新依赖 `ansi-to-tui 9`（`tui` feature 下）：它依赖 `ratatui-core 0.1`，与 ratatui 0.30 **同一棵树**，
  不多引一份；SGR 的 named / 256 色 / truecolor 全支持。
- **折行不用改**：`wrap_line_into` 本来就是逐字符带样式展开再重新合成 span 的（当初为 markdown 写的）。
  复制也不用改（`row_text` 拼 span 内容，样式不进文本）。
- 行级样式用 **muted 打底**，ANSI 显式设的颜色/修饰在 span 上盖过它 —— 没设色的部分继承原有 munt 正文色。
- `\t` 展开（`pane::expand_tabs` 补到下一个 tab stop）：`unicode-width` 给 `\t` 的宽度是 0，不展开
  表格 / `git diff` 会整段左移。
- ⚠ 只解析**要显示的前 `TOOL_BODY_LINES`（200）行**：流式期间这个函数**每帧**都跑，长输出（几 MB）
  全量解析会卡界面。行数仍按**原文**数（"已省略 N 行"的口径不变）。

**2. 发模型的：剥干净**（新模块 `src/text.rs`）

- `text::sanitize(&str) -> String`：剥 SGR / CSI / OSC / DCS（含超链接的 URI）、`\b` 删前字符、
  其它 C0/C1 删、`\t` 展开、`\r` **行内覆盖**（取最后一段 —— 进度条刷 100 次只该剩最后一条）。
  **不做终端仿真**：`ESC[2A` 之后的内容不会搬回去（那要一个屏幕缓冲，与流式输出不成比例）。
- 接在 `Message::to_api`（**唯一发请求出口**）：tool / user 的 `Text`，以及 `Parts` 里 `type == "text"`
  的块（图 / 文档块一个字节不动）；`context::summarize_turns` 同样过它（否则摘要里也带着颜色码）。
- **历史与事件不做剥除**：TUI 要从同一条文本渲染颜色，Python / wasm 观察者也可能要样式。
  代价是 `session.jsonl` 里存的是原文（ESC 由 serde 转义成 `\u001b`，合法，但可读性变差）。

验收：684 lib（+9：`text::sanitize` 7 条 + `to_api` 剥除 + 工具正文上色/展开 tab）、
694（`--features wasm`）、79 pytest、14 集成全绿；clippy 10 / fmt 干净。

## 2026-12-13（Python 侧接入 `ty` 类型检查：三轮共 58 条归零）

Astral 的 `ty`（Rust 写的，`uvx ty check` 零安装）。第一次跑就抓到三类真问题：

- **存根 9 条**：`Awaitable` 未导入 ×3；`Chat` 的 `max_steps` / `tools` / `parallel_tools` /
  `max_turns` / `on_turn` 声明 `-> Chat` 却缺 `...`（隐式返回 `None`）；`_tool.py` 对
  `Callable` 取 `__name__` ×4 —— 后者是**真 bug**（`functools.partial` 没有该属性，`@tool`
  用在它上面会 `AttributeError` 并把那个工具**静默丢掉**）。
- **`examples/` 6 条真漂移**（用户照抄就炸）：`pie.suspend_progress` 已删（fanout ×2 + doc）、
  `aturn` 不再收 `on_event=` / `cancel=`、`Session.resume` 不存在、`append(aturn(...))` 少 `await`。
- **`tests/` 43 条**：fake server 的“临时挂属性”（收进 `_Server` 类 + `srv` property）、
  回调注解还写 `list[dict]`（应变 `list[pie.Event]`）、`seen: list[tuple[int,int]]` 实际存 3 元组
  （**真 bug**）、故意的非法值改用 `# ty: ignore[invalid-argument-type]`（ty 不认 mypy 的
  `# type: ignore[arg-type]`）。

验收现在含 `uvx ty check .`（包 + `examples/` + `tests/`，全目录）。

⚠ `ty` **没有** `stubtest` 等价物（只有 `check` / `server`）——“`.pyi` 与 Rust 实现的签名
是否一致”仍靠 `tests/test_stub_parity.py`；要更彻底得上 mypy 的
`python -m mypy.stubtest pie`（**未做**，因为它要装整份 mypy）。

验收：688 lib / 698（`--features wasm`）/ 14 集成 / 80 pytest / `ty check .` 全绿。

## 2026-12-13（Python SDK 的 `on`：回调收到 `pie.Event`，能观察 / 能改 / 能否决）

旧形状是 `cb(dict) -> str | None`：dict 是 `event_to_py` 转出来的**副本**，改它不回写宿主 →
Python 面永远不能改写。按「三面语义一致、形状按语言最顺手的来」重做：

```python
def guard(ev: pie.Event) -> str | None:
    if ev.kind != "tool_call":
        return None
    ev.data["arguments"]["command"] = "ls"     # ← dict 本体，改它就生效
    return None                                 # 否决就 return "理由"
sub = session.on("tool_call", guard)
```

- `ev.data` 是 **dict 本体**（`Py<PyDict>`，不是每次新解析的副本）—— 改它就落到内部，
  回调结束后宿主用 `py_to_json` 取回并过 `event::apply_rewrite`（**与 wasm / Rust 同一条白名单**）。
- `ev["type"]` / `ev.get(...)` / `in ev` / `set(ev)` / `len(ev)` / `del ev["x"]` 全套读糖 →
  现有用例（`got.append` / `no_rm(ev)` 里 `ev["arguments"]["command"]` / 存根对拍的 `set(ev)`）
  **零改动**就能跑。
- `ev.set_data(dict | str)`：整体替换（接收 dict —— Python 不跨 component model，不必跟着
  wasm 受字符串的罪）；`turn(on_event=…)` 那条**纯观察**路径上它无效（只 warn）。
- 三语义：**通过** = 返回 `None` 且没改；**修改** = 改 `ev.data`（或 `set_data`）；
  **否决** = 返回 `str`（此时改动**丢弃**，拒绝优先）。
- 改了白名单外的键（比如 `ev["id"]`）→ 不生效 + 一条 warn（不让“改了以为生效”静默发生）。
- `ev` 是**一次性**的：回调返回后槽被 take，之后再改不再生效。实现上不存裸指针
  （Python 把 `ev` 存起来也不会 UB）。

验收：80 pytest（+1：`test_on_can_rewrite_the_tool_call_arguments`）、79 → 80 全绿；
`docs/sdk.md` / `pie/__init__.py` / `.pyi` 同步。

## 2026-12-13（把当前事件的读写从 `host` 拆成独立的 `current-event` interface）

上一版是 `host.event-kind` / `event-data` / `event-set-data` 三个自由函数，靠前缀分组。
问题：`host::event_set_data(...)` 读起来像“能拿到事件对象”，而实际上**只有“当前这一个”**，
且只在 `on-event` 回调内有值。

试过但**不行**的：放进 `interface events` —— 那是 **export**（guest 实现、宿主调），而读/改是
guest **调**宿主 → 方向反了（硬做成 `import events; export events;` 会生成两套同名 trait，可读性更差）。
试过但**不做**的：`resource event`（`host::event::set_data(ev)` 那种）—— 它需要 `ResourceTable`，
而 host impl 挂在 `Ctx` 上（`HasData::Data = &mut Ctx`），要做得先把 46 处 `self.` 迁到 `self.ctx.`；
而 resource 的主要收益（多句柄）我们**没有场景**：现在没有嵌套事件的路径（`host.call-tool` 直接
`registry.dispatch`，不发事件），guest 永远只看到一个事件。

落地：

```wit
interface current-event { kind: func() -> string; data: func() -> string; set-data: func(data: string); }
world tool      { import host; import current-event; … }
world extension { import host; import current-event; export events; }
```

- guest 侧：`current_event::kind()` / `data()` / `set_data(json)`（命名空间与方向都对）。
- 宿主：新增两个 `…::current_event::Host` impl（tool / extension 各一个，各 3 行转发到
  `current_kind` / `current_data` / `rewrite_current`）；**不需要**那 46 处迁移。
- 顺手改掉 `EventSlot` 的错注释：原来写「guest 可以在回调里 call-tool 再触发一轮事件」，
  **这句是错的**（`call_tool` 直接 dispatch、不发事件）。准确说法：栈是防御性的，为将来「嵌套
  调用也发事件」留的余地，现在深度永远是 1。

验收：698 lib（`--features wasm`）、687（默认）、fmt 干净。

## 2026-12-13（扩展能**改写**工具调用了：一套事件面覆盖全部事件，没有 verdict 枚举）

用户的三条约束：扩展主力是 wasm；不想手写一套 JSONL 协议；**不想每个事件都设计一套词表**。
于是选了「**一个可变事件句柄 + JSON**」，而不是 pi 那种「每事件一个 `*EventResult`」
（那套在 pi 里有十多个接口，加事件 = 加库表）。

**WIT（破坏性变更）**：删 `on-tool-call` / `record tool-call` / `record event`，换成

```wit
// host（import）
event-kind: func() -> string;
event-data: func() -> string;              // 线上 JSON（与 Python 绑定同一份）
event-set-data: func(data: string);        // 改写
// events（export）
subscribe: func() -> list<string>;
on-event: func() -> option<string>;        // some(理由) = 否决
```

- **加新事件、给事件加字段都不用再改 WIT** —— 这是选它的唯一理由（这两周 WIT 已被破坏两次）。
- guest 侧写出来是「读 → 改 → 交回 JSON」，**看起来就在那里改**（不是构造变体）：
  `let mut v = event_data()…; v["arguments"]["command"] = "ls"; event_set_data(&v)`。
- 代价（认了）：guest 要解析 JSON（Rust guest 带 `serde_json`）；类型安全降到运行时；
  宿主侧多一张**白名单**。

**内核**：`EventBus` 的监听者从 `Fn(&Event)` 变成 **`Fn(&mut Event)`**（按注册顺序**链式**，
后一个看到前一个改过的值——与 pi「就地 mutate」等价）。新函数 `event::apply_rewrite` 是唯一的
可改面：只放 `tool_call` 的 `name` / `arguments`（换工具、改参数）；`id` / `message.role` /
`turn_done` 一律只读。

**会话层**：`tool_call` 流程变成「先 ask（改写 + 否决）→ **用改后的参数执行** →
`ToolResult.arguments` 给实际执行那份（界面看到的才是真跑的）→ 改写时打一条 `notice::debug`」
（审计：谁把什么改成了什么，`PIE_LOG` 开了才看得到；**没落盘**，要长久留痕得另加 entry）。

**宿主（wasm）**：事件放 `Ctx.state` 的**栈**里（`EventSlot`）——guest 可以在回调里 `call-tool`
再触发一轮事件，单槽会被外层抹掉。`on_event` 把 guest 改后的那份写回调用方的 `&mut Event`。

**Python 面不能改写**（回调拿到的是 dict 副本，改不回宿主）：只能观察 + 否决，doc 已写明。

验收：687 lib（+2：`apply_rewrite` 白名单、`a_subscriber_can_rewrite_the_arguments_that_get_executed`）、
697（`--features wasm`）、79 pytest、14 集成全绿。

## 2026-12-13（wasm 扩展能订阅事件了：`subscribe()` + `on-event`）

`events` facet 之前只能收 `tool_call`（硬编码）—— `cwd_changed` / `model_changed` / `compacted`
这些会话事件插件一个都看不到。现在名单由 guest 自报：

```wit
interface events {
    record event { kind: string, data: string }    // data = 线上 JSON（与绑定同一个 dict）
    subscribe: func() -> list<string>;             // 空 = 只要否决通道
    on-event:  func(ev: event);                    // 只观察，没有返回値
    on-tool-call: func(call: tool-call) -> option<string>;
}
```

**为什么 `data` 是 JSON 而不是 WIT variant**：13 个事件写成 variant 就是在 WIT 里手抄
一遍词表，跟 `event.rs` 必漂；JSON 直接走 `event::to_wire`（Python 绑定 / 宿主协议同一份），
同时免费拿到“加事件不改 WIT”。

**为什么 `on-event` 没有返回值**：可否决的只有 `tool_call`，而它在关键路径上、需要回话 ——
那条继续走 `on-tool-call`。两条通道不打架（报了 `tool_call` 的扩展会额外收到一份观察副本）。

**为什么名单要自报**：两个增量事件（`content_delta` / `reasoning_delta`）一条回答几百上千帧 ——
“什么都发”会把 wasm 调用变成热路径（每次跳 guest + 序列化）。宿主只挂报过的名字，名单先过
`event::wanted_names`（剔掉词表外的 + 告警、去重、保序）。

⚠ **破坏性**：WIT 是静态契约，旧扩展（只实现 `on-tool-call` / `on-key`）现在实例化失败，
得用新 WIT 重编 —— 仓里唯一的 `extension` 世界产物就是测试用的手工 guest，影响面仅此。

验收：674 lib（+1：`wanted_names` 的过滤/去重/保序）、684（`--features wasm`）；
端到端得手工编 guest（`PIE_WASM_EXT=…` 那套，与以前一样不设就跳过）。

## 2026-12-13（接上 `cwd_changed`：`/cd` 与 `set_cwd` 都发）

`SessionEvent::CwdChanged` 之前只有词表项、没有生产点（删 `start` 之后它成了最后一个死名字）。
现在两个入口都发：

- `Session::set_cwd`（`Pie::cwd` / 绑定的 `Session.cwd(path)`）—— **重拼提示词之后**发；
- `Session::adopt_process_cwd`（TUI 的 `/cd`）—— 不重拼提示词，但“换了目录”照样要说出去。

三个细节：

- **发在 cwd 生效之后**：监听者（以及事后读 `effective_cwd()` 的人）看到的是新值，不是半截状态；
- **`to` 是 canonical 之后的目录**：`/cd ..` 与 `/cd /abs` 不会给出两种形状的同一个目录；
- **真变了才发**：同一个目录再来一次不刷事件（事件名就叫 changed）。

绑定侧补了 `Session.cwd(path)`（之前 Python 根本没有换 cwd 的 API，事件在那边永远等不到）。
顺带修掉 `.pyi` 里 `tool_call` / `tool_result` 缺 `id`、`tool_result` 多了不存在的 `images`
—— 这条是 pytest 的存根对拍用例自己报出来的（`test_stub_event_shapes_match_the_real_events`）。

验收：673 lib（+2：`set_cwd` / `adopt_cwd` 各一条）、65 pytest、14 集成全绿。

> `adopt_process_cwd` 拆出了私有的 `adopt_cwd(dir)`：测试只测后者 —— `std::env::set_current_dir`
> 是**进程全局**的，改了会让并行跑的其它用例随机变红（实测百了一回）。

## 2026-12-13（删掉 `start` 事件：一次性边界不该走事件）

`SessionEvent::Start { id, resume }` 从诞生起就**零生产点**（只有定义、`name()` arm 和测试样本，
全仓没有一处 `send(Start)`），订它的人永远收不到。排查后的结论不是「忘了接」，而是**接不了**：

- 它描述的是「会话构造完那一瞬」—— 一次性边界；
- 而任何外部订阅最早发生在 `Session::new` / `load` **返回之后**（`EventBus` 没有 replay，
  `dispatch` 只遍历当时在场的监听者）；
- 所以发送点放 `Session` 里还是 `Pie` 里都一样：push 型事件对这个边界时刻无能为力。唯一赶得上
  的是构造期就订阅的 wasm 插件（`attach_routes`），而它本来就不需要（一会话一实例，初始化就是
  它的构造函数；`ctx.session` 已带 id/path/cwd/model/effort/turn_count/title）。

考虑过的替代：**粘性补发**（`EventBus` 在 `on` 时补一条当前状态）。技术上可行，但要给 `Session`
补一个 `resumed` 字段，并把 `"*"` 的语义从「事件」改成「事件 + 一次快照」—— 为一个零消费者的
事件改总线语义不值。要「这个会话是谁」用查询（`session_id()` / `Snapshot`）。

改动：删变体 + `name()` arm + `NAMES` 里的 `"start"`（14 → 13）+ 三个测试样本改用 `Cleared`；
`.pyi` 的 `StartEvent` 与 `SessionEvent` union、`test_bindings.py` 的对拍表同步。

验收：671 lib（`--features wasm` 681）+ 14 集成全绿，fmt 干净。

## 2026-12-13（会话事件总线：删掉没人用的后台派发 + 修四处漂移）

起因是「`Pie::on` 能听哪些事件、怎么把它做完备」的梅理。梅理后发现 14 个事件名里有两类问题，
这一轮只做**低风险那半**（能力扩充留待下轮）：

**1. 删掉「后台派发」半套**（`EventBus::send(event, non_blocking)` → `send(event)`）。

那套东西（懒起的 `pie-events` 线程 + 无界 `mpsc`）写了但**全仓零生产点、零测试**：

- 它只是把「监听者拖慢回合」换成「队列无界涨」（`enqueue` 自己的注释就写了不吃背压）；
- `close` 发在 `Session::Drop` —— 异步的话它刚排进队列就随总线销毁，**最后一条事件最可能丢**；
- 否决（`tool_call`）必须等回话，异步那条只能把理由丢了。

参照 `../pi`：它的 `Agent.subscribe` 也是「直接调每个监听者」，慢消费者的解法是 `await`（把慢
变成背压，`rpc-mode` 甚至订一个空 listener 专门卡 stdout），**根本没有后台线程这个选项**。
要异步就一个做法：监听者自己往 channel 一丢（TUI / 绑定现在就是这么干的）。

**2. 修四处漂移**（都是「名字/形状与实现对不上」）：

- **wasm 扩展的 `tool_call` 拿得到调用 id 了**：`attach_wasm_extensions` 过去 match 时只取
  `name`/`arguments`，然后给 `on_tool_call` 传死空串（注释还写着「事件里没有调用 id（v1）」——
  其实早有了）。WIT 的 `tool-call{id,…}` 一直有，现在原样递进去（同名工具并行靠它区分）。
- **`docs/internals.md` 的事件形状按 `event.rs` 重写**：旧文写的是
  `ToolResult{name, text, arguments, images}`（**没有 `images`**，且缺 `id`/`status`）与
  `ToolCall{name, arguments}`（缺 `id`）。同时补上「派发一律同步」和「两个死名字」。
- **Python 侧不再手抄事件名清单**：新增 `pie.event_names()`（= `Event::NAMES` 的投影），
  `Session.on` 的 docstring / `__init__.py` / `.pyi` 一处指向它。原来那张 14 个名字的表在
  三处各手抄一份，必定漂——而 `cwd_changed` / `start` **根本没有生产点**，抄的人会以为订得到。
- `docs/extension.md` 的出口那行同步（`send(event)` 单参数）。

**顺带**：上一轮改 `/clear` 文案时漏了 `clear_archives_window_and_reset_wipes_history` 里
「提示要给真实目录」那条断言（它是当时为了纠「写死 `~/.pie/windows/`」加的）。现在提示不再带
路径，所以断言改成：文案只带块数、**不带 `/`**；窗口块是否真落在会话目录的 `windows/` 改由
**文件系统**验。

验收：671 lib 全绿（删 1 条 `non_blocking_send_delivers_off_thread_and_in_order`）、21 集成全绿，
clippy 10（既有那批）/ fmt 干净；`bindings/pie-py` `cargo check` 通过。

## 2026-12-13（`/clear` 的提示砍成一句）

以前是 `已切换新窗口（现有 N 个历史窗口块，原文在 <会话目录>/windows/，可经指针回查）`。
用户要简略，于是只留前半句：`已切换新窗口（现有 N 个历史窗口块）`。路径那半句是当年为了
纠正「写死 `~/.pie/windows/`」加的补丁（见 2026-12-04 那条），现在窗口块跟着会话走这件事
在 `docs/session-state.md` / `docs/internals.md` 里讲，提示里不必重复。

## 2026-12-13（`[tui] live_output`：跑着的工具行要不要默认展开实时输出）

上一条把“跑着也收着”写成了硬编码。它其实是个**偏好**（有人爱看实时输出，有人嫌刷屏），
于是抽成配置：

```toml
[tui]
# 工具跑着的时候，正文（实时输出）默认展开吗？默认 false = 收起，想看就点一下那一行。
live_output = false
```

**为什么叫 `live_output`**：`[tui]` 现有的是 `lean`（形容词）/ `clipboard` / `histsize`（名词）——
布尔用名词短语（仓里已有 `parallel_tools` 这种形）。候选里：
- `stream`：太泛（会往“LLM 流式请求”上想，而那是请求属性不是 UI 偏好）；
- `expand_running`：说的是机制（跑着的行展开），不是用户看到的东西；
- `live_output`：说的就是那个东西（实时输出），且与 `lean` 分工清楚。

**两个开关的分工**（正交）：`lean` 管**结果**（成功后要不要只留一行），`live_output` 管**过程**
（跑的时候要不要看实时输出）。组合：

| `lean` | `live_output` | 行为 |
| --- | --- | --- |
| true | false | 默认：跑着一行，想看就点开；成功后也一行 |
| true | true | 跑时直接看得见；成功（不点开的话）收成一行 |
| false | — | 全展开（这个旋钮无意义） |

点一下仍然**永远有可见效果**（三态 `expanded` 优先于这个默认）。`lean = false` 时它不参与计算。

验收：672 lib 全绿（新增 2 条：`live_output` 默认 false 且写进生成的配置 + 能读回来；
开着时跑着的行直接看得到 `tick-`、点一下仍能收起）。

## 2026-12-13（工具行“跑着也收着”，点开才看实时输出；点开了关不掉一并修）

两件事，都是用户实际碰到的：

1. **默认要安静**（用户：“默认折叠不显示”）。以前的默认是 `manual || !lean || status != Ok`
   —— 也就是说**跑着的行默认展开**（那是流式输出）。现在跑着也收成一行：实时输出是“要看才点开”
   的东西。新的默认（`tool_body_shown`）：`!cmd` / 非简洁模式 / **失败·取消·超时** 才展开，
   成功的与**跑着的**都收一行。
2. **点开了关不掉**。两个原因叠加：
   - 跑着的行本来就展开着，而 `expanded` 是 `bool` ⇒ 点一下是 `false→true`（**看不见的变化**）。
     现在 `Cell::Tool.expanded: Option<bool>`：`None` = 跟默认，`Some` = 用户明确要开/关；
     切换看的是**当前实际可见性**取反，所以每次点击都有可见变化；
   - 点击判据太严（“按下与松开坐标必须完全相等”）：真终端手抖 1 格就被当成拖选。
     现在看**选区还是个单点**（`selection.start == selection.end`），`press` 字段删掉。

`Cell::Thought.expanded` 也统一成 `Option<bool>`（`None` = 收起），切换逻辑只有一份。

验收：670 lib 全绿（跑着时默认**看不到** `tick-`；点一下看到最新输出、且继续流时跟着长；
再点收起后即使还在流也不弹回来；手抖一格也算点击、不弹复制提示）。

## 2026-12-13（TUI 的 `/cd` 只切 cwd：不换项目根、**不重拼提示词**）

以前 `/cd` 会 `Session::set_cwd` → `sync_system(Full)` → 按新 cwd 重算 `prompt_layers`
并整条替换 `messages[0]`。后果有两个：

1. 切到一个目录就**默默换人设 / 项目规则**（`SYSTEM.md` / `AGENTS.md` / `MEMORY.md`）；
2. `/cd` **不**重找项目根（`project_root_at` 只在启动 / `Pie::open` 跑），而 `prompt_layers` 在
   cwd 落到 ws 之外时返回 `[ws, cwd]` —— 于是**旧项目的规则仍然被拼进来**，新旧两套同时生效。
   更容易误读的是 `/cd` 回执里那句“项目根：…”印的正是这个没变的旧值。

现在：`/cd` = `set_current_dir` + `Session::adopt_process_cwd()`（**只**改 `config.cwd`）。
- 提示词**一字不动**（`messages[0]` 不重拼）；要新的一套就重开一个 `pie`；
- 唯一跟着变的是 system prompt 末尾的 `runtime` 那一节（每回合按 cwd 现拼 —— 它本来就说的是
  “现在在哪”）；
- 回执**只一行**：`已切换工作目录：<新路径>`（用户明确要求：“只要前面那个就够了”）。初版写了
  “提示词不变（仍是项目根 … 那套：…）；要新的一套请重开 `pie`” —— 两个问题：（a）每次切目录
  都弹一整句长文案，就没人读了；（b）`Notice` **不渲染 markdown**，`**不变**` 会把星号原样
  露出来。现在只在新目录带 `.pie/` 时补一句“重启 `pie` 才用”（那是真会误会的例外）。
  `/help` 里那句错的“数据目录跟着走”一并改成“只换 cwd：数据目录、提示词都不变”。

SDK 的 `Pie::cwd(dir)` **不变**（仍然重拼提示词）：它文档上就是“工具目录 + 提示词最深一层”，
而 SDK 那边 workspace 本来就启动定死、没有 `/cd` 这条路径。

验收：668 lib 全绿（`cd_switches_working_dir_and_announces_it` 扩了三条断言：`messages[0]`
一字未动、`config.cwd` 换过去、回执里说清提示词不变）。

## 2026-12-13（状态栏的目录只显示 basename；顺手修“用进程 cwd 而不是会话 cwd”）

状态栏那格由 `/Users/luxrck/Projects/pie`（实测 27 列）变成 `pie`：模型名 + 思考档 + 状态段
已经占掉大半宽度，而这一行宽度是固定的（挤的时候 `trim_to` 从尾部截，先被砍的是
`ui.status` 那些段，最后才轮到目录）。要看全路径：`/cd`（空参）或 `/status`——后者新多一行
`工作目录：<全路径>`。

**顺手把 cwd 的“唯一来源”收掉一处**（注意：**不是**修了一个可见 bug）：那格以前直接读
`std::env::current_dir()`，而工具解析相对路径用的是 `SessionView.cwd` = `Session::effective_cwd()`
（`config.cwd` > 进程 cwd）。今天两者**恒等**（`main.rs` 启动时就把 `config.cwd = 进程 cwd`，
`/cd` 也是先 `chdir` 再 `set_cwd`），TUI 也**不进 SDK**（`pub(crate) mod tui`，SDK 根本没有状态栏
—— 别把一个跑不起的场景当理由）。所以这只是把“谁决定 cwd”收成一处：将来 `/cd` 若改成不碰
进程 cwd（会话级 cwd），状态栏会自动跟上。

⚠ 本条目初版曾写成“修了 SDK 下状态栏与工具目录不一致”——那是**错的**（那个场景不存在）。
保留这段是因为“没验证就下结论”比写错的代码更值得记下来。

验收：668 lib 全绿（新增 2 条：状态栏只显示目录名且取的是 `config.cwd`；`cwd_short` 的根目录/尾斜杠边界）。

## 2026-12-13（思考行可点开看正文；流式期仍然不画）

“实时看思考”不做（明确不要），但**结算后的那一行现在能点开看正文**。

- `Cell::Thought(Duration)` → `Thought { ms, text, expanded }`；正文来自
  **`Message.reasoning_content`** —— 它在会话文件里本来就有，而且本来就必须原样回传给
  DeepSeek（不回 400），所以不需要新存一份、也不需要改 entry 格式；
- 实时路径：结算（`settle_thought`）只建**没有正文**的那行；正文随 `TurnEvent::Message`
  一次到齐后挂上去（`Cell::attach_thought_text`）—— 流式期不攒、不画（用户不要）；
- 回放路径：`Cell::from_messages` 直接把 `reasoning_content` 带进 cell（空白的当没有），
  `-r` 回来后点开也能看；
- 渲染：折叠时仍然是 `• Thought for 2.3s` 一行；展开时正文按普通文本（faint、缩进两格、
  截到 `TOOL_BODY_LINES` 行），不跑 markdown（它是次要信息）；
- 点击复用上一步的机制（`toggle_expand` 扩到 `Thought` 有正文时）。

验收：666 lib 全绿（新增 2 条：回放带正文 / 空白不算可展开；实时路径挂上正文后点开看得到）；
clippy 10 / rustdoc 0 / fmt 干净。

## 2026-12-13（`bash` 也能实时输出：流式 key 从工具名换成 **call id**）

以前只有 `exec` 有实时输出：`bash` 的 `collect()` 是 `read_to_end`，命令输出跑完才一次性出现。

- `collect()` 改成**边读边推**（`Streamer`）：stdout/stderr 各一个，≥100ms 或 ≥8 KiB 发一次，
  总量封顶 256 KiB（界面只留尾部 8 KiB，再发没人看得见），收尾 flush 不许丢最后一小段；
- key 从**工具名**换成 **call id**（`Ctx.call_id` ← `tool_calls[].id`，`Session` 分发时填）：
  同一批里两个 `bash` 并行时，名字根本分不开 —— 以前两条输出会挤进同一行。
- 顺带把“结果配回哪一行”也改成按 id（`Cell::finish_tool`）：同一个坑，同名并行时结果会写到
  另一条身上。`id` 为空或对不上（`!cmd` / 老会话 / `ToolInvoker`）才退回按名字配。
- `TurnEvent::ToolCall` / `ToolResult` 各多一个 `id` 字段（事件线上形状变了；wasm 扩展的
  `on_tool_call` 因此能拿到真的 id，以前一直传空串）。
- `!cmd` 不推流：它的输出已经直接写到终端上，再推一份到消息流是重复；bin 工具也不推（它的
  正文由自己的协议给，不是裸流）。

验收：664 lib 全绿（新增 3 条：`Streamer` 的三道闸、`collect` 真跑一个 `sh` 边读边推且最终正文
不丢、TUI 里两个同名 `bash` 的流式输出/结果各归各行）。

## 2026-12-13（展开正文的上限从 24 行抬到 200 行）

`TOOL_BODY_LINES` 24 → **200**（`pane.rs`）。24 行看不下一次 `ls -l`，而截了又没有第二个出路。
为什么不干脆不设上限：工具返回本身已有预算（`bash` 默认 1000 行 / 128 KiB，超出落盘并留指针），
再往上放开只会让最长那条 cell 吃掉整屏、把后面的对话顶得看不见。200 盖住绝大多数真实输出；
真超了就在末尾显示 `…（已省略 N 行）`，而落盘的全文靠正文里那行指针去 `read`。

顺带修了一条测试的假设（原来靠“100 行装得下 60 行屏”才能同时断言头和尾，现在改成
“贴底看尾巴 + 滚到顶看摘要行”）。验收：661 lib 全绿。

## 2026-12-13（TUI：点一下工具行展开/收起它的正文；裸点不再复制 1 个字符）

摘要行（`✓ bash(...)`）现在**可点开**：点一下展开它的正文，再点收起。

- 状态是**逐条**的：`Cell::Tool.expanded`（与全局 `lean` 正交：`lean` 只管“默认收不收”）；
  它**不进会话文件** —— `-r` 回放后回到收起（正文还在，再点一下就开）；
- 进 `cell_key` 指纹（否则增量重排会跳过它、点了没反应），只重排这一条；
- 点击 vs 拖选：以前 `Down` 就建 `(r,c)-(r,c)` 选区，`Up` 时被当成“选中 1 个字符”
  **复制走并弹 toast** —— 裸点一下消息流就会偷走一个字。现在松开时与按下位置一比：
  没动 = 点击（切换展开，**不复制**），动了 = 原来的拖选复制；
- 视线不跳：展开改行数，而 `top` 从文档顶部算 —— 贴底时继续贴底，否则把被点那行
  钉在屏幕同一行（`Transcript::toggle_at` 记下锚点再反推 `scroll`）。

命中靠 `Pane::cell_index_at(绝对显示行)`（与 `total()` / `slice_text` 同一套累加口径），
`Transcript::toggle_at` 负责“点哪条 + 怎么钉住视线”。

**还没做的**（分步推进里的后两步）：思考行（`• Thought for …`）的正文根本**没留**
（`on_reasoning_delta` 只用来起计时器，落盘的只有 `thought_ms`），要展开得先决定留不留
（倾向只留内存）；`bash` 还没接流式（`collect()` 是 `read_to_end`，只有 `exec` 在发
`ui::stream`），而 `ui::stream` 的 key 是**工具名** —— 同名并行会抢同一行，接之前该先换成 call id。

验收：661 lib 全绿（新增 3 条：点开/收起、展开上方行不推走视线、贴底时继续贴底）。

## 2026-12-13（`task status` → `task info`：跟 TUI 的命名对齐）

工具里的动作叫 `status`，而 TUI 那边 `/status` 是**这个会话**的用量（`/info` 才是看 agent 的）。
同一个词两个意思，模型和人都会顺手按旧的那个想 → 把动作改名为 **`info`**（`id` 参数不变），
文档/提示/报错里“用 `task status` 看卡在哪”这类指路一并改了。

**不留 alias**：`status` 现在会得到一个 `unknown variant \`status\`，expected one of \`spawn\`, \`list\`,
\`info\`, …` 的参数错误 —— 那句报错本身就是改正指引（比默默接受两个名字干净）。
TUI 的 `/status`（会话用量）不受影响。

验收：658 lib 全绿（schema 里的 action 枚举、七个动作的必填校验、已结束 task 的 `info` 回执都跟着改）。

## 2026-12-13（`/info` `/send` `/tab` 的候选按 running 优先；`/cancel` 只列 running）

四条 agent 命令（`/info` `/cancel` `/exit` `/send`，加上 `/tab`）的参数候选原来是**按目录顺序**列的：
十几个 agent 里那两三个在跑的会淹在已结束的中间。现在在 `AgentRef` 上有一个 `rank()`
（running = 0 / idle = 1 / 已结束 = 2），补全按它稳定排序；`main` 仍在最前（它是当前会话，
不是一个 task）。

同时按“这条命令对它能做什么”筛：

- **`/cancel` 只列 running**。`idle`（被 cancel 过、正在等消息）还活着，但**没有回合可打断**；
  已结束的连进程都没了 —— 列出来只会换来一句“它已经结束”。（行为不变：`/cancel` 本来就是
  发 SIGINT，`signal()` 对已结束的直接报错。）
- **`/exit` 留 `idle`**：一个在等消息的 agent 照样得收摊，只滤掉已结束的。
- **`/info` `/send` 不筛**：看一个已结束 task 的结果、把一个结束的重启起来（TUI 的 `/send`
  会重启它）都是正常用法。

验收：658 lib 全绿（新增 1 条：三种状态的候选顺序 + 三条命令各筛什么）。

## 2026-12-13（删 `board` + `redb`；`tools/hub/task` → `tools/task`；面板的 `status` 列改成 `最近`）

### 1. `board` 删了（连 `redb` 一起）

动手前跑了一遍账：全仓会话日志里 `board` 工具调用**共 3 次**（全是人工让它记“worktree 分派表”），
而它跟 `/task` 面板之间那条设计好的热线（`status.<id>`）**从没被写过**—— 而且 `task list` 工具
还硬编码传空表，即使写了也只有人看的面板能看到。代价是 `board.rs` + `db.rs` 近 400 行 +
一个 `redb` 依赖（全仓只它用）。真实用法的替代品是文件（`read` 得回来）。

判据照旧：**没有消费者的原语是负债**（`announce` 是第一次，`board` 是第二次）。

### 2. `tools/hub/task` → `tools/task`，`hub` 组名没了

只剩一个工具，就不需要“一组”了：`--tools "core,task"` 点名装上。两个旧名字在 `parse_spec`
里单独处理（都属于“已删”）：

- `hub` → 打 warn，**按 `task` 处理**；
- `board` → 打 warn，**忽略**。

为什么不能不管：这两个名字会掉进“剩下的都是 shell 子命令白名单”那一档，于是
`--tools "core,hub"` 会静默退化成“只允许命令 `hub` 的受限 bash”—— 比报错难查得多。

顺带修了一个真 bug：`with_extra_tool` 的兜底以前是 `_ => 装 board`，所以 `--tools "taks"`（拼错）
不只不报错，还会**额外给你一个工具**。现在名字对不上就不装（`spec` 那边已把已删名字挑出来警告）。

### 3. 面板那一列：`status`（黑板）→ `最近`（轨迹）

原来“到哪一步了”靠子 agent 自己 `board put status.<id>`，现在是**被动观测**：

- `task status id=…`：读整份 `<子会话>/session.jsonl`（累计调用数 / 最后一次工具调用 + 参数 /
  它说的最后一句）—— 这个本来就是这样，不变；
- `/task` 面板在跑的行多一列 `最近` = 最后调的工具 + 距最后一次活动多久（`bash·3s`），
  只读**最后 64 KiB**（这一列每秒 × 每个在跑的 task 都要算，长轨迹整份读会被拖住）。

所以“卡没卡住”也能看出来：`time` 在涨而 `最近` 的时间不动 = 卡住了。`task list`（模型那条路）
也带这一列（它以前那一列永远是空的）。

验收：`657 lib + 21 集成 + doctest` 全绿（删掉 board/db 的 9 条用例，新增 1 条“在跑的行有 `最近`
列、全结束的表不加”）；clippy / rustdoc / fmt 与改动前持平；`cargo tree` 里不再有 `redb`。

## 2026-12-13（`/task` 不再经过模型：直接列账本，面板每秒自己刷新）

`/task` 以前会把账本先算成 `rows_json`，再起一个独立子进程（`--tools ""`）让模型“排版”成
markdown，配上 10s TTL 的 stale-while-revalidate、`R` 强刷、45s 超时兜底。整条链摘掉，
面板直接排那五列（`id / state / time / src / status / what`）。

**删掉的东西**：`render::rows_json` / `render::view_prompt` / `render::render_view`、
`App` 的 `TaskViewState` / `TASK_VIEW_TTL` / `TASK_VIEW_TIMEOUT` / `start_task_render` /
`apply_task_view` / `UiEvent::TaskView`、`popover::Body`（只剩一种变体，直接换成
`Vec<(String, u8)>`）与 `InfoState.md`（那份 markdown 缓存只服务于模型视图）。

**配置面**：`[tui.task] render_prompt` 与 `TuiTaskConfig` / `DEFAULT_RENDER_PROMPT` 一并删了
（没有消费者了）。老配置里留着这一节不会报错（`Config` 没有 `deny_unknown_fields`），只是
**静默失效**——这正是那个键该被删而不是该保留的原因：留着个没人读的旋钮比删掉更误导。

**行为变化（唯一一处，也是向上的）**：面板开着时**每秒重算一次**（挂在 `refresh_task_hint`
那一拍上，它每秒本来就在扫同一棵会话树）。以前内容是一次模型调用的快照，得 TTL 过期或按 `R`；
现在是真监控，而且重算**不碰 `info.scroll`**（滚到哪就停在哪），`R` 键随之下线（回到正常输入）。
`/task all`（历史列表）不变：`is_tasks = false`，不跟着每秒变。

**为什么不接模型**：它只能干“排版”这一件事，而事实（谁在跑 / 多久 / 到哪一步）本来就只能
由 pie 先算——判活要拿 `.running` 的租约锁，`flock(1)` 在 macOS 上根本不存在，让 guest 自己算
就是错（实测会把在跑的判成没在跑）。换来的只是一张“好看一点的表”，代价是一次模型调用 + 一层
缓存 + 一层超时兜底。

验收：`cargo test --lib` 665 绿（删 4 条模型视图的用例，新增 2 条：面板自己刷出新起的 task、
刷新不打回滚动位置），clippy / rustdoc / fmt 与改动前持平。

## 2026-12-12（按文件边界并行推进的整仓清理：锁样板 / 模块拆分 / 会话树 / 存根对拍）

这一轮是按“文件不相交”把活切成 6 块、各开一个 git worktree（独立 target 目录）并行做的，
最后统一验收合并。**每一步都是行为零变化**，靠 `cargo test --lib` 与整仓编译兜底。

### 1. 锁毒化样板：145 处 → 1 处

`x.lock().unwrap_or_else(|e| e.into_inner())` 全仓散落 145 次，逐处手写的唯一效果是让人以为
“毒化在这儿被处理了”——其实只是忽略了。收进 `sync::{LockExt, ReadExt, WriteExt}`：
`x.lock_ok()` / `x.read_ok()` / `x.write_ok()`。

唯一的例外是 `src/main.rs`（bin crate，看不到 `pub(crate) mod sync`），那里加了注释说明。

### 2. `config.rs` 三拆：config / storage / prompt

4166 行里混了配置读写、数据根/scope、system prompt 分层、文件种类、时间格式化。
按“改配置的人不需要读 system prompt”切开，生产代码 2515 → 1552 行。
`config.rs` 顶部把两边符号**重新导出**，所以 `crate::config::X` 的既有路径一个都没变。

### 3. `tools/core` 三拆：contract / registry / spec

`tools/core/mod.rs` **3666 → 34 行**（只剩模块声明 + re-export）：
工具契约 → `contract.rs`、注册表 → `registry.rs`、`--tools` 解析 → `tools/spec.rs`。
顺带把 148 行的 `tools_from_spec` 拆成**纯解析** `parse_spec` + **应用** `apply_spec`，解析器可单独测。

### 4. `tui/app.rs` 的三个巨函数

`on_turn_event`（158/21）、`command`（171/14）、`render`（166/30）→ 顶层只剩瘦分派，
每支一个 ≤60 行的私有方法（`cmd_view`/`cmd_agent`/`cmd_model`/`cmd_session`/`cmd_task`/
`panel_view`/`render_body`/`render_status`…）。测试 193 条零改动。

### 5. 会话树：三份实现 → `src/tree.rs`

`tui::agents`（列树 + 名字解析）、`tools::hub::task::scan`（判活 + 渲染）、`pie::tree_root`（剥前缀）
一直在各自回答同一组问题。事实层收进 `tree.rs`（`Node` / `root` / `join` / `logical_id` / `shortest` /
`alive` / `children` / `walk` / `whole` / `resolve`），呈现留在各前端；`agents` 320→186 行、
`scan` 425→328 行、`tree_root` 13→4 行。

**统一时选了更保守的口径**：根会话 `is_root || 租约`（TUI 主会话从不发 `.running`，只用租约
会把它判成“已结束”），其余节点**只**看租约（不看 pid、不看 mtime）。
`logical_id`/`shortest` 也从 `task::{spawn,render}` 搬进来，`tree` 不再反向依赖 `tools`。

### 6. 绑定：`pie.pyi` ↔ `#[pymethods]` 方法级双向对拍

原来只比**名字**（`test_stub_covers_every_exported_name`），所以“加了 getter 忘了写存根”要到
运行时才炸（历史上加 `Suspend` 没同步，`import pie` 直接报错）。新增 `tests/test_stub_parity.py`：
静态扫 `#[pymethods]`（含 `#[new]`/`getter`/`setter`/`pyo3(name=)`/`pyo3(get)` 字段）与 `ast` 解析的
存根双向对拍，差异打印成人能看懂的清单；不 import `pie`，扩展没构建也跑得了。

### 7. `history` 缓存 / `settle_output` 拆分 / `tui::notice` → `tui::trace`

- **`Session::history`**：每次调用都展开压缩指针（**读盘**）+ 克隆全卷消息。新增
  `pub fn history_arc(&self) -> Arc<[Message]>`（命中缓存只克隆一个 `Arc`）；失效靠
  `HistoryKey`（日志条数 / 压缩事件数 / fork 前缀 / 视图条数 / 视图修订）**现取**，
  不在十几个写入点各插一行——以后新加写入路径也漏不了。
- **`settle_output`** 172 行 → 编排 15 行（7 个小函数，每个 ≤55）。（文档预算本来就不在它里，
  由 `enforce_document_budget` 负责。）
- **`tui::notice` → `tui::trace`**：`crate::notice` 是**发**（一行文本 → tracing），后者是**收**
  （tracing → 消息流）——方向相反的两个东西同名，读代码的人会懵。

### 8. `tests/`：从 0 到 14 个端到端用例

仓里原来一个 Rust 集成测试都没有，而最容易回归的恰好是这几条路。新增三个 crate，
**全部不联网、不调模型、自带沙箱清理**（共 0.1s 跑完）：`cli_help` / `cli_session_resume` /
`cli_ledger_maintenance`（`-r` 真的**采纳**手工会话、`-s` 真的写 runtime/usage、`--version` 真的不落盘）。

### 9. inline 测试搬出生产文件 —— **试过，又撤回了**

`src/` 57k 行里 21k 行（37%）是 inline 测试，最重的几个文件读起来是“前半截生产、后半截测试”。
先按 `x/mod.rs` + `x/tests.rs` 拆了 7 个文件（`tui/app`、`session`、`pie`、`config`、`storage`、`prompt`、
`tools/core/contract`，纯搬移，测试代码一行没改，每个文件都 `diff` 自证过）。

**但随即撤回了**：这 7 个目录每个只有两个文件，除了「把测试从生产文件里挪开」没有任何结构收益，
反而让 `src/` 多出一批只装两个文件的目录。回到单文件 + 文件末尾的 `#[cfg(test)] mod tests` ——
真想只看生产部分时，`#[cfg(test)]` 那道边界一眼就能看到，不值得为它付出 7 个目录。

### 10. 会话 cwd 成为**唯一**口径

会话级 cwd（`config.cwd` > 进程 cwd）落地后一直两套口径并存，
`unwrap_or_default()`（空 PathBuf / 空串）与 `"."` 还是两种兜底话。逐处按
“这里的 cwd 属于会话还是属于进程”判了一遍：

- **改成会话 cwd**：`Session::save` 的 `cwd_change`、`rebuild_journal` 的压实重建、
  `Header::new(.., cwd)`（账本记的“家”就是它，`-r`/`Attach::Latest`/`cli::latest_session`
  都按它匹配）、TUI 的 `@` 补全索引根（必须和 `read`/`edit` 解析相对路径的基准一致）；
- **保留进程 cwd**：`resync_after_cd`（`/cd` 刚 chdir 过）、数据根 / `PIE_HOME`、`bash` 起子进程、
  `main.rs` 的 `--cwd` 兜底、测试里 `set_current_dir` 的用例；
- **兜底统一成 `"."`**（不是空 PathBuf）：空路径在多数接口里等于“没给”（`chdir("")` 直接 ENOENT），
  `"."` 至少还是“当前目录”；`effective_cwd` / `set_cwd` / `save` 三处现在一致。

### 11. 公开面收窄：26 个 `pub mod` → 13 个

`lib.rs` 原来 26 个 `pub mod`（另有 2 个已经是 `pub(crate)`），但根上只 `pub use` 了少数类型 —— 于是 `pie::config::hash_id`、
`pie::llm::*`、`pie::entry::*` “名义公开”，实际只是内部工具。

判据是「CLI 与绑定真的按 `pie::<模块>::` 在用」：保留 `config`/`llm`/`session`/`tools`(+`hub`)/
`event`/`cli`/`context`/`entry`/`ledger`/`notice`/`cancel`/`extensions`/`ui`，其余转 `pub(crate)`
（`action`/`arch`/`attach`/`exec`/`header`/`inbox`/`judge`/`pie`/`prompt`/`state`/`storage`/`sync`/
`tree`/`tui`/`wasm`）。`tui` 对外只剩一个 `pie::run_tui`。

关键是**改模块声明就够了**：`pub(crate) mod x` 里的 `pub fn` 本来就出不去，不必逐个改
`pub` → `pub(crate)`（那是巨大且零收益的机械改动）。

### 12. `task wait` 可以一次点多个目标

原来只有 `id: Option<String>`：单个，或“不给 = 等任意一条”。现在加 `ids: [..]` 与 `all: bool`，
**`wait` 只认 `ids`**（`id` 仍是 status / send / cancel / exit 的参数）：

| 给的参数 | 等什么 | 超时 |
| --- | --- | --- |
| `ids` 空 | 手上任意一条到下一步（不变） | 带进度 |
| 一条 | 就等它（不变） | 带进度 |
| 多条 | 这**几个里**先到的那一条（已到位的立即返回） | 逐条带进度；一个都不存在就报错 |
| 多条 + `all: true` | 全到齐 | **不是失败**：返回“已完成 N/M + 还没到”，可接着等剩下的 |

两个设计取舍：

- **`wait` 不认 `id`**：给了就报错并点名用 `ids`。静默回退成“等任意一条”比报错坑得多 ——
  调用方会以为在等它，其实在等别人。（同理也设想过“`id` 与 `ids` 合并去重”，但那让一个字段的含义
  随动作变，反而更难解释。）`ids` 内部**去重**（`all` 靠“完成条数 == 目标数”判收尾，重复会让它永远等不齐）；
- `all` 超时**不失败**：一条卡死的 subagent 不该把整批结果吞掉 —— 已完成的那几条的答复/usage
  照样交回，调用方只需对“还没到”的那个再来一次 `wait`。

实现上 `wait` 拆成四支（`wait_any` / `wait_one` / `wait_any_of` / `wait_all`），前两个就是原来的代码，
只是把“单个”从入口里提成了函数；多目标那两支复用现有的 `marks()` 快照（内存句柄 ∪ 磁盘恢复 + mtime 缓存），
**没有新增任何轮询路径**。

### 13. `cancel` / `send` / `exit` 也改成 `ids`

`wait` 落地后，`id` 就只剩 `status` 一个动作在用 —— 那不如让能点目标的都统一成 `ids`：

| 动作 | 多条时 |
| --- | --- |
| `cancel` | 逐个打断（SIGINT，进程不退） |
| `send` | 同一句话**每个都递一份** |
| `exit` | 逐个收摊（SIGKILL） |

聚合口径：每条一行回执（**单目标时正文与老版本逐字相同**）；全成功 = `Success`，任一失败 = `Failed`。
**部分失败不吞** —— 这几条动作是并列的（同一句话递给三个会话），一条失败不该让其它几条的结果消失；
也不报 `Cancelled`（那表示“这次调用被取消了”，与“某条目标没做到”是两件事）。

单条逻辑抽成 `send_one` / `cancel_one` / `exit_one`，多目标由共用的 `each_of` 聚合；
`TryFrom` 里一套 `dedupe` + `targets`（至少一个）。去重对 `wait all` 是**必需**的
（它靠“完成条数 == 目标数”判收尾），对 `cancel`/`exit` 是“别对同一条发两遍信号”。

### 14. `/tab <task>` 里工具调用显示成两行（已修）

`tabs::Tab::read_new` 是**逐条**读 `session.jsonl` 的（一条 `Entry::Message` 一次调用），
而 `Cell::from_messages` 每次进来都新建 `pending`（`tool_call_id → 工具行下标`）——于是工具结果
永远配不上它的调用行，界面上每条工具调用都是：

```
• bash(mkdir -p … && cd …)     ← 调用行，状态停在 Running
✓ bash()                       ← 结果行，另起一个 cell，摘要空
```

修法：配对状态交给调用方保管 —— `Cell::append_messages(cells, pending, messages)`，
`tabs::Follow` 里带一个跨轮保持的 `pending`；`MAX_CELLS` 从头 `remove(0)` 时把里面的绝对下标
整体左移（越界丢弃）。这是该方案唯一的坑，测试 `append_messages_pairs_results_across_separate_calls`
按 `tabs` 的真实形状（一条一次调用）钉住了。

### 15. `Esc` 在 tab 里改回单步：**退出就是退出，不先停活**

用户报“有工具在跑时 `Esc` 先停、再点才能回 main，感觉有点问题”。按代码数出来的实际次数比“两下”更糟：

| tab 里那个 agent 的状态 | 旧行为按几下 | 第一下干了什么 |
| --- | --- | --- |
| 在跑工具（`/task` 起的独立进程） | **3 下**（手快 2 下） | SIGINT 打掉它这一轮 |
| `idle` 在等消息（`/cancel` 过） | 2 下 | 给一个闲着的进程发 SIGINT（什么也没停） |
| 已经结束 | 1 下 | — |
| 进程内子 agent（`exec` / `fork`，`inline:true`） | 1 下 | —（`signal` 拒绝对它发信号） |

**为什么变 3 下**（真 bug）：`cancel_in_tab` 发完 SIGINT 会 `tab.mark_stopped()`；而孩子被取消时
要写收尾（工具结果 `⏹ 用户手动终止` + 一条 assistant `用户手动终止`，`session.rs:1636` →
`record`），tab 200ms 轮询读到这些新条目就把 `stopped` 清掉（`tabs.rs` 的 `if fresh { stopped = false }`）
——**判据撞在了自己制造的输出上**，于是下一发 `Esc` 又被当成“停”。另外 `tree::idle()` 现成就在，
`cancel_in_tab` 却没看它（闲着的孩子也算“有活”），`inline` 孩子根本收不到信号（同一个键在不同 tab
里意思不一样）。

**改法：tab 是只读窗口，退出是导航**。`close_active_tab` 的注释自己写着“收掉不丢任何东西”，那就没
道理把“杀掉孩子这一轮”（**不可逆**）当成退出的必经第一步。现在：

- `Esc` 在 tab 里**只有一个意思：退出**（对话视图里的 `Esc` 照旧是“停本回合”，两处不重叠）；
- 停那个 agent 走 `/cancel`（空参 = 当前 tab 的那个）/ `task cancel ids=[…]`；
- `Follow.stopped` / `mark_stopped` / `read_new` 末尾那段“新产出就重新武装”**整套删掉**。

回归：`esc_in_agent_tab_closes_without_touching_the_child`（真起一个 `sleep` 当孩子、`.running`
加锁 = 它活着：一发 `Esc` 就该收掉视图，且**孩子不能被碰**）；`closing_a_tab_stashes_the_outbox_until_reopened`
的“第一发只停活”断言改成“一发就退、队列留在 `outbox`”。删了 `a_running_child_takes_fresh_esc_after_new_output`。

### 16. `/clear` 从第二次起**没记进账本**：折叠只活在内存里，一重开就退化回全量（已修）

用户报“重启之后立刻 400，`/clear` 出问题了？”。查下来 `/clear` 的折叠、归档、摘要都对，坏的是
**记账那一步**：会话级压缩必须落一条 `compaction{kind:session, range}` 才能被 `project()` 重放，
而 `range` 的算法是「取视图 `[1, len-1]` 两端的 entry id」，换过一次窗口之后视图第 1 条就是窗口
摘要（`ids[1] == None`）→ 端点恒为 `None` → 整条记账被 `Compaction::validate` 丢掉。

后果：**换格式后的第一次 `/clear` 生效，之后每一次都只改内存**。本会话（12-09 起）的账本就是：

```
12-10 08:36:01  400 (918K)  → 08:36:12 /clear  ← 唯一一条落账的折叠
12-12 09:50:45  400         → 09:50:52 /clear  ← 只改了内存
12-12 13:28:04  400         ← 重开后立刻（投影回来 1.28M）
12-12 13:30:24  400         → 13:30:41 /clear  ← 只改了内存
12-12 13:41:47  400         ← 重启拿新的 Esc 行为之后立刻
                             → 13:43:06 /clear  ← 只改了内存
```

四个窗口块一个比一个大（2060 → 2371 → 3183 → 3331 条），每块头一条都是同一份旧摘要
—— 就是每次重开都把「上一次真正落账的位置」之后的原文全捞回来的痕迹。

**什么时候变的**：11-23 的 `cc7e01b`（entry 流 format 3）。在那之前 `save()` 是整份重写
`messages.jsonl` 的（旁边还留着注释“`/clear` 是唯一让两者同时大改的操作”），折叠天然持久。

改了三处：

1. `context::Tracked::span_real`：端点取区间里**第一条 / 最后一条真消息**（跳过头尾的摘要条），
   `/clear` 改走它。
2. `Session::load`：`replay_custom()` 挪到「按 `windows` 重建窗口摘要」**之前** —— 那份列表就是从
   `compaction_event` 条目补出来的，晚于它重建就是空跑（v3 会话的摘要从此只剩 `project()` 投影那一份）。
   顺手去重：重建非空时把投影那条（`assistant` + `synthetic` + `[历史窗口:` 前缀）丢掉，
   否则开了 `[compaction.session]` 的会话里同一块会出现两份摘要，且会被下一次 `/clear` 当普通消息归档进新块。
3. `replay_custom` 末尾对齐 `custom_written["compaction_events"]` 游标：不设的话每次重开后的
   第一次 `save` 把整条压缩流水重写一遍（同一块在账本里出现过 6 次）。

回归：`a_second_clear_window_survives_a_reload`（两次 `/clear` → 账本两条 `compaction` →
`load` 后只剩 system + 两块摘要；再 `save` 一次流水不重写）。修前该测试在第一条断言就红（只 1 条）。

⚠ **存量会话要手动救一次**：账本里缺的折叠补不回来，得「重开（原文会回来，第一次请求会 400）
→ 不发消息，直接 `/clear`」——这一下会把那段全量真正记进账本，之后再重开就只有摘要了。

## 2026-12-11（`session.rs` 收口：字段分组 / 删只写字段 / 拆巨型函数 / 热路径少做无用功）

`session.rs` 7125 行、31 个字段、`impl Session` 里 192 个函数。这一轮只动「重复 / 只写 / 明显浪费」：

**字段：31 → 25**
- 删 **`parent`**（**只写不读**：四处赋值，零处读取；真相一直是 `journal.header.parent`）。
  顺带修了一个真 bug：`-w`/`-s` 打开子会话时的「已接管」提示**从来没生效过** —— 它只清了内存里那份
  副本，header 还留着 `parent`，`-r` 照样跳过。现在清 header + `mark_dirty()`，下次 `save` 重写时生效。
- 删 **`available_models`**（从 `model_infos` 派生）→ 新增 `pub fn model_ids()`。
- 删 **`doc_files`**（是 `files` 的子集）→ `FileEntry.kind: FileKind::{Image, Doc}`，文档预算按它算。
- 四个字段组合并（生命周期完全一致）：`system`+`system_logged` → `SystemState{prompt, logged}`；
  `compaction_events`+`windows`+`watermark_stale` → `CompactionState`；
  `durable`+`autosave`+`dirty`+`saved` → `Persist`；`files`+`files_synced` → `Attachments`。

**方法**
- 删 `canceller()`（与 `cancel_handle()` 逐字相同）与 `push_assistant()`（仓内零引用）；
- `apply_system()` + `note_system()` → **`commit_system()`**（它们总是成对：只写一处会一半生效）；
- `refresh_system_prompt()` / `refresh_runtime_state()` → **`sync_system(SystemSync::Full | Runtime)`**；
- `resolve_model_info()` 不再自己 `fetch_models()`，复用 `models()`（一条拉取路径）；
- `push_message_inner(msg, false)` 那个布尔参数 → **`push_injected(msg)`**（+ `push_view` 收尾）。

**拆函数**：`run_turn`/`aturn_inner` **290 → 41 行**（“问一次模型 + 三类可自愈重试 + 记账 + 落历史”
抽成 `model_step`，124 行）；`load` **258 → 190 行**（`load_legacy_meta` / `materialize_fork` 各 ~35 行）。

**热路径**
- `pull_inbox_file`（**每步开头**跑）：以前把整个 `inbox.jsonl` 读进内存再按 `pos` 切片，
  现在 `seek(pos)` 只读尾巴；
- `refresh_runtime_state`（每回合）：以前**渲染整份 prompt 两次**只为比较，现在只比 runtime 那一节。

验证：`cargo test --lib` 636 passed、`--features wasm` 646 passed；`cargo fmt --check` 干净；
绑定 `maturin develop --release` + `pytest` 77 passed；`pie` 已重装。

## 2026-12-11（扩展动作名 `inject_context` → `inject`：不做向后兼容）

上一笔只改了 Rust/Python 的方法名，把扩展那条 **wire 动作名**留着当“契约”。
用户明确：**从不做向后兼容**。于是一起改：

- `src/action.rs::QUEUED` 白名单与 `session.rs` 的 match 臂：`"inject_context"` → **`"inject"`**
  （guest 的 `S.inject(...)` 现在与方法名同名，不再有“两边不同名”的注释）；
- 缺 `text` 参数的告警文案、`docs/extension.md`（`S.inject_context` → `S.inject`）、
  `docs/wasm-extension.md` 的冻结说明一起改；
- **已有 `.wasm` 扩展若还发 `inject_context` 会收到“不认识的动作”错误** —— 这是故意的。

同时把这条偏好写进 `MEMORY.md`（用户偏好）：改名/改形状/改 wire 契约就直接改，不留 alias、
不加 `#[deprecated]` 转发。

验证：`cargo test --lib` 636 passed（含 `drain_actions` 那条把动作名换成 `inject` 的用例）、
`--features wasm` 646 passed；`cargo fmt --check` 干净。

## 2026-12-11（三个会混的名字：`entry::Log` → `Journal`、`Session.log_append` → `record`、`inject_context` → `inject`）

仓库里 “log” 被四样东西用过：`crate::log`（告警出口，已改名 `notice`）、`tracing`、
`src/ledger.rs`（另一个 append-only 数据集）、以及 `entry::Log`（会话流水）。最后一个看名字
完全猜不出是“会话的真相层”，改掉：

- `entry::Log` → **`entry::Journal`**（`session.jsonl` 的内存形态：header + 按序 entries）；
- `Session.log: Log` → **`Session.journal: Journal`**；`Session::log_append` → **`Session::record`**
  （“往会话流水里记一条”）；`rebuild_log` → `rebuild_journal`；
- `Session::inject_context` / `Pie::inject_context` / `p.inject_context` → **`Session::inject` /
  `Pie::inject` / `p.inject`**。
  ⚠ **扩展那条 wire 动作名保持 `inject_context`**（guest 的 `S.inject_context(..)` 提交的字符串，
  改了会让已有扩展静默失效）；`src/session.rs` 的 match 臂上写了注释说明两边为什么不同名。

验证：`cargo test --lib` 636 passed、`--features wasm` 646 passed；`cargo fmt --check` 干净；
绑定 `pytest` 77 passed（`p.inject(..)` 那个用例改名跟着改）。`Session.log` 是 `pub` 字段 ——
仓外没人用（绑定 0 处），但这是一次破坏性改名。

## 2026-12-11（`ui.rs` 的 `Ask*` 三件套收成「公共部分 + `AskKind`」）

`Ask { owner, prompt, detail, options, secret }` 一个结构盖三种形态（select / confirm / input），
判别靠 `options.is_empty()` + `secret` —— 于是 `Ask { options: vec![..], secret: true }` 这种
“既像 select 又带掩码”的组合画得出来（渲染那边静默忽略 `secret`）。

```rust
pub struct Ask { from, prompt, detail, kind }          // 公共部分留平
pub enum AskKind { Select { options: Vec<Choice> }, Confirm, Input { secret } }
impl Ask { select(..) / confirm(..) / input(..) / detail(..) / is_input() / is_secret() / choices() }
```

- `owner` → `from`（“谁在问”，与 `Msg` 里其它 `key` 的说法不冲突）；
- `AskOption` → **`Choice`**（不再把 “Ask” 说两遍）；`AskAnswer` → **`Answer`**；
- `Confirm` 不再由调用方拼两个 `Choice`，前端用 `choices()` 现造（值仍是 `"true"`/`"false"`）；
- `choices()` / `is_input()` / `is_secret()` 让 TUI 的渲染与键处理都只问这一处，不再各自 `options.is_empty()`；
- 绑定 `ui::ask` 不变，WIT 那边的 `AskOption` 也不动（那是 guest 契约）。

验证：`cargo test --lib` 636 passed、`--features wasm` 646 passed；`cargo fmt --check` 干净。

## 2026-12-11（`ui::UiMsg` → `ui::Msg`）

模块已经叫 `ui` 了，类型再叫 `UiMsg` 只是把 “UI” 说两遍。改名 `Msg`：

- `ui::Msg::{Tab, Status, Ask, Notice}`、`ui::install(|msg: Msg| …)`、`ui::send(msg)`；
- 为什么不用别的：`Event` 已经是回合事件（`crate::event::Event`），
  `Action` 已经是扩展的「改实例」通道（`crate::action`）—— 再借一个同义词只会让 grep 变糊。
- 调用点全跟着改：`tui/app.rs`（`UiEvent::Ui(msg)` 那层不变）、`wasm.rs`、`main.rs`（CLI sink）。

## 2026-12-11（`ui.rs` 再收一步：四个 `Tab*` 合成 `UiMsg::Tab { key, op }`）

`TabOpen/TabPush/TabFocus/TabClose` 四个变体里 **`key` 每次都重复**，而且它们彼此互斥地描述
“对某个 tab 做一件事”。收成：

```rust
UiMsg::Tab { key: String, op: TabOp }
enum TabOp { Open { label }, Push { lines }, Focus, Close }
```

- `key` 只出现一次（它本来就总在）；
- `UiMsg` 顶层从 7 个变体降到 4 个，每个是一个子域（`Tab` / `Status` / `Ask` / `Notice`）——
  与 `Notice` 同一个形状，TUI 的外层 `match` 以后不必跟着 tab 操作的增减改；
- 顺手修了 `Push` 兜底 label 的老 bug：它按 `:` 切（那是 status key 的分隔符），
  tab key 是 `owner/id` → 兜底 label 一直拿到整串；现在 `rsplit(['/', ':'])`。

验证：`cargo test --lib` 636 passed、`--features wasm` 646 passed；`cargo fmt --check` 干净。

## 2026-12-11（`ui.rs` 接口整理：一个出口、无非法状态、无魔法数字）

拆完两个出口之后 `ui.rs` 的 API 有四处“能靠类型消掉的不一致”，一次收拾：

- **两个 sink 合成一个**：`install(sink: impl Fn(UiMsg))` + `UiMsg::Notice(Notice)`。
  `install_notice` / `NoticeGuard` / `notice_slot` 全删；TUI 少一个适配器（装一次、按形状分派），
  CLI 的 sink 只挑 `UiMsg::Notice`。sink 不再返回 `bool`（那个返回值没人看），
  `send()` 改成报「装了没有」。
- **`Notice` 从平铺结构改成 enum**：`Progress { key, text: Option<String>, retry }` /
  `Stream { key, chunk }`。于是 `NoticeKind` 没了、`ProgressDone` 那个「`text` 恒空」的空洞没了、
  `retry` 也挂在它真正有意义的那个变体上。
- **`UiMsg::Status { text: Option<String> }`**：`None` = 摘掉那一段（不再用空串当哨兵），
  `ui::status()` 那层糖删掉。
- **`TabLine.style: u8` → `TabStyle`**（`Plain/Dim/Accent/Warn/Error`，`TryFrom<u8>`：
  5 以上**报错**而不是静默当 plain）；TUI 的 `Cell::Plain.style` 跟着换成这个 enum，`pane.rs` 里
  那串 `1 => …` 魔法数字变成 match 变体。
- 顺手：`ui::key()` 拆成 `tab_key()`（`owner/id`，因为 `/tab` 按路径段解析）与
  `status_key()`（`owner:id`）；`ask()` 的错误从三个字符串常量变成
  `AskError { NoUi, Cancelled, FrontendGone }` + `Display`，`AskAnswer::Cancelled` 不再带一个
  谁都不看的理由。

验证：`cargo test --lib` **636 passed**、`--features wasm` **646 passed**；`cargo fmt --check` 干净；
绑定 `pytest` 77 passed（`ui` 的改动不进 Python 面）；真机：CLI 对端拒连仍逐条打 `[retry] …`，
SDK 两条路 stderr 都是 0 字节。

## 2026-12-11（库不再往你的终端上画东西：`ui.rs` 的自动渲染搬进 CLI）

上一笔删了 `Chat` 的进度行，但 `ui.rs` 里还留着**自动渲染**：没有 sink 时它自己往 stderr 写
（tty 上 `\r\x1b[K` 就地刷新一行、重定向一行一条）。于是 “用 SDK 写个脚本” 会看到库在**你的终端上**
画 `[retry] 流式请求失败…` / `exec` 的进度 —— 笨拙且不灵活（颜色、样式、要不要画，全由库决定）。

- `ui::emit_notice` 现在**只递给装了 sink 的前端**，没装就**丢掉**；`write_stderr` /
  `open_line` / `frame_is_new` / `styled` / `stderr_is_tty` 整段从库里删掉（`src/ui.rs` 473 行）；
- 那套渲染**搬到 bin**（`main.rs::init_progress_sink` + `render_progress`）：CLI 是前端，它自己
  决定画在 stderr 上；TUI 照旧装自己的 sink 画进 alternate screen；
- **`pie.suspend_progress()` / `pie.Suspend` 删掉**：它就是为“关掉库自己画的那行”而生的，
  现在 Python 侧什么都不画 —— 要进度条用 `rich` 自己画。Rust 侧的 `ui::suspend_progress` /
  `Suspend` 一并删（没有消费者了）。

验证：`cargo test --lib` **634 passed**；`cargo fmt --check`、`--features wasm` 干净；
`pytest` **77 passed**（`test_sdk_never_draws_on_the_callers_terminal`：`Chat` 的 stderr 必须是空的、
`pie.Suspend` / `pie.suspend_progress` 已不存在）；真机：SDK 两条路（非 tty / 伪 tty）stderr 都是 **0 字节**，
CLI 对端拒连 → 仍然逐条打 `[retry] …`（bin 的 sink 在画），`pie "…"` 一次性模式行为不变。

## 2026-12-11（`Chat` 一行 UI 都不写：删掉 `run_one` 的进度行 / spinner / 工具状态区）

上一笔只删了“没前端时的收尾行”，但 `run_one` 里还留着整套**逐帧进度**：`StepState`（spinner 帧 +
`Thought for 3.4s` + `• bash(ls)`）、每 150ms 的 `Ticker`、为它挂的两条 `tool_call`/`tool_result`
订阅，以及 `ui::can_draw()` / `ui::has_ui()` / `ui::progress` 的推帧与定格。**`Chat` 是执行体**，
没有立场决定屏幕上画什么 —— 全删。

- `run_one` 现在就是「`inner.turn(..)` + 计时 + `tracing::debug!("回合完成")`」，参数里也去掉了
  `key` / `label`（`Chat::run` 不再生成 `chat-N` 这个进度 key，`preview(&messages_label(..))` 一起删）；
- 连根拔掉：`StepState` / `Ticker` / `SPINNER` / `THOUGHT_TICK` / `STATUS_PREVIEW` /
  `PROGRESS_PREVIEW` / `preview()` / `messages_label()`，以及 `ui::can_draw` / `ui::has_ui`
  （消费者只有 `Chat` 一个，一并删）。
- `src/pie.rs` 里再无 `crate::ui::`（只剩 `fork`/`build_child` 的真告警 `notice::warn`）。

⚠ **TUI 会少一块**：以前回合跑着时消息流上方有 `⠋ 把种子扩充成场景…: • read(seeds.jsonl)` 那块
就地刷新的进度。现在没有 —— TUI 想要就自己从 `TurnEvent`（它本来就在收）里推一块，那是前端的事。

验证：`cargo test --lib` **638 passed**（`can_draw_is_the_single_criterion` 随函数删）；
`cargo fmt --check`、`--features wasm` 干净；绑定 `pytest` 78 passed（`test_chat_writes_nothing_to_stderr`
仍然绿）；真机：SDK 非 tty → stderr **0 字节**，伪 tty → **也是 0 字节**（连就地刷新的那行都没了）。

## 2026-12-11（`Chat` 不再往 stderr 写收尾行：执行体不是 UI）

`Chat`（`run_one` + `Chat::run`）以前会在**没有前端**时往 stderr 打两行：每回合的
`✓ 说句话 · 0.0s · 1 step(s)`，以及链失败时的 `[chat] ✗ …`。它跟“库不碰 UI”冲突：
轮次 / 耗时 / 步数已经在 `ChatOutcome` 里（`texts` / `steps`），TUI 自己也有那块进度，
SDK 更不需要——那一行存在的唯一历史原因是 CLI 一次性模式曾经走过 `Chat`，早就不是了。

- 删掉 `notice::line`（它就为这两行而生）以及两个调用点；没前端（重定向 / SDK）时
  `run_one` **一拍都不写**，有前端（TUI sink / tty）照旧推 `ui::progress` 的帧与收尾定格式。
- **连带**：Python 的 `pie.suspend_progress()` 在 SDK 里只剩“静音重试行这类 `ui::progress` 帧”
  这一个作用（原来主要是为了那行收尾）；对应的两个 pytest 改成新契约
  （`Chat` 的 stderr 必须是空的 / `Suspend` 可嵌套 + `close` 幂等）。

验证：`cargo test --lib` **639 passed**（`line_is_silent_while_the_caller_draws` 随 `line` 一起删）；
`pytest` **78 passed**；真机：SDK 非 tty → stderr **0 字节**，伪 tty → `\r\x1b[K⠋ …` 逐帧 + `✓ …` 定格。

## 2026-12-11（拆两个出口：一行文本归 `tracing`，进度/流式归 `ui`）

`crate::log` 那个模块里混了两类东西：**一行文本的通知/诊断**（85 处 `warn` + 11 处 `debug`）
和**会就地刷新/会撤销/是增量的叙事**（进度块、流式输出、重试）。前者是日志的形状，后者不是。

- **一行文本 → `tracing`**（新模块 `crate::notice`）：`notice::warn`（`target = pie::notice`，info）/
  `notice::debug`（`pie::debug`，默认关）。**库只发事件、不装 subscriber**，去哪由应用定：
  - CLI：`main::init_tracing` **现在默认也装**（以前只在 `PIE_LOG` 时装），默认只放
    `pie::notice` 且**只输出正文**（与以前 `eprintln!` 逐字一样）；给了 `PIE_LOG` 就带 target/级别，
    且**通知那句仍然保留**（`notice::env_filter_spec` 拼好——`EnvFilter` 里全局级别会把目标级指令吃掉，
    实测 `pie::notice=info,info` 一条都不出，所以有全局级别时不拼）；
  - TUI：`tui::notice` 装一个**只接 `pie::notice`** 的 layer，写出来的一行直接变成
    `UiEvent::Notice`（消息流里一条）——TUI 不往 stderr 写一个字；频道关了（TUI 退出）就退回 stderr；
  - Python 绑定：模块初始化时装同款，所以 `[retry] …` / `✓ …` 照样出现在 fd 2（pytest 就是抠它）。
- **叙事 → `crate::ui`**（**仍然是单文件 `src/ui.rs`**，按小节分）：`ui::progress` / `ui::retry` /
  `ui::stream` + `Notice` / `NoticeKind` / `Retry` / `install_notice`；挂起与判据是
  `ui::suspend_progress` / `ui::can_draw`。结构化消息那半（`install` / `UiMsg` / `ask`）不动。
- **`crate::log` 整个删掉**（名字还给 `tracing`）；`PIE_DEBUG` 也删——诊断走
  `PIE_LOG=pie::debug=debug`（以前 TUI 下这些行是彻底丢失的）。
- 测试：抓 `tracing` 的用例统一走 `crate::test_trace`（全局 subscriber 一个进程只能装一次，
  谁先跑谁赢过 —— `chat_emits_tracing_events` 与 `notice` 的用例撞过）。

验证：`cargo test --lib` **640 passed**；`cargo fmt --check`、`--features wasm`、
`--no-default-features`（含只开 `tui`）都干净；`pytest` 78 passed；真机三条路：
SDK 非 tty → 一行 `✓ 说句话 · 0.0s · 1 step(s)`；SDK 伪 tty（`script`）→ `\r\x1b[K⠋ …` 逐帧 + 收尾定格；
`PIE_LOG=pie::spawn=debug` 时通知**仍然出**（带 target/级别），CLI 一次性模式行为不变。

## 2026-12-11（删 `log::Live` + `indicatif`：核心库不再碰终端）

紧接上一笔：`Batch` 的 `ProgressBar` 删了之后，`log::Live` 就是最后一个 `indicatif` 消费者。
而它干的事（“就地刷一行”）**`log::emit` 里早就手写好了**（`\r\x1b[K` + `open_line` 按 key 判 +
告警先擦行）—— 两套实现。于是：

- `run_one`（`Chat` 的一回合）不再建 `Live`：逐帧内容直接 `log::progress(key, Some(text))`，
  要不要刷只看 **`log::can_draw()`**（TUI 装了 sink，或 stderr 是 tty；重定向就一拍不刷，
  只留收尾行 `✓ … · 11 step(s)`）；
- spinner 自己转：`StepState.ticked` + `Ticker` 每 150ms 推一帧（以前是 indicatif 的
  `enable_steady_tick(120ms)`），帧字符 `⠋⠙⠹…`；
- **`indicatif` 依赖 + `progress` feature 一起删**（绑定那侧 `features = ["progress"]` 也跟着删）；
- `open_line()` 顺带记正文做**帧去重**（同一 key 同一字不重写；被告警擦掉后必须重画）；
- TUI 行为不变：收尾那行仍然**留在进度块里**（`has_ui()` 决定发不发 `None`），
  tty 上才靠 `ProgressDone` 换行 —— 不然 `✓ …` 在 TUI 里一行都看不到。

验证：`cargo test --lib` **637 passed**（新增 `can_draw_is_the_single_criterion` / `frame_is_new`
两个纯函数用例，替掉直接量 `Live.inner.quiet` 那个）；`pytest` 78 passed；真机验了三条路：
重定向 stderr → 只有一行 `✓ 说句话 · 0.0s · 1 step(s)`；伪 tty（`script`）→
`\r\x1b[K⠋ …` 逐帧 + 收尾定格；`pie "…"`（CLI 一次性）不变（它本来就不走 `run_one`）。

## 2026-12-11（删 `Batch` / `spawn` / 去重器：扇出归调用方）

用户拍板：**“批的话是你用了批的语义（例如 tokio）再做呗，那和 Pie 也没啥关系了。”**
落地就是删 —— 库只留**句柄**（`fork` 给身份、`chat`/`llm` 给动作、`on` 给观察），
并发窗口 / 限流 / 续跑 / 进度条全部回调用方。

- **删**：`Batch<T>`（23 个方法 + `impl Stream`）/ `Sample` / `Meta` / `Stats` / `Collected` /
  `FromBatch` / `Source`+`Json`+`iter` / `Policy` / `ErrorPolicy` / `Failure` / `Tally` /
  `Progress`+`ProgressState`+`ProgressBar` / `Pie::batch` / `Pie::spawn` / `SPAWN_CONCURRENCY`；
  以及 `src/dedup.rs` 整个（`Exact`/`Simhash`/`Minhash` + `Key`/`Tokenizer`，唯一消费者是 `Batch::dedup`）。
  `src/pie.rs` ≈ 2200 行（含测试）→ 剩 4900 行。
- **绑定跟着瘦**：`pybatch.rs`(1041) / `progress.rs`(150) / `_batch.py`(48) / `Sample` 壳全部删，
  `pie.Batch` / `Sample` / `Stats` / `ProgressBar` / `ProgressState` / `ExactDeduper` / `SimhashDeduper` /
  `MinhashDeduper` / `p.batch` / `p.spawn` 都没了；绑定代码 5000 → ~2900 行。
- **判据写进文档**：`docs/sdk.md` §1.3 换成“扇出 = 调用方自己写”（tokio 那段 20 行），§5 记进“删掉的”。
- **例子重写**：`examples/scenes_workflow.py` 与 `bindings/pie-py/examples/fanout.py`（原 `batch.py`）
  都改成 `fork(name=<id>)` + `asyncio.gather` + `Semaphore` + 自己画的 `\r` 进度，
  扇出期间 `with pie.suspend_progress():` 把子会话的收尾行静音（以前这是 `Batch` 内部干的）。

⚠ **代价要说清**：`resume` / `write_jsonl`(逐行 flush) / `@stage` 目录防撞 / 失败口径 这几样
 从“库保证”变成“每个脚本自己保证”—— 但每一件在调用方都是 10~15 行，而且不再有两份实现漂移。

验证：`cargo test --lib` **636 passed**（删了 38 个 batch 用例，3 个改写成 `fork`/`ephemeral` 版：
  `children_live_under_the_parent_session` / `cancel_propagates_to_children` /
  `brief_snapshot_is_written_and_reported` / `ephemeral_pies_do_not_share_the_session_slot`）；
  `pytest` **78 passed**（`test_batch.py` / `test_flow.py` 删，新增 `test_fanout_is_the_callers_job`）；
  `fanout.py` 真跑一遍（打标 5 条 / 两个带 `read,bash` 的子 agent / 续跑 2+2）全绿。

## 2026-12-11（`pie.suspend_progress()`：把"这段时间别写进度"交给调用方）

现场（`odata build --bar`）：odata 用 rich 画一条活条，pie 却往同一个 stderr 写**逐回合收尾行**
（`✓ … · 18 step(s)`）和重试行 → 两套渲染抢一行，屏幕上留一串"残条"。想关掉 pie 那边，
Python 侧**没有任何开关**（`Pie.progress` 不存在），而 `Batch` 内部用的正是
`log::suspend_progress()` —— 只是没导出来。

- `pie.suspend_progress() -> Suspend`：进程级、**计数**（可嵌套）、`with` / `close()` / 回收即恢复；
  期间 `progress` 与逐回合收尾行（`log::line`）都不写，**`Warn` 照旧穿透**；
- 不绑到 `Pie` 上：进度出口是**进程级**的（`log::emit`，`Notice` 里没有会话标识），
  `p.progress(False)` 会被误读成 per-Pie，且多 Pie 并发时"谁说了算"不清楚；
- 用法：`with pie.suspend_progress(): …`（odata 的 Ticker 在画活条期间持着它）。

验证：`cargo build` + 绑定重建；`pytest tests` **101 passed**（新增 2 个：with 期间一条都不写 /
嵌套与 `close()` 幂等）；手工验：不挂起时 stderr 有 `✓ 第一句 · 1 step(s)`，with 里的那句没有，
退出后 `✓ 第三句` 恢复。


## 2026-12-11（会话级 cwd：`Pie::open(dir)` / `attach(dir)` 才是"在哪干活"）

以前 `Pie` 只能指定 **workspace**，`cwd` 永远是进程 cwd —— 于是 SDK 里"每条 case 一个目录"做不到：
`bash` 的子进程继承进程 cwd、`read`/`writ`/`edit` 的相对路径按进程 cwd 解析、`exec` 的内核也在进程 cwd。
副作用还有 `Attach::Latest`（`-r`）在 SDK 里接不上历史：它靠 `under(会话 header.cwd, ws)` 匹配，
而 `at(ws)` 建的会话 header 记的是**进程** cwd。

改成 CLL 那套语义：

    Pie::open(dir, attach)        // dir = 工具的工作目录；ws 从 dir 推导
    Pie::attach(dir, attach)      // 同上，但用现成配置（`-w` 的显式 ws 不覆盖）

- `Config.cwd: Option<PathBuf>`（运行时、不落盘）：工具目录；`None` = 进程 cwd；
- `Session::effective_cwd()` 一处算，`SessionView.cwd` 从它来 —— 工具全读 `ctx.session.cwd`；
- `bash`：`spawn_shell(.., Some(&ctx.session.cwd))`；`read`/`writ`/`edit`：`resolve_path(ctx, path)`
  把相对路径拼上去；`exec`：内核子进程 `current_dir`；
- `open/attach(dir)`：`cwd = dir`（工具目录 + 提示词最深一层，合并了原来的 `prompt_cwd`）；
  `workspace` **没被显式给过**才从 dir 推导
  （`project_root_at` + markers，找不到 = dir），并 `resync_scope`；会话 header 的 cwd 于是就是 dir，
  **`open(dir, Attach::Latest)` 在 SDK 里也能接上历史了**；
- `/cd` 同步写 `config.cwd`（它本来就是真 `chdir`，但工具读的是 `config.cwd`）；
- **顺手合并 `prompt_cwd`**：它只喂 `prompt_layers`，与 `cwd` 的值永远相同 —— 两个字段让
  “工具在 A、提示词按 B”这种半生效状态写得出却看不出来。现在只留 `cwd`，`prompt_layers` 读它
  （`cwd = None` 时行为与合并前 `prompt_cwd = None` 的 SDK 完全一致）。

**`workspace_explicit` 已删**（连“升成 enum `{Derived, Pinned}`”那个待办一起）：那个 bool 存在的
唯一理由是“`/cd` 要不要重推 ws”，而正确的答案是不重推 —— `workspace` 是**会话的家**
（`session.path` / 数据根 / `Attach::Latest` 的范围），attach 那一刻定了，物理上搬不走；改它只会让
「会话在 ws1、行为按 ws2」这种分裂写得出。于是：

- `Session::set_cwd(dir)`：只换 `cwd` + 重拼提示词；`resync_after_cd`（`/cd`）就是“真 chdir 之后调它”；
- `Pie::cwd(dir)`（SDK）：同一个动作，回合边界，**不搬家**；跨项目用 `Pie::open(repo2)` 另开一条；
- 提示词层仍是 `[workspace, cwd]` 两段（“我在 ws 这个项目里，此刻站在 cwd”）。

现在结构上就没有“改 ws”这条路了，`-w` 的语义（家钉在 /other、工具在 `$PWD`）**因为删掉了显式
标记而变成默认**。

迁移：目录里**没有** `.git` 时 `ws == dir`，行为完全不变；在 repo 子目录里建会话会落 `<repo>/.pie/`
（与 CLI 一致）。

验证：`cargo test --lib` 670 passed（新增两个：工具读会话 cwd、`attach` 设 cwd 并推导 ws）；
真机 SDK 跑 `Pie.at("<repo>/sub")` → 会话落 `<repo>/.pie/sessions/`，模型 `bash pwd` 回 `<repo>/sub`。


## 2026-12-11（`base_url` 少 `/v1` 不再是一句天书：非流式响应不是 JSON 时带证据）

现场：`OPENAI_BASE_URL=http://host:8082`（少了 `/v1`）→ new-api 把 `POST /chat/completions` 当**网页请求**，
回 `200 + text/html`（它自己的首页 1707B）→ 报 `协议错误: 响应不是合法 JSON：expected value at line 1 column 1`，
猜不到是地址拼错了。

- `send_json()` 把 `status` / `content-type` / body 前 120 字节带进错误：
  `响应不是合法 JSON（http 200，text/html，1707B）：…；body 开头：<!doctype html>…`；
- 看起来是网页（`text/html` 或 body 以 `<` 开头）就补一句：**“`base_url` 可能少了 `/v1`”**；
  空 body 单独一句（“端点没回内容 / 被代理吃掉了”），不瞎猜 `/v1`；
- **不**自动给 `base_url` 补 `/v1`：同一个 `url()` 还拼 `GET /user/balance`（DeepSeek 在**根路径**，
  带 `/v1` 会 404）—— 想自动补得先把“按端点的 base”与“根 base”分开，代价大于收益。

验证：`cargo test --lib` 668 passed（含新增 3 个：HTML → 提示 `/v1`、空 body → 不提示、
普通坏 JSON → 不瞎猜）；`cargo fmt --check` 干净。

## 2026-12-10（`examples/workflow_exec.py`：在 `exec` 里跑的最小 workflow）

一段普通 Python，专演示 `exec` 和 SDK 怎么对接（不是框架）：

- `exec` 内核注入 `p`（= `<会话>/children/exec` 那条 `pie.Pie`）与 `progress()`；
- 脚本 `await main({...})`：`p.fork(mode="none", name=f"wf-<戥>-<i>")` 扇出 →
  `await child.chat(prompt)` → `asyncio.gather` 收成 JSON；`progress(..)` 就地报进度；
- `dry=True`（默认）= 只 fork 不调模型，零 token 确认接线；`concurrency=` 限并发；
- 独立跑也能用（`python examples/workflow_exec.py --ws runs/wf --dry`，自己 `pie.Pie().open(..)`）。

两个坑写进脚本里了：① `%run` **也**把 `__name__` 设成 `"__main__"` —— 入口判了 `get_ipython()`，
否则 `%run examples/workflow_exec.py` 会把 workflow **直接真跑一遍**（花 token）；
② `%run` 把脚本放进**独立命名空间**，注入的 `p` / `progress` 在 `shell.user_ns` 里，
脚本的 `globals()` 看不到 → `_lookup()` 两处都找。

验证：真 TUI 的 exec 里 `%run` + `main({"dry": True})` → 两个子会话落在
`children/exec/children/wf-*`；`main({"targets": ["Cargo.toml"], "dry": False})` 真跑 → 子 agent
回“Cargo.toml 是 Rust 项目的配置文件…”。

## 2026-12-10（`Cell::Plain` 不再带尾部空行：exec / 扩展 tab 的双倍行距）

`CellBlock::end_cell()` 以前对**每条** cell 无条件补一行空行（消息流里用来隔开两条消息）。
而 exec 的每一行输出、扩展 `ui.tab-line` 推的每一行都是 `Cell::Plain` —— 于是「一行内容 + 一行
空白」，读起来像双倍行距。

- `end_cell(cell)` 改成按种类判断：`Cell::Plain` 是**一段文本**，不是“一条消息”，不补尾部空行；
- 要隔开就自己在内容里留空行：`Tab::read_new` 遇到新的 `custom{exec}`、且前面已有内容时先 push
  一条空 `Plain` → **条目之间**恰好一行，条目内紧凑；
- 扩展推的 tab（`ui.tab-line`）同一个修（多行文本现在是正常行距）。

验证：`exec_cells_have_no_double_spacing`（两条 exec：3 行 + 1 空行 + 2 行）**665 全绿**。

## 2026-12-09（`/tab exec` 里能看到每格代码与输出）

以前 `/tab exec` 是**空的**：exec 跑的代码不写会话文件，而 `/tab` 只读 `session.jsonl` 且只认
`Entry::Message`（只有 `p.chat(..)` 那种 LLM 回合才会产生）。现在：

- **driver 每跑完一格写一条** `custom{custom_type:"exec", data:{code, stdout, status, error, ms}}`
  —— 与 `custom{runtime}` 同一档：**不进 `messages`**，不会被发给模型；
- **`Tab::read_new` 认它** → `» ` 打头的**代码前 200 行**（多了收一行 `...`）+ **输出尾巴 50 行**
  （截断时先说 `...（前 N 行省略）`）；失败那格再补一行 `✗ <traceback 最后一行>`。
  driver 侧对应把落账上限放到 20 KB（够 200 行代码 / 50 行输出），`Tab::MAX_CELLS` 从 200 提到 600
  —— 一条 exec 自己就能占 250 行，设小了会把**同一条**的头尾拆开；
- 顺带清掉 `app.rs` 里过期的 `TailTab` 注释（那个类型上一轮已经并进 `Tab` 了）。

⚠ 和 `custom{runtime}` 一样：会话若被**整份压实重写**（压缩 / `/clear`），这些条目会丢 ——
exec 的账本本来就是“最近跑过什么”的流水，不是历史。

验证：单测 `exec_cells_show_up_in_the_tab`；真 TUI + 假端点跑两格（`print(20+1)` / `1/0`）后
`session.jsonl` 里有两条 `custom{exec}`，`/tab exec` 里能看到 `print(20+1)`、`21`、
`ZeroDivisionError`。**663 全绿**。

## 2026-12-09（`pie setup` 不再预设 Python 环境：只找解释器）

`envs/base`（`pie setup` 用 uv 建、装 IPython/httpx2/matplotlib）整个去掉 —— 环境交给用户自己装：

- `ensure_base_env()` / `base_env()` / `base_env_python()` 删除，`SetupReport.python_env` 删除；
- `pie setup` 只建目录（`sessions/` / `files/` / `extensions/`）+ 配置 + 全局记忆，**一个 venv 都不建**；
- 解释器解析只剩两档：`[tools.exec] _python` → `[python] interpreter` → `python3`（消费者默认）；
- 缺 IPython / 缺 `pie` 绑定时，`exec` 把**真实报错**回给模型（`ModuleNotFoundError: No module named 'IPython'`
  之类），而不是留一句“去跑 pie setup”。

这样 `pie` 的落盘面少了 `envs/`，“装什么、装哪儿”全归用户（`[python] interpreter` 指过去即可）。

## 2026-12-09（地基：Python 里起的子 agent 能被 TUI 看见；`exec` 内核注入 `p`）

两条一起做，因为它们是同一条链的两半：

**① 账本可见性（地基）**：`Pie::fork` / `Batch` / `Pie::attach` 建出来的会话，现在建好就
`announce_inline()` —— 写一条 `custom{runtime}`（带 `"inline": true` 与**逻辑全名** `parent`）并
持 `.running` 租约（租约挂在 `Session` 上，句柄丢掉即释放）。于是：

- `/task`、`/task all`（`walk`，递归）能看到它们，`/tab <全名>` 能 tail，`/info *` 能报父子关系；
- 判活仍是「`.running` 有锁」——**句柄活着 = 在跑**，drop 即“已结束”。

**② `inline` 标记是安全护栏**：这些子会话的 `pid` 是**宿主进程**的，`signal()` 若照旧
`killpg(pid)` 会把整个 TUI 打死。现在 `signal()` 认到 `inline` 直接拒绝，并说明“停它的父”；
顺带把它的查找从 `scan`（只扫一层）换成 `walk`（递归）—— 否则 `/cancel exec/wf-1/c1` 这种孙代
根本解析不到。

**③ `exec` 内核注入 `p`**：`Spec.env` 传 `PIE_RUN_DIR`（`<会话目录>/children/exec`，
名字固定 —— 父目录本身唯一，重启接回同一节点）与 `PIE_WORKSPACE`；driver 里
`p = pie.Pie().open(ws, dir=run_dir)`（= `Attach::Dir`），塞进 `user_ns`。所以模型/脚本里：

```python
%run scripts/audit.py      # 脚本里直接用 p
run = await p.fork(mode="none", name="audit-1")   # 子 agent 落在 exec/children/audit-1
```

没装 `pie` 绑定（或在别的解释器里）时 `p` 是个**会说话的占位**：任何属性访问抛
`RuntimeError("Pie 不可用：…")`，纯 Python 照常可用。SDK 侧新增 `Pie.open(ws, dir=…)`
（= `Attach::Dir`，与 CLI 的 `-s <路径>` 同形）。

验证（真 TUI + 假端点）：`exec` 里 `type(p).__name__` = `Pie`、`p.session_dir()` 命中
`<会话>/children/exec`；该目录落盘且带 `"inline":true` 的 runtime 记录；`/task` 面板里出现 `exec`；
`/tab exec` 状态栏标记 `[exec]`。单测：`children_live_under_the_parent_session` 钉住
“账本里可见 + 租约随句柄释放 + `/cancel` 对 inline 拒绝”。

## 2026-12-09（`exec`：进度摘要 + 实时输出；`log::stream` 新出口）

以前 `exec` 是"整段跑完才回一帧"：driver 用 `capture_output()` 把 stdout 攒到最后，界面只有
`⏳ exec(...) 41s` 在转。现在两档都通了（之前讨论的**档 A + 档 B**）：

- **档 A · 进度摘要**：脚本里调 `progress("3/8 已审")` → driver 发 `{"event":"progress","text":…}`
  → host 读线程转给 sink → `log::progress` → TUI 里**就地刷新的一行**（跑完 `progress_done` 撤掉）。
- **档 B · 实时 stdout**：在 `capture_output()` 里再包一层 `_Tee`，`stdout`/`stderr` 的增量按
  **80ms / 4KB** 节流发 `{"event":"stream","stream":"stdout","chunk":…}` → `log::stream`
  → `UiEvent::ToolStream` → 追加到**正在跑的那条工具行正文**（只留尾部 8KB；结算时被完整结果替换）。

协议上的关键：事件帧**不带 `id`**，`host.rs` 的读线程在 `id` 配对**之前**先认它（`event` 键），
所以不会打乱"请求 ↔ 应答"（回归：`event_frames_do_not_disturb_the_reply` /
`event_frames_go_to_the_sink_not_the_reply`）。driver 的 stdout 早就是"协议走 dup 出来的 fd"，
`_Tee` 只是在那之上多写一份，**不破帧**。

顺带的收益：`log::stream` 是通用出口（`bash` 以后也能用同一套往工具行里流式追加）；
非 TUI 形态**丢掉**流式输出（那是给眼睛看的，写 stderr 只会刷屏），进度仍走 stderr 的就地刷新。

验证：`cargo test --lib` **662 全绿**（+3：host 层事件分派、exec 应答不受事件影响、
TUI 的"追加到运行中的行 / 结算替换 / 晚到的尾巴丢弃"）；真 TUI + 假端点端到端：
`tick` 与 `1/3`、`2/3` 在跑的过程中就出现在屏幕上。

## 2026-12-09（TUI：删掉 REPL 画布；`repl` 工具改名 `exec`、升为基础能力）

起因：画布为了“在界面上看一眼 matplotlib 的图”，把一套 UI 概念漏进了三层——
（driver 抓 PNG → `Attachment::Canvas`（**只给界面，模型看不到**）→ `Session` 把 `call_id → 路径`
记进工具 state → TUI 画布按滚动位置挑一张 → `ratatui-image` 编码 + 浮层 + 滚轮缩放 → `-r` 靠
`canvas_images` 认回来）。代价是两个问题：

1. **观察结果分叉**：模型读 `stdout`，人看图。图上才有的信息（分布/热力图/曲线）对 agent 是**瞎的**；
2. **约 320 行只为看图**：`src/tui/repl.rs`（1089 行）/ `pick_terminal_protocol`（45）/
   `app.rs` 里的 5 处 `Tab::Repl` 特判 / `ratatui-image` 依赖 / `state.*.images` 通道。

现在全删了：

- **图存盘，路径写进结果正文**（`（图 1 已存盘：<path>）`）：模型可以 `read` 它、人也能直接打开、
  `pie files list` 也认——**一份结果，两边都看得到**。
- 画布相关全消失：`src/tui/repl.rs`、`tui::Tab` 枚举（`Chat` 已经等于“注册表无 active”）、
  `App.tab` / `App.repl` 字段、`draw_repl_canvas`、`/repl` 命令、`hint_text` 的 `tab` 参数、
  `Attachment::Canvas`、`TurnEvent::ToolResult.images`、`state.rs::record_canvas` / `canvas_images`、
  `pick_terminal_protocol`、`ratatui-image` 依赖。
- **工具改名 `repl` → `exec`**（模块 `src/repl/` → `src/exec/`），`repl` cargo feature **删除**：
  它成了基础能力（默认构建就编），`--tools` 里用 `exec` 点名、配置段 `[tools.exec]`。
  默认工具集仍不含它（长活解释器，不该让不用的人在 schema 里付费）——`--tools core,exec`。
- `pie setup` 的 Python 环境（`envs/base`）不再跟 feature 走：总是会试建（没 `uv` 就告警，不算失败）。
- 画布原有的「能滚/能拖选」没了没关系：`exec` 的结果就是一条普通工具行，走 `Transcript`。
- **`exec` 不再带 `header!` 块**：`exec`（变量数）/ `defined` / `new` 那三行删了 —— 它们没信息量
  （代码是模型自己写的），还每次调用都吃一段上下文。driver 也不再上报 `state`（`_namespace()` 一并删）。
  头区只剩两种情况：**取消/超时/失败且正文为空**时 `to_text` 自动补的 `status`，以及超限落盘时的
  `saved`/`bytes` —— 那几行有信息量。

**顺手修的一个真 bug**（用户问“`--tools core,exec` 怎么不生效”时查出来的）：`core` 走的是
“直接返回全量”的早退分支，而全量里**没有** `exec`（长活解释器不进默认集）—— 所以 `core,exec` /
以前 `core,repl` 的逐点名会被**静默丢掉**。现在那个分支也会把逐点名的内置补上，回归用例
`core,exec 得真装上 exec`。

验证：`cargo test --lib` **659 全绿**（画布相关 4 条用例删除；`exec` 的 20 条用例现在**总是**跑，
不再被 feature 门控）；`--features wasm` 可编；真 TUI 冒烟（`--tools core,exec`）正常。
画的图用例改成钉“路径写进正文”。

## 2026-12-09（TUI：正文区收成**两块东西** —— `Transcript` + `Tab`）

以前注册表里挂着**两种**视图类型（`TailTab` / `LinesTab`），各带一套 trait 默认方法、各靠
`as_tail()` / `as_lines()` 反查具体类型（`App` 里 13 处 downcast）。而主界面那块正文（`cells` +
`App.pane` + 滚动 + 拖选 + 滚动条）是**第三套**。现在只有两块东西：

```rust
struct Tab { label: String, body: Transcript, follow: Option<Follow> }
```

- **`Transcript`**（`src/tui/tabs.rs`）= **正文的唯一实现**：主界面持一个，每个 tab 也各持一个。
  折行（`Pane` 增量缓存）、滚动（夹顶/夹底/贴底跟随）、拖选复制（`slice_text`）、滚动条全在里面。
  主界面与 tab 的区别只剩“内容从哪来”和“有没有输入框那层壳”。
- **`follow: Option<Follow>`** = 内容是不是“跟着一个子会话的轨迹”（`Follow { dir, pos, stopped }`）。
  只要三样：读盘游标（推不出来）、目录（比每帧反查 agents 树便宜）、上一发 `Esc` 停过没有。
  其余全推导：`id` 来自 tab 的 key（agent 全名），`idle` 现读 `.idle` 标记，**待读队列归 `App.outbox`**
  （以前它住在 `TailTab` 里、关 tab 时再暂存进 `App.outbox`——那段 `take_pending`/`restore_pending`
  的搬运工连同 `close_active_tab` 里的 stash 逻辑一起删了）。
- 删掉的：`View` trait（十个“只服务一种视图”的默认方法）、`Box<dyn View>`、`as_tail`/`as_lines`、
  `LinesTab`/`TailTab`、`plain_body()`、`App.cells` / `App.pane` / `scroll_from_bottom` / `scroll_top` / `selection`。
- **扩展 tab 白拿三项能力**：长行按宽度折行（不再截断）、可滚动、可拖选复制。做法是给 `Cell` 加一个
  `Plain { text, style }` 变体（扩展的 `ui.tab-line` 原样画，不走 markdown），`WIT` 契约不变。

`Esc` 语义不变（两步：有活先停、停完再按就退出），但判活不再靠 downcast：`Tab::stopped()` /
`Tab::mark_stopped()`。新增回归：`an_extension_tab_gets_the_same_body_as_the_main_view`（折行/滚动/
拖选/push 整份替换）、`a_followed_agent_tab_ignores_pushes`。

`tui::Tab` 枚举（`Chat` / `Repl`）本轮**没动**：它是“正文区是哪一档”的旧枚举，`Chat` 已经等价于
“注册表无 active”；等 repl 画布并进注册表时一起删。

## 2026-12-09（TUI：`Esc` 在 tab 里 = “先停活，再退出”）

以前 `Esc` 在 `/tab <id>` 里只有一个意思（收掉视图回对话），想打断那个子 agent 只能 `/cancel`。
现在 `Esc` 是**两步**，与主界面的 “Esc = 停” 一致：

- **有活 → 停活，视图留着**：
  - agent tab（`task:<id>`）→ 在跑的是**孩子**的回合：与 `/cancel` 同一条路（按组 SIGINT），
    它自己的回合循环把这轮作废、进程不退（**不发 toast**，见下）。
  - 其它视图（扩展推的行 / REPL 画布）→ 没有“那个 agent”，就是主回合（`request_stop`，
    状态栏自己变 `Stopping`）。
- **没活 → 收掉视图回对话**。“没活”有三档：孩子已经结束 / **上一发 `Esc` 已经
  停过它、之后又没有新产出**（`TailTab::stopped`，轨迹里一有新条目就清）/ 主回合空闲。

所以“工具在跑”时是：第一下停工具（留在 tab 里看结果），第二下退出 tab 回主界面。
不要再记第二个返回键：`Ctrl+B` 那个方案已经**撤掉**；**`/tab off` 也删了**（退出 tab
统一走 `Esc`，不设第二个入口）。

tab 里的**输入框 placeholder 与主界面完全一致**（`View::hint` 默认 `None`，落回
`status::hint_text`）—— 不在 tab 里另造一套键位提示。

顺手把 `submit()` 里的命令/递话顺序修正的回归留着：斜杠命令永远先认（见下一条）。

**同一轮修的一个真 bug（用户报“工具跑着时 Esc 没反应，按两下才停”）**：`on_escape` 原来把
「收选区」排在 `busy` 前面。鼠标拖选把光标拉到窗口外再松手 → `Up` 事件永远收不到 →
选中状态一直揣着（高亮早被涂掉/滚走，**屏幕上看不出来**）→ 每一次“第一下 Esc”都被它吃掉。
现在的顺序是：面板（看得见）→ **停回合** → 选区 → 输入框选区 → 清输入。
回归用例：`a_stuck_selection_does_not_eat_the_stop_escape`。

**停回合/停工具都不发 toast**：以前弹的那条 `已请求停止…` 在停完之后还要挂 3 秒，用户已经停了却还在
被通知一遍，反而碍事。反馈靠两处已有的东西：状态栏那格 `Stopping`（带计时）、工具行随
结果/TurnDone 结算成 `⏹`（**不**抢在前面结，否则会把“用户手动终止”那段正文盖掉）。

临时排查用的 `PIE_KEYLOG=<文件>`（逐键日志 + Esc 分支追踪）**已删干净**。最后查清：那台机器的
**VS Code** 把 `Escape` 事件在投递给应用前吃掉了（vim 也收不到；`Ctrl+[` / `Ctrl+Esc` 反而正常，
同一个 `0x1b`）—— 更新 VS Code 后恢复。pie 侧无问题。

## 2026-12-09（`Pie::open(ws, Attach)`：与 CLI 的 `-r` / `-s` 一一对应）

```rust
Pie::open(&ws, Attach::New)?              // 总是新开一条落盘会话（<ws>/.pie/sessions/chat-<戳>）
Pie::open(&ws, Attach::Latest)?           // = pie -r：同 workspace 最近一条；没有就新开
Pie::open(&ws, Attach::Id("c03"))?        // = pie -s c03（纯名字；作用域根 → 全局根 → 否则新建）
Pie::open(&ws, Attach::Dir(&p))?          // = pie -s <路径>（旧格式 .jsonl 报错；子会话目录接管）
```

对外**只有一个**构造入口（`open`），配置按 `ws` 从磁盘读；仓内测试 / 嵌入要注入配置走
`pub(crate) open_with(config, ws, attach)`（**不进公开面**）。

三条决定：

1. **`ws` 一次决定三件事**：配置（新增 `Config::load_for(ws)`：scope 根先钉在 `<ws>/.pie` 再走
   覆盖式加载）、scope 根（`sessions/` / `hub.db` / `files/` / 提示词文件）、workspace。
   这修掉一个旧偏差：以前 `Pie::new().at(ws)` 是“会话落在 ws、配置来自进程 cwd”。
2. **一个名字管四档**（不再有 `session` / `session_dir` 两个并行入口）：CLI 的每种会话形态
   都有对应变体，`New` 是 CLI 里没有 flag 的那档（“总是新开”）。
3. **解析规则搬进 `src/attach.rs`**，与 CLI 同口径（纯名字绝不当路径、旧格式报错、子会话接管）。
   `latest_session` 直接复用 `cli::latest_session`（SDK 没 `prompt_cwd`，所以只按 workspace 匹配）。

一起删掉的：**`Pie::at` / `Pie::load` / `SESSION_DIR`（`.pie_session/` 整个概念）**。
会话一律在 `<ws>/.pie/sessions/<id>/` 下，与 CLI 同一套“一个会话一个目录”。
两个细节点：

- 用**现成配置**挂会话：`Pie::from_config(cfg)?.attach(ws, attach)`（Python 的 `p.at(ws)` / `p.load(ws)`
  就走它，分别对应 `Attach::New` / `Attach::Latest`）；
- 旧 `.pie_session/` 里的会话**不自动迁移**：用 `pie -s <那个目录>` 接管一眼，再用 `pie -s`
  指定一个新名字落进 `sessions/`（自动搬家会把 `-r` 的结果变成猜谜）。

剩下的：没有会话的 `Pie`（`Pie::new()`）仍然可以 `fork` 出暂存子会话，不需要先 attach。

## 2026-12-09（`fork` 收成一个入口：`Name::{Auto, Id}`）

`fork(Inherit)` 与 `fork_named(Inherit, name)` 合并成 **`fork(Inherit, Name)`**：

| `Name` | 落点 | 撞名 |
| --- | --- | --- |
| `Auto` | `<父>/children/fork-<毫秒>-<进程内序号>/` | 不查（key 每次新） |
| `Id("writer")` | `<父>/children/writer/` | **查**（盘上有 `session.jsonl` 或本进程路由表里有活会话 → `Args`） |

两条决定：

1. **持久性不归 `Name` 管**：父有落点 → 子落 `children/`；父是**暂存会话**（`.staging/`）→ 子也在里面，
   父 `save()` 提升时整棵树跟着 `rename`（同 FS 原子）。所以 `Name` 只回答“叫什么”，不回答“要不要留”。
2. **`Name::Id` 不静默改名**（`sanitize_key(name) != name` 就报错）：名字就是身份，
   团队里靠它寻址（`send("writer", ..)`）。

`Pie::ephemeral()` **保持原名不动**：staging 落地后它表达的是**生命周期**（暂存视图、活不过进程、
`save()` 才提升），不是“不能写”。`Session::staging` 与它是一个事情的两层（目录机制 / 视图语义）。

## 2026-12-09（`Session::ephemeral` → `Session::staging`：会话只有一处不同）

起因：`durable = false` 一个 bool 挂了 **7 道写盘门禁**（`save` / 每事件追加 / 自动压缩 / 手动压缩 /
`clear_window` / 租约 / `inbox.pos`），而其中只有前两道是“会话内容”，其余都是**功能性小写**。
后果是一堆“临时会话不能……”：

| 以前 `ephemeral` 下 | 现在 |
| --- | --- |
| 根本不压缩（`ephemeral_skip()`）→ 长上下文直接爆窗口（而 `batch` 正是它的主用户） | 正常压缩 |
| 工具输出超限只能丢尾巴，全文不可恢复 | 有 `context/` 可落 |
| `pull_inbox_file` 直接早退 → 收不到跨进程消息 | 正常收 |
| `announce_running` → `None` → `task` 判活失明 | 正常持租约 |
| `task spawn` 的账本兜底到 `<cwd>/.pie/tasks` | 归到自己的 `children/` |
| 图片副本回落全局池 `files/` | 跟会话走（随目录一起回收） |

### 现在

- `Session::ephemeral` → **`Session::staging`**：目录在 `<sessions>/.staging/<id>/`，
  **写法跟普通会话一模一样**，只差两件事：
  1. **看不见**：`sessions -l` / `-r` / `cli::latest_session` 不扫 `.staging`；
  2. **活不过进程**：`Drop` 删目录；要留就 `save()` —— 它是**提升**：
     `rename(<sessions>/.staging/<id>, <sessions>/<id>)`（同 FS 原子、零拷贝），之后 `durable = true`。
- `durable` 的语义从“能不能写”收成“**已提升**吗”，`autosave` 才管“要不要每事件写”
  （暂存会话默认 `false`：攒到提升时一次写清）。
- id 不再叫 `ephemeral-<戳>` 而直接是 **`chat-<戳>`**：`header.id` 取自路径末段（`path_name_hint`），
  提升后 id 必须与目录名一致（否则 `-r` 会显示个怪名字）。

### 没变的（仍分两档）

「**目录在 `.staging/` 还是 `sessions/<id>/` + 要不要提升**」仍是一维差异；`Pie::ephemeral`
（暂存视图，`batch` 每条用它）与 `Session::is_durable()` 都还在，只是语义修正了。
`hub.db` / `files/` 仍是 **scope 级**（不跟会话走）：临时会话会留 scope 级痕迹，这一点没变。

## 2026-12-09（agent 级命令：`/info` `/cancel` `/exit` `/send`，取消 = 打断而不杀）

四个命令都吃**一个 agent 引用**（`main` / 绝对 `/会话/a1` / 相对当前 tab / glob），
所以四条共用一份解析（`src/tui/agents.rs`）。名字**树内唯一**，重名 = 同一个 agent。

### 取消与结束分开

| | `/cancel [id]` | `/exit <id>` |
| --- | --- | --- |
| 无参 | 当前 tab 的 agent（对话 tab = `main` → 打断当前回合） | 退出 pie（原行为） |
| 带 id | **SIGINT**：打断当前回合，**进程不退**，可继续 `/send` | **SIGKILL** |
| pattern | ✅（命中多条先打印名单） | ✅ |

要让 `/cancel` 真的“只停一轮”，`pie` 里补了 **SIGINT 处理器**（`tokio::signal::ctrl_c`
→ `session.cancel()`，进程不退出）；没有它时 SIGINT 就是“直接死”，与 `/exit` 没区别。
被 cancel 的一轮**不算跑完**：`once` agent 也不退出，写 `.idle` 标记后转“等消息”
（它什么时候收场由人/调用方决定：`/send` 继续，或 `/exit` 杀掉）。

`wait` 见到 `.idle` **立刻返回**（`<id> 被 cancel 了，正在等消息…`）——
否则“等它退出”的语义会永久阻塞。

### 名字是身份：不再归档

`task spawn` 同名（上一条已结束）不再把旧会话挪到 `.prev/`，而是**接着那份历史跑**
（`-s <dir>` 载入）。名字就是身份，想要新的就换个名字。`archive_previous` 删除。

### 账本加 `parent`

层级 ID（`/chat-1/a1/c3`）需要“谁派的谁”，而磁盘是**扁平**的（整棵树一个 `children/`）。
所以 `spawn` 传 `PIE_TASK_PARENT`，`announce_running` 记进 `custom{runtime}.parent`。
`agents::tree()` 用它重建层级；`..` 上溯、`*`/`?` 单段通配、`**` 任意深度。

### TUI

- `/info [id]`：一条给详情（含**它的子 agent**、目录、mode、状态、usage），多条给表；
- `/cancel` / `/exit` 打印每个目标的处理结果（`已打断当前回合 c05（pid …）` / `已结束 …`）；
- `/send <id> <text>`：单发（命中多条就拒，让人先 `/info`）；目标是主会话时 = 新的一问；
- `/task info|cancel|send …` 仍可用（同一实现）；`/tab task:<id>` 里的回车仍然是“递给它”。

### 验证

`tui::agents` 三条（层级重建 / 绝对·相对·glob / 段通配）、
`tui::agent_commands_resolve_and_refuse_sensibly`（`/info main|a1|*`、`/exit main` 拒绝、
`/send` 命中多条拒绝）、`reusing_a_name_continues_the_same_agent`（不归档、历史保留）。
628 条 lib 用例全绿，`fmt --check` 干净。

## 2026-12-09（在 task 的 tab 里直接递话 + 删 `/task follow`）

`8be8d8c` 把正文区收成了 `View` + `Tabs` 注册表，但**输入仍然只属于对话**：在 `task:<id>` 的
tab 里回车，那句话还是发给主 agent。这一条把输入也接过去。

### 回车 = 给那块视图发消息

`App::submit` 里多一档（**放在 `busy` 检查之前**）：当前 tab 的 key 是 `task:<id>` → 走
`task::send_to`（与工具 `task send` **同一个实现**，池子/账本里的 task 做存活检查），
**不**开新回合、**不**进对话消息流。回合正跑着时也能发（这条路不拿会话锁）。

### 出站队列：画在面板区，读到就消失

投出去的话**不立刻画进正文区**（那会等它真读到又出现一次、要按文本去重）。它先进
`TailTab.pending`，渲染在**面板区**（`palette_area`，输入框正上方，优先级最低：对话框 /
`/task` 面板 / 补全都没有时才占这块），样式**与消息流里的用户输入完全一样**（`› ` + `style_user`）。

- 最多 3 行 + 一行汇总（`…另有 N 条（共 M 条待 c03 读到）`）；
- 它读到（`session.jsonl` 里出现同文本的 user 消息）→ 从队列里摘一条；
- 它已经结束（`.running` 租约没了）且队列非空 → 汇总行变红：`⚠ c03 已结束，N 条没被读到`；
- 输入框 placeholder 跟着变：`待 c03 读到 2 条 · 回车继续递 · Esc 返回对话`。

### 删 `/task follow`

入口统一成 `/tab task:<id>`（`/tab` 里没开过就现开；`start_follow` 改由它调）。
旧命令只回一句人话（`已并入 /tab task:<id>`），不建视图。文档/提示/`palette` 里的措辞都跟着改了。

### 验证

- `tui::enter_in_a_task_tab_sends_to_the_task`：回车 → 投进目标 `inbox.jsonl`、**不进**对话
  消息流、出站队列 1 条（面板 2 行）；轨迹里追加同文本 user 消息后队列摸空；
- `tui::task_follow_opens_and_escapes_back` 改成走 `/tab task:<id>`，并钉住“旧入口只回一句、
  不建 tab”；
- 624 条 lib 用例全绿，`fmt --check` 干净，`cargo check --all-targets` 0 warning。

## 2026-12-08（`hub` 收口：寻址/投递各一份，`mail` 并入 `task send`）

背景：`Pie::send` / 扩展动作 `send` / `mail` 工具 / `task send` **四处**各自实现“把一句话送到
另一个会话”，其中只有最底层 `inbox::deliver_to_file` 共用。偏差已经发生：

| 入口 | 寻址 | 投递 |
| --- | --- | --- |
| `Pie::send` | `lead` / 兄弟 / 全局会话目录 / 路径 | 内存队列优先，文件回退 |
| 扩展动作 `send` | 树 / 路径（**没有**全局会话目录） | 内存 |
| `mail` 工具 | 绝对 / 相对 cwd / 全局会话目录（**没有**树 → 认不出 `lead` 与兄弟） | 永远文件 |
| `task send` | 池子 / 账本里的 task id | 永远文件（+ 排队/已结束检查） |

### 现在

- **一份寻址** `inbox::resolve(me, to, sessions_root)`：`lead`/树根名 → `<树根>/children/<名>` →
  自身 `children/<名>` → `<sessions 根>/<名>` → **看起来像路径才**当路径。
  ⚠ 最后一条必须带“看起来像路径”这个限：纯名字（`target` / `src`）会撞上 **cwd 里的同名目录**
  —— 实测把消息写进了 `<repo>/target/inbox.jsonl`（cargo 的 target 目录）。
- **一份投递** `inbox::send` / `inbox::deliver`：活句柄优先（同进程走内存队列），否则写
  `inbox.jsonl`；发给自己、空正文、超长都在这里判。
- 四个入口全部改成薄壳：`Pie::send`（SDK）、扩展动作 `send`、`task send`、TUI 的 `/task send`。
- **删掉 `mail` 工具**（`src/tools/hub/mail.rs`）：`hub` 从三件变两件（`board` / `task`）。
  `task send` 的 `id` 现在接受 `task id | lead | 兄弟名 | 会话 id | 路径`；
  池子/账本里的 task **做存活检查**（排队中拒、已结束拒），其余只投递不判活
  （那个会话可能只是暂时没在跑，`inbox.jsonl` 下次启动照样被读到）。
  `--tools "core,hub"` 不受影响；显式写了 `mail` 的配置会退化成 shell 白名单 token（按既有语义）。

### 验证

- `inbox::resolve_prefers_the_session_tree_and_never_guesses_paths`：`lead` / 兄弟 / 全局会话 /
  纯名字不误投 / 绝对路径照用；
- `session::delivered_line_is_what_drain_expects`：同进程走内存、跨进程走文件，两条路的
  格式与 `source` 标注都对得上；
- `task::send_reaches_lead_and_siblings_through_the_session_tree`：`send id=lead` → 父的
  `inbox.jsonl`、`id=c04` → 兄弟的、`id=no-such-agent` → 明确报错；
- 619 条 lib 用例全绿（原 `mail_*` 三条随模块一起删/改）。

## 2026-12-08（`pie setup` 的落点跟配置层级同一条优先级 + `--global`）

背景：`config.toml` 已经是**覆盖式**（全局打底 → 作用域盖上去），但 `pie setup` 还在按老规则找落点
（`config_file()` = “先找到先用”，没找到才给全局）。于是在仓库里跑 `pie setup`，只要 `~/.pie/config.toml`
存在，就一个字节也不会写、也不告诉你为什么不写 —— “在仓库里建一层覆盖”这件事压根做不到。

### 落点（`Storage::ensure_config_file`）

| 情形 | 写什么 |
| --- | --- |
| `-c` / `PIE_CONFIG_FILE` 给了 | 只写那一份，**完整默认** |
| 单个根（`PIE_HOME` / 没有 workspace / `--global`） | `<全局根>/config.toml`，**完整默认** |
| 两个根不同（`<ws>/.pie` 或已存在的 `<cwd>/.pie`） | `<全局根>` 补**完整默认**（底座）+ `<作用域根>` 写**全注释的覆盖层样板** |

为什么作用域层不写完整默认：加载是覆盖式，而完整默认**每个键都有值** —— 一旦落在作用域层就把
全局那份真配置整份盖掉（端点 / model / key 全变默认）。所以那一层只给样板（全注释 = 不覆盖任何键，
解析出来是空表；有测试钉着）。

### 其它

- `Setup { #[arg(long)] global: bool }` + `Storage::setup_target(global)`：`--global` = 作用域根改成全局根
  （目录 / 配置 / Python 环境全落全局），`memory.md` 本来就永远在全局根。
- `resolve_config_file` 拆出 `explicit_config_file`：分开“用户指了文件”与“我该自己挑落点”。
- 三条新测试：覆盖层样板只有注释且幂等 / `--global` 不建作用域根（`at_split` 下）/ `-c` 不旁建底座。
  原有两条 `setup(None)` 调用点跟着改签名，619 条 lib 用例全绿。
- ⚠ 残留：`Storage::from_env()` 会建 `<ws>/.pie`（任何一次 pie 启动都如此），所以 `--global` 后那个
  空目录仍在 —— 只影响观感，里面没有 `config.toml`。

## 2026-12-08（`task`：拆目录、spawn 参数收成一份、修测试的 ABBA 死锁）

三件独立的整理 + 一个真 bug，**行为零变化**（43 条 task 用例 / 616 条 lib 用例全程绿）。

### ① `src/tools/hub/task.rs`（3623 行）→ `src/tools/hub/task/`

按“派 / 盯 / 排版 / 收结果”切：

| 文件 | 管什么 |
| --- | --- |
| `mod.rs` | 模块文档 + `Task` / `Action` / `Mode` / `TaskOp` + `impl Tool` |
| `pool.rs` | 句柄与调度：`State` / `Handle` / `Tasks` / `enqueue` / `pump` / `start_queued` |
| `spawn.rs` | 参数与进程：`Spawn` / `child_config` / `launch`（argv、落文件、watcher） |
| `scan.rs` | 只读磁盘：`scan` / 判活（租约） / `last_assistant` / `marks` |
| `render.rs` | 排版：`snapshot_rows` / `rows_json` / `detail` / `render_view` |
| `ops.rs` | 六个动作：`list` / `status` / `send` / `wait` / `cancel` |
| `tests.rs` | 原来那 43 条用例 |

**对外路径不变**：`mod.rs` 用 `pub(crate) use …::*` 把子模块平铺回 `task`，`tui/app.rs` 一行没改。
`agent_def.rs` 改名 `agents.rs`（模块 `task::agents`，与 `<作用域根>/agents/` 对齐）——它在线上就叫那个
目录，“agent 定义”这个说法是中文文档里的，不是文件名的职责。

### ② spawn 的参数只剩一份：`Spawn`

同一个 8 字段以前拄了三遍：`Spawn`（校验过的入参）、`SpawnReq<'a>`（借用版，省 clone）、`Pending`
（排队时又拄一遍，必须 owned）。判据很简单 —— **排队项必须 owned**（要活过调用、住进 `Handle`），
那就以 owned 的这份为准：

- `Spawn` 加两个**派生字段** `system` / `config`（都由 `agent` 定义算出来，调用方给 `None`）；
- 删 `SpawnReq` / `Pending`，`Handle.pending: Option<Spawn>`；
- `manual_spawn` + 那个 `async fn spawn` 壳 → **一个** `spawn(storage, config, tasks, children, spec)`，
  工具（`TaskOp::Spawn`）与 TUI（`/task`）共用；
- `spawn_now` 并回 `enqueue`（它唯一的调用方）：那 30 行用一个**立即执行的闭包**包住，好让
  `starting` 的 `fetch_sub` 只有一处 —— 内联后散成三处的话，漏一个就是“槽位永久占着，队列再也不动”；
- `enqueue` / `launch` 的 `max_workers` / `mode` 参数消失（读 `spec` 里的）。

净效果：加一个 spawn 旋钮从**四处变一处**（`Spawn` + 两个构造点）。

### ③ TOML 表工具只留一份

`config.rs` 本来就有覆盖式加载用的 `merge_tables`，`task/spawn.rs` 又写了一份同语义的 `merge`。
现在 `merge_tables` 提成 `pub(crate)`（吃 `&Table`，免得调用方为了它 clone），`leaf_paths` /
`value_at`（原 `lookup`，避开已有的 `lookup_roots`）一起搬过去 —— “合并 + 逐个比对拓写错的键”
这一套只在一处。`launch` 里“写 `0600` 文件 + 传 `flag <path>`”的两段合成了 `pass_secret_file`
（`config.toml` / `agent-system.md`），`0600` 只写一遍。

### ④ 顺带修了 `cargo test --lib` 偶发卡死（**不是慢，是死锁**）

现象：跑几次就整个测试二进制挂住、没有任何输出，手动杀掉后重跑又绿。`sample` 一看十几个
用例线程全在 `__psynch_mutexwait`：

- 根因是两把**进程级**锁取了相反顺序：`prompt_files_…_then_cwd` 是 `cwd_guard()` → `ENV_LOCK`，
  `scope_root_…_existing_cwd_pie` 是 `ENV_LOCK` → `cwd_guard()` → ABBA 互等，其余 env 类用例全在后面排队；
- 修法：`cwd` 与 `env` 都是进程级状态，**合成一把锁**（结构上不可能 ABBA），5 个同时取两把的用例
  去掉多余那次；代价只是这两类用例串行跑（测试里几乎不计）；
- 同一类隐患一起收：task 测试里阻塞的 `File::lock()` → `try_lock` + 有界重试（拿不到就报错，不挂）；
  唯一一个没给上限的 `wait` 补上 `timeout_seconds`。

验证：`cargo check --all-targets` / `cargo fmt --check` 干净；`cargo test --lib` 616 passed，修完连跑 10 次无卡死。

## 2026-12-07（`task`：入参拆成 Action/Mode 枚举 + 内部 TaskOp）

工具的**入参**必须是一个平铺对象（`action` + 所有动作参数的并集）——那是模型侧最好用的 schema，
不能改成 `#[serde(tag)]` 的 `oneOf`（`docs/tool-contract.md §9`：我们支持的 keyword 里没有 `oneOf`，
而且六个变体里有四个带 `text`/`id`，模型选变体比选字段更容易错）。

但**业务代码**不该在那堆 `Option` 里自己拼。于是两层：

- `Task`（平铺，出 schema、做反序列化）：`action: Action`（六个值）、`mode: Option<Mode>`（两个值）；
- `TaskOp`（内部 enum，`TryFrom<Task>` 校验「形状 + 必填」后得到）：`Spawn(Spawn)` / `List` /
  `Status{id}` / `Send{id,text}` / `Wait{id?,secs}` / `Cancel{id}`。
- `Tool::call` 对 `TaskOp` 做**穷尽 match**，`未知 action` 那条运行时分支消失；
  `spawn` / `send` / `status` / `cancel` 各自收自己的参数，不再从 `Task` 里捞 `Option`。

顺带：`Action` 的六个说明写在**类型文档**上（而不是每个变体的文档）——schemars 见到变体文档就会
生成 `oneOf: [{const: "spawn", …}]`，而我们要的是 `{"type":"string","enum":[…]}`。

## 2026-12-07（`/task` 能带旋钮；默认名改成 `<agent>-<hash>`）

**TUI 手动派活**：`/task <文本>` 现在支持开头连续的 `key=value`（`agent=` / `tools=` / `name=` /
`mode=`），剩下的整行是任务描述 —— 于是能在 TUI 里直接派“用 `case-fixer` 这个角色”的活，
以前只能让模型去调 `task` 工具。解析只吃**开头**、只认白名单 key（**只有 `agent` / `tools` / `name` / `mode`**）；
正文里的 `=` 不会被吃掉。打错的旋钮（`per=8` 是域命令的参数、不是 `/task` 的）留在正文里，
但会弹一条 toast —— 悄悄塞进 prompt 是最难查的一类。

**默认名**：`task-<序号>` → **`<agent 或 task>-<prompt 的 hash 前 8 位>`**。同一个 prompt 重跑
得到同一个名字 → 走“同名重建 = 归档旧会话”，不再堆出 `task-17` 这种看不出干什么的名字；
只有撞上**活着的**同名才加 `-2`。

顺带把「解析 agent 定义 + 拼 system prompt/配置 + 定名字」抽成 `manual_spawn`：工具的 `spawn`
与 TUI 的 `/task` 走**同一条**路（以前 TUI 那条什么都设不了）。

## 2026-12-07（`config.toml` 改成**覆盖式**加载）

以前是“先找到先用”：`<ws>/.pie/config.toml` 一旦存在，`~/.pie/config.toml` **整份被忽略** ——
于是「全局配好端点 / 仓库里只改 model」做不到，仓库里那份必须写全。

现在：`<全局根>/config.toml` 打底 → `<作用域根>/config.toml` 盖上去（`Storage::config_layers()`）：

- **同一个 key 后层赢**；
- **嵌套表递归合并**（仓库里写 `[compaction] auto = false`，`soft_ratio` 仍沿用全局）；
- 数组整体替换（数组的“合并”语义没法通用）；
- `-c`（文件或目录）是**显式指定**，仍只读那一个（不合并）—— 显式就不该猜；
- 回写落点 `config.config_file` = **最后一层**；一层都没有 → `<全局根>/config.toml`（`pie setup` 建它）。

其余（`memory.md` / `-s` / `-r`）仍是“先找到先用”。测试：`config_layers_overlay_global_then_scope`。

## 2026-12-07（`task`：同名重建时归档旧会话）

`name` 可以复用（重跑一个失败的是常见用法），但 `-s <目录>` 的语义是“已存在就**载入**”——
于是新那条 subagent 会**接着旧那条的历史**说下去：上下文污染、白花 token，`wait` 甚至在它
还没答复时读到**旧答复**。

改法：spawn 时如果同名目录已存在（且租约没被持 → 上一条确实结束了），先把它挪到
`<children>/.prev/<名字>-<本地戳>/`，再建新的。挪不动就**失败**（继续等于悄悄接上旧历史）。
归档目录不会出现在 `list`（`scan` 要 `session.jsonl`），但 `read` / `pie -s` 都能打开；
回执里会写一句“上一个同名 task 的会话已归档 → …”。

## 2026-12-07（`task`：角色定义 `agent=` —— per-subagent 的 system prompt + 配置覆盖）

起因：`SpawnReq` 一直没有 **per-subagent 的角色入口** —— 想给某一条子 agent 一句“你是修复者，
只读证据、不许改阈值”，只能塞进那条 prompt（属 user 消息，而且和任务描述混在一起）。

做法照 pi（`examples/extensions/subagent/`）：**agent 定义 = markdown（frontmatter + 正文）**，
住 `<作用域根>/agents/`（优先）→ `<全局根>/agents/`（兜底）；`task spawn` 多一个 `agent=<名字>`。

**配置：默认继承父会话，frontmatter 只放差异。**

子 agent 继承的是父的**生效配置**（含 `-m` / `-t` / `--no-memory` 这些 CLI 覆盖，不只是配置文件），
做法是父把自己那份序列化成 TOML、叠上 frontmatter、写进 `<子会话>/config.toml`（0600），
子进程用 `-c <文件>` 读。所以 frontmatter 能写**任意合法配置键**（`timeout_seconds` /
`max_retries` / `compaction.auto` / `tools.task._max_workers`…），`memory` / `compaction` 只是例子。

| 定义里 | 变成 |
| --- | --- |
| 正文 | `<子会话>/agent-system.md`（0600）→ `--append-system-prompt <文件>` |
| `tools` | `--tools`（**不是**配置键，是这个子 agent 的工具装载表；调用方显式给就听调用方的） |
| 其它每个键 | 配置覆盖 → 合并进 `<子会话>/config.toml` → `-c <文件>` |

四条拍板：

1. **append 不是 replace**：子 agent 仍看到它自己那套 `SYSTEM.md`/`AGENTS.md`（域知识、红线），
   角色只是叠在上面。要整份替换靠 CLI 的 `--system-prompt`，工具里不开这个口子
   （一不小心就把域红线删了）。
2. **frontmatter 就是 TOML**（2026-12-07 定）：与 `config.toml` 同一套语言、值有类型、嵌套表
   与点号键原生支持 —— 于是那一版手写解析器（`key: value`、裸字符串兜底、YAML `yes/no` 拒绝）
   整块删掉。**类型 = 文件名主干**（写 `name` 反而制造两处真相 → 忽略 + 告警）；保留键只剩
   `description`（可选，写错名字时用来列可选项）/ `tools`（只能字符串或数组；要配
   `[tools.<name>]` 写 `[config.tools.<name>]`，`[config]` 是显式覆盖表）。
3. **写错的键不会静默失效**：合并后先反序列化一次（类型错 → `spawn` 直接失败），
   再跟“反序列化回去的生效配置”比对，对不上的键告警（`Config` 没有 `deny_unknown_fields`）。
4. `memory` / `compaction` 同时给 CLI 开关：`--memory` / `--no-memory`、`--compaction` / `--no-compaction`
   （它们改的是**父自己**的配置，所以子孙自然继承）。

顺带：`frontmatter` 用**手写的最小解析**（`key: value` + `[a, b]` / `a, b`），不引 YAML 依赖 ——
未知键只告警不失败（一个文件的笔误不该让整个工具加载不上）。

## 2026-12-06（`task`：worker pool + `wait` 不给 id = 等任意一条）

起因：要把「一个会话里管很多条 subagent」做成能用的形态（数据生产：一条 case 一个 worker）。
两个能力缺一不可 —— 一个调度的旋钮、一个收结果的旋钮。

**① 池子上限 `[tools.task] _max_workers`（默认 8）：满了排队，不失败。**

判据是**代价不对称**：排队的代价是时间（而且能 `cancel`），失败的代价是**一个模型回合**去
参悟“我是不是该重试”。资源保护不该变成 prompt 里的调度逻辑。代价是排队项**只在内存里**
（不建目录、不花 token、父重启就没了）—— 写进账本会留下一个只有半个 `custom{runtime}` 的目录，
`scan()` 会把它当 ended/成功，列表从此骗人。

- `pump()`（一条跑完 / `cancel` / `spawn` 之后各一次）按入队序号 FIFO 起下一条；
- 句柄新增 `order`（别用 id 字典序：`task-10` < `task-9`）/ `pending`；`State` 新增 `Queued`；
- **排队句柄 `pid = 0`** → `cancel` / `cancel_all` 里必须先判 0 再 `killpg`
  （`killpg(0, …)` 杀的是**自己所在的进程组**，一次能把 pie 带走）；
- `Tasks.starting` 计数：`spawn` 到 `insert` 之间那一小段也要算槽位，否则两次并发 `pump` 会超卖；
- ⚠ 第一版把 `Queued` 也算进 `busy()` → 解除一条后 `busy` 仍等于上限，队列**永远动不了**（测试抓住）。

**② `wait` 不给 `id` = 等任意一条先到下一步**（`once` = 退出；`resident` = 答一轮）。

串行 `wait <id>` 会让**最慢的那条决定节奏**；按波 spawn 又浪费槽位。实现是拍基线 +
轮询比较（常驻 agent 的“最新回答”按 `session.jsonl` mtime 缓存，不每 50ms 读整份）。
开局没见过的 id 一旦 `done` 就算“我等的时候跑完的”，排队的起来了又完了也不会漏。

顺带：`list` 首行给池子（一次 `collect` 喂两个消费者，扫两遍会自相矛盾），
`spawn`/`wait` 的返回都带上 `池子：N/M 在跑 · K 排队`；TUI 状态栏显示 `N running · M queued`；
TUI 的 `/task <prompt>` 改走同一条 `enqueue()`（否则“上限”是假的）。

验证：新增 5 条（排队不失败 / 让出槽位自动起 / 排队中的 `wait id` 跟到底 / `wait` 任意一条 /
空池报错）；`cargo test --lib` 599 全绿。顺手把一个**本来就偶发**的用例
（`a_held_lease_means_the_task_is_still_running`：同进程 fork 期间子进程短暂持有那份 OFD 的锁，
HEAD 上并行跑约 1/3 失败）从“立刻断言”改成轮询 1s。

## 2026-12-05（六）（重做数据根：作用域根（写）+ 全局根（兜底），会话跟项目走）

上一版把“`<cwd>/.pie` 存在即数据根”收紧成“必须有 config.toml/extensions”——**方向反了**。
用户要的是：**按顺序找、前者覆盖后者**，而且**会话跟着 workspace 走**。

现在的模型（`Storage { root, global }`）：

- **全局根** `= PIE_HOME → ~/.pie`（`config::global_dir`）：`config.toml` / `memory.md` 的兜底、全局记忆；
- **作用域根**（写落点 + 第一顺位，`config::scope_dir`）：`PIE_HOME` 给了 → 单根；cwd 在 workspace
  （`project_root_markers` 默认 `.git`，或 `-w`）里 → **`<ws>/.pie`**（没有就建，**不看 cwd**）；
  否则 `<cwd>/.pie` **存在**才用；否则 → 全局根；
- **查找一律“先找到先用”（不合并）**，顺序 = `lookup_roots()`：`config.toml` / `memory.md` /
  `-s <纯名字>` / `-r`；`extensions/` 是**两处都扫、同名以作用域根为准**（bin 撞名跳过、wasm 同名去重）；
- `sessions/` / `files/` / `envs/` / `hub.db` 全跟作用域根 —— 仓库任意子目录跑 pie 都是同一份历史、
  同一块黑板（`hub.db` 从 `cwd` 改成作用域根）；`pie sessions` 两处都列（同名以作用域根为准）；
- `workspace` 是配置算出来的、配置又得先知道存储位置 → `Storage::from_env` 先用默认 markers 猜，
  `Config` 定了 workspace 再 `resync_scope` 纠正（`-w`、SDK 的 `at`/`load` 都走这条）；`/cd` **不**换根；
- `pie setup`：目录建在作用域根，但 `config.toml` / `memory.md` **只在两处都没有时补全局那份**
  （否则仓库里一份默认模板会把 `~/.pie` 的真配置挡住 —— “先找到先用”是短路）。

验证：单测 2 条（`scope_root_prefers_workspace_then_existing_cwd_pie`、`find_session_dir_prefers_scope_then_global`）
+ 手工端到端（隔离 HOME）：仓库里 `pie -s fresh` → `<repo>/.pie/sessions/fresh`；
`pie -s old`（只在 `~/.pie`）→ warn「不在作用域根…用了 ~/.pie/…」并在那儿打开；
普通目录有 `.pie` 用它；裸目录不建 `.pie`、用全局。

`cargo test` 全绿（lib 590 / bin 7 / doctest）。

## 2026-12-05（六）（数据根被 `<cwd>/.pie/hub.db` 劫持：`-s` 找不到会话）

用户报的：`pie -s <会话 id>` 找不到会话 —— 因为它从 `./.pie` 里找，而会话在 `~/.pie/sessions/`。

根因：`board` 把 `hub.db` 放进 `<cwd>/.pie/`，而数据根的判据是「`<cwd>/.pie` **存在**就用它」。
于是一个只在里面丢了个 `hub.db` 的目录，把整个数据根从 `~/.pie` 换成了 `./.pie` ——
会话、配置、记忆全跟着换了套。更糟的是 `-s` 对“找不到”的处置是**新建**：用户以为恢复了，
其实开了个空会话（仓库 `.pie/sessions/chat-…/session.jsonl` 里就躺着这么一条：只有 system）。

两处一起改：

1. **数据根判据改成“用户的明确意图”**：`<cwd>/.pie` 里有 `config.toml` 或 `extensions/` 才算。
   `sessions/` / `memory.md` / `hub.db` **都不算** —— 这些跑一次就会自己长出来（
   `ensure_global_memory` 写 `memory.md`；一次解析错的 `-s` 就建出 `sessions/<空会话>`）。
   拿“跑出来的痕迹”当记号，等于让 bug 自己证明自己是配置。
2. **按名字找会话时多搜几个根**（`config::find_session_dir` / `other_roots`）：
   `-s <纯名字>` 在当前根没有 → 依次看 `~/.pie` / `<cwd>/.pie`，命中就 warn 一句
   「会话 X 不在当前数据根（…）里，用了 …」；`-r` 同理（当前根没历史 → 看别的根）。

顺手清掉仓库里那两个由这个 bug 生出来的东西（空的 `sessions/chat-…` 和 `memory.md`；`hub.db` 留着）。

验证：单测 2 条（`a_bare_pie_dir_is_not_a_data_root`、`find_session_dir_falls_back_to_other_roots`）+
手工端到端：隔离 `HOME`，在带 `config.toml` 的 `./.pie` 里 `pie -s sess-x` → 打出
「不在当前数据根…用了 /tmp/…/home/.pie/sessions/sess-x」，会话确实在那儿打开并落盘。

`cargo test --lib` **590 全绿**。

## 2026-12-05（六）（`/task` 的两个真 bug：模型视图换不上 + 代码表没有 status）

用户按 `/task` 看到的是：

```
（现在没有在跑的 task）
（模型视图渲染中…；先给代码表）
```

两个问题叠在一起：

1. **模型结果永远换不上面板**。`apply_task_view` 用「当前 body 是不是 `PanelBody::Rendered`」来决定
   要不要刷新——可第一次按下 `/task` 时还没有模型结果，面板是 `Lines`（代码兜底），于是结果到了
   也被跳过，屏幕一直停在「渲染中…」。改成显式的 `info_panel_is_tasks: bool`（`/task` 设为 true，
   `/task all` / `/task info` 为 false，面板关掉时清位）。
2. **代码兜底看不到进度**。以前 `status.<id>` 只有模型视图会呈现，模型慢/失败时就什么都看不到。
   现在 `snapshot_rows` 多一路参数 `statuses`：有人写过 `status.*` 就多一列（`solution 2/4` 这种，
   压成一格、超 16 字符截断、没写的行给 `—`；谁都没写就**不加那一列**）。
   → `/task` 不再依赖模型调用就能看到“到哪一步了”。

另外顺手：`/task` 自己渲染时也读一次黑板（一次 open-close，毫秒级）。

测试 +2：`task_view_result_replaces_the_code_fallback`（第一次按下的 `Lines` → 结果到 → `Rendered`）、
`snapshot_shows_the_status_column_when_present`（有 status 才加列 / 压格 / 缺值给 `—`）。

`cargo test --lib` **588 全绿**。

## 2026-12-05（六）（修：redb 不支持多进程共享句柄 —— 10 个 subagent 里 4 个写不进黑板）

实测暴露的真 bug。造了 10 个 subagent 并行跑 4 阶段管线、每阶段 `board put` 一次，结果
**只有 6 条 `status.*` 写进去**。原因在 `board` 的 tool 结果里：

```
[工具错误] 打开 hub /…/.pie/hub.db 失败: Database already open. Cannot acquire lock.
```

`db.rs` 的旧注释写着“官方声明支持多进程访问（含多写者）”——**那是错的**：redb 5 的
`Database` 一打开就持有整文件的排他锁，直到 `drop`（见 redb 文档 “Dropping the Database …
the file lock is released”）。而旧的 `db::open` 还**按路径缓存 `Arc<Database>`**，于是
哪个进程先开过，就占着锁直到进程退出 —— 后来的进程一次都拿不到。

修法：**不缓存**，一次工具调用 = 一次开-用-关（`db::open` 返回 `Database`，函数末尾 drop），
遇到 `Database already open` 短重试（40 × 25ms，约 1s）。语义仍是单写者（redb 的模型），
但持锁窗口从“进程生命周期”降到毫秒级。

验证：6 个并发 `pie` 各自 `board put` → **6/6 成功，seq 1..6 连续**（`/tmp/hubtest` 隔离库）。
测试把 `two_db_handles_open_at_once_both_commit`（断言两个句柄能同时开，是错的前提）换成
`opening_waits_for_a_concurrent_holder_to_finish`（另一个持有者 100ms 后放手 → 这边重试后拿到）。

文档同步：`db.rs` / `hub/mod.rs` 模块头、`docs/hub.md §2`、`MEMORY.md` 都把“支持多进程共享”
改准，并写清“绝不能缓存句柄”的理由。

`cargo test --lib` **586 全绿**（连跑 3 次稳定）。

## 2026-12-05（六）（`time` 列改成“一共花了多久”）

用户点出来的：`/task` / `task list` 的 `time` 一直涨 —— 一小时前跑完的显示 `1.0h`。因为它是
`now - started`，而**已结束的 task 不该再涨**。

改成：
- 内存句柄：`Handle.ended: Arc<Mutex<Option<Instant>>>`，在 watcher 观测到子进程退出时、以及
  `cancel` / `cancel all` 标记取消时记下 → `time = ended - started`（定住）；还在跑的才是 `now - started`；
- 磁盘恢复：结束时刻取 `session.jsonl` 的 **mtime**（子进程最后一次写轨迹 ≈ 退出那一刻）→
  `time = mtime - started`；拿不到 mtime 才退回 `now - started`。

所以现在：跑着 → 一直涨（正常）；跑完 → 定住（`42s` / `1m` / `2.6h`）。

测试：`duration_freezes_for_finished_tasks`（started = 5 分钟前、mtime = 4 分钟前 → 显示 `1m`，
**不是** `5m`）。`cargo test --lib` **586 全绿**。

## 2026-12-05（六）（`/task` 只列在跑的 + 模型渲染的表格，格式住 `SYSTEM.md`）

两件一起做，因为它们是同一个判断的两面：**热键归代码、呈现归模型**。

1. **`/task` 只列还在跑的**（`/task all` 看全部）——监控要看的是“现在”，历史进 `task list`。
2. **表格可以由模型渲染**：`/task` 派一个**独立子进程**把数据排成 markdown，面板用
   `tui-markdown` 渲染（表格按终端宽度折列，列宽/对齐都不用约定）。好处是加一列 = 改
   `SYSTEM.md`，pie 零改动；而且它不占主 agent 的回合，**回合跑着的时候照样能按**。

三个工程决定，都是踩出来的：

- **事实由 pie 先算好**（`rows_json`：`id/state/time/task/status.<id>`），模型只排版。
  第一版让子进程自己判断“还活着吗”，它需要一个 `flock(1)` —— **macOS 上根本没有这个命令**，
  实测把在跑的 task 判成没在跑。存活只能靠 `.running` 的租约锁（`File::lock`），那是宿主的事。
- 于是子进程 **`--tools ""`**：纯排版，零工具，也就没有任何副作用面。
- **stale-while-revalidate**：TTL 10s，过期时先画旧表、后台再刷新（`UiEvent::TaskView` 回填，
  `inflight` 挡住连按）；`R` 强刷；45s 超时连进程组一起杀。失败时保留上次结果，
  从没有过就退回代码表——`/task` 不能在最需要的时候空屏。

面板因此支持两种 body：`PanelBody::Lines`（代码表，`/task all` / `info`）与
`PanelBody::Rendered`（markdown，模型视图）；迟到的模型结果只会替换后者，不会挤掉 `/task all`。

测试 +3：`task_lists_only_running_by_default`（真实 `.running` 租约）、
`task_view_result_replaces_the_panel`（结果回填 / `inflight` 清位）、
`task_command_opens_the_info_panel`（改成断言摊平后的文本）。另外 `view_render` 在测试里默认关掉
（否则会去跑测试自己的可执行文件）。

端到端验过：手搭一份 `SYSTEM.md` + rows JSON，跑真 `pie --mode json --tools ""`，
产出正是约定的那张表（`| id | state | time | stage | try |`）。

验证：`cargo test --lib` **585 全绿**；fmt 干净；clippy 无新增；`--features wasm,repl` 通过。

## 2026-12-05（六）（删掉 `announce`：黑板加 `seq` 就够，事件流没有消费者）

`hub` 曾经是四件：`board` / `announce` / `mail` / `task`。`announce` 是 append-only 的事件流
（自增序号 + 每 agent 一个 `cursor`），设计上抄“邮件列表的 digest”。问题是：

- **没有任何消费者**：它和 `board` 一样是 pull 的，agent 不记得去读就永远看不到；
- 它折叠时那句「还有 N 条（用 board 取完整事实）」**是假的** —— 折叠的条目只在 `announce`
  表里，而工具没有回看它们的路径（表从此只增不减，等于付了存储费却没人能读）；
- 工具面上多一个和 `board` / `mail` 长得很像的东西，模型每次要选。

于是按“**没有消费者的原语是负债**”砍掉它，把它的唯一不可替代能力（“我漏了什么”）搬进 `board`：

- 每条写入（**含 upsert 同 key**）从 `meta['board_seq']` 取一个单调 `seq`，存进条目 JSON；
- `put` 回 `ok: <key> (#7)`；`list since=<上次的 seq>` 只回比它更新的条目，首行给新水位
  `[2 条新条目 · 现在到 #9]`，追上了就说「没有比 #7 更新的条目」；
- **水位由调用方自己记**（pie 不替你存“读到哪了”：一个 agent 一个游标，或编排层一份全局的，
  那属于调度层的账）；
- `db.rs` 只剩两张表（`board` / `meta`）；老库里的 `announce` / `cursor` 表不读不写。

`hub` 组因此从四件变三件（`board` / `mail` / `task`），`--tools "core,hub"` 从八个变七个。

测试：删 `announce_reads_only_new_and_advances_cursor`，加
`board_list_since_reports_what_changed`（写入序号 / `since` 过滤 / 追上后的提示 / upsert 也算变化）；
`tools_from_spec_selects_and_restricts` 的 `hub` 与 `core,hub` 断言跟着改。

验证：`cargo test --lib` **583 全绿**；fmt 干净；`--features wasm,repl` 通过。

## 2026-12-05（六）（`wait` / `status` 对齐：同一份内容，一个等一个不等）

没有把两个 action 合并（阻塞与不阻塞是两种保证；而且 `timeout_seconds = 0` 在本仓库是
“不限时”， 合并必然要拿它同时表达“不等待”，一个值两个含义）。做的是把**内容对齐**：

1. **`wait` 超时/在跑时带进度**：以前只说“还在跑（等满 Ns）：先用 task list 看”（那个建议是错的，
   list 只有一行摘要）。现在附 `progress_of()` —— 拿这一句就能判断“继续等还是 cancel”。
2. **`status` 对已结束的 task 给最终答复 + usage**：以前只读轨迹尾巴（“这个 task 怎么样了”答不上）。
   答复限 20 行 / 1200 字，并告诉人全文在哪个 `session.jsonl`。TUI 的 `/task info` 再加一道
   30 行上限（面板没滚动条，会把消息流挤没）。
3. **常驻 agent 的 `wait` = 等“下一轮回答”**（这是真缺口：`send` 之后父没干净的拿回复方式）。
   基线 = 调用那一刻轨迹里最后一条 assistant 的 entry id；有新 assistant 就返回它 + usage；
   超时回“现在 idle（带进度）”；进程没了直接说清（判活只看租约）。
   默认 **600s**（`RESIDENT_WAIT_SECS`）—— 它等的是“一次变化”，而 idle 的常驻 agent 永远不会自己动，
   不限时会把调用方挂到死。`once` 仍然默认不限时。

测试改为行为级：`wait_on_a_resident_returns_the_next_reply`（100ms 后它答一轮 → 拿到新回答，
不拿旧的）、`wait_on_an_idle_resident_times_out_with_progress`、`wait_on_a_dead_resident_says_so`、
`status_of_a_finished_task_includes_the_answer`、`clip_block_cuts_long_answers_and_points_at_the_file`；
`wait_with_a_limit_reports_still_running` 加了“带 status 提示”的断言。

验证：`cargo test --lib` **583 全绿**；`--bin pie` 7 全绿；fmt 干净。

## 2026-12-05（六）（压缩后水位作废：修“手动 `/compact` 完，下一句又来一次”）

用户报的现场：`compaction = false` 时上下文超限报错 → 关 pie、改配置开压缩 → 重启 → 手动 `/compact`
成功 → 输入“继续”，**又压缩了一次**（`水位 919917 超软阈值 736460 → 压缩（tools=0, turns=1）`）。

根因：水位是**服务端上报的 `usage.prompt_tokens`**，而压缩只是“换表示”（原文落盘 + 指针/摘要），
**服务器那个数不会跟着变小**。所以手动压完之后，下一次请求前的检查仍然拿旧数字判水位 →
立刻再压一次（而且这次压的是“刚被你那句话变成已完成”的那一轮，很冤）。

修法：`Session.watermark_stale`。

- **置位**：任何一次**真压了东西**的压缩（工具级/轮次级计数非 0）—— 手动 `/compact`、
  自动压缩（请求前/请求后两条路）、超限强压，都走同一个判定；`/clear` 归档窗口后也置位。
- **判定时**：`maybe_compact_tracked` 看到它是 `true` 就把水位当“没有上报”（等同首次请求前的行为）。
- **清位**：一次真上报（`usage.record` 之后）就清 —— 那时压缩后的尺寸已经体现在新数字里。
- **`-r` 回来也要判**：载入时扫日志，若「压缩」条目晚于「最后一次用量上报」→ 直接置位
  （否则 resume 一个刚压过的会话，第一条消息就会再压一次）。

代价：压缩后到下一次真实上报之间，自动压缩暂时不判水位。真压不动了（上下文还是超）也不会卡住 ——
请求会 400，那条已有的“超限 → 无视水位强压 → 重试”路径接手。

测试 +2：`manual_compact_invalidates_the_watermark`（压完 → 再加一轮 → 不再压；新上报后恢复判断）、
`load_marks_the_watermark_stale_when_a_compaction_came_last`（`-r` 的同一件事）。

验证：`cargo test --lib` **579 全绿**。

## 2026-12-05（六）（`task` 支持常驻 subagent：`mode=resident` + `task send`）

`task` 原来只会“派出去、等回来”（`once`）。现在也能派一个**不退出**的：

```jsonc
{"action":"spawn","prompt":"盯一下 t-0013","mode":"resident","tools":"core,mail"}
{"action":"send","id":"t-1","text":"别改 tests，只补边界"}
```

- **`pie --resident`**：跑完首轮不退出，循环等 `inbox` 消息（`Session::next_inbox`：内存队列 +
  `inbox.jsonl` 增量，50ms 一轮）。消息在回合边界读入、当成新一轮的**输入**交给 `aturn`，
  所以对模型来说和“人又打了一句话”没区别。输出不进 stdout，每轮回答落 `session.jsonl`
  （订阅方用 `/tab task:<id>` 或 tail）——**常驻不需要任何新协议**。
- **`task send`**：投到目标会话的 `inbox.jsonl`（与 `mail` 同一个底层 `deliver_to_file`）。
  TUI 里是 `/task send <id> <text>`（不花模型调用）。
- **`wait` 对 `resident` 直接报错**（它不会自己退出）：看进度用 `status` / `follow`，停用 `cancel`。
- **账本多了三项**：`custom{runtime}` 现在由子进程自己写 `mode` / `prompt` / `tools`
  （启动时经环境变量带下来，父不写子目录）。所以父重启后 `task list` 能显示
  **谁在干什么**（新增第五列 `what`，多行 prompt 压成一行、超长按字符边界截到 48 字）。
  `prompt` 存**完整**，`/task info` 里给 200 字。

⚠ **踩到的坑（严重）**：常驻循环里“等不到消息”原本走 `continue` 而没清空 `input`，
于是**上一轮的 prompt 被当成新输入反复重跑** —— 实测 12 秒烧了 20+ 次模型调用。
现在收成 `next_resident_input(&mut input, got)`，并有回归测试
`resident_timeout_clears_the_previous_input` 钉住那个不变量。

测试 +3：`resident_mode_adds_the_flag`（命令里多 `--resident`）、`wait_refuses_a_resident_agent`、
`send_appends_to_the_target_inbox`、`list_shows_the_prompt_summary`、
`next_inbox_returns_text_without_touching_history`（常驻模式的输入不直接进历史）。

验证：`cargo test --lib` **577 全绿**、`cargo test --bin pie` 全绿；fmt 干净；`--features wasm,repl` 通过；
并且用真 `pie --resident` 跑了一次端到端：首轮 → 等 → 追加一行 `inbox.jsonl` → 第二轮作为新回合执行
（各只发生一次）。

## 2026-12-05（六）（`task` 的账本落到子会话目录：父重启后照样能管）

之前 `list` / `wait` / `cancel` 全看父进程的**内存句柄表** —— `-r` 回来就全空了（子进程还活着，
但父手上没有 pid）。现在账本就是**子会话目录本身**：

- 子进程启动时（`-s` 会话模式）由 `Session::announce_running` 写 `custom{runtime}`（pid / started）
  并**持有** `<会话目录>/.running` 的独占锁（std 的 `File::lock`，跨平台零依赖）；
- `task` 的四个 action 在句柄缺失时扫 `children/*/` 恢复：pid 从 `custom{runtime}` 读、
  **判活只看 `.running` 的锁**（`TryLockError::WouldBlock` = 有人持 = 活着）、
  `wait` 的结果从 `session.jsonl` 的最后一条 assistant 读回来（不依赖父的管道）；
- `cancel` 在恢复路径下**先判活再杀**（pid 会被系统复用，误杀无辜进程比"没杀成"糟得多）；
- `spawn` 拒绝同名（以前会静默覆盖句柄 → 前一个进程变孤儿，`wait` 还会打到错的那个上）。

所以 `tasks/<name>.json` 那套**不存在**：目录结构上 `children/<name>/`（子会话）与
`tasks/`（父账本）合成了一个 —— 子写自己的运行时信息，父只读不写。

测试 +3：`recovers_tasks_from_disk_after_a_parent_restart`（list/status/wait/cancel 全走恢复路径）、
`a_held_lease_means_the_task_is_still_running`（锁在 = running，drop 后变 ended）、
`spawn_refuses_a_duplicate_name`。

验证：`cargo test --lib` **562 全绿**；fmt 干净；`--features wasm,repl` 通过。

## 2026-12-05（六）（`hub` 变成一个**组名**：`--tools "hub"` = board + announce + mail + task）

用户点出：`read/edit/writ/bash` 对应 `core`，那 `board/announce/mail/task` 也该有一个组名。
于是：

- `src/tools/task.rs` → `src/tools/hub/task.rs`（协作这一组住一个目录，与 `core/` 对称）；
- `tools_from_spec` 多认一个组名 **`hub`** = `board` + `announce` + `mail` + `task`；
  与 `core` 一样在 **token 级**处理（`"hub"` 不会被当成 shell 子命令），可混写：
  `"core,hub"` = 八个，`"core,mail"` = 核心四件 + 点对点，`"hub,board"` 不重复装。
- 组名与 shell 子命令白名单同时给时**以白名单为准**（更严）并 warn —— 与 `core` 同一条规则。

测试：`tools_from_spec_selects_and_restricts` 里加了 `hub`（恰好四件）与 `core,hub`（八个）两条断言。

验证：`cargo test --lib` 全绿；fmt 干净；`--features wasm,repl` 通过。

## 2026-12-05（六）（`task`：`wait` 默认不限时 + `status` 看进度）

用户点出两件：

1. **`wait` 不该有 10 分钟默认上限** —— task 本来就是长活，拦一个莫名其妙的超时只会逼人重跑。
   改成 **不给 `timeout_seconds` = 一直等**（`0` 同义，与仓库里 `timeout_seconds` 的全局约定一致）。
   超时那条路保留：给个上限就按时返回“还在跑”（**不是失败**），之后可以继续 `wait` 或 `cancel`。
2. **正在跑的 task 能不能报进度**：

   - **被动**（新增 `status` action，零配合）：读 `<子会话>/session.jsonl` 的尾巴 ——
     最后一条 assistant 的工具调用 + 它说的话（截断 500 字）。父侧随时看，不打扰子 agent；
   - **主动（结构化）**：子 agent 自己 `board put key="status.<id>" …`，监控面板
     `board list prefix="status."` 收（这要求 spawn 时把 `board` 放进 `--tools`，prompt 里约定时机）；
   - ⚠ 子 agent 用 `mail to=<父>` 汇报也可以，但父正在 `wait` 时回合被占 → 消息要等下一个
     边界才生效。所以“父看进度”首选 `status` / 黑板，不是点对点消息。

测试 +2：`progress_reads_the_last_tool_call_and_text`（轨迹尾巴解析 + 空轨迹不报错）、
`wait_with_a_limit_reports_still_running`（有限等待返回 Success + “还在跑”，随后 cancel 收尾）。

验证：`cargo test --lib` **557 全绿**；fmt 干净；`--features wasm,repl` 通过。

## 2026-12-05（六）（`task` 工具：派 subagent = 一个独立的 `pie` 子进程）

按用户点名的名字（`task`）落地。四个 action：

| action | 行为 |
| --- | --- |
| `spawn` | `pie <prompt> -s <父会话>/children/<name> --mode json`，**立刻返回 id**（不阻塞回合） |
| `list` | 手上所有 task：状态 / 耗时 / 会话目录 |
| `wait` | 等它结束（`timeout_seconds`，默认 600s，`0` = 无限），返回 answer + usage |
| `cancel` | `killpg` 整个进程组 |

- **为什么是子进程**：隔离（崩了/死循环不影响父）、能 kill、能换 `--tools` / `-w`，
  而且**不需要给 `Ctx` 塞 Pie 句柄**（那是同进程 fork 方案的门槛）。代价是递话只能走文件 ——
  正好复用 `mail` / `Pie::send` 的跨进程那条路。
- 句柄住 `SessionState` 的槽（会话级、跨回合活着）；后台任务读 stdout/stderr（不读会把管道写满、
  子进程卡死），退出后解析 `--mode json` 的那一行。
- **子进程不随父退出而死**（没有 `kill_on_drop`）：父被打断时让它跑完、自己落盘更安全。
- ⚠ **踩到的坑**：一开始用 `tools::grouped()` 设进程组，结果 `echo >&2` 的内容出现在 stdout 里
  —— `grouped` 带 `dup2(1, 2)`（把 stderr 并进 stdout，那是给 `bash` 用的）。改用
  `process_group(0)`；有测试（`failed_child_reports_stderr_tail`）钉住“stderr 走 stderr”。
- 与 hub 三件一样属**可选集**：`--tools "core,mail,task"` 点名才装（`tools_from_spec` 的
  `HUB` 名单改名 `EXTRAS` 并加了 `task`）。
- 测试 4 条：spawn→wait→list 往返、失败带 stderr 尾巴、未知 id 只是失败不 panic、`cancel` 真杀进程组。

验证：`cargo test --lib` **555 全绿**；fmt 干净；`--features wasm,repl` 通过。

## 2026-12-05（六）（`send` 跨进程回退；白板 = `status.*` 前缀）

### `Pie::send` 跨进程回退

之前 `send` 只认**进程内**活着的收件人（`inbox::lookup` 失败就报错）。现在：

- 进程内有 → 内存队列（原路，返回收件箱 id）；
- 进程内没有、但**会话目录存在** → 追加到它的 `<会话目录>/inbox.jsonl`（与 `mail` 工具
  **同一个格式**），返回 `0` = “已投递、无 id”；只承载正文（`system` 并进同一段文本）。
- 入方向本来就是通的（`drain_inbox_file`），所以 `send` 现在是**双向跨进程**。
- `inbox::deliver_to_file` 是这份投递的**单一实现**：`Pie::send` 的跨进程回退与 `mail` 工具
  都走它（格式只可能有一份）。

### 白板：`status.*`

不新增工具：白板就是黑板的一个前缀约定（`board list prefix="status."`，`prefix` 与 `tags`
可叠加）。形状（哪些字段、多久刷一次）属于编排层；pie 只提供“按前缀取”。

测试：`send_falls_back_to_inbox_file_for_other_processes`、`deliver_to_file_*` ×2、
`board_list_filters_by_prefix`。

验证：`cargo test --lib` 动态全绿；fmt 干净；`--features wasm,repl` 通过。

## 2026-12-05（六）（`hub` 闭环：`drain_inbox` 读 `inbox.jsonl`）

上一版 `mail` 只有投递这一半（写 `<会话目录>/inbox.jsonl`），没有消费端。补上：

- `Session::drain_inbox` 在 drain 完**内存**收件箱后，再读一次 `<会话目录>/inbox.jsonl` 的
  新增量（`Session::drain_inbox_file`）—— 每步开头生效，变成一条**带 `source` 的 user 消息**，
  与 `Pie::send` 那条路**同一套语义**（agent 之间的话不计轮次、不取标题）。
- **只消费以 `\n` 结尾的完整行**：写方 `O_APPEND` 单次写入是原子的，但读方可能赶在一次写的
  中途（跨进程没有锁）→ 半行留着下次再读。
- 进度记在 `<会话目录>/inbox.pos`（字节偏移），**消息真进了历史才推进**：pos 写失败宁可下次
  重复消费，不能丢。文件被截断/重写（pos > 文件长度）→ 从头来。
- 一行非 UTF-8 / 非 JSON / 缺 `text`：跳过 + `log::warn`，pos 照旧前进（不让一行垃圾卡住信箱）。
- 防御：一次最多读 1 MiB（`mail` 单条 ≤ 2 KiB，这里只是兜底）。
- 测试 3 条：完整行被消费 + 半行留着 + pos 不重复；垃圾行跳过；**端到端**（`mail` 写出来的
  那一行正好被 `drain_inbox_file` 读回来，`source.session` = 发送方）。

`docs/hub.md` §4.1 记了这套语义；§5 只剩两条“不在 pie 里”的事（brief 索引注入属于编排层、
ownership 不该由 pie 懂“lead”角色）。

验证：`cargo test --lib` **547 全绿**；fmt 干净；`--features wasm,repl` 通过。

## 2026-12-05（六）（`--tools "builtin"` → `"core"`；顺带修一个静默退化的坑）

用户点出：“内置”现在不止四个——hub 三件、动态加载的 bin/wasm 工具都算“内置加载的”，
`builtin` 这个词不再准确。改名：

- `--tools "core"` = 全量（核心四件 + 已加载的动态工具），语义与旧 `builtin` 完全一致；
- 旧名 `"builtin"` **仍认**，但会打一条 `warn`（“已改名为 core；请改配置”）。
  不直接删是因为：删了它就会掉进“未知名字 → shell 子命令白名单”，旧配置会静默变成
  *只允许跑 `builtin` 命令的受限 bash*——比报错难查得多。
- **顺带修了一个既有 bug**：原来 `builtin` 只在**整串**相等时短路，所以 `"builtin,board"`
  里的 `builtin` 会被当成 shell 子命令（`src/tools/hub/mod.rs` 的测试恰好因此“碰巧通过”）。
  现在 `core`/`builtin` 在 **token 级**处理，可与 hub 名字混写：`core,board` = 全量 + board；
  与白名单混写时以白名单为准（更严）并 warn。
- 绑定侧（`chat` / `batch` / `tools` 的 doc、`.pyi`、pytest）与 `docs/{sdk,python-bindings,hub}.md`
  一并改；pytest 保留一条 `"builtin"` 的兼容断言。

## 2026-12-05（六）（`hub`：跨 agent 的共享状态与通信；工具层拆成 `src/tools/` + `builtin/`）

两件事一起做：先把工具层搬家（阶段 A/C，两个独立 commit），再在上面加 `hub`。

### 搬家（纯结构，零逻辑改动）

- `src/tools.rs` → `src/tools/core.rs`、`src/bintool.rs` → `src/tools/bintool.rs`（两个 `git rename`，0 行改动）；
  `src/tools/mod.rs` 用 `pub use self::core::*` 兜住 36 个符号 ⇒ 外部 60+ 处 `crate::tools::X` 一个字不改。
  ⚠ `self::` 不能省：`core` 也是 std 的 crate 名。
- `read` / `edit` / `writ` / `bash` 各自成文件（`src/tools/core/`），跨工具共用的 BOM / 换行 /
  splice / 文件锁 / **read 快照**（`ReadMark`——read 与 edit 共用）搬进 `builtin/text.rs`。
  `core.rs` 5513 → 3496 行；测试仍住 `core` 的 `mod tests`（搬测试另作一次）。

### `hub`

- 三个工具：`board`（共享事实，**pull**，同 key 覆盖）/ `announce`（公告，append + topic 过滤 +
  cursor，合并成一句）/ `mail`（点对点，追加目标会话的 `inbox.jsonl`）。
- **存储选 redb**（不是 SQLite）：纯 Rust、零 C 依赖、单文件 ACID，官方声明支持多进程访问。
  库文件 `<cwd>/.pie/hub.db`，四张表（board / announce / cursor / meta）。
  踩到的坑：**redb 5.0 在同一进程第二次 `Database::create` 同一路径会报 `Database already open`**
  （进程内锁表，不是文件锁），而工具可以并行调用 ⇒ `db::open` 按路径缓存 `Arc<Database>`；
  跨进程交给 redb 自己的文件锁。
- **默认不装**（不是每个会话都要共享能力）：`--tools "builtin,board"` 点名才加；`tools_from_spec`
  里多加一个 `HUB` 名单（不进 `BUILTINS`，所以 `"read,edit,writ,bash"` 的语义与测试断言都不变）。
- 上限：value ≤ 4 KiB、公告一次回 5 条 / 400 字、邮件正文 ≤ 2 KiB（`O_APPEND` 原子写入的前提）。
- **不做「聊天室」**：广播会把每个 agent 的上下文灌满，而且互相模仿会让产出趋同——共享信息用
  “事实 + 按需读”，不用“消息 + 全量推”。
- 测试 8 条（upsert / 两写者不丢 / 两句柄交替提交 / topic 过滤 + cursor 推进 / mail 一行 JSON /
  未知收件人 / 超长 value / 按需开启）。
- **未做**：`drain_inbox` 读 `inbox.jsonl`（所以 `mail` 只有投递那一半）、`brief()` 的“板上有 N 条”
  索引注入、namespace 所有权。详见 `docs/hub.md §5`。

验证：`cargo test --lib` **544 全绿**；`cargo build` 零警告；`--features wasm,repl` 通过；fmt 干净。

## 2026-12-04（五）（`/clear` 提示写错了目录：窗口块早就跟着会话走了）

用户看到 `/clear` 之后那句「文件在 `~/.pie/windows/`」当场质疑。**代码是对的**：`Storage::store(Window)`
从「会话 = 目录」那次重构起就落在 `<会话目录>/windows/`（`s.path.join("windows")`，测试也一直这么断言），
坏的是**文案**——它照抄了重构前的全局路径。

- 提示改成用真实目录：`已切换新窗口（现有 N 个历史窗口块，原文在 <会话目录>/windows/，可经指针回查）`
  （`s.path.join("windows")`，不写死任何前缀）；测试加断言钉住「提示里必须是会话目录、不能出现 `.pie/windows`」。
- 顺带把同一处错误事实改准：`Session::clear_window` / `context::compact_session` 的文档注释、
  Python 绑定的 `clear_window` 注释、`tui/app.rs` 那条测试的注释。（`docs/python-legacy.md` 与
  本文件里的旧条目是历史记录，不动。）

## 2026-12-04（五）（TUI 提示消息瘦身：消息流只放「发生过的事」）

用户问「有哪些提示消息其实没必要」，逐条过了一遍清单后清掉/挪走这些：

- **删**：`已请求停止…`（状态栏已经是 `Activity::Stopping` 带计时，收尾还有一条「已停止」——
  同一件事说三遍）；`已停止本回合（历史里留了一条终止记录）` 削成 `已停止`（括号里是内部实现）。
- **挪到 toast**（右下角浮 3s）：`回合进行中…` 这一族（回车被挡 + `with_session*` 的
  `回合进行中，{what} 稍后再试`）。同时 palette 在 `busy` 时**不再列出**会撞会话锁的命令
  （`/status` `/model` `/thinking` `/compact` `/clear` `/cd` `/save` `/reset`），省得选了又被拒。
- **挪到面板**：`/help` 不再把一大段帮助正文塞进消息流 —— 改成把输入框变成 `/`（面板自然列出
  全部命令 + 说明，↑/↓ 翻、Tab 补全、Esc 收），底部一行脚注留给非 `/` 的入口
  （`@path` / `!cmd` / `!!cmd` / Esc / Ctrl+G）。`@` 补全的降级（目录太大 / 索引失败 / 正在扫）
  也从启动时的两条消息挪成 `@` 面板底部一行。
- **降级成诊断**（新 `log::Kind::Debug` + `log::debug`）：工具附件契约类 7 条（`attachments 里的 X
  不是文件 / 扩展名不认识 / 条目没有 path / purpose 不认识 / purpose=off 不投递 …`）、历史修复记账
  两条（`本地记账消息…已处理`、`重试：历史里没有用户输入`）。判据：用户不能据此做任何事，读者
  只有写工具/改核心的人。**TUI 里永不画**；要看得 `PIE_DEBUG=1` 且用非 TUI 形态跑。
- **统一前缀**：所有 `log::warn` 正文里的 `[warn] ` 去掉（stderr 时代的残留，消息流里那一行本身
  就是告警）；来源标记（`[扩展]` / `[wasm]` / `[文件补全]`）保留。
- 剪贴板那条「已插入图片路径（回车即 read 它）」只提示一次（路径本来就在输入框里）。
- 测试：`log::tests::…`（`debug` 不进 sink）、`palette::tests::matches_hides_lock_needing_commands_while_busy`、
  `app::tests::help_opens_the_panel_instead_of_writing_a_message`、`app::tests::stopping_does_not_write_a_stream_line`、
  `files_index_event_installs_the_index`（改成看面板脚注）。`cargo test --lib` **536 绿** / `--features wasm` **546** / `--features repl` **580**。

## 2026-12-04（五）（`read` 改流式（内存 O(窗口)）；`edit` 修 CRLF / BOM）

用户点了 review 出来的三件事里的两件（第三件——原子写——只记录不做，见文末）。参照实现是 `../pi`。

- **`read` 不再把整份文件读进内存**（`TextScan`，`src/tools.rs`）：逐块读 64 KiB，**只留窗口里的行**、
  边扫边数行数（`total` 仍精确）、顺手把整份字节喂进 sha256（`edit` 的快照用它判断"文件变没变"）。
  - 内存 = O(窗口)；任何一行都不整行驻留（窗口外的行只计字节/行数；超预算的行切出前 `max_bytes`
    字节后跳过）；UTF-8 增量校验（跨块被劈开的多字节字符留到下一块），口径与 `read_to_string` 一致。
  - `total` 保持精确 = 扫到 EOF，这是刻意取舍（与 pi 的 `selectLinesFromStream` 一样）。
  - 对拍：`read_streaming_matches_the_whole_file_algorithm`（14 种内容形状 × 5 组 offset/limit/预算，
    与"整份进内存"的旧算法比 `total` / 行区间 / 行内切 / 整份 hash）+ `read_survives_a_multibyte_char_split_across_chunks`。
- **`edit` 修 CRLF 与 BOM**（真 bug）：
  - 现象：`read` 用 `lines()` 显示，CRLF 在模型眼里就是 LF，模型照抄的 `oldText` 里只有 `\n` ——
    而 `edit` 拿它去匹配**带 `\r\n` 的原文** → **跨行锚点在 CRLF 文件上 100% 找不到**，报错里贴的 diff
    还两行看起来一模一样。而我们自己的工具描述正在教模型「多带几行上下文」。
  - 现在：匹配一律在**LF 归一化文本**上做；写回时 `splice_text` 把偏移映回原文、`new` 里的 `\n` 换成
    **匹配处那一行自己的**行尾 —— 没动到的行保持原样，混行尾文件不会被洗成全 LF。
  - BOM：匹配前剥掉（模型看不见它，也就抄不出来）、写回时原样加回 —— 第一行终于能改。
  - 什么都没匹配上时，CRLF 文件会多一句「按 LF 写 `oldText` 就行，写回会保留行尾」。
  - 测试：`edit_matches_lf_anchors_in_a_crlf_file_and_keeps_crlf`、`edit_keeps_the_bom_and_can_touch_the_first_line`。
- **没做（记录）**：`edit` / `writ` 仍是 `std::fs::write`（就地截断重写，写到一半崩就留半截文件）。
  方案已定：同目录临时件 + `sync_all` + `rename`；跨进程并行写只有"rename 前重读比对"（CAS）能兜住，
  `flock`/原子写都不解决丢更新。记在 `MEMORY.md` 的待办里。
- `cargo test --lib` **533 绿** / `--features wasm` **543** / `--features repl` **577**；fmt 干净、clippy 无新增。

## 2026-12-04（五）（`[tui] histsize`：输入历史上限可配，默认 65536）

用户点名：「给 `[tui]` 加一个 histsize，默认值为 65536」。

- 新配置键 `[tui] histsize`（默认 **65536**，`0` = 不留历史），`pie setup` 生成的配置里也会写出来。
- 它管的是**输入历史**（`↑` / `PgUp` 往旧翻的那串）：既是 `-r` 回填的上限（`Input::seed_history`），
  也是本会话新敲的上限（回车提交那条路以前**完全没夹**，`take()` 会一直 Push）。超了丢最旧的。
- 落地：`Input` 多了 `history_cap` 字段 + `Input::with_history_size(cap)`（`Input::new()` 保留 =
  `DEFAULT_HISTORY_CAP` 65536，测试与默认路径都走它），`App::new` 按 `session.config.tui.histsize` 建。
- 测试：`config::tests::tui_histsize_is_configurable_and_rendered`（解析 / 默认 / 写回）、
  `tui::input::tests::seed_history_dedupes_drops_blanks_and_caps` 扩成三种口径（小上限丢最旧、
  `0` = 不留、回车提交也受上限约束）。`cargo test --lib` **529 绿**、`--features repl` **573**。

## 2026-12-04（五）（review 修的两处：`brief()` 中文 panic、过期文档里的 `context gc`）

用户让「review 一下 src/」。除了这份记录，查出来的东西按严重度排过（P1 真崩 / P2 文档与代码不一致 /
P3 小问题），这一条只落**当场修掉**的部分：

- **P1 真 panic**：`LlmError::brief()` 里 `s.truncate(240)` 是**按字节**切 —— `one_line` 只保证
  ≤240 **字符**（中文可到 720 字节），所以重试日志碰上一段中文报错正文就可能正好切在字中间
  （`assertion failed: self.is_char_boundary`）。而 `brief()` 就在 `with_retry` 的日志里 →
  一次失败请求 + 一条中文错误就能把这一轮带崩。修法：删掉那行（长度上限 `one_line` 里已经按
  chars 收过）。回归测试 `llm::tests::error_brief_survives_non_ascii_text`（纯中文 / 混合 / 纯 ASCII）。
- **P2 动态工具的 `timeout_seconds` 取参太窄**：只认 JSON 整数，模型把 `30` 发成 `30.0`（或写成
  `"30"`）会被**静默忽略**、退回 120s —— 内置工具那边 serde 会直接报「参数解析失败」（模型看得见），
  两边反应不一致。现在 `take_timeout_param` 认「值为整数的浮点」和纯数字字符串，其余告警
  （`log::warn`）后按缺省。测试 `tools::tests::timeout_param_accepts_float_and_string_forms`。
- **P2 过期文档**：`src/cli.rs` 的模块头、`src/context.rs` 的模块头/注释、`src/session.rs` 两处注释、
  `docs/internals.md` 的子命令清单等仍在说 `pie context info|verify|gc` / `pie files gc` —— 这些子命令
  **早就退场了**（`docs/session-state.md §6`：引用追踪被目录边界替代）。连同「落盘件被 gc 收走」这类
  错误的失败原因一起改准，并明确写出**现状**：`context/` / `windows/` 的原文只涨不减、没有回收路径
  （要清只能手工删目录）。`MEMORY.md` 那条「`-s <外部路径>` 不进 gc 统计」的待办也换成了这条现状。
- 没动的 P3（留给以后）：`read` / `edit` 仍整份 `read_to_string`（大文件 OOM，根修是流式上限）；
  TUI 滚动偏移是 `u16`（>65535 显示行的会话滚不到最顶）；`ohos::net` 的 `getsockopt` shim 写
  `*optval` 前没校验 `*optlen >= 4`。

## 2026-12-04（五）（超时成了公开参数 `timeout_seconds`；注入统一成「参数默认值」）

用户拍板两条：① bash / repl 的 `timeout` 参数改名 `timeout_seconds`，bin / wasm 也加同一个参数
（默认 120s），**私有 `_timeout` 移除**；② `[tools.<name>]` 的注入统一 —— 所有工具（内置 / bin / wasm）
都能用配置给参数一个默认值。

- **一个参数名，四个执行器**：`timeout_seconds`（秒，`0` = 不限时）。优先级只剩两档：参数（模型给的 /
  配置注入的默认值）> 工具自报的 manifest `timeout_seconds` > 120s。
- **动态工具的 `timeout_seconds` 由宿主加进 schema**（`with_timeout_param`）：模型能看见、能显式给；
  调用前宿主从 `args` 里**摘掉**（`take_timeout_param`），工具收不到 —— 超时是 executor 的事。
  因此它是动态工具的**保留参数名**（工具自己声明同名的会被这层盖掉）。
- **注入 = 参数默认值**（`inject_arg_defaults`）：`[tools.<name>]` 的键按参数名注入 `args`，模型显式
  给的优先；**只注入 schema 里真有的参数**（写错键名不会悄悄变成参数）。`_` 开头的私有参数照旧：
  不进 schema、但一律注入（内置工具用私有字段接：`_max_lines` / `_allow_cmds` / `_python` …）。
  动态工具的 `_` 键注入后会被摘掉（等于没写）—— 它们的站点配置走载荷里的 `config`。
- 于是 `[tools.read] limit = 500` 这种**以前写了等于没写**的配置现在生效了（`limit` 是 read 的公开参数）。
- 旧键 `_timeout` / `_timeout_seconds` **不再生效**（不静默：命中一次 `log::warn` 提示改成 `timeout_seconds`）。
- 连带：`examples/wasm-safe-bash` 删掉自己的 `timeout` 参数（宿主统一管）；`docs/tool-contract.md`
  §2.4 / §7.4 重写（超时优先级 + 注入的两条路）；`README` / `MEMORY` / `docs/repl-tool.md` 同步。
- 测试：`inject_defaults_treats_schema_params_and_private_keys_alike`、
  `bash_timeout_seconds_can_come_from_config`（真跑 2s 命令被 1s 配置杀掉）、
  `bintool::tests::timeout_seconds_is_a_host_param_that_never_reaches_the_tool`（schema 里有、
  args 里被摘掉、配置盖 manifest、旧键只告警）。`cargo test --lib` **526** / `--features wasm` **536** /
  `--features repl` **570** 全绿。

## 2026-12-04（五）（工具超时统一：配置键就叫 `_timeout`，四档一个算法、`0` 一个含义）

用户点名：「我其实想把工具的 `_timeout_seconds` 统一成 `_timeout`」—— 从此**超时只有一个配置键**。

- **来源四档，顺序固定**（`tools::effective_timeout(param, configured, manifest)`，一处解析）：调用参数
  `timeout`（内置工具的公开参数）> `[tools.<name>] _timeout` > 工具自报的 `timeout_seconds`
  （bin 的 `--schema` / wasm 的 `manifest`）> `DEFAULT_TIMEOUT_SECS` = **120s**。
- **`0` / 负数在每一档都是「不限时」**：以前 manifest 写 `timeout_seconds: 0` 会变成「立刻超时」
  （`Duration::from_secs(0)` 直接传进 `collect` / `arm`），语义与另三档相反。
- **旧键 `_timeout_seconds` 仍认**（`configured_timeout` 里先 `_timeout` 再它，命中一次 `log::warn`
  提醒改名）；下个大版本删。
- **wasm 补上了配置覆盖**：以前只能听 manifest 的，`install` 里现在读 `registry.tool_config`。
  ⚠ wasm 没有「真·不限时」：`0` 落到 `NO_LIMIT` = 24h（epoch 是唯一能把一口气死循环的 guest
  打死的手段，真不限时 = 永久占一个阻塞线程）；bin 工具的 `0` 是真不限（`collect(None)`，与 bash 同）。
- **repl 补上 `_timeout`，缺省也从「不限时」改为 120s**（与 bash 同一个理由：无 tty 的解释器一旦卡在
  `input()` / 死循环，整个回合就挂着）。要长跑就写 `timeout` 或 `_timeout`。
- 删掉的东西：`Bash::DEFAULT_TIMEOUT_SECS` / `Bash::effective_timeout`（上升成模块级）、
  `bintool::DEFAULT_TIMEOUT`（manifest 的超时改成 `Option<u64>` 原样带着，归一统一在 `effective_timeout`）。
  文档同步：`docs/tool-contract.md` §2 / §7.4（顺手修了「宿主读 `_max_lines`」那句假的）、
  `docs/repl-tool.md` §8、`README.md`、`MEMORY.md`。
- 测试：`shell_timeout_falls_back_to_a_default`（四档 + 0/负数）、`timeout_config_key_accepts_the_legacy_name`
  （别名与优先级）、`bintool::tests::config_timeout_overrides_the_manifest_and_keeps_the_old_key`
  （真脚本：1s 预算盖掉 manifest 的 600s，两个键都验）。`cargo test --lib` **526 绿**、
  `--features wasm` **536 绿**、`--features repl` **570 绿**。

## 2026-12-04（五）（`read` 也有兜底了：默认 2000 行 / 128 KiB）

上一条给 `bash` 加了输出兜底，`read` 是同一类风险的另一半：读一个几十 MB 的日志 / 单行 dump，整份内容
进**一条** tool 消息 → 413。现在 `Read::DEFAULT_MAX_LINES = 2000` / `DEFAULT_MAX_BYTES = 128 KiB`
（`[tools.read]` 里没配那一项才生效；`0` 本来就被参数校验拒掉，所以「关掉」得写个大数）。

- **为什么是 2000 / 128 KiB**：就是 `DYNAMIC_LIMITS` 那一档 —— 整个工具层只养一个天花板，只有 `bash`
  更紧（1000 行，它的命令重跑一次就有）。2000 行盖住绝大多数源码文件（≈ 25k tokens 一次），再大的
  文件本来也该分页读；字节 128 KiB 与 bash / 动态工具同一个数。
- **撞上限零损失**：`read` 的内容可再生 → 不落盘，头区的 `lines` / `total` / `next` 就是分页凭据
  （`next` 直接是续读的 `offset`）。小文件行为不变（**没有** `next`）。
- **单行超长也受限**：一行都装不下（minified js/json、一整段 base64）时**行内切**到预算处，切点退到字符
  边界；正文末尾补一句「第 N 行共 X 字节，只显示前 Y 字节；整行用 bash 的 `head -c` / `cut -c` 取」——
  半行必须说出来，否则模型会当这一行就这么长（还会照抄进 `edit` 的 oldText）。`next` 跳过这一行的剩下部分。
  ⚠ 这改了 `read` 的旧行为：以前「至少留一行」会把整条长行全给出去。
- 兜底写在 `Read::call` 而不是 `Config::tool_defaults`：它是「一条 tool 消息不许更大」的硬天花板，裸
  `Registry`（SDK / wasm `call-tool` / 单测）不经过配置也得守着。`read` 的 description 也写明了这个上限
  （「默认整份读回」以前是字面意思）。
- 测试：`read_has_a_default_output_budget`（2100 行 / 显式小值优先 / 小文件无 `next` / 400 KB 单行 /
  中文单行切在整字上）。验证：`cargo test --lib` **524 全绿**、`cargo fmt --all --check` 干净、clippy 在
  `tools.rs` 无新告警、`cargo check --features repl` 过。

## 2026-12-04（五）（bash 输出兜底：默认 1000 行 / 128 KiB，字节预算管到单行）

`[tools.bash]` 不配 `_max_lines` / `_max_bytes` 时，一条工具结果**不设上限** → 一次几十 MB 的 `print` / dump
就进了**一条** tool 消息，之后每个请求重发整段历史 → 网关（openresty 的 `client_max_body_size`）直接 413，
而且压不动（水位只认 API 上报的 `prompt_tokens`，413 没有 usage）。实测被 78 MB 的字体 dump 坑过一次。

- **兜底**：`Bash::DEFAULT_MAX_LINES = 1000` / `DEFAULT_MAX_BYTES = 128 KiB`，只在配置**没配那一项**时生效
  （`Some(_max_lines.unwrap_or(DEFAULT))`）；显式 `0` 仍是「正文空、全文落盘」，语义没变。行数取
  `DYNAMIC_LIMITS`（2000 行 / 128 KB）的一半：bash 的命令重跑一次就有，动态工具未必便宜。
- **顺手修掉兜底自己的漏子**：`head_prefix` 的字节预算原来「至少留一行」，于是**单行超长**（一次性 dump /
  base64 / `tr -d '\n'`）两个上限都不生效（实测 400 KB 单行：`spill=None`、正文 400001 字节、没有指针），
  而多行时又会把半行接在完整行后面。现在一行装不下就在**行内**切到预算处（退到字符边界，中文 / emoji
  不会被切成非法 UTF-8），且只在「一行都还没放进去」时才切半行。
  ⚠ 改的是 `ToolBody::fit` 的公共逻辑 → `bash` / `repl` / bin / wasm 工具一起生效；`read` 走自己的行级
  逻辑，不受影响（它有自己的兜底，见上一条）。
- 测试：`bash_has_a_default_output_budget`（1001 行 / 3×60 KB / 单行 320 KB / 未超限 / 显式 `0`）、
  `head_prefix_cuts_inside_an_oversized_first_line`（切点、字符边界、行数预算仍是主口径）；
  `stderr_is_drained_even_when_it_is_a_separate_pipe` 的预算调到远大于它的输出（它瞄的是「stderr 有没有被
  读干净」，不该被上限干扰）。验证：`cargo test --lib` **523 全绿**；`rustfmt --check` / `clippy` 在
  `tools.rs` 上没有新告警。
- ⚠ 同日推翻（见上一条）：配置键 `_timeout` 不再存在 —— 超时成了**公开参数** `timeout_seconds`，
  `bin` / `wasm` 也加了这个参数；注入也从「只注入 `_` 键」放宽成「schema 里有的参数都能注入」。
- 仍未做：`repl` 没有兜底（pandas dump 是同一类风险；`read` 已在上一条补上）；`collect` 仍然先把全部输出
  读进内存再截断（10 GB 级 dump 会先吃内存）。根修是在 `collect` 里做**流式上限**（超了直接 `killpg`，
  与超时共用一条路）。

## 2026-12-04（五）（TUI 启动回填输入历史：`PgUp`/`PgDn` 也能翻）

用户点名：「pie 启动 tui 之后也根据 messages 重建一下输入框的历史吧，这样我按下 pgup/pgdown 可以选择历史」。

- **回填**：`App::new` 拿已有的 `session.history()`（`full_history()`，压缩过的回合里的 user 也还在）挑出**用户当初真敲的话**
  → `Input::seed_history`。只收 `role == "user"` 且非 `synthetic`（图片/文档附件那种注入）/ 非 `hidden`（扩展的
  `custom_message`）的；空白丢、**相邻重复只留一份**、上限 `HISTORY_CAP = 200` 条（丢最老的）。新会话只有 system → 空历史，行为不变。
- **键位**：`PgUp` 在「有输入历史 + 输入框空着（或正在翻历史）」时翻历史，否则仍旧滚消息流；`PgDn` 只在
  **正在翻历史**时才走历史（否则滚上去之后 `PgDn` 回不到底部）。即与 `↑`/`↓` 完全同口径（`↑` 本来就是这个规则）。
  代价：**有历史且输入框空着时 `PgUp` 不再滚消息流** —— 滚动还有鼠标滚轮与 `Alt+↑/↓`（不依赖鼠标上报的那条路）。
  底栏提示改成 `PgUp/PgDn 历史/滚动`。
- 测试：`tui::input::tests::seed_history_dedupes_drops_blanks_and_caps`、
  `tui::app::tests::resume_rebuilds_the_input_history_from_user_messages`、
  `tui::app::tests::pgup_walks_the_input_history_when_the_box_is_empty`；既有的
  `page_keys_and_alt_arrows_scroll_without_mouse_events` 不动（`test_app` 没历史 → `PgUp` 还是滚）。

## 2026-12-04（五）（`timeout_seconds` 默认 120 → 3600）

用户点名：「那默认给一个大数吧，3600？」

- 只改一个值：`Config::default()` 的 `timeout_seconds: 120.0` → `3600.0`。口径不变（仍是**静默期**：
  建连 / 等响应头 / 流式两个数据块之间；还在进字节就不算超时）。动机：默认**关不掉**这个旋钮
  （字段是裸 `f64`，写 `none` 直接解析失败；写 `0` 被 `LlmClient::new` 的 `.max(1.0)` 夹成 1 秒），
  所以想「基本不会被我自己的超时砍断」只能默认给大值 —— 真正卡死的连接由静默期 + 重试兜。
- 跟着改的地方：`Config` 字段注释（写明默认 3600、下限 1 秒、不能写 `none`/`0`）/ `LlmClient::upload_file`
  doc 里的「默认 120s」/ `docs/sdk.md` 文档上传那节。
- 注意：**已存在的配置文件不动**（`render()` 一直写这个键）—— 老配置里的 `timeout_seconds = 120.0` 还是 120。

## 2026-12-04（五）（记忆默认关：`Config::default().memory = false`）

用户点名：「默认 config 里的 memory 改成 false」。

- 只改一个值：`Config::default()` 的 `memory: true` → `false`。于是**配置文件里不写 `memory` 就不注入记忆**
  （全局 `<数据根>/memory.md` 与项目 `MEMORY.md` 连读都不读，`AGENTS.md` / `SYSTEM.md` 照旧），
  `pie setup` 生成的默认配置现在是一行 `memory = false`。要记忆写 `memory = true`（SDK 写 `Pie::memory(true)`，
  ⚠ 仍要放在 `.at(..)` **之前**）。
- 注意：**已存在的配置文件不动**（`render()` 一直写这个键）—— 老配置里那行 `memory = true` 还是开着；
  想关就手改。
- 跟着改的地方：`Config` 字段注释 / 两处靠「默认开着」的 prompt 用例改成显式 `memory: true`
  （`prompt_layers_cover_roles_and_stack_agents` / `memory_files_carry_paths_and_project_takes_deepest`）/
  `memory_can_be_switched_off_entirely` 反过来验（默认没有 → 开 `true` 才有）/ `Pie::memory` 与绑定的
  doc / 绑定的 `test_memory_switch_drops_the_section`（默认断言反成 `False`）/ README 记忆那节 /
  `docs/internals.md`、`docs/sdk.md`。

## 2026-12-03（四）（压缩默认关：`Config::default().compaction = None`）

用户点名：「默认 compaction 为 false」。

- 只改一个值：`Config::default()` 的 `compaction: Some(..)` → `None`。于是**配置文件里不写 `[compaction]`
  就完全不压**（连手动 `/compact` 都回 “compaction disabled (未配置 [compaction])”）。
  要压显式写 `[compaction]`（各级默认参数）或 `compaction = true`；`pie setup` 生成的默认配置现在是一行
  `compaction = false`。
- 没动的东西：`compaction = false` / `true` / 子表三种写法、`de_compaction`、三级逻辑、`soft_limit`（默认 0.8
  仍是 `/stat` 的展示值）。overflow 兜底那条（服务端 400 上下文超限 → **无视水位**强压一次）也照旧
  ——它走的是 `compact_tracked`，不看 `auto`，但 `compaction: None` 时同样压不了（会直接报错让你 `/clear`）。
- 跟着改的地方：`Config` 字段注释 / `de_compaction` 文档 / `render()` 测试（默认落盘的断言从
  “两个子级行内表”改成“一行 `compaction = false`”，行内表那组改用显式 `Some` 的 config 钉）/ 绑定的
  `cfg.compaction` 文档与 `test_config_defaults_and_repr_masks_key`（默认断言反成 `False`）/ README 压缩那节
  / `docs/build.md`、`docs/python-bindings.md`、`docs/sdk.md`。
- 5 条用例原本靠「默认开着」才压得动 → 改成显式 `compaction: Some(CompactionConfig::default())`：
  `config::tests::default_config_file_is_compact_and_round_trips`、`context::tests::auto_off_still_allows_manual_compaction`、
  `session::tests::load_rebuilds_window_summaries` / `compaction_is_an_entry_not_a_rewrite` /
  `runtime_state_is_refreshed_in_place_on_the_system_prompt`。
- 测试：`cargo test` 全绿（lib 518 + 集成 19）；`tui::app::tests::renders_header_history_and_hint` 并行跑偶发红，
  单跑必过（已知的 cwd/进程级竞态假失败）。

## 2026-12-03（三）（默认档：不上传、图片走内联）

用户点名：`pie setup` 生成的默认配置要 **`[files] api = false` + `image_fallback = true`**。

- 只改 `FilesConfig::default()` 两个值（+ 字段注释），没动任何投递逻辑。
- 影响面（务必知道）：**图片照常送给模型**（内联 base64 → `image_url` data URI），
  **但 PDF / Office / 表格 / 电子书没有任何通路**（协议不认内联文档）→ `read` 对这些只回
  “无法按文本读取”那一档。要文档能力就显式 `[files] api = true`。
- 副作用：`read` 的 `_files_api` 默认变 `false`、`_max_image_bytes` 从 64 MiB 降回 32 MiB（内联那档）；
  会话副本（`<会话>/files/`）照旧无条件落 —— 副本 ≠ 上传，这条没变。
- 测试：`files_section_parses_purposes_and_defaults` / `tool_defaults_carries_files_switches_for_read`
  的默认值断言跟着改（后者改成“打开 api → 64 MiB”的正向分支）。

## 2026-12-03（二）（`examples/computer_use.py`：去掉没信息量的 `meta` / DUMP 自己 spill）

- **删 `meta`（`device` / `actions` / `took_ms`）**：`device` 单设备时恒为 `default`；`actions` 与正文里
  `1. … 2. …` 的行重复；`took_ms` 对模型没用（它又改不了参数）。头区只留给**宿主自己会加**的键
  （`status` / `saved` / `bytes` / `attachments`，见 `docs/tool-contract.md §8.2`）。
- **DUMP 的控件树由工具自己落盘（不用 `body.spill`）**：全文写
  `<PIE_SESSION_DIR>/cu/dump-<sha256 前16位>.json`，正文只回一行 `[dump] 812 行，338 KB → 路径`。
  - 为什么不用 `body.spill`：那个是宿主的 `context/`（不可再生原文的地盘，会记压缩流水 +
    渲染 `saved` 头区）。控件树是**可再生的**（再 DUMP 一次就有），不该占那套记账；
    而且 `spill` 只能装**一个**路径 —— 一次调用多次 DUMP 就得合并，模型面对一份混合文件。
    自落盘后每次 DUMP 一个文件（内容寻址去重），**天然不混**。
  - 一次性模式（没 `PIE_SESSION_DIR`）→ 退到 `$TMPDIR/pie-cu/`；落盘与读盘都原子写（临时件 + rename）。
  - 跟会话目录共存亡（删会话 = 删全文；旧的 `pie context gc` 已拆，目录边界替代引用追踪）。
- **截图仍走 `attachments`**（宿主消费键，图会被投递、落会话副本），但正文行改成带**序号**：
  `[screenshot] 第 2 张 · 整屏（429000 字节）→ <临时路径>`。编号数的是“本次调用里的第几张图”，
  与附件出现顺序一一对应（附件拼成**一条** synthetic user 消息：`[附件说明] + N 个 image 块`，
  顺序 = 动作顺序）。为何不学 DUMP 那样改成“落盘 + 模型自己 read”：那样每次看图都多一轮往返
  （CUA 每步都要看，延迟/token 翻倍），而且 `read` 送图走的是同一条 `Attachment::Image` 通道，
  一分钱不省；顺序对应只需一个编号就能表达。
  **但截图本身也落进 `cu/shot-<hash>.<ext>`**（随会话、内容寻址、与 DUMP 同一个目录）：
  正文里那个路径就是它，模型想“重看 / 精看”同一张图时 `read` 它即可（不用重截，也不会因
  `$TMPDIR` 被清而殁）。代价是会话里多一份图（宿主的 `files/file-<hash>` 副本仍会存在，两份）。
  ⚠ 四处会默默少一张（文件没了 / 大小不符 / 上传失败且未开 `image_fallback` / 内联超 8 MB）→
  提示词里写明了“图数应与编号数一致，少一张就是没送达”。
- 提示词重写成**两段“优先走 CLI”**：
  - **定位**：`DUMP` 拿 `bounds` 算中心坐标；树里对不上（自绘 / canvas / webview / 游戏）才截图；
  - **验证**（新加的那段，用户点名）：动作后先在命令行侧核对完再决定要不要看图 ——
    `DUMP` 的 `text` / `enabled` / `focused` / `selected` / `bounds`、`WINDOWS` 的
    `bundleName` / `app` / `label` / `showing`、`POSITION` 的光标坐标；再 DUMP 一次比变化就知道
    页面跳没跳。**只有“控件树说不出来”的（颜色 / 进度条 / 动画 / 自绘）才 `SCREENSHOT`**。
  - 观察类动作的顺序也改成 `DUMP / WINDOWS / POSITION / SCREENSHOT`（兜底的排最后）；
    `SCREENSHOT` 自己的 schema 描述同步成“兜底手段（定位与验证都是）”。
  验证：`_stash_tree` / `_stash_shot` / `run()` 用探针脚本跑过（多次 DUMP → 各自文件、同内容同路径；
  截图同内容去重、临时件无残留、无会话目录退到 `$TMPDIR`）；`--schema` 文案已同步；无设备，未跑 `--selftest`。

## 2026-12-03（默认配置文件的排版：`toml_edit` / 行内表 / 空 `api_key` 不落地）

用户两条：`api_key = ""` 写在生成的文件里很奇怪（外面有 `OPENAI_API_KEY`）；`compaction`
占了太多版面。两条都只是**落盘正文的排版**，值一处没变：

- **`Config::save()` 不再 `toml::to_string(&self.to_toml())`**，改成 `Config::render()`：值仍只来自
  `to_toml()`（字段列表只有那一份），排版交给 `toml_edit`。
- **`compaction.tool` / `compaction.session` 写成行内表**：`tool = { head = 30, tail = 50 }`。
  为什么非得换 crate：行内表在 `toml_edit` 里是一等值类型（`Value::InlineTable`），`toml::Value`
  没有这个变体（它内部的 `Map::set_inline` 是 `pub(crate)`，而且 `Value` 往返之后标志就丢了 ——
  实测：解析进来的行内表再序列化照样散成 `[compaction.tool]`）。**读**那边本来就认行内表
  （`de_level` 走 untagged），所以这次只动写。
- **空 `api_key` 不写**（不写成 `api_key = ""`）：语义本来就是「没配 → 用 `OPENAI_API_KEY`」，
  文件开头那两行注释把这件事讲明。⚠ 只在这一层跳过 —— `to_toml()` **必须**留着这个键：
  Python 绑定的 `Config.update(dict)` 拿它当键白名单。
- 顺手三件排版活：键序按 `CONFIG_KEY_ORDER`（`toml::Value` 那张表是 BTreeMap，原来 `api_key`
  排在 `model` 前面）；空表（`[tools]` / `[python]`）不落地；表里标量在前、子表在后。
- **补上两个漏写的持久字段**（用户点名）：`to_toml()` 以前不写 `[compaction.tool] keep_last_steps`
  与顶层 `project_root_markers` → 写了也白写，一次 `save()` 就洗回默认值（尤其 `[]` 这个
  「不自动找项目根」的意思会被默默改成 `[".git"]`）。现在两项都在，默认文件里多了
  `project_root_markers = [".git"]`、`tool = { head = 30, keep_last_steps = 7, tail = 50 }`。

生成的默认配置从 ~40 行降到 28 行，`[compaction]` 从 11 行降到 7 行。
测试：`config::tests::default_config_file_is_compact_and_round_trips`（形状 + **读回来与
`Config::default().to_toml()` 逐字段对拍**，漂移就红）、`save_keeps_tool_window_and_project_root_markers`
（非默认值与空数组都要活过 `save → load`）、`ensure_config_file_*` 跟上了。
验证：真跑 `PIE_HOME=/tmp/… pie setup` 看了落盘的那份；`cargo test --lib` 518 绿。

## 2026-12-02（环境变量优先于配置文件）

用户点名：「加载配置时，环境变量的优先级要设置为高于配置文件。」

- 只动 `Config::load` 的一件事：`api_key` / `base_url` 的取值顺序反成 **`OPENAI_API_KEY` /
  `OPENAI_BASE_URL` → 配置文件 → 默认值**（一设就盖掉文件里的值；空串 / 全空白仍算没设）。
  换 key / 换端点（脚本、CI、容器）不该非去改 `config.toml`。
- 顺带删掉 `load` 里那个只为「文件优先」而生的 `nonblank` 判据与 `provided` 二元组。
- 跟着改：`env_api_key` / `env_base_url` 的文档、`Config::load` 的文档、`CONFIG_HEADER` 第 3 行
  （原话「想写死也可以自己加一行 api_key」在环境变量优先之后会误导）、`docs/internals.md` 的
  「配置文件优先，环境变量只兜底」那句。本来就这么写的是 `docs/python-bindings.md`（「覆盖配置文件里的」）。
- 用例：`config_file_wins_over_env` → `env_wins_over_config_file`（断言反成环境变量赢、空/全空白时
  用文件里的、两处都没有才落默认值）；`ensure_config_file_writes_defaults_once_and_keeps_existing`
  里的 `base_url` 断言改成 `env_base_url().unwrap_or(默认)`。

## 2026-12-02（三）（退避重试改挂状态栏 / 失败提示只留 placeholder / `Config::memory`）

三条按用户点名的修改：

- **重试信息搬到状态栏右下角**（转圈那块）：`⠹ Retry 1/5 after 2.1s`，带倒计时。判据是
  「它是这个回合的状态，不是一条消息」——以前 `log::progress` 在消息流里占一块，靠就地
  更新算克制，但仍是一条会被刷走的行。落到代码上：`Activity::Retry { since, attempt,
  total, delay }` + `activity_line` 里倒计时到 0 退回 `Waiting…`（退避结束，新请求已经在路上，
  剩下的时间不是我们能算的）。结构化信息由 `log::retry(key, Retry{..}, text)` 带出来
  （`Notice.retry: Option<Retry>`）—— 从拼好的 `[retry] …` 文本里抠数字太脆。
  非 TUI（没装 sink）时行为不变：还是把那一行就地刷在 stderr 上。
  `UiEvent::Retry` 多一个 `retry: Option<…>`：**有值 → 状态栏，没值 → 消息流**（扩展的
  `ui.progress` 仍走后者）；`RetryDone` 只撤自己那个 `key` 的（并行的「拉模型列表」不该关掉
  回合的重试格），退避结束/回合收尾时那一格退回 `Waiting`。
- **失败提示不再往消息流贴一句话**：错下面那句「已失败 · 回车即重试（…）」删掉。
  同样的意思已经在输入框的 placeholder 里（`status::hint_text(Pending::Retry)`：「上一回合失败 ·
  ⏎ 重试 · 写点补充再 ⏎ = 照常发送」），错已经看得见，再挂一句只是啰嗦。
- **`Config::memory: bool`**（默认 `true`）：`SystemPrompt::build` 里 `memory` 那一节（全局
  `<数据根>/memory.md` + 项目 `MEMORY.md`）**整节跳过**，连文件都不读；`AGENTS.md` / `SYSTEM.md`
  不受影响。SDK 侧给 `Pie::memory(on)`，Python 绑定的 `Config.memory` 属性与 `Pie.memory(on)`
  同步。写进 `to_toml()`（`pie setup` 生成的配置文件就有这个键）。
  ⚠ 与其它提示词配置同口径：**建会话 / 重建提示词时才生效** —— 已经建好的会话不会跑到一半
  换掉提示词（所以 `Pie::memory(false)` 要放在 `.at(..)` 之前）。

顺手把 `view_tabs` 的宽度算对：用户去掉了行首那格空格（状态栏贴左缘），但 `width` 还是从 1
起算 → 右侧活动指标会比实际宽度少算一格（贴不到右缘），测试期望里的 `" cr "` 也跟着改。

测试：`status::tests::activity_line_counts_down_a_retry`、`app::tests::llm_retry_shows_in_the_
status_bar_instead_of_the_stream` / `another_flows_retry_done_leaves_the_bar_alone` /
`a_failed_turn_does_not_add_a_retry_hint_below_the_error`、
`config::tests::prompt::memory_can_be_switched_off_entirely`、`pie::tests::memory_switch_knocks_
the_section_out_of_the_prompt`、绑定 `test_memory_switch_drops_the_section`。

### 顺手：`wit/tool-v1.wit` → `wit/pie-v1.wit`，README 按现状重写（同日）

- **改名**：文件里不只工具 —— 两个 world（`tool` 工具面 / `extension` 扩展面）共用一套 `host` 接口，
  叫 `tool-v1` 名不副实。改叫 **`pie-v1.wit`**（用户提的）。**只是文件名**：`package pie:ext@0.1.0` 与两个
  world 名一个字没动，所以 guest 完全不用改（`wit-bindgen` 引用的是目录 + world 名）；宿主侧 
  两处 `bindgen!` 的 `path` 跟着改，其余引用（注释 / 文档 / MEMORY）一并同步。
- **README**：「用 Python 写工具与扩展」「shell 工具」两节（旧的插件系统，已退役）整段换成
  「扩展：wasm 组件与 bin 工具」——一个目录按 artifact 自报的 facet 分派、WIT 两个 world、host 能力面、
  `events` 面（否决 / 按键）、沙箱与 epoch、bin 工具的 `--schema` / stdin / 出参 JSON / env；
  另补：`repl` 与 `wasm` 是 cargo feature（默认不编）、`Config::memory`、`Session::cancel_handle`
  （README 原写的 `p.cancel_handle()` 不存在）、会话目录真相是 `session.jsonl`（`meta.json` +
  `messages.jsonl` 那套已退场）、`windows/` 在会话目录下。
- **两处过时说法**：`docs/tool-contract.md` 头部「设计已定（未实现）」→ L1 已实现（`src/bintool.rs`）、
  L3 仍缺；`docs/wasm-extension.md §10.1` 的安装命令删掉 `cp safe_bash.json …`（sidecar 已取消）。

## 2026-12-02（bin 工具的出参改成 JSON：工具只交数据，渲染只有宿主一份）

拍板：**动态工具（bin / wasm）的 stdout 是一份 JSON**，不再是工具自己拼的 `header!` 帧。
沿用 `--schema` 的形状，`contract: 1` 的出参从「帧 + 正文 + exit code」变成：

```json
{ "body": "…" | {"content": "预览", "spill": "/路径"},
  "limits": {"lines": 0}, "state": {…}, "attachments": […], "meta": {…} }
```

- **为什么换**（三条，都是踩过的）：① 工具得复刻宿主的渲染器（`computer_use.py` 手写 30 行
  `render_header()`，注释还写着“与 `src/header.rs::render` 逐字同一形状”）；② 正文恰好以
  `header! {` 开头就被当成协议剥掉；③ 同一份元数据被渲染两遍（工具一次、宿主再一次）。
- **`tools::Reply` 是唯一形状**：`bintool::into_output` 与 `wasm::run_blocking` 共用一个解析 +
  一个 `ToolBody::fit` 调用点（wasm 顺带白捡 `spill` / `limits` / `meta`）。`state` / `attachments`
  仍旧摆进 `Header`，所以 `aturn` / `settle_output` 的 `header::take` **一行没改**。
- **落盘的三个洞一次补齐**：`body.spill` = 工具自己落的全文（宿主认它、不再截断/不再落第二份）；
  `limits` = 预算（`{"lines": 0}` = 全文落盘 + 正文空，等价内置 `bash` 的 `_max_lines = 0`）；
  都没给 = 宿主兜底 `DYNAMIC_LIMITS`（2000 行 / 128 KB）—— 以前是 `Limits::default()`
  （两个 `None`），`head_prefix` 当场 `return None`，**动态工具永远不落盘**。
- **`meta` = 工具自定义头区键的家**：撞上宿主保留的 6 个键（`state` / `attachments` / `saved` /
  `bytes` / `status` / `timeout_secs`）只丢那一键 + 告警（`actions` 那次“保留键静默吞元数据”的教训）。
- **`serde(deny_unknown_fields)`**：键名打错直接报错，不当没写。
- **不是合法 JSON = Failed**（不再“头区坏了当正文”）：正文给原文前 2000 字 + 一句怎么改。
- `tools::Ended::Done` 改成 `{ stdout, stderr, code }`：`collect` 不再把 stderr 并进同一根流
  （bash / `!cmd` 在各自的调用点拼回原样；bin 工具把 stderr 拼进 `body` 后再算落盘）。
- `examples/computer_use.py`：删掉 `render_header`，`run()` 直接回出参 dict，元数据进 `meta`。
- 文档：`docs/tool-contract.md §8` 重写（含“为什么不是 `header!` 帧”）、`wit/pie-v1.wit` 的 `run`
  出参、`src/bintool.rs` 模块头、`docs/internals.md` 的输出协议那一条。
- 测试：`bintool` 单测从 4 条涨到 9 条（正文含 `header!` 不被吃 / `limits: 0` 全落盘 / `spill` 优先 /
  非法 JSON=failed / `meta` 保留键被丢），`computer_use` 对拍那条不动即通过。

## 2026-12-02（`repl` 画布跟着 feature 走；画布交互收进 `Repl`）

拍板：**工具的视图跟着工具**。`repl` 是 cargo feature（默认不编）之后，TUI 里那张画布还在：
状态栏恒显示 `cr`、`←/→` 能切到一个永远空的 `r`、`/repl` 照进 —— 纯死 UI，还拖着
`ratatui-image` 这个重依赖。所以：

- `#[cfg(feature = "repl")]` 掉**整条画布**：`Tab::Repl` 变体、`src/tui/repl.rs`（1075 行）、
  `/repl` 命令（面板里那条也一起）、`pick_terminal_protocol`、`App::draw_repl_canvas` 的真身，
  以及 `ratatui-image` 依赖（`repl = ["dep:ratatui-image"]`；`image` 还在，`tools.rs` 嗅探附件格式用）。
- **`Tab` 从 `tui/repl.rs` 搬到 `tui/app.rs`**（它得在没有画布时也存在），环的内容改成
  `Tab::ALL`（`const`，两种 feature 各一份）—— `App::switch_tab` 与 `status::view_tabs` 都读它，
  于是"环里有几档"只有一处事实。
- 顺手把**画布自己的交互收进 `Repl`**：`Repl::on_key`（`Alt+↑↓` / `PgUp/PgDn`）、
  `Repl::wheel`（悬在图上 = 缩放，否则滚画布）。以前这些判断散在 `App::on_key` / `App::wheel` 里，
  `Tab::Repl` 二十多处引用大半是"同一个键在两个视图里意思不同"的分叉；现在 `App` 那边只剩转发
  （`if self.tab == Tab::Repl && self.repl.on_key(&key)`），门控也只剩十来个点。
- `App::new` 不再收 `Picker`（终端图像探针搬进 App 内部，只在 `repl` 构建里做 —— 反正它只服务画布）。
- 测试：三条画布用例（`/repl` 切视图、画布记账、空画布提示）与两条鼠标用例（图上缩放、画布滚动条）
  整条按 feature 门控；状态栏那几条断言改用 `status::tab_prefix()`（`cr` / `c`），不再写死。
- 代价（已知、可接受）：**旧会话里的画布再也看不见了**（那些调用在消息流里本来也有，只是没有
  整理过的样子）；`--no-default-features --features cli,repl` 这种配置会多一条 cargo 的
  "unused dependency `ratatui-image`"（那条配置连 bin 都不建，`clap` 也一样报，属同一档噪音）。

## 2026-12-01（插件交附件只剩头区一个键：`attachments`，在投递现场解析）

拍板：**不再有 header → `Attachment` 的转换函数**。`Attachment::images_from_headers` 整个删掉 ——
插件（`*.sh` / `*.py`）根本不该认识 `tools::Attachment` 这个类型，它们只会输出文本。
头区里那个键由**投递它的人**读：`Session::settle_output`。

- 头区键从 `image` 改成 **`attachments`**（路径 / 路径数组 / `{"path": …, "purpose": …}`），
  与 `state` 同款：**宿主消费的键** —— `header::take` 读出来就摘掉，模型看不到那行 JSON
  （以前 `image` 会留在正文里）。
- 解析住 `settle_output`（`session.rs`，只内联约一周），直接复用已有的两张表：
  `config::mime_of_ext`（删掉了手写的 png/jpg 那六个分支）+ `config::doc_kind`（Parsed / Data）。
  于是**文档也通了**：插件能在头区交出 pdf / docx / xlsx / epub —— 而 `purpose` 不用工具选：
  `off`（**花钱开关**）挡住，表格 / 电子书固定 `user_data`，其余听 `[files] purpose`，
  与 `read` 同一套判断（以前要为此给 `ToolCtx` 加 `FilesConfig`，现在不用）。
- 两个后端因此**各退一步**：`shplugin` / `pyplugin` 删除 `Attachment` 的 import 与那三行调用，
  `ToolOutput.attachments` 只有内置工具（`read` / `repl`）造。`shplugin` 里手写的 `state` 提取
  （filter + retain）也缩成了 `header::take(&mut headers, "state").pop()`。
- `settle_output` 签名变 `&mut ToolOutput`（要在 `to_text()` 之前摘键），测试里那六处跟着改。
- `examples/computer_use.py` 的截图改走 `attachments`；`docs/extension.md`（插件契约）、
  `docs/sh-plugins.md`、`docs/internals.md` 三处同步。

以前想做而没做的两件事，现在也顺手解了：插件交文档（上面）与「两套处理逻辑」里 `state` 那半块。

## 2026-11-30（工作区模型照 Codex 重做：`-w` 显式 / markers 可配 / 提示词分层）

拍板：cwd 是「我站在哪」（= 进程 cwd，**不再有 `--cwd`**），项目根是「项目在哪」（`-w` 或自动找），
提示词按**层**取。参考 Codex 的 `project_root_markers` + 「root → cwd 逐层」模型：

- **`-w/--workspace DIR`**：显式项目根（相对路径按 cwd 解析，不存在的目录直接报错），进 `apply_overrides`；
  设了 `Config.workspace_explicit = true`（`/cd` 就不再重找）。
- **`--cwd` 移除**：cwd 永远是 `$PWD`。留一个 hidden `--cwd` 只为报一句人话
  （「工具目录 = $PWD；项目根用 -w，数据根用 PIE_HOME / -c」），退出码 2。
  连带影响：数据根不再跟着 `--cwd` 走（要搬家用 `PIE_HOME=<dir>`）。
- **`project_root_markers`（配置项，默认 `[".git"]`）**：从 cwd 往上找最近的含任一标记的目录；
  空数组 = 关掉自动查找。**`.pie` 从此不再是边界**（它是数据根标记 —— 让它兼任，`~/.pie` 存在时
  home 下任何项目都会把 `~/MEMORY.md` / `~/AGENTS.md` 当项目文件注入）。要老行为就写回 `[".git", ".pie"]`。
- **提示词分层**（`config::prompt_layers`）：层 = `workspace → … → cwd`（含两端、按路径去重；
  workspace 不是 cwd 祖先时就是两层）。`SYSTEM.md` / `MEMORY.md` 取**最深一份**（覆盖），
  `AGENTS.md` **逐层叠加**（根在前，多层时每层加 `## 项目说明（路径）`）。全局记忆永远注入。
- **cwd 层只给 CLI**（`Config.prompt_cwd`，`#[serde(skip)]`）：SDK 不设 —— `Pie::at(ws)` 不该被调用方的
  进程 cwd 影响；`Pie::at/load` 顺手置 `workspace_explicit = true`。
- **`/cd` 重算并重拼**（`Session::resync_after_cd`）：cwd 层换新目录，项目根没被显式指定就按新 cwd 重找，
  然后 `refresh_system_prompt()`（`system_override` 存在时不动）；Notice 里直接列出新的项目根与提示词层。
- `Storage::project_root_at` / `project_boundary_at` 退场 → `config::project_root_at(from, markers)`
  （纯函数）+ `default_project_root_markers()`；`judge.rs` 的 `judge.md` 改成「先 cwd 再项目根」。
- `-r` 的第二级直接用 `config.workspace`（`None` = 只按 cwd 精确匹配），`open_session` 少一个 `boundary` 参数。
- 行为变化（对用户可感）：① 没 `.git` 的目录里项目提示词只从 cwd 取，不再继承 `~/MEMORY.md`；
  ② `-r` 在没 `.git` 的目录里只认 cwd 完全相同的会话；③ `pie --cwd X` 直接报错。

## 2026-11-30（`-r` 的阶梯：同 cwd → 同 workspace → 新建，不再回退「全局最新」）

拍板：`pie -r` 的语义是「接着**上次**聊」，范围**不出项目**。三级阶梯：

1. `cwd` **完全相等**的会话里取 mtime 最新；
2. 没有 → **同一个 workspace（项目根）之内**的（cwd 落在它之下，含子目录）里取最新；
3. 还没有 → **没找到**，新建会话（不再拿全局 mtime 最新那个凑数 —— 那是别的项目的对话）。

第二级的「之内」按**路径分量**比较（`Path::starts_with`：`/w/proj3` 不算 `/w/proj` 的子目录）；
子会话（header 有 `parent`）三级都不参与。

- `cli::latest_session(sessions, cwd, workspace)`：新增 `workspace` 参数；收集时顺手读一次 `session_cwd` 供两级复用。
- ⚠ 第二级只在**找到 `.git` / `.pie` 边界**时生效：`config.workspace` 没边界时等于 cwd（提示词要个能取文件的根），
  拿它当“项目之内”会退化成「整棵目录树下最新」。所以 `main` 另算一份 `storage.project_boundary_at(cwd)`
  传给 `open_session`，`None` = 跳过第二级。
- `open_session` 的 warn 换文案：`<sessions>/ 里没有 <cwd>（或项目根 <ws> 之内）的历史会话…`。
- 测试改为 `session::tests::resume_ladder_cwd_then_workspace_then_none`：覆盖三级 + 分量边界 + 同 cwd 取最新。
- `cwd` 取不到（`current_dir()` 失败）时只剩二级；`workspace` 也没有 → 直接新建。

## 2026-11-30（Python 工具能交图了：头区 `image` 一条路走到底）

之前只有 `*.sh` 插件能靠头区 `image=` 交图，Python 工具交不出附件（`into_result` 里 `attachments`
写死空）。现在这条解析抽成一处、三方共用。

- `Attachment::images_from_headers(headers, owner)`（`tools.rs`）：头区 `image`（字符串或数组）→
  `Attachment::Image`，认不出扩展名 / 文件不在 → 只告警跳过。`shplugin` 的内联那段改调它；
  `pyplugin::Reply::into_result` 也调（`owner` = 工具名）。
- 于是 Python 工具返回 `{"header": {"image": "/tmp/x.jpg"}}` 就把图交给了 pie：
  副本落 `<会话>/files/`（与上传解耦）、上传 / 内联按 `[files] api` / `image_fallback`。与 sh 插件同款，
  **不新增 DSL 键**。
- `examples/computer_use.py`：`SCREENSHOT` 不再自己拼数据根 / 算 hash / chmod —— 截图写临时文件，
  路径进头区 `image`（多张给数组）；`_pie_root` / `_files_dir` / `_stash_shot` 的落盘逻辑全删，
  工具也不再需要 `S`（没有会话身份要传了）。

## 2026-11-30（附件副本与上传解绑：没开 Files API 也落 `<会话>/files/`）

拍板：**副本 ≠ 上传**。`files.api` / `image_fallback` 只管「模型能不能看到」，会话里的原件不该因此消失。

- `Session::store_copy(data, ext)`：附件副本的**唯一落盘入口**（内容寻址、会话目录；ephemeral 会话
  回落全局池 `files/`，与 `repl` 图副本 / TUI 剪贴板同一条兜底）。
- `ensure_file` 从「先看 `files.api`，关就直接 `None`」改成「**先落副本**，关了再 `None`」；
  `settle_output` 的图片分支去掉 `files.api &&` 短路（不再因为没开 API 就跳过 `ensure_file`）。
  于是：`files.api = false` 时图 / 文档**不再上传，但会话里有原件**；上传失败时副本同样在。
- 行为变化：以前关掉这两个开关时磁盘上一份副本都没有（`read` 读的仍是源文件，工具自造的临时文件
  就没有任何持久副本）；现在 `durable` 会话总有 `<会话>/files/file-<hash><ext>`。
- 测试改：`ensure_image_file_is_none_when_disabled` 从「不落副本」改成「不传、但会话副本照落、
  全局池不写」。

## 2026-11-30（删 `Tool.wants_s`：判据回到注解本身）

拍板：`+@tool` 产出的 `Tool` 不应该带「这个 handler 要不要 `S`」这个开关字段 —— 它只是一个从注解
推出来的缓存，还让作者能手写（`examples/computer_use.py` 就这样绕过注解、自己 `Tool(..., wants_s=True)`）。

- `pie.Tool` 回到四个字段（`name` / `description` / `parameters` / `handler`）。
- 判据只剩一条：**第一个位置参数标注成 `SessionProxy`**（`pie._tool._wants_proxy`，`get_type_hints`
  解掉字符串注解；不缓存 —— 算一次约 13µs，而一次工具调用是毫秒级，不值得为它多一层状态）。
  `@tool` 靠它把参数挡在 schema 外，宿主靠它决定调用约定（`handler(S, **kwargs)`），
  绑定的 `Registry.register` 靠它拒收。
- **写法不变**：插件仍写 `def f(S: SessionProxy, a, b)`， `S` 仍住第一位（放错位置 / 忘标注
  仍在 `import` 期报 `TypeError`）；没有新增参数、没有改名。

## 2026-11-30（`pie files` 只看云端；本地副本归会话所有）

拍板：**`pie files` 只从云端（Files API）找，不看本地**。理由：本地副本从上一版起长在会话目录里
（`<会话>/files/`），归会话所有（删会话即回收），再给一条「按 id 删全局副本」的路只会把两种所有制搞混。

- `pie files list`：直接 `GET /files`（`files_remote_list`），**`--all` flag 删掉**。离线 / 没配 key
  时列不出任何东西；本地到底有没有副本要看会话目录。
- `pie files rm <id>`：只删云端（按文件名反查 `file-<hash>.<ext>`），**`--all` flag 删掉** ——
  原来那个「默认只删本地」的无害模式没了。⚠ 删云端会让引用它的历史图在下一次 400 后降级成占位文本（不变）。
- 连坐删掉四样死代码：`collect_files`（`main.rs`，list/rm 的本地扫描，两个消费者都没了）、
  `FileEntry.local`（构造了就没人读，docstring 写的 `files list` 消费者早已不存在）、
  `Session::migrate_image_copies`（存在唯一目的是让本地副本名与服务端老件 `img-…` 对上，`local` 一删即失去意义）
  及其测试。`Storage::store` 的 `Blob` 分支改用 `Storage::session_files`（`files/` 这层目录名只留一处定义）。
- 仍然保留：`sync_files` 比对服务端列表时**永久认双前缀**（`img-` / `file-`）—— 那是服务端名字，改不了。
- `Storage::files()`（全局池）只剩一个用途：**没有会话语境的兜底**（ephemeral 会话 / 单测）。

## 2026-12-01（三）（`system_prompt.rs` 并回 `config.rs`）

用户："`system_prompt.rs` 整体移入 `config.rs` 吧。我本来以为这会有不少代码，现在看就几百行。"

- `SystemPrompt` / `Section` / 五个节常量 / `runtime_state()` / `tagged_file()` 全部搬进 `src/config.rs`
  （新的一节 `// ---- system prompt 的分节`，紧在 `build_system_prompt` 之后）；`src/system_prompt.rs` 删除。
- 全仓 `crate::system_prompt::X` → `crate::config::X`（`session.rs` 26 处、`entry.rs` 7 处、
  `llm.rs` 2 处、`pie.rs` 1 处）；`lib.rs` 少一个模块。
- 分节自己的 5 条测试搬成 `config::tests::prompt` 嵌套模块（断言逐字没改）。

为什么可以并：它 377 行里 130 行是测试，真正的组装逻辑只依赖 `Config` / `Storage` / `prompt_layers`
—— 与 `config.rs` 本来就同源（`build_system_prompt` 曾是这里的函数）。

验证：`cargo test` 561 lib + 6 bin + 13 doc；`cargo fmt --all --check` 干净；绑定编译通过。

## 2026-12-01（二）（插件够得到当前会话：`S.inject_context` / `S.send`）

用户问"插件目前应该访问不了 `Pie` 对吧" —— 对，插件只拿得到 `S`（跨进程）。按讨论补了两条动作，
顺带修掉一个真 bug：

- **`S.inject_context(text, type=…, display=…)`**：把外部事实塞给当前会话的模型（`custom_message`）。
- **`S.send(to, text)`**：替当前 agent 给同一棵树里的另一条会话递话（`children/<名字>` / 树根 / 路径）。
  发给自己会被拒（死循环的种子）。
- 两条都是**排队档**；`aturn` 收尾**再 drain 一次** —— 否则"最后一批工具里注入"会因模型这一轮
  就答完而丢（实测就是这个症状）。
- **修 bug**：`tools_from_spec`（`--tools <spec>`）用 `Registry::empty` 重建工具集，把
  **动作路由表与插件订阅一起换掉了** → 只要带了 `--tools`，插件里所有动作都报「没有这个会话」、
  事件订阅也收不到。新增 `Registry::rebuild_with(defaults)`（保留 `actions` / `extensions` / `owners`）
  并在那里改用它。

验证：`cargo test` 561 lib（+1：父→子 send / 自己拒 / inject 落地）+ 6 bin + 13 doc；
真插件冒烟（`--tools read,probe2`）：`set_model` 与 `inject_context` 回执 `ok`，
`session.jsonl` 里出现 `custom_message`（`display=false`）。

## 2026-12-01（`session.jsonl` 对齐 pi 的三条：逐条用量 / `custom_message` / `tokensBefore`）

用户让对比 `session.jsonl` 的其余部分并"做一下这 3 条"。

- **每条 assistant 回复自带用量**（`Message.usage`，本地字段、`to_api` 不带）：对齐 pi 的
  `AssistantMessage.usage`。会话级 `UsageTracker` 仍是"token 只留最近一次 + calls 累加"的聚合，
  回答不了"这一轮花了多少 / 哪个模型花的"；逐条记上才归得了因。
- **`custom_message`（扩展注入上下文）**：`Entry::CustomMessage{custom_type, content, display}` +
  `Session::inject_context(type, text, display)`（绑定 `p.inject_context(..)`）。投影成一条
  **`synthetic` user 消息**（不计轮数、不当标题），`source = custom:<type>` 标明出处；
  `display=false` → `Message.hidden`，界面不画（TUI 的 `Cell::from_messages` 认它），但请求里照样带着。
  这是"插件把外部事实塞给模型"的通道（之前记的 `S.add_context` 缺口）。
- **`tokensBefore`**：`Compaction::{Turn,Session}` 与 `CompactEvent::{Turn,Session}` 多一个
  `tokens_before`（压之前的 `prompt_tokens`），`/context info` 才能回答"这次压掉了多少 token"，
  而不是只靠 `folded` 条数估。归零的旧会话读时是 `None`（不猜）。

**没搬**：pi 的 `context_edit`（通用改写通道；pie 的 `compaction{tool,drop}` 已覆盖两种用途）、
`label`（书签）、pi 的"单刀压缩"模型（pie 的三级压缩是核心设计）。
pi 的 `usage` 条目是"特殊类别用量"（`kind: "cache_warm"`），pie 的 `usage` 是会话级聚合 —— 语义不同，
没有对齐的必要。

验证：`cargo test` 560 lib（+3：每条回复自带 usage / `inject_context` 投影与 `-r` 存活 /
TUI 按 `display` 画或不画）+ 6 bin + 13 doc；绑定 pytest 97（+1）。

## 2026-11-30（二）（system prompt 落盘也分节：`session.jsonl` 对齐 pi）

接上一条。用户："session.jsonl 这块也对齐（仅限 system prompt 这块）"。

- **`Message::sections`**（`Option<Vec<Section>>`，新增）：那条 system 消息自己带分节，
  `content` 仍是渲染后的文本（发出去的就是它）。它是**本地字段**：`to_api()` 不带
  （与 `source` / `compaction` / `thought_ms` 同一类），所以请求体逐字没变。
  形状是**数组** `[{"name","text"}…]` 而不是 pi 那种 JSON object：顺序是语义（`preamble` 必须
  最前），数组把顺序写进类型，不依赖 serde 的 `preserve_order` 特性。
- **`Entry::System` 是增量 patch**（对齐 pi 的 `diffSystemPromptSections`）：只在提示词真变了时写，
  且**只写变了的节**（`/cd` → 只写 `runtime`）。回放按 `name` 折叠到配置基线之上；压实写全量当新基线。
- **`Entry::System` 改形状**：`{ verbatim: bool, sections: Vec<Section> }`（原来是 `{ text }`）。
  `verbatim: true` = `chat(messages)` 给的整份照抄（只带一个 `preamble` 节）；
  `verbatim: false` = 分层拼出来的快照（`/cd`、`/clear`、`-r` 按配置重建时写，**只在真变了时写**）。
  老文件（`{"type":"system","text":…}` 与更老的 `custom{custom_type:"system"}`）读时归一成
  `verbatim: true` + 一个 `preamble` 节 —— 不重写文件、不动 `format`。
- **重放**：`-r` 时最后一条 `system` 快照决定 `SystemPrompt`（verbatim 或 from_sections）；
  随后按配置重建并比对 —— 配置仍是最终权威（`-r` 之后改了 `AGENTS.md` 依旧生效），
  差别在于"变过的那次"现在留在日志里了（可复盘、可审查）。
- 压实（`rebuild_log`）时把当前 system 快照一并重建，否则压实后 `-r` 就看不到它。

验证：`cargo test` 556 lib（+1：文件里 system 消息带 `sections`、覆盖后 `verbatim:true`、
`to_api()` 不含 `sections`）+ 6 bin + 13 doc；绑定 pytest 96；真会话冒烟 `-r` 回来分节一致。

## 2026-11-30（system prompt 分节化，对齐 pi）

用户："systemprompt 这块全部对齐 pi"。落地的是 pi 的**具名分节 + 渲染**这一半（日志那一半没搬，
见下），新增独立的 `src/system_prompt.rs`（2026-12-01 又并回了 `config.rs`）：

- **分节**：`preamble`（裸文本）/ `project_context` / `memory` / `addendum` / `runtime`；
  渲染成 `<name>\n…\n</name>`，空节整节省略，顺序即渲染顺序。
- **`preamble`** = `Config::system_prompt` > 分层里最深一份 `SYSTEM.md` > 内置 `prompts/system.md`
  （与旧行为一致，只是从"字符串拼接的第一段"变成"第一节"）。
- **`project_context`** = `AGENTS.md` 逐层叠加，**每份都带 `<project_instructions path="…">`**
  （以前只有多层时才加 `# path`，单层时模型拿不到出处）。
- **`memory`** = 全局 `<数据根>/memory.md` + 项目 `MEMORY.md`（最深一份），各带 `<memory_file path="…">`。
- **`runtime`** = `system_prompt::runtime_state()`（只有 cwd）；`Session::refresh_runtime_state`
  从"`rfind("## 运行时状态")` 截断重拼"改成 `set(RUNTIME, ..)` + 重渲染 → **那个字符串锚点常量
  `RUNTIME_STATE_HEADING` 删掉**，设计上不再要求"某一节必须待在末尾"。
- **`AGENTS.md` 候选名照 pi**：`AGENTS.override.md` > `AGENTS.md` > `AGENTS.MD` > `CLAUDE.md` >
  `CLAUDE.MD`（一个目录只取命中第一份）。`override` 用来"本机加规则但不动仓库那份"。
- **新增 `Pie::system_prompt()` / `Pie::system_sections()`**（对齐 pi 的 `session.systemPrompt`）：
  确认"模型到底看到了什么"不用翻历史；绑定同步（`p.system_prompt()` / `p.system_sections()`）。
- `chat(messages)` 开头的 system 仍是 **verbatim**（整份照抄、不加 tag、不落 runtime 节）——
  这条语义没变，只是内部表示从 `SystemPrompt::Verbatim(text)` 出来。

**没搬的三件**（都是 pi 的"日志那一半"，理由记在这里免得以后重复讨论）：
① 分节**落进会话日志**并追加差异补丁 —— pie 的压缩 span 是"相邻两个 user 之间的一切"，
   补丁会被折进摘要；且 pie 的 `-r` 是"按当前配置重建 system"，落盘分节只会变成第二份真相。
② 多 system 消息 + `getCurrentSystemMessage` 回放 —— pie 坚持 `messages[0]` 单条（压缩免疫、前缀缓存稳）。
③ `forceSystemPrompt` 请求期投影、`tools`/`rules`/`docs`/`skills` 节 —— 前者与"覆盖落盘"冲突，
   后者是 pi 的仓库布局与 20+ 工具规模，pie 5 个内置工具用不上。

验证：`cargo test` 555 lib + 6 bin + 13 doc；`cargo fmt --all --check` 干净；绑定 pytest 96。

## 2026-11-30（`send` 改成 async；`wait_input` → `recv`）

用户："`Pie::send` 能变成 async fn 嘛？`Pie::wait_input` -> `Pie::recv`"。

- `Pie::send(..)` → `async fn`：现在**没有 IO**（往内存里的收件箱 push，`await` 立刻返回），
  改 async 是为了与 `recv` 成对、并为跨进程那层留形状（将来写 socket / 等回执不用再改调用点）。
  绑定跟着变成 `await p.send(...)`。
- `Pie::wait_input(..)` → **`Pie::recv(..)`**（绑定 `await p.recv(..)`）：语义不变 —— 收一条发给
  本会话的消息，没有就等到超时；取走的不在历史里，交给 `chat` 才入历史。

验证：`cargo test` 549 lib + 6 bin + 13 doc；绑定 pytest 95；`examples/team.py` 真端点跑通。

## 2026-11-29（八）（`Pie::send`：agent ↔ agent 递话；`Inbox` 一批消息；进程内路由）

接上一条的 `Inbox`：现在**发得出去**了（进程内，仍然没有 socket / 文件 / daemon）。

- **`Inbox` 从"一段文本"变成"一批 `Message`"**：`0..n 条 system + 1..n 条 user`，**最后一条必须是
  user**（否则这一批不构成"一次提问"）。`assistant` / `tool` 一律拒：那是伪造对方说过的话 /
  远程触发工具，两件都不能由外部来做。上限：8 条 / 32 KiB。
  · 注意 system 会被**轮次级压缩**带走（span = 相邻两个 user 之间的一切）→ 想长期生效要重复注入。
- **`Pie::send(to, prompt)`**：`to` 解析顺序 `<树根>/children/<to>` → 自身 `children/<to>` →
  根的目录名或 `"lead"` → `<数据根>/sessions/<to>` → 当路径。找不到 / 自己 / 形状不对 → `Error::Args`。
- **进程内路由表**（`inbox::route/lookup/unroute`）：键是**会话目录的绝对路径**（不是 session id ——
  不同的树里都有 `children/agent-1`，id 会撞）。`Session::at` 登记、`Drop` 注销。
  ⚠ 归一化**纯词法**（相对→绝对 + `.`/`..` 化简），绝不 `canonicalize`：会话目录在 `save` 前不存在、
  且 macOS 上 `/var` 与 `/private/var` 是同一个地方的两个名字。
- **只有一种发送方：另一个 agent**（`inbox::Source { session, name }`）。不做"以人/外部客户端身份旁路投递"
  —— 那是身份伪装，还会让 `turns` 的口径变复杂（用户直接叫停："不要这个，不要过度设计"）。
  所以 inbox 消息**不计轮数、不取标题**：`turns` 只数用户本人问了几句。
- 绑定：`p.send(to, messages) -> int`。

验证：`cargo test` **543 lib**（+3：父→子在下一轮看到 / 子→父 / 危险形状被拒）+ 5 bin + 13 doc；
绑定 `pytest` **92** 例（+1：send 端到端 + 三种报错）。

## 2026-11-29（八）（`fork_named` / `wait_input` / `examples/team.py`）

用户："写个 team.py 例子吧"。为了让例子真的能跑（成员自己等活，而不是父同步拽），补了两处：

- **`Pie::fork_named(Inherit, name)`**（绑定 `p.fork(name=…)`）：子会话落在 `children/<name>`，
  团队里按名字寻址（`send("writer", …)`）。名字只允许 `[A-Za-z0-9._-]`、1–64 字符；
  **重名 → `Error::Args`**（名字是身份，不悄悄覆盖）。判"已占用"看两处：盘上有 `session.jsonl`
  （上次跑过的）**或**进程内路由表里已经有（刚 fork 的还没落盘）。
- **`Pie::wait_input(timeout)`**（绑定 `await p.wait_input(..)`）：等收件箱一条、**取走**并返回。
  和会话内部那条路的分工：`aturn` 开头 `drain_inbox` 是**自动**把收件箱变成历史里的 user 消息；
  `wait_input` 给常驻成员自己取（取走的不在历史里，交给 `chat` 才入历史）。
- `examples/team.py`：lead + 常驻成员（`writer` / `reviewer` / `runner`），成员循环
  `wait_input → chat → send("lead", …)`；lead 派活、等汇报、最后 `__quit__` 散会。
  真端点跑通（两次：1 个任务 / 2 个任务，成员各自回话、汇报回到 lead）。

验证：`cargo test` **544 lib**（+1：`fork_named` 重名被拒 / 空收件箱超时 / 取走后为空）++
5 bin + 13 doc；绑定 `pytest` **93**（+1 同上，走真 asyncio）。

## 2026-11-29（七）（`Chat.then` 收 async 回调；`Round` 口径对齐；goal/round-driver 示例）

用户问"能不能用 `chat.then` + 异步函数模拟 user_agent 做 goal + round-driver"。查出来三处挡路：

- **Python 的 `then` 回调原本只能同步**（`cb.call1` 之后直接 `extract::<String>`）→ `async def` 返回的
  协程被当成"没返回" → **链静默结束**。现在：检测 `__await__`，用
  `tokio::get_current_locals` + `into_future` 在 asyncio loop 上 await 完再取返回值。
  回调抛异常也不再静默：打 traceback + 这一段结束。
- **`Round.index` 两个口径**：`then` 传的是"已跑完的回合数"（第一个调用拿到 1），`on_turn` 传的是
  "刚跑完那一轮的编号"（0 起）。现在统一成后者（第一个 `then` 拿到 0）。
- **`then` 的 `messages` 恒为空**（注释写"本轮新增"，实际是 `Vec::new()`）→ user_agent 看不到
  "模型刚才干了什么"。现在传**上一轮**的增量（`on_turn` 仍传当轮）。

顺带：`examples/goal_driver.py` —— goal 状态落 `goal.json`、外部判据跑 `--check` 命令、
`user_agent` 是 async（观察 → 判判据/预算 → 用 `p.llm` 合成"用户下一句"），
`--resume` 接着上次轮次跑。对应 dsh 的 `goal` + `goal-round-driver`。

顺带钉死一条不变量：**链的第一步必须是 `chat(..)`**。`then` 的回调拿的是"刚跑完那一轮"的编号与
答复，链首就 `then` 的话那条 round 是假的（index 0、answer 空）——现在一开始就 `Error::Args`
（Python 绑定早就这么校验，Rust 侧补上）。

验证：`cargo test` 533 lib（+1：链首不能是 then）+ 5 bin + 13 doc；绑定 `pytest` **91** 例
（+2：async 回调真的被 await、回调抛异常打 traceback 且链结束）。

## 2026-11-29（六）（删 `S.tool_state`：钩子不读别人的账）

`S.tool_state`（事件帧里的 `ctx["state"]`，只读）是 `717219a` 把状态按归属拆开时"改名保命"的
遗留视角。查了一圈：**没有任何消费者**（docs/examples/tests 里只有"我们保留了它"的说明），
而且它在工具 handler 里**恒为空**（工具那侧的 `_Proxy` 只收 `{session_id}`），只会误导读代码的人。

- 删 `S.tool_state`；事件帧**不再下发工具状态**（只留 `hooks`，按归属分给各插件）。
- `extension_ctx` 里那个"按事件分级带 state"的逻辑一并简化；`state_object()` 失去唯一消费者 → 删。
- 文档：`docs/extension.md` 的 `S` 说明改成"`S.state` 工具/事件都可写、返回时整份交回；
  **没有**读别的工具状态的入口"；`docs/sdk.md` 那条历史说明同步。

验证：`cargo test` 532 lib（`extension_ctx` 用例改为断言"没有 `state` 键"+"增量不带 hooks"）
+ 5 bin + 13 doc；`pyplugin` 21 条全绿；绑定 `pytest` 89 例；宿主冒烟：`S.state` 在事件里可写、
`hasattr(S, "tool_state")` 为假。

## 2026-11-29（五）（Python 绑定对齐 Rust；`tools` 的空/不给分开）

审了一遍绑定与 Rust 的公开面（`Pie` / `Chat` / `Batch` / `Session`），并按用户的两个口径改：

- **`tools()` 的语义**：`None` / `""` = **一个工具都没有**；`"builtin"` = 内置全量；不给 = 全量。
  之前 `tools_from_spec(Some(""))` 与 `None` 一样走全量，反直觉。`pie.Registry()` 一直是空表（无工具）。
  Python 侧 `Pie.tools` / `Chat.tools` / `Batch.tools` 统一收 `None | "" | "builtin" | spec | Registry`。
- **修一个真坑**：`p.tools(..)` 之前只在**建会话时**读 `resolved_tools()` → 对**已有**会话静默无效
  （`p.clone().tools("read").chat(..)` 请求里还是旧的那套）。现在 `Inner::turn` 每回合把默认工具集同步进
  会话（与模型同步同一个理由），`Chat::tools` 那一步同时改会话与 `Pie` 默认（否则「从这一步起」活不过一回合）。
- **绑定补齐**：`Pie.temperature` / `Pie.max_tokens` / `Session.retry` / `Session.thinking_levels`；
  `Session.turn` / `aturn` / `turn_future` 的 `input` 也吃消息列表（= Rust `aturn_messages`）。
- **`pie.LlmOptions` 改成值类型**：关键字实参构造 + 只读属性，删掉 5 个链式 setter
  （Rust 那边明确「不给链式 setter，那就是第二个 builder」）。
- 文档：`docs/python-bindings.md` 加一节「与 Rust 面的对齐」，写清**故意不绑**的三项
  （`Pie.summary` / `models` / `balance`）与两处**命名漂移**（`stop` = `cancel`、`set_tools` = `tools`）。

验证：`cargo test` 532 lib（新增 `pie_tools_apply_to_an_existing_session`）+ 5 bin + 13 doc；fmt 干净；
绑定 `pytest` 89 例（新增 5：tools 的 None/""/builtin/Registry、`Pie.temperature/max_tokens` 真进请求体、
`Session.aturn` 吃消息列表、`thinking_levels` 回退四档、`LlmOptions` 拒未知 `response_format`）。

## 2026-11-29（四）（entry 扁平化：`system` / `usage` / `compaction_event` 升成一等类型）

用户拍板：“缩减层级：`custom(system)` → `system`、`custom(usage)` → `usage`。”落地：

- `Entry` 从 6 种变 9 种：`message` / `llm_change` / `cwd_change` / `title` / `compaction` /
  **`system{text}`** / **`usage{…}`**（带类型，不再走 `Value`）/ **`compaction_event{event}`** / `custom`。
- **`custom` 只剩 `tool:<owner>`**（owner 是插件/工具名，动态，静态变体覆盖不了）。
- **老会话读时归一**（`entry::parse` → `upgrade_legacy_custom`）：`custom{custom_type:"system|usage|compaction_event"}`
  就地变成新变体，**文件不动、不重写**（append-only 不变，`format` 仍 3）。
- 顺带删掉 `Projection.state`（`HashMap<String, Value>` 的 grab-bag，唯一消费者是个测试）；
  `cli.rs` 的 `sessions -l` 直接读 `Entry::Usage`；`SYSTEM_CUSTOM` 字符串常量与 `data.get("text")` 探测消失。
- 附带把语义差别写明了：`system` / `usage` / `custom(per owner)` 是 **last-wins**，`compaction_event` 是**累积**。

验证：`cargo test` 531 lib（新增 2 条：所有变体的 round-trip、老 `custom` 三种的归一）+ 5 bin + 13 doc；
`cargo fmt` 干净；绑定 `pytest` 84 例（API 未变）。

## 2026-11-29（三）（改 system prompt 的唯一入口 = `chat(messages)` 开头的 `system`）

用户拍板：“我需要可以修改 system_prompt，但没必要加两个接口（`.system_prompt` / `.append_system_prompt`），
`Pie::chat(messages)` 就很合适。”落地：

- **`chat(messages)` 开头的 `system` 就是发出去的那条 system —— 照抄，一个字都不加。**
  `SYSTEM.md` / `AGENTS.md` / 记忆 / `append_system_prompt` / 运行时状态**全不拼**，
  `refresh_runtime_state` 也跳过（否则第一轮干净、第二轮又冒出一节）。多条 `system` 按 `\n\n`
  合成一条；**中段**（非开头）的 `system` 仍是普通消息。
  （最初实现成“只换基础层、其余层照旧拼”——用户否掉了：`chat([sys, user])` 要的就是 `[sys, user]`。）
- **覆盖落成 `custom{system}`（last-wins）**：`-r` 载入、`/clear`、`rebuild_log`（压实）都认它。
  不落这一条的话，用户注入的提示词会在恢复会话时**静默消失**（比一开始就不支持更坏）。
  值没变就不重写 → 不搅服务端前缀缓存。
- 不传 `system` 时照旧按层拼；`Config.system_prompt`（进程级默认，`#[serde(skip)]`）只在这条路上生效。
- 绑定：`Pie.chat` / `Chat.chat` 都收 `str | [{role, content}, …]`（以前只收 `str`）。

验证：`cargo test` 530 lib + 5 bin + 13 doc（新增 3 条：system 被照抄 / 中段 system 不换 / 覆盖跨
`save`+`load` 存活）；绑定 `pytest` 84 例（新增一条按请求体断言 `messages[0] == {"role":"system","content":…}`）；
真端点冒烟：`chat([{system:"只会说收到"},{user:"你好"}])` → 请求里就是这两条，回「收到」。

## 2026-11-29（二）（SDK 收敛：删 `Llm` / tape / cache，`Chat::then` 收 async 闭包）

用户拍板：“tape/cache 全删”、“`Pie::llm()` 删了，方法并入 `Pie::chat(..)`”、
“不保留 `until`”。落地结果（`aba295c`）：

- **删 `Llm` 类型与 tape/cache**：`Tape` / `recording` / `Cache`（四档）/ `Hits` / `ChatIntercept` /
  `ModelCall` / `tape_key` 全没 → 请求路径上不再有中间层；`Stats.cache_hits|tape_hits`、
  `Judgement.cached`、`Session::intercept_with`、绑定侧 `Pie.cache|tape|recording` 一起删。
  代价：测试不能再“录一次回放”，改成按顺序回话的假端点（`seq_endpoint`）。
- **无状态调用 = `Pie::llm(prompt, LlmOptions) -> Completion`**（另加 `json::<T>` / `choose(.., choices)` /
  `judge(..)`；`yes` 零消费者直接删）。发送前跑 `validate_batch(.., pending_ok = false)`。
  `LlmOptions` 是值类型，**不给链式 setter**（那就是“第二个 builder”）。
- **`Chat` 重写（8 个方法）**：`chat(impl Into<Prompt>)`（入队即校验）、`then` 收 async 闭包
  （`Fn(Pie, Round) -> impl Future<Output = Option<String>>`，装箱藏在库里）、`tools` / `max_turns` /
  `max_steps` / `parallel_tools` / `on_turn` / `run`。`Round` 瘦成 `{ index, stage_index, answer, messages }`
  （两个 index 0 起，`messages` = 本轮增量）。
- **`then` 的语义**：一段策略，`Some(s)` = 注入一条 user 再跑一个回合并**再问这个闭包**，
  `None` = 这一段结束、走队列里的下一步；含 `then` 的链必须配 `max_turns(n)`（在租会话**之前**校验）。
  这样“扮演用户 / 评审 / 观测”就是一个闭包，**不需要额外的 driver 类型**（`drive` 只是 `Chat` 的循环）。
- **`Session`**：`aturn_messages(msgs, ..)` + `TurnInput::Messages`（一批消息跑一个回合）。
- **历史尾巴悬空的 `tool_calls` 自动续跑**：把“执行一批工具 + 回填历史”抽成 `run_tool_batch`，
  `aturn` 每步开头发现尾巴挂着未回应的 `tool_calls` 就先补跑那批（打一条 warn）。
  修掉一个真坑：`-r` 一个工具跑一半崩掉的会话以前是**永久 400**（`insufficient tool messages`），
  只能 `/clear`；现在自动接上。
- 绑定同步：删 `py.Llm`；`Pie.llm(messages, options)` / `.json` / `.choose` / `.judge`；
  `py.Chat.then(cb)` 回调返回 `str | None`（`cb(index, stage_index, answer, messages)`）。

验证：`cargo test` 527 lib + 5 bin + 13 doc；`cargo fmt` 干净；绑定 `pytest` 83 例全绿。

## 2026-11-29（文档投递实测修正 + 去掉 vision / 模型白名单 + 20 文档预算 + 全仓 fmt）

真端点实测（1 页 PDF + 若干 8–64 token 探针）暴露了文档通路的三个事实，代码按实测改：

- **附件不再挂 tool 消息**：tool 消息里的 `file` 块服务端**只当图片** —— 文档（`text_recognition`）
  回 `the following file_ids were uploaded for OCR and cannot be used as images`，`user_data`
  文本文件回 `You have uploaded an unsupported image…`。也就是说 `read` 一个 PDF 之后下一轮 request
  必 400（且文案不在 `STALE_FILE_HINTS` 里，不会自愈）。改成：tool 消息只放正文，紧随其后一条
  `synthetic` user 消息带 `[{type:text},{type:file,file_id}]` —— 图与文档**同一条路**
  （`Message::user_with_attachments`，`tool_result_with_attachments` 已删）。
- **每请求最多 20 个文档块**：21 个返回 `Too many documents: max 20 file parts per request, got 21
  (repeated references to the same file_id count separately)` —— **重复引用也计数**，**图片不计数**
  （21 张图 tool / user 消息都 200）。历史只增不减 → 超过后每轮都 400，于是新增
  `Session::enforce_document_budget`（上传/同步时把 `file_id` 记进 `doc_files`，超限就把最老的
  降级成占位文本；另加 `LlmError::is_file_limit_error` 兜底：认不出哪些是文档时按 400 再压一次）。
- **删掉 `model_supports_files` 白名单**（`FILES_API_MODELS` / 绑定侧同名函数一起删）：能力判断本来
  写死两个模型名，`deepseek-v4-flash` 之类会被判成「不吃 `file` 块」而静默不投递文档。现在只看
  `[files] api`。顺带记录：`GET /models` 其实已返回 `input_modalities` / `context_window` /
  `max_output_tokens` / `effort.supported_levels`（text-only 的 `deepseek-v4-pro` 收图不报错，只 +5 token）。
- **删掉 `vision`**（`Config.vision` + `tools.read._vision` + 绑定 getter/setter）：图送不送由
  `[files] api` / `image_fallback` 决定（两者都 false = 完全不送图）；老配置里的 `vision` 键在
  `migrate_legacy_files` 里移除并告警一次。
- **超时统一到 `timeout_seconds`，默认 60 → 120**：`DOC_UPLOAD_TIMEOUT_SECS`（300s 外层包 `send_json`）
  已删 —— 它本来就没生效（内层 `send()` 的 60s 早就把「上传 + 等响应头」卡死了），大文件慢网必超时。
  现在文档与非文档一条路。
- 顺带：全仓 `cargo fmt --all`（`6ce1bb1`，纯格式）+ MEMORY/docs 整理入库（`1a0f83e`）。
- **能力信息改从服务端拿**（同日晚些）：`GET /models` 其实返回 `context_window` / `max_output_tokens` /
  `input_modalities` / `effort.supported_levels`（之前只解析了 `id`）。于是：
  `llm::ModelInfo` 解析这些字段；`context_window = "auto"`（`0` 也算）= 问服务端、拿不到回退
  1,048,576；`reserved_tokens` 按服务端 `max_output_tokens` **夹住**（实测 `400000 → 400
  the valid range of max_tokens is [1, 393216]`，以前一个写错的配置会让每个请求都 400）；
  `/thinking` 的候选改成 `none` + `supported_levels`（拉不到回退本地四档，**不拿它拦 `-t`** ——
  `xhigh`/`minimal` 实测服务端照收）。显式写了 `context_window` 不发这次请求（省一次往返）。

验证：`cargo test` 534 lib + 5 bin + 14 集成全绿；真端点跑通两条路（PDF 读出正文、PNG 答"红色"），
会话文件里 tool 消息是纯文本、附件在紧随的 `synthetic` user 消息里。

## 2026-10-31（会话变成目录 + `meta.state` + 插件 state 通道 + subagent 平级）

按 `docs/session-state.md` 的定稿落地（设计意图见那份文档，这里只记「实际做了什么 / 改掉了什么」）：

- **会话 = 目录**（`3aeb5dc`）：`sessions/chat-<ts>/{meta.json, messages.jsonl, context/, windows/}`；
  首次 `save` 才建目录，写入顺序 `meta → messages`（宁可重复不可丢失）；`Storage` 长出
  `write_file`（覆盖语义）与会话路径助手，`store` 加作用域（`Blob` 全局、`Raw`/`Window` 必须给会话目录）。
  全局 `context/`、`windows/` 与 `pie context info|verify|gc` 一起删除；`-s` 指向旧 `.jsonl` 直接报错。
- **`meta["state"]`**（`2c6ce3d`）：内置 `repl`（`blocks` 供 prompt、`images` 供画布）+ 插件工具的裸 JSON。
  不抽 `Persisted` / 注册表（就一个内置条目）；`reset` 清 state、`/clear` 不动。
  `Session.files` 降级成**运行时缓存**（不落盘、首次用图时 `GET /files` 对一次账、上传名 `img-<hash><ext>`）；
  `files list` 改磁盘口径、新增 `files rm`、**删掉 `files gc`**（引用索引失效后会误删）。
- **插件 state 通道**（`99eea76`）：Python 工具把 `S` 声明成第一个位置参数（`S: SessionProxy`），
  `S.state` 可读写、调用返回时整份提交；事件回调统一成 `fn(S, event)`（**破坏性**），事件帧按分级带
  state、事件里 `S.state` 只读。Shell 契约 v3：stdin `{"args","state"}` 进、`header! { "state": … }` 出
  （宿主摘掉，模型看不到），新增 `PIE_SESSION_ID` / `PIE_SESSION_DIR`。
- **subagent 平级**（`0afb027`）：子会话就是普通会话 + `meta.parent`；`sessions -l` / `-r` 只认
  `parent == null`，`-s` 显式打开即接管（清 `parent`）；绑定加 `Session.new(parent=…)` 与
  `pie.session_dir(id)`；`examples/subagent.py` 用插件形式实现（工具白名单 = 内置，结构上不会递归）。

验证：`cargo test` 346 lib + 4 bin 全绿，`fmt` / `clippy --all-targets` 干净；绑定 `maturin develop`
后 `pytest` 36 例全绿（顺带修了一条跟不上「配置文件优先」的旧用例）。

## 2026-10-27（工具输出协议 v2：`header! { … }` 块 + `status` 四态 + 统一子进程管线）

头区从「一行一个 `[key=value]`」换成 **`header! { … }` 结构块**（`src/header.rs`：严格 JSON
object、0 键不输出、1 键单行、多键多行；块与正文之间空一行）。理由：头区是**元数据**，以前
它是散文（`[行 1-2，共 5 行]` / `[已截断：可用 offset=3 继续读]`），模型得先读懂中文才知道
该干嘛、程序要拿里面的数字只能正则。现在键就是事实：`lines` / `total` / `next` / `replaced` /
`wrote` / `saved`（+`bytes`）/ `image` / `repl` / `defined` / `new` / `status`。

- **展示层剥头区**：TUI 消息流、REPL 画布、旧会话回放都走 `header::strip_headers`（给人看的
  只有命令输出）；模型拿到的仍是完整文本。压缩落盘指针也换成同一形状
  （`header! { "saved": … }`，工具级 / 轮次级一样），`full_history` 展开时按 `split_header_body` 拼回。
- **`ToolOutput.failed: bool` → `Status` 四态**（`Success` / `Failed` / `Cancelled` /
  `Timeout { secs }`）：取消与超时是一等状态，不再靠「正文 == `CANCEL_TEXT`」或退出码
  `128+信号号` 猜（后者与「程序自己 exit 137」不可区分，已删）。`TurnEvent::ToolResult` /
  `Message` 都带 `status`（旧会话的布尔 `failed` 走 `legacy_failed` 兼容读），TUI 画 ✓/✗/⏹/⏱。
  唯一自动补的头：**零输出失败** → `status: "failed"`（否则模型只拿到空串）。
- **子进程管线收敛**：`spawn_shell` 里散着的「独立进程组 + stderr 并进 stdout + 读两根管道 +
  超时/取消杀组」→ `tools::{grouped, collect}` + `Ended`（Done / TimedOut / Cancelled，
  **三态都保留已读输出**）。`bash` / shell 插件 / TUI 的 `!cmd` 共用这一份；bash 超时时正文附
  已读输出的**尾部 20 行**（以前超时把所有输出都丢了）。
- **多模态投递**：传图决策从「模型名白名单」改成显式 `Config.vision`（默认开）；
  `Session::settle_output` 在**构造消息之前**备齐附件 —— `files_api` 开着就上传拿 `file_id`
  （历史里只存 id），否则 / 上传失败 → **内联 base64**（`image_url` data URI，上限 8MB）。
  删掉 `attach_read_images` / `record_repl_images`（「先 push 纯文本、再按下标改 content」那套簿记），
  `Message::tool_result_with_attachments` + `Delivered` 一次成型。
- **shell 插件契约 v2**（推翻了 2026-10-26 那两个决定，旧的「没有 stdin 通道 / 没有状态目录」作废）：
  ① argv 只带**顶层标量**（bool → `1`/`0`、数字按 JSON 字面量）；② 数组 / 对象与完整 args 走
  **stdin 一行 compact JSON**；③ `PIE_ARG_<键名>` 仍导出（老脚本兼容）；环境另给
  `PIE_STATE_DIR`（`$PIE_HOME/state/<工具名>`，跨调用状态唯一去处）与 `PIE_PLUGIN_DIR`，
  `PIE_TOOL_NAME` → `PIE_TOOL`。stderr 并进正文（与 bash 一致）；头区 `image` = 要送给模型的图
  （脚本截图不必再让模型 `read` 一遍）。`wait_script` / 自带的 `Ended` 删掉 → 用 `tools::collect`。
- **配置**：`SYSTEM.md` / `AGENTS.md` / `MEMORY.md` 的解析与读取搬进 `Storage::prompt_file`
  （返回 `PromptFile { path, text }`，项目记忆拼进 prompt 时带完整路径）；`api_key` / `base_url`
  改成**配置文件优先、`OPENAI_*` 只兜底**（以前无条件覆盖）。
- **CLI**：`pie files upload <路径>`（只调 Files API，不写会话记录、不落本地副本）。
- **提示词 / 示例**：`prompts/system.md` 精简（删掉工具清单与「核心原则 / 工作流程」，改写
  `header!` 与压缩指针）；`examples/ohos_vision.sh` 跟到 v12（argv + `header! image` + 网格默认
  0.01 + JPEG 主路径）。

验证：`cargo test` 343 lib + 4 bin 全绿，`cargo fmt --all --check` / `cargo clippy --all-targets`
干净。提交拆成 6 个（config 提示词 / config env / cli upload / 工具协议 v2 / prompts / examples）。

## 2026-10-27（修：tool 消息里的图被 `to_api` 吞成空串 —— 模型根本收不到 `read` 读的图）

用户：「模型对图片的描述完全不对！」—— 上传链路本身没问题：`read` 产出 `Attachment::Model` →
本地内容寻址副本 → Files API 拿到 `file_id` → `Session::attach_read_images` 把那条 tool 消息的
content 换成 `[{type:text, 原正文}, {type:file, file_id}]`（2026-10-08 的设计，`file` 是扁平的）。

**断点在发请求那一步**：`Message::to_api()` 的 `tool` 分支只认 `Content::Text`，`_ => String::new()`
→ `Content::Parts` 整条被吞成空串。于是请求体里那条 tool 消息 `content: ""`：图到不了模型，
连那行 `[图片已读取: …]` 也没了 → 模型只能瞎编（“描述完全不对”的来源）。

- 修法：tool 分支按 `Content` 原样透传（`Text` → string / `Parts` → array / `None` → `""`；
  不能给 `null`，API 不收）。
- 顺带修 `Session::attach_read_images`：`msg.content.take()` + 模式匹配会在形状不符时
  （重复处理 / 已经是 parts）先把 content 置空再 `continue` → 正文永久丢失；改成先借后写。
- 回归测试 `llm::tests::tool_message_passes_content_parts_through_to_the_api`（parts 原样透传 +
  无 content 仍是空串）。

验证：`cargo test` 329 lib + 4 bin 全绿、`cargo fmt --all --check` / clippy 干净；真机端到端
（真 API + `deepseek-flash`）：造一张写着 `7391` 的 PNG → `cargo run -- "用 read 读 …, 只回答 4 位数字"`
→ 答 `7391`（修复前这条 tool 消息在请求体里是空的，模型只能猜）。

- 顺手：`examples/computer_use.sh` 已不在工作树里（用户删的，内容没进过 git、找不回来）——
  README 与 `shplugin::tests::repo_examples_parse` 不再引用它：那个测试改成**扫 `examples/*.sh`**
  （加一个示例不用回来改测试），保留的示例只有 `examples/ohos_vision.sh`（最小形状）。

## 2026-10-26（bash 的 stderr 在 Windows 上没人读 → 命令可能被卡死）

`spawn_shell` 一直给子进程开两根管道，但**只有 unix 上**把 stderr `dup2(1, 2)` 并进了 stdout；
Windows 没有 `pre_exec` / dup2 → 那根 stderr 管道**没人读**。后果：命令往 stderr 写满管道缓冲
（约 64KB）就自己卡住（等超时/取消才解开），而那些字一个都看不到（`Bash::call` 只读了 stdout）。

- 修法：`Bash::call` 与 TUI 的 `!cmd`（`tui::app::exec_shell`）都**同时读两根流**，读完把 stderr
  接在 stdout 后面（Windows 上顺序不保证，但字不丢、也不卡；unix 上那根 fd 已在子进程里被 dup2
  换掉 → 读到立即 EOF，行为与以前逐字相同）。
- 读管道的循环提到 `tools::drain_lines`（**两个**消费者：`Bash::call` 与 `exec_shell`，
  以前是同一段 `read_until` 抄两遍）。
- 回归测试 `stderr_is_drained_even_when_it_is_a_separate_pipe`：往 stderr 写 30000 行（远超管道
  缓冲），带 20s `timeout` —— 卡死会变成一条失败断言而不是挂住测试套件。
- 平台边界写进 `spawn_shell` 的文档：unix = 一条流（顺序稳定），Windows = 两条流（调用方必须都读）。
- 顺手修掉一个并行跑的假失败：`log::tests::installed_sink_takes_over_until_dropped` 断言的是**进程级**
  唯一那个 sink 的全部内容，别的用例（`shplugin` / `pyplugin` 的「坏脚本跳过」告警）同时 `warn`
  就会让它随机红。现在只比较**本用例自己那几条**（`[retry]` / `流式请求`）。

## 2026-10-26（shell 写的工具：`shplugin`）

用户：「我想要做基于 shell 脚本的 tool，因为这样可以不需要安装任何 python 依赖，在环境受限时比较有用。
首先 schema 放在 shebang 注释后面，然后 shell 工具的参数是不是可以做成命令行参数的形式（而不是环境变量）？」

`shplugin` 落地（契约 `docs/sh-plugins.md`，示例 `examples/computer_use.sh` / `ohos_vision.sh`）：

- **位置**：`<root>/plugins/*.sh`（与 `.py` 同一个约定目录，存在即加载）。启动只读文件头，
  一次调用才 spawn 一个脚本 —— 无长活宿主、无解释器依赖。
- **schema 住 shebang 后面那段注释里**：`# schema! { … }`，到括号配平为止（`{`/`[` 算一层，
  **字符串里的不算** —— 否则描述里一个 `}` 就把块截断了；第一版正是踩了这个坑），每行剥 `#` + 一个空格。
  认 `description`（字符串或数组）/ `parameters` / `timeout_seconds`（默认 120）/ `name`（默认文件名主干）。
  理由：脚本自己就是全部事实 —— `./tool.sh` 手工跑与 pie 加载看到的是同一份文件，不需要清单。
- **参数走命令行（这是本轮的拍板）**：`--名字=值`，名字与 schema 属性名逐字一致（`--max_items=20`，
  **不做 `-`/`_` 转换**）、**只带这次调用里给了的**（缺的用脚本自己的默认值）、**永远 `=` 不空格**
  （值可以为空 / 带空格引号换行 / 以 `-` 开头；不经 `sh -c`，没有三重解释）。理由：
  一条调用在日志与 `ps` 里自解释、拷出来就能手工重跑（这正是 shell 工具好在哪里的地方）；
  而「私有参数 `_hdc`」本来就是**站点配置**（不是这次调用的输入）→ 继续走环境 `PIE_CFG_hdc`。
  代价是每个脚本要多写 10 行 `while [ $# -gt 0 ]; case`，靠文档里的模板摊平。
- **砍掉了 patch 里的 stdin JSON 通道**：两条参数通道必然分叉（哪条优先？不一致时谁对？）；
  数组/对象走 `--tags=["a","b"]`（脚本要就自己 `jq`）。
- **砍掉了 patch 里的 `PIE_STATE_DIR`**（用户点出来的：「shell 工具还能有 state？」）：一次调用一个进程，
  跨调用状态该不该有、放哪儿、怎么清全是**脚本自己的事**（要就自己 `mkdir -p "$PIE_HOME/state/…"`）；
  给壳体加一层状态目录 = 又多一种没人 GC 的磁盘概念。环境只给 `PIE_HOME` + `PIE_TOOL_NAME`。
- **输出/成败**：stdout = 正文；stderr **只在 `exit≠0` 时**追加进正文（成功时那是噪声）；失败且静默 → 补
  `[exit=N]`；超时与 `Esc` 杀**整个进程组**；超限走 `ToolBody::fit` 落盘。均与 `bash` 同一套。
- **进程管线整条住 `shplugin.rs`，不动 `tools.rs` 的既有代码**（用户点出来的：「你写 shplugin 为什么要改
  tools.rs?」）。第一版把 `spawn_shell` 拆成 `spawn_candidates` + `prepare`、把 `Bash::call` 改成用共用的
  `collect` —— 那是拿「新功能」当理由重写了 `bash` 工具的执行路径。现在的分工照 `pyhost` 的先例：
  **每种插件后端自己的进程管线住自己的模块**（`pyplugin` 用 `pyhost`，`shplugin` 用自带
  `spawn_script` / `wait_script`），`tools.rs` 只答「一个工具长什么样」（`Registry` / `ToolOutput` /
  `ToolBody::fit`）。后果是 55 行与 `Bash::call` **形似而非同一份**：那个是「一条命令、一条流、`bash -c`」，
  这个是「一个脚本文件、两根流、exec」—— 真正共用的只有两条口头约定（杀组、退出码口径），
  而原语（`cancel::kill_group`）与口径（`tools::exit_code`）仍然各只有一份。
- `tools.rs` 的改动缩到**纯新增**：`pub fn valid_tool_name`（名字规则现在两个插件后端共用，
  而「工具名能长什么样」本来就是注册表的规矩）+ 几处把「Python 工具」改口成「插件工具」的注释/局部变量名。
  `spawn_script` 也不再借 `tools` 的候选表：脚本**可执行就直接 exec**（认 shebang），否则用 `sh` 跑 ——
  脚本工具的目标本来就是「哪台机器都有 sh」，要 bash 特性就自己 `chmod +x` 写 shebang。
- `Storage::python_plugins()` 改名 `plugins()`（一个目录装两种插件）。

- 示例里把三种文件的去处分开了（用户问的：「ohos_vision 需要 state_dir 吗？写 /tmp 不行吗？」——
  不需要，它一个跨调用的东西都没留）：`ohos_vision` 的临时件全走 `mktemp -d`（退出即删），
  只有最终那张图 `mv` 进 `$PIE_HOME/files/`；`computer_use` 只有「上次看到哪些标签」是真状态，
  落 `$PIE_HOME/state/computer_use/last-labels.txt`，它拉回来的 dump 与 jq 中间表挪进 `mktemp -d`。

验证：`cargo test` 326 lib + 4 bin 全绿（新增 10 例：schema 块解析 / argv 与环境分拣 / 两条流的成败 /
超时与取消 / 落盘 / 直接 exec / 坏文件跳过 / 仓库示例可加载）；假端点驱动真回合：
`tools[]` 里有 `hello`、模型改它用的 `tool_calls` → 脚本收到 `--who=pie --loud=true` → 工具消息回模型；
`examples/computer_use.sh` 的离线模式（本地 dumpLayout.json）实际跑通。

## 2026-10-22（去掉 bash 的 `[exit=N, os=…, shell=…]` 头：成败改走结构化字段）

用户：「感觉 bash 返回的 header 其实没有必要。如果命令失败，命令应该会给出失败信息。
所以我们只需要区分 bash 执行是否出错（便于 tui 分开渲染）是不是就可以了？」

对，而且这跟仓库里早先删掉 `extract_spill_path`（文本嗅探 → 结构化 `Compaction`）是同一个方向：

- `ToolOutput` 加 `failed: bool`（`Err` 文本化、shell 非 0、超时、解释器抛异常都置它）。
- `TurnEvent::ToolResult` 加 `failed`（线上 / 绑定 dict 同名键），TUI 据此画 ✗/✓
  —— 新增 `pane::tool_status_flagged(text, failed)`；`pane::tool_status(text)` 只剩
  「**旧会话**回放时嗅 `[exit=…]` / `[工具错误]`」这一个用途。
- tool 消息落 `Message.failed`（`skip_serializing_if = Not::not`，不进 API）→ `-r` 回放也判得准；
  `full_history` 展开工具级压缩时一并带过去。
- bash 的正文：**失败且没输出**才补一行 `[exit=N]`（`grep -q` / `test` / `false` 这类：
  不补的话模型只拿到空串，分不清成败）；有输出的失败一个字都不加 —— 原因在命令自己的 stderr 里。
  `spawn_shell` 不再返回「用的是哪个 shell」（正文里已经不写它了）。

验证：`cargo test` 316 lib + 4 bin 全绿。假端点驱动真回合（macOS + 模拟器）：
`ls /nope` → `✗` + `ls: /nope: No such file or directory`（无头）；`false` / `exit 42` /
`kill -9 $$` → `[exit=1]` / `[exit=42]` / `[exit=137]`；`echo hi` → `hi`。

## 2026-10-22（bash 的 `exit=N` 是 shell 的退出状态，不是 errno；信号杀改成 `128+N`）

用户：「bash 出错时退出码基本都是 1？本来期望有 os error 之类的描述（例如 permission denied）」。

- `exit=N` 是**命令自己 / shell 的退出状态**（POSIX 约定：一般错误 `1`、找到但执行不了 `126`、
  命令不存在 `127`、被信号杀 `128+N`）——它**不会**装 errno。想看的「Permission denied」这类
  是命令打到 stderr 的文字，pie 一直照原样带回正文（`sh` 的 stderr 已 `dup2` 进 stdout）。
  设备实测：`ls` 一个 `chmod 000` 的目录 → `[exit=1, …]` + `ls: …: Permission denied`；
  `nonexistent-cmd` → `127` + `inaccessible or not found`；`exit 42` → `42`。
- 真正缺的只有一处：**被信号杀掉**时 `ExitStatus::code()` 返回 `None`，以前一律写 `-1`
  （模型既不知道是信号也不知道是哪个）。改成 `tools::exit_code(...)` = `128 + 信号号`
  （`kill -9` → 137，与用户在自己终端里 `echo $?` 看到的一致），`Bash` 与 TUI 的 `!cmd` 共用。
- 为什么多数命令都是 1：coreutils / toybox 的失败码本来多是 1（GNU `ls` 用 2）；另外
  `a | b` 只取最后一段、`a; b` 取 b、`a && b` 短路时是 a —— 这些是 shell 语义，不是 pie 改的码。

## 2026-10-22（`pie-transcript-*` 在临时目录里攒了一堆）

用户：「模拟器里 `/data/local/tmp` 下面一堆 `pie-transcript-*`，这是为啥？」

它们是 `repl` 的 `history()` 读的**转录快照**（`Session::write_transcript` 每轮开头重写
`temp_dir()/pie-transcript-<会话路径 hash>.jsonl`，路径经 `PIE_TRANSCRIPT` 交给解释器）——
会话文件只在退出 / `/save` 时落盘，会话进行中根本不存在，所以得快照一份。

攒起来的原因：一个会话一份，而临时目录不保证被清（macOS 的 `$TMPDIR` 靠系统偶尔清，
OHOS 的 `TMPDIR` 就是 `/data/local/tmp`，永远没人清）。

改法：`impl Drop for Session` 里删掉快照与残留的 `.tmp`（只在本会话活着时有意义）。
崩溃 / 被杀那几份清不掉，接受（进程都没了，跑不到 drop）。
不做「按天数扫一遍临时目录」：为了极少数残留加一层 GC + 并发会话的误伤风险，不值。

## 2026-10-22（OHOS 上 bash 工具只回一句 `Permission denied`：`bash` 不存在 + execvp 报 EACCES）

现象（OHOS 模拟器，TUI 修好后）：模型跑 `bash` 工具（如 `date`）→ `启动失败: Permission denied (os error 13)`。

根因：

- 那台机器 PATH = `/usr/local/bin:/bin:/usr/bin`，而 `/usr`（含 `/usr/bin`）对 shell 域**不可读**：
  `ls /usr/bin` 回 `Permission denied`；真能执行的只有 `/bin/sh`（toybox）。
- `execvp("bash")` 扫 PATH 时，`/usr/bin/bash` 这种「目录不可读」的候选让整个调用 **回 `EACCES`
  而不是 `ENOENT`** → `Command::spawn()` 拿到的是 `PermissionDenied`，而工具只认 `bash` → 每次都失败。

改法：

- `impl Bash` 的 `const SHELL` → `const SHELLS`（Unix `["bash", "sh"]`，Windows `["cmd"]`）；
  新增 `tools::spawn_shell(command)`：逐候选 spawn，`ENOENT` / `EACCES` 都算「这个候选不行」，
  换下一个，全不行才报错（错误里带 shell 名）。返回**实际**用上的 shell，失败头区
  `[exit=…, shell=…]` 写它，而不是写优先级第一名。
- TUI 的 `!cmd`（`app::exec_shell`）原来自己写死 `sh -c`，现在也走 `spawn_shell` —— 进程组、
  `dup2(1,2)`、候选列表只住一处。

验证（模拟器，假 OpenAI 端点 + `hdc rport` 把设备请求转回本机）：真跑了一次模型回合 ——
`date` 成功返回时间；失败命令的头区是 `[exit=1, os=linux, shell=sh]`（证明用的是退路候选）。
`cargo test` 312 lib + 4 bin 全绿、`cargo fmt --all --check` 干净。

## 2026-10-22（数据根的环境变量改名：`PIE_DIR` → `PIE_HOME`）

用户：「`PIE_DIR` 环境变量改为 `PIE_HOME` 吧」。

- 只改**环境变量名**（`config::pie_dir()` 里的那一次读取 + 测试里的 `set_env` / `unset_env` +
  README / AGENTS / MEMORY / `docs/python-bindings.md` 的文案）；函数名 `pie_dir` / `pick_root`
  不变——它们说的是「数据根目录」，不是那个变量。
- **不再读旧名**（没有兼容分支）：`PIE_DIR` 现在完全无效。本机 `~/.zshrc` 之类没设过它，
  仓库外也没有脚本靠它；真需要兼容再加一行 fallback。
- 搜索顺序不变：`PIE_HOME` → `<cwd>/.pie`（存在才算）→ `~/.pie`。

验证：`cargo test` 312 lib + 4 bin 全绿；模拟器上 `export PIE_HOME=…` + `./pie` 的 TUI 照旧
（当前工作目录、模型、会话都从那个根走）。

## 2026-10-22（OHOS 上 TUI 起不来：`TCSETS` 被 SELinux 拒 + pty 大小恒 0×0）

现象（模拟器上 `hdc shell` 里跑 `./pie`）：

```text
thread 'main' panicked at ratatui-0.30.2/src/init.rs:366:16:
failed to initialize terminal: Os { code: 13, kind: PermissionDenied, message: "Permission denied" }
```

上机实测定位（自写 aarch64-ohos 探针，逐个 syscall 打 errno）：

- `isatty(0/1/2)` = 1、`TCGETS` 通。但**继承来的 stdio fd 上 `TCSETS`（`tcsetattr(TCSANOW)`）回 `EACCES`**，
  而 `TCSETSW`（`TCSADRAIN`）/ `TCSETSF`（`TCSAFLUSH`）**是放行的**（`/dev/tty` 自己打开时 `TCSETS` 也放行）。
  crossterm 的 `enable_raw_mode` 正好用 `TCSANOW` → `try_init()` 失败 → `ratatui::init()` panic。
- `hdc` 不给设备侧 pty 传窗口大小：`TIOCGWINSZ` 报 **0×0**，且 `TIOCSWINSZ` 同样 `EACCES` → 就算 raw 模式进去了，
  全屏视口也是 0 行 0 列（整块 UI 什么都不画）。

改法（`src/arch/ohos/tty.rs`，`target_env = "ohos"` + `tui` feature；`src/arch/ohos/` 下另有 `net.rs`，
两块 OHOS 兜底现在同住一个目录）：

- 自己设 raw 模式（`tcgetattr` + `cfmakeraw` + **`tcsetattr(TCSADRAIN)`**），绕开 crossterm 那套；
- `ratatui::try_init()` / `restore()` 换成 `init_terminal()` / `restore_terminal()`（一般平台仍是它俩）；
  panic hook 也自己装（ratatui 那份走 crossterm 的 raw 模式状态，我们没经它的手 → 它什么也不恢复）；
- 报得出大小就照旧自适应；报 0×0（hdc 的 pty）→ 退成 **`Viewport::Fixed`**，尺寸取 `COLUMNS`/`LINES`，
  缺省 80×24。所以设备上想对齐自己的终端：`export COLUMNS=100 LINES=30`（`hdc` 不传，只能这样）。
- 顺带：`ratatui::init()` 的 panic 也没了——`init_terminal()` 失败当 `Err` 往上抛，`main` 打 `TUI 启动失败: …`。

验证（模拟器 127.0.0.1:5555，`hdc shell` 交互 pty + 本机 pty 驱动）：TUI 能进、能打字回显、`Ctrl+C` 退出后
shell 的 echo/行模式完好；`COLUMNS=100 LINES=30` 与缺省 80×24 两种布局都按预期画在正确行。
`cargo test` 312 lib + 4 bin 全绿；`cargo fmt --all --check` 干净。

## 2026-10-17（流式不再被「总时限」砍：超时改按静默期算）

现象：长上下文 + `reasoning_effort = high` 时反复 `[请求失败] 连接失败: error decoding response body`。

根因两层：

- `LlmClient::new` 把 `timeout_seconds` 设成 reqwest 的 **client 级 `.timeout()`**——它作用在**整个请求（含 body）**上，
  流式长回答只要总时长超过 60s 就被掐断；
- 流式读 body 走 `bytes_stream()`，reqwest 在这条路径上把所有 body 错误都包成 `Kind::Decode`
  （`response.rs:357`），Display 固定为 `error decoding response body`；而 `LlmError` 的 Display 只打印 `{e}`，
  真实原因（TimedOut / 连接被关）留在 `source()` 里 → 看上去像 JSON 坏了。

改法：

- 不再设 client 级 `.timeout()`，只设 `connect_timeout`；
- 非流式（`complete_once` / `list_models` / `fetch_balance`）走 `send_json`，**整体**受 `timeout_seconds` 限制；
- 流式：`send` 限「等响应头」，`stream_once` 对每个 `stream.next()` 按**静默期**限时（两个数据块之间，含第一块）；
- 新增 `LlmError::Timeout { what, secs }`：Display = `超时: 等待{what}超过 N 秒`，可重试；
- `LlmError::Transport` 的 Display 带 `source()` 链（`chain`，最多四层 / 300 字），`brief` 复用同一函数。

验证（本地假服务器 `/tmp/slow_srv.py`，`timeout_seconds = 1`）：

- 每 2s 一块 → `超时: 等待下一个数据块超过 1 秒`（1.03s 返回，不再报 decode 错）；
- 每 0.2s 一块、共 5s → **完整跑完**（5.13s，25 个字），不再被 1s 的「总时限」砍；
- 非流式整体 5s → `超时: 等待响应超过 1 秒`；
- 连不上的端口 → `连接失败: error sending request for url (…) ↳ client error (Connect) ↳ tcp connect error ↳ Connection refused (os error 61)`。

`cargo test` 310 lib + 4 bin 全绿；`cargo fmt --check` 干净。

## 2026-10-12（没有插件就别告警）

用户：「没有 pyplugin 可以不需要输出警告信息」。

- `files_of` 里那条「目录里没有 `*.py`：…」删了：约定目录 `<root>/plugins/` 常年空着
  （本机只剩个 `__pycache__`）→ 每次启动都刷一句，纯噪音。**「没有插件」是正常状态，不是错误**。
- 真错照旧告警：显式配置的路径不存在 → `找不到 …`；目录读不了 → `读不了目录 …`。
  `load` 在文件列表为空时本来就零开销直接返回（不 spawn），现在顺带也一声不吭。

验证：`cargo test` 309 lib + 4 bin 全绿；实跑 `pie "…"`（空 plugins 目录）不再出现 `[pyplugin]` 任何一行。

## 2026-10-12（两个新事件：`message` / `close`）

用户：「加两个事件，`message_done -> message` 放到 `TurnEvent` 里面，`session_shutdown -> close` 放到
`SessionEvent` 里面」（= `message` 在**一条完整消息组装好**时推、`close` 对应已有的 `start`）。

- `TurnEvent::Message { message }`：**一条完整的消息组装好了** —— 就是刚写进历史的那条（形状与会话文件一致）。
  与增量事件的分工：正文边涨边看用 `content_delta`，**成品**看这里。
- 落点是 `Session::push_message`（**新增的唯一写入口**）：`push_user` / `push_assistant` / `push_error_turn`
  以及 `aturn` 里那两处（assistant / tool 结果）+ 取消收尾那条都改走它 —— 于是 `message` 事件与
  `messages` 里那条**一一对应、同序**，消费者光靠它就能按序重建这段对话，不必自己拼增量。
- `SessionEvent::Close { id }`：与 `SessionEvent::Start` 对应，**发在 `Session` 的 `Drop` 里**
  （会话的「结束」没有别的确定时刻：CLI 跑完 / TUI 退出 / 绑定回收对象都是 drop）。
  ⚠ 监听者跑在 drop 那条线程上（与 `send` 的既有约定一致：别阻塞）。
- 连带改动（都是 `Drop` 的连锁反应）：
  - `main.rs::open_session` 原来「先建一个壳、再从壳里把 `path` / `llm` / `registry` 拆出来复用」——
    `Drop` 让字段不能再被移出 → 改成 `Session::path_for(config, id)` 先算路径，同一个 `llm` / `registry`
    直接交给 `Session::load`；`Session::path_for` 就是为此加的一行 pub 方法（`Session::new` 也用它）。
  - TUI 的 `on_turn_event` 补一条 `TurnEvent::Message { .. } => {}`：消息流是**增量拼**的，
    再消费成品会显示两遍。
- 词汇表「唯一事实来源」那几处照例同步：`Event::NAMES` 12 → 14（含契约测试的样本）、
  `.pyi` 加 `MessageEvent` / `CloseEvent`（并进两条 union）、绑定与 README 的事件名清单。

验证：`cargo test` 309 lib + 4 bin 全绿（新加 `message_events_mirror_the_written_history` /
`dropping_a_session_broadcasts_close`）；绑定 `maturin develop` + `pytest` **36 例全绿**
（四处「回合事件序列」期望各补上 `message`）；两处 `cargo fmt --all --check` clean。

## 2026-10-12（REPL 图浮层的默认比例 80% → 40%）

用户：「之前的默认比例绝对不是 80%，`IMAGE_RATIO_DEFAULT` 设为 40%」。

- `IMAGE_RATIO_DEFAULT` 80 → 40（`IMAGE_RATIO_MIN` / `MAX` = 20 / 100 与 `ZOOM_STEP` 不变）。
- 顺带澄清：老代码里的 `4/5` 只管**宽度**，高度那侧另有 `IMAGE_MAX_ROWS = 60` 的上限 ——
  终端越高，图看起来占比越小，所以「看起来的默认大小」在不同窗口下本来就不等于 80%。
- 测试期望值跟着改（129×27 画布）：浮层 103×13 格 → **51×7 格**，发出的 iTerm2 尺寸
  2060×749px → **1020×371px**。

## 2026-10-12（REPL 画布的图铺满浮层：补上 `Fit` 缺的「放大」那半）

用户：「你这最大的图也没把整个画布占满啊」—— 图比浮层小时，`Resize::Fit` 会**短路不放大**
（`needs_resize` 在「自然尺寸已装得下」时直接返回 `None`），图就原样贴在图区右下角、周围一大片
空白。这是 2026-10-01 那版有意钉住的行为（测试断言 1210×440 → 61×8 格），现在改掉。

- `Cached::build` 里加 `fit_to_cells`：解码后先按**浮层像素尺寸**（`cells × 终端字格`）用
  `DynamicImage::resize` 归一（保持比例，缩/放都做），再交给 `new_protocol` 的 `Fit`
  （此时已装得下，它不会再动）→ 图**铺满浮层的一个方向**，另一边留白；所以滚到 100% 就占满画布。
- 测试跟着改：那条钉「不放大」的改成「放大到 103×13 格」，并断言 iTerm2 发出的是放大后的
  2060×749px；另加一条 `a_big_image_is_shrunk_to_fit_the_layer` 钉住「大图仍不溢出浮层」。
- ⚠ 中间来回过一次：`93a262a` 曾按「恢复到之前的大小」把这条 revert 掉（把用户说的「默认大小」
  误解成了「图不要放大」），用户随即纠正「resize 最大还是要能占满画布」→ `687bab1` 恢复。
  **教训：用户说「恢复默认大小」时，指的是默认比例（`IMAGE_RATIO_DEFAULT` = 80%）那类设置，
  不是让刚做出来的能力作废；拿不准先问一句。**
- 留下的知识点：`Resize::Fit` 在「自然尺寸已装得下」时短路不缩放；保持比例时**只有一个方向
  能填满**（另一边必然留白），两向都满只能裁切或拉伸。

验证：`cargo test` **307** lib + 4 bin 全绿；clippy 0 警告。

## 2026-10-12（`pytool` 改名 `pyplugin`）

用户：「pytool改名为pyplugin吧」。让名字对齐职责 —— 这模块早就不只干「Python 写的工具」一件事：
它同时装着**扩展**的工具与事件订阅（一个宿主进程、一份首行清单、一条 `pyhost` 传输），
`pytool` 这个从「Python 工具」时期留下的名字，在扩展（plugin）搬进来之后就名不副实了。

- 模块 `pytool` → `pyplugin`：`src/pytool.rs` → `src/pyplugin.rs`、`src/python/pytool_host.py`
  → `src/python/pyplugin_host.py`（`include_str!` 同步改）、`lib.rs` 的 `pub mod`、
  `main.rs` 的 `pie::pyplugin::load`，以及 `tools_from_spec` 里那个局部变量 → `pyplugins`。
- 会出现在人眼前的那几处字符串一并对齐：宿主的 `Spec` label（错误消息前缀 `[pyplugin] …`）、
  `stderr_prefix`、宿主脚本里「需要 Python 绑定 `pie`」那句、后台 loop 的线程名 `pie-pyplugin-loop`、
  测试临时目录前缀 `pie-pyplugin-*`。
- 文档（`AGENTS.md` / `MEMORY.md` / `docs/extension.md`）同步改；**本文件是历史档案** ——
  旧条目里的 `pytool` 原样保留（就是当时的名字）。
- 协议与行为**零变化**：帧形状、配置键 `[python] plugins`、约定目录 `<root>/plugins/` 一律不动。

验证：`cargo test` 304 lib + 4 bin 全绿；`cargo fmt --all --check` clean（根与绑定各一遍）；
代码与文档里 `rg -i pytool` 零残留（只剩本文件的历史/沿革叙述）。

## 2026-10-08（`ToolOutput` 重构第 2 步：图有结构化通道，tool 消息自己带 content parts）

第 1 步把「正文 + 落盘」收进了 `ToolBody`；这一步把**图**也收干净，并顺带把「图怎么送给模型」
从「另推一条 `synthetic` user 消息」换成**挂在那条 tool 消息上**。

- `ToolOutput.images` → `attachments: Vec<Attachment>`，`Attachment` 按去向分两个变体：
  `Model { path, mime, size, dim }`（`read` 读到的，要送模型）/ `Canvas { path }`（`repl` 画的，只给界面）。
  用 enum 而不是 `struct + bool`：两条路要的字段本来就不同（`Canvas` 只要路径），struct 会逼它填占位值。
- **`read` 不再让 session 从正文嗅探元数据**：`tools::parse_image_marker` 与 `ImageRef` 直接删掉
  ——那是「落盘路径别嗅探正文」这条纪律漏掉的一处；正文那行 `[图片已读取: …]` 保留，但现在与
  `Attachment::Model` 由**同一份数据**拼出来。
- **图挂进 tool 消息**：`Session::attach_read_images` 上传拿到 `file_id` 后，把那条 tool 消息的 content 从
  纯文本换成 `[{type:text, 原正文}, {type:file, file_id}]`（官方文档里 tool 消息的 content 就是
  `string | content parts`，本轮开头逐档探测过，见下）。拿不到 `file_id` → **什么都不改**（保持
  纯文本 = 天然降级），`synthetic` 那条特殊路径再也不走。
- 两条「按工具名判断去向」的名单都删了：`session` 的 `name != "read"` 与 `record_repl_images` 的
  `name != "repl"` —— 去向现在由**工具产出时声明**（`Attachment` 的哪个变体）。TUI 画布仍按工具名过滤，
  那是**视图定义**（画布只记 repl 的调用），不是投递。
- `context::compact_tools` 只压 `Content::Text` → 带图的 tool 消息整条跳过（正文只有一行标记，本来就短），
  在那儿留了注释说明将来怎么支持。**没有**加「400 且不认 content parts → 降级」那条兜底（DeepSeek
  认，其它端点未知；要加的话在 `is_stale_file_error` 旁边加一个判据）。

**探测记录**（同一天早些时候，脚本 `scripts/probe_tool_content_parts.py`）：tool 消息的 content 可以是
`string` 或 parts 数组；三类 part 都实测通过，而且**图真的进了视觉通道**（塞一张写着 `7391` 的点阵图，
模型答对；对照组只给文字就说不出来）。`file` 是**扁平**的（`{"type":"file","file_id":…}`，多套一层
`file` 对象会报 `file must have a file_id or file_data`），`image_url` 才是嵌套的；`file_data` 支持 base64 data URL。

验证：`cargo test` **272** lib + 4 bin（新增 2 条：`read` 产出 `Attachment::Model` 的字段、`files_api`
关掉时 tool 消息保持纯文本）、clippy 0 警告、fmt clean；**真机端到端**：
`cargo run -- "用 read 工具读 /tmp/probe_code.png，告诉我图里的 4 位数字"` → 答 `7391`（模型只能通过那条
 tool 消息看到图，所以这就是「图确实挂在 tool 消息上被送到了」的证据）。

## 2026-10-08（`ToolOutput` 重构第 1 步：`ToolBody` 管住「正文 + 落盘」）

用户：「我觉得现在的 `ToolOutput` 结构很乱啊不方便维护」→ 先做值钱的那一步：把「截断 → 落盘 → 指针行 →
拼头区」这套**三个工具各写一遍（15 行 × 3）**的逻辑收成一个类型。

- `ToolOutput { text, spill, images }` → `{ headers: Vec<String>, body: ToolBody, images }`；
  `ToolBody { content, spill }`：`content` 永远是正文本身（没落盘 = 全文；落盘 = 头段预览），
  **指针行不进 content** —— `[工具输出全文已保存: …]` 只由 `ToolOutput::to_text()`（唯一序列化出口，
  语义 = 旧的 `format_output`）从 `spill` 生成。以前「`spill` 字段 + 正文里那行」是同一件事两处表达。
- `ToolBody::fit(ctx, full, limits)`：截断 / 落盘 / 前缀的唯一入口；`bash` / `repl` / `pytool` 三处重复
  代码消失。前缀 = **工具名**（`ToolCtx` 新增 `name`，`Session` 分发时
  `ToolCtx::named(call.function.name)`），不再三处手写 `"bash"` / `"repl"`；`head_prefix` 降为私有。
- `Limits { lines, bytes }` 替掉两个位置参数（`(Option<i64>, Option<i64>)` 传反了编译器不报错）。
- **落盘失败不再写假指针**：以前会塞一行 `[工具输出全文已保存: (落盘失败: …)]` 让模型以为有文件可读；
  现在保留全文、`spill: None`。
- 去掉 `Deref<Target = str>`（正文不再是存着的那份 `String`）→ 文本一律 `out.to_text()`；`Display` 保留。

**没动的**：消息层 / 事件层 / 绑定的 content 仍是 `String`（模型看到的字节逐字不变 —— 既有 270 条测试
一条断言都没改就都过了），压缩、落盘、`images` 通道全部照旧。

**第 2 步（未做）**：`headers: Vec<ToolHeader>`（Exit/Spilled/Raw）+ `attachments`（`Model` / `Canvas`
两变体，`images` 并进去、删掉 `session` 里 `name != "read"` 那条名单判据）。

验证：`cargo test` **272** lib + 4 bin（新增两条：指针行唯一来源、`fit` 的落盘前缀与全文）、
clippy 0 警告、fmt clean；绑定侧 `cargo check` 通过（⚠ 本机 `bindings/pie-py/.venv` 的 python 缺
`libpython3.12.dylib`，maturin/pytest 跑不了，改用 uv 的 3.12.13 验的编译 —— 与本次改动无关）。

## 2026-10-07（命名：按次请求覆盖的参数 `options` → `request_options`）

用户：「我感觉不应该用 `options`，应该用 `request_options`」→ 改名（与「`Config` 当参数就叫 `config`、
不要 `cfg`」同源：**别用泛化的缩写**）。类型名 `RequestOptions` 不动，只动参数 / 局部变量：

- `LlmClient::complete` / `stream` / `request_body`（`llm.rs`）、`Session::aturn` / `model_call`（`session.rs`）；
- 绑定侧同名的局部变量（`lib.rs` 的 `run` / `arun`、`session.rs` 的 `turn` / `aturn`、`llm.rs` 的 `complete`）；
- 两处调用点注释（`tui/app.rs`、`main.rs`）。

纯改名、无行为变化（`stream_options` 那个 **JSON 字段**没动，`tui-markdown` 的 `Options` 也没动）。
本文件 2026-10-04 那条历史记录仍写「`options`」—— 那是当时的名字。
验证：`cargo test` 257 + 4 全绿、绑定 30 例全绿、clippy 两边仍 0 警告。

## 2026-10-07（edition 2021 → 2024）

用户：「我们可以把 edition 上调至 2024 嘛」→ 可以，而且只花了测试代码里的一点力气。

- **改了什么**：两个 `Cargo.toml`（根 + `bindings/pie-py`）的 `edition = "2024"`；**lib 本体与绑定代码零改动**。
  唯一砸到的是测试：`std::env::set_var` / `remove_var` 在 2024 起是 `unsafe`（多线程下 `setenv`
  本身不是线程安全的），全仓 29 处都在测试里 → 收成一对 helper `config::set_env` / `config::unset_env`
  （跟 `ENV_LOCK` 挨着，SAFETY 依据写在 helper 上：调用点都持锁）；另一处 `extern "C" { fn tzset(); }`
  → `unsafe extern "C"`。
- 上一条说的「`schemars::gen` 里的 `gen` 会撞 2024 关键字」在升到 schemars 1.x 后**自动消失**
  （新版是 `schemars::generate`）—— 那次依赖升级把这条升级路径上的坎顺带搬掉了。
- `gen` 关键字、`static mut` 引用、`#[no_mangle]`、match ergonomics、RPIT 捕获、`if let` 临时值作用域、
  尾表达式 drop 顺序这些 2024 变更：本仓全都没撞上（`cargo check --all-targets` 一次干净，`cargo test` 全绿）。
- `edition = "2024"` 隐含 Cargo `resolver = "3"`（MSRV 感知）；本仓没声明 `rust-version` → `Cargo.lock` 无变化。

**升级后顺手清的三笔账**（用户拍板）：

1. **30 处 `if let … { if … }` 改写成 let chains**：`cargo clippy --fix --all-targets -- -A clippy::all
   -W clippy::collapsible_if` 一把改完（11 个文件）—— 这是 2024 才解锁的写法（2021 下 clippy 根本不报）。
   改动都是机械的短路等价：条件里有副作用的那几处（`create_dir_all`、`files.iter().find`）折叠后求值
   次数不变。clippy 警告从 42 回到 12（= 升级前基线）。
2. **跑了一次 `cargo fmt`（接受 2024 style edition）**：根与 `bindings/pie-py` 都格式化，之后
   `cargo fmt --all --check` 两边都干净（仓库一直守 rustfmt，所以这一步是「收编新风格」，不是补救）。
   注意 **style edition 默认跟随 crate edition** —— 以后再改 edition 会有同类格式 diff；要钉死就在
   `rustfmt.toml` 写 `style_edition`。
3. **clippy 清零（根 + 绑定，12 → 0）**：
   - 文档类 4 条：`doc_lazy_continuation`（列表项后的独立段落补一个 `///` 空行）；`markdown.rs`
     那两条的根因是上一行以 `+ ` 开头被 markdown 当成列表项 → 改写措辞。
   - 机械类 5 条：`field_reassign_with_default` → 结构体更新语法、`manual_find` → `.find()`、
     `useless_format` → `.to_string()`、`unnecessary_sort_by` → `sort_by_cached_key`（键要分配时
     比 `sort_by_key` 更对：每个元素只算一次）、`redundant_closure` / `unwrap_or_default`。
   - `too_many_arguments` 7 条（根 2 + 绑定 5）→ `#[allow]` + 一行理由：都是「按次旋钮」/「按帧渲染输入」
     /「Python 侧的可选入口」，打包成结构体只是把字段挪个地方（`status_line` 还有 10 个调用点）。
   - 顺带修了 `trait Tool` 的**错位文档**：那段「一个工具 = 一个结构体…」原本悬在 `BoxFuture` 下面
     （clippy 的 `empty_line_after_doc_comments` 把它抖出来了），现在移回 `pub trait Tool` 上方。

**验证**：`cargo test` 257 lib + 4 bin 全绿；绑定 `maturin develop` + pytest 30 例全绿；`cargo run -- --models` 连线上正常；`cargo clippy`（根与绑定各跑一遍）**零警告**、`cargo fmt --check` 干净。

## 2026-10-07（依赖大版本升级：reqwest 0.13 / schemars 1 / toml 0.9 / sha2 0.11）

用户：「检查一下 pie 目前的依赖有没有版本比较老的，看看可不可以换成比较新的版本」→ 审计 23 个直接依赖，
落后的只有 5 个（其余都已是 latest），全部升完并验证。

| 依赖 | 旧 → 新 | 改动 |
|---|---|---|
| reqwest | 0.12.28 → 0.13.5 | Cargo.toml 三处 feature + `llm.rs` 一行 |
| schemars | 0.8.22 → 1.2.2 | `tools.rs::schema_of` / `strip_schema_noise`（~15 行） |
| toml | 0.8.23 → 0.9.12 | **零代码改动**（序列化输出逐字对比一致） |
| sha2 | 0.10.9 → 0.11.0 | **零代码改动** |
| base64 | 0.22 → **删** | 死依赖：`src/` 与 `bindings/` 里 0 处引用 |
| tokio / libc / ratatui-textarea / unicode-width | patch | `cargo update`（连带 38 个传递依赖） |

**两个真坑**（都实测过）：

- **reqwest 0.13 的 crypto provider 默认换成了 aws-lc-rs**：`rustls` feature 自带它（`rustls-tls` 也改名
  `rustls`），而 aws-lc-rs 是一大坨 C、跨平台要 cmake / NASM —— 与「构建依赖只要 `cc`」的既有承诺冲突。
  解法：`rustls-no-provider` + 自己依赖 `rustls`（`ring`）+ 在 `LlmClient::new` 里 `install_default()` →
  `aws-lc-rs` **从依赖树里彻底消失**（`cargo tree -i aws-lc-rs` 为空）。另一条 API 变化：`query` 变成
  默认关闭的 feature（不加就报 `no method named \`query\``）。
- **schemars 1.x 删掉了 `option_add_null_type` 开关**：`Option<T>` 一律写成 `"type": ["integer","null"]`。
  在 `strip_schema_noise` 里手动摘 `null` 并把单元素数组塌回标量，保住发给模型的 schema 形状 —— 用
  「dump 5 个内置工具的 schema 逐字 diff」验证：升级前后**只差 `required` 数组的顺序**（装饰性）。
  顺带：`SchemaSettings` 搬进了 `schemars::generate`，`root_schema_for()` 直接返回 `Schema`（`.to_value()`），
  不再需要 `serde_json::to_value(... .schema)` + `unwrap_or(Value::Null)`。

**行为差异（知道就好，不改）**：信任根从 0.12 的 `rustls-tls-native-roots`（读系统证书目录、认
`SSL_CERT_FILE` / `SSL_CERT_DIR`）换成 0.13 默认的 `rustls-platform-verifier`（macOS = Keychain）。
企业 CA 照样认，只是那对老环境变量不再生效；要保留得自己 `tls_certs_only(...)`。

**验证**：先在副本（`~/pie-dep-check`）把五个包全升一遍跑通、再落回本树 —— `cargo test` 257 lib + 4 bin
全绿，绑定 `maturin develop` + pytest 30 例全绿；最后 `cargo run -- --models` 真连了一次线上端点
（新 TLS 路径 = rustls 0.23 + ring provider + platform verifier 走通）。

## 2026-10-04（绑定命名对齐：`turn` / `aturn` + `run` / `arun`）

用户：「pie python 绑定可以加一个 `arun`（异步 run）嘛？同时，python 侧的 `Session.aturn` 表示异步运行，
同步版本叫 `Session.turn` 这样 ok 嘛？」—— ok，而且**更自洽**：`a` 前缀在 Python 里就是 async 的惯例，
而在此之前 `Session.aturn` 是**同步**的（`a` 来自 Rust 的 `async fn`），异步那个反而叫 `aturn_async`。

| | 同步（阻塞、期间释放 GIL） | 异步（可 await） |
|---|---|---|
| 会话 | `Session.turn(input, on_event=…)` | `Session.aturn(input)`（事件走 `events()`） |
| 一次性 | `pie.run(task, …)` | `pie.arun(task, …)` |

- `arun` **不绕线程**：与 `Session.aturn` 同一条路（`future_into_py` + 进程级 runtime），回合期间事件循环
  不阻塞；`run` / `arun` 共用新的 `resolve_runtime()` 解析默认件（config / llm / tools），免得默认值
  分叉成两份。实现坑：`reasoning_effort` 得按 `String` 带进 async 块（`Option<&str>` 借自 py 数据，
  进不了 `'static` future）。
- **兼容性**：旧的**同步** `aturn` → 改名 `turn`（同名反向，保留不了兼容：旧代码
  `session.aturn("…")` 现在会拿到一个没被 await 的 coroutine，`__init__.py` 与 `_pie_rs.pyi` 的
  docstring 都写明了）。一度留了 `aturn_async` 作为 `aturn` 的别名，但用户随即要求**删掉**
  （「已经有 `aturn` 了」）—— 现在 `Session` 上只有 `turn` / `aturn` 两个入口；胶水函数也跟着改名
  `pie._async.aturn`（`__all__` 同步）。
- `turn_future`（底层口，`pie/_async.py` 用）名字没动。

**验证**：绑定 30 例全绿（新增 `arun` 一条）；`text_signature` 逐个核对 ——
`run` / `arun` / `turn` / `aturn` / `turn_future` 与 pyi 一致，`Session` 上**没有** `aturn_async`。

## 2026-10-04（edit 诊断：陈旧副本检测 + 重复时列出每处位置）

用户：「edit 的错误一直都好多」→ 先把历史会话统计一遍（127 个会话、1153 次 edit 调用），再按数据补诊断。

**数据**：失败 51 次 = 4.4%。分型 `not_found` 38（74.5%）/ `not_unique` 9（17.6%）/ `overlap` 3 /
文件不存在 1。失败率与「一次几条 edits」是**纯概率叠加**（单条 2.4%，`1-(1-2.4%)^n` 吻合），
失败后 45/49 下一笔就成功（诊断够用，但每次白花一轮 + 中位 377 字符诊断进上下文）。关键的三个发现：

- `not_found` 里 **16/38（42%）的 oldText 能在更早的工具输出里逐字找到** → 是**旧副本**（read 之后
  文件又被改过，模型拿旧内容去匹配）；剩下 58% 整段历史里都没有 → 凭记忆写的。
- `not_unique` 的样本 oldText 普遍极短（含一个 1 字符的 `}`）—— 而成功调用里 oldText 行数中位只有 2 行。
- 失败集中地是 `MEMORY.md` / `AGENTS.md` / `CHANGELOG.md` 这类**结构重复的文档**。

**① 陈旧副本检测**（`tools.rs::ReadSnapshots`）：`read` 成功时把「绝对路径（canonicalize）→ 整文件
内容 hash」记进 `ctx.state`（**只存 hash**）；`edit` 在 oldText 匹配为 0 时对比当前文件 hash，分三态
给结论 —— 没读过这个文件 / 读过且内容一致（→ 这段是凭记忆写的，不是复制来的）/ 读过但文件已变
（→ 你手上是旧副本，整个文件都可能旧了）。三态要的下一步不一样；不点破的话模型会去猜缩进——
那才是「多绕一两轮」的来源。

**② `not_unique` 时列出每一处**：行号区间 + 前后 2 行上下文（最多 6 处，超了只说总数），模型不必再
read 一遍就能判断该给哪一处加长。对着统计里「oldText 太短」那个根因。

**没做的**：`occurrence: N` 参数与行号锚点模式 —— 前者有改错位置的真实风险，后者要处理行号漂移，
收益对不上复杂度。另：这两条都**不降低失败率**（失败定义就是 oldText 对不上），只把修复从「猜」
变成「知道」；真正降失败率得靠提示词纪律（改前 read / oldText 来自最近一次 read / 多行至少 3 行上下文）。

**验证**：`cargo test` 257 + 4 全绿。新增 `edit_tells_you_when_your_copy_is_stale`（覆盖四态 +
相对/绝对路径混用对得上同一个文件）；`edit_rejects_non_unique_old_text` 加了「列出每处行号上下文」的断言。

**续（同日，用户：「继续诊断吧」——此时新 pie 已生效）**：把统计再挖一层（重放 127 个会话、按
`__meta__.cwd` 归一化路径后把每条 edit 与「同文件上一次 read」配对）：

- 失败 edit 距上次 read 的中位间隔 **16** 次工具调用（成功 12），p90 **111**（成功 84）—— 隔得越久越危。
- **34%（18/53）的失败 edit，本会话压根没读过那个文件**。
- 有 read 的那批里 **77%（27/35）那次 read 是局部读**（带 offset/limit）。

→ 光说「文件变了」不够，得把**读过的行号**摆出来（「这段不在你读过的那几行里」是最难自查的情形）。
于是 `ReadSnapshots` 的值从「hash」升级成「hash + 读过的行区间」（多次局部 read 会合并；文件一变就重置
范围），提示变成四态：没读过（并且措辞点明是「没用 `read` 读过」——`bash` 看的内容不进快照）/ 内容一致
（附「那次读到的是第 1-2 行」）/ 已改动 / 其余交给原有 diff。

→ 同时把**唯一能降失败率**的那一步做了：`Edit` 的 description 与 `prompts/system.md` 各补两条硬纪律
——①**改前先 read 你要改的那一段**（别凭记忆写）；②oldText **至少 3 行上下文**、别用单行或高重复片段
（命中多次时错误里会列出每一处的行号与上下文）。

**现场例子**：实现本条时我自己 edit `src/tools.rs` 失败了一次 —— oldText 是照着 `grep`/`sed` 的输出拼的
（没走 `read`），属性前的缩进就拼错了；而报错里那句「本次会话你还没（用 `read`）读过这个文件」正好点破。
新诊断第一个抓住的就是我自己。

## 2026-10-04（`RequestOptions` enum + 思考档位表收口）

用户：「`reasoning_effort` 也能抽象出一个类吗？`RequestOptions` 能做成 enum 吗？目前我们是基于
chat_completion_api 的，后面也许要扩充支持 responses_api。那现在就可以叫做 `RequestOptions::ChatCompletions`？」

**`reasoning_effort` 没做成枚举**（保持 `Option<&str>`）：它是**开放集合 + 透传** —— `-t` 收 8 个写法
（含 `off` 别名与服务端兼容名）、配置文件不校验、测试里钉着「`xhigh` 原样透传」；封闭枚举会把这些收回去，
带 `Other(String)` 又退化成字符串。它真正需要类型化的那点是**二分**的（关 / 开）—— 那就是现在这个
`Option<&str>` + `normalize_reasoning_effort`。

**① 按次旋钮打包成 `llm::RequestOptions`（enum）**：

```rust
pub enum RequestOptions<'a> {
    ChatCompletions { reasoning_effort: Option<&'a str>, response_format: ResponseFormat },
}
```

- `complete` / `stream` / `Session::aturn` 各收**一个** `options`（不再各自追加两个参数）；
  将来支持 Responses API（`/v1/responses`，请求体与响应解析都不一样）就是**加一个变体**，调用点不动。
- `Default` **手写**（`#[derive(Default)]` 的 `#[default]` 只能标在 unit 变体上，带字段的变体不行）：
  默认 = `ChatCompletions { None, Text }`，调用点写 `RequestOptions::default()`。
- `request_body` 里用**单变体的 irrefutable `let`** 解构（`let RequestOptions::ChatCompletions { .. } = options;`）；
  将来多变体时编译器会在这里报错 → 正是该改的地方。
- 绑定侧 Python 签名不变（`reasoning_effort` / `response_format` 仍是关键字参数，`response_format` 仍是
  字符串）：只在 Rust 内部拼成 `RequestOptions`（`parse_response_format` 仍在持 GIL 那层调）。

**② 思考档位表收口**（原先两份：`config::REASONING_LEVELS` 4 档 + `main.rs::THINKING_LEVELS` 8 档）：

- 唯一事实来源 = `config::THINKING_LEVELS`（8 个写法，注释一并从 main.rs 搬来）；`-t` 的 clap
  `value_parser` 直接指它。
- `config::reasoning_levels()` 从它**派生** `/thinking` 候选（= 去掉 `THINKING_ALIASES`：`off` 是人写法，
  `minimal`/`medium`/`xhigh` 是服务端兼容名）；`REASONING_LEVELS` 常量与其消费者（`palette.rs`）随之改。
- 语义**没变**：别名照样被 `-t` 收下、照样原样透传给服务端，只是不列进补全候选。

**验证**：core 256 + 4、绑定 29 全绿；新增 `config::tests::reasoning_levels_derive_from_thinking_levels`
（四档、都在 `THINKING_LEVELS` 里、四个别名都不进候选）。

## 2026-10-04（llm：按次 `reasoning_effort` / `response_format`）

用户：「`LlmClient.complete` / `.stream` 的请求参数也加上 `reasoning_effort`、`response_format` 吧。」

先对照 DeepSeek 的 chat-completions 文档盘了一遍（`request_body` 是请求体唯一出口）：我们缺
`temperature` / `top_p` / `response_format` / `stop` / `tool_choice` / `logprobs`+`top_logprobs` /
`user_id`（两个 `*_penalty` 文档已标 deprecated、「传了也不生效」→ 不发是对的）。这次只补用户点名的
两个，且都按**按次**（与 `--max-steps` / `--no-stream` 同一条口径：不进 Config、不写回文件）：

- `response_format`：核心用 `enum ResponseFormat { Text, JsonObject }`（`#[default] Text`）——
  `Text` **不发**该字段（服务端默认就是 text，少发一个字段对非 DeepSeek 端点也更稳），`JsonObject`
  才发 `{"type": "json_object"}`。本来考虑过绑定侧的 `output_json: bool`，最后没用：枚举在 Rust 侧
  更明确，字符串解析（`ResponseFormat::from_name`）只留给绑定。
- `reasoning_effort: Option<&str>`：`None` = 用客户端自身的（= 配置值）；`Some` 覆盖，且与配置值
  **过同一套归一**（空串 / `none` = 关闭思考 → 改发 `thinking: {type: disabled}`）。归一逻辑原本是
  `Config::normalized_reasoning_effort` 的方法体 → 提成 `config::normalize_reasoning_effort`
  （消费者三个：`Config` 的方法、`LlmClient::new`/`set_reasoning_effort`、按次覆盖）—— 一处定义。

传播链：`LlmClient::complete` / `stream` → `Session::aturn`（两个新尾参）→ 绑定 `PySession::aturn` /
`turn_future` / `aturn_async` / 模块级 `run` → `_pie_rs.pyi` + `_async.py` 胶水。CLI / TUI 不暴露这
两个旋钮（传默认：`None` / `ResponseFormat::Text`）。

一个绑定侧的坑：`response_format` 的字符串解析（可抛 `PyErr`）必须在**持 GIL 的那层**做 —— 回合块在
`spawn` / `future_into_py` 里返回的是 `LlmError`，`?` 一个 `PyErr` 编译不过（`aturn` / `turn_future` 各一处）。

**验证**：核心 255 + 4 全绿（新增 `request_body_per_call_overrides`：覆盖生效 / `none`·空串关闭思考 /
默认不发 `response_format` / `from_name` 认三种、拒未知）；绑定 29 例全绿（新增两条：同步路径的
`complete` + `aturn` 断言请求体、`aturn_async` 的 kwargs 透传到请求体，外加非法值当场报 `PieError`）。

## 2026-10-03（修：跨 cell 增量改同一个 figure 丢图 —— driver 不再 `plt.close("all")`）

用户：「为啥我看到的图片中没有那个六边形呢？是 pie 的代码有问题还是我的代码有问题？」——**是 pie 的 bug。**

`repl_driver.py::_capture_figures` 每轮 `post_execute` 抓完图就 `plt.close("all")`，而抓图只认
`plt.get_fignums()` —— close 把 figure 从 pyplot **注销**（对象还在用户命名空间里，所以 `ax.add_patch`
照常生效、图确实变了）。于是「同一个 cell 建图 + 画完」没问题，但**跨 cell 复用同一个 `fig` 增量叠加**
（`fig, ax = plt.subplots()` 之后几个 cell 慢慢加图层 —— matplotlib 的标准用法）就再也抓不到
→ 图变了却不上报，画布 `Repl::pick_image` 往前找最近一张，一直显示旧图。

**改法**：去重从「抓完就关」换成「**内容 sha256 判重**」（`_last_png_hash: {figure number: hash}`），不再 close。

- 语义等价：close 原本只为了「下一轮别重复抓」，hash 判重接管这件事，而且判据精确到内容。
- 代价：figure 不再自动关闭 → 长会话里画很多张会堆着（matplotlib 到 20 张会自己警告）。备选方案
  （只抓 `fig.stale`）能省掉每轮的编码开销，但依赖 matplotlib 的 stale 标志，撞上「改了却不置 stale」
  的操作会**漏抓** —— 取确定性。

**验证**：临时脚本起真 driver 子进程按协议喂 cell —— HEAD 版「建图 / 叠加 / 再叠加」三格分别上报
**1 / 0 / 0** 张（复现），新版是 **1 / 1 / 1** 且三张 hash 互不相同；「没碰 figure」的格与空格仍是 0 张
（去重没退化）。`cargo test` 254 + 4 全绿。⚠ driver 是 `include_str!` 编进二进制的 → 要**重启 pie** 才生效。

## 2026-10-03（提示词：让 pie 更多用 `repl`）

用户：「优化一下 system prompt，重点关注 repl 的描述，让 pie 可以更多关注利用 repl。」

**依据**（从 122 个会话统计出来的实际形状）：`repl` 只在 **8 个会话**里出现过（54 次调用），但**用过它的
那些会话里用得很重**（中位数 6 次、最多 28 次）—— 而它们干的事是 `matplotlib`/`plt`（20+17 次）、`numpy`、
`PIL`、`pty`+`pyte`。也就是说：**repl 是「长活状态 + 富产出」的专用工作台，不是通用执行器** ——
仓库日常活（grep / read / edit / build / test）本质无状态，`bash` 完胜。所以提示词的方向不是「多用 repl」，
而是**把判据说清楚**，让它在该用的场合被想起来。

改了两处（模型选工具时看的是工具描述；`prompts/system.md` 是全局约束）：
- `src/repl.rs`：`function.description` 改成**显式 `#[schemars(description = …)]`**（doc 注释不行：schemars 会把
  单换行合并成空格，同 `Edit` 那条注释）。内容：首句讲清「会话内**持久**，本会话后续调用都在同一进程」，
  然后给**判据**——多段 Python / 贵的准备（大文件、大表、连服务、子进程）/ 画图（figure 会回传并在界面上
  显示，**只能用 repl**）/ 反复试 → repl；一次性 shell 命令（grep / 目录 / 构建 / 测试）→ `bash`。
  末句保留 `[解释器] …` 与 `history()` 的用法提醒。
- `prompts/system.md`：`## 可用工具` 里的 `repl` 条目从一行扩成同样口径的短列表；`## 核心原则` 加一条
  「要跑 Python 就优先 `repl`，别用 `bash` 反复 `python3 -c` 重做同一件准备」。

⚠ 留一个坑给后人：改 `repl` 的描述**不要**加 doc 注释（会被合并成空格、且与显式描述并存时行为不明确）——
要么扩 `#[schemars(description)]`，要么另起普通注释。

## 2026-10-03（`repl` 跑过的代码住进 system prompt：压缩带走的那些，永远看得见）

用户：「把 repl 的 code blocks 统一集中到 system 区域……和 `/cd` 的处理类似。因为这样不用特殊处理
turn/session 压缩」——**对，而且这是唯一一处能让两级压缩共用一套机制的地方。**

**先认两个错（用户两次纠正都成立）**：
- 「压缩那一刻缓存本来就全废了」——**成立**。我核了 `compact_turns`：它一次把**所有已完成的轮**
  全压掉（唯一跳过条件是「已压过」），`maybe_compact` 也不给它留 `keep_last_steps`（那是工具级才有的）
  → 失效点紧跟最后一条幸存摘要，**按 token 算几乎整段前缀都废**。所以我先前「改 `messages[0]` 会打掉
  整段前缀」的反对，是把「每轮都改」当成了默认；只在压缩那一次改，成本可忽略。
- 「摘要里只放首行代码，对模型不清不楚」——**成立**。`import matplotlib` / `plt.close("all")` 这种首行
  什么也没说。要**逐字**，不是首行。

**落地**：
- `Session.repl_blocks: Vec<ReplBlock{id, code}>`（`__meta__.repl_blocks`）：`collect_repl_blocks()`
  在**每轮开头**扫 `messages` 里新增的 `repl` 调用（按 call id 去重、幂等），**不看压缩** —— 这就是
  「不用特殊处理压缩」的前提：日志独立于压缩存在，而压缩之后消息里已经没有 `tool_calls` 了。
- 那节的内容 = **日志里 id 已不在 `messages` 里的那些**（= 被压缩带走的）。于是：
  - 两次压缩之间**逐字不变** → 前缀缓存照旧命中（与 cwd 那节同一个道理）；
  - 只有真被压走东西的那一刻才变 —— 而那正是缓存已全废的时刻；
  - `/clear` 之后自动生效（会话级「system 不动」，而窗口里的 cell 已不在 `messages` 里）；
  - `-r` 之后从 `__meta__` 读回日志 → 那节自动重建；
  - 不需要 `mark`、不需要监听「压了什么」，**`context.rs` 一行都没改**。
- `config::runtime_state(repl_blocks)`：那节现在两块（cwd + 解释器代码），仍在 `messages[0]` 末尾，
  ⚠ 必须在 `RUNTIME_STATE_HEADING` **之后**（`refresh_runtime_state` 按标题截断重拼）。
- 重拼点两处：`aturn` 开头（每次）+ `maybe_compact` 之后（**只在 `stats` 非 0 时**，全 0 就一个字节
  都不动，别白打缓存）。⚠ 自动压缩发生在 `aturn` 中段，所以光靠开头那次重拼会晚一轮。
- cap：日志 `REPL_BLOCKS_MAX`=24 个 / 单个 `REPL_BLOCK_MAX_CHARS`=2000 字符（超了截断 + 注明看原文）；
  那节还有一条**跟窗口成比例**的字符预算（`context_budget()/32`，下限 2000）—— 小窗口的模型不该被它挤爆。
- `prompts/system.md` 里那节说明也改了（原来写「现在只有当前工作目录」）。

测试：`session::tests::repl_blocks_are_collected_and_listed_only_after_compaction`（采集幂等 /
还在对话里不列 / 没压就逐字不变 / 压走后列出来且标题前那段不变 / save+load 后能重建）、
`session::tests::repl_blocks_are_capped_and_drop_the_oldest`。

## 2026-10-03（`history()`：把历史变成数据 —— repl 里能查到「被压缩卷走」的那部分）

用户：「tui 里面你可以通过 `full_history` 来重建 repl blocks。但是，假设我们的上下文经过压缩了，
模型应该不是很容易能够准确记住全部 code blocks 吧？」——**对，而且比这更麻烦**：模型不只是记不住，
它**不知道自己忘了**（摘要读起来是连贯的），于是按记忆里的变量名/签名继续写，拿到的是静默漂移的结果。

**调研对照（`jaz-lang/jaz`，arXiv 2609.26891）**：那份工作把「REPL 转录」当作 `__history__` 变量绑进解释器
命名空间，让 agent **写代码**去遍历/搜索；他们论文里的原话是 *compaction corresponds to passing in a
`prev_progress_summary` only*（即我们那套压缩是他们的退化特例）。我们不需要它的架构（loop / 语言原语），
但要它的**纪律**：上下文应当是**可寻址的数据**，不是一段要模型记住的散文。

**先纠正一个我自己的错误说法**：我们**不丢数据** —— 工具级全文在 `context/<prefix>-<hash>`、
轮次级整段 span 在 `context/turn-<hash>`、`/clear` 整窗口在 `windows/window-<hash>`，
`full_history()` 能完整展开。真正的差距是**可达性**：`[轮次原文已保存: path]` 是散文里的路径字符串，
要模型①注意到②知道能 `read`③愿意花一次调用；而 JAZ 那边是个 list，`[e for e in prev_history if …]` 就查了。

**落地**：
- `Session::write_transcript()`（`aturn` 开头调）：把当前**压缩态**的 `self.messages` 按 `json_line` 写成
  一份快照 —— 临时目录 + 会话路径 hash（不占数据目录；父/子 agent 并行不串台），走「临时文件 + rename」
  所以读到的永远是完整一份。
  ⚠ **为什么不让解释器直接读会话文件**：那个文件只在退出 / `/save` 时落盘，**会话进行中根本不存在**
  （一次性会话更是永远不落盘）→ 会话中途查历史会得到空。这条是设计的关键约束。
- `ToolCtx.transcript: Option<PathBuf>`（新增字段 + `with_transcript`）→ `ReplProc::spawn` 设
  `PIE_TRANSCRIPT` 环境变量 → driver 侧 `history()` 读它（与 `PIE_REPL_IMAGE_DIR` 同一套 env 通道）。
- `repl_driver.py`：`_read_records()`（**两种形状都认**：JSONL 一行一条 / pretty JSON 数组）、
  `history(expand=True, turn=None)` —— 每条消息另给 `turn` 索引；`turn` / `session` 归档**整段插回来**；
  `tool` 落盘只给 `full_output_path`。挂进 `shell.user_ns`，**同时**同步进 `user_ns_hidden`
  （IPython 藏 `exit` / `quit` / `open` 的同一招）→ 不出现在 `[解释器] …` 的名字清单里——
  它是我们预置的库函数，不是用户的东西；发现渠道是工具描述。⚠ 只管**显示**：`history = 5` 照样盖掉它。
- 工具 doc 加了一句：「记不清早先写过什么、跑过什么就查它，别靠回忆」——工具描述每次请求都在，是最可靠的发现渠道。

测试：`repl::tests::history_reads_the_transcript_and_expands_compaction`（真驱动 + 真 IPython：
展开 5 条 / `expand=False` 4 条 / `turn=0` 3 条 / 归档里的代码可查 / `full_output_path` 在）、
`session::tests::transcript_snapshot_is_rewritten_for_each_turn`（重写而非追加）。

**已知边界**：① 快照含当前用户输入、不含本轮尚未落盘的消息；② `expand` 只展开**结构**指针
（归档整段），工具输出的全文仍留在盘上按需读 —— 这是有意的，落盘的意义就是不塞回上下文。

## 2026-10-03（repl 的状态由**每次执行自己带回来**：输出头区那行 `[解释器] …`）

用户：「你这样每次都要 `_pie_state()` 发给模型，平白多了一次调用」——**对**。

**背景（三个方案对比）**：模型看不到解释器内部，而轮次级压缩会把 repl 的代码块一并卷走。
① 搭在 repl 结果上（零新通道）；② 推到请求末尾（模型永远知道，但要一套 `ToolOutput.hint` + `llm` 签名
通道 + 每请求 ~140 token）；③ 拉（提示词教模型自己问 `_pie_state()`）。
③ **拿一次完整往返（几秒 + 更多 token）换一句稳定提示**，不划算；② 留着（真需要“永远知道”时再叠）。

**落地的 ①**：
- `repl_driver.py::_namespace()`：`user_ns` 里非 `_` 开头、且**不在 `user_ns_hidden`** 的名字
  （实测那个 hidden 表正好装着 `In` / `Out` / `exit` / `quit` / `open` / `get_ipython` / `_i*` 这些噪音）；
  每帧回 `state = {names[:32], total, defined[:16]}`（`defined` = 与执行前那份的差集）。
- `Reply.state: Option<Namespace>` → `repl.rs::headers()` 拼成 `[解释器] 共 3 个：df, f, math（本次新增：df）`。
- ⚠ **必须放头区**：`head_prefix` 保留的是**开头**（`tools.rs` 注释），正文尾部一截就没了
  —— 而“输出很长”恰恰是最需要它的场合。头区第一行不参与成败判定（`pane::tool_status` 只认
  `[exit=…` / `[工具错误]`，repl 本来就不发 `[exit=`）。
- `Option` 而不是空值：**没上报**（假驱动/老 driver）不加那行，**与「上报了、是空的」是两回事**
  （后者要输出 `[解释器] 空` —— “解释器是新的”正是模型最该知道的事）。
- 工具 doc 加一句告诉模型：“写代码前以这一行为准，别按记忆猜”。

测试：`repl::tests::namespace_digest_lands_in_the_header`（头区那行 + 没上报的驱动不凭空多行）、
`repl::tests::namespace_digest_survives_truncation`（超限落盘时它还在）。另拿 `~/.pie/repl/bin/python`
的真 IPython 跑了驱动：`math`/`df`/`f` 逐个进 `names`、`defined` 只在真正新增时非空。

## 2026-10-03（进程级状态不进历史：system prompt 末尾的「运行时状态」节）

用户：「轮次级压缩为啥会吃掉 system message? system message 不是一定会夹在两个 turn 中间吗」——**用户的前提对，而且正是机制本身**。

**核实**：`compact_turns` 的 span 是 `messages[u+1..end]`（相邻两个 user 的索引），即「两个 user 之间的**一切**」，
**不按 role 过滤**。而 `/cd` 那条 `已切换工作目录：…` 是 `messages.push()` 到末尾的 → 空闲时正好落在
「上一个 user 之后、下一个 user 之前」= **span 内部**。不是被删（整段 span 原样进 `context/turn-<hash>`，
`full_history` 展开能回来），而是**从模型当前上下文里消失**（摘要只留 `...[中间过程省略]...` + 最后一条 assistant 文本），
而且模型没有任何回查途径。

**顺带查出一个真 bug**：`/cd` 在回合进行中执行时 `session.try_lock()` 拿不到 → 那条 note **压根没进历史**，
只推了一句「历史里的说明稍后再生效」的 Notice——而代码里**没有任何“稍后补”的逻辑**（`pending` 零命中）。
所以这种情况比压缩那条更糟：cwd 改了、模型从头到尾不知道。

**修法（用户选 b：进程级状态根本不进历史）**：
- `config::runtime_state()` 拼一节运行时状态（标题常量 `RUNTIME_STATE_HEADING`，现在只有 cwd），
  由 `build_system_prompt` 拼在**最末**（`append_system_prompt` 因此不再是最后一节）。
- `Session::refresh_runtime_state()`（`aturn` 开头调）：取标题**最后一次**出现、只重拼尾部那节——
  幂等（cwd 没变则逐字相同 → 服务端提示词前缀缓存照旧命中），cwd 变了只动尾部。
- 为什么住 `messages[0]`：它**压缩免疫**（轮次级只在两个 user 之间动手，`messages[0]` 在第一个 user 之前；
  会话级明确「system 不动」）。代价是它在提示词前缀里 → 所以幂等重拼而不是每轮重建整个 prompt
  （那会重读 `AGENTS.md` / `MEMORY.md` 并让“记忆改动立即生效”这种未要求的行为变化混进来）。
- `/cd` 不再插历史消息（只切目录 + 一条给人看的 Notice + 作废 `@` 索引）；回合中拿不到锁时不留“稍后补”的空头话，
  而是明说数据目录的切换要等回合结束再 `/cd` 一次。
- `prompts/system.md` 加了一节「运行时状态」告诉模型这节每轮现取、以它为准。

测试：`session::tests::runtime_state_is_refreshed_in_place_on_the_system_prompt`（幂等 / 换 cwd 只动尾部 /
轮次级压缩后 cwd 还在）、`tui::app::tests::cd_switches_working_dir_and_announces_it`（改成钉「历史没被污染」）。

⚠ 一个坑（写测试时当场踩到）：**标题串会出现在提示词正文里**——我一开始在 `prompts/system.md` 里也用了
`## 运行时状态` 当小节标题，于是拼接结果里出现了两次，`matches(heading).count() == 1` 直接挂。
定位靠 `rfind`（**最后一次**出现 = 我们那节，永远在末尾）所以功能没问题；但提示词正文改成了不带标题的
行内说明，测试也改成「末尾是它」+「重拼不会多出几节」而不是数绝对次数。
**尚未做**：repl 的状态摘要将来走同一节（跨重启、状态账本那套见前文与 `docs/repl-tool.md`）。

## 2026-10-03（`compress_level: u8` + `raw_path` → `compaction: Option<Compaction>`）

用户：「`compress_level` 有存在的必要吗？」——**数字没有，判别式有，但它不该是两个要手工保持同步的字段**。

**证据（四个读者要的都是「是哪一类」，没一处按数字排序）**：`compact_tools` 问「这条 tool 消息已压过吗」、
`compact_turns` 问「这一轮已经是摘要了吗」、`compact_session` 问「这是窗口摘要吗」、
`full_history` 问「落盘件是消息数组还是纯文本」。`>= 1` / `>= 2` 只是写法，1<2<3 的序关系**不是承重的**。

**改法**：
```rust
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Compaction {
    Tool { path: String },            // 一定有原文（「工具级」的定义就是输出已落盘）
    Turn { path: Option<String> },    // 唯一允许「已压过但没落盘」（落盘失败）
    Session { path: String },
}
```
`Message.compaction: Option<Compaction>` —— 与 `context::CompactEvent` 同构（同样变体 + `level()` 导出数字），
**两处压缩元数据不再是两种形状**。于是昨天那个 bug 的类型（`mark_compressed(1, None)` =「1 却没有指针」）
从字段层就构造不出来了（昨天的具名方法只收紧了「写」那一侧，字段还是 `pub` 的裸 `u8`）。
三个具名方法退化成 `Compaction::{tool,turn,session}` 三个构造器 + 直接赋值。

**只用 `raw_path` 单字段不行**（试过）：`compact_turns` 必须认出**落盘失败**的轮次摘要（否则同一轮
每轮重压、越包越深），`compact_session` 要分开「已有窗口摘要」与「待归档内容」，`full_history`
要分「JSON 消息数组」与「纯文本输出」——`Option`（没压过 vs 压过没落盘）+ 变体（三类）两个维度都必要。

**顺带改了**：`cli::referenced_raw_paths` 的消息侧扫描改成读 `compaction.path`（它现在有测试覆盖了）；
`bindings/pie-py` 的 `_pie_rs.pyi` Message 字段同步（顺手删了早就没了的 `raw_hash`）。
**不保兼容**（按用户指示）：旧会话文件里的 `compress_level` / `raw_path` 键会被当未知字段忽略
（→ 消息级不再展开，`full_history` 退回压缩形式本身；`__meta__.compaction_events` 的 alias 仍在，
gc 保护不受影响）。

## 2026-10-03（修：工具级压缩静默失效 —— 没落盘的 tool 消息也被标成 `compress_level = 1`）

用户：「检查一下 `chat-*.jsonl`，为啥 tool 的 `compress_level=1`？应该还没到触发压缩的时机吧？」

**诊断**：水位确实没到（`usage.prompt_tokens` 112k vs 软阈值 736k，首行 `__meta__` 里连 `compaction_events` 都没生出来）。
`compress_level = 1` 是另一回事：`Session::aturn` 回填工具结果时**无条件**调
`msg.mark_compressed(1, out.spill.as_deref())`，而旧的 `mark_compressed` 对 `path` 才做 `Some` 判断、`level` 照收
→ `spill` 为 `None` 时结果就是「级别 1 + 无指针」，**每条 tool 消息一出生就如此**。

**后果**：`compact_tools` 的第一道门是 `m.compress_level >= 1 → continue`（意思是「已压过」）
→ **工具级压缩永远压 0 条**，是死代码；自动压缩只剩轮次级，`/compact tools` 也压不动。
`compress_level` 也从「已压缩」退化成「这是个 tool 消息」。

**引进点**：`31436f6`（2026-09-30「落盘路径结构化」）把文本嗅探 `mark_tool_spill` 换成 `mark_compressed` 时写成了无条件调用。
**测试为什么没抓到**：唯一相关的 `context::tests::shell_spill_is_set_on_the_message_and_gc_keeps_it` 是手搓 message、
从不走 `aturn`；Rust 测试里也没有 HTTP stub，跑不了「成功工具调用」的端到端用例。

**修法（顺手把不变量做进类型）**：`Message::mark_compressed(level, Option<&Path>)` 拆成三个具名方法，
与 `context::CompactEvent` 的 Tool / Turn / Session 一一对应：`mark_tool_spilled(&Path)` /
`mark_turn_compacted(Option<&Path>)` / `mark_session_archived(&Path)`。级别 1 的构造路径里**必须**有 `path`
→ 「1 却没有指针」这个状态**构造不出来**；`spill` 为 `None` 时压根不调。既有约定全保留：
「只升不降」与「轮次级落盘失败 → 2 + 无指针」。按用户「快速迭代、不欠旧账」的指示，**不做**旧会话文件的归一化迁移。
测试：`llm::tests::compaction_markers_keep_level_and_path_together`。

## 2026-10-01（滚动条 thumb 贴不到底）

用户：「看看右边的 scrollbar，我已经划到最底部了」——截图里 thumb 停在轨道中段（后面还空着一大截）。

**根因**：ratatui 的 `ScrollbarState::position` 满量程是 `content_length - 1`
（`thumb_start = position*track/(content-1+viewport)`），而 `App::render_scrollbar` 直接拿「总行数」当 `content_length`
→ 分母多算 `height - 1`：滚到底 `thumb_start` 只到轨道 `total/(total+height-1)` 处（贴顶倒是准的；
`total/height` 越大偏差的**比例**越小，内容只比视口大一点时一眼可见）。

- 改传「**可滚位置数**」`total - height + 1`：满量程正好 = 最大偏移 `total - height`，于是
  `thumb_len = round(V*T/total)`、贴底 = `thumb_start + thumb_len == 轨道底`。消息流与画布共用这一个函数，一处改两处好。
- 顺带：点/拖到轨道最底行的可视结果也终于自洽（修前 `scrollbar_jump` 把偏移拖到 `0` 时，thumb 同样贴不到底）。
- 测试：`tui::app::tests::the_thumb_reaches_the_track_bottom_when_scrolled_to_the_end`
  （贴底占住轨道最后一行、贴顶占住第一行；用例特意挑 `total` 只比视口大一点的场景，分母算错才看得出来）。

## 2026-10-01（repl 的图活过重启：转存 `files/` + `__meta__.files.calls`）

用户：「为啥关闭重新打开 pie，repl 的 image 就消失了？」→ 拍板「driver 出图后存进 `~/.pie/files/`」并「复用 `__meta__.files`」。

**根因**：图原先是纯运行时附件（driver 落的临时 PNG → `ToolOutput.images` → 画布），会话文件里根本没有它
→ `-r` 时 `Repl::from_messages` 只能填 `Vec::new()`；而临时 PNG 一小时后还会被 driver 自己清掉。

- `repl.rs::format_reply`：把 driver 的临时 PNG 读成字节后走 `storage.store(StoreType::Blob)` 转存成
  内容寻址副本 `files/img-<hash>.png`（同内容只落一份、0o600、原子写）→ 进 `ToolOutput.images`。
- `session.rs::record_repl_images`（`aturn` 里工具结果入历史后调）：把副本登记进 `__meta__.files` ——
  `local` 让 `files gc` 认得出「还被引用」，`calls` 记下是哪几次调用产出了它（`hash → entry` 没有调用维度，
  这是 `-r` 配回画布的唯一线索）。与 `read` 那条路共表 → 只补自己那几项，**按字段合并**。
- `ensure_image_file` 的写入从整条 `insert` 改成按字段合并（同 hash 的两条来源不再互抹 `file_id` / `calls`）。
- `Repl::from_messages(messages, files)`：按 `files[*].calls` 建反向表把图填回对应 entry（`local` 不在就当没图），
  贴底时预选最近一张；`App::new` 传入 `&session.files`。
- `pie files list`：没 `file_id` 的（本地图）显示 `file_id=-  过期=-`（不再拿 `?` / `永久` 误导）。

判据复习（用户问过）：`collect_file_garbage` = 「`files/` 下常规文件 ∩ 未被任何会话 `__meta__.files[*].local`
引用 ∩ mtime ≥ 24h」—— **与 `expires_at` / `file_id` 无关**，所以保命只需一条带 `local` 的登记。

测试：`repl::tests::driver_images_land_in_the_local_store`（假驱动喂临时 PNG → 落在 `files/`）、
`session::tests::repl_images_are_registered_for_gc_and_resume`（登记 + 落盘后 `gc` 保住 + `calls` 去重追加）、
`tui::repl::tests::resume_restores_the_image_recorded_in_meta_files`。另用手头 venv 的真 matplotlib
临时跑了一次端到端（图 → `files/img-a87ed86998952d74.png`，PNG magic 正确），验完删。

## 2026-10-01（REPL 画布也有滚动条）

用户：「tui Repl 也加个 scrollbar 吧」。

- **画布右缘固定留 1 列**（与消息流同口径：画布也折行、也吃 `width`，不能「有溢出才留」），只有溢出才画 thumb；
  画法抽成 `App::render_scrollbar`（消息流与画布各调一次，样式只有一处）。
- 点/拖：`App::scrollbar_jump` 按 tab 分派 —— 消息流改 `App::scroll_from_bottom`，画布交给 `Repl::jump_to_row`
  （同一套线性映射）。为此 `Repl` 在 `render` 里记下上一帧的 `total` / `top` / `viewport`，并给出
  `total()` / `top()`（`App` 画 thumb 与换算偏移都要用）；画布视图下 `App.body` 仍是空的 → 画布本身不成
  「文本面」（上面按下不起框选），`surface_at` 只多认右缘那 1 列；消息流那份偏移与输入框/状态栏完全不受影响。
- 测试：`jumping_by_row_maps_the_scrollbar_onto_offsets` / `jumping_does_nothing_without_overflow`（`Repl` 层）
  + `the_repl_canvas_has_its_own_scrollbar`（`App` 层：几何、`surface_at`、点/拖只动画布）。

## 2026-10-01（改名：`src/tui/repl_view.rs` → `src/tui/repl.rs`，`ReplView` → `Repl`）

用户：「repl_view.rs -> repl.rs, ReplView -> Repl」。

- 模块声明 `pub mod repl;`（`src/tui/mod.rs`），类型/方法/测试全改 `Repl`；两处 `use`：
  `app.rs` 的 `use super::repl::{Repl, Tab};`、`status.rs` 的 `use super::repl::Tab;`。
- 与顶层 `src/repl.rs`（**repl 工具**）同名不同模块（`crate::tui::repl` vs `crate::repl`）——两边都没跨引，
  不存在歧义；`Tab::Repl` 变体与 `Repl` 类型不同命名空间，也不冲突。
- **视图指示是小写 `cr`**：接手这棵树时 `Tab::label()` 的返回值是 `"c"` / `"r"`，我先按上一节的 `CR`
  改回了大写 → 用户确认**小写是他改的** → 翻回 `"c"` / `"r"`，状态栏文本断言（`status.rs` / `app.rs`）
  与 `AGENTS.md` / `MEMORY.md` 一并同步（上一节那条写 `CR` 的已被这条取代）。

## 2026-10-01（状态栏视图指示：`Chat │ REPL` → `CR`）

用户：「我说的是 status_line 里面的 view_tabe 的显示从"Chat | REPL"变成"CR"两个字符。」

- `Tab::label()`（`repl_view.rs`）从 `Chat` / `REPL` 变成**一个字符**（`C` / `R`），`status::view_tabs`
  去掉中间那根 `│`：两档挨着显示成 ` CR `（4 格，原来 13 格），当前那档仍是 accent + 粗体、另一档 muted
  （宽度仍参与 `status_line` 的填空计算：`view_len` 4）。新增用例 `view_tabs_marks_the_current_one` 钉住
  「哪一档 accent / 哪一档 muted / 失焦全 muted」；pty 实测确认 `C`→`R` 切过去后是 `R` 亮。
- 顺带修了三条**原本就红**的断言（与本次改动无关：期望串里的空格位置一直和真实渲染不符，我用临时
  回插旧串验证过）：名字 span 自带尾空格 + tail 前缀 ` │ ` → **cwd 后是两个空格**、用量与余额之间**一个**
  空格；`status_line_shows_zero_usage_before_any_report` 里 `│` 的计数 1 → 0（视图指示里那根也一起没了）。

## 2026-10-01（修：REPL 画布的图小了一半、还浮在画布中间）

用户贴了张 TUI 截图：「这是你现在的显示效果，很明显不对吧」——图小小一张压在代码中间，右下角那块浮层里空空的。

**根因**：`Picker` 的 `FontSize` 是**猜**的（`halfblocks()` 自带 10×20）。iTerm2 协议是按**像素**发图的
（`1337;File=…;width=Npx;height=Mpx`），终端就照这个像素数 **1:1** 画 —— 所以 `FontSize` 与终端真实字符格
差多少，图就按那个比例缩错多少。本机 Kaku 的字符格是 **20×58**（`TIOCGWINSZ`：2580×1914 ÷ 129×33）：
拿 10×20 算出来的 1210×440 图只有 **51×6 格**（应为 61×8 格，正好差一倍），而 `Image` 是**顶在**右下角
浮层的左上角画的 —— 看上去就是「一张小图浮在画布中间、压着代码」。

- `tui::pick_terminal_protocol`：字体尺寸改为**问终端**（`crossterm::terminal::window_size()`，只做
  `TIOCGWINSZ`、不读 stdin），问不到才退回 10×20；构造走 `Picker::from_fontsize`（唯一能自定 `FontSize`
  的入口，已 deprecated → `#[allow(deprecated)]`）。
- 契约测试 `the_image_is_encoded_in_the_cells_of_the_real_terminal_font`：20×58 的格子里，1210×440
  必须编成 **61×8 格** / `width=1220px;height=464px`（= 格数 × 每格像素，向上取整到整格）。
- 图仍然按**原像素 1:1** 出屏（`Fit` 只缩不放）：129 列画布上图占 61 列、落右下角，正好避开 60 来列宽的代码正文。

## 2026-10-01（REPL 画布的图：**浮**在右下角 + 放大）

用户：「repl_view 的图片放在右下角，而且现在图太小了，放大点。」→「图片现在是浮在右下角那种，文本
还是要占据全部 repl_view 画布的。图还是不够大。」

- `ReplView::split`：文本**永远拿到整块画布**；有图时额外在**右下角浮**一块**固定 Rect**（不随滚动重传）。
  浮层取画布 **4/5 宽 × 4/5 高**（`IMAGE_MAX_ROWS` 24 → 60）。图**压在文本上**（overlay），不再把文本挤上去。
- `ReplView::render_image`：编码拿整个浮层当上限（`Fit` 只缩不放），再把编出来的 `Protocol`（`Protocol::size()`）
  **贴到浮层右下角**——图比浮层小时靠右下沉、左上露出底下的文本，像浮在字上。
- 效果（120×40 画布、10×20 字体）：宽图 77×16 → 96×20 格；方图 32×16 → 63×32 格。新增几何单测
  `the_image_sits_in_the_bottom_right_corner`（断言图贴右下角、文本区 == 整块画布）。

## 2026-10-01（REPL 画布贴图：`repl` 里的 matplotlib 图直接显示在 TUI 里）

用户：「现在可以轻松实现 repl 渲染图片了吧」→「使用 Kitty graphics protocol 呢？它和 iterm 图片协议有啥区别？」
→ 讨论后定案：**ratatui-image 11.1.0 + iTerm2 优先**。

- **数据通道**（结构化，**不嗅探正文**）：`repl_driver.py` 在 `post_execute` 扫「还开着的 matplotlib figure」
  → `savefig` 到临时目录（`PIE_REPL_IMAGE_DIR` 可覆盖，缺省系统临时目录；顺带清 1 小时前的旧图）→
  `Reply.images` → `ToolOutput.images`（新字段，与 `spill` 同级）→ `TurnEvent::ToolResult.images` → `ReplView`。
  **为什么在 `post_execute` 抓、而不 patch `plt.show`**：Agg 下 `show()` 是 no-op，而用户往往在
  **同一个 cell** 里 `import` + `plot` + `show` —— 执行前 patch 来不及，执行后扫「还没关掉的 figure」一定抓得到。
- **渲染**：画布下方固定区（约 2/5 高，最多 24 行）显示**跟随滚动位置**的那张图（用户：「图片应该也要可以
  滚动吧？」）——`ReplView::Entry` 自己带 `images`，滚动时取「可见范围里最后一条记录」再往前找最近一张
  （那条没图就沿用上面那张，比闪成空白/一直挂最新那张都自然）。布局用「画布里有**没有**图」判断，
  不用「当前选中哪张」——否则滚到没图的区域时图区会忽现忽没，文本区高度跟着抖。
  为什么不做「图像混在文本流里滚」（jupyter 那种）：iTerm2 无状态，位置一变就得重传整段 base64；
  而且半张可见时没法安全裁剪（会贴到别处去）。固定 Rect + 换图时重编，代价最小。
  `Protocol` 按区域编码一次；用无状态 `Image` widget——`StatefulImage` 在 render 时 resize + 编码 = **阻塞渲染线程**。
- ⚠ **协议档位不用 IO 探测**：`Picker::from_query_stdio()` 把「写查询 + 读回应」放在**独立线程**，
  超时（终端不回应很常见）后那个线程**杀不掉**，会继续跟 crossterm 抢 stdin —— 实测接线后 `←`/`→`
  **完全失效**（普通字符侥幸能进）。改成 `tui::pick_terminal_protocol()` 按环境变量定：
  kitty / ghostty → Kitty；iTerm2 / WezTerm / **Kaku**（WezTerm 的 fork，`TERM_PROGRAM` 不叫 WezTerm）/ rio / vscode → Iterm2；
  其余 → Halfblocks。字体像素尺寸用 `halfblocks()` 自带的 10×20 估值（只影响缩放比例）。
- **为什么 iTerm2 而不是 Kitty**（ratatui-image README 的兼容性矩阵）：WezTerm 系**只有 iTerm2 无 bug**
  （kitty 的 unicode placeholder 实现不完整，作者在源码里主动拉黑）；Kitty/Ghostty 才用 Kitty 协议。
  而我们的场景（固定 Rect、静态图、不滚动）本来也用不上 kitty 的杀手锏（placeholder / image id /
  共享内存 / 压缩）——它真正值钱的地方是「图像随文本滚动」，而那正是我们绕开的。
- **resume**：`ReplView::from_messages` 按历史重建 code/output（`Cell::from_messages` 的 repl 版）；
  图**不回放**（运行时附件，不进会话文件）。
- 依赖：`ratatui-image 11.1`（`default-features = false` + 只 `crossterm`；默认的 `chafa-dyn` 要
  pkg-config + libchafa C 库，`image-defaults` 实测也不必）。
- **验证**：单测 10 例（halfblocks 出块字符 / iTerm2 序列进 buffer / 图读不出来降级提示 / 无图不切图像区 /
  只有 repl 进画布 / resume 回放 / 滚动选图 / 没图的记录往前找 / 图区不抖）；端到端跑 driver（同 cell
  import+plot+show 也能抓到、无图的 cell 不误报、跨 cell 也行）；**pty 真机**：切到画布时终端里出现
  1 次 iTerm2 序列；再用两张不同的图滚上滚下——滚动过程中确实出现了**两种**不同的图像数据
  （固定 Rect + diff 生效：图没变就不重发）。

## 2026-10-01（TUI：REPL 画布 tab —— `←`/`→` 切视图，`/repl` 进、`Esc` 回）

用户：「感觉不是很好嵌入当前消息流；是不是可以新建一个屏幕（画布），在那里面单独更新 repl 的
code/output。然后我们可以通过键盘的 pageLeft/pageRight 来切换，这样可行嘛？」→ 确认可行（比嵌消息流
正确），键位改成 `←`/`→`，落地。

- **两个视图（tab）**：`Chat`（消息流）/ `Repl`（REPL 画布）。新文件 `src/tui/repl_view.rs`：
  `Tab` 枚举 + `ReplView`（记录 + 折行 + 滚动）。**不嵌消息流**的核心理由：独立画布 Rect 固定，
  将来贴 matplotlib 图（ratatui-image）不会因为滚动被反复重传。
- **数据零新通道**：`TurnEvent::ToolCall/ToolResult` 里 `name == "repl"` 的事件顺手喂给 `ReplView`
  （工具层 / session 层一行未改）；消息流里那行工具摘要**照旧保留**。
- **键位**：`←`/`→` **只在输入框为空时**切视图（非空时它们是输入框的光标键——必须让位，否则没法移光标）；
  `/repl` 进、`Esc` 回（`Esc` 在画布里优先于其它 Esc 语义）；`PgUp`/`PgDn` / 滚轮作用于**当前**视图。
  ⚠`PageLeft`/`PageRight` 在终端里**不存在**（crossterm 只有 `PageUp`/`PageDown`：`ESC[5~`/`ESC[6~`）。
- **折行复用** `pane::wrap_segments` / `WrapMode`（两者改成 `pub(crate)`）——不引第二个折行实现
  （`wrap_segments` 返回的是**字符下标**，调用方按 `chars()[start..start+len]` 切）。
- 状态栏最左加视图指示 `Chat │ REPL`（当前那档 accent + 粗体，其余 muted）；`status::hint_text(busy, tab)`
  按视图换 placeholder 文案。
- **测试**：`repl_view` 单测 6 例 + `app` 集成 4 例（←/→ 只在空输入时切、`/repl`+`Esc`、
  只有 repl 事件进画布、空画布有提示）。改状态栏布局后需同步 `status_line` 的断言（`name_span` 取模型名那个
  span，不能拿 `spans[0]`）。

## 2026-10-01（新增 `repl` 工具：**会话内持久**的 IPython）

用户：「增加一个工具 `repl`（python REPL，为了简便基于 IPython）……状态在当前 session 里可以保持。
具体怎么实现我还没想好，调研分析一下给报告」→ 报告 `docs/repl-tool.md`；用户选**路线 B**、要求落地。

- **路线选型**：长活子进程 + `IPython.core.interactiveshell.InteractiveShell.run_cell`（**路线 B**）。
  对比过路线 A（jupyter_client + ipykernel，真 kernel）并**实测了整套 ZMQ/消息协议**（连接文件、
  `<IDS|MSG>` 帧、HMAC 签名、iopub 序列、`interrupt_request`、stdin 通道）。结论：
  **A2（Python 侧 `jupyter_client` 代理）的 Rust 侧与 B 一模一样**（同一套定长协议），只是多了
  依赖/进程/端口——所以先上 B，`Repl` 接口不变，将来要 kernel 语义只换 Python 脚本。
- **状态落点**：`ToolCtx` 新增 `state: Arc<tools::SessionState>`（`TypeId → Arc<T>` 泛型槽），
  `Session` 建一份、`tool_call` 每轮 clone 进去。**不放 `ToolRegistry`**（绑定里 `builtins(cfg)` 会被
  多个 session 复用 → 状态串台）、**不放全局 map**（生命周期/清理没答案）。
- **`src/repl.rs` + `src/repl_driver.py`**：驱动用 `InteractiveShell.instance()` + `capture_output`；
  实测后关掉两处“污染”：`displayhook.write_output_prompt`（去掉 `Out[n]: ` 前缀，避免与 `res.result`
  重复）与 `showtraceback`（IPython 自带的带色 traceback 直接写 stdout，改由驱动给一份纯文本
  traceback）。输出 = stdout + stderr + traceback。
- **进程/并发**：子进程归一个 **owner task** 独占（读帧**永不进 `select!`**——`read_exact` 非 cancel-safe，
  半帧会错位）；工具只发 `mpsc` 请求 + 等 `oneshot`；同一会话用 `tokio::sync::Mutex` 串行。
  取消/超时给**进程组**发 `SIGINT`（保状态），停不住再 `SIGKILL`（丢状态、下次重启）。`kill_on_drop(true)`。
- **对齐现有契约**：异常**不算工具失败**（是 REPL 正常输出，不打 `[exit=…]`）；超限走新抽出的
  `tools::head_prefix` + `Storage::store(Raw{prefix:"repl"})` 落盘 + 指针（与 bash 同款，bash 也改用 `head_prefix`）。
  缺 IPython / 解释器起不来 → 把子进程 stderr 文本化回给模型（`[工具错误] …`），不崩。
- **`_python` 支持 `~`**：开头的 `~` / `~/…` 展开成 $HOME（`Command::new` 不自己展开；不展开就会
  「启动解释器失败: No such file or directory」）。
- **测试**：`repl.rs` 内 9 例用**假驱动**（不依赖 IPython）盖状态保持/不串台/错误合并/截断落盘/缺解释器/
  取消/超时；另手动用真 IPython 跑通端到端（状态、`math.sqrt`、`%timeit`、traceback）。`builtin_tool_names`、
  `tools_from_spec_*` 与绑定的 `builtins()` 用例同步更新。

## 2026-09-30（`compact_session` / `clear_window` 改用 `std::io::Result`：错误上下文在底层只写一次）

用户：「`compact_session` 返回 `Result` 这 ok，但是它可以返回 `std::io::Result` 吗？我不想手写 error message。」
—— 可以，而且早该如此：`Storage::store` 本来就是 `std::io::Result<PathBuf>`，那句
`map_err(|e| format!("写窗口块失败: {e}"))` 是纯手写包装。

- `context::compact_session` → `std::io::Result<Option<(PathBuf, CompactEvent)>>`；
  `Session::clear_window` → `std::io::Result<usize>`（沿途零手写 message）。TUI 的
  `format!("切换窗口失败：{e}")` 与绑定的 `Ok(self.lock()?.clear_window()?)`（pyo3 自带
  `From<io::Error> for PyErr`）都不用改。
- **错误上下文下沉到唯一落盘出口**：`Storage::write_atomic` 给每个 io 错误补上路径
  （`Error::new(e.kind(), "<path>: <e>")`）—— std 的 `io::Error` 不带路径，写在底层一处，
  于是 `store()` 的所有调用者（bash 落盘、图片副本、压缩原文、窗口块）都受益，上层不必各自拼 message。
- 验证：`cargo test` 209（lib）+ 4（bin）全绿；clippy 14；绑定 27。

## 2026-09-30（`compact_session(messages, config, storage)`：与 `compact_tools` 同形）

用户点名了签名。原来 `head` / `tail` 是**单传的两个 usize**（调用方从 `config.compaction.session` 里
取出来），而它们本来就是 `SessionCompaction` 的字段 —— 直接把 `&SessionCompaction` 传进来，
参数就回到与 `compact_tools(messages, &ToolCompaction, storage, cb)` 同形（`messages → config → storage`）。

- 调用方 `Session::clear_window` 反而更短：私有的 `window_sizes()` **删掉**（它只为“取 head/tail”存在，
  单一消费者 → 内联），换成三行取配置（`[compaction.session]` 没配就用 `Default`）。
- 验证：`cargo test` 209（lib）+ 4（bin）全绿；clippy 14；绑定 27。

## 2026-09-30（`keep_last_steps` 挪进 `[compaction.tool]`）

用户：「`Config.keep_last_steps` 是不是应该放入 `ToolCompaction`？」—— 是，它**只被工具级压缩用**
（`compact_tools` 的跨批次保护窗口），住在顶层却只服务一级坐标不明。

- `ToolCompaction` 加 `keep_last_steps: usize`（默认 7，值不变）；`Config.keep_last_steps` 删除
  （含 `to_toml`、默认模板、绑定 getter/setter、`.pyi`）。
- `compact_tools(messages, tool_config, storage, cb)` 少一个参数（keep 从 `tool_config` 里读）。
- ⚠ **配置迁移**：顶层 `keep_last_steps = N` 现在会被忽略（未知键静默跳过）→ 要保留自定义值
  就写进 `[compaction.tool]` 段。
- 验证：`cargo test` 209（lib）+ 4（bin）全绿；clippy 14；绑定 27。

## 2026-09-30（名字改回：`archive_window` → `compact_session`）

用户：「第三级（`compact_session`）存在，只是只能由用户手动触发！」

—— 对。level 3 从未消失：`compress_level = 3`、`CompactEvent::Session`、`[历史窗口: …]` 摘要、
`[compaction.session]` 的 head/tail 都还在，变的只是**触发者**（水位 → 用户）。所以名字该描述
“它是哪一级压缩”（`compact_session`），而不是“它物理上做了什么”（`archive_window`）。

- `context::archive_window` 改名回 `pub fn compact_session(messages, storage, head, tail)`
  （它现在**只服务于第三级**：唯一调用者是 `Session::clear_window`）。
- 名字的“三级”含义在文档里写明：自动压缩只做工具级（level 1）/ 轮次级（level 2），
  **第三级（会话级，level 3）只由用户手动 `/clear` 触发**。
- 验证：`cargo test` 209（含 `compact_session_spills_the_whole_window`）+ 4 全绿；clippy 14；绑定 27。

## 2026-09-30（归档只留给用户：`/clear` 是唯一入口，`archive_now` 删除）

用户：「`compact_session` 只能由用户手动触发 —— 假设可以自动触发，那岂不是模型输出着突然就 clear window 了？」

- 观察对，但真正的毛病比他说的更具体：**归档会打断「当前轮的工作记忆」**（刚读的文件、跑的命令只剩摘要），
  而 400 兜底恰好发生在回合中途。另有一个决定性论据：兜底其实**救不了场** ——
  已完成的历史太大时，轮次级本来就能压下去，用不着归档；真需要归档的是「当前轮自己就撑爆」，
  而那正是「只归档当前轮之前」无能为力的情形（上一轮把归档改成整窗口才有效，代价就是打断工作记忆）。
- **动手**：`context::archive_now` 删除；`WindowStore` enum 删除；`archive_window` 只剩 `/clear` 一个调用者，
  签名简化为 `archive_window(messages, storage, head, tail)`（直接落 `windows/`）。
- `aturn` 的 400 分支：只再强压一次工具级/轮次级；**压不动就报错收场**，并用 `log::warn` 给出出路
  （「可以 `/clear` 开新窗口，或调小单条工具输出上限」）。
- 验证：`cargo test` 209（lib，删了 `archive_now_spills_the_whole_window`）+ 4（bin）全绿；clippy 14；绑定 27。

## 2026-09-30（统一语义：`/clear` 与超限兜底都是「整窗口落盘」）

用户：「应该统一 `clear_window` 和 `compact_session` 的语义，都是把当前 window 内容全部落盘。」
—— 把「归档哪一段」这个差异消掉：

- `context::archive_window(messages, storage, store, head, tail)` 现在**就地**做完整件事：
  把 `messages[1..]`（旧窗口摘要除外）落盘成一块 + 按「system + 摘要链」重开窗口，返回 `(路径, 事件)`；
  没内容可归档 → `Ok(None)`。`WindowStore::{Compaction, Archive}` 定去处（`context/` vs `windows/`）。
- `compact_session` **删掉**（它原来只归档「当前轮之前」，正是要消掉的那个差异）；`archive_now` 变薄，
  成为 `archive_window` 在 `context/` 上的包装。
- `Session::clear_window` 调同一个函数（`Archive` → `windows/`），之后把 `messages[0]` 换成重建的
  system prompt —— 这是它与兜底唯一的差别（`/clear` 要反映 cwd / 记忆的变化）。顺带：`/clear` 不再
  从盘重算所有旧摘要（`messages` 里的摘要文本原地留着），`window_summary_messages()` 只留给 `load` 的 resume 重建。
- 验证：`cargo test` 210（含改名后的 `archive_window_spills_the_whole_window` /
  `archive_now_spills_the_whole_window`）+ 4 全绿；clippy 14；绑定 27 全绿。

## 2026-09-30（A+：自动压缩只做工具级/轮次级；`/clear` 与超限兜底共用 `archive_window`）

用户发现：「`compact_session` 了那就是把当前窗口归档了，那岂不是 `compact_turns` / `compact_tools` 都没必要了？」
—— 确实，而且是**删 `target` 判据那一步的直接后果**：原来有 target 时是逐级递进（压完工具级还超目标水位
才压轮次级、还超才归档），删掉后变成「一触发就三级全上」，前两级必然白做且直接吃到损失最大的一级。

- **自动压缩（`maybe_compact`）只做工具级 + 轮次级**；**会话级（整窗口归档）退出自动路径**。
- **`archive_window`（新，`context.rs`）**：把一段消息归档成窗口块 —— 落盘 + 摘要消息 + 流水事件；
  去处由 `WindowStore`（`Compaction(prefix)` → `context/`；`Archive` → `windows/`）定。
  **`Session::clear_window` 与 `compact_session` 共用这一条**（用户点名要求），差异只剩「归档哪一段」
  （调用方给切片）与去处。
- **`compact_session` 降级为超限兜底**：`archive_now(messages, config)` 是它的 pub 包装，只在 `aturn`
  的「400 上下文超限」分支里调（先 `compact(Auto)`，压不动才归档）；`[compaction.session]` 关掉 → 兜底也不归档。
- 顺带：块格式统一成 pretty JSON 数组（`/clear` 原来是 JSONL；`load_window_dicts` 两种都读，存量块不受影响）；
  `CompactStats.session` 字段、「会话级」的 TUI/绑定展示与 `.pyi` 一并删。
- 验证：`cargo test` 210（lib，含新增 `auto_compaction_never_archives_the_window` /
  `archive_now_archives_before_the_current_turn`）+ 4（bin）全绿；clippy 14；绑定 27 全绿。

## 2026-09-30（`clear_window` vs `compact_session`：不合并，但少读一遍盘）

用户问「`Session::clear_window` 实际上是不是做 `compact_session` 的事？能利用 `compact_session` 完成吗？」
→ 结论：**机制同源、策略不同** —— 两个都是「归档一段历史 → 窗口块 + `[历史窗口: …]` 摘要 system 消息」，
但四项策略不一样：归档范围（全部 vs 当前轮之前）/ 落盘去处（`windows/` 用户主动归档、gc 不碰
vs `context/` 压缩产物、gc 的地盘）/ system prompt（重建 vs 保留）/ 重建布局（`windows` 字段动态重建
vs 旧摘要留在上下文）；失败语义也不同（`/clear` 宁可不整理也不丢历史 → `Result`）。
这些**不是重复代码而是两种语义**；上参数化只会换回四个开关。两者**已经**共享了所有该共享的小件
（`summarize_turns` / `build_window_summary` / `CompactEvent::session` / `Storage::store` / `window_sizes`）。

- 顺手清掉唯一一处真重复：`compact_session` 原本对同一个窗口块**读两遍盘、算两遍摘要**
  （`build_window_summary` 内部一趟 + 紧接着 `summarize_turns(&load_window_dicts(&path))` 又一趟）
  → 抽 `window_summary_text(path, body)`（拼「指针 + 正文」）：
  `build_window_summary` = 读盘 + summarize + `window_summary_text`；归档路径算一次 `digest`，
  同时喂消息与事件。
- 验证：`cargo test` 208（lib）+ 4（bin）全绿；clippy 14（与基线一致）。

## 2026-09-30（`content_text` 变成 `Message` / `Content` 的方法）

用户：「content_text 功能是不是应该变为 Message 的方法？」——对，而且更好：它的参数本来就是
`Option<&Content>`，而**每个调用点都在传 `m.content.as_ref()`**（session 6 处 / TUI 3 处 / context 内部）
—— 说明它要的其实是「一条消息的可读文本」，不是「一个 `Option<&Content>`」。

- 底层拆两半，都住 `llm.rs`（纯数据操作，不依赖 context）：
  `Content::text()`（纯文本原样 / 多模态 parts 拼 text 片段 + 图片占位）+
  `Message::content_text()`（`content.as_ref().map(Content::text).unwrap_or_default()`）。
  名字**不叫** `content()`：`content` 是公开字段（`Option<Content>`），同名方法会让 `m.content` /
  `m.content()` 一读就错。
- `context::content_text` **删掉**；`summarize_turns`（处理的是会话 JSON 的 dict，不是 Message）
  改走 `content_from_value(...).map(|c| c.text())`；测试里那个零逻辑的 `text_of` 包装也删了。
- 验证：`cargo test` 208（lib）+ 4（bin）全绿；clippy 14（与基线一致）。
- 顺带：`context::content_from_value` 也变成 **`Content::from_value`**（手写解析：`"text"` → `Text`、
  `[...]` → `Parts`，其余 `None`；与 serde 的 `untagged` 等价，但更直白也更快）—— 于是
  「content 的形状 / 可读文本」都住在 `llm.rs` 的 `impl Content` 里，`context.rs` 不再有 content 层的东西。

## 2026-09-30（`context.rs` 的 GC 搬进 `cli.rs`）

用户：「context.rs 里面和 cli 有关的移入 cli.rs 吧」。`referenced_raw_paths` / `collect_context_garbage`
（+ 私有 `absolutize`）正是 `pie context verify|gc` 的数据源，与 `cli.rs` 里已有的图片副本那份
（`iter_session_files` / `collect_file_garbage`）同类 → 搬过去；测试 `gc_keeps_referenced_files_only`
跟着搬并改名 `context_gc_keeps_referenced_files_only`（与图片那份命名对齐），`write_session_with_events`
helper 在 `cli.rs` 的 tests 里也备了一份。

- `context.rs` 只剩压缩本身（三级压缩 + 落盘指针），模块 doc 指向 [`crate::cli`]；
  `pretty_indent1` **留在 context**（它服务 `compact_*` 的落盘，`--mode transcript` 只是搭车用）。
- `main.rs` 的 `context verify|gc` 改调 `cli::…`；`context.rs` 里那个跨模块断言（工具落盘 → gc 不删）
  改走 `crate::cli::…`。
- 验证：`cargo test` 208（lib）+ 4（bin）全绿；clippy 14（与基线一致）；绑定 27 全绿。

## 2026-09-30（`Message::assistant` 补齐，删掉 `context::text_message`）

- 构造器一族（`system` / `user` / `tool_result`）缺了 `assistant` → 补上 `Message::assistant(text)`
  （纯文本；带 `tool_calls` / `reasoning_content` 的那条仍在 `aturn` 里手设字段）。顺手把三处手搓
  （`Session::push_assistant` / `push_error_turn` / 取消收尾）与 `context` 测试里的 `assistant_text` helper 换掉。
- `context::text_message(role, text)` 随之**删掉**：两个调用点一个变 `Message::assistant`、
  一个变 `Message::system`（本来就存在）—— 又一个「单一用途的泛化参数」消失。
- `context::set_raw` 退役：它那一行（写 `raw_path`）升成 `Message::mark_compressed(level, Option<&Path>)`
  —— `compress_level` 与 `raw_path` **成对设置**只此一处（工具级 / 轮次级 / 会话级三条压缩路径 +
  resume 重建窗口摘要共用；`None` 表示落盘失败，只标级别）。随后 `Message::with_spill` 也**删了**
  （它与 `mark_compressed` 完全重复，且只有一个调用点）—— 四条落盘路径现在都走 `mark_compressed`。
- 验证：`cargo test` 208（lib）+ 4（bin）全绿；clippy 14（与基线一致）。

## 2026-09-30（落盘路径结构化：`ToolOutput { text, spill }` + `Message::with_spill`）

用户问「`mark_tool_spill` 是不是应该内联进 `Message::tool_result`」→ 澄清后他给出了真正的意图：
**消息构造出来就该是最终形态**（工具输出过长已落盘时，`raw_path` / `compress_level` 当场就设好），
而不是「先造好、再拿正文里的指针去嗅探补一刀」。

- **`Tool::call` 的返回从 `Result<String, ToolError>` 改成 `Result<ToolOutput, ToolError>`**
  （`ToolOutput { text, spill: Option<PathBuf> }`）：只有 `bash` 超 `_max_lines` / `_max_bytes` 时给 `spill`
  （落盘失败 → `None`，正文里的 `(落盘失败: …)` 照旧）。`ToolOutput` 实现 `Deref<Target = str>` + `Display`
  → 测试与调用点的 `out.starts_with(…)` / `format!("{out}")` 几乎不用改。
- **`Message::mark_compressed(1, spill)`**（`llm.rs`）：纯数据的一步——`Some(path)` →
  `compress_level = 1` + `raw_path`；`None` 直通。所以 `llm.rs` **不需要依赖 context**（没有反向依赖、也没有 IO）。
  （当天稍后 `Message::with_spill` 被删：它与 `mark_compressed` 完全重复。）
- **删掉文本嗅探那一整套**：`context::mark_tool_spill` / `extract_spill_path` / `pointer_path`
  全部删除（连带「read 回来的源码字面量会被误判 → 按工具名 gate → `path.exists()` 双保险」那串补丁）。
  `aturn` 回填工具结果时改成一眼睛能看完的三行：`spill` 有值 → 记一条 `CompactEvent::tool` + `mark_compressed`。
  正文里那行 `[工具输出全文已保存: <path>]` **保留**（那是给模型看、让它能读回的指针）。
- **绑定**：Python 工具的调用体从 `Ok(text)` 改成 `Ok(ToolOutput::text(text))`（Python 工具没有落盘通道）。
- 验证：`cargo test` 208（lib）+ 4（bin）全绿；clippy 14（与基线一致）；绑定 `maturin develop` + `pytest` 27 全绿。

## 2026-09-30（压缩水位只认 API 上报：删掉 token 估算那一整条链）

用户从「`raw_tokens` 能不能直接拿 `usage` 填」一路问到「我们真的需要 `message_tokens` 吗」，
读了一圈 DeepSeek 的 Chat Completions 文档（`usage` 的粒度是**整个请求**，没有逐消息分项）后拍板：
**不做估算**，水位只看服务端上报 —— 并点名「单条 tool 消息几十万 token 不正常，我给 `read` 加
`_max_lines`/`_max_bytes`、给 bash 输出做 clip 就是为了这个」。

- **`maybe_compact(messages, config, reported)`**：只看上一次 `usage.prompt_tokens`（≥ `soft_limit()` 就压）；
  `reported = None`（本次会话还没发过请求）→ **不压**。`aturn` 的请求前 / 请求后两次都传
  `self.usage.prompt_tokens`（请求后那次拿到的是刚回来的最准值）。
- **各级压到不能再压**：`compact_turns` 的 `target` 参数与「压到目标水位」判据删除（反事实无法用实测判定），
  `target_ratio` 配置项、`Config::target_limit()` / `target_ratio()`、绑定同名方法与 README 的「迟滞」说明一起删。
- **删掉整条估算链**：`message_tokens` / `messages_tokens` / `content_tokens` / `chars_div4` / `IMAGE_TOKENS_MAX`
  + `Message.raw_len` / `raw_tokens`（`set_raw` 只记 `raw_path`）；`CompactStats.saved_tokens`（收益本身就是估算值）
  与 TUI / 绑定的对应展示一起去掉；`/stat` 的「各角色占用（估算）」改成**条数**、没有上报时明说「尚无 API 上报」、
  落盘原文量改用**字节**（不再 `/4` 折 token）。
- **新增安全网**（不是估算的替代品，是判据失手的兜底）：`LlmError::is_context_overflow`（400 + 关键词，
  与 `is_stale_file_error` 同款）→ `aturn` 命中就**无视水位**强制 `compact(Auto)` 一次再发（没压动就照常失败）。
  理由：水位只来自上报，首次请求前没有任何值；单条输入本身把窗口撑满时判据必然失手。
- 验证：`cargo test` 208（lib，含新增 `api_400_error_kinds_are_classified`）+ 4（bin）全绿；
  clippy 仍 14（与基线一致）；绑定 `maturin develop` + `pytest` 27 全绿。

## 2026-09-30（压缩事件类型化：`CompactEvent` 取代裸 `Value`，判别看 `kind`）

用户从「`compact_event` 能不能加进 `TurnEvent`」一路追问（「`on_event` 加 `Session` 参数呢」「新增一个 `CompactEvent` enum 呢」）。讨论结论：

- **压缩事件不进 `TurnEvent`**。它是**内部记账**——`context gc` 靠它保护原文、`/stat` 靠它计数、resume 靠它登记窗口块——而 `TurnEvent` 是**展示流**（可丢、可限流、`Session::compact` 那条路压根没有 `on_event`）。给 `on_event` 加 `&mut Session` 也走不通：调用点全在「已借了 self」的上下文里（`self.llm.stream(&self.messages, …, |c| on_event(…))`）、`model_call` 是 `&self`、工具那批 future 并发跑（`&mut Session` 独占），实测 E0500 / E0524 两处编不过。
- **但「用 `Value` 传」确实太松**：键名在四个地方裸摸（`entry.get("level")==Some(3)` 探窗口、`/stat` 分桶、`/clear` 归档**手搓同形状 JSON**、测试断言），形状一改就静默失效。于是定义 `context::CompactEvent`（`#[serde(tag = "kind", rename_all = "lowercase")]`，variant `Tool` / `Turn` / `Session` ↔ 现有 `kind` 值）+ 三个构造器（`tool` / `turn` / `session`，summary 的 200 字截断收在这里）+ `level()` / `raw_path()` 访问器。
- **去掉冗余 `level`**：类型由 variant 决定，落盘只留 `kind` 标签（`{kind, ts, path, hash, summary?}`）；旧会话里多出来的 `level` 被 serde 忽略（逐条 `from_value`，单条坏只丢自己）→ 新增回归用例 `legacy_and_current_event_keys_both_load` + 落盘形状断言（`clear_window` 用例里钉住 `meta` 行不含 `"level"`）。
- **事件里的键名去掉 `raw_` 前缀**（用户问「`raw_path`/`raw_hash` 是不是可以变更为 `path`/`hash`」，并追问当初为什么叫 `raw_*` → 翻 init commit 的 `src/pie/context.py`：`raw_` 的本义是「**压缩前**的原文」，注释原文就是「原始文本长度（压缩前），tokens() 比例估算用」）：`CompactEvent` 的字段直接用短名 `path` / `hash`，`#[serde(alias = "raw_path")]` / `alias = "raw_hash"` 保旧会话可读。⚠ `referenced_raw_paths` 是**裸读 `Value`**（不走 serde）—— 那里改成 `path` 优先、`raw_path` 回退，否则旧会话的引用查不到，`gc --delete` 会删掉还在被引用的原文。`Message` 那族的 `raw_*` **不动**（`raw_len` / `raw_tokens` 是「原文尺寸」，token 比例估算必需）。（`spill` 与 `raw` 是两套词：`extract_spill_path` 描述「溢出落盘」这个动作，`raw_*` 描述「那份件是原文」。）
- **顺带消掉回调参数**：`maybe_compact` / `compact` 改成返回 `(CompactStats, Vec<CompactEvent>)`，「`on_compact: Option<&mut dyn FnMut(Value)>` + `noop` 空实现 + `drop(on_compact)` 借用收尾」三处别扭一起消失；`aturn` 里改成攒本地 `Vec<CompactEvent>`、回合末登记 `windows` + 并入字段。
- **删过时标记**：`compact` / `CompactMode` 上的 `#[allow(dead_code)]` 与「⚠ `Tools`/`Turns` 暂时没人构造……等 TUI 落地时接线」注释（TUI `/compact` 与 Python 绑定都在用）、`Session::compact` 上同款 attr、重复的 doc 行。
- 验证：`cargo test` 207（lib）+ 4（bin）全绿；绑定 `maturin develop` + `pytest tests` 27 全绿（`compression_history()` 输出形状不变——仍是 dict 列表，只是少了 `level` 键、`raw_path`/`raw_hash` 改名 `path`/`hash`）。

## 2026-09-29（`--cwd` / `/cd`：数据目录跟着工作目录走，并在会话里留一条 cwd 说明）

- **`--cwd` 之后重解析数据目录**（用户点名要）：`Storage` 是在 `Config::load` 时定型的，而 `--cwd` 的 `set_current_dir` 在更晚的 `run()` 里 —— 原来切了工作目录、数据目录却不变。现在 `set_current_dir` 后紧跟 `config.storage = Storage::from_env()`：`PIE_DIR` 仍优先，其次新 cwd 下的 `.pie`（存在才算），最后 `~/.pie`。
- **TUI 新增 `/cd <路径>`**（手动切工作目录，与 `--cwd` 同一口径）：`set_current_dir` + 重解析 + 刷新 `App.storage` 与 `session.config.storage` + 重抓状态栏快照 + 作废 `@` 补全索引；`~` 会展开；数据目录真的换了就顺带写进说明里。
  切换后**往会话历史与消息流各插一条 system 说明**（`已切换工作目录：<绝对路径>`）——历史那条是给模型的 cwd 上下文（模型得知道目录变了），流里那条是给人看的（`· ` 开头的 Notice）。
- 验证：`cargo test` 206（lib，含 `tui::app::tests::cd_switches_working_dir_and_announces_it`）+ 4（bin）全绿；`cargo clippy --all-targets` 仍 14（与基线一致）。CLI 实测：`--cwd <含 .pie 的目录> sessions` 读的是那个 `.pie/sessions`，`--cwd <无 .pie 的目录> sessions` 回到 `~/.pie`。

## 2026-09-29（落盘收敛成 `config::Storage::store`；文件名不换 uuid）

用户问了两件事：`session::store_blob` / `context::write_raw` 的文件名是 hash、`session::save` 是 timestamp，**能不能统一成 uuid**？四个目录函数（`sessions_dir` / `context_dir` / `files_dir` / `windows_dir`）**能不能都放进 `config.rs`**？后来又问：**能不能合成一个 `store(StoreType)` 入口**？

- **文件名不换 uuid**。三处看似「三种 id 生成法」，实际是**两种语义**：会话文件是「事件 id」（`chat-<unix 秒>-<微秒>`，唯一 + 天然可排序），而 `files/` 图片副本与 `context/` 原文是**内容寻址**（`img-<sha256[:16]>` / `<prefix>-<hash>.txt`）。后者不是「拿个哈希当文件名」，而是功能：同内容只存一份（图片重复粘贴幂等，`blob_is_content_addressed_and_0600` 钉住）、跨会话共享同一份副本、`context gc` 的引用计数才有意义。换 uuid 会把这些换成「同内容存 N 份」 + 引 `uuid` 依赖，而时间戳已到微秒、单机根本撞不上。**收尾：不动**（要统一就统一「命名形状」，不是 id 生成算法）。
- **目录 + 落盘合进 `config::Storage`**（就是先叫 `Paths` 的那个类型，按用户要求扩充）：一个 root + `sessions()` / `context()` / `files()` / `windows()` + **`store(StoreType) -> Stored`**。三种形态在 enum 里、策略**不合并**：`Blob`（图片副本，0o600 + 原子写）/ `Raw`（压缩原文）内容寻址 + 幂等（已存在则不动），`Window`（`/clear` 窗口块）名字带 unix 秒、要留住每一次归档；内核统一成 `write_atomic`（先写同目录临时件再 rename）。它挂在 `Config.storage`（`#[serde(skip)]`）与 `ToolCtx.storage`（bash 全文落盘那条链）上。
- **参数是 `&Storage`，不是 `&Config`、也不是函数内部取默认值**：`ToolCtx` 只装 storage（没有 Config）；落盘也只需要「写哪儿」。内部取 `Storage::default()` 会让测试隔离退回进程级 `PIE_DIR` + `env_lock`（不能并行）——上一轮专门消除了这个。
- **三个薄壳已删**：`context::write_raw` / `context::write_window_block` / `session::store_blob` 不再存在，调用点直接 `storage.store(StoreType::{Raw,Window,Blob})`；`content_hash` / `image_hash_id` 搬进 `config`（`context.rs` 不再需要 sha2）。四个 `config::*_dir()` 自由函数更早就删了（它们每次都去读环境变量，而 `context.rs` 里还手拼过一个 `pie_dir().join("sessions")`——布局散落的证据）。
- **`pie_dir()` 搜索顺序**：`PIE_DIR` → 当前目录下的 `.pie`（**存在**才算，不凭空造）→ `~/.pie`；抽成纯函数 `pick_root(env, cwd, home)` 直接测顺序，不必改进程 cwd。
- **顺带删 `Message.raw_hash`**：全仓库没有任何读者（只在 `llm.rs` 声明 + 三处赋值），是纯元数据噪音。旧会话 JSONL 里的 `raw_hash` 被 `#[serde(default)]` 静默忽略，反序列化不受影响。⚠ manifest 里的 `raw_hash` **保留**：`pie context info` 会原样打印整行给用户看，那是审计信息。
- 验证：`cargo test` 205（lib，含新增的 `pie_dir_prefers_env_then_local_then_home`）+ 4（bin）全绿；`cargo clippy --all-targets` 的 warning 数与 `HEAD` 基线一致（14 → 14）。
- 还没做：存量测试从 `PIE_DIR` + `env_lock` 迁到 `Storage::at(临时目录)`（只迁了 `context::tests::gc_keeps_referenced_files_only` 作示范），迁完才能解锁测试并行。

## 2026-09-29（把「pie 是 pi 的 Rust 实现」写进描述）

- **三处描述统一交代 pie ↔ pi 的关系**（用户：「我想强调 pie 和 pi 的关系，pie 是一个类似 pi 的极简 agent，用 Rust 实现」，
  并给了出处 `https://github.com/earendil-works/pi`）：
  - 先**去查了 pi 的真实情况**（`api.github.com` + 它的 README）：*Pi Agent Harness*，TypeScript，拆成
    `pi-ai`（统一多 provider LLM API）/ `pi-agent-core`（工具调用 + 状态）/ `pi-coding-agent`（交互式 CLI）/ `pi-tui`（差分渲染 TUI）
    等包；**明确声明不内置权限系统**（"runs with the permissions of the user and process that launched it"，要隔离自己上容器）。
    这条正好对得上 pie 的 YOLO 取舍，所以描述里可以点明「同样不内置权限系统」而不是泛泛说"类似"。
  - `README.md` 首段重写：`pi` 的 **Rust 重实现** + 四条定位（OpenAI 兼容的统一 LLM 接口 / agent 循环 / 差分渲染 TUI / coding agent CLI）
    + 「同样极简、同样不内置权限系统」+ **名字是 π 的谐音（π → pie）**。⚠ 没写"多 provider"（pie 只走 OpenAI 兼容端点）、
    没写"可扩展"（pie 没有 pi 那套扩展/插件），只写了两边真正一致的东西。
  - `Cargo.toml` 的 `description`：顺手修了两个**事实错误**——它写的是「**pie** 的 Rust 重构」（自指，应为 pi），工具名写的是
    `write`/`shell`（本仓实际是 `writ`/`bash`）。
  - `AGENTS.md` 首段 + `MEMORY.md` 的「项目定位与仓库」各加一句来历（未来的 agent 看到命名不用猜）。

## 2026-09-29（`file_stem` → `config::name_of`：落盘命名的三个函数归位）

- **`session::file_stem` 改名为 `config::name_of` 并搬进 `config.rs`**（用户：「那把 file_stem 改名为 name_of 移入 config.rs 吧」）：
  它本来就是「从落盘路径取回**文件名主干 = id**」，跟 `config::hash_of`（路径 → hash 段）是一对——搬过去后
  `config` 里凑齐**三个一队**（`Hash` 段那一节的文档写明了分工）：
  * `hash_id(data)`：内容 → hash（`Storage::store` 起名用）；
  * `name_of(path)`：路径 → 文件名主干（= id，`img-<hash>` / `chat-<秒>-<微秒>`）——**别拿它当 `hash_of` 用**（主干带前缀）；
  * `hash_of(path)`：路径 → hash 段（metadata 只要 hash 时用）。
- 消费点：`session.rs` 取图片副本 id（与 `__meta__.files` 的键同形）、`cli.rs` 取会话 id（`list_sessions` / `file_id_index`）。
  顺带把这条"别用 `hash_of` 顶替"的坑写进两侧的注释（上一轮用户问的正是这个）。
- 验证：`cargo test` 206 + 4 全绿（改名没有行为变化）、clippy 14 不变；`pie sessions -l 3` 实跑（走的是 `name_of`）✓。

## 2026-09-29（新建 `cli.rs`：把 CLI 用到的会话/文件查询搬出 `session.rs`）

- **新模块 `src/cli.rs`**（用户：「新建 cli.rs，把 session.rs 里面会被 cli 用到的函数都放进去」）：装了 6 项
  `SessionInfo` / `list_sessions` / `GC_PROTECT_HOURS` / `iter_session_files` / `file_id_index` / `collect_file_garbage`
  （共 185 行）+ 它们的那条用例（`garbage_needs_no_reference_and_past_protect_window` 顺手改成 `Storage::at(临时目录)` 注入，
  不再动进程级 `PIE_DIR`）。留 `session.rs` 的是会话本身（加载 / 落盘 / 回合循环 / 图片上传）与 `Session` 的方法
  （`Session::new/load/resume/aturn` 这些**搬不动**——它们是类型的 API）；`file_stem` 变成 `pub(crate)` 给两处共用。
- **命名说明**（写进模块头与 AGENTS）：`cli` 是**按用途**取的（CLI 子命令的数据源），不是"只在 CLI 编译进来"——
  它一直在 lib 里，TUI（同一二进制）与 Python 绑定（`pie.list_sessions`）也用它。
- 调用点：`main.rs` 5 处 `session::…` → `cli::…`；绑定 1 处 `pie::session::list_sessions` → `pie::cli::list_sessions`。
- **顺手修了绑定侧两处早就编不过的调用**（HEAD 里就坏：`pie::session::list_sessions(limit)` 少个 `storage` 参数、
  `guard.compression_history()` 这个方法上午已被删）→ 现在传 `Storage::default()`（与 CLI 同口径）并用 `compaction_events`；
  `bindings/pie-py/.venv` 不在，重建了（`uv venv --python 3.12` + `maturin develop`）→ **27 个 pytest 全过** ✓。
- 验证：`cargo test` 206 + 4 全绿、clippy 14（搬完先多出 1 条 `empty line after doc comment`——内联 `dispatch_tool` 时留下的孤儿 doc，已清）；
  真二进制跑 `pie sessions -l 3` / `files list` / `files gc`（三条都打到了搬走的函数）✓；绑定 pytest 27 ✓。

## 2026-09-29（压缩流水并入 `__meta__`：manifest 文件消失）

- **压缩事件不再单独写 `~/.pie/context/<会话名>.manifest.jsonl`，改住会话文件首行 `__meta__.compaction_events`**
  （用户：「既然每次 compact 都会修改 session 文件，为啥不直接把 manifest 放入 `__meta__`？」）：
  - 先纠了前提：**compaction 本来不改会话文件**（它只 append manifest + 写 `context/` 原文；会话文件只在 `save()` 时整份重写）。
    但用户的方案在"磁盘自洽"上是对的：把流水放进 `__meta__` 后，**流水与消息里的 `raw_path` 指针同一趟车落盘**，
    不存在"账记了、指针没记"的半吊子状态；崩溃场景也只是"两边都没落盘 → 原文成孤儿 → 被回收是正确行为"。
  - 落地：`Session.manifest: Option<PathBuf>` → `Session.compaction_events: Vec<Value>`（`ephemeral` 不再需要"关记账"的开关——
    不 `save` 自然不落盘）；`save()` 写 `meta["compaction_events"]`（空则不写），`load()` 读回来；
    `aturn` / `compact()` 用**本地 Vec 收集**（`self` 那时被借出去跑回合）再 `append` 进字段，`clear_window` 直接 push；
    `compression_history()`（读文件）删掉，`/stat` 直接用字段。
  - 删掉：`context::write_manifest`、`session::record_compact`、`session::manifest_path_of`、`Session.manifest` 字段。
  - `referenced_raw_paths()` 改成**只扫 `sessions/`**（首行流水 + 消息指针都在同一个文件里）→ `context info` 也改成遍历会话首行；
    `collect_context_garbage` 不动（它用的是同一个引用集）。
  - ⚠ **不做兼容**（用户明确）：老会话的 `context/*.manifest.jsonl` 不再被读 → 那些老原文失去保护（下次 `gc --delete` 会回收）。
  - ⚠ **一个我引入的回退，已发现并把范围做成可见**：老设计里 manifest **固定落在 `context/`**，所以哪怕会话文件在 `sessions/` 之外
    （`pie -s /tmp/x.jsonl`）也顺带保护了它引用的原文；新设计里"记录跟着会话文件走"，**外部路径的会话不在 gc/verify 的统计里** ✗。
    现在 `context info` / `gc` 的输出与 `--help` 都写明"只统计 `<sessions>` 里的会话"（`gc` 的那种情况会真的被回收 → 指针落空，
    优雅降级但原文没了）。要彻底修的话得在 `save()` 时给外部会话另落一份引用索引（待定，用户未拍）。
  - 验证：`cargo test` **206 + 4 全绿**、clippy 14；**端到端两轮真实回合**（临时 `PIE_DIR` + 临时 config 把 `[tools.bash] _max_bytes`
    压到 20000 逼出落盘）：① 会话在 `sessions/` 里 → `__meta__` 里有 `compaction_events`、`context info` 打出它、
    `gc` 报 0 个未引用、`verify` OK ✓；② 会话在 `/tmp/xxx/s.jsonl`（默认目录之外）→ 复现了上面那条回退 ✓。

## 2026-09-29（`pie_dir` 内联 `pick_root`；「不为测试拆代码」写进规矩）

- **`config::pick_root` 内联进 `pie_dir`**（用户：「pick_root 内联进入 pie_dir。不要为了方便测试把功能拆那么碎。代码也要给我读的。」）：
  搜索顺序（`PIE_DIR` 非空 → `<cwd>/.pie` 存在才算 → `~/.pie`）本来就是 12 行三步，之前拆成「纯函数 + 问环境」两半，
  唯一理由是能注入 `env`/`cwd`/`home` 直接测顺序。现在合成一个 `pie_dir()`，文档里写明**别再为了好测拆开**。
  * 用例从 4 档缩到能测的 2 档（`PIE_DIR` 非空 / 空串回落到 `$HOME/.pie`，`HOME` 用环境变量注入），
    `<cwd>/.pie` 那档要改进程 cwd（会污染并行跑的用例）→ **放弃覆盖**，用例里明写了原因 + 一个 `cwd 有 .pie 就跳过` 的守卫。
  * 顺带把记忆改了：**判据只有「有没有第二个消费者」，不含「值不值得独立测试」**——之前那条把测试算进判据被用户否掉了
    （全局 `~/.pie/memory.md` 与项目 `MEMORY.md` 都改成「要测就注入环境变量那类能测的，测不到的几行让读者看代码」）。
- 验证：`cargo test` 206 + 4 全绿、clippy 14。

## 2026-09-29（落盘命名与 store 接口收口）

一次提了四件事，逐条落地并核过代码：

- **`Storage::store` 只返回 `PathBuf`**（原来返回 `Stored { id, path }`）：三个变体里只有 `Blob` 的调用方用得到 id，
  而「id」本来就等于文件名主干（`session.rs` 扫 `files/` 时也是用 `file_stem` 反推的）→ `Stored` 一并删掉。
  要 hash 段的元数据改走新的 **`config::hash_of(path)`**（命名形状的逆运算；`context.rs` 的私有同名函数搬进 `config` 共用，
  消费方：manifest 事件、窗口块元数据）；后来用户又把 `hash_id` 也移出 `store`，两个现在贴在一起当一对（`hash_id`：内容 → id，`hash_of`：路径 → id）。。
- **`content_hash` + `image_hash_id` 合并成 `store` 里的嵌套 `fn hash_id(data: &[u8]) -> String`**（sha256 前 16 位）：
  本来就是同一件事（一个收 `&str`、一个收 `&[u8]`，后者只多拼个 `img-` 前缀）。顺带修掉一处重复计算：
  `session.rs` 写窗口块的 manifest 时又算了一遍 `content_hash(&raw)`，现在从落盘路径反推。
- **`Window` 前缀对齐**：`window-<unix 秒>-<hash>.jsonl` → **`window-<hash>`**（与 `Raw` 的 `<前缀>-<hash>`、`Blob` 的
  `img-<hash>` 同一套形状）。⚠ 这不只是改名：`Window` 从「每次新建」变成**内容寻址**（同内容 ⇒ 同名 ⇒ 已存在则不动），
  「什么时候清的」由 manifest 的 `ts` 记着；`StoreType` 上面那段「两种策略别合并」的注释也一并改了。
- **扩展名**：`Raw` / `Window` 的 `.txt` / `.jsonl` 去掉（纯装饰，`.txt` 对"美化过的 JSON 原文"还是误导）——
  文件名主干因此严格等于 id。**`Blob` 的 `.png`/`.jpg` 保留**（我的建议，理由：那是用户数据，可能被双击 / 拖出去打开，
  扩展名是「格式」的唯一载体，`image_ext(mime)` 就是为它存在的）；要一并去掉是一行的事。
- **连带改到的地方**（好几处是测试当场抓出来的）：
  * `collect_context_garbage` 原来按 `extension == "txt"` 筛 → 去掉扩展名后它会**一个都收不到**（`gc_keeps_referenced_files_only`
    当场红了）；现在按**命名形状**筛（嵌套 `fn is_stored`：`<前缀>-<16 位十六进制>`）。
  * 8 个调用点（`context.rs` × 3 + 测试助手、`session.rs` × 2、`tools.rs`、`clipboard.rs`）改收 `PathBuf`；
    `blob()` / `raw()` 两个测试助手跟着改签名；窗口用例加强成「manifest 的 `raw_hash` == 文件名里那段」。
- 验证：`cargo test` **206 + 4 全绿**、clippy 14；另外用真二进制 + 临时 `PIE_DIR` 手造 `context/bash-<hash>` + `turn-<hash>` +
  `s.manifest.jsonl` 跑了 `context info` / `gc` / `gc --delete`：只列出**未被引用**的那个、manifest 自己不误删 ✓。
  （小坑：`PIE_DIR` 连**配置**一起重定向 → 临时目录里没配置，真跑回合得加 `-c ~/.pie/config.toml`，否则 401。）
- 留个观察：`files/` 的 gc 判据仍是「不以 `.` 开头 + 未被引用」，没有像 `context/` 那样查命名形状——要不要对齐待定。

## 2026-09-29（TUI 更新不及时：一轮吃整队事件）

- **修「工具已经在跑，状态栏还显示思考中、消息流里那条工具行也还没出现」**（用户报的现象：思考显示很久、明明已开始调工具、Pane 也没更新）：
  - **根因不在渲染，在事件消化速度**：`App::run` 的主循环是「一轮 = 一帧」，而 `select!` 里 `rx.recv()` **一轮只取一个回合事件**。
    模型一次长思考能吐几百上千个增量，工具调用排在这些增量**后面** → 队列越积越长，界面落后现实几秒到几十秒。
    实测（19,200 行、接近用户会话规模）：**debug 一帧 ≈ 13ms**（layout 跳过 2.6ms + 全量克隆行 10.5ms，
    用户跑的就是 dev 构建）→ 每秒只吃几十个事件；release 一帧 ≈ 5ms（克隆行占 5.0ms / 其余 0.2ms）。
  - **修法**：新增 `App::drain_turn_events`（`try_recv` 把积压的整队一次消化），主循环收到一个事件后立刻调它。
    滞后上界因此从「队列长度 ÷ 帧率」变成**一帧**；事件的状态更新本身很便宜（`String::push_str` / 压一个 cell），
    贵的是渲染，而一队只画一帧还顺带省掉了中间的 markdown 重解析。
  - 用例 `app::queued_turn_events_all_land_in_one_pass`：四个事件（reasoning / 两个正文增量 / 工具调用）一轮吃完，
    状态落在**最后一个**事件上（状态栏 = 工具、消息流里已有那条工具行、正文增量攒在同一条 cell 里）。
  - **仍未做**（这次量出来是每帧的大头）：`render` 里那句「把全部行克隆成 `Vec<Line>` 喂 `Paragraph`」在 19k 行时
    是 10.5ms(debug) / 5.0ms(release)——治法 B（`Pane::window(offset, height)` 只借出可见那几十行）能把它降到 ~O(视口)，
    用户此前说过 `Pane::window` 先不做，所以留着（这次有了数字，随时可以捡起来）。

## 2026-09-29（README 补压缩一节）

- **README 加了「上下文压缩」一节**（用户：「可以把我们的特色功能【上下文压缩】这块也写进 README.md 里面去」；
  README 本身刚被用户手动精简过——删了「写一个工具」、构建依赖说明、绑定的构建步骤等，本节按精简后的风格写）：
  三级（工具级 / 轮次级 / 会话级）各自「压什么 → 压成什么」一张表 + 自动/手动触发口径（可用输入预算 = `context_window - reserved_tokens`，
  `soft_ratio 0.8` → `target_ratio 0.55` 迟滞）+ 只升不降 / 内容寻址 / 两个目录的分工 + 一段 `[compaction]` 的 TOML 示例。
  事实逐条对着 `context.rs` 的模块文档与 `config.rs` 的默认值核过（`keep_last_steps=7`、`ToolCompaction{head:30,tail:50}`、
  `CompactionConfig{soft_ratio:0.8,target_ratio:0.55}`、`compaction=false` 整段关、某级 `false` 只关那一级、
  `/compact [tools|turns|auto]` 且**不含会话级**——会话级整窗归档是 `/clear` 的事）。
  ⚠ `auto` 这条只有 `palette::COMMANDS` 的**描述**里有、候选表里没有对应条目（handler 落到 `_ => Auto`，所以能用）——顺手记下这个不一致。
- **TOML 示例补全三级**（用户：「把 compaction 的 toml 写详细些，把 turn/session 级也加上」）：示例里现在顶层 `keep_last_steps`、
  `[compaction]`（`turn` / `soft_ratio` / `target_ratio`）、`[compaction.tool]`（head/tail）、`[compaction.session]`（head/tail）都在，
  每条带注释说明含义与默认值；表格里会话级那行也补了「摘要里留头 3 / 尾 5 轮」。
  顺手**用真二进制验证**了这段 TOML：把它原样抠出来 `pie -c <tmp> context info` → exit 0（配置被接受）；
  注释里承诺的几种写法也逐个试过——`compaction = false`、`compaction = true`、`[compaction] tool = false`、
  `session = false` + `turn = false` 都能解析。

## 2026-09-29（词级折行加回）

- **`WrapMode::WordOrGlyph` 加回，生产档位回到词级**（用户：「现在，扩展 `wrap_segments` 函数，让它支持 `WrapMode::WordOrGlyph` 吧（类似
  ratatui-textarea 里面的那样）」）：
  - 算法**对齐 `ratatui-textarea 0.9.2` 的 `wrap_word_chunks`**：按 UAX#29 词边界（`split_word_bound_indices`）切块 → 贪心装块
    （块自己一个字符不切）→ 只有「单个块就比整行宽」（超长英文词 / 长 URL）才退回按字硬断。这正是收口前那版的算法，所以 `WrapMode`
    两档的用例期望值也是原来那批（`中文 ab 中文` 那两条、`abcdefghij` 那条都在）。
  - `unicode-segmentation` 依赖随之加回（只服务这一档；注释里写明了）。
  - **生产档位从 `Glyph` 换回 `WordOrGlyph`**（调用点那个字面量）：实测同一段内容，URL 不再从 token 中间被切开
    （`https://` / `api.deepseek.com/chat/completions`，之前是 `https://api.de` / `epseek.com/...`）。想让生产走逐字断就改那一处字面量。
  - 一处**已知差异**（写进 `WrapMode` 的 doc）：控件的逐字断走**字素簇**（`grapheme_indices`），pie 这边走**字符**（`chars()`）→
    emoji 组合序列 / 组合记号在控件那边不会被劈开，在这儿可能被劈。要完全对齐得给 `grapheme_indices` 也留一条路（暂时不值当）。
  - 副作用（恢复旧状态）：**消息流（词级）与输入框（`Glyph`）又折在不同位置了**——上一节「两边规则终于一致」那条收益随之取消；
    AGENTS/MEMORY 已改回「不跟消息流对齐」的措辞。
  - 用例：`wrap_segments_pins_both_modes`（两档各自的具体期望 + 两档共同的不变量：不超宽 / 不丢字符 / 无空段 / 空行占一行 / 宽 0 当 1）。
    测试 203 + 4 全绿，clippy 14。

## 2026-09-29（折行收口到逐字）

- **消息流折行收口成只剩「逐字硬断」**（用户：「`wrap_segments` 收口成只支持 `WrapMode::Glyph` 吧。`WrapMode` 只保留 `Glyph`，
  `wrap_line_into` 里面调用 `wrap_segments` 直接用 `WrapMode::Glyph`，移除 `WRAP_MODE` 常量」）：
  - ⚠ 动手前 `WRAP_MODE` 已经是 `WrapMode::Glyph` —— **不是本轮改的**（早先它写的是 `WordOrGlyph`，是用户在工作区里手改的），
    这次等于把那个手改**固化**下来。
  - 落地时比字面请求更进一步：既然只剩一个档位，`WrapMode` 枚举 + `WRAP_MODE` 常量都是**单值仪式**，而「逐字硬断」的逻辑
    **恰好就是原来那个 `hard_split`** → 于是三者一起消失，`wrap_segments(text, width)` 就是这个循环本身
    （`wrap_line_into` 直接 `wrap_segments(&text, width)`）。`unicode-segmentation` 也不再被本仓使用 → 从 `Cargo.toml` 移除
    （它仍在树里，是 `ratatui-textarea` 等的传递依赖）。
  - **行为变化**（这是取舍，不是 bug）：CJK **完全不变**（汉字本来就各自成块，长句照样填满整行 —— 2026-09-28 修「中文长句第一行很短」
    的那个收益保住了）；**英文词 / URL / 路径会从中间切开**（例：宽 9 下 `alpha beta` → `alpha bet` / `a`）。
    另一个副作用是**消息流与输入框的规则终于一致了**（输入框一直固定 `WrapMode::Glyph`），2026-09-28 那条「两边折在不同地方」的
    已知代价消失（几何仍不共用：输入框是控件自己的折行）。
  - **跟进**（用户：「想留 `WrapMode` 当『以后再加档位』的钩子」）：把 `WrapMode` 类型留回来了——`enum WrapMode { Glyph }` +
    `wrap_segments(text, width, mode)`，调用点显式传 `WrapMode::Glyph`（**仍不留 `WRAP_MODE` 常量**，那是用户上一轮明确要删的）。
    `wrap_segments` 里那个 `match mode { Glyph => {} }` 不做事，作用是**分叉点**：加档位时编译器在这里报 non-exhaustive，逼着就地处理；
    枚举的 doc 里记下了「曾经实现过的词级档去哪儿找」与「不收的档位及原因」，需要时照它恢复（连 `unicode-segmentation` 一起）。
  - 用例：`wrap_segments_is_word_level_and_cjk_friendly` 改写成 `wrap_segments_breaks_by_glyph_and_is_cjk_friendly`
    （逐档对拍的断言删掉，保留「不超宽 / 不丢字符 / 无空段 / 空行占一行 / 宽 0 当 1」这些不变量，另钉几条逐字断的具体期望）。
    测试仍 203 + 4 全绿，clippy 14。

## 2026-09-29（折行收口）

- **`wrap_segments_with` 并入 `wrap_segments`**（用户：「`wrap_segments_with` 和 `hard_split` 是否可以直接合入 `wrap_segments`？」）：
  - `wrap_segments_with(text, width, mode)` 原本只是「让用例能逐档钉规则」的一层包装（生产入口是 `wrap_segments` 那个 1 行转发）。
    现在合成一个 `fn wrap_segments(text, width, mode)`，**唯一生产调用点**（`wrap_line_into`）显式传 `WRAP_MODE` ——
    档位开关仍然只有那一处，但少一层间接。
  - 顺带**整族降为模块私有**（`wrap_segments` / `wrap_line_into` / `WrapMode` / `WRAP_MODE`）：自 `fit_tables` 删掉后，
    `markdown.rs` 不再借用它们（那只借了 `wrap_line_into`），全仓代码级的引用只剩 `pane.rs` 自己 ✓
    （`input.rs` 里的 `WrapMode` 是 `ratatui_textarea::WrapMode`，另一个类型；本仓 `WRAP_MODE` 只剩注释提及）。
    要换档位仍然是改 `pane.rs` 里的那一行常量。
  - **`hard_split` 变成 `wrap_segments` 里的嵌套函数**（用户：「把 `hard_split` 函数放到 `wrap_segments` 做嵌套函数呢？」）：
    它的两个调用点（`Glyph` 档整行硬断、词级档里「单个块比整行还宽」的回退）**都在 `wrap_segments` 体内**，参数齐全、
    不捕获任何环境（所以是 `fn` 而不是闭包），`mod tests` 也不直接调它 → 嵌套是「作用域自证 + 读的时候不用跳」，
    零成本（嵌套 `fn` 与顶层 `fn` 编出来的东西一样，只是可见范围小）。**没有**内联进主体：内联要复制两份，
    两处逻辑一样但语义不同（整行 vs 退回单块）。
    另一条被否掉的方案：把两档统一成「先切块再装块」（`Glyph` 档 = 每字符一块），那样只剩一个调用点，但那条路径
    要为整行多分配一份逐字符 chunks（现在零额外分配），收益只是少一个 12 行的函数 → 不值。
- **`rebuild_line` 并入 `wrap_line_into`**（用户：「`rebuild_line` 并入 `wrap_line_into` 吧」）：它只有一个调用点（`wrap_line_into`
  末尾那个 `.map`），合并后 `chars[start..start + len].chunk_by(|a, b| a.1 == b.1)` 一组一段、每组拼一个 `Span` ——
  语义与老实现逐字逐段合并完全一致（相邻同样式合一个 span），但少了一个函数、读的时候在一个函数里看全「展开 → 折 → 重装」三步。
  - 顺手**补了一条以前没人钉的用例** `wrapping_keeps_per_char_styles_and_the_line_style`：折行切开 span 时每个字的样式要跟着走
    （`aa`/`ab`/`bb` 逐行断言 span 数量与样式）、行级样式照搬、空行也占一行 —— 这正是 `rebuild_line` 存在的理由，以前只靠"重构时别改错"。
  - 测试 202 → 203，clippy 仍 14。
  - 验证：`cargo test` 202 + 4 全绿（逐档钉规则的那个用例一字未改，改的只是调用名）、clippy 14 不变。



- **`tui-markdown` 0.3.9 → 0.3.10**（用户：「看一下 tui-markdown 是否可以升级到 0.3.10，我看它说修复了一些 markdown table 的 bug」）：
  - 0.3.10 的 CHANGELOG 有 **`wrap tables to the configured width` (#200)**：新增 `Options::table_width(u16)` + `from_str_with_options`；
    **默认 `None` = 表格保持自然宽度**（即 0.3.9 的行为），所以是**纯增量** API。
  - 升级动作：`Cargo.toml` 的版本约束改 `0.3.10` + `cargo update -p tui-markdown`。实测：**204 + 4 测试全绿、clippy 不变**，
    同一张表格在 TUI 里的渲染**逐行一致**（拿升级前后两张截图 diff 过）→ 对 pie 现有代码是行为中立的一跳。
    顺带**少了 3 个依赖**（0.3.10 把测试 helper 改成 dev-dependency：`toml_parser` / `winnow` / `yansi` 从依赖树里掉出去）。
  - **顺手删掉了 pie 自写的表格重排**（用户：「看起来我们的 `fit_tables` 相关可以删除了」）：
    * `markdown.rs` 从 **584 行 → 247 行**：删掉 `fit_tables` / `shrink_table` / `border_kind` / `rule` / `render_row` /
      `cell_width` / `padding` / `shrink_widths` / `split_cells` / `infer_alignments` / `edge_spaces` / `trim_spans` /
      `line_text` 与那批边框常量、`Align`，以及只测这些私有助手的两个用例（`shrinks_the_widest_column_first` /
      `trims_padding_but_keeps_inner_spaces`）。测试 204 → 202，其余**全绿**（含「宽表被收进宽度」「窄表原样」
      「单元格样式保留」「畸形表不崩」四条——它们现在钉的是上游行为，正好当回归网）。
    * `render()` 改成 `from_str_with_options(src, &Options::default().table_width(width.max(1) as u16))`；
      `markdown.rs` 不再借用 `pane::wrap_line_into`（那份折行只剩消息流自己在用）。
    * **收益不止删代码**：上游的预算是「含边框 + 内边距 + **外层引用/列表前缀**」，而老实现靠行首 `┌` 检测表格块、
      预算里也不含 `> ` 前缀 → **引用块里的表格以前根本认不出来**。实测（tmux 46×26）：正文表与 `> ` 引用表都精确收在
      46 列内（引用表 45 = 含 `> ` 前缀）。
    * 差异（接受）：列宽取整与断行位置换成上游口径（同一张表 26/25 vs pie 的 25/26），两者都不超宽。



- **修两个「只活在实时视图里的东西没进会话」的 bug**（用户：退出再 `pie -r` 回来，「• Thought for …」那行消失；`[请求失败]` 的行不再标红/带 `✗`）：
  - 定位（对着那份真实会话核过：**351 个 tool 调用一个不少**，回放都会渲染——所以不是丢消息）：
    | 实时视图 | 会话里有什么 | 回放原来的结果 |
    |---|---|---|
    | `• Thought for 3.4s`（**TUI 自己计时**） | 只有 `reasoning_content`（"思考过"，**没有时长**） | 整行消失 |
    | `✗ [请求失败] …`（`Cell::Error`，红色） | 一条内容为 `[请求失败] …` 的 assistant 消息 | 当普通正文渲染（不红、没 `✗`） |
  - **`Message.thought_ms`（新字段，只进会话文件）** + `session::ThoughtClock`：口径与 TUI 的 `settle_thought` **一致**
    ——**首个 reasoning 增量**起算、**首个正文增量**停下；计时器作为参数传进 `model_call`，`aturn` 在 push 那条
    assistant 消息时 `take_ms()` 写进去。`to_api()` 不带它（有单测钉住，否则就把本地元数据喂给模型了）。
    ⚠ 第一版把计时包在**重试**那条路上（正常成功的回合量不到，真实跑一条才发现 `thought_ms=None`）→ 改成传 `&mut ThoughtClock`，
    两条路都过它。
  - **`Cell::from_messages` 补两条回放规则**：带 `thought_ms` 的 assistant 消息先补一行 `Cell::Thought(...)`（排在正文之前）；
    正文以 `[请求失败]`（`session::ERROR_TURN_PREFIX`，为此外提成 `pub(crate)`）开头的走 `Cell::Error`（红 `✗`）。
  - 实测：真跑一条带思考的回合 → 会话里 `thought_ms: 294` ✓；对那份真实会话的副本 `pie -s` 回放 → 失败行现在是
    `✗ [请求失败] …`（抓 `capture-pane -e` 验证颜色 = RGB `243,139,168` = mocha `red`）✓；新建一条 `thought_ms=294` 的会话回放 →
    `• Thought for 0.3s` 回来了 ✓。
  - 用例：`pane::history_replay_restores_thought_line_and_error_turn`（Thought 行在正文之前 + 失败回合是 `Cell::Error`）、
    `llm::thought_ms_stays_out_of_the_api_payload_and_survives_jsonl`（不进请求体 + 能落盘读回）。
  - ⚠ **旧会话**里的思考行回不来（那时候没写 `thought_ms`）——从今往后的回合才有。另外顺手确认：这套「实时视图 vs 回放」的
    差异只有三处，另两处**是有意如此**——`!cmd` 手动命令不进会话上下文（`palette` 的帮助里就这么写的）、`Notice`/`Retry`
    是纯瞬态（权限告警、重试进度）。



- **`history.rs` → `pane.rs`，并把排版下放到 `Cell`（用户：「history.rs 改名为 pane.rs。其它的按你的来」）**：
  - **改名**：`src/tui/history.rs` → `src/tui/pane.rs`（`pane::` 前缀；`src/tui/mod.rs` / `app.rs` / `input.rs` / `markdown.rs` / `status.rs` /
    `tools.rs` 的 `use` 与注释一并更新）。本文件里的历史条目**不动**（当时就叫 `history.rs`）。
  - **`Row` 改成自描述**：`src_line: usize`（跨 cell 唯一的逻辑行号）→ `continues: bool`（「我是上一条显示行的软换行续行」）。
    `src_line` 全程只被 `slice_text` 拿去比「相等」，而它需要跨 cell 唯一**只是为了表达续行**；换成每行自带的标记后，
    「编号必须全局唯一」这条隐式契约消失——每条 cell 的首行与 cell 之间的空行都是 `continues = false`，跨 cell 复制不再有粘连风险。
  - **排版下放到 `Cell`**：新增 `Cell::render(index, palette, &mut Pane)`——每个变体只回答「我要显示哪些**逻辑行**、行首装饰几格、首行的 mark 是什么」；
    `Pane::push_line` 是**唯一的折行出口**（按 `width - indent` 折 → 给续行补等宽空白 → 写 `indent` / `continues`），`end_cell()` 负责 cell 之间的空行。
    `pub fn layout(cells, palette, width, lean) -> Vec<Row>` 退化成十几行 driver（`cells.iter_mut()` + `render` + `end_cell`）。
    - 顺带删掉 `Cell::User` 的**重复预折**（以前它得先自己按 `width - PREFIX_CELLS` 折一次，因为统一折行那一步传的是整宽）。
    - `Pane` 是累加器（整个消息流一次分配），不是「每 cell 一个 `Vec<Row>`」。
    - 折行仍**只有一份**（所有变体都走 `push_line` → `pane::wrap_segments`，`WRAP_MODE` 仍是一处开关）；
      这条不变量是刻意守的：漏一条逻辑行、或折错宽度，`Paragraph` 就会二次折行、`Row` ↔ 源文本的映射就错了。
  - **去掉 `Layout` 外壳**：`Layout { rows }` + `Layout::slice_text` → `pub fn slice_rows(&[Row], r1, c1, r2, c2) -> String`；
    `App.layout: history::Layout` → `App.rows: Vec<Row>`（顺带解掉与 `ratatui::layout::Layout` 的撞名——以前只能写全路径）。
    `slice_rows` 保持纯函数，单测直接喂 `&[Row]`（不必构造 `App`）。
  - 实测：`cargo test` 198 例全绿（lib 194 + bin 4），含新增 `pane::tests::a_single_cell_renders_on_its_own`
    ——单条 cell 现在可以直接钉（`Cell::render(index, palette, &mut Pane)`），不必经过整个 `layout`。
  - **markdown 缓存从 `Cell` 搬到跨帧的 `Pane`**（用户：「MarkdownCache 是不是应该放在 Stream 里面？」）：
    - **不能放每帧新建的 `Stream`**——那玩意儿 `Pane::layout` 里现造现丢，命中率会是 0；缓存的意义就在**跨帧**（未变的助手格每帧都得复用结果）。
    - 所以新类型 `pub struct Pane { rows: Vec<Row>, md: HashMap<usize, MarkdownCache> }` 当**跨帧状态**（`App.rows` → `App.pane`），
      `Pane::layout(&mut self, cells: &[Cell], palette, width, lean)` 是唯一入口。
  - **`Stream` 并入 `Pane`**（用户：「你都有 Pane 了，那是不是 Stream 可以并入 Pane?」）：可以——`Stream` 原本只是为了把「本帧旋钮 + 借来的 `md`/`rows`」
    打包给 `Cell::render`；`markdown_lines` 已经把行拷出来返回（借用当步结束），所以这些方法直接挂在 `Pane` 上不会撞借用。于是
    `Pane { width, lean, rows, md }`（旋钮也住进去：折行宽度与缓存键本来就是同一个量），`push_line` / `end_cell` / `markdown_lines` 全归它，
    全仓不再有 `Stream` 这个类型；`Cell::render(&self, index, palette, &mut Pane)` 拿到 palette（`Pane` 不能持有 `&Palette`——`Palette` 归 `App`，
    自己存一份会与 `/theme` 热切打架）。
    - 顺带三得：① `Cell` 回归**纯数据**（`Assistant { text }`，与其他变体同形；`assistant(text)` 不用再藏 `md: Default::default()`），
      `Cell::render` 从 `&mut self` 降为 `&self`，`layout` 收 `&[Cell]`；② `rows` 不再每帧新分配（`self.rows.clear()` 复用容量）；
      ③ 缓存键 = **cell 下标**（内容/宽度变了指纹就不符 → 重算；越界项（`/clear`）每次 `layout` 清掉），
      于是 2026-09-28 那条治法①（复用上一帧排版）现在只需在 `Pane` 里比一下——`rows` 与它要用的缓存已经同居。
    - 用例：`pane::markdown_cache_is_keyed_by_cell_index`（命中 / 内容变 / 宽度变 / 清越界项），另真终端（tmux 100×24）
      拉一份带 markdown 助手消息的会话验了渲染（标题 + 加粗 + 表格重排都正常）。
  - **消息流加滚动条**（用户：「pie 的 tui 能显示 scrollbar 吗？」→「可以的」）：
    - ratatui 0.30 自带 `Scrollbar` / `ScrollbarState`（`ratatui::widgets`）；三个数现成：`content_length = pane.rows().len()`、
      `viewport_content_length = body.height`、`position = scroll_top`。
    - **右缘固定留 1 列**（`bar_w = body.width > 2`）：不能做成「有溢出才留」——折行宽度与 markdown 缓存键都吃 `width`，
      一旦跨过溢出阈值就换了宽度 → 整段历史重排 + 全部缓存失效。因此改成“列一直留、只是不画”。
    - 不溢出时**不画**（否则 `ScrollbarState` 会把 thumb 铺满整条轨道）；样式：thumb = `palette.cancelled`（overlay2）、
      `track_symbol(None)`（只画 thumb，codex / claude code 那种极简风）。
    - `Surface` 多了第三种 **`Scrollbar`**（`surface_at`：输入框 > 滚动条 > 消息流；`App.body` 现在已经是**不含**滚动条列的那块，
      因此坐标/选区数学不用改）→ 在滚动条上点/拖不再被当成“在消息流里按下”而起框选，而是 `App::scrollbar_jump(row)`：
      屏幕行 → 偏移的**线性**映射（不按 thumb 尺寸精确抓取；第一版够）。
    - ⚠ 用户确认的语义：**拖动滚动条只改 `scroll_from_bottom`**，输入框（连同它自己的视口/草稿）与状态栏都在垂直布局的下方几行，
      完全不受影响——已用 `app::dragging_the_scrollbar_scrolls_only_the_stream` 钉住（还断言了不产生选区/复制提示）。
    - 用例：`app::scrollbar_appears_only_when_the_stream_overflows`（不溢出→右缘空白；溢出→有 thumb 但不铺满）；
      真终端（tmux 60×16、40 组消息）验过渲染。
  - **per-cell 排版缓存（治法②的骨架；`Pane::window` 按要求先不做）**（用户：「我感觉还是 per-cell cache 设计上好点。要不 `Pane::rows` 换成 `Vec<Vec<Row>>`？」→「暂时先不要 `Pane::window` 了」）：
    - `Pane.rows: Vec<Row>` → `blocks: Vec<CellBlock>`（`CellBlock { rows: Vec<Row>, key: u64 }`，**与 `cells` 下标一一对应**）。用户说的是裸
      `Vec<Vec<Row>>`；这里把「这一条的行」与「生成它的指纹」捆成一个结构体，免得两份并行数组（`rows`/`keys`）错位。
    - **失效规则**：`frame_key`（`width` / `lean` / `palette`，为此给 `Palette` / `Status` 补了 `derive(Hash)`——`Color` 本来就 `Hash`）
      变了 → **全部**重排；否则逐条比 `cell_key(cell)`（variant + `len` + 首尾 64 字节，退到字符边界——把 `markdown::floor_char_boundary`
      提成 `pub(crate)` 复用，不再写第二份切字节的代码；`Tool` 另算 `status`/`manual`/`body.len()`）。
      **指纹每帧现算 ⇒ App 那 ~20 个改 cells 的地方一处都不用碰**（否则得在每处 bump 版本号，漏一处就是"界面显示旧内容"）。
    - `Cell::render` 的入口从 `&mut Pane` 收窄成 `&mut CellSink`（`{ palette, width, lean, md, rows: &mut Vec<Row> }`）：
      per-cell 结构下写入口必须只写"当前这一条"。于是上一轮并进 `Pane` 的 `Stream` 以 `CellSink` 之名回来了（**部分回退是必要的**，
      不是反复横跳）。
    - 对外接口：`Pane::rows()` → `Pane::total()`（Σ 每块行数，O(#cell) 整数加法，不维护"运行总和"那份额外不变量）+ `Pane::iter()`
      + `Pane::slice_text(...)`（原 `slice_rows` 的**逐行逻辑一字未改**，只是"第 n 行"先逐块定位；`Row` / `continues` / `indent` 全保留）。
      `App` 只改 4 处（`max_scroll` / 滚动条 / 复制 / `render` 里那行克隆走 `iter()`）。
    - 实测（release，3200 行 / 600 条 cell）：首次（含 markdown 解析 + 高亮）21ms；**全量重排（md 已缓存）2.6ms**（与 2026-09-28 那条基线对得上）；
      **输入没变 → 24–39µs（≈100×）**；**只改尾巴一条 → 34µs（工具格）/ 96µs（助手格，含它自己的 markdown 重解析）**。
    - 用例：`pane::only_changed_cells_are_relaid_out`（`#[cfg(test)] relaid` 计数钉住"没变的块被跳过"；宽度/简洁/配色变了必须全排）、
      `pane::incremental_layout_matches_a_full_one`（含"往头部插一条 → 下标整体移位"也必须与全量逐行一致）、
      `pane::a_tool_status_change_invalidates_that_cell`（漏判的后果是一直显示 `•`）、`pane::clearing_cells_drops_blocks_and_cache`、
      `app::a_second_identical_frame_relays_out_nothing`。
    - **仍未做**：`Pane::window()`（治法 B：只把可见那几十行借出去，干掉 `render` 里那行全量克隆——用户要求先不做）；窗口定位现在靠
      逐块扫（O(#cell)），没上前缀和。

  - **`CellSink` 并入 `CellBlock`（顺带消掉 `Pane.md`）**（用户：「可不可以把 `CellSink` 合并到 `CellBlock` 里面呢？」）：
    - 合并的关键是**让 markdown 缓存跟着块走**：`CellBlock { rows, key, md: MarkdownCache }`（一条 cell 一个，本来就是这样）。
      于是 `Pane.md: HashMap<usize, MarkdownCache>` 整个消失，「下标 → 缓存」那层映射与它的 `retain` 清理都不需要了。
    - 写入方法（`push_line` / `end_cell` / `markdown_lines`）直接挂在 `CellBlock` 上，只需多收一个 `width`（本帧宽度）；
      `Cell::render(&self, palette, width, lean, block: &mut CellBlock)`——**拿到 `&mut CellBlock` 就物理上只能写这一条**，
      比原来"传 index + 借整个 Pane"更安全（也更少参数：`index` 不必再传）。
    - `Pane` 因此缩到 `{ frame_key, blocks, #[cfg(test)] relaid }`：`width` / `lean` 两字段不必存（它们在 `frame_key` 里，
      每帧按参数传给 `render`）；`CellSink<'a>` 这个带生命周期的类型彻底消失。
    - 单 cell 用例因此更好写：直接 `CellBlock::default()` + `cell.render(&palette, 40, false, &mut b)`。

  - **`Cell::render` 也收进 `CellBlock`**（用户：「`Cell::render` 是不是也应该移入 `CellBlock`？」）：可以，而且这次顺手把 `layout` 里那四步记账
    一起收了——入口变成两个方法，语义各自清楚：
    - `CellBlock::is_stale(&Cell) -> bool`（指纹对不上 ⇒ 这一块得重建）；
    - `CellBlock::rebuild(&Cell, palette, width, lean)` = `rows.clear()` → `key = cell_key(cell)` → `render(...)` → `end_cell()`；
    - `CellBlock::render(&mut self, cell, palette, width, lean)` 就是那个 per-variant 的 match（回答「这条消息长什么样」），
      内部写行一律走 `self.push_line(...)` / `self.markdown_lines(...)`——**一条 cell 的全部排版知识（策略 + 折行 + 缓存）都在块上了**。
    - `Pane::layout` 的循环因此只剩「判失效 → 计数 → 交给块重建」（原来是清空/记指纹/render/补空行四行散在循环里）。
    - 单 cell 用例同步简化：`b.rebuild(&Cell::User("你好".into()), &palette, 40, false)`（`rebuild` 自带尾部空行，断言相应改）。

  - 屏幕模型不变（继续用 alt screen；上一轮讨论过的 inline / 终端 scrollback 路线仍只是 `2026-09-28` 那条里的选项）。
  - 顺手：`cells_from_history(&[Message])` → **`Cell::from_messages(&[Message]) -> Vec<Cell>`**（与 `push_assistant_text` / `finish_tool` /
    `cancel_running` 一致：`Vec<Cell>` 级操作都挂在 `Cell` 上），调用点变成 `Cell::from_messages(&session.full_history())`。
  - 顺手：`Cell::assistant()`（无参，造完还得在外面 `if let` 把正文塞进去）→ **`Cell::assistant(text: impl Into<String>)`**；
    `push_assistant_text` / `from_messages` 里那两处「先造再填字段」的 dance 随之消失。`Cell::Assistant.md` 保持具体类型
    `MarkdownCache`（**不**改成 `Option<MarkdownCache>`：缓存是纯 memoization，`None` 不表达任何状态，只为少写一个 `Default::default()` 不值得）。
  - 顺手：把 `tool_result_ok`（`pub fn -> bool`）**合并进 `tool_status`**——它全仓只被 `tool_status` 自己与单测调用（`app.rs` 只用 `tool_status`），而且那个 `bool` 对取消哨兵返回 `true`（语义是错的）；
    现在「取消 → ⏹ / `[exit=N]` 头 → ✓✗」只有一处判定，输出协议的说明也并到 `tool_status` 的 doc 里。

## 2026-09-28

- **判明「每帧全量重排」的底细**（用户连问：`App::render` 何时调用 / 滚轮会不会触发重排 / 能不能用终端自带的 scroll。**本轮不改行为**，只记录决策与数据）：
  - **触发**：`App::run` 每轮循环开头**无条件** `terminal.draw`，而每轮由三类事件之一唤醒——终端事件（每个按键/鼠标/粘贴/焦点）、
    回合事件（**每个流式增量** / 工具结果 / 重试进度）、tick（`TICK` ≈ 66ms，15fps）。**没有 dirty 标记**：什么都没改的事件也跑一整帧
    `render`。ratatui 双缓冲 diff 只省「**终端写入**」，省不掉我们自己的 `render`。
  - **成本**（`history::layout` 走完**全部** cells + 再把**全部行克隆**成 `Paragraph` 的行；唯一缓存是 markdown 渲染）：release、本机——
    3.5k 行 → layout 2.5ms / 整帧 4.0ms；5k 行 → 4.1 / 6.5ms；20k 行 → 16.3 / 25.9ms（debug ≈ ×10）。**线性**；光 tick 就够触发（5k 行 ≈ 10% 一个核），
    流式时每个 delta 一帧（50 tok/s ≈ 1/3 个核，且与按键同一线程）。
  - **三条可选治法**（收益/复杂度排序）：① 复用 `Layout`（cells / `body.width` / `lean` / 配色没变就不重排——`App` 里本来就存着上一帧的
    `self.layout`，tick 帧因此零成本）；② 流式只重排**尾部那个 cell**（`Vec<Row>` 追加 + per-cell 行数缓存，`total` 用累计和）；③ 喂 `Paragraph`
    时只克隆**可见窗口**那几十行。①+③ 约 30～50 行，② 再 50～80 行。⚠ 首次 / 宽度变化仍得全量测一遍（不知道总行数就没法算滚动范围）。
  - **「把历史交给终端 scrollback」（`pie -r` 时全量打印一次、之后只增量）技术可行**（ratatui 0.30 就有 `Viewport::Inline(h)` +
    `Terminal::insert_before`，文档明说插进去的行直接进终端 scrollback），**但那是换屏幕模型、不是优化**：① 历史必须「定稿才印」
    （我们的流有就地更新：助手回答流式增长并重新折行、`⟳`→`✓`、重试块就地改写、`lean`/主题改历史外观）→ 当前回合得留在底部活区；
    ② 已打印的行是按当时宽度硬折的，resize 后旧行宽不再正确（现在是重排一遍、任何宽度都对）；③ 要放开**鼠标捕获**才能滚终端 scrollback
    → 失去输入框内鼠标点选/拖选、滚轮按位置分派、自绘框选复制（换回终端原生选择），键盘 PgUp/PgDn 也失效；④ 换来每帧零重排 +
    **原生 scrollback（退出后还能翻/搜/选）**，稳态性能与 ①②③ 等价。真要动就分两步：先 inline viewport + 定稿才 `insert_before`
    （**保留**鼠标捕获），再决定要不要放开捕获。

- **输入框回归「普通编辑器」：固定 Glyph、不要 `› `**（用户：「1. 输入框的 WrapModel 固定为 Glyph；2. 输入框其实不需要 ">"，简化一下 input 的代码吧」）：
  **推翻的是上一条的「输入框所见 = 发送后所得」那层对齐**——不再值得为一个预览去维护「两边同档 + 同宽 + 逐字对拍」。
  - `input.rs`：`set_wrap_mode(WrapMode::Glyph)` 写死（不再读 `history::WRAP_MODE`，也不再要 `WrapMode::widget()` 映射）；
    去掉左边 `PREFIX_CELLS` 内边距与 gutter 里的 `› ` 绘制（`available_width` / marker 块 / `Paragraph`/`Span` import 一并删）
    → 内容区 = 整块扣掉上边框那一行（渲染时从块里取一次记进 `Input::inner`，`inner_rect()` 直接读它）；`screen_rows` 回到**逐字断**的简单实现（只服务
    鼠标命中 / 框高 / 残影擦除 / 视口滚动复刻，仍由 `screen_rows_matches_the_widget_wrapping` 钒着）；`desired_height` 直接数行数。
  - `history.rs`：`WrapMode::widget()` 删（不再需要映射）；枚举/`WRAP_MODE`/`wrap_segments` 的文档改成「**消息流**的档位」，
    `PREFIX_CELLS` 不再是「两边共用」；`wrap_segments` 的「输入框里折在哪，发出去就折在哪」全部删掉（历史里保留 `› ` 悬挂缩进不变）。
  - `app.rs`：删掉 `the_input_box_previews_how_the_message_wraps_in_the_flow`（不变量没了）；插入符坐标断言回到 `x = 0` 起。
  - ⚠ 代价（已知并接受）：同一段文字在输入框（逐字断）与消息流（词级断）**折在不同的地方**，宽度也差 `› ` 那 2 格。
    消息流那边不动：词级 + CJK 友好仍是它的默认（`WRAP_MODE = WordOrGlyph`，修「中文长句第一行很短」靠的是它，跟输入框无关）。
  - 顺手：上一条验证开关时把 `WRAP_MODE` 留成了 `Glyph`（与文档说的默认不符、测试也看不出来）→ 改回 `WordOrGlyph`。


- **输入框把那三处「复刻」交回给控件**（用户：「做一下 1、2、3 吧」——即上一条分析里列的三步）：
  1. **gutter 走控件的块内边距**：`render` 里 `self.area.set_block(Self::block(border))`（`Borders::TOP` +
     `Padding::left(PREFIX_CELLS)`），**边框也交给控件画**；我们算几何统一走 `Self::block(Style::default()).inner(rect)`
     —— 与控件内部同一个 `Block::inner`，不用各自再算一遍边框/内边距（以前是我们手算 `x+2`/`width-2`）。
  2. **插入符位置不改我们的复刻**：`caret_position()` 改成读控件的 `screen_cursor() -> { row, col }`（它直接
     给「光标在第几折行、行内第几列」，tab 也算得对）。⚠ 这使它**依赖控件那份屏幕表是当前帧的**（控件只在
     渲染时按区域重建）→ 只能在 `render` 之后调（doc 已写明；两个用例改成先渲染一帧）。
  3. **滚轮按位置分派**（补上缺口：以前无论指到哪都滚消息流）：`App::wheel` —— 指针在输入框里且
     [`Input::overflows`]（内容真的比框高）→ `Input::wheel(mouse)` 转给控件（`MouseScrollUp/Down` → 视口 ±1 行 +
     把光标收进视口）；否则滚消息流（**不留死区**：光标常停在输入框上，那时滚轮该照旧翻对话）。
     ⚠ 控件挪的是视口**基础偏移**（每帧重算时以它为 `prev`）→ 复刻的 `scroll_top` 必须跟着一起挪
     （同一个饱和加减），否则命中/残影擦除会差这么多行 —— `Input::wheel` 里就一并做了。
  测试：`input::inner_rect_matches_where_the_widget_draws_the_text`（真渲染后对 `inner_rect` / 边框 / 文字起点 /
  插入符位置）、`input::overflows_only_when_the_text_is_taller_than_the_box`、
  `app::wheel_over_the_input_scrolls_the_input_unless_it_cannot_scroll`（两种指针位置各验一遍）；
  两个 `caret_position_*` 用例改成「先渲染一帧再断言」（新口径的代价）。


- **折行档位收成一个开关**（用户：「history 能使用 `WrapMode::Glyph` 嘛？目前的代码可以轻松切换不同 WrapMode 嘛」）：
  能，但**不是 history 单方面的事**——输入框的渲染在控件里、消息流的折行在我们手里，两边档位一分叉就回到
  「换行不一致」那个 bug。所以档位做成**一处开关**：
  - `history::WrapMode`（只收两档：`WordOrGlyph` 默认 / `Glyph`）+ `history::WRAP_MODE` 常量：输入框
    `new_area` 里 `set_wrap_mode(WRAP_MODE.widget())`、`wrap_segments` 也按它折 → **改这一行两边一起换**
    （与 `ratatui-textarea` 的映射只有 `widget()` 一处）。
  - 不收的档位与理由（写在枚举 doc 里）：`None`（水平滚动 = 另一套几何：`desired_height` / 命中 /
    滚动复刻都不成立）、`Word`（超长词不切 → 行超出宽度；输入框那边控件裁掉、消息流的 `Paragraph`
    会**二次折行** → `Row` ↔ 源文本的映射就错）。
  - `wrap_segments_with(text, width, mode)` 是带档位的实现，`wrap_segments` 只是「按当前档位」的包一层
    （唯一生产入口）；它 `pub(crate)` 只为让镜像用例逐档对拍 —— `input::screen_rows_matches_the_widget_wrapping`
    现在**两档各跑一遍**（同一批文本 × 3 种宽度，拿真控件渲染出来的逐行对拍）。
  - 验证：把 `WRAP_MODE` 临时改成 `Glyph` → 全套 192+4 全绿（`app::the_input_box_previews_how_the_message_
    wraps_in_the_flow` 也绿 = 两边真的一起换了），再改回去同样全绿。要加用户可见的开关就把 `WRAP_MODE`
    换成 `App` 的字段（从 `config.tui` 读，`[tui] lean` 那条路），并把 `mode` 传进 `history::layout`。

- **折行 / 行首宽度收拢到一处**（用户：「history.rs 和 input.rs 关于 word wrap 这块的实现可以合并一下嘛？……`history::PREFIX_CELLS`
  和 `input::GUTTER` 可以合并嘛？」）：两处的**实现**本来就只有一份（`input::screen_rows` / `desired_height` 直接调
  `history::wrap_segments`），这次把剩下两样也合并：
  - `input::GUTTER` 删掉 → 用 `history::PREFIX_CELLS`（转 `pub(crate) const`、类型改 `u16`）；`input::char_width` 删掉 →
    用 `history::char_width`。于是「用户消息前几格」与「显示宽度尺子」都只有一处定义，`input.rs` 只从 `history.rs` 借
    （与 `markdown.rs` 借 `wrap_line_into` 同一路数）。
  - 给 `wrap_segments` 补直接用例 `history::wrap_segments_is_word_level_and_cjk_friendly`（ASCII 词整块 / 中文逐字 /
    空白块装得下就留在上一行、否则挤到下一行 / 超长词硬断 / 空行 / 宽 0；并对一条长混排文本在宽 1..40 上验「拼回来 =
    原文、无空段、非硬断不超宽」）。
  - **合并不了的那一层**（已写在 `wrap_segments` 的 doc 里）：输入框的**渲染**在 `ratatui-textarea` 里（它按
    `WrapMode::WordOrGlyph` 自己折），而它的 `wrap_word_chunks` 是私有的、也没有「给我屏幕行表」的公开 API
    （只有 `screen_cursor()` 一个点）——所以我们只能**复刻**它来做几何（命中 / 插入符 / 高度 / 视口滚动复刻）。
    这份复刻由 `input::screen_rows_matches_the_widget_wrapping`（拿真控件渲染出来的逐行对拍）钉住，分叉就会红。

- **滚轮不会再「空转」**（用户：滚到最开始之后继续往上滚，得先往下滚同样圈数才真的动）：
  `App::scroll` 原来只夹下界 0（贴底）——`scroll_from_bottom`（离底行数，越大越靠历史开头）滚过顶以后
  还会一直加：画面上不动（`offset` 那边饱和了）、状态里却在掰圈数，得反着滚回来才见到效果。
  现在两端都夹：`scroll` 用 `max_scroll()`（折行后的总显示行数 - 消息流可见高度，取上一帧排版）夹住；
  `render` 里再按当帧的 `bottom` 兜一道（内容变短时把旧偏移夹回去，不然同样会「明明在最上面还得先往下滚几圈」）。
  测试：`app::scrolling_stops_at_the_top_instead_of_banking_extra_ticks`（按终端上报的方向一路滚到最开始 →
  夹在 `max_scroll`，立刻往回滚就见效；`PageUp/PageDown` 同路径）、`app::shrinking_the_history_clamps_the_scroll_offset`。
  顺带把方向约定写在 `on_mouse` 那里：`ScrollUp` → 往**贴底**方向、`ScrollDown` → 往历史**更早**处
  （事件名跟「画面往哪动」不是一回事，别凭直觉改反）。

- **输入框所见 = 发送后所得（折行终于一致）**（用户：附截图「输出框中的文字换行和输入框的换行不一致」）：
  两处不同步，叠起来能把同一段的断点错开 20 多格：
  1. **断行规则**：消息流自己折行（`history`）只认**空白**断点（`soft = 最后一个空格`）——中文长句没有空格 →
     整段被挪到下一行、上一行留一大片白（截图里第一行到 `YOLO` 就断了，还剩 20 多格用不上）；输入框则是
     控件自带的 `WrapMode::Glyph`（按显示宽度逐字硬断，英文词会从中间切开）。
  2. **可用宽度**：消息流里用户消息首行有 `› ` 前缀（吃 2 格），输入框没有它、用满整宽。
  改法（三处一起抳）：
  - 折行收敛成**唯一一份** `history::wrap_segments(text, width)` → `(起始字符下标, 字符数)` 列表，**词级、
    CJK 友好**：分词走 `unicode-segmentation` 的 UAX#29（`split_word_bound_indices`，与
    `ratatui-textarea` 的 `WrapMode::WordOrGlyph` **同一套**）——ASCII 词整块不切开、中日韩字与全角标点
    各自成块，只有单块自己就超过整行宽（长 URL / 超长词）才按字硬断。`wrap_line_into`（消息流 +
    `markdown::fit_tables` 的表格重排）与 `input::screen_rows` / `desired_height` 都调它 → 两边断点逐字一致。
  - 输入框：`WrapMode::WordOrGlyph`；内容区左边让出 `GUTTER = 2` 格（`inner_rect` 统一扣，命中 / 插入符 /
    折行 / 视口滚动全走它），并在那 2 格里画 `› `（颜色跟着上边框：聚焦 accent / 失焦 muted / `!cmd` 工具色；
    视口滚动过头了就不画）——这就是消息流用户消息前缀的位置。
  - 消息流：用户消息改成**悬挂缩进**——`› `（首个逻辑行）/ `  `（续行与其余逻辑行）落在**每条显示行**上，
    正文按 `width - 2` 折。新增 `Row::indent`（行首装饰格数）→ `Layout::slice_text` 复制时跳过装饰，
    于是复制用户消息拿到的是**正文**（那两类前缀都不进剪贴板，也不会多出缩进）。
  - 顺带：`desired_height` 不再用 `ceil(总宽 / 可用宽)` 估算，改按真折行数算（精确，含空行）；
    `unicode-segmentation` 走显式声明（已是 `ratatui-widgets` / `unicode-truncate` 的传递依赖，挂在 `tui` feature 下）。
  测试：`input::wrap_width_keeps_room_for_the_gutter`、`input::screen_rows_matches_the_widget_wrapping`
  （拿真控件渲染出来的每一行逐行对 `screen_rows`：中文长句 / 英文词 / 超长词 / 短句 × 3 种宽度 —— 它是
  `wrap_word_chunks` 的复刻，两边一分叉命中与光标就会偏）、
  `app::the_input_box_previews_how_the_message_wraps_in_the_flow`（同一段文字在消息流与输入框里**逐行逐字**
  相等，含行首那 2 格）；`history::wrap_never_exceeds_the_width_and_keeps_every_char` 改成用 `slice_text`
  验「不丢字符」；另更新受影响的插入符 / 高度 / 复制断言（都只差那 2 格）。

## 2026-09-24

- **`Config::load` 认 `OPENAI_API_KEY` / `OPENAI_BASE_URL` 环境变量**（用户：「Config 在加载 config file 的时候如果存在环境变量 OPENAI_API_KEY，Config.api_key 应用环境变量值。同理 … OPENAI_BASE_URL」）：
  `load()` 读完 TOML（或落回 `Config::default()`）后按环境变量覆盖这两项——空串 / 全空白视为没设（不把配好的值冲掉），只改内存、**不写回配置文件**（`save()` 照旧落盘当前值），`Config::default()` 本身不受影响。新增 `config::env_api_key()` / `env_base_url()`（共用 `non_empty_var`）。
  测试：`config::tests::env_overrides_api_key_and_base_url`（设了就用、空串/空白回落到文件里的值、`config_file` 不受影响；用例自己存取 `ENV_LOCK` 并恢复环境变量）与既有 `ensure_config_file_*` 改按 `env_*()` 算预期（否则有环境变量时那条会假失败）。
  验证：起本地假端点，`OPENAI_BASE_URL=http://127.0.0.1:PORT/v1 OPENAI_API_KEY=sk-from-env pie --models` → 服务端看到 `GET /v1/models auth=Bearer sk-from-env`；不设环境变量时看到的是配置文件里的 `sk-from-file`。

- **文档精简（AGENTS.md / README.md / MEMORY.md）**（用户：「简化、聚焦一下 AGENTS.md README.md MEMORY.md，多余的内容可以放到 CHANGELOG 里面」）：三份文件互相重复（TUI / 环境 / 已知限制在 `AGENTS.md` 与 `MEMORY.md` 各写一遍），且把大量属本文件的「历史决策 / 机制解释」也写进了正文。按分工收敛——`AGENTS.md`（会被拼进 system prompt）只留「怎么在本仓库干活」的规则（TUI 聚焦色板 / 宽字符残影 / IME 锚点等机制故事各压成一条规则）；`README.md` 面向人，TODO 只留简短列表；`MEMORY.md` 只保「当前状态」、约定一律指向 `AGENTS.md`。被删的机制细节此前多已在本文件记录，未记录的一并补上：`README.md` 原 TODO 里那大段 `parallel_tools` 实现细节搬到 2026-09-23（见下）。随后按用户「可以不提及之前的 Python 版本了，反正信息已经保存在 docs 里面」再做一轮：去掉三份文件里对**旧 Python 实现**的提及（工具名、会话 JSONL 格式、`[exit=0]` 兼容、TUI 行为等只保留与当前行为相关的规则；两版差异一律只在 `docs/python-legacy.md`）——**Python 绑定**是现役功能，不算旧版本，照留。同一轮又把**源码注释**也同步了（用户：「同步代码」）：`src/` 与 `bindings/` 里那批 `// 对齐 Python 版 …` 之类的**旧版注脚**一并去掉（保留「为什么这么写」的理由）；顺手修掉几处过时注释——`main.rs` 顶部那段「分阶段迁移进度」表（还写着旧工具名 `write`/`shell`、`⬜ TUI`）、`lib.rs` / `tools.rs` 模块头里的 `write`/`shell`、`context.rs` 里「Rust 还没实现 `/clear`」都按现状改写。`bindings/` 里指自身那层纯 Python 助手（`pie/_tool.py`）与「Python 绑定」本身的话照留。
- **crate 名 `pie-rs` → `pie`**（用户：「我就是要把 pie-rs 改成 pie」）：根 `Cargo.toml` 的
  `package.name` 改成 `pie`（`[lib]` / `[[bin]]` 本来就都叫 `pie`），连带：`bindings/pie-py` 的
  path 依赖键（`pie = { path = "../.." }`）、两份 `Cargo.lock`、CLI 的 `#[command(name = …)]`
  （`--help` / usage 里的程序名）、`llm.rs` 的 UA（`pie/<version>`）、以及 README / AGENTS / MEMORY /
  docs 里所有 `pie-rs` 提法。**不动 `_pie_rs`**（Python 扩展模块名 `pie._pie_rs`，属于绑定 API）。
  本机 `CARGO_TARGET_DIR` 约定目录顺带改名（`~/.cache/pie-rs-target` → `~/.cache/pie-target`）。

- **状态栏也跟着窗口焦点变灰**（用户：把输入框那种 unfocused 变灰的渲染也用到状态栏）：
  `status::status_line` / `activity_line` 多一个 `focused` 形参（与 `Input::render` 同款），
  失焦时那两档“活的”颜色从 accent 降成 muted：**名字**（本来 accent + BOLD，失焦连粗体一起去掉）与
  **活动指示的转圈/耗时**；用量 / 余额本来就用 muted，不动——于是失焦后整条状态栏只剩 muted 一档。
  测试：`status::status_line_dims_when_the_window_loses_focus`（断 accent span 3 → 0、BOLD 去掉、
  整行只剩 muted、**文本一字不变**）与 `app::empty_input_caret_and_border_follow_window_focus`
  扩到三处一起验（真渲染后读 buffer：光标块 / 上边框格 / 状态栏首字的 fg）。
  - 收尾把那条规则收进色板（用户：「emphasis 是不是应该放到 theme.rs？input 是不是也应该用这个？」）：
    `theme.rs` 新增 `Palette::style_emphasis(focused)`（accent / muted）、`style_selection()`
    （accent 底 + accent_text 字）、`style_caret(focused)`（聚焦 = selection、失焦 = muted 底）。
    于是：状态栏不再有本地 `emphasis`，`input.rs` 的上边框 / 选区 / 光标三处、`App::paint_selection`
    都改成调色板的方法——**「失焦就 muted」只在色板里写一遍**（视图里再写就会各自跑偏）。
    新增 `theme::focus_sensitive_styles_live_in_the_palette`（含“不是把 mocha 写死”：换个 flavor 也成立）。

- **`@` 补全支持「索引之外」的三档锚点**（用户：默认只列当前目录，想要 `@..` 上级 / `@/` 根 / `@~/` 主目录）：
  - 设计：`@` 那套本来是**cwd 索引**（`ignore` 扫一遍，按 `.gitignore` 排除），只管 cwd 子树——列不出它之外的目录；
    而 `~/…` 那种树根本建不起索引。所以这三档走**实时 `read_dir`**（[`files::external`] + [`files::list_dir`]）：
    只列一层、名字前缀过滤、字典序、点文件不收（与索引同口径），不算忽略规则。
  - 插入的文本仍是**能直接给 `read` 用的路径**：`..` → `../…`（相对，保留用户写法）；`/` → 绝对；
    `~` → **展开成主目录的绝对路径**（`read` 不认 `~`，原样插进去就是坏的）。
  - 入口收敛成一个自由函数 `files::matches(fragment, index, root, limit)`：先看三档锚点（实时列目录），
    否则才用索引——所以 `@~/` **不依赖索引**，打完就弹，不必等 `@` 那次后台扫盘回来。
    连带的：`App::ensure_index` 遇到这三档直接早退（不为它们扫 cwd）——单测里没 runtime 也敢调它
    （真去 `tokio::spawn` 就会炸），正好当“没扫盘”的证言。
  - 接受目录后的「路径补全会话」照旧生效，所以 `@../src/` → `../src/tui/` → `../src/tui/app.rs` 能逐层钻。
  - 测试：`files::external_anchors_resolve_parent_root_and_home`（纯字符串解析，**不改 `HOME`**——进程级 env 会
    把并行用例拖下水）、`external_anchors_list_directories_without_an_index`（真目录：一层/前缀/点文件/无索引也能列）、
    `index_still_serves_plain_relative_fragments`、`app::at_completion_handles_parent_and_root_without_an_index`（走完
    `@..` 列目录 → Tab 接受 → 逐层钻 → 接受文件收场，并验 `ensure_index` 不建索引）。
  - 顺手：`palette::MAX_SHOWN` 被用户并行改成 12（原 7）后，两个面板用例（样本写死 10 项、断言 `rows.len() == MAX_SHOWN`）
    就对不上了；改成**样本 = `MAX_SHOWN + 8`、断言不写死数字**（验证过 3 / 7 / 12 / 20 都能过）。`files::MATCH_LIMIT`
    的注释里那句「面板只显示 7 行」也改成不写数字（免得下次再过期）。

- **文档按「Python 版已删除」的现状重整**（用户：「已经没有之前的 python 版本了，更新下相关文档描述」）：
  新增 **`docs/python-legacy.md`**——把旧纯 Python 实现那一段收在一处：旧版长什么样（入口 / 工具名 /
  模块 / Textual TUI / uv 打包）、当年「迁一块对一块」的 oracle 方法（查旧代码 `git show b188058^:src/pie/…`）、
  **现行实现与旧版的逐条差异**（按工具 / 会话上下文 / 模型 / 图片 / TUI / 提示词分组）、旧格式现在还被认的
  兼容点、以及旧版有而 Rust 版仍缺/有意不做的特性。
  - README 的 `## 与 Python 版的已知差异` 整节（131 行）搬进该文件，README 只留一段指针 + 原本的 TODO
    （另修了绑定节里过时的「M3/M5 未做」）；`AGENTS.md` / `MEMORY.md` / `docs/python-bindings.md` 里
    「Python 版仍在」的措辞一并改成「旧 Python 版（已删除）」并指向新文件。
  - **源码里的 `// 对齐 Python 版 …` 注释未动**：那是当前行为的来由（历史注脚），不是需要同步的文档。（⚠ 同日的「文档精简」条目已反转此决定：那批注脚现已同步去掉。）

- **输入框的宽字符残影**（用户报：打一文字后按退格，输入行右边留蓝色方块 / 半个汉字；`6.png`）：
  - 机制：**ratatui 的 `BufferDiff` 永远不会重画宽字符的后半格**。`Buffer::set_stringn` 写宽字形时会把后面那格 `reset()`（= 普通空格），而 `Cell::eq` 比 symbol/underline_color/skip/fg/bg/modifier/diff_option → 它与真空格**完全相等** → 那格进不了 diff（`BufferDiff` 自带一处强制重发，但只在「前一格有底色或 REVERSED 之类可见修饰」时触发，普通汉字不满足）。于是那一格只要以前被写过东西——被删汉字的右半边、placeholder 里 `⏎`/`⇧` 的碎片、光标/选区涂过的 accent——就**永久残留**在终端上。实测（抓 App 写出的格子）：退格一次只写了 2 格（新光标 + 旧光标格），被删汉字的后半格一个字都没写；`6.png` 量像素也对上了：cell 13/15/17/19 各一格 accent（4 个宽字符的后半格）+ cell 10-11（光标压在宽字符上的 2 格）。
  - 修法（`src/tui/input.rs`）：新增小控件 `StaleTail`（实现 `Widget`，直接改 frame 的 buffer；`Frame` 这版没公开 `buffer_mut()`）——每帧算出「这一显示行写了多少格」（折行后的文本宽度 + 行尾光标格），**只在这一行比上一帧短**时把 `[新行尾, 旧行尾)` 标 `CellDiffOption::AlwaysUpdate`（跳过相等判断、强制发一格空白）。两个约束：**只标已写区间之外**（正文里宽字符的后半格绝不能写——真终端上写它会把汉字擦掉半个）；只在变短那帧标（`AlwaysUpdate` 只对当帧有效，back buffer 每帧 `reset()`）。空输入时 placeholder 占着第一行 → 那行按整行算，否则提示消失后它的宽字符碎片没人擦。
  - 验证：单测 `input::tests::deleting_a_wide_char_repaints_the_stale_cell_behind_it`（拿 `CompletedFrame::buffer` 两帧比 `diff_iter`：x=3 必须发、x=1（正文里的后半格）不能发、静止帧一个格子都不发）；pty 复验（打字 / 连删 5 个汉字 / 折行两行 / 多行 + `←` 压宽字符 / 拖选后删，输入区再无游离 `·` 残影）；顺手量化静止帧开销：空输入 / 打字后 / 删字后都是 ~500 B/s（与改动前同量级，没有每帧白刷）。
  - 有意保留：**光标压在宽字符上时是 2 格 accent**（控件把光标样式涂在字形那格上，与选区同款）——用户明确说这样很好，不动。

- **bash 失败头三行并成一行**（2026-09-24 用户改的）：`[exit=N]` + `[os=…]` + `[shell=…]` → `[exit=N, os=…, shell=…]`，`tools.rs` 的 `Bash::call` 里那三行 `headers.push` 合一处。
  - 安全性：所有消费者都只看**第一行**、只问「是不是 `[exit=` 开头且不是 `[exit=0`」——`tui::history::tool_result_ok`、`context`/`session` 的头区处理（按 `\n\n` 切、与头里几行无关）、`mark_tool_spill`（找指针行）都不关心头有几行；成功路径本来就是「没有头」。代价是那行**不再是纯值**：要退出码得按 `exit=` 到逗号 / `]` 切（旧 Python TUI 那种 `text[6:].split("]", 1)[0]` 会拿到 `3, os=linux, shell=bash`——Python 实现已不在仓库，只影响用旧版本读新会话）。
  - 测试：`tools::tests::fail_header(code)` 成了期望值的单一口径（`os` / `shell` 按常量拼，不写死 linux/bash），`shell_reports_nonzero_exit_code` / `shell_exit_headers_only_on_failure` / `killed_shell_reports_minus_one` 改用 `assert_eq!`（比以前的 `starts_with` 更紧）；三行头时代的旧会话（`[exit=0]\n[os=…]\n…`）照旧被 `tool_result_ok` 认成成功。

- **回合失败不再留「没人应答的提问」+ JSONL 落盘转义控制符**（用户看一份旧会话文件时发现：末尾连着两条 user 后面直接是 cancel 占位，另有 `splitlines()` 读者在那条 397KB 的工具输出上解码失败）：
  - 失败回合：`aturn` 开头就 `push_user`，而 `model_call` 出错是直接 `return Err` → 那条 user 永远没人回答，下次请求的历史里就是连续两条 user（实测 API 收，但语义脏；Python 版同毛病）。现在两处出错退出（首次请求 / file_id 失效后的重试再失败）都先 `push_error_turn` 补一条 `[请求失败] <错误>` 的 assistant 消息再抛 `Err`（前缀常量 `ERROR_TURN_PREFIX`）——调用方照旧拿 `Err`（TUI 的错误行不变），只是历史里 user/assistant 成对；与取消写 `CANCEL_TEXT` 同款。
  - 控制符：`serde_json` 只转义 C0，工具输出里的裸 C1（U+0084/U+0085/U+0088… 转义序列 dump、二进制预览里很常见）与 U+2028/U+2029 会原样落盘——JSON 合法，但 `str.splitlines()` / `bytes.splitlines()` 那类读者把 U+0085 当换行，**一条消息被劈成两半、整份 JSONL 读不出来**（本次那份文件的第 61 行就中招）。新增 `session::json_line()`（= `serde_json::to_string` + `escape_control_chars`：把 C1 与 U+2028/9 换成 `\uXXXX`，读回来仍是同一字符），session 文件与 `/clear` 的窗口块（`~/.pie/windows/*.jsonl`）都改走它。
  - 验证：`session::tests::failed_model_call_leaves_an_error_assistant_message`（故意给个 reqwest 解析不了的 `base_url`：失败后历史末尾是 `[请求失败] …` 的 assistant，不再是悬空 user）与 `save_escapes_control_chars_that_break_line_readers`（全文件无裸 C1/U+2028、行数不变、每行仍是合法 JSON、load 回来字符一致）；另拿出事的那份真会话（197 条）跑一遍 load→save：裸 C1 3 处 → 0、`\u0085` 出现 3 次、198 行全部可解析、除「重建 system + cwd + `reasoning_content` 补空串」外逐条一致。
  - 顺带：**CLI 的会话模式（`-r`/`-s` + 任务）失败也落盘**（`main.rs` 的 `Err(e) => { eprintln!; let _ = session.save(); return 1 }`）。之前这条路径失败就直接 `return 1`，那轮提问连同失败原因一起消失；TUI 本来就是退出时一定 `save()`。实测：拿真会话做副本、故意给死端点跑 `-s … "任务"` → exit 1，且文件里确实多了 `user` + `[请求失败] 连接失败: …`（199 条）；成功路径仍照旧（追加 user+assistant 后 `save()`）。

- **输入法候选框跑到鼠标点击处**（用户报的 bug：输入「你好，」后在消息流里点一下，候选框就不在输入框后面了）：
  - 根因：**TUI 从不告诉终端「文本光标在哪」**。光标块是自己画的，终端光标一直隐藏、位置停在「上一帧 diff 最后写入的单元格」上；而 IME 的锚点正是**终端光标单元格**——VS Code 的 xterm（`@xterm/xterm` 6.1，藏在 `node_modules.asar`）把隐藏的 `.xterm-helper-textarea` 摆在终端光标处（`_syncTextArea`，在光标移动 / resize / `compositionstart` 时调），Windows 就把候选框画在那个 textarea 的插入符上。点消息流时 `App::paint_selection` 只为高亮重画了**被点的那一格** → 那一格成了 diff 最后写入的位置 → 终端光标跑到点击处 → 候选框跟着跑（输入法起手 `compositionstart` 还会再同步一次，所以它「粘」在那里）。
  - 修法：`Input::caret_position()`（折行 + 视口滚动偏移都算上，宽字符按显示列）算出插入符的屏幕单元格，`App` 每帧记下（`caret`），`App::run` 在 `terminal.draw()` **之后** `terminal.set_cursor_position(...)` —— 放 draw 后面是因为挪光标的是 diff 本身，我们负责收尾。光标仍然隐藏（`Hide` 是 ratatui 每帧发的）→ 观感零变化；只有**位置**变了，终端据此摆 IME 的锚点。
  - 验证：单测 `input::caret_position_*`（含软换行那一段）+ `app::caret_follows_the_input_insertion_point`；另用 pty 跑真 TUI：每帧字节流是 `[…]\x1b[?25l\x1b[22;1H`（hide 之后必有一个 CUP），输入 `你好` → `22;5H`、按 ← → `22;3H`，**点击消息流 `(10,5)` 时帧内仍会出现 `\x1b[5;10H`（高亮那一格），但每帧最后一个 CUP 始终是插入符**。
- **输入框光标 + 上边框改成「聚焦亮、失焦暗」**（用户：空输入时光标是暗的；希望窗口被选中时高亮 → 随后又要求“上边框也同步这样”）：
  - 根因（光标）：控件的光标样式是**裸 `REVERSED`（不带颜色）** → 颜色跟着**所在行**跑。空输入时那一行是 placeholder（muted + ITALIC）→ 反色后是一块**暗灰**；有文本时那一行是正文色才变亮。即「高亮与否」跟的是“行”，不是“聚焦”。
  - 修法：光标样式就地写在 `Input::render` 里（`if focused { accent 底 + accent_text 字 } else { muted 底 }`，与选中高亮同款）→ `set_cursor_style`；上边框同理——原先是「恒 accent（`!` 开头工具色）」，现在先判焦点：失焦 → muted（盖过 `!` 的工具色）。
  - 焦点从哪来：`tui::run` 开 `crossterm::event::EnableFocusChange`（退出时关），`Event::FocusGained/FocusLost` → `App::focused`。初值 `true`：**多数终端根本不发焦点事件**，收不到就当聚焦（否则所有终端都会常暗）。
  - 验证：单测 `app::empty_input_caret_and_border_follow_window_focus`（渲染后数 accent 底格子 + 读上边框那格的颜色：聚焦 1/accent → 失焦 0/muted → 回前台 1/accent；`!ls` 时边框为工具色、失焦又回 muted），另用 pty 跑真 TUI：启动带 `38;2;137;180;250`（边框）+ `48;2;137;180;250`（光标块）；发 `\x1b[O`（FocusLost）后两者都消失、变成 `48;2;108;112;134`；发 `\x1b[I` 复原。
  - 注意：终端侧的真实光标一直是隐藏的（ratatui 只在 `set_cursor_position` 后才显示）→ 屏幕上那个“光标”就是这个色块，不是终端自己的闪烁光标。

- **内置色板改用 `catppuccin` crate**（用户：想基于 Catppuccin 官方配色来做）：`cargo add catppuccin`（v2.8，开 `ratatui` feature）→ `src/tui/theme.rs` 里那 11 个大写 RGB 字面量改成从 `catppuccin::PALETTE` 的槽位取。
  - **行为基本不变**：旧值本来就逐个对得上 Mocha 槽位（accent=blue / user=ok=green / assistant=text / tool=teal / fail=red / cancelled=overlay2 / muted=overlay0 / warn=yellow / code_bg=base）——唯一“新颜色”是 `accent_text`：旧的自造值 `#06121f`（不在 Catppuccin 里）→ **`crust`**（accent 底上的深色文字，取官方最深槽）。
  - `ratatui` feature 给的是 `impl From<catppuccin::Color> for ratatui_core::style::Color` → `Color::Rgb`；它锁的 ratatui-core 与我们 ratatui 0.30.2 的**同一份 0.1.2**（`cargo tree -i ratatui-core` 只一份）→ 类型直接对得上，**没有**任何额外新增依赖（`cargo tree --no-default-features -i catppuccin` 为空 → 绑定侧不进依赖图）。
  - 实现形态：没有手写转换助手 —— 字段类型就是 `ratatui::style::Color`，`.into()` 自己就能推出目标类型，所以直接 `m.blue.into()`；“转换从哪来”写在 `from_flavor` 的 doc 里。（最初写过一个 `fn slot()` 转发，用户问「需要吗」→ 删。）
  - 语义层不变：视图仍只认 `Palette` 的字段名，Catppuccin 槽位名只出现在 `theme.rs`。
- **另外三个 flavor 一并搬进来**（用户：「再把 catppuccin 的其它几个 theme 也一并搬过来」）：新增 **`Palette::from_flavor(FlavorName)`**（唯一的槽位映射点；四个 flavor 的槽位名一致所以映射共用）+ 四个快捷构造 `mocha` / `macchiato` / `frappe` / `latte`（由深到浅）。
  - `latte` 是唯一的**浅色**变体；其余三个都是深色。`Default` 仍是 `mocha`。
  - 测试：`palette_uses_catppuccin_mocha_values`（Mocha 五个槽位的 hex + 默认 + 全真彩）与 `all_four_flavors_are_wired_to_catppuccin`（每个 flavor 的 blue/text 取样 vs 官方 `palette.json`，能同时抓「某个 flavor 没接上」与「四个都指向同一个 flavor」；另断言 latte ≠ mocha、`from_flavor` ∥快捷构造）。
- **TUI 开始真的读 `Config.theme`**（用户：「tui 开始接入 Config.theme 吧」）：之前这个字段**只写不读**，现在启动时 `Palette::resolve(&session.config.theme)` 定色板。
  - `Palette::from_name`：认具体 flavor（`mocha` / `macchiato` / `frappe` / `latte`）、Python 那种带族名的 `catppuccin-<flavor>`，以及族名 `catppuccin`；`trim` + `to_lowercase`，重音也容错（`Frappé` / `catppuccin-frappé`）。**族名不带变体 → `mocha`**：没有 OSC 11 背景探测，照 Python 版「探测不到按深色」的习惯；要浅色得写全名 `catppuccin-latte`。
  - 认不出来：`Palette::resolve` 返回 `(mocha, Some("[theme] 认不出的主题 `x`，按 catppuccin-mocha 显示"))`；**告警文案住在 `theme.rs`**（哪些名字有效只有它知道），App 只负责在 `run()` 装好日志出口后再 `log::warn` —— 不能在 `App::new` 里提：那时已经 raw mode + 交替屏，写 stderr 会砸花屏幕（仓库头条踩坑）。
  - 视图层零改动：App 只把 `Palette` 从 `Palette::default()` 换成解析结果；其它模块仍只认 `Palette` 的字段名。
  - **仍缺**：OSC 11 探测（族名/明暗自适应）、`/theme` 运行中热切（色板启动时定下；真要热切还得让 `markdown` 的 `MarkdownCache` 按色板失效重绘）、`--theme` CLI 覆盖。（且**热切不会**改已发的工具结果——它们只是 `Cell`，颜色在渲染时现取。）
  - 测试：`theme::from_name_accepts_flavor_and_family_spellings`、`theme::resolve_falls_back_to_mocha_and_carries_a_warning`、`app::tests::palette_follows_config_theme`（真建 App：五个名字的 `palette.assistant` 对得上；“dracula” → mocha + 告警，且告警经 `push_notice` 渲染成 `· [theme] …`）。全套 **175 例**（lib 171 + bin 4）全过。
  - 实现位置：`App::new` 里多一步解析（`palette` 字段 + `theme_warning: Option<String>`）；app 测试辅助重构成 `app_with_rx_for(config)`（原来的 `app_with_rx()` 调它）。

- **TUI 代码块开语法高亮**（用户：选 A）：恢复 `tui-markdown` 的默认特性 `highlight-code`（此前为躲 C 依赖而 `default-features = false`）。fence 代码块交给 syntect 高亮，主题用内置 Base16 Ocean Dark。
  - **代价（实测，有意接受）**：依赖树 584 → 619 节点（+35）；debug 二进制 50.0 → 53.7 MB。syntect 的 oniguruma 后端是**默认特性**（`default-onig` → `onig_sys`，C，靠 `cc` 编译），且 Cargo 特性是**并集**——即使我们自己再写一行 `default-features = false, features = ["default-fancy"]` 也躲不掉。构建只需 `cc`（本机有）。
  - **流式成本**：`MarkdownCache` 按内容失效 → 每个 delta 都整段重渲染（含 syntect）；release 下 300 行代码块 ≈ 8ms/次（短块可忽略）。
  - 想回到零 C 依赖：要么改成自写极简高亮（`palette.code_bg` 早就在等这条路），要么 fork tui-markdown 把它的 syntect 依赖改成 `default-fancy`（fancy-regex，纯 Rust）。

- **时间子系统坍缩成一个时钟出口 `fn now() -> Duration`**（用户：选 A）。前提：全仓**没有任何一处把时间串解析回时间**（唯一「读」是原样打印 / 转发），所以统一成数字几乎零风险。
  - `config` 里 `now_unix` / `iso_utc` / `iso_local` / `fmt_unix_ts` 四个函数塌缩成：`now() -> Duration`（**唯一碰 `SystemTime` 的地方**，秒 / `subsec_micros` / `subsec_nanos` 都从它取）+ `fmt_local(secs)`（展示，分钟精度）+ 私有的 `civil`（纯函数，Hinnant 的 civil_from_days）与 `local_utc_offset`（只服务展示）。`session::timestamp()` 收编进 `now()`，`llm::retry_delay` 的 jitter、`collect_file_garbage` 的 age 比较也改用它（原先各自裸调 `SystemTime::now()`）。
  - **落盘时间统一 unix 秒数字**（用户上一轮点名要的）：manifest 的 `ts`、`__meta__.files[].uploaded_at` 由 ISO 串改成 `now().as_secs() as i64`，`iso_utc` / `iso_local` 随之删除。旧 manifest 里的 ISO 串**不解析**，`pie context info` 原样打印。
  - 破坏性（对外）：`compression_history()` 及各事件里的 `ts` / `uploaded_at` 从 ISO 串变数字。
  - 测试：原先依赖本机时区的旧断言（`iso_utc_matches_known_instants`，住在 `context.rs`）删掉，改成 `config.rs` 里测纯函数 `civil`（含负值 `-1 → 1969-12-31T23:59:59`）+ `fmt_local` 只断言形状（core 仍 166 例）。

- **`tool_call` 事件删掉 `turn` / `step`**（用户：选 B）：核实下来这两个值在仓库内**没有任何活着的读者**——
  - `turn`（历史里非 synthetic 的 user 消息数）在一次 `aturn` 里恒定，消费方自己数就行；`step` 同理能从事件流里推。
  - Rust 侧唯一的读者是 CLI 一次性模式那条 `[t{turn}s{step}] …` stderr 日志，而它**跑不到**：`main.rs` 在装 printer 之前就 `config.verbose = false` 了（`ToolResult` 的 `[tool] …←…` 同一条命运）。TUI 本来就忽略（`ToolCall { name, arguments, .. }`）。
  - 绑定侧只是把它俩塞进事件 dict + `.pyi` + 一条断言 → 一起去掉。**这是对外事件形状的破坏性变更**（Python 侧 `ev["turn"]` 不再存在）。
  - 顺带：`Session::tool_call(calls, parallel, cancel, on_event)` 少两个形参，`aturn` 里那 6 行派生逻辑删掉。（这是在**反转** 2026-09-15 那次「保留 `turn`，因为嵌入方可能有用」的决定：至今没长出一个消费方。）
- **`Config.verbose` 整个删掉**（用户要求）：它只剩两处门控，删 `verbose` 后都没有意义了——
  - 一次性模式那两条日志（上一条里说的死分支）跟着删，printer 只处理 `AssistantText` / `Reasoning` / `Answer`；
  - `open_session` 的 `[session] 恢复/载入/新建` 横幅删掉（TUI 进交替屏后本来就看不见；会话模式无任务时那条 `[session] <path>（摘要）` 照旧打印）；
  - 「压缩省了多少 token」的提示改成**无条件** `log::warn`（TUI 里仍是消息流一条 `· …`，CLI 里进 stderr——原来 `verbose = true` 时就是这么走的）。
  - 连带：配置文件少一个键（老配置里的 `verbose = true` 会被忽略，不报错）、绑定的 `Config.verbose` 属性与 `.pyi` 声明一起删。

## 2026-09-23

- **一批工具并发/串行（`parallel_tools`）**：`Session::aturn` 的执行旋钮之一，实现在 **`Session::tool_call`**（`model_call` 的姊妹：那边问模型，这边跑工具）——整批一起跑（并发度 = `calls.len()`）或按模型返回顺序串行（并发度 = 1，`buffer_unordered(limit)` 只决定「同时 poll 几个」）。
  - 两条路**事件形状一致**：先把整批 `tool_call` 发出去，再按「谁先跑完谁先发」推 `tool_result`（被取消的推 `CANCEL_TEXT`）；消息**按调用顺序**回填（历史扁平序列与串行一致 → compaction 的 step 批次认定不受影响）；返回 `Vec<Option<String>>`（`None` = 被取消，调用方补 `CANCEL_TEXT`）。
  - ⚠ `on_event` 不能进 future（`&mut dyn FnMut` 没实现 `Sync` → `aturn` 的 future 会不再是 `Send`，TUI 的 `tokio::spawn` 编不过）：future 只算结果，事件由轮询循环在完成当下推。
  - ⚠ future 必须在 `for` 里造，**不能**写成 `map(|(i, c)| async move {…})`：闭包参数的生命周期会变成 HRTB，撞上 rustc 已知限制（#100013），报错却在调用方（`tokio::spawn`）一头雾水。
  - ⚠ **有意不同于旧 Python 版**：`tool_result` 事件的 `text` **不再截 500 字**（旧版在 `loop._run_tool_call` 里 `clip_output(text, 500)`）——Session 只搬真话，少显示是展示层的事（TUI 按 `TOOL_BODY_LINES` 截、CLI 只取首行）、少回传是工具自己配容量上限的事。
- **仓库转纯 Rust**：Python 实现（`src/pie/*.py` + `tests/*.py` + `pyproject.toml` + `uv.lock`）整体删除，`pie/` 的内容上提到仓库根（`src/`、`prompts/`、`bindings/`、`docs/`）。Python 版从此只是历史参照（`git show b188058^:src/pie/…`）。
- **新增 `pie setup` 子命令**（用户要求）：把 `~/.pie/` 下缺的默认件补齐 —— 默认配置文件 + 全局记忆种子（`prompts/memory.md`）。
  - **非交互**：Python 版那个 `setup` 是逐个问答模型/地址/key 的向导；这边只写默认值（默认值唯一来源就是 `Config::default()`），之后自己改。
  - **幂等、不覆盖**：已存在的文件原样保留（里面可能有用户自己的 key 与记忆），所以可以反复跑。两个助手函数 `config::ensure_config_file` / `config::ensure_global_memory_file` 都返回 `(路径, 是否新建)`，命令据此报「已创建 / 已存在」。
  - 位置：`run()` 里**早于** `Config::load` 与启动时那发记忆种子（配置缺失/坏掉正是它要修的场景；也保证 memory.md 的「已创建」是真的，不会被启动时的隐式种子抢先）；`-c` / `PIE_CONFIG_FILE` / `PIE_DIR` 照旧生效。
  - 回归：`ensure_config_file_writes_defaults_once_and_keeps_existing`（含父目录不存在要先建、写下来的默认值要能读回）与 `ensure_global_memory_reports_whether_it_created_the_file`。
- **删掉与 Python 逐字对拍的契约测试 + `fixtures/`**（用户要求）：`generated_specs_match_python` 及其辅助（`canonical` / `python_name` / `with_python_names`）与基准 `fixtures/python-tools.json` 一起移除，只留 `builtin_tool_names` 钉住注册名与顺序。代价：工具描述/参数再与 Python 分叉就没有自动拦网了。
- **修回 `prompts/system.md` 的大小写**：上次搬家把它改成了 `SYSTEM.md`，而代码是 `include_str!("../prompts/system.md")` —— macOS 大小写不敏感照样编过，**Linux/WSL 上会直接编译失败**。
- **参数命名统一 `cfg` → `config`**（用户点名）：拿 `Config` 当参数/局部变量时一律叫 `config`（含 `context.rs` 的 `ToolCompaction` / `SessionCompaction` 与测试里的 `let cfg = …`）；绑定内部从 `PyConfig` 取出的核心配置叫 `core_config`（免得与 Python 侧参数名 `config` 撞）。纯改名，无行为变化（core 166 例 + 绑定 27 例照旧）。
- **修掉绑定里过期的 `[exit=0]` 断言**：`test_turn_runs_tool_and_streams_events` 还按老协议断言成功命令的结果以 `[exit=0]` 开头，而协议早已改成「失败才给头」→ 现改成断言正文 `hi\n`（这条失败与本次改名无关，是上次改协议后漏改的）。

## 2026-09-22

- **`aturn` / `run` 新增 `stream: bool | None = None`**（用户要求：给外部嵌入方手动控制流式）：
  - **None（默认）= 原行为**（后端实现了 `stream()` 就走流式，否则 `complete()`）；`False` = 强制一次性 `complete()`（此时 `on_event` 不再收到 `reasoning_delta` / `content_delta`，其余事件不变）；`True` = 强制流式。
  - 后端**没有** `stream()` 时 `stream=True` 不报错，仍回退 `complete()`（嵌入方不用先探测后端能力）。
  - 实现只动一处：`_model_call(..., stream=...)` 的判据从 `inspect.isasyncgenfunction(backend.stream)` 改成 `can_stream and stream is not False`（file_id 失效后的那次重试同样带上该参数）。
  - 回归：新增 `tests/test_loop.py`（替身后端记录走的是 `stream` 还是 `complete`，覆盖三态 + 无 stream 后端回退 + `run()` 签名透传；`Config(api_key="", compaction=None, files_api=False)` 保证零网络、不碰 `~/.pie`）。

## 2026-09-21

- **输入框滚动条样式与 `#log` 统一**（用户提出：输入框的滚动条又宽又蓝，和 #log 的不是一个东西）：`build_css` 里那份 `scrollbar`（`scrollbar-size: 0 1` + 半透明灰轨道 + `muted` 滑块）以前只写在 `#log` / `#assistant-stream` 上，现在也写进 `#input`。
  - 机制：`TextArea` 是 `ScrollView`，它的 `ScrollBar` 子控件渲染时读的是**父控件**（即 `#input`）的 `scrollbar-*` 样式（`scrollbar.py` 的 `ScrollBar.render` 取 `self.parent.styles`）→ 不需要给滚动条控件单独写规则，写在哪一层都行。
  - 顺带把宽度从默认 2 cell 收成 1（文本框可用宽度 +1），轨道底色与 #log 完全一致（两边背景都是 `transparent`）。
  - 回归：`tests/test_tui.py::test_input_scrollbar_matches_log`（八个 `scrollbar-*` 属性逐项比 #log，#log 是基准）。

- **换行键多收一个 `Ctrl+Enter`**（用户提问：「输入框现在好像是 ctrl+enter 是换行？」）：换行 = `Shift+Enter` / `Ctrl+J` / `Ctrl+Enter`，`Enter` 一律提交。
  - 原行为：只认 `shift+enter` / `ctrl+j`；`ctrl+enter` 是**意外**能换行的——多数终端把 Ctrl+Enter 编码成 LF（= `Ctrl+J`），而支持修饰键上报的终端（kitty 键盘协议）会送来独立的 `ctrl+enter`，那种终端里它原来是个**死键**（不提交也不换行：`TextArea._on_key` 只管裸 `enter`）。现在两种来源都收，行为不再因终端而异。
  - 回归：`tests/test_tui.py::test_input_newline_keys`。

- **`read` 的容量上限截断不再落盘**（用户提出：「read 为什么自己要落盘？模型还没看到呢就落盘？」）：截断时改成只补一行 `[已截断：可用 offset=N 继续读]`。
  - 判据（已写进 `AGENTS.md`「谁该落盘」）：工具输出**不可再生** → 落盘 + `[工具输出全文已保存: path]` 指针（`shell` 的 stdout：进程结束就没了，副本是唯一取回途径）；**可再生** → 只报进度、不落盘（`read` 的文件还在原地，且自带 offset 分页，续读拿到的是完整内容）。
  - 原实现是「谁截断谁落盘」这条通用规则的无脑套用（截断发生在工具内部 → harness 看不到全文 → 只能自己落）。实测那份副本**没有任何消费者**：`extract_spill_path` 的唯一调用点被 `call.name == "shell"` gate 住（注释里的理由仍成立：read/edit/write 的结果文本可能含该格式的**字面量**）、`full_history()` 只按消息自身 `raw_path` 字段展开（read 从不设它）。
  - 顺带修掉一个隐蔽 bug：该副本不在 `referenced_raw_paths()`（manifest ∪ 消息 `raw_path`）里 → `pie context gc --delete` 把它当垃圾删掉，而消息里的指针还留着 → **死链**（实测 `collect_context_garbage()` 返回 `['tool-d90d26c1e5dd37cf.txt']`）。不落盘后此问题自然消失。
  - 影响面：`tools.read` 的 `omitted > 0` 分支（2 行）+ docstring；`shell` 一字未动（实测仍落盘 + 指针）；`tests/` 对 read 落盘的覆盖为 0。另：`_max_lines` / `_max_bytes` 的**默认值都是 None**（不设上限），要限得在 `[tools.read]` 里配。

## 2026-09-20

- **公共面收敛：每个模块声明 `__all__`（新增）/ 运行时属性改字段形式 / `ToolMessage.compact` 返回 bool** —— 三项都是为了让「对外契约」在类型检查器与 `import *` 两个层面都可见。
  - **`__all__`**：内部模块（`aio` / `cli` / `clipboard` / `files` / `input` / `textkit` / `theme` / `tui` / `__main__`）写 `__all__: list[str] = []`；公共模块（`config` / `context` / `llm` / `loop` / `session` / `tools`）列出真正对外的名字（**按用户要求划定**：TUI、主题、CLI 都不算对外 API——`pie` 对外就是命令行本身；`loop.CANCEL_TEXT` 虽是模块级常量但也不进公共面）。`pie/__init__.py` 的 `__all__`（31 个）事先就有，是唯一入口契约。实例：`from pie.aio import *` 以前会带出 `['Any','Coroutine','Generator','TypeVar','asyncio','close_asyncgens','contextlib','event_loop','gc','run']`（一半是依赖名），现在为空。**边界要知道**：`__all__` 只约束 `import *`，挡不住显式 `from pie.aio import run`（功能不失——console script `pie = pie.cli:main` 与内部显式 import 都不受影响）；实测（pyright 1.1.414 + ruff）`py.typed` 也只拦 `from pie import <未重导出名>`，拦不住 `from pie.internal import x`；`_` 前缀的静态拦截要 ruff 的 `SLF001`（成员访问）/ `PLC2701`（私有名 import，需 `--preview`）。所以内部模块改名 `_xxx`、或实现拆成独立发行包（物理隔离）是后续可选项。
  - **`Config` 的两个运行时属性 `config_file` / `auto_compact_threshold` 改成 dataclass 字段**（`field(default=None, repr=False, compare=False)`），配 `RUNTIME_ONLY_FIELDS`：`save()` 里从 `asdict` 摘掉、`load()` 里跳过——保留「不落盘、也不从配置文件读回」的原语义，同时消掉 Pyright 的 `reportAttributeAccessIssue`（动态属性对类型系统不可见）；`soft_limit()` / `session._persist_note()` 两处 `getattr` 兜底随之去掉。新增回归 `test_runtime_attrs_are_not_persisted`。
  - **`Message.content` 声明成联合类型**（`MultiMediaContent | str | None`，别名在 `context.py`）：`ImageMessage` 原来用带注解的赋值把 `content` 收窄成 `list|None`，触发 Pyright 的 `reportIncompatibleVariableOverride`（可变属性不协变，覆盖类型必须与基类完全一致）→ 基类放宽 + 子类去掉注解；连带把两处下游收窄点补上（`ToolMessage.compact` 里 `isinstance(content, str)`、`Session.full_history` 的兜底）。
  - **`ToolMessage.compact` 返回值 `int(0/1)` → `bool`**，调用点 `_compact_tools` 改成 `n += m.compact(...)`（bool 是 int 子类）：以前返回值被丢弃、计数是无条件 `n += 1` → `tools=N` 统计的是「扫过的条数」而不是「真正落盘的条数」（短输出不值得压也被算进去）。现在与 `_compact_turns` 的口径一致，`/compact` 与 `[context] 压缩节省…（tools=N）` 都准了。
  - 顺手：`textkit.py:157` 文档字符串里的 `` `\S+\s*` `` 是非法转义（每次 import 报 `SyntaxWarning`），写成 `` `\\S+\\s*` ``（`__doc__` 不变，`compileall -W error::SyntaxWarning` 已干净）。

- **公共入口改名（用户要求）：`loop.acomplete_turn` → `aturn`、`loop.run_agent` → `run`**（对外即 `pie.aturn(...)` / `pie.run(task, tools=/llm=/config=)`）。
  - 依据：`AGENTS.md` 目录树早就写着 `loop.py # 循环层：run_agent / aturn`——代码回到文档的名字；`aturn` 与 `Session.aturn` 同名同义（都是「跑一轮」，只是层级不同：模块函数收 `AgentMessage`，方法收用户串）。
  - `session.py` 内部由 `from .loop import acomplete_turn` 改为 `from . import loop` + `loop.aturn(...)`：模块限定调用，避免在 `Session.aturn` 方法体里出现同名调用看着像递归（解析到全局其实没问题，但读起来误导）。
  - `aio.run`（内部件，不在公共面）名字未动，所以 `run()` 体内是 `aio.run(aturn(...))`；`run()` 的 docstring 里注明了二者无关。
  - 验证：替身 LLM 实跑 `pie.run()` 与 `Session.turn()`（都返回最终答复）；`rg 'acomplete_turn|run_agent' src/` 无残留（docs 的历史条目保留旧名）；全套 78 例 + `self_check()` OK。

- **重试日志带上异常摘要；429 尊重 `Retry-After`**（用户报告：synthetic_rl 那边批量跑出一堆 `[retry] 流式请求失败`，无法归因——「是不是 pie 的 bug？」）：
  - `[retry]` 行改成 `[retry] <what>失败（<异常摘要>），Nd 后第 a/b 次重试`，摘要走新的 **`_exc_brief(exc)`**（`类型: 消息`，最多两层 `__cause__` —— SDK 的 `APIConnectionError: Connection error.` 真原因在 `__cause__` 里）；`_sleep_before_retry(attempt, what, exc)` 多收一个异常参数（两个调用点都传）。
  - 新增 **`_retry_after_seconds(exc)`**（读 `exc.response.headers["retry-after"]`，只认秒数形式）；**`_retry_delay(max_delay_seconds, exc=None)`** 优先用它、夹在 `[1.0, 60.0]`，没有才退回原来的随机退避。
  - 背景与结论：实测 53 次真调用（含 8 并发 + 10KB 大 prompt）**0 次重试**，所以那些重试是**间歇性**的（代理抖动 / 429 / 首包超时），不是 pie 的代码错误；`emitted` 那道闸保证重试不会重复内容。这次改动不改行为，只把「原因」打出来，并让限流退避变准。
  - 验证：`_retry_delay` 对 429+`Retry-After` 的四种取值（无头 / 5 / 0 / 100 / date 形式）逐个实测；`_exc_brief` 对嵌套异常输出两段；`_sleep_before_retry` 实打一行；全套 78 例 + `self_check()` OK。
  - 验证：全套 **78 例全过**（config 11 / session 5 / files 24 / clipboard 10 / theme 6 / aio 4 / tui 18）+ `self_check()` OK；另外脚本校验「每个 `__all__` 里的名字都真实存在」。

- **`aturn` 去掉 `user_turn` 参数**（用户指出「感觉没必要」——核实确实冗余）：它唯一的作用是 stderr 日志标签 `[t{user_turn}s{step}]`（仅 `cfg.verbose` 时）与 `tool_call` 事件的 `turn` 字段，而后者**没有任何消费方**（tui 的 `_append_event` 只读 name/arguments；cli 根本不传 `on_event`）。现在 loop 内部按 `sum(isinstance(m, UserMessage)) or 1` 派生（这行本来就在 `user_turn is None` 分支里）。
  - 与 `Session.turn_count` 的差异实测：**只**在同一次运行里 `/clear` 或 `/reset` 之后分叉（`turn_count` 连续、派生值从 1 重数）；而 `turn_count` **不落盘**（`__meta__` 里没有它），`Session.load()` 也是从 UserMessage 数重算（session.py:236）→ 重启后两者本来就一致，所以「连续编号」这点收益跨不过一次重启。
  - 保留：`tool_call` 事件的 `turn` 字段（对外事件 schema，嵌入方有用，值改用派生）、`Session.turn_count`（还喂 `pie -p --mode json` 的 `"turns"`，cli.py:328）。
  - 验证：替身 LLM 实跑——历史里 2 条 `UserMessage` → 事件 `(turn, step)=(2, 1)`、stderr `[t2s1] echo({"text": "hi"})`；单条 → `[t1s1]`；`rg user_turn src/ tests/` 无残留；全套 78 例 + `self_check()` OK。

- **`aturn` 的 `manifest: Path` 改成 `on_compact` 回调**（用户要求）：loop / context 不再认识「manifest 文件路径」这种实现细节，压缩事件（工具级 / 轮次级 / 会话级 + shell spill）统一经 **`on_compact` 回调**（类型就是 `Callable[[dict[str, Any]], None]`，与 `on_event` 同型；一开始起的别名 `CompactHook` 已按用户要求删掉）交给调用方，`None` = 不通知。CLI 侧由新增的 `Session._record_compact(entry)` 实现（内部仍是 `write_manifest`，**行为一字不变**：manifest 文件、`/stat` 计数、`pie context info/verify`、`full_history` 全照旧）；`Session.clear_window` 也改走同一回调。
  - 嵌入方收益：公共签名不再暴露磁盘路径；想观测压缩就直接接回调（RL 侧能知道「什么时候被压了、省了多少」）。与 `on_event` / `on_progress` 一样属于 loop → 调用方的**出站通知**。
  - ⚠️ 澄清一个易踩的点（本轮实测）：**不传 `on_compact` ≠ 不落盘**——三级压缩里的 `write_raw()` 都是无条件调用，正文照样写 `~/.pie/context/`；嵌入方要完全不碰 `~/.pie` 必须 `Config(compaction=None)`。
  - 同时**否决**了「把 `cancel_event` 也改成回调」：方向相反（`on_*` 是 loop → 调用方的通知；`cancel_event` 是调用方 → loop 的控制信号），且调用方需要「可等待 / 可立即唤醒」的语义——现在靠 `await cancel_event.wait()` 与请求 task 一起 `asyncio.wait(FIRST_COMPLETED)` 实现「真打断」；换成 `Callable[[], bool]` 只能轮询（延迟 + 白白调度）。`asyncio.Event` 是标准件，保持不变。
  - 验证：替身 LLM 实跑——触发压缩时 `on_compact` 收到 `{level: 1, kind: 'tool', tool: 'big', …}`；不传也不报错；`Session` 侧 manifest 文件与 `/stat` 段照常；`pie context info` 正常；全套 78 例 + `self_check()` OK。

- **参数改名 `cancel_event` → `cancel`**（用户提议、确认）：它是调用方 → loop 的**入站控制信号**（`asyncio.Event`，类型不变）。用户先提的 `cancelled` 被否——名字像布尔状态，而 `if cancelled:` 对非 None 的 Event **恒真**（能写出 bug 的命名）；且调用方是在它上调 `wait()` / `is_set()`，只有名词读得通（`cancel.wait()` ✅ / `cancelled.wait()` ❌）。改动只碰参数名：`aturn` / `Session.turn` / `Session.aturn` / `_wait_cancellable` / `_model_call` / `_tool_call` / `_run_tool_call` + tui 的调用点；`PieApp._cancel_event`（TUI 私有属性）未动。
  - 同时定下：**`on_event` 名字保留、暂不拆两路**（用户决定）。被否的候选与理由：`on_delta`（名不副实—— 6 种 `type` 里只有 reasoning/content/tool_progress 3 种是增量，`answer` 是回合终止信号）、`on_data`（与 `on_delta` 不成对照，且 IO 语境里 `on_data` 惯例指原始分片，反而更像增量那一路）、`on_recv`（socket 动词、未描述内容、暗示不存在的双向信道）。→ 命名原则记下：**名字要名词化，并且跟它的类型 / 调用方式读得通**。
  - 验证：取消语义实跑——① 飞行途中 `cancel.set()` → 返回 `用户手动终止`、历史末尾一致；② 进回合前已 set → 同样立即终止；③ 不传 `cancel` → 不可取消、照常返回；全套 78 例 + `self_check()` OK。

- **`termbg.py` 整并进 `theme.py`**（用户要求）：`theme.py` 现在既管主题数据、也管「探测终端背景」——`detect_dark_background` / `query_osc11` / `parse_osc11` / `parse_colorfgbg` + `_OSC11_RE`，只用标准库。依据：`theme.py` 的 `get_theme(name, dark=None)` **本来就在运行时调它**（「探测背景 → 选族变体」本属主题这件事），所以合并**零行为变化**。改动：`theme.py` 搬入 109 行、头部 docstring 改成「两类内容（展示数据 / 终端背景探测）」；`tui.py` 的 import 并进 `from .theme import Theme, build_css, detect_dark_background, get_theme`；`tests/test_theme.py` 的 `from pie.termbg import ...` 并进 `from pie.theme import ...`；`src/pie/termbg.py` 删除。
  - 同期评估并**否决**了「`textkit.py` 并进 `tui.py`」：会毁掉「textkit 只依赖 Rich、不 import Textual」这个性质（合并后 import `pie.tui` 就会执行 `install_cjk_wrap()` 的全局 monkeypatch），也推翻 AGENTS.md / MEMORY.md 里已定的「显示层文本处理独立成模块」约定，且 `textkit` 与 `tui` 在两份源码树里都已分叉、合并只会加重收敛成本。
  - 验证：`parse_osc11` / `parse_colorfgbg` / `detect_dark_background` / `get_theme` 行为不变（含族名 `dark=True` → `catppuccin-mocha`、`dark=False` → `catppuccin-latte`）；`rg termbg src/ tests/` 无残留；全套 78 例 + `self_check()` + `pie --help` OK。

- **`input.py` 整并进 `cli.py`；`config._prompt` 改用内置 `input()`**（用户要求）：`read_input`（prompt_toolkit 行编辑 + 非 TTY 回退）搬进 `cli.py`（它唯一的消费者就是交互式聊天循环），放在 `__version__` 之后带一段说明；`src/pie/input.py` 删除（模块 15 → **14**）。
  - `config._prompt`（首次运行向导：模型名 / 端点 URL / API key）不再经 `read_input` —— **答案都是 ASCII**，直接 `input()` 就够，也省得 `config.py`（配置层）去依赖行编辑层；`EOFError → 默认值` 的容错保留。中英退格截断那个坑（WSL/mintty）只影响聊天输入，由 `cli.read_input` 负责。
  - 验证：管道模拟首次运行向导（`printf 'my-model\nhttps://example.com/v1\nsk-test-123\n' | PIE_DIR=<tmp> python -c 'ensure_config()'`）→ 三项正确写入 config.toml；`rg 'pie\.input|from \.input' src/ tests/` 无残留；全套 78 例 + `self_check()` + `pie --help` OK。

- **`Session.compact` 的编排搬进 `context.compact`**（用户要求；函数名就叫 `compact`，不用 `compact_now`）：它本来只碰 `self.config` / `self.messages` / `self._record_compact`，是 `maybe_compact` 的**手动姊妹版**（同样是「agent + cfg + on_compact → 同形状统计 dict」）。`Session.compact` 留下做薄包装（公共 API 不变），`session.py` 从 26 行变 4 行。
  - 顺带消掉一处重复：两个驱动入口的统计空形状原本各写一份字面量 → 抽出 `context._empty_stats()` 共用。
  - 切分原则写进注释/文档：**纯编排 → context.py；改会话状态 → 留 Session**。所以同类的 `Session.clear_window`（会重建 messages、追加 windows、写 `~/.pie/windows/`）**不搬**。
  - mode 校验（`mode not in ("auto","tools","turns")`）**没搬**：它现在在 cli/tui 各写一遍，但那是 UI 层输入校验（tui 那条走红色错误提示，塞进 `skipped` 通道会丢样式）——保持本次为纯搬迁、零行为变化。
  - 调用点：`session.py` 用 `from . import context` + `context.compact(...)`（模块限定，避免在 `Session.compact` 方法体里出现同名调用）；依赖方向不变（session → context）。
  - 验证（压缩编排此前零测试覆盖，所以逐条实跑）：`tools` → `{tools:1, turns:0}` 1 条事件；`turns` → `{turns:1, tools:0}` 1 条；`auto` → 两条都有、2 条事件；`compaction=None` → `skipped`；`Session.compact("auto")` → manifest 落两条（level 1 tool + level 2 turn）、`/stat` 显示 `1 / 1 / 0`；全套 78 例 + `self_check()` OK。

- **`aturn` / `run` 新增 `max_steps` 与 `parallel_tools`（并给 `Config` 加 `parallel_tools = True`）**（用户要求，为 synthetic_rl 的接入补齐两个硬缺口）：
  - **`max_steps: int | None = None`**：限「最多问模型几次」。达到上限时不再调模型，把**历史里最后一段非空 assistant 文本**当最终答复返回，并推一个 `answer` 事件；**不额外追加消息** —— 所以历史末尾可能停在 tool 结果上（`assistant(tool_calls)` + 对应的 tool 消息是合法序列，下一条 user 接上也没问题）。之所以不追加，是为了让 `answer_turns` / `final_answer` 的口径与旧实现（synthetic_rl 的 `for _ in range(max_steps)` + `answers[-1]`）完全一致（追加会多出一条重复文本）。None = 不限（CLI 就是 None，行为零变化）。
  - **`parallel_tools: bool | None = None`**：同批 tool_calls 是否并发。**None（默认）= 跟随 `Config.parallel_tools`**（新字段，默认 `True` = 保持原行为）；`False` = 按模型返回顺序**串行**执行（`await` 逐个），给「工具改同一份可变状态」的嵌入方用（例：synthetic_rl 的工具都在改同一个 `S`，并行会竞态）。两条路径都按模型返回顺序回填 ToolMessage，所以 `_step_batches` / `keep_last_steps` / 压缩认定不受影响；串行时 `_cancel_tools` 的收尾逻辑与并行完全一致（每个后续工具因 cancel 已置位而立即返回 None）。
  - `run()` 同样透传这两个参数（`run(task, max_steps=..., parallel_tools=...)`）。
  - 验证（替身 backend，零网络）：`max_steps=None` + 两步替身 → 2 次调用、返回 `做完了`、历史末条 assistant；`max_steps=3` + 永不收工替身 → **恰好 3 次调用**、返回 `step3`、历史末条 tool、`answer` 事件 = `step3`；`max_steps=1` → 1 次调用（工具不跑）；三个 tool_call 一批（每个 sleep 0.15s）：`parallel_tools=True` → 耗时 0.16s、有重叠；`False` → 0.45s、无重叠、顺序 = 模型返回顺序；`None` + `cfg.parallel_tools=False` → 同样串行。`Config` 落盘/读回 `parallel_tools = false` 正常；全套 78 例 + `self_check()` OK。

## 2026-09-17

- **重试改成 pie 自己实现（不再用 openai SDK 自带的）；`max_retry_delay_seconds` 配置删除 → 常量**（用户要求：「手动实现 llm.py 里面的 retry 相关功能，不要使用 openai 自带的。相关可用参数：`max_retries`。移除 `max_retry_delay_seconds`，作为常量写进 llm.py」）。背景是上一轮查出 `max_retries=2` 实际会发 **6** 次请求（SDK 3 次 × pie 的 `stream_options` 回退又 3 次，`x-stainless-retry-count` 会归零）。
  - `llm.py` 新增模块级常量与纯函数（**当日随后被本条目末尾的「（后续）」改动取代：常量搬进 config.py、指数退避改成随机等待**）：**`RETRY_DELAY_SECONDS=1.0`**（首次重试等待，即原 `max_retry_delay_seconds` 的值）、`RETRY_MAX_DELAY_SECONDS=8.0`（单次封顶）、`DEFAULT_MAX_RETRIES=2`、`_RETRYABLE_STATUS={408,409,429}`、`_TRANSIENT_MODULES=(openai, httpx, httpx2, httpcore, httpcore2, ssl)`；**`_retryable(exc)`**（408/409/429/5xx 或有 status_code 之外、来自网络栈的传输异常才重试；其余 4xx 与 pie 自己的异常立刻抛）、**`_retry_delay(attempt)=1s×2^(n-1)` 封顶**。
  - `OpenAILLM`：`__init__` 存 `self.max_retries`（默认 `DEFAULT_MAX_RETRIES`，负数归一 0）并把 **`client_kwargs["max_retries"]` 硬置 0**（关掉 SDK 重试，跟 pie 那层叠加会翻倍）；新增 `_retry(factory, what)`（最多 `1+max_retries` 次，退避走 `_sleep_before_retry`，失败在 stderr 打一行 `[retry] …`），`complete()` / `list_models()` 改走它；`stream()` 把原来的 `while True` + 宽 catch 换成 **attempt 计数循环**：`emitted` 为真直接抛（吐过的内容不能重来），`with_usage` 且 **400** → 摘 `stream_options` 重来一次（continue，不计数不退避），否则 `_retryable` 才重试（并把上一轮残留的 `usage` 清掉）。
  - 行为变化（实测）：连接类失败 `max_retries=2` → **3 次**请求（1 + 2），退避 1s/2s；`max_retries=0` → 1 次；`stream_options` 摘参数不再被连接错误触发（只 400 触发）；流中途断线只在「还没吐过块」时重试。
  - 清理：`Config.max_retry_delay_seconds` 字段、CLI `--max-retry-delay-seconds`（含 `--help` 里那句「暂不生效」）、README 配置示例里的同名键一起删；`--max-retries` help 改成「只重试连接/超时/408/409/429/5xx」。旧配置里残留该键无害——`Config.load` 只挑 dataclass 认识的键。
  - **（后续，用户要求）退回并重定义等待策略**：恢复 `Config.max_retry_delay_seconds`（CLI `--max-retry-delay-seconds` 一并恢复），`OpenAILLM` 同名参数透传（session / loop / `pie files` 三个构造点都传），`_retry_delay(max_delay_seconds)` 改成 **`max(1.0, random.uniform(0, max_delay_seconds))`**（去掉指数退避；随机是为了避免一批请求同时撞回来，1.0 是下限 → 默认上限 1.0 时恒等 1s）；`DEFAULT_MAX_RETRIES` 与 `RETRY_MAX_DELAY_SECONDS`（改名 **`DEFAULT_MAX_RETRY_DELAY_SECONDS`**）两个常量从 llm.py **搬进 config.py**（`RETRY_DELAY_SECONDS` 删）。测试跟着改：`_FastRetry` 替身改成按 `llm._retry_delay`（不再是模块常量），新增「默认上限 → 恒 1s / 上限 8 → 落在 [1,8] 且确实在随机」断言。
  - **（后续 2，用户要求）`OpenAILLM` 不再带默认重试值**：`max_retries` / `max_retry_delay_seconds` 不传就是 **0**（组件层面默认不重试；应用里 session / loop / cli 三个构造点都显式传 `Config` 侧的值），并把 `DEFAULT_MAX_RETRIES` 常量整个去掉——`Config.max_retries` 回到字面量 `2`，config.py 只留 `DEFAULT_MAX_RETRY_DELAY_SECONDS = 1.0`（字段默认值）。测试：`test_sdk_retries_are_disabled` → `test_retry_defaults_and_sdk_disabled`（断言裸 `OpenAILLM` 两个字段都是 0 + `client_kwargs["max_retries"]==0`，`Config` 侧才是 2 / 1.0）。
  - 验证：新增 **`tests/test_llm.py`（11 例，零网络）**：判据分类、等待随机+1s 下限、`client_kwargs["max_retries"]==0`、`complete()` 重试/放弃/不重试硬错/`max_retries=0`、`stream()` 首块前重试、**吐过块不重试**、400 摘 `stream_options`（且无退避）、重试上限；跑真配置的流式冒烟（`deepseek-flash`，7 prompt + 1 completion tokens）正常；全套测试 **84/84** + `self_check()` OK。

- **出错盒显示异常链；`BOX_BODY_LINES` 100 → 24**（用户要求：先去问「遇到异常信息的时候，在 tui 里面可以显示多一点吗？」，看完第一版后说「移除 `_exc_hint`。BOX_BODY_LINES 设为 24」）。
  - 新增模块级纯函数 **`_error_body(exc)`** = 首行 `类名: 消息` + `↳` 异常链，接在 `_fail_turn`（回合失败）与 `!cmd` worker 兜底异常两处。动机：`APIConnectionError: Connection error.` 这种被 SDK 包过的报错只显示最外层等于没说——真原因（DNS / 连接 / TLS）在 `__cause__` 里（`raise APIConnectionError(request=request) from err`），用户据此看不出到底是哪一层、也无法判断「是不是我连接 API 出问题了」。
  - **`_exc_chain(exc)`**：走 `__cause__` / 未被抑制的 `__context__`（`raise ... from None` 不算真原因），每层带模块前缀（`httpx2.` / `openai.`，`builtins` / `__main__` 不加）以区分是谁抛的，压成单行（`APIStatusError` 的 `str()` 带多行 body），最多 `_EXC_CHAIN_MAX=4` 层，用 `id()` 去重（链成环也不转死）。
  - **按用户要求删掉 `_exc_hint`**：先写过一版按类名 / `status_code` 给「能照做的动作」（`APIConnectionError`→端点+DNS/代理、`APITimeoutError`→`timeout_seconds`、httpx `ReadError`/`RemoteProtocolError`→流中途断开、`401`/`429`/`400` 上下文超窗），用户看过之后要求移除 → 现在只留首行 + 链，**不解释、不提建议**（`_error_body` 也随之去掉 `cfg` 参数；若日后想恢复，判据本就不用 import openai）。
  - **`BOX_BODY_LINES` 100 → 24**（用户指定）：盒子模式的工具正文（read 大文件 / shell 长输出 / resume 回放）与 `_lean` 的失败正文块共用这一条截断规则，随之都变短。测试里两处「`line299` 不在显示里」的断言本来就绑着常量，实际已失效 → 改成 `line{BOX_BODY_LINES}` 那一行必须不在（否则 24 行时旧断言恒真）。
  - 验证：`tests/test_tui.py` **18/18**（新增/改名为 `test_error_box_shows_cause_chain`：首行、链、长度=2、无链时只剩首行、`from None` 不算、成环不转死，并真挂 `PieApp` 走 `_fail_turn` 后框选复制核对），`test_theme/config/session/files` 全过，`self_check()` OK；headless 渲染确认两行盒子形态正常。

## 2026-09-16

- **死代码清理（tui.py）**（用户问「有没有死代码」）：删了最近几轮重构留下的残留——
  - `MESSAGE_ROLES` 常量：上一轮把 `_box` 的分派改成白名单（`tool_call` / `tool_result`）后，全仓库代码零引用（只在 `_panel` 的 docstring 里被当文字提到）。现在 `role` 的合法取值直接写在两处分派里。
  - **手动 `!cmd` 的 120s 超时残留**：`started = time.monotonic()`（赋值未用）+ `timed_out`（恒 False）+ 注释掉的超时块 + `code = ... "timeout(120s)" if timed_out ...` 死分支 + 与代码不符的 docstring（还写着「保留 120s 超时」）全删——**行为不变**（那个分支本就永远走不到）；`import time` 随之成为未使用 import，一并删。
  - `_finish_turn(self, answer: str)` 的 `answer` 参数未使用（回合正文已由 `answer` 事件固化到 #log）→ 改成无参，`_run_turn` 里的 `answer` 局部变量也去掉。
  - 注释掉的旧代码：`# yield Header()` / `# yield Footer()`（compose 里）、`# compact = lines[3]…`（`_update_status`）、`# f" · [{len(self.session.windows)}]"`（`_update_meta`，docstring 里的「归档窗口数」一并修正）。
  - 保留不动的「看起来像死代码」：`on_text_area_changed(self, event)` 的 `event`（Textual 消息处理器签名，注解中还声明了触发消息类型）、`_slice_of_row` 的 `_end` 与几处 `for _, x` 的 `_`（故意的占位）、`_wide_text`（测试入口）、以及 vulture 报的框架钩子（`compose` / `on_mount` / `action_*` / `CSS` / `TITLE` / `run_tui` / `self.theme`）。
  - 验证：`vulture --min-confidence 60` 只剩上述误报；自写的 AST 扫描（模块级零引用 / 未用参数 / 赋值未用的局部）只剩占位符；headless 渲染快照与清理前**逐字节一致**（历史回放 × 盒子/简洁、手动 !cmd 三态、notify 盒）；另冒烟了「回合收尾链路」（`_run_turn` → `_finish_turn`）与其余测试文件 59/59 + `self_check()`。

- **tui 渲染：单一出口 `_notify` + 单一决策点 `_box`**（用户要求：把 boxed/lean 都藏进 `_box`，且值保留 `body / role / border_role / lean` 四个参数——title、icon、tool、summary、manual、code 都去掉）。原先「往 #log 写东西」散在 6 处（各自 `query_one("#log")`、各自决定写盒子还是简洁单行，`log` 还当参数层层传递）。
  - **`_box(palette, body, *, role="system", border_role="", lean=False) -> list[Panel | Padding]`**：`role` 兼做角色与工具。消息类（`MESSAGE_ROLES`）⇒ 文本盒，标题查 `ROLE_TITLES`（user→你、assistant→pie）；`tool_call` ⇒ 调用（body = `{"name", "arguments"}`）；**其余一律当工具名** ⇒ 该工具的结果（body = 正文）。图标/标题/边框/成败全从 role + body 推，不再靠参数传。
  - **`_notify(body, role="system", **kw)` = #log 的唯一写入口**（tui.py 里唯一的 `log.write`），`lean` 默认取 App 的开关；`_render_tool_call/_render_tool_result` 只负责组装 body 转交（不再接 log 参数）。
  - **盒子模式新增行数封顶**：工具正文超 `BOX_BODY_LINES`（100）行只显示前 N 行（标题标总行数 + 末尾一行 `...[已省略 K 行，共 M 行]...`）。原行为是「实时全量、只在 resume 回放时 head50/tail50」→ 统一成一条规则（`truncate` 参数随之删除，`_shell_result_box` 不再自己做 >200 行的 head/tail）。消息正文不截。
  - **（后续）lean 的失败正文块也统一到同一条截断规则**（用户要求）：**删除 `LEAN_DETAIL_HEAD` / `LEAN_DETAIL_TAIL`**，`_lean` 改成**只显示前 `BOX_BODY_LINES` 行** + **与 `_panel` 完全同一句** `...[已省略 K 行，共 M 行]...`（原先自留 head12/tail7、中间省略，与盒子模式两套规则）。
  - **两个参数推不出来的地方**（已向用户标明）：① **结果行摘要**（lean 下 `✓ read a.txt` 里的 `a.txt` 来自配对的 tool_call 参数，结果正文里没有）→ 放进 body：`{"content", "summary"}`，`_render_tool_result` 的 `summary=` 签名不变（测试与行为都保住）；② **手动 !cmd 的豁免**（不吃 lean / 成功框灰边框 / 取消补 `[用户手动终止]`）→ 拆到调用方：`_notify(..., lean=False)` + `border_role=MANUAL_SHELL_ROLE`（仅成功）+ 自行补 `[exit=code]` 头与取消说明。
  - **改成「两个自包含叶子 + 一个分派器」**（用户要求）：**`_lean(palette, body, *, role, border_role)`**（简洁单行）/ **`_panel(palette, body, *, role, border_role)`**（盒子）**参数与 body/role 语义完全一致**，**两者内部各自 inline 所需逻辑，不调任何中间小函数**——删掉 `_raw_panel` / `_tool_result_box` / `_cap_body` / `_tool_call_args` / `_tool_result_parts` / `_split_shell_exit` / `_shell_result_box` / `_tool_failed_role` / `_single_line` / `_oneline` / `_lean_line` / `_lean_detail` / `_lean_tool_result`。`_box` 缩成几行分派（lean 且工具活动 → `_lean`，否则 `[_panel]`），tui.py 净减 ~50 行。
  - **body 形式同步调整为「显示载荷」**：`tool_call` 的 body 从 `{"name", "arguments"}` 改为 `{"name", "text", "summary"}`（text = `_format_tool_args(args)`，App 渲染；摘要仍由 App 的 `_tool_summary` 按 `LEAN_SUMMARY_KEYS` 取）——于是两个叶子都不再需要碰工具参数结构；工具结果 body 不变（正文或 `{"content", "summary"}`）。
  - **代价（已在两处 docstring 里互相注明）**：成败判定 + `[exit=]` 头解析在 `_panel` 与 `_lean` 各有一份；要收敛的话要么提回一个小纯函数（就破坏了「叶子自包含」），要么让 App 先把结果解析成 `{text, status, code}`（那样叶子就只剩画）。
  - **再一次按用户要求收拢**：`_panel` 也返回 `list[Panel]`（以 `_box` 直接 `return _panel(...)`）；**工具名从 role 移到 body**——`role` 只剩消息类（system/user/assistant/error/cancelled）∪ `{tool_call, tool_result}`，`tool_call` body = `{"name", "arguments"}`、`tool_result` body = `{"name", "arguments", "content"}`（arguments = 配对那次调用的参数）；**摘要（read/write/edit→path、shell→command）改在 `_lean` 里从 `arguments` 推**，于是 App 侧的 `_format_tool_args` / `_tool_summary` 两个 helper 也删了——**工具参数的解析/展示全在渲染层**，App 只组装名字+参数+正文；`_render_tool_result(name, content, *, arguments=None)`。
  - 真 bug 一起修了：`_lean` 把 role 名（`error`）当成 lean 状态词传给 `palette.lean_mark`，而它只认 `ok/fail/cancelled`（未知静默退回 ok）——已加 status→词的小映射表。
  - 验证：headless 渲染快照与上一版**逐字节一致**（历史回放 × 盒子/简洁、手动 !cmd 三态、notify 盒），另用独立脚本复刻了原测试的 lean/盒子断言（单行、失败正文块、超长摘要压单行、首尾行截断、复制不带留白）全过；另抽查了摘要推导：dict 参数、JSON 串参数（历史）、断 JSON、空参数、消息盒全部符合预期；test_aio/config/files/session/theme **59/59** + `self_check()` OK。（后续：**test_tui / test_clipboard 已按新 API 更新完毕**——`_lean_line` / `_tool_result_box` / `title=` / `tool=` / `summary=` / `manual=` / `code=` 全部换成 `_lean` / `_panel` 的 body 形式，全部测试 **87/87 通过**。另：lean 失败正文块的首行前缀 **`→` → `↳` 是有意改动**（用户改的），上文“逐字节一致”仅指盒子/单行布局；测试与 MEMORY 已按新契约同步。）

- **手动 `!cmd` 改为「始终套盒子 + 默认灰边框」（不再吃简洁模式）**（用户要求，附运行截图）：简洁模式下 `!cmd` 原先跟 agent 工具活动一样压成单行（`✛ shell ls` / `✓ shell ls` + `→` 缩进输出块），用户希望它回到 box 且边框用默认灰。
  - `tui.py`：`_run_shell` / `_show_shell_result` 删掉 `self.lean` 分支，改走既有盒子 helper（命令行框 `✛ shell` / `$ cmd`，结果框 `✓ shell [0]` + 输出）；新增模块常量 **`MANUAL_SHELL_ROLE = "system"`**（= `role_border` 的兑底色、与命令反馈盒同色的「默认灰」）——!cmd 不是 agent 的工具调用，不占 `tool_call` 的橙棕身份色（输入框的 shell 模式边框已经是橙棕，两者分开）；执行失败仍染红（`error`）、被 /stop 终止仍低调灰（`cancelled`），标题里的状态图标 ✓/✗/■ 因而不受影响。
  - `_box()` / `_tool_result_box()` 新增可选 **`border_role`**（默认空 = 按 `role`）——唯一用途是把**边框色与状态图标解耦**：结果框的 role 仍按执行结果取（决定 ✓/✗/■），只把边框换成默认灰；没有它就只能改 role，而 `icon_system=""` 会把 ✓ 一起弄丢。顺带把 `!cmd` 输出末尾的换行 rstrip 掉（lean 那条路径本来就是，盒子底部不再多一行空白）。
  - 删除随之失效的 `_lean_shell_result()` / `LEAN_SHELL_HEAD` / `LEAN_SHELL_TAIL`（lean 侧只剩 `_lean_tool_result` 给 agent 工具用；!cmd 的截断额度改用 `_shell_result_box` 的 200 行 head/tail，比原来更宽）。
  - 验证：`tests/test_tui.py` 新增 `test_manual_shell_is_boxed_even_in_lean_mode`（lean 下命令行/结果框都是盒子、灰/红色按渲染后的 Strip segment 取色断言、✓/✗/■ 保留、agent 回合的 shell 结果仍是棕框）；真机 headless 跑 `!ls`（含失败用例 `ls /nope/nope` → `✗ shell [2]` 红框）；全套 74 例（test_tui 15/15）+ `self_check()` OK。

- **移除未使用的 `numpy` 依赖**（依赖精简审查）。`numpy` 声明在 `[project].dependencies` 里但**全仓库零引用**（src / tests / docs / README 全 grep 无 `import numpy` / `np.`；唯一匹配是 pyproject 自身与 `inp.text` 之类误报），也**不是任何包的传递依赖**（`uv tree` 里只有 pie 直接依赖它）。
  - `pyproject.toml` 删掉该行 → `uv lock` 29 → 27 包 → `uv sync` 卸载 numpy，`.venv` 体积 123M → 68M（numpy 29M + numpy.libs 27M）。
  - 验证：先做「numpy 被 `sys.meta_path` 阻断」下的导入/自测（`import pie` + `cli.self_check()` + test_session/files/theme/config 全通过），确认无隐藏动态导入；删后全套 73 例通过（test_aio 4 / test_session 5 / test_files 24 / test_theme 6 / test_config 10 / test_clipboard 10 / test_tui 14）。
  - 保留但**不要**再当成可精简项的两个「看起来没用到」的依赖：`pillow`（仅 `clipboard.py` 里 try-import，缺了就静默禁用剪贴板图片功能）与 `prompt_toolkit`（仅 `input.py` 里 try-import，缺失回退内置 `input()`）。两者都是**刻意的软依赖**，删了会让功能悄悄失效。（另：测试用到 `pygments`，靠 rich/textual 传递引入，未显式声明。）

## 2026-09-15

- **`pie files list --all`：列出云端上传件**（用户要求，接上条）。`pie files list` 只看本地（各会话 `__meta__.files`），云端那份没有任何可见手段（`gc --all` 只能删）。现在 `list --all` 反向：调 Files API `GET /files`（自动翻页）列出**本账号下全部**上传件，每条打印 id / 文件名 / 大小 / 上传时间 / 过期时间，并用本地会话记录标出「这条是哪个会话记的」（`会话=未记录` = 本地没有引用它，多半是别的工具留下的或本地记录已随会话删掉）；云端为空时说「服务端没有上传件（云端为空）」。同样支持 `-c/--config`。
  - `files.py`：抽出 `list_remote_files(client)`（`FileObject` → `{id, filename, bytes, created_at, expires_at}` 普通 dict，字段缺失给 None）+ `_remote_file_info()`；`purge_remote_files()` 改为复用它（先全部列出来、再逐个删，语义不变）。
  - `cli.py`：两个 `--all` 共用一个 `_files_api_call(config_file, note, work)`（建客户端 → `aio.run(work(client))` → 用完 close → 网络/鉴权异常转成一句人话），省掉两边各写一份；新增 `_local_file_index()`（`file_id` → 会话名）与 `_fmt_ts()`（空值/坏值都给 default，服务端字段可能是 null）。
  - 验证：`tests/test_files.py` 新增 5 例（`list_remote_files` 字段归一与缺字段不炸、`_fmt_ts` 容错、`list --all` 云端列表 + 会话标注 + 空云端、空 key 不建客户端）；真机：上传一个探针 → `pie files list --all` 打出 `file-api-… 76 B list-probe.png / 上传=… 过期=永久 会话=未记录` → `pie files gc --all` 删掉它；另实测带 `expires_after` 上传的文件在 `GET /files` 里确实带 `expires_at`（所以 pie 自己的上传会显示真过期日期）。全套 24/24。

- **`pie files gc --all`：调 Files API 清空云端上传件**（用户要求）。此前 `pie files gc` 只管本地副本，服务端那份只能等上传时带的 `expires_after`（默认 30 天）自行过期 —— 过期前想立刻收回（误传了敏感图、想换账号重传）没有手段。
  - `files.py` 新增 `purge_remote_files(client)`：`async for f in client.files.list()`（SDK 的 AsyncPaginator，自动翻页）→ 逐个 `await client.files.delete(f.id)`；**单个删除失败不中断**（记进返回的 `{file_id: 错误}` 表继续删下一个），返回 `(删除成功的文件信息列表, 失败表)`。
  - `cli.py`：`gc` 子命令加 `--all`（与 `--delete` 正交，可同时用：一个清本地、一个清云端）与 `-c/--config`（file_id 属于 API key，多套配置时要能指定用哪份）；`_purge_remote_files()` 用 `OpenAILLM(api_key/base_url/timeout/max_retries 取自配置)` 建客户端（`llm.py` 新增 `files_client()` 公开访问器，就是按事件循环缓存的 `_client()`），跑在 `aio.run` 里，用完 `client.close()`；**无 api_key 直接报错返回 1**，列不出文件（网络/鉴权）也返回 1 —— 清空失败要能被脚本发现，不能假装成功；有删除失败同样退出码 1。
  - 本地副本与 `__meta__.files` **不做修改**：旧 file_id 下次请求 400 → `loop._downgrade_file_blocks` 降级内联 + 重传，自愈链路本就存在（沙箱里没有可清理的会话记录，硬改会话文件风险更大）。
  - 验证：`tests/test_files.py` 新增 5 例（`purge_remote_files` 全删 / 单个失败继续；CLI 接线：走 `-c` 的 key、用完 close、空 key 不建客户端、有失败退出码 1、列出失败退出码 1 —— 全部 stub 掉 LLM 与 purge，**不碰网络**）；真机 `pie files gc --all` 在远端为空时输出「已删除 0 个」退出 0；全套 19/19、`for t in tests/test_*.py` 全绿。
  - ⚠️ 踩坑（值得记）：`Config()` 的 `api_key` 默认值是**本部署的真实 key**（`config.DEFAULT_API_KEY`），所以「配置里没写 api_key」≠ 空 key；写测试时若只 stub 一半，`--all` 会**真的**去删线上文件 —— 测试必须把 `cli.OpenAILLM` 与 `cli.purge_remote_files` 一起换掉，并用显式 `api_key = ""` 构造「无 key」场景。

- **修 `pie -p 你好` 收尾时那段 `RuntimeError: generator didn't stop after athrow()` 噪音**（用户报告）：新模块 **`aio.py`**（`run()` / `close_asyncgens()` / `event_loop()`），把 CLI 所有同步入口的 `asyncio.run` 换成 `aio.run`（`session.turn` / `loop.run_agent` / `tools.dispatch` / cli 的两处 `fetch_models`），`run_tui` 也改为自建循环（`App.run(loop=…)`）以便退出前收尾。
  根因：openai 的流式响应读到 SSE `[DONE]` 就**就地 break**，httpx2/httpcore2 那串「响应字节流」异步生成器（`AsyncStream.__stream__` → `SSEDecoder.aiter_bytes` → `Response.aiter_bytes`/`aiter_raw` → `PoolByteStream.__aiter__` → `HTTP11ConnectionByteStream.__aiter__` → `safe_async_iterate` → `_receive_response_body`）会一直挂起在 yield 上；`asyncio.run` 收尾的 `loop.shutdown_asyncgens()` 按 `loop._asyncgens`（WeakSet，顺序随地址漂移）**一次性** aclose 它们，一旦「内层先关」httpcore2 的 `safe_async_iterate` 就抛这个 RuntimeError，被默认异常处理器打成一大段 Traceback（连接其实早已正确释放，纯噪音）。
  修法：收尾前自己关一遍——分多轮、每轮先摘空集合再逐个 `aclose()`、单个失败留给下一轮（实测 2 轮清空），与顺序无关；长驻循环（TUI）里这些生成器本来是 GC 逐个回收关闭的，所以只有一次性 `asyncio.run` 会犯。
  验证：`pie -p 你好` ×6 次 stderr 全空（修前必现）；带工具的多步任务、TUI（pty 驱动）一整轮 + `/stop` 取消再退出，均无 Traceback / 无 asyncgen 噪音；`tests/` 44/44。

- **latte 代码块高亮主题改为 `solarized-light`**（接上条；**用户手改** `CATPPUCCIN_LATTE.code_theme`，由 `friendly`（底 `#f0f0f0`）换成 `solarized-light`（底 `#fdf6e3`））：同步更新 `theme.py` 注释、`tests/test_tui.py::test_markdown_code_styles`（浅色变体的 fence 底色期望改为**从 `palette.code_theme` 派生**，不再写死 `#f0f0f0`——以后再换高亮主题不必改测试）以及本文件 / `MEMORY.md` 里已过时的 `friendly` 描述。全套 44/44。

- **浅色变体的代码块高亮主题也换掉**（接上条；用户问「Rich 的 code_block 默认 theme 是啥」（答：pygments `monokai`，`#272822` 底）→ 同意换）：palette 新增字段 `code_theme`（pygments 主题名），`tui._box()` 渲染 assistant Markdown 时传 `Markdown(code_theme=palette.code_theme)`：mocha = `monokai`（= Rich 默认，等于不动）、latte = **`friendly`**（底 `#f0f0f0`，替掉 `#272822` 黑块）。顺带把 `Theme.markdown_styles()` 改成**原样使用** `markdown_code`（不再自动拼 `bold`，否则用户写的 `"bold cyan"` 会变成 `"bold bold cyan"`）——latte 的 `markdown_code` 由**用户手改**为 `"bold cyan"`（去底色、只留青色粗体字）。
  验证：`tests/test_theme.py::test_code_theme_follows_variant`（深变体高亮背景亮度 < 0.3、浅变体 > 0.7）+ `tests/test_tui.py::test_markdown_code_styles`（真机：mocha 代码块底 `#272822` / latte `#f0f0f0`，且 latte 的 `markdown.code` 无背景）；全套 44/44。

- **浅色变体最小 Markdown 覆盖**（接上条回退；用户：「对 CATPPUCCIN_LATTE 使用最小改法」）：只给 `catppuccin-latte` 覆盖代码样式两键（`markdown.code` / `markdown.code_block` → `#4c4f69 on #e6e9ef`），把 Rich 默认的硬编码黑底换成浅灰；其余 markdown.* 保持 Rich 默认（ANSI 具名色，由终端自行映射），**深色变体不注入**。实现：palette 字段 `markdown_code`（空串 = 不覆盖）+ `Theme.markdown_styles()`；`PieApp.on_mount` 非空时 `console.push_theme(RichTheme(..., inherit=True))`。注意：**带语言标注的代码块（fence）底色来自 `Syntax(..., theme="monokai")` 的 token 自带背景（`#272822`），本覆盖治不到它**（要治得另设 `Markdown(code_theme=...)`）。验证：`tests/test_theme.py::test_markdown_styles_are_minimal` + `tests/test_tui.py::test_markdown_code_styles`（mocha → `black`；latte → `#e6e9ef`）；全套 43/43。

- **按用户要求回退 Markdown 主题化**（接上面两条，用户指令「恢复一下 CATPPUCCIN_MOCHA 之前的配色」→ 选「只恢复 Markdown 渲染」）：把 Markdown 渲染交回 Rich 默认（黑底青行内代码、品红标题、青表格线、亮蓝链接），删除 `Theme.rich_styles()` 与 `code_bg`/`code_fg`/`code_theme` 字段、`PieApp.on_mount` 的 `console.push_theme(...)`、`_box()` 的 `code_theme=` 参数。**保留**本轮新增的主题族 + 终端背景探测（`catppuccin` 族 / `termbg` / latte 变体）；用户配置固定为 `theme = "catppuccin-mocha"`。测试：删 `test_rich_styles_follow_palette` / `test_code_block_theme_follows_variant`，`test_markdown_styles_come_from_theme` 改为 `test_markdown_uses_rich_defaults`（断言 Rich 默认未被覆盖）；全套 42/42。

- **代码块（围栏）高亮主题随变体（抹掉浅色模式下的黑色代码块）**（用户截图：「浅色模式下这些块的背景还是太深」）：fence 不走 `rich_styles`，而是 Rich 的 `Syntax(..., theme=...)`，高亮 token **自带背景色**、会盖过 `markdown.code_block` 样式；`Markdown` 默认 `code_theme="monokai"`（背景 `#272822` 近黑）。新增 palette 字段 **`code_theme`**（mocha = `monokai`、latte = `friendly`，背景 `#f0f0f0`），`tui._box()` 渲染 assistant Markdown 时传 `Markdown(..., code_theme=palette.code_theme)`。验证：探针 latte 下 fence 背景 `#f0f0f0`、mocha 下 `#272822`；新增 `tests/test_theme.py::test_code_block_theme_follows_variant`（高亮主题背景亮度：深变体 < 0.3、浅变体 > 0.7）+ `tests/test_tui.py` 的 fence 渲染断言（浅色变体下背景 RGB 均 > 180）；全套 44/44。
- **一套主题适配深色/浅色终端：主题族 + 终端背景探测**（用户提议「可以一套主题适应深色终端和浅色终端吗」）：palette 原本只有深色设计，浅色终端下要么无色可用、要么颜色不可读（前面两轮一直在为此做妥协）。现在改为**主题族**：
  - 新模块 `termbg.py`：`detect_dark_background()`（lru_cache，进程内只探一次）= **OSC 11 查询 → COLORFGBG → None**。OSC 11 直接读写 `/dev/tty`（不碰 stdin/stdout，临时关规范模式/回显、0.2s 超时、读完恢复），所以管道的 shell 里也能用；纯函数 `parse_osc11`（认 `rgb:`/`rgba:` 的 2/4 位分量，按 sRGB 加权亮度 < 0.5 判深色）与 `parse_colorfgbg`（背景索引 < 8 为深色）。
  - `theme.py`：新增浅色变体 **`CATPPUCCIN_LATTE`**（catppuccin 官方 latte 色；图标提为 `_SHARED_ICONS` 两个变体共用）；`THEME_FAMILIES = {"catppuccin": (MOCHA, LATTE)}`；`get_theme(name, dark=None)` —— 族名按 `dark`/探测选变体（探测不到按深色），具体变体名固定；`DEFAULT_THEME_NAME = "catppuccin"`。
  - `Theme.rich_styles()` 相应改为**用 palette 的前景色**（标题/链接 = accent、引用/列表/表格线 = muted、代码 = `code_fg on code_bg`）——palette 现在与终端匹配，可以放心上色，之前「非代码元素一律无色」的妥协不再需要。
  - `tui.py`：`PieApp.__init__` 探测一次（`self.dark_bg`）→ 选 palette；`on_mount` 据此选 Textual 主题 `ansi-dark`/`ansi-light`（两者 background 都是 ansi_default → 仍透明）。`Config.theme` 默认改为族名；**用户配置也已由 `catppuccin-mocha` 改为 `catppuccin`**（否则仍是固定深色）。
  - 验证：新增 `tests/test_theme.py`（5 例：OSC 11 解析 / COLORFGBG 解析 / 族选择 / 变体差异 / rich_styles 跟随 palette）；`tests/test_tui.py` 的 markdown 用例改为断言样式来自 palette 且不含 ANSI 具名色（`_dummy_session` 固定 `catppuccin-mocha`，不让测试依赖环境探测）；全套 43/43；探针：`theme="catppuccin"` 在本机（COLORFGBG=0;15）→ palette `catppuccin-latte` + Textual `ansi-light`。

- **Markdown 样式全面收进主题（终结 Rich 默认的 ANSI 具名色）**（同日后续，接上一条）：上一条只接管了**自带底色**的行内代码/代码块，标题/引用/列表/表格/链接仍走 Rich 默认：`markdown.h2 = underline magenta`、`h3 = bold magenta`、`h4 = italic magenta`、`block_quote = magenta`、`list / item.number / table.border = cyan`、`table.header = not bold cyan`、`link = bright_blue`——用户截图里 `## 验证` 呈品红下划线即此。
  - 原则：**只有自带底色的元素指定颜色**（用 palette 的 `code_fg on code_bg`）；其余元素**只给 text-style、不指定前景色**（h1/h2 = bold underline、h3-h6 = bold、link = underline、table.header = bold、引用/列表/表格线 = none）——随终端默认前景走。理由：palette 的前景色是给深色背景设计的，直接搬到浅色终端上会不可读（比 ANSI 具名色更糟）；不加色则深浅终端都稳。
  - 验证：`tests/test_tui.py::test_markdown_styles_come_from_theme`（改名并扩展：断言除 code/code_block 外的样式串不含 cyan/magenta/blue，h2 == "bold underline"，真机渲染后 `markdown.h2` 无背景色），`uv run python tests/test_tui.py` 11/11；探针逆推：h2/引用/列表/表格均 `color=None`，仅行内代码 `#cdd6f4 on #313244`。

- **Markdown 行内代码/代码块配色修复**（用户截图报告）：根因不在 Textual 主题，而在 **RichLog 用 `App.console` 渲染，而该 console 从未设过 theme** → Rich 的 `DEFAULT_STYLES` 生效（`markdown.code = bold cyan on black`、`markdown.code_block = cyan on black`），行内代码/代码块被画成**黑底 + 终端 ANSI 青**。深色终端下尚可，浅色终端把 ANSI 青映射成暗青后对比度极低。推论：此前 `theme.py` 的 palette 对正文 Markdown 颜色**一直没有影响**（RichLog 内容不走 Textual CSS）。
  - 修法：`Theme.rich_styles()` 返回 `{"markdown.code": "bold <fg> on <bg>", "markdown.code_block": "<fg> on <bg>"}`（新增 palette 字段 `code_bg` / `code_fg`，catppuccin-mocha 取 surface1 `#313244` / text `#cdd6f4`），`PieApp.on_mount` 用 `self.console.push_theme(RichTheme(..., inherit=True))` 注入。只覆盖这两个**自带底色**的元素——标题/引用/链接/表格没有自设背景，保留 Rich 默认的 ANSI 具名色（交给终端按明暗自行适配最稳）；若给它们填 palette 的浅色 hex，反而会在浅色终端上不可读。
  - 验证：新增 `tests/test_tui.py::test_markdown_inline_code_uses_palette`（console 主题 + 真机 RichLog 渲染出的行内代码 segment 的 bg/fg == palette 值），`uv run python tests/test_tui.py` 11/11，全套 38/38。
  - 备注：代码块（fence）本体走 Rich 的 `Syntax(code, theme="monokai")`，span 自带 monokai 底色（`#272822`）+ 亮色字（深底浅字，浅色终端下也可读），故未动；`markdown.code_block` 的覆盖只在语法高亮失效时兜底。

- **图片改走 Files API：上传一次拿 `file_id`，历史里只留 `file` 块**（用户提议，依据 [Files API 文档](https://api-docs.deepseek.com/guides/files_api/)）。起因：`read` 到的图原先一律内联 base64，而那条 ImageMessage 会留在历史里 → **同一张图每轮请求重发**（3 MB 图 ≈ 4 MiB body/轮），且受 inline 的「单图 32 MiB / body 48 MiB」限制。
  - **实测先确认了三件事**：① `{"type":"file","file_id":…}` 确实让 deepseek-flash 看到图；② **prompt_tokens 与内联完全一致**（计费按尺寸、单图 ≤1024）→ 换法省的是**请求体/重复传输/上限**，不是钱；③ 同一张图上传两次得到**两个不同 file_id**（服务端不去重）→ “不重传”只能靠本地记录，这也给下面“按会话记”补了硬理由。
  - 新模块 `files.py`：`hash_id = img-<sha256[:16]>`（形状对齐 context 的 `turn-<hash>`）；本地内容寻址副本 `~/.pie/files/<hash_id><ext>`；**先落副本、再从副本上传**（不变量：服务端那份 == 本地这份）；`ImageStore.ensure()` 命中（同 hash + 同 `base_url`/`key_fp` + 未过期）就用旧 id，否则上传并**就地写入 `Session.files`**。
  - **记录放每会话的 `__meta__.files`，不建全局缓存**（用户提议）：`Session.save()` 本来就是全量重写，加一个字段零成本，于是 last-wins/墓碑/跨进程追加/去重压缩**全部消失**——“重传、换 key、失效”只是内存 dict 就地覆盖。代价：跨会话不复用（会重传一次）、`pie -p` 一次性模式没有 `__meta__`（同一次运行内仍去重）。
  - 回退与自愈：上传失败 / 模型不支持 `file` 块 / `files_api=false` → **静默回退内联 base64**（行为与从前一致）；请求报 `400 … file_ids do not exist or are not created under your account` → `_downgrade_file_blocks()` 把历史里的 file 块**就地降级成内联**（字节从本地副本取）并重试一次（`is_stale_file_error` 认这个错）。
  - 配置：`files_api = true`、`files_ttl_days = 30`（上传时带 `expires_after`，走 `extra_body`；0 = 永久）；`Config.tool_defaults()` 派生 `read._max_image_bytes`（内联 32 MiB ↔ Files API 64 MiB），loop 改用它而不是裸 `cfg.tools`。
  - 顺手修一个独立问题：**图片 token 估算原先是 `min(12000, 800 + base64长度/256)`**——服务端规则是**单图 ≤1024**，大图被估成 1.2 万（上下文虚高、提前触发压缩）→ 现在封顶 1024（`context.IMAGE_TOKENS_MAX`），file 块也按同一上界估。
  - CLI：`pie files list [--all]`（各会话记的图 / `--all` = 调 Files API 列云端全部上传件）/ `pie files gc [--delete] [--all]`（本地副本是无状态扫描回收：副本**跨会话共享**，所以删会话不会自动删副本；服务端那份默认由 `expires_after` 过期，`--all` 才主动清空）。
  - 验证：新增 `tests/test_files.py`（12 例：hash/幂等落盘/上传一次再复用/换 key·端点·过期·主动失效→重传/失败返回 None 且不写记录/关闭时不落副本/`is_stale_file_error`/parts 优先 file 块与回退 inline/降级重写历史/`gc` 只删未引用），`pytest tests/` 37/37；真机端到端：`pie -p "看 half.png 说颜色"` 后服务端多一个 `img-85fbd97740797558.png`（证明是**从本地副本上传**）、`~/.pie/files/` 出现副本、同一会话 resume 后再读同一张图**服务端文件数不变**（命中记录不重传）；另用裸 API 对拍 file 块与内联 base64 两种编码，回答一致（排除“传图变形”）。

- **Session 字段改名：`.file` → `.path`、`.fs` → `.windows`**（用户提出这三个名字容易混）。起因是准备加第三个字段 `.files`（图片 id 表），三个名字挤在一起时 `.file` / `.fs` / `.files` 完全分不清。改成按语义命名：
  - `Session.path` = 会话 JSONL 文件自身的路径（原先叫 `file`，最容易和新增的 `files` 撞）；
  - `Session.windows` = `/clear` 归档的历史窗口块列表（原先叫 `fs`，而这个缩写同时被用作压缩管道里的形参名）；顺带把 `context.py` 里 `compact(session=..., fs=)` / `maybe_compact(fs=)` / `_compact_session(..., fs)` 的形参一并改名 `windows`。现在属性名与目录名（`context.WINDOWS_DIR = ~/.pie/windows`）一致。
  - **持久化也改名但不迁移用户文件**：`__meta__` 现在写 `"windows"`，读时 `data.get("windows") or data.get("fs")` → 旧会话直接可用，不重写、不报错。
  - 顺手把两处提示文案里的黑话去掉：「已切换新窗口（归档 N 个历史窗口块，文件在 ~/.pie/windows/）」。
  - 验证：新增 `tests/test_session.py`（4 例：save 写 `windows` 键 + 置 `path` / load 还原 `path`+`windows` / **旧 `fs` 键兼容读** / `/stat` 的「会话文件」行走 `path`），`uv run python tests/test_session.py` 4/4、`pytest tests/` 24/24；`pie -p "..." --mode json` 端到端吐出的 `session` 路径正常。
  - 陷阱记录：`Session` 是 dataclass，机械替换 `self.file`/`session.file` **漏掉了字段声明 `file: Path | None = None` 与 `Session.new` 里的 `file=file` 构造参数** → 表现为「`save()` 后才凭空出现 `self.path`」（写路径时不再是 dataclass 字段）。改名这类事必须把“字段声明 + 构造调用 + 形参”一起扫，不能只替 `self.x`/`obj.x`。

- **配置改名 + 上下文预算算对：`max_seq_len` → `context_window`、`max_tokens` → `reserved_tokens`、压缩水位比例移进 `[compaction]`**。起因是用户会话撞了 400：`This model's maximum context length is 1048576 tokens. However, you requested 1049513 tokens (793513 in the messages, 256000 in the completion)`——**只超 937 个 token**，但整个回合被打断。查下去发现 pie 对「上下文」的理解和服务端不一致：
  - **服务端预检是 `输入 tokens + max_tokens ≤ 窗口`**：`max_tokens` 是「最坏情况下给输出留的位置」而不是已生成量，所以**可用输入预算 = 窗口 − max_tokens**。而 pie 的软阈值是 `max_seq_len × 0.8 = 1,024,000`（还建立在 `max_seq_len = 1,280,000` 这个比真实窗口 1,048,576 更大的假设上）→ 793,513 的输入判定为「还早，不压」→ 带着 256,000 的预留发出去 → 400。
  - 改名（用户指定）：`Config.max_tokens` → **`reserved_tokens`**（语义从“单次生成上限”纠正为“为输出预留”）；`Config.max_seq_len` → **`context_window`**；`context_soft_ratio` / `context_target_ratio` 从 Config 顶层移入 `CompactionConfig`，改名 **`soft_ratio` / `target_ratio`**。
  - **语义修正**：两个比例现在相对 `context_window - reserved_tokens`（新增 `Config.context_budget()`），不是整个窗口。`target_limit()` 也随之简化——以前是 `soft × target/soft` 的间接换算，现在同一份预算上各自乘比例。
  - `Session.usage_report()` 的分母改成 `context_budget()`（并多一行写明「输入预算 = 窗口 − 输出预留」）；system prompt 的「当前模型最大上下文长度」也改成「窗口 / 预留 / 可用输入预算」三件套（`config._context_line()`）。
  - 迁移：`Config.load` 把旧键 `max_tokens`/`max_seq_len` 接到新键上，旧顶层 `context_*_ratio` 接进 `[compaction]`（新键优先，同名并存时不被覆盖）；CLI `--max-tokens` 保留为 `--reserved-tokens` 的别名（`dest=reserved_tokens`）。顺手修一个往返 bug：TOML 没 null，`reserved_tokens = None`（不发送 max_tokens）以前会被 `_toml_dump` 跳过、重启后静默回落到 256000 → 现在 `save()` 写成 `"auto"`（`load` 认它）。
  - 用户配置已重写为新键名，并把 `context_window` 从 1,280,000 校正为**实测值 1,048,576**（备份在 `/tmp/config.toml.bak`）。实测值来源：`GET /models` 不返回 context_length，只有超限报错里带。
  - 验证：新增 `tests/test_config.py`（10 例：预算公式 / 比例相对预算 / 阈值覆盖 / auto 语义 / 旧键迁移（含无 `[compaction]` 段的旧比例）/ 新键优先 / save-load 往返 / **真实窗口回归（793,513 ≥ 软阈值）** / usage_report 分母），`uv run python tests/test_config.py` 10/10、`pytest tests/` 20/20；真实配置实测：窗口 1,048,576 − 预留 256,000 = 预算 792,576，软阈值 634,060（80%）、目标 435,916（55%）——上次那枪 793,513 现在会触发压缩。

- **简洁模式（`[tui] lean = true`）的工具行：状态标记挪到行首、删掉自定义 renderable `_LeanLine`**。起因是用户反映工具调用/结果单行一路顶到日志区左右边缘，与下面带盒子的回复（正文内缩「边框 1 + 内边距 1」= 2 列）不齐。推演后发现**留白和「标记放哪」是同一个问题**：
  - `_LeanLine`（83 行的类：自定义 `__rich_measure__`/`__rich_console__`，按可用宽度先截摘要、再把 ✅/❌ 贴到行尾，还用 `set_cell_size` 手算省略号）的全部存在理由，就是 docstring 里那句「Text 只能整行截断，超长命令会把**行尾**的 ✅/❌ 一并截掉」。把状态标记放到**行首**后，`Text` 的右截断天然保住它 → **整个类可以删**（连带 `Measurement`/`set_cell_size` 两个 import 与 `LEAN_RIGHT_MARGIN`）。实测：`Text(no_wrap=True, overflow="ellipsis")` 在任意宽度下恒 1 行、行首标记恒保留、`…` 也是白送的。
  - 但 **`_single_line()` 必须保留**，只是服务对象从 `_LeanLine` 变成 `Text`：`no_wrap` 只管「不按空白回绕」，真换行（heredoc / 换行串联的 `&&`）仍强制断行；tab 会被 Rich 按制表位展开、而 `cell_len` 只算 1 格 → 撑破宽度。实测两者都复现。
  - **留白**：不用 Panel（实测 `Panel(_LeanLine, box=SIMPLE, padding=(0,1))` 恒产 **3 行**，上下各多一行空白；用 `Box("")` 造无边框 Box 直接抛 `ValueError`；且 `child_width = width - 2` 写死按边框算，语义是「边框里的内边距」）——用 `rich.padding.Padding`（就是「无边框 Panel」，`Padding.indent()` 本来就干这个）。
  - **不再写魔法 2**：`#log` 的 CSS padding（=1）与这件事无关（工具行与盒子共享同一内容区，改它不破坏对齐）；真正要对齐的是**盒内正文**的列偏移 = Panel 边框 + 内边距。所以把盒子几何抽成 `_BOX_BORDER = 1` / `_BOX_PADDING = (0, 1)`，`BOX_INSET = _BOX_BORDER + _BOX_PADDING[1]`，`_box()` 与 `_render_assistant_stream()` 都改用 `_BOX_PADDING`，工具行/续行块用 `BOX_INSET`——以后改盒子内边距，工具行自动跟着走。
  - 于是 `_lean_line() -> Padding(Text, (0, BOX_INSET))`（约 12 行）；`_lean_detail` 也改成「块内缩进留在文本里 + 外面套同一个 Padding」，首行 `→` 正好落在工具行图标的下一列。附带修好一个真 bug：`_copy_source` 现在会剥掉 `Padding`（源文本 = 里面真正的内容），lean 行从「按显示行拼接」的回退升级成「按源文本切」——之前工具行带 2 列留白而回退只去 1 个前导空格，**框选复制每行会多 1 个空格**，现在逐字节干净。
  - 代价（有意为之）：结果行的图标改成「执行结果」本身（✅/❌/⏹），不再用工具身份图标（`↳`/`$`）——见下一条（两处由此合并成一套字形）。
  - 验证：`tests/test_tui.py` 的 `test_lean_tool_lines_are_padded` 重写为断言「标记在行首 / 正文列 == 盒内正文列（`BOX_INSET`）/ 无边框字符 / 超长行单行且行首标记保留 / 窄宽（24 列）下标记不丢 / 框选复制不带留白」，10/10 通过；`self_check()` OK。
- **「执行结果」字形统一：`icon_ok` / `icon_error` / `icon_cancelled`（合并 lean 标记与结果框图标）**：上一步把 ✅/❌/⏹ 收进 Theme 时先落地为 `icon_lean_*`，但随即发现它们与既有的 `icon_tool_result`(↳) / `icon_error`(✗) 是**同一件事**——都在回答「这次执行结果如何」——于是合并成三个字段：
  - `icon_lean_ok` + `icon_tool_result` → **`icon_ok`**（✅）；`icon_lean_fail` + `icon_error` → **`icon_error`**（❌，原来是 ✗）；`icon_lean_cancelled` → **`icon_cancelled`**（⏹）。取舍：`icon_error` 保名换字形（✅/❌/⏹ 成一套，盒子模式下 `✅ read` 与 `❌ read` 也成对；想回 ✗ 改 theme 一行）。
  - `role_icon`：`tool_result → icon_ok`、`error → icon_error`，新增 **`cancelled → icon_cancelled`**（`role_border("cancelled")` = system 灰）。于是盒子里 `↳ read` 变成 `✅ read`、失败的变成 `❌ read`，而 `_tool_result_box` **必须按 role 取图标**（原先是 `tool_icon(tool, result=True)`，那条路在合并后会把失败的也画成 ✅）。
  - `tool_icon(name)` 去掉 `result=`（只剩**调用**形态）；结果框走新 accessor **`result_icon(role, name)`**（按 role 取状态字形，`tool_result_icons` 仍可 opt-in 覆盖）。`lean_mark(status)` 改成映射到同三个字段。
  - 顺手补一个真缺口：**`_tool_failed_role` 现在识别 `/stop` 取消**（内容 = `CANCEL_TEXT`）→ role `cancelled`（以前落回 `tool_result`，合并后会画成 ✅；shell 侧的 `[exit=cancelled]` 也从 `system` 改为 `cancelled`，两模式对取消的处理终于一致：低调灰 + ⏹）。
  - 另：接手时 `theme.py` 里 `icon_tool_result="✓"` 少了个逗号（手改到一半）→ 本轮重写顺手修掉。
  - 验证：`tests/test_tui.py` 10/10 + `self_check()` OK；headless 双模式对拍（call/success/fail/cancel/error 五种）→ 盒子标题 `✧ read / ✅ read / ❌ read / ⏹ read / ❌ shell [1] / ⏹ shell`、简洁单行 `✧ read a.txt / ✅ read a.txt / ❌ read a.txt / ⏹ read a.txt / ❌ shell ls / ⏹ shell sleep 100` 与 `❌ 出错啦` 一致。

## 2026-09-10

- **tui.py 分层重构（1658 → 989 行）+ 回归测试落地**：起因是「一个文件装了 5 个子系统」——ast 统计显示 `PieApp` 772 行（47%）、复制机制 353 行（21%）、`build_css` 135 行、断行/清洗 119 行、其余是控件与常量。分两步做：
  - **纯搬家**：`textkit.py`（CJK 断行 + 转义清洗，纯函数、不依赖 Textual；`install_cjk_wrap()` 改由 tui.py 显式调用）、`logcopy.py`（`SelectableRichLog` + 「显示行 → 源文本」对齐/切片）、`build_css` 并入 `theme.py`（与配色数据同处）；顺带删掉 tui.py 中已死的 import（`re` / `Strip` / `VerticalGroup` / `Header` / `Footer`）。
  - **去重**：工具结果渲染（shell exit code 解析 + 失败判定）此前在实时事件与 resume 历史里各写一份（且只有历史版截断超长）→ 合 `_render_tool_result(..., truncate=)`；工具调用渲染（dict ↔ JSON 串）→ `_render_tool_call` + 纯函数 `_format_tool_args`；「先固化流式正文再写下一个盒子」→ `_flush_assistant_text`；`/help` 改由 `PALETTE_COMMANDS` 生成（此前两处维护，文案已开始漂移）；22 处提示盒改走 `self._notify(text, role=...)`；CSS 滚动条 5 行块（#log / #assistant-stream）→ `build_css` 里一个 `scrollbar` 变量；选中区间排序（`_selected_text` / `render_line`）→ `logcopy._sel_range`（当日后续随 logcopy 并回改为 `SelectableRichLog._sel_range`）。`_append_event` 65→35 行、`_command` 102→86 行，PieApp 772→729 行。
  - 顺手修一个真 bug：`/model refresh` 此前不传 `notify=True`，拉取失败/成功都没有任何反馈（静默）——现会给反馈。
  - **后续（同日）**：按用户偏好把 `logcopy.py` 又并回 `tui.py`——它只服务这个 App，单开模块多一跳；`tui.py` 现 1388 行，内部用 `# ---- xxx ----` 分区（应用编排 / 日志区控件）。`textkit.py`（纯函数、无 Textual）与 `theme.py` 的 `build_css` 保留在外。tests/test_tui.py 9/9。
- **补 TUI 回归测试**（`tests/test_tui.py`，无 pytest 依赖，`uv run python tests/test_tui.py`）：断行（纯 ASCII 与 Rich 原实现逐字节一致 / 中文填满宽度 / 英文词不切开 / 3000 例随机混排断点合法）、复制（12 种 Markdown + 3 种纯文本 × 3 种终端宽整盒复制 = 源文本、部分行选择无换行、真机鼠标拖拽走剪贴板）、渲染（工具参数 dict/JSON 串归一、shell exit code 进标题、超长只历史回放截断）、命令冒烟（/help /status 未知命令与参数）。重构全程以它为安全网：9/9 通过。

- **CJK 友好断行：全角字之间也可断**（TUI 显示层）：Rich 只在空白处断行（`rich.text.divide_line` → `rich._wrap.divide_line` 用 `\s*\S+\s*` 分词）——中文长句没有空格 → 整段被挪到下一行、上一行大片留白（实测宽 74 下只用 42 格，用户截图“第一行很短”即此）。做法：在 `tui.py` 把 `rich.text.divide_line` 换成 `_cjk_divide_line`（模块导入时安装），只改**分词单位**——全角字（`cell_len == 2`）各自成一个 token、非全角串仍按词，其余逻辑（放不下就换行、比整行宽则 `chop_cells` 硬折、`fold=False` 时整体挪行）与 Rich 逐行对齐；于是“英文词尽量不断、中文可逐字折”。纯 ASCII 文本直接交回 Rich 原实现（逐字节不变），Rich 接口不在时静默跳过。踩坑：零宽断点（U+200B）行不通——Python `\s` 不匹配它，Rich 的分词认不出来（实测过）；`chop_cells` 在宽度极小时会产出空块 → 断点需去重（fuzz 发现）。验证：用户那句中文长句宽 74 下首行 42 格 → 73 格；纯 ASCII 与 Rich 原实现一致（4000 例随机串 × 4 宽 × fold 两种）；30000 例随机混排（中文/全角标点/emoji/韩文/日文/ASCII）× 9 种宽度无重复/越界断点；`keep-intact-token` 这类英文词不被切开；真机 `PieApp` 挂载（空会话）+ 盒子渲染/复制、窄表格内长 CJK 单元格逐字折行均正常；复制探针 6 组（46/74/104 宽）全绿。

- **框选复制长行不再断行/丢空格**（`#log` 的 `SelectableRichLog`）：根因是复制按 `RichLog.lines`（**软换行后的显示行**）逐行拼接——长行在盒内被 Rich 折成多行，拼出来就是多行；而且 Rich 在盒内换行点会**直接吃掉那个空格**（实测 `Panel(Text('aaaaaa bbbb cccc dddd…'), padding=(0,1))` 在宽 24 下折成 `'aaaaaa bbbb cccc'` + `'dddd…'`，空格没了），所以光按显示行拼接既多换行又丢空格。改法：每次 `log.write()` 记下「源文本 + 显示行 → 源文本字符区间」的对齐表（`_CopyEntry`），复制时按字符区间**切源文本**（同一源文本的相邻显示行合并成一个切片 → 被吃掉的空格与真实换行随切片一并还原），拿不到映射才回退老的按行拼接。源文本取法：`Panel` → 盒内正文；`Text` → `.plain`（先 `expand_tabs()`，与 Rich 显示时 tab_size=8 的展开一致，否则含 tab 的输出对不上）；`Markdown` → **宽渲染（4096）后的纯文本**（`.markup` 不行：渲染会去围栏/加缩进/合并段落，与显示行对不上；宽渲染拿到的既是「屏幕上的文字」又保持每条逻辑行完整，长代码行/段落复制就是一整行）。对齐失败（逐行匹配不上、或源文本尾部有残留）返回 None 走回退，不猜。顺带修回退路径：整行是盒边框时（哪怕只选到半截 `╰───`）统一丢弃。验证：`run_test()` 下 4 组探针——长英文行/长中文行/超长单词/多行含空行/工具结果盒/JSON 参数框/跨两条写入/含标题边框的选择/短行，复制结果逐字节等于源文本；assistant 的 Markdown 六态（段落、围栏代码块、加粗与行内代码、列表、标题、表格）对齐成功且整盒复制 = 渲染后的完整逻辑行（长命令保持一行）；真机 `Pilot.mouse_down/mouse_up` 拖选一整行长行，剪贴板内容 = 原文一行；`self_check()` OK。

  **后续：两处对齐失效（用户实测反馈后修）**。① **Rich 给 Markdown 列表续行加悬挂缩进**（`• ` 项折行后续行多 2 格、`1. ` 多 3 格），源文本里没这 2 格 → 逐行匹配直接对不上，**整个答案框**回退成按显示行拼接（用户截图“第一行很短”就是这个）。② **Rich 给引用（blockquote）的每条显示行重复加 `▌ ` 装饰**（源文本里只有首个逻辑行有）→ 同样对不上。改法：`_split_log_row` 把**行首空白一律不计内容**（只计入 x0，供单元格→字符换算），`_align_spans` 在整行匹配失败时再试「去掉行首 `▌` 装饰」，并把被忽略的字符数记进 spans（`(start, end, off)`）——切片仍按源文本精确切，装饰不会进复制内容；两层都不命中才回退。教训：对齐不能只靠“源文本选择得对”+“对不上就回退”兵底，**必须容忍渲染产生的显示装饰**，否则一个列表项就能让整条消息回退。已知仍回退的一种：Markdown 分隔线 `---` 被渲染成**随宽度铺满**的规则线，不存在与宽度无关的源文本，回退后复制到与显示等宽的那一行（可接受）。验证：`run_test()` 下 3 种终端宽（46/74/104）× 12 种 Markdown 形态（段落/无序列表/有序列表/嵌套列表/块引用/围栏代码/缩进代码/标题/表格/加粗行内代码/分隔线）+ 3 种纯文本形态（长行/含 tab 缩进/shell 结果盒），除分隔线（INFO）外全部逐字节等于源文本；用户截图里那个列表项 case 三种宽下均复制为单行。

- **各 role 图标集中到 Theme**：原先盒子标题前缀（▎/⚙/↳/✗）散落在 tui.py 的 `_box(..., icon=...)` 调用点上，每处重复且只靠调用方自己保证一致。现 Theme 新增 `icon_user/icon_assistant/icon_tool_call/icon_tool_result/icon_error/icon_system` 六个字段 + `role_icon(role)` 取用方法（与既有 `role_border(role)` 同构，未知 role 回退 system），`_box(icon=None)` 默认用该 role 的主题图标，调用点不再传字面量；`_render_assistant_stream()` 的流式面板标题（原硬编码 `"▎ pie"`）改走 `palette.role_icon("assistant")`。图标与边框色语义解耦：工具结果失败时边框染红（role="error"）但图标仍是 ↳，故新增 `_tool_result_box(palette, body, title, role)` helper 显式指定图标，供实时 / resume / !shell 三处共用。顺带统一：`role="error"` 的普通错误框（/compact 参数错、未知命令、回合异常）此前有的带 ✗ 有的不带，现统一 ✗。验证：headless `run_test()` 跑 `_submit` / `_append_event`（tool_call/tool_result/answer）、`_show_shell_result`、`_fail_turn`、`_render_history`，日志盒子标题依次为 ▎ 你 / ⚙ read / ↳ read / ↳ shell [1] / ▎ pie / ↳ shell [0] / ↳ shell [1]（无输出）/ ✗ 出错；流式面板标题为 ▎ pie。

- **图标支持按工具名覆盖**：同一工具会以「调用框」「结果框」两种形态出现（标题都是工具名），所以没有把 `icon_tool_call` 直接改成 dict（role 默认值仍需保留、与 `role_border` 对称），而是新增两张可选覆盖表 `Theme.tool_icons` / `Theme.tool_result_icons`（工具名 → 图标）+ `Theme.tool_icon(name, *, result=False)`：命中就用配置值，未命中回退对应 role 默认图标（⚙ / ↳）；命中且值为 "" = 该工具刻意不显示图标（与未命中相区别）。两张表对应两种形态、互不覆盖，保留 ⚙ vs ↳ 的形态区分。`_box` 新增 `tool=` 参数（优先级：显式 icon > 工具图标 > role 图标）；`_tool_result_box` 改用该工具的 result 图标（失败染红框时依旧用结果图标而非 ✗）。默认主题两张表为空 → 外观与之前完全一致。dict 字段声明为 `field(hash=False)`（dict 不可哈希，不让它们参与 `__hash__`）。验证：默认主题输出与改前逐字节一致；自定义 `tool_icons={"shell": "$", "read": "R", "edit": "E"}, tool_result_icons={"shell": "$", "read": ""}` 下，实时事件与 resume 历史两条渲染路径标题分别为 `▎ 你 / R read / read（结果图标置空）/ E edit / ↳ edit（未配置回退 ↳，失败框仍 ↳）/ $ shell / $ shell [1] / ▎ pie / $ shell [0]`。

- **4 个内置工具配上默认图标**：`tool_icons={"read": "R", "edit": "E", "write": "W", "shell": "$"}`（默认主题）。选型：不用 emoji（双宽、字体不一，容易把 Panel 边框撞歪）；改用单宽、跨字体稳定的 ASCII 字母/符号，一看就懂；`$` 顺带与 !shell 里 `$ {cmd}` 的惯例一致。`tool_result_icons` 保持空 → 结果框仍是 ↳：图标在不同盒子位上语义不同：调用框的图标回答「调的是哪个工具」（标题里的工具名反而次要），结果框的图标回答「这是上一个框的产出」（工具名已在标题里），两者不混。效果：`R read {参数} / ↳ read 输出 / E edit {...} / ↳ edit 输出 / W write {...} / ↳ write 输出 / $ shell {command} / ↳ shell [0]`（失败仍 `↳ shell [1]` 红框）。若想结果框也带工具图标，把同一张表再赋给 `tool_result_icons` 即可。

- **修复 shell 输出含 ANSI 控制符时 #log 盒子画歪**（`ls --color`）：根因是 Rich 排版把不可见的转义字节也算进文本宽度（`cell_len("\x1b[01;32mAGENTS.md\x1b[0m")` = 19 对可见 9）→ Panel 量出的内容宽比实际大，顶/底边框落在 78 列而内容行右边框落在 65-68 列（RichLog 的 `min_width=78` 下不被 crop，终端直接呈现错位：内容右框在中间、外框在最右）。修复：tui.py 新增显示层清洗 `_strip_escapes()` / `_rich_text()`——先剔 ANSI 转义（SGR 保留交 `Text.from_ansi` 解成 Rich 样式，故 `ls --color` 配色保留；OSC / 光标移动 / 字符集选择 / 其余单字符转义剔除）、再剔 C0 控制符（保留 `\n` `\t`，`\r\n` 归一成 `\n`、孤立 `\r` 剔除），`_box()`（「markdown 走 `keep_sgr=False`）、`_render_stream()`、`_render_assistant_stream()` 统一走它。踩坑：**必须先剔转义再剔控制符**——OSC 以 BEL(`\x07`) 结尾，先删 BEL 会让 `\x1b]...` 的匹配吞掉其后全部文本（实测丢内容）。验证：Textual `run_test()` 下 `ls --color` 的 tool_result 盒子各行可见宽全为 78（修复前 65/68/78 混杂），且无残留 ESC；`\t` 由 Rich 自己按 tab stop 展开、宽度量得准，不必手工替换。

- **TUI 选中高亮统一（输入框 vs 日志区）**：`#input .text-area--selection` 补 `text-style: none`。根因：App 用 ansi-dark 主题 → TextArea 的 `:ansi` 规则给选中加 `text-style: reverse`（并 `background: transparent`）；`#input` 的 ID 规则虽更具体、能覆盖 background/color，但没声明 text-style，低优先级的 reverse 仍叠加 → 输入框选中呈反色，与 `#log` 鼠标框选（accent 底 + accent_text 字）视觉相反。修复后两者 style 完全一致（实测两边选中 Segment.style 均为 `#06121f on #89b4fa`）。
- **TUI 新增 Esc 手动终止（等价 /stop）**：`PieApp.action_escape()`——补全面板开着先收起（保留原有 Esc 语义），否则若 `_busy()`（回合 / !shell 在跑）则等价 `/stop` 置位 `_cancel_event`；空闲时无副作用。绑定两处：`PieTextArea` 的 escape 绑定（输入框有焦点时）与 `PieApp.BINDINGS`（`*App.BINDINGS` + escape，焦点在别处如日志区时兜底；Ctrl+Q/Ctrl+C 保留）。取消逻辑抽成 `PieApp._stop()`（`/stop` 与 Esc 共用），重复触发（已在取消中）静默忽略，避免连按 Esc 刷屏。文案同步：placeholder、忙时提示、`/help`、PALETTE 的 /stop 描述。测试：Textual `run_test()` 驱动 Esc——空闲无副作用、面板显示时仅收起面板、忙时置位取消、`set_focus(None)` 时 App 级绑定兜底。

## 2026-09-09

- **/reasoning 改为 /thinking，新增 /model 命令（运行时切换模型）**：
  - 命令改名：`/reasoning` → `/thinking`（TUI 补全面板、readline 模式、帮助文案同步）；内部配置项 `reasoning_effort`、CLI `-t/--thinking` 不变。`/thinking` 无参数时显示当前深度。
  - `/model`：无参数列出当前模型 + 可用列表；`/model <id>` 切换并持久化到 config.toml（下次启动/请求即生效）；`/model refresh` 重新拉取。切换语义 = 更新 `session.config.model` + `llm.model`（loop 每请求读 `cfg.model`，故下个请求即用新模型，无需重建 client）。非法 id（不在列表内）拒绝并提示。
  - 启动拉取模型列表：`OpenAILLM.list_models()`（GET /models，OpenAI 兼容/DeepSeek 均支持）→ `Session.fetch_models()` 缓存到 `Session.available_models`（不持久化）。TUI 在 on_mount 用后台 worker 拉取（不阻塞 UI，成功/失败各提示一行，失败可 /model refresh 重试）；readline 回退模式在 banner 后同步拉取（8s 超时，失败仅 warn）。自定义 LLM 后端无 list_models → 静默降级，/model <id> 仍可手动切换。
  - Session 新增复用方法 `set_model` / `set_reasoning_effort`（更新 config + llm 实例 + 持久化），TUI 与 readline 共用。
  - 交互拉取会真实请求端点一次（慢网络下启动延迟：TUI 后台无感；readline 最多 8s）。
- **/compact 全部还原为原始实现（auto|tools|turns）**：按用户要求撤回本轮对 /compact 的全部迭代（“配置式查看+compact_mode+all/tool/turn 词汇+← 当前 标注”），`Session.compact(mode="auto")`、TUI/readline 的 `/compact` 命令、PALETTE 静态三条候选均与 HEAD 一致：`/compact`（无参 = auto，工具级 + 轮次级）、`/compact tools`（工具级）、`/compact turns`（轮次级）。
- **修复 /stop 与超时对 agent shell 工具不生效（卡到命令自然结束）**：根因是 `create_subprocess_shell` 未建独立进程组，取消/超时路径的 `proc.kill()` 只杀 `/bin/sh`，真正干活的孙进程（如 `sleep 300`）变成孤儿并**继续持有 stdout 管道写端**；Python 3.12+ 的 asyncio 子进程 `wait()` 要等 stdio 管道 EOF 才返回 → `finally` 里 `await proc.wait()` 被卡到孙进程自然退出（实测 `sleep 300` 取消耗时 299s）。修复：`create_subprocess_shell(..., start_new_session=True)`（独立进程组，对齐 TUI !shell 的既有做法）+ 终止时 `_terminate_proc_group` 用 `os.killpg(os.getpgid(pid), SIGKILL)` 杀整个进程组（pipe 立即 EOF）→ 取消耗时 0.003s、超时路径也一并杀干净；kill 后 `wait()` 限时 3s（进程处不可中断 D-state、SIGKILL 排队时不阻塞取消/超时路径）。
- **loop._wait_cancellable 取消清理不再无限等**：取消后 `await asyncio.wait({task}, timeout=CANCEL_GRACE=3.0)` 等工具清理（asyncio.wait 不打断清理、不二次 cancel），超时则让清理后台继续、先终止回合返回 None；对 done 且非 cancelled 的 task 消费 exception 避免告警。避免个别工具清理自身真卡（如不可杀进程）时 /stop 本身不返回。
- **TUI !shell 收尾 wait 加 3s 限时**：killpg 后 `await proc.wait()` 若遇进程组内 D-state 进程会卡住 worker（UI 保持 busy），改为 `asyncio.wait_for(proc.wait(), 3)`，超时 code 标 `uninterruptible`（SIGKILL 已排队，不阻塞 UI）。

## 2026-09-02

- **read 支持图片（多模态）**：read 读图片返回机器可读标记 `[图片已读取: path=..., mime=..., size=..., dim=...]`（offset/limit 对图片无意义忽略；魔数嗅探 PNG/JPEG/GIF/WebP/BMP + 文件头解析宽高，超 READ_IMAGE_MAX_BYTES=12MB 拒绝内联）；loop 层 `_inject_read_images` 用 `tools.parse_image_marker` 解析标记 → base64 data URI → 注入 `ImageMessage`（context.py，role=user 的多模态 content parts，synthetic=True）。设计关键：OpenAI 兼容 API 图片只能放 user 消息 content parts（tool content 必须 string）；ImageMessage 不是 UserMessage 子类 → 不构成轮次边界，轮次级/会话级压缩的轮次认定、turn_count、标题、摘要提取（synthetic 排除）全部不受影响，可随所在轮/窗口一起落盘；Message.content 类型放宽为 str | list[dict]（to_api 原样透传 parts），tokens() 对图片 part 按 data URI 长度折算（封顶 12k，真实值以 provider 上报为准）；to_dict 新增 cls 字段（from_dict 还原类），synthetic 仅 True 时写出。纯文本模型收图会 400——换多模态模型即可，未加开关。

- **出厂默认常量归位 config.py**：DEFAULT_MODEL + REASONING_LEVELS/REASONING_NONE 统一由 config 定义（原在 llm.py）；llm.py 改 `from .config import DEFAULT_MODEL, REASONING_NONE`（仅构造回退与 none 归一/请求过滤用），tui.py 改从 .config import（/reasoning 校验与补全）；依赖方向 llm→config（config.py 不再 import llm，环消除，llm→config→input 为叶子链）。公开 API 不变（pie.DEFAULT_MODEL 改从 config 导出，REASONING_* 非公开 API）。修正同日旧条目「config 依赖 llm，放这里避免循环 import」——config 已不依赖 llm，该理由仅历史有效。

- **TUI 工具结果失败红框**：工具结果渲染（实时 _append_event / resume _write_tool_result / !shell _show_shell_result）按文本前缀判失败：shell 返回 `[exit=N]` 且 N≠0（命令执行失败）与 `[shell] 超时` / `[工具错误]` / `[工具异常]` / `[参数解析失败]`（工具调用层失败）用 `role="error"` 红框（#f38ba8），其余 `tool_result` 棕框；!shell 按 code 判（0→tool_result，cancelled→system 低调灰，其余→error）。判定逻辑收敛到 tui.py `_tool_failed_role(text)`，tools.py/loop.py 不改（成败语义仍在 harness 层保持为纯文本事实）。

- **工具执行并行化（loop.py）**：同一批 tool_calls 用 asyncio.gather 并行执行（_run_tool_call），全部收尾后按模型返回顺序回填 ToolMessage（_finalize_tool_message），历史扁平序列与串行逐字节一致 → _step_batches / keep_last_steps / 轮次级 / 会话级认定零影响，compaction 代码不改。单工具失败（ToolError/异常）文本化照常返回、不拖累同批；/stop 取消（_cancel_tools）按 call 粒度收尾：真实完成保留结果、被取消补 CANCEL_TEXT，保证每条 tool_calls 恰好对应一条 tool 消息。tool_result 事件按真实完成顺序实时推（与历史回填顺序解耦）。AGENTS.md 已知限制移除“不支持并行工具调用”。

- **TUI 透明背景**：PieApp.on_mount 设 `self.theme = "ansi-dark"`（background=ansi_default + ansi=True），背景输出 `49`（终端默认背景）透出终端窗口色。踩坑：Textual 8.x 默认主题 ansi=False 会启用 ANSIToTruecolor 过滤器，把 ANSI/default 色映射成 MONOKAI 主题背景 rgb(12,12,12)；CSS `background: transparent` 解析为 alpha=0 黑，rich_color 丢弃 alpha 变纯黑——两者都不透明。ansi-dark 主题 background=ansi_default 且 ansi=True → native ANSI 色直通。SCREEN_BG/LOG_BG 保持 "transparent" 配合叠加（子组件 transparent 叠加到 App 的 ansi_default 不变）。

- **WSL /mnt/d 跨盘文件 IO 慢**：openai 3.5.0 import 需 7.7s（3628 次 posix.stat，每次 ~1ms）；import pie.config 8.7s。验证/测试要留足超时（pty 测试至少等 10s+）。

- **TextArea 文字选中高亮统一为 #log 鼠标框选色**：`#input`（PieTextArea）的 `.text-area--selection` 在 ansi-dark 主题下被 Textual 内置 `&:ansi` 规则覆盖成 `background: transparent + text-style: reverse`（反转色），与 #log 自定义框选（蓝底深字）不一致。修复：颜色提为共享常量 SELECTION_BG（#89b4fa）/ SELECTION_FG（#06121f），SELECTION_STYLE 引用之，并在 PieApp CSS 的 `#input` 块内加 `& .text-area--selection {{ background: {SELECTION_BG}; color: {SELECTION_FG}; }}`（#input 是 ID 选择器，优先级压过内置 class 规则）。headless 验证 get_component_rich_style("text-area--selection") = #06121f on #89b4fa。

- **TextArea placeholder 颜色在 ansi-dark 主题下偏亮**：Textual 8.x 默认 `.text-area--placeholder { color: $text 40%; }`，而 ansi-dark 下 `$text` 是终端默认前景色（偏白），叠透明背景显得亮。覆盖规则加在 PieApp CSS 的 `#input` 块内：`& .text-area--placeholder { color: #585b70; }`（catppuccin mocha surface2 暗灰）。注意 CSS 是 f-string，嵌套规则里的花括号要写成 `{{ }}`。

- **shell 工具移除 cwd / limit 参数**：始终在当前工作目录执行；超长输出不做内部截断，全文返回后交回 harness 工具级压缩（按行 head+tail 落盘指针，keep_last_steps 保护窗口）；tools.py 不再用 write_raw（import 移除）。TUI 的 `!` shell 模式与 CLI `--cwd`/`pie sessions -l` 不受影响。

- **轮次级压缩摘要不再保留 user_input**：UserMessage 本身保留在 AgentMessage 中（压缩只替换其后的叶子），摘要重复写入用户输入是冗余，且会污染 summarize_turns 的 (q, final) 提取（final 混入重复 q）；_compact_turn_span 签名去掉 user_input 参数，摘要只保留模型最终输出（pie: ...）+ 中间过程省略标注。修正 09-01「只保留用户输入 + 模型最终输出」的表述。

- **移除 ModelMessage 容器**：AgentMessage 直接持有扁平叶子消息列表（[System, User, Assistant, Tool, ...]），轮次边界由 UserMessage 隐式表达（一个 User 及其后的 assistant/tool 叶子构成一轮）；ModelMessage 职责并入 AgentMessage：add 直存叶子、to_api 直接遍历、轮次级压缩由 _compact_turns/_compact_turn_span 承担；flatten_messages 删除（chat/loop 改用 messages.messages 直遍历）。轮次级压缩每次循环重扫 user 索引（切片替换会漂移后续索引，预计算索引会误压进行中轮次），从最老开始压、最后一个 user 之后（进行中轮次）不压、已压缩轮（span 全 level>=2）跳过。

- **新增 TUI 命令 /reasoning <none|low|high|max> 运行时切换思考深度**：更新 session.config.reasoning_effort + 当前 llm 实例属性（OpenAILLM.reasoning_effort 每次请求由 _request_kwargs 读取，下个请求即生效）+ cfg.save() 持久化（重启仍生效，写回来源 config_file）。级别常量 REASONING_LEVELS/REASONING_NONE 放 llm.py；none=关闭思考：归一为 None → 请求不发 reasoning_effort 参数（__init__ 归一 + _request_kwargs 过滤双保险，运行时赋 "none" 也不发）。补全面板给 4 条具体候选。

## 2026-09-01

- **轮次级压缩摘要改为「只保留用户输入 + 模型最终输出」**：中间被省略的过程用 `...[中间过程省略]...` 显式标注（无中间过程则不标注）；CompactionConfig.turn 由 TurnCompaction(head/tail) 收敛为 bool（true 开启 / false 关闭），旧 [compaction.turn] 子表 dict 写法自动迁移为开启；用户输入从 AgentMessage 层（前一个 UserMessage）传入 ModelMessage._compact_turn。

- **write / shell 工具 schema 显式化**（对齐 TypeBox 风格）：write 参数带 description；shell 参数名 cmd → command（旧会话历史中的 cmd 只回传不重新 dispatch，无需兼容映射）、timeout 默认 None（不设则无超时，subprocess.run 不再有默认 120s）、保留 cwd/limit 并补充 description；cli.py self_check 同步改 {"command": ...}。

- **内置 SYSTEM_PROMPT 承担分层说明职责**：「分层提示与记忆」章节解释 SYSTEM.md / AGENTS.md / MEMORY.md / ~/.pie/memory.md 的注入与维护，build_system_prompt 只做纯内容拼接、不再硬编码引导语；首次运行（ensure_config 写配置）同时创建全局记忆种子 ~/.pie/memory.md（GLOBAL_MEMORY_TEMPLATE，已存在则不覆盖）——解决“无 SYSTEM.md 且无记忆文件时模型完全不知道记忆机制”的种子缺失问题。

- **compaction 改为“显式配置”语义**：Config.compaction 默认为 None（不写 [compaction] = 不做任何压缩）；写了 [compaction] 则默认三级全开（tool/turn/session 默认非 None），子表只调 head/tail 参数，`tool/turn/session = false` 显式关闭对应级；移除所有 enabled 键（旧 enabled=false 迁移为整体 None，enabled=true 无效果）；各级 compact() 改传子配置对象（tool_cfg/turn_cfg/session_cfg）而非整个 cfg，消除空指针依赖；_toml_dump 跳过 None 值（TOML 无 null）。

- **keep_last_steps 恢复跨轮次滚动语义**（仅工具级压缩）：保护最近 N 个 step 批次（每批 = assistant(tool_calls) + 后续 tool 结果），窗口跨轮次滚动、当前轮最近的批次恒在窗口内；窗口外未压缩 ToolMessage（含历史轮次）从最老开始落盘成指针。轮次级/会话级保护规则不变（只保护当前轮 / 最后一个 user 之前），避免 8-31 饿死问题回归。实现：_step_batches + _protected_step_tool_indices（保护粒度 = step 批次，跨轮次）。

## 2026-08-31

- **重构——摘要只保留规则式**：移除子 agent 摘要器（_make_subagent_summarizer）与 LLM 摘要模式（parse_summary_output / remember_facts / 滚式 / compress_summarizer / subagent_timeout / remember_facts / subagent_config_file / ensure_subagent_config）。

- **/usage 改名 /stat**：usage_report 新增“会话文件：<path>”行（仅当会话文件已保存存在时显示），TUI 状态栏过滤该行保持首/尾摘要。

- **语义收敛——只保留 keep_last_steps（默认 5）决定保护窗口**（最近 N 个 step 批次所在轮次，跨轮次滚动，当前轮恒在窗口内）；移除 keep_last_turns 与 compress_current_turn；纯文本会话（无 step 批次）保护全部、不压缩。

- **三级压缩开关合并为 compaction（bool）**：true 时工具/轮次/会话三级全部启用；旧键 compress_tools/compress_turns/compress_session 自动迁移（取三者 AND，新键优先）。

- **compaction 改为嵌套结构 [compaction] enabled + [compaction.tool] head/tail**（工具级压缩按行保留 head+tail，行数不足则不压）；旧扁平 compaction=true 与更早三键自动迁移。

- **修复轮次级/会话级被饿死**：保护窗口收窄为“只保护当前轮”，已完成轮次不再受 keep_last_steps 窗口保护（跨轮次滚动语义取消），轮次级/会话级恢复工作；keep_last_steps 只负责当前轮内最近 N 批 verbatim。

- **上下文管理重构为容器模型**：AgentMessage（整场对话）/ ModelMessage（一轮内 assistant+tool）/ 叶子 System/User/Assistant/ToolMessage；compact(tools|turns|session) 为容器方法，支持切片与拼接；tokens() 用 provider 基线 + 压缩比例估算；compaction.session 默认 false（/clear 切换窗口）；fs 为历史窗口块列表（~/.pie/windows/，GC 不碰）；会话文件新格式，不兼容旧文件。

- **会话 meta 不再记录 manifest 路径**：消息自带 raw_path 自描述，manifest 降级为按文件名推导的可选审计日志；verify_context 以消息字段 + fs 为准。

- **新增 Textual TUI（src/pie/tui.py，pi/tau 风格）**：真实终端下 chat/resume 走图形界面，工具日志经 complete_turn 的 on_event 回调实时展示；非 TTY 回退 readline。

- **移除 compress_max_turns_per_event**（LLM 摘要时代遗留的每事件封顶）；规则式下轮次级一次压到目标水位或无可压轮次，压不完再升级会话级。

- **移除 spill_threshold_chars / read_spill_threshold_chars 与 harness 级工具级压缩**：shell 新增 limit 参数（默认 200 行，超限全文落盘 + 指针 + 最后 limit 行），read 用 offset/limit 分页；shell 落盘指针在 loop 里写入 manifest（kind=tool）。

- **移除 use_memory 配置**：SYSTEM.md / AGENTS.md / MEMORY.md 存在即加载，不再有跳过开关。

- **修复 /save 自定义路径的 manifest 关联**：__meta__ 记录 manifest 路径，load 优先使用；新增 Session.full_history() 按 manifest 展开压缩内容重建完整转录（压缩视图 vs 完整历史的差异是设计，原始数据始终在 step/turn/session-*.txt）。

- **TUI 新增 shell 模式**：输入以 `!` 开头时输入框边框变 tool_call 橙色（#9c4916，CSS 类 shell-mode 切换），提交后 `!` 后内容直接 subprocess 执行（shell=True，120s 超时，超 200 行截断显示前 100 后 50），结果输出到 log 但不经过 LLM、不进会话上下文（不写 messages、不 save）。

- **修正工具级/step 级语义**：工具级压缩只压缩 tool 返回文本（内容落盘成指针，消息保留，绝不删除）；当前轮 step 压缩改为内容级（spill_turn_tool_results），整批删除的 compress_step_batches 已移除；stats 字段 spilled 改名为 tools。

- **压缩指针写入消息自身字段（Message.raw_path / raw_hash）**：消息自描述，full_history() 按消息顺序精确重建；referenced_raw_paths() 同时扫 manifest 与会话消息字段，GC/verify 不再依赖文件名 stem 关联。

## 2026-08-29

- **上下文压缩文件用内容 sha256 前 16 位命名**（不做 turn-range）；摘要子 agent 实现为 shell 调 pie 一次性模式；CLI 新增 -c/--config。

- **三级上下文压缩**（工具级 eager spill / 轮次级 / 会话级），token 计数用 API usage.prompt_tokens；单条消息压缩级别只升不降（0→1→2→3）。

- **read 返回全文不截断、支持 offset（1 起）/ limit 分页**；edit 为 edits 数组（oldText 唯一、互不重叠、按原文非增量应用），对齐 pi-agent。

- **shell 工具不内部截断**，全文交回 harness 统一做 1 级压缩；spill 按工具区分：read 默认不落盘（>100K），shell 等按 8K。

- **压缩事件写会话 manifest（~/.pie/context/<session>-manifest.jsonl）**，maybe_compact 返回节省 token 统计，Session 提供 compression_history / verify_context / raw_history；`pie context info/verify/gc` 维护命令。

- **摘要为规则式**：工具=head+tail，轮次=user+最终输出，会话级=指针+保护区域 verbatim。

- **/usage 显示当前上下文占用**（估算+百分比）、压缩次数与落盘原文量、API 上报与累计；UsageTracker 经会话文件 __meta__ 跨 resume 恢复。

- **DeepSeek thinking 400 真根因 = 会话级压缩在轮次进行中 pair 提取**：产生 user→纯文本 assistant→tool_calls→tool 非法序列；修复：进行中轮次不 pair 提取（turn_in_progress）、pair 仅当轮次以 assistant 结尾时提取、Session.load 自动修复已损坏序列。

- **tool_call 参数膨胀**（write 大 content + thinking reasoning 大）是上下文主要消耗源，决策：留给自动压缩处理，不单独改工具。

- **新增 keep_last_steps（当前轮次内必须完整保留的最近 step 批次数，默认 3）与 compress_current_turn（默认 true）**：进行中的轮次超限时压缩较早 step 批次（整批落盘 + manifest kind=step），解决长工具循环单轮撑爆上下文的问题。

## 2026-08-28

- **harness 采用 OpenAI 兼容接口**：默认模型 deepseek-v4-flash（reasoning_effort=high），默认 API https://api.deepseek.com/，配置只从 ~/.pie/config.toml 读取。

- **包名为 pie，入口 python -m pie**：内置工具仅 read / edit / write / shell，扩展用 @tool() + ToolRegistry。

- **配置持久化到 ~/.pie/config.toml**（旧 config.json 自动迁移），记忆文件为 MEMORY.md 与 ~/.pie/memory.md。

- **CLI 为 pie（新对话）/ pie resume（恢复最近会话）/ pie [PROMPT]（一次性子 agent，不写 sessions）**；Session 支持多轮对话与 JSONL 会话持久化；支持全局安装（uv tool install . --editable），任意目录可运行。

