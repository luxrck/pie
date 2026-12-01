# pie

`pie` 是 [`pi`](https://github.com/earendil-works/pi)（TypeScript 写的 agent harness）的 **Rust 重实现**：一个极简的
agent harness —— 内置 read / edit / **writ** / **bash** / **repl** 五个工具，另可加载**用 Python 写的工具与扩展**
（见「用 Python 写工具与扩展」）。对外提供 cli 可执行文件、Rust API 库和相应的 Python 绑定。

五个工具里，`repl` 不是「跑一段 Python 就完」的沙箱，而是**本会话的一台长活解释器**（见下面那节）。

## 命令行

```
pie [OPTIONS] [TASK]... [COMMAND]
```

**模式**（看有没有给 `TASK`）：

- `pie` —— 真终端 + 无任务 → 进 TUI。（`-r` / `-s` 则接着那个会话聊。）
- `pie "任务"` —— **一次性**（子 agent）：答案走 stdout，不落盘、不写会话。
- `echo "任务" | pie` —— 非终端下从 stdin 读任务（同一次性）。
- `pie -s <id|路径> "任务"` —— 在指定会话上跑一轮（不存在则新建），跑完落盘。
- `pie -r "任务"` —— 同上，会话取**上次**那条：先找 cwd 完全相同的，再找同一个项目根（workspace）之内的，都没有就新开一个（跨处接旧会话用 `-s`）。

**子命令**：

| 命令 | 作用 |
| --- | --- |
| `pie setup` | 补齐**数据根**（`PIE_HOME` → `<cwd>/.pie` → `~/.pie`）下缺的默认件：**目录**（`sessions/` / `files/` / `extensions/`）+ 配置 + 全局记忆。**默认构建不碰 Python**（Python 唯一消费者是 `repl`，默认不编；只有 `--features repl` 的构建才会用 `uv` 建 `<数据根>/envs/base` 并装 `ipython` / `httpx2` / `matplotlib`）。已存在不动、幂等 |
| `pie sessions [-l N] [--all] [--json]` | 列出历史会话（默认 20 个） |
| `pie files list` / `rm <id>` | **只看云端**：列出 / 删掉本账号的 Files API 上传件（`rm` 之后引用它的历史图会降级成占位文本）。本地副本跟会话目录走（`<会话>/files/`），这个子命令既列不到也不删它 |
| `pie files upload <路径> [--mime <类型>] [--purpose <用途>]` | 把一个文件传到 Files API、打印 `file_id`（运维用：不写会话记录；`read` 读图 / 读文档那条路上传时自动完成）。`--purpose` 取 `user_data` / `text_recognition` / `rich_layout_recognition`，缺省时 PDF / Word / PowerPoint 听配置 `[files] purpose`、其余一律 `user_data` |

**选项**（都只作用于本次运行，不写回配置）：

| 选项 | 说明 |
| --- | --- |
| `-c, --config <路径>` | 指定配置文件（默认 `~/.pie/config.toml`） |
| `-m, --model <名字>` | 覆盖模型 |
| `-t, --thinking <档>` | 思考强度：`off` / `none` / `minimal` / `low` / `medium` / `high` / `xhigh` / `max`（`off` = `none`） |
| `--reserved-tokens <N>` | 为输出预留的 token（= API 的 `max_tokens`；如 `128k` / `auto`） |
| `--max-steps <N>` | 单回合最多问几次模型 |
| `--no-stream` | 强制非流式（一次性 `complete`） |
| `--auto-compact-threshold <N>` | 服务端上报的上下文超过该值即自动压缩 |
| `--timeout-seconds` / `--max-retries` / `--max-retry-delay-seconds` | 「等不到数据」的秒数上限（建连 / 响应头 / 流式数据块间隔，**不是**总时长） / 重试次数 / 重试等待上限 |
| `-w, --workspace <目录>` | 指定**项目根**（`SYSTEM.md` / `AGENTS.md` / `MEMORY.md` 从这儿取，`-r` 的「同项目」也按它）。不给就自动从 cwd 往上找 `project_root_markers`（默认 `[".git"]`）。**不**影响数据根 |
| `--tools <名单>` | 限制可用工具，如 `read,ls,grep`（内置名 `read/edit/writ/bash/repl` 启用对应工具；其余名字先跟用 Python 写的工具对，对不上当 shell 子命令白名单）。**空串 = 一个工具都没有**；`builtin` = 内置全量；不给 = 全量 |
| `--system-prompt <文本或路径>` / `--append-system-prompt <…>` | 替换基础提示 / 追加到 system prompt（可重复） |
| `--mode <text\|json\|transcript>` | 一次性模式的输出格式（默认 `text`） |
| `--stat` | 跑完把 `/stat` 报告（上下文占用 / 压缩事件 / API 用量）打到 stderr |
| `--models` | 列出端点可用模型 id |

`pie <子命令> --help` 看细节。

## repl：会话内持久的 IPython

`repl` 是**同一个进程**里的一台 IPython：变量 / import / 定义跨调用、**跨轮次**都留着。
所以「加载一次、反复掏」这类活儿（大表、模型、连接、子进程）只付一次代价，而不是用 `bash` 每轮重跑一遍。

```python
# 第一次调用
import pandas as pd
df = pd.read_csv("sales.csv")          # 贵的活只做一次

# 下一个 cell、下一轮对话都还在同一个解释器里
df.groupby("month")["amount"].sum()
df.plot()                              # 图直接回到界面（见下）
```

- **状态可见**：结果头区那行 `[解释器] 共 12 个：df, model, pd …（本次新增：df）` 每次都报当前命名空间。
  上下文压缩可能已经把你写过的代码块卷走了，所以「解释器里现在有什么」由**每次执行自己带回来**，而不是靠模型回忆。
- **`history()`**：解释器里能拿到**本会话的完整转录**（压缩指针已展开，逐条含角色 / 内容 / 代码 / 落盘全文的路径）
  —— 记不清早先写过什么、跑过什么就查它。
- **图能活着回来**：matplotlib 的 figure 走结构化通道回传，TUI 里 `←` / `→` 切到 **REPL 画布**（或 `/repl`）直接看；
  **鼠标滚轮悬在图上**可以放大 / 缩小它；图会转存成内容寻址副本并登记进会话，`-r` 回来还在。
- **程序不会因压缩消失**：被压缩带走的 repl 代码块会集中列在 system prompt 末尾那节
  （`__meta__.repl_blocks`）—— 丢的是**体积**（工具输出），留的是**结构**（代码 + 结论）。
- **中断不丢状态**：`Esc` 取消给解释器发 `SIGINT`（命名空间保住），停不住才 `SIGKILL`；输出超限与 `bash` 同款（落盘 + 指针）。
- **解释器从哪来**：`[tools.repl] _python` → `[python] interpreter` → `~/.pie/envs/base/bin/python`（`pie setup` 用 uv 建好、
  连 IPython / httpx2 / matplotlib 一起装上）→ `python3`。所以只跑过 `pie setup` 的话，`repl` 开箱就能用
  （系统 python3 通常没有 IPython，画图也没有 matplotlib）。

什么时候该用它：分几段写、边看边改（探查数据 / 调参数 / 试算法）；任务里有**贵的准备**；要**画图**。
反过来，一次性命令（grep / 看目录 / 构建 / 测试）用 `bash` 更直接 —— `bash` 每次都是新进程。

⚠ `pie -r` 恢复会话**不带回**解释器内存（新进程里是空的解释器：只有历史，没有变量）；`history()` 照旧能查到之前跑过的代码。

## 用 Python 写工具与扩展

`pie` 二进制可以直接加载 **Python 写的工具**（不嵌 CPython）：文件里用 `@pie.tool`（就是 Python 绑定那个装饰器），
启动时起一个长活宿主进程读清单，把工具注册进**同一张**工具表 —— 模型看不出它和内置工具有什么区别。

⚠ **前提：那个解释器里装着 Python 绑定 `pie`**（工具就是用它写的 → 只有一份实现，不会与绑定分叉）。
`pie setup` 建的 `envs/base` 里只有默认那三样（`ipython` / `httpx2` / `matplotlib`），所以自己装一下（它不在 PyPI 上，别 `pip install pie`）：

```bash
cd bindings/pie-py && VIRTUAL_ENV=~/.pie/envs/base .venv/bin/maturin develop   # 用开发 venv 的 maturin 瞄准 base
# 或先出 wheel 再装：maturin build --release --out dist → uv pip install --python ~/.pie/envs/base/bin/python dist/pie-*.whl
```

上例里 `~/.pie/envs/base` 的实际路径跟着数据根走（`PIE_HOME` 一改就是 `<PIE_HOME>/envs/base`）。
⚠ 它是 **abi3 扩展**（`pyo3/abi3-py39`）：装一次就 3.9+ 通用，换 Python 版本不必重装；以后改了 Rust 要重跑同一条命令刷新。

```python
# ~/.pie/plugins/word_count.py
from pie import tool

@tool(description="统计文本字符数")      # 描述可省（退到 docstring 首行 → 函数名）
                                         # `@tool` 也能裸用（不带括号）；
                                         # 连 import 都能省（宿主把 tool 注进了模块 globals）
def word_count(text: str) -> str:
    return str(len(text))
```

```toml
# ~/.pie/config.toml
[python]
interpreter = "~/.pie/envs/base/bin/python"   # 缺省就是这样（`pie setup` 建的环境，存在即用）
plugins = ["~/.pie/plugins"]                   # 文件或目录（目录取其下 *.py，不递归；`~` 会展开）
                                         # 旧名 `tools` 也认（那时只有工具，没有扩展）
```

不用写 `interpreter` —— **只要 `envs/base` 存在就用它**（`pie setup` 给你建），`repl` 与 Python 工具共用同一个环境，
所以要装依赖只装一处：`uv pip install --python ~/.pie/envs/base/bin/python pandas`。

**插件文件**放 `[python] plugins` 列出的路径，或直接丢进约定目录 `~/.pie/plugins/`（存在即自动加载，
不必写配置）——一个文件就是一个插件：可以只写 `@tool`（给模型一个工具）、只写 `session.on(…)`（挂一个扩展），或者两者都写。

- **并发**：同一批的多个 `tool_calls` 一起进宿主、并发跑（`parallel_tools = false` 时按顺序），应答靠 `id` 配对。
- **取消**：`Esc` 杀掉宿主进程组（在飞的调用一起失败），**下次调用自动重启**。
- **失败不阻断**：起不来 / 导入报错 / 与内置工具重名 / 名字不合法（只收 `[A-Za-z0-9_-]{1,64}`）→ 只告警，那一条不注册，会话照跑。
- 工具里的 `print` 与 traceback 走 stderr → pie 的告警通道，**不会污染工具结果**（协议走单独的 fd）。
- **同步 / 异步 handler 都行**：同步的跑在宿主的线程池里，`async def` 跑在宿主那个**后台 loop** 上
  （整进程共享一份 loop → 跨调用能复用 `httpx.AsyncClient` / aiohttp 的连接池，一个 handler 内还能 `asyncio.gather`）。
  两种都得**返回 `str`**。⚠ async handler 里别干重的 CPU 活（单线程，会卡住别的 async 调用）。
- 参数 schema 从**类型注解**生成（`str/int/float/bool/list/dict/Optional`）；下划线开头的参数是注入项、不进 schema；
  `@tool` 裸用、`@tool()`、`@tool(name=…)` 三种写法都行。超限与内置工具同款：`[tools.<名字>] _max_lines` / `_max_bytes`
  （这两个是**宿主**的旋钮，不会传给 handler；超限→ 全文落盘 + `[工具输出全文已保存: …]` 指针）。
- **`[tools.<名字>]` 里其它 `_` 开头的键会注入给 handler**（和内置工具走同一条 `inject_defaults`，按注册名查表）：
  签名里声明同名的 `_参数` 就收得到，**显式传参优先**。例：`[tools.web_search] _max_characters = 3000`
  （注：`[tools.repl] _python` 这类内置工具键只对内置工具有意义）。
- **整个绑定都能用**：工具里 `import pie` 拿到的就是真包（`pie.llm(...)` / `pie.Config` / `pie.Registry` / …）。
  想顺手问一句就用 `pie.llm("…")` —— 它按环境变量（`PIE_HOME` / `PIE_CONFIG_FILE`）自己读配置，所以多数情况下
  与本次 `pie` 同一份；⚠ 命令行里的 `-c` / `-m` 这类**按次覆盖看不到**。
- 与 `repl` 的关系：**共用解释器（同一个 venv），不共用进程**——工具里 `import` 得到的包，repl 里也 import 得到；
  但两边状态不互通（repl 的命名空间是模型可写的，工具不该和它共享）。解释器解析顺序：
  `[python] interpreter` → `~/.pie/envs/base`（存在即用，`pie setup` 建的） → `python3`。
- 两条边界：工具进程的 **cwd 固定在启动时**（TUI 里 `/cd` 不改它，要跟 cwd 走请用绝对路径）；**会话中途改工具文件不生效**，重启 `pie`。

### shell 工具：一个 `.sh` = 一个工具（不装 Python）

环境受限时（没 Python / 不想装包）把 `*.sh` 丢进同一个 `~/.pie/plugins/` 就多一个工具 ——
**一次调用 spawn 一个脚本**，schema 写在 shebang 后面那段注释里，参数走命令行：

```sh
#!/bin/sh
# schema! {
#   "description": ["数一下目录里有多少个文件。"],
#   "parameters": {
#     "type": "object",
#     "properties": { "dir": { "type": "string", "description": "目录（默认 .）" } }
#   }
# }
dir=.
for arg in "$@"; do
    case $arg in
        --dir=*) dir=${arg#*=} ;;
        *) printf '未知参数：%s\n' "$arg" >&2; exit 2 ;;
    esac
done
ls -A "$dir" | wc -l
```

- **schema 住注释里**：`# schema! { … }` 到括号配平为止（`description` 可以是数组；另有
  `parameters` / `timeout_seconds`（默认 120）/ `name`（默认文件名主干））。
- **参数走命令行**：`--名字=值`（名字与 schema 属性名逐字一致，只带这次真给了的，永远 `=` 不空格）。
  私有参数（`[tools.<名字>] _hdc = "…"`，站点配置）走环境 `PIE_CFG_hdc`；环境另外只给
  `PIE_HOME`（数据根）与 `PIE_TOOL_NAME`。
- **stdout = 正文**；stderr 只在 `exit ≠ 0` 时补进正文；失败且静默 → 补一行 `[exit=N]`；超时 / `Esc`
  杀整个进程组；超限与 `bash` 一样全文落盘。
- **没有状态**：一次调用一个进程（要跨调用记东西就自己写 `$PIE_HOME`）；也**不支持**事件订阅（那是
  Python 插件的事）。完整契约：`docs/sh-plugins.md`，示例：`examples/ohos_vision.sh`。

### 扩展：订阅事件 + 改当前实例

同一个插件文件也可以**只当扩展用**（不注册工具）：`session.on(kind, fn)` 订阅会话事件，
回调 `fn(event, S)` 里的 `S` 是**当前会话的代理** —— 属性是只读事实，方法是动作。

```python
# ~/.pie/plugins/no_rm.py —— 拦下危险的 bash 命令
def no_rm(event, S):
    if event.get("name") != "bash":
        return None
    if "rm " in (event.get("arguments") or {}).get("command", ""):
        return "策略拒绝：检测到 rm"     # 返回一句理由 = 否决这次调用
    return None                          # None = 通过

session.on("tool_call", no_rm)
```

- **订阅按名字**（`kind` 就是事件 dict 里的 `type`，`"*"` = 全部）：回合事件 `tool_call` / `tool_result` /
  `message`（一条完整消息组装好了：user / assistant / tool 结果各推一次）/ `answer` / `content_delta` /
  `reasoning_delta`，会话事件 `turn_start` / `turn_done` / `compacted` /
  `cleared` / `model_changed` / `cwd_changed` / `start` / `close`。**没订的不发**（逐字增量默认不订，别把它灌进来）。
- **只有 `tool_call` 能拦**：回调返回字符串 = 否决 —— 那次调用不执行，模型收到 `[策略拒绝] <理由>`
  （历史里仍是一对配好的消息）；返回 `None` = 通过。别的 kind 返回字符串只当写错（忽略），
  回调抛异常一律**当通过**（fail-open）。
- **`S` 能改当前会话**：属性 `S.session_id` / `S.session_path` / `S.cwd` / `S.model` 是事实；
  方法 `S.cancel()`（**当场生效**，回合立刻收尾）、`S.model(…)` / `S.reasoning_effort(…)` /
  `S.compact(mode)` / `S.clear_window()` / `S.reset()`（排到**下一步**生效 —— 回执里的 `effective`
  说清是哪档）。方法白名单就是会话自己那批公开操作，拼错名字会当场 `AttributeError`。
- 加载方式与工具完全一样：同一个目录、同一个宿主进程；也同一个前提（那个解释器里装着 Python 绑定 `pie`）。
- 要按会话存状态就自己用 `S.session_id` 分（宿主是**进程级共享**的，多会话共用一个进程）；
  插件进程里的状态不落盘，`pie` 重启即清空。
- 与 Python 绑定的 `Session.on(kind, cb)` 是**一套语义两种外形**：绑定里回调只收 `event`（没有 `S` ——
  直接就在 Python 进程里，调 `Session` 的方法即可）；插件里的 `S` 只是「隔了一道进程」的那份代理。

## 上下文压缩

长会话不靠「丢老消息」续命：pie 自己做**三级压缩**，把旧内容换成**指针 + 落盘原文**——模型看到的是摘要/预览，原文都在盘上，
**可逆**（`-r` 恢复会话时会把指针展开成完整转录）。

| 级别 | 压的是什么 | 压成什么 |
| --- | --- | --- |
| 工具级 | 最近 `keep_last_steps`（默认 7）个 step 批次**之外**、行数超过 `head+tail`（默认 30+50）的工具输出 | 头尾预览 + `[工具输出全文已保存: <path>]`，全文落盘 |
| 轮次级 | 已完成的回合（最后一个 user 之前的） | 一条摘要 assistant（只留模型最终输出）+ `[轮次原文已保存: <path>]`，原文落盘 |
| 会话级 | 当前窗口的整段历史（system 与旧窗口摘要除外） | 一个窗口块（`~/.pie/windows/window-<hash>`）+ 一条 `[历史窗口: <path>]` 摘要 system 消息（摘要里留头 3 / 尾 5 轮原文）；**只由用户手动 `/clear` 触发** |

- 自动压缩**只看服务端上报的水位**（最近一次 `usage.prompt_tokens`，相对可用输入预算 `context_window - reserved_tokens`，后者就是发给 API 的 `max_tokens`）：
  超过 `soft_ratio`（默认 0.8）就把**工具级 / 轮次级**压到不能再压。**不做 token 估算**——
  本次会话还没发过请求（没有上报）时不压。**会话级（整窗口归档）只由用户手动 `/clear` 触发**：
  换窗口会让当前轮的工作记忆只剩摘要（模型「失忆」），自动做不合适；服务端 400 被认成「上下文超限」时
  只会再强压一次工具级/轮次级，压不动就报错（`log::warn` 提示 `/clear`）。
  TUI 里可以 `/compact [tools|turns|auto]` 手动压一次（不看水位）；`pie --stat "任务"` 跑完会把上下文占用 / 压缩事件 / API 用量打到 stderr。
- 压缩级别**只升不降**；落盘按内容 sha256 寻址（同一份内容只存一次），落在**会话目录**里（`sessions/<id>/context/`），删会话目录即回收。
- 压掉的是**体积**，不是**结构**：被压走的 repl 代码块会集中保留在 system prompt 末尾那节（见上面 repl 那节）；
  `[轮次原文已保存: …]` / `[历史窗口: …]` 这些指针都是**真路径**，模型可以 `read` 回去。
- 目录分工：一个会话 = 一个目录 `sessions/chat-<ts>/`（`meta.json` + `messages.jsonl` + `context/` + `windows/`）；`files/` 是全局图片池。

```toml
[compaction]                 # 写了即开启；整段 `compaction = false` = 完全不压，某级 `false` = 只关那一级
turn         = true          # 轮次级（level 2）：已完成的回合 → 一条摘要（只留 user + 最终输出）；没参数，只能开关
soft_ratio   = 0.8           # 上报的占用超过可用输入预算的这个比例就自动压（各级压到不能再压）

[compaction.tool]            # 工具级（level 1）：工具输出超过 head+tail 行就全文落盘，头/尾留预览
head = 30
tail = 50
keep_last_steps = 7          # 保护窗口：最近 7 个 step 批次不碰（只有工具级有这个概念）

[compaction.session]         # 会话级（level 3）：把历史落成窗口块；摘要里保留头 head / 尾 tail 轮原文
                             # （只影响 `/clear` 与超限兜底；自动压缩不做这一级）
head = 3
tail = 5
```

## SDK（Rust）：`Pie` 一个对象搞定

公开面只有 `Pie`（配置 + 运行时 + 当前会话）。三个惰性 builder 分工：**`chat` 是一条对话、
`spawn` 派生任务、`batch` 变换数据**；细节见 `docs/sdk.md`。

```rust
let p = pie::Pie::new()?.open(Path::new("runs/scenes-v3"))?;  // workspace = 该目录（会话落 `<ws>/.pie_session/`）
// `open` = 有就接上、没就开；断言状态用 `load`（必须已有）/ `at`（必须没有）

// ① 一条主线，跑到收敛（`then` = 一段策略：返回 Some 就再跑一轮，返回 None 就收工）
p.chat("先读 seeds.jsonl 和 notes.md")
 .chat("再扩充 3~5 个场景；重复的先合并；最后更新 notes.md")
 .then(|_, r| async move {
     if r.answer.contains("已无新增") {
         None
     } else {
         Some("再扩充 3~5 个场景；没有新增就回答「已无新增」".to_string())
     }
 })
 .max_turns(6)
 .await?;

// ② 冻经验（可落盘给人审 —— 经验是资产，不是每次现生成的 Blackbox）
let brief = p.brief(3000).await?;

// ③ 扇出：每个子任务一条独立会话，继承经验但不复制历史
let rows = p
    .spawn(scenes)                  // 每条一条受管子会话（= `p.batch(scenes).sessions()`）
    .brief(brief.text())            // 经验包：system prompt 前缀，所有子任务逐字节相同 → 缓存命中
    .max_steps(20)                  // 每条 item 的 token 上界
    .map(|child, s| async move { child.chat(format!("为场景 {} 合成 3 条 task", s.id)).await })
    .concurrency(8)
    .collect_samples()
    .await?;

// ④ 收口交给确定性代码
for row in &rows { println!("{} → {}", row.id, row.session_dir.as_ref().map(|d| d.display().to_string()).unwrap_or_default()); }
```

- **工具集**三处：`p.tools(..)`（这个 `Pie` 之后都用）、`p.clone().tools(..)`（同一条对话整链换）、
  `p.chat(..).tools(..)`（**从这一步起**换，不消耗回合）、`spawn(..).tools(..)`（只这一批子任务）。
  输入两种：`"read,ls"`（按 `--tools` 说明裁内置 + shell 白名单；**`""` = 无工具、`"builtin"` = 全量**）
  或一张 `Registry`（唯一能带自定义/插件工具的入口）。`p.tools(..)` 对**已有**会话也生效（每回合同步进去）。
- **改 system prompt 只有一个入口**：`p.chat(Prompt::system_user("你是评审", "看这段"))` —— 开头的
  `system` 就是发出去那条（照抄，不拼任何层）；会话里落一条 `custom{system}`，`-r` / `/clear` 之后都在。
- `&p` / `p.clone()` = 同一条对话；`p.fork(..)` / `p.spawn(..)` = 独立对话。
- 取消只有一个入口 `p.cancel()`：停这一支（在飞打断 + 本链后续回合不跑 + 派生子任务一起停），
  **不粘滞**（下一次 `chat` 照常），**往下传不往上**；要提前拿句柄用 `p.cancel_handle()`。
- 一条会话同一时刻只跑一条对话流：撞上会拿到 `Error::Busy`（不排队），没有会话时 `Error::NoConv`。

## Python 绑定

构建后 `import pie`（扩展模块是 `pie._pie_rs`，TUI 那堆依赖不进绑定）：

```python
import pie
cfg = pie.Config.load()                          # ~/.pie/config.toml（只改内存，不写盘）
session = pie.Session.ephemeral(cfg, pie.LlmClient(cfg), pie.Registry.builtins(cfg))
answer = session.turn("看看当前目录", on_event=lambda ev: print(ev["type"]))

pie.llm("顺手问一句", config=cfg)                 # 一次性问一句（内部就是 LlmClient.complete）
await pie.allm("异步的那份")                      # 同一语义，跑在进程级 runtime 上（不占线程）
```

`pie.llm(...)` / `pie.allm(...)` 不是另一套 HTTP，而是 `pie.LlmClient.complete` 的最短写法：同样有**重试**、
同样释放 GIL、出错同样抛 `pie.LlmError`（带 `.status`）；`config=None` 就读 `~/.pie/config.toml`，
`model=` / `max_tokens=` 是按次覆盖。要 `usage` / `tool_calls` 用 `LlmClient.complete`，要工具循环 / 流式用 `Session`。

## 构建

### 可执行文件 `pie`

`x86_64-unknown-linux-gnu`（本机默认架构）：

```bash
cargo build --release                 # → target/release/pie
```

`aarch64-unknown-linux-gnu`（交叉编译，用 zig 当 cc，不必装 aarch64 工具链）：

```bash
cargo zigbuild --release --target aarch64-unknown-linux-gnu
# → target/aarch64-unknown-linux-gnu/release/pie
```

- 前置：`cargo install cargo-zigbuild`、`zig` 在 `PATH` 里（`uv pip install ziglang` 也行）、
  `rustup target add aarch64-unknown-linux-gnu`。
- 想压低 glibc 基线就在三元组后面加点号版本（两个架构同理）：
  `--target aarch64-unknown-linux-gnu.2.17` / `--target x86_64-unknown-linux-gnu.2.17`
  （本机默认基线由构建机决定，交叉产物默认 `manylinux_2_17` 一类老基线）。
- 源码在 9p 盘（WSL 的 `/mnt/...`）上时建议把产物放大盘：`CARGO_TARGET_DIR=$HOME/.cache/pie-target`。
- 目标机是 **HarmonyOS / OpenHarmony** 不是这条路（那里用 NDK clang + `build-std`，配在 `.cargo/config.toml`）：
  `cargo build -r --target aarch64-unknown-linux-ohos`。

### Python 绑定（`bindings/pie-py`）

它是 **abi3 扩展**（`pyo3/abi3-py39`）→ **一条 wheel 覆盖 3.9+ 的所有 Python 版本**，产物名固定
`pie-<版本>-cp39-abi3-<平台>.whl`，不必按解释器版本各出一份。

```bash
cd bindings/pie-py

# 本机架构（x86_64-unknown-linux-gnu）
.venv/bin/maturin build --release --out dist

# aarch64-unknown-linux-gnu：交叉编译交给 zig
.venv/bin/maturin build --release --zig --target aarch64-unknown-linux-gnu --out dist-aarch64

# 顺带压 glibc 基线（可选，默认基线由构建机决定）
.venv/bin/maturin build --release --zig --target aarch64-unknown-linux-gnu \
    --compatibility manylinux2014 --out dist-aarch64
```

开发态装进 `pie setup` 建的那个环境（改过 Rust 就要重跑刷新 `.so`）：

```bash
VIRTUAL_ENV=~/.pie/envs/base .venv/bin/maturin develop
```

- abi3 下 `-i` / `--interpreter` 已经**不必给**（它只用来定 ABI 校验用的解释器，产物名不变）。
- 输出的 wheel 装法：`uv pip install --python ~/.pie/envs/base/bin/python dist/pie-*.whl`。
- `cargo build` 直接编 cdylib 会报一堆 Python 符号 undefined —— 一律走 `maturin`。

## 提示词从哪儿取

`SYSTEM.md` / `AGENTS.md` / `MEMORY.md` 按**层**取，层 = `项目根 → … → cwd`（含两端，按路径去重）：

- **项目根**：`-w/--workspace` 显式给；不给就从 cwd 往上找最近的含 `project_root_markers`
  （默认 `[".git"]`，可配成 `[".git", "Cargo.toml"]` 之类；空数组 = 不自动找）的目录。**没有就是没有**，
  不会拿 cwd 兜底，也不认 `.pie`（那是数据根标记）。
- **cwd 层**：就是进程 cwd（`$PWD`），只有 CLI 有（SDK 的库语义不受调用方 cwd 影响）。
- 取法：`SYSTEM.md` / `MEMORY.md` 取**最深一份**（覆盖）；`AGENTS.md` **逐层叠加**（根在前）；
  全局记忆 `<数据根>/memory.md` 永远注入。`/cd` 之后按新 cwd 重算并重拼（项目根没显式给就一起重找）。

## 更多

- `MEMORY.md` —— 项目持久记忆（会话开始时拼进 system prompt：当前状态 / 用户偏好 / 红线 / 待办）
- `docs/internals.md` —— 内部结构、代码约定、已知限制（**改代码前读**）
- `docs/build.md` —— 构建、工具链、代理与 rustls、OHOS 交叉编译与 TUI、踩坑记录
- `docs/CHANGELOG.md` —— 历史决策与变更
