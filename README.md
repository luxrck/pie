# pie

`pie` 是 [`pi`](https://github.com/earendil-works/pi)（TypeScript 写的 agent harness）的 **Rust 重实现**：一个极简的
agent harness —— 内置 read / edit / **writ** / **bash** 四个工具（`exec` 是第五个，要显式点名才装），
另可加载 **wasm 组件**或**本地可执行文件**当扩展（工具 / 事件钩子 / UI 面板，见「扩展」）。
对外提供 cli 可执行文件、Rust API 库和相应的 Python 绑定。

`exec` 不是「跑一段 Python 就完」的沙箱，而是**本会话的一台长活解释器**（见下面那节）。它是**基础能力**：
默认构建就编进去，运行时缺 IPython 才报错；wasm 扩展执行器仍是 cargo feature（`--features wasm`）。

## 桌面、浏览器与 Server

```sh
# 桌面使用本地 pie 子进程
cargo build
cargo run --manifest-path desktop/Cargo.toml

# Web 使用终端打印的本机链接
cargo run --features web -- server --listen 127.0.0.1:0

# 编辑器等宿主通过 stdin/stdout 交换 JSONL
cargo run -- server
```

内置 TUI 直接调用 Rust。各前端沿用同一会话目录与独占锁。启动链接可以控制本机工具，请勿分享。
详见 [GUI](docs/gui.md)、[JSON-RPC](docs/rpc.md)、[事件与 Hook](docs/events.md)。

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
| `pie setup` | 补齐**作用域根**（有 workspace 就是 `<ws>/.pie`，否则按 `~/.pie`）下缺的默认件：**目录**（`sessions/` / `files/` / `extensions/`）+ 配置 + 全局记忆。**不预设 Python 环境**（2026-12-09 起）：解释器用户自己装，`exec` 只认 `[python] interpreter` / `python3`。已存在不动、幂等 |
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
| `--tools <名单>` | 限制可用工具，如 `read,ls,grep`（内置名 `read/edit/writ/bash/exec` 启用对应工具；其余名字先跟**扩展提供的工具**对（wasm / bin），对不上当 shell 子命令白名单）。**空串 = 一个工具都没有**；`builtin` = 内置全量；不给 = 全量 |
| `--system-prompt <文本或路径>` / `--append-system-prompt <…>` | 替换基础提示 / 追加到 system prompt（可重复） |
| `--mode <text\|json\|transcript>` | 一次性模式的输出格式（默认 `text`） |
| `--stat` | 跑完把 `/stat` 报告（上下文占用 / 压缩事件 / API 用量）打到 stderr |
| `--models` | 列出端点可用模型 id |

`pie <子命令> --help` 看细节。

## exec：会话内持久的 Python 解释器

> `exec` 是**基础能力**：不需要 cargo feature（2026-12-09 起）。它要一个真的 IPython 环境
> （`pie setup` 用 uv 建 `<数据根>/envs/base`），缺了就在调用时报错，不影响编译。
> 默认工具集里**不含**它：要就 `--tools core,exec`。

`exec` 是**同一个进程**里的一台 IPython：变量 / import / 定义跨调用、**跨轮次**都留着。
所以「加载一次、反复掏」这类活儿（大表、模型、连接、子进程）只付一次代价，而不是用 `bash` 每轮重跑一遍。

```python
# 第一次调用
import pandas as pd
df = pd.read_csv("sales.csv")          # 贵的活只做一次

# 下一个 cell、下一轮对话都还在同一个解释器里
df.groupby("month")["amount"].sum()
df.plot()                              # 图存成 PNG，路径写在结果末尾
```

- **结果就是输出**：没有头区、没有状态行（`2026-12-09` 删了 `exec`/`defined`/`new` 那三行——
  模型自己写的代码，它知道里面有什么；那三行反而每次调用都吃一段上下文）。
  想看命名空间就在单元格里敲 `%who`（IPython 自带），或者 `history()` 查本会话跑过的代码。
- **就是个标准 Python REPL**（2026-12-22 起）：**不往命名空间里预置任何东西**（没有 `p`、没有 `progress`）。
  要写 agent 编排就自己 `import pie`（把 `pip install -e <仓库>/bindings/pie-py` 装进 `exec` 用的那个
  解释器）；要加载本地模块先 `sys.path.insert(0, "<仓根>")` 再 `from x.y import …`（cwd 就是本会话 cwd，
  但不能按**文件路径**当模块导 —— 相对导入会失败）。
  `<当前会话>/children/exec` 仍会在账本里（driver 自己写一条 `custom{runtime}`，不依赖 pie 绑定）：
  TUI 的 `/tab exec`、`/info`、`/task` 都看得见（树是递归扫的）。
- **跑着就能看见**：`print` 的输出**实时**追加到工具行正文（`ui::stream`）；跑得久就把它当进度用
  （没有单独的进度 API 了）。流帧是 `{"event":"stream"}`，与应答的 `id` 配对互不干扰。
- **`history()`**：解释器里能拿到**本会话的完整转录**（压缩指针已展开，逐条含角色 / 内容 / 代码 / 落盘全文的路径）
  —— 记不清早先写过什么、跑过什么就查它。
- **图画完能找回来**：matplotlib 的 figure 会存成 PNG（`files/file-<hash>.png`），**路径写在结果正文末尾**
  —— 模型可以 `read` 它、人也可以直接打开；`pie files list` 也认。
- **程序不会因压缩消失**：被压缩带走的 exec 代码块会集中列在 system prompt 末尾那节
  （`__meta__.exec_blocks`）—— 丢的是**体积**（工具输出），留的是**结构**（代码 + 结论）。
- **中断不丢状态**：`Esc` 取消给解释器发 `SIGINT`（命名空间保住），停不住才 `SIGKILL`；输出超限与 `bash` 同款（落盘 + 指针）。
- **解释器从哪来**：`[tools.defaults.exec] _python` → `[python] interpreter` → `python3`（PATH 上的）。
  **不再预设 venv**（2026-12-09 改）：`pie setup` 不建 `envs/base`，环境你自己装 ——
  `pip install ipython matplotlib`（要跑 SDK 编排再加 `pip install -e <仓库>/bindings/pie-py`），
  或者把 `[python] interpreter` 指到你自己的 venv。缺库时工具会把真实的 `ModuleNotFoundError` 回给你。

什么时候该用它：分几段写、边看边改（探查数据 / 调参数 / 试算法）；任务里有**贵的准备**；要**画图**。
反过来，一次性命令（grep / 看目录 / 构建 / 测试）用 `bash` 更直接 —— `bash` 每次都是新进程。

⚠ `pie -r` 恢复会话**不带回**解释器内存（新进程里是空的解释器：只有历史，没有变量）；`history()` 照旧能查到之前跑过的代码。

## 扩展：wasm 组件与 bin 工具

一个目录装下所有扩展：`<数据根>/extensions/`（`pie setup` 会建好，`PIE_HOME` 改了就是那儿）。
**不按目录分派**，而是按 artifact 自己声明的能力分：

| 文件 | 判定 |
| --- | --- |
| `*.wasm` | 组件（哪怕它还有执行位）：导出 `manifest` → 贡献**工具**；导出 `pie:ext/events` → 当**扩展**（常驻，收事件）；两个都导就两样都注册 |
| 其它 + 执行位 | **bin 工具**（`<exec> --schema` 自报 manifest） |
| 其它 | 忽略（目录里放 README / 配置是正常的） |

术语：**扩展** = 一个加载单元；它通过 facet 贡献 **工具** / **事件钩子** / **UI**。
所以「工具」不是目录里的一等公民，而是扩展的一种能力。

⚠ 旧的 **Python / shell 插件**（`@pie.tool` / `*.sh` 放进 `~/.pie/plugins/`）已于 2026-12 整体退役 ——
那套「长活宿主 + 逐行 JSON」的中间层换成了下面两条路：要沙箱 / 跨语言就写 wasm，已经有现成可执行文件就当 bin 工具。

### wasm 组件：一套 WIT，两个 world

接口唯一事实来源是仓库根的 **`wit/pie-v1.wit`**（`package pie:ext@0.1.0`）：

```wit
world tool      { import host; export manifest: func() -> string; export run: func(input: string) -> string; }
world extension { import host; export events; }
```

- **边界是 JSON 串**（不是类型化 record）：入参 `{"args": …, "state": …, "tool": …}`，出参一份
  `{"body", "limits", "state", "attachments", "meta"}` —— 与 bin 工具**同一份形状**（`tools::Reply`），
  工具只交数据，渲染（头区 / 截断 / 落盘 / `saved` 指针）只有宿主一份。
- **`manifest` 由组件自己报**（`{"contract": 1, "tools": [ … ]}`，信封是列表：一个组件可贡献多个工具，
  `run` 靠入参里的 `tool` 分派）。**没有旁边的 `.json` sidecar** —— 改名 / 拷漏都是静默降级，
  和代码放一起才不会漂。
- **host 能给什么**（`import host`）：`session()`（只读投影）/ `is-cancelled()` / `sleep(ms)`（有界，
  取消提前返回）/ `state()` / `call-tool(name, args)`（嵌套调别的工具，深 4 层、不许调自己）/
  `log` / `notify` / `status`（状态栏具名段）/ `progress`（消息流里就地刷新的一个块）/
  `tab-open|tab-push|tab-focus|tab-close`（自己的面板，`/tab` 切）/ `select|confirm|input`（模态问用户）。
- **`events` facet**：`on-tool-call`（返回理由 = **否决**这次调用，`none` = 通过）、`on-key`
  （拦快捷键，返回 `true` = 消费掉）。⚠ 宿主**永不给** `ctrl+c` / `ctrl+d` / `esc`（用户的停止 / 退出通道）。
- **沙箱默认**：stdout / stderr 丢弃（要输出用 `host.log`）、无 env、无网络、`cwd` 只读预开；
  取消靠 `is-cancelled()` 轮询，**硬超时靠 epoch**（死循环 guest 会被打死，不卡主进程）。
  「等用户回答」**不计入**超时预算。
- 示例：`examples/wasm-safe-bash/`（跑 shell 命令，命中 `rm` 先 `host.confirm` 问用户；问不到就不跑）。

```bash
rustup target add wasm32-wasip2
cargo build --release --target wasm32-wasip2          # → target/wasm32-wasip2/release/*.wasm
cp target/wasm32-wasip2/release/wasm_safe_bash.wasm  ~/.pie/extensions/safe_bash.wasm
```

⚠ 执行器是 **cargo feature**（`wasm`，默认**不**编：要编 cranelift，体积与编译时间都明显上涨）：
`cargo build --release --features wasm`。没开这个 feature 的构建里 `.wasm` 一律不加载（告警一句）。

### bin 工具：任何可执行文件

```sh
# 1) 自报 manifest：exit 0 + stdout 一份 JSON
./disk_usage --schema
# {"contract":1,"name":"disk_usage","description":"数一下目录里有多少个文件。",
#  "parameters":{"type":"object","properties":{"dir":{"type":"string"}}},"timeout_seconds":120}

# 2) 被调用：入参只走 stdin（一行 JSON），出参是 stdout 一份 JSON + exit code
echo '{"args":{"dir":"/tmp"},"config":{},"state":{},"tool":"disk_usage"}' | ./disk_usage
# {"body":"42","meta":{"scanned":1}}
```

- **`exit code` 是成败唯一权威**：`0` = ok、非 0 = failed、被信号杀 = cancelled、超时宿主记。
- **stdout 必须是 JSON**（`serde(deny_unknown_fields)`，键打错直接报错）：`body`（字符串，或
  `{"content": "预览", "spill": "/路径"}` 自己落全文）、`limits`（落盘预算，`{"lines": 0}` = 全文落盘
  正文空）、`state`（跨调用状态，下次经 stdin 递回）、`attachments`（图 / 文档路径，**绝不传字节**）、
  `meta`（自定义头区键，宿主渲染）。键全部可选，`{}` 也是合法回执。
- **stderr 并进正文**（与 `bash` 一致）；失败也要给 JSON（`{"body": "为什么失败"}` + 非 0 最常用）。
- 环境：`PIE_HOME` / `PIE_TOOL_NAME` / `PIE_STATE_DIR`（`<数据根>/state/<工具名>/`）/ `PIE_SESSION_DIR`，
  `cwd` 跟着 pie 走。**`[tools.defaults.<名字>]` 整张表原样进 `config`**（站点级配置：路径 / 设备号 …）；
  参数默认值也走它（键名 = 参数名，比如 `timeout_seconds`，宿主注入 `args`，模型显式给的优先）。
- 示例：`examples/computer_use.py`（鸿蒙设备操作：控件树 / 截图 / 点按 / 输入，附件走 `attachments`）；
  一键部署包（工具 + 设备侧 onscreen + `setup.sh`）在 `pie-cu/`。

### 写扩展要知道的三件事

- **一个扩展一套状态**：跨调用能活下来的只有**会话里的 state 槽**（wasm 用 `host.state()`，
  bin 用出参 / 入参的 `state`），跟着会话走 —— `-r` 回来还在。进程内变量不要指望。
- **别写 stdout**（wasm 直接丢弃；bin 的 stdout 是协议），要说话用 `log` / `notify` / `status`。
- **坏掉不炸会话**：加载时 manifest / 组件不合法 → **只跳过那一个 + 一条告警**，会话照跑；
  运行时 trap / 非法 JSON → 那次调用失败（正文里给原文 + 一句怎么改）。

## 上下文压缩

长会话不靠「丢老消息」续命：pie 自己做**三级压缩**，把旧内容换成**指针 + 落盘原文**——模型看到的是摘要/预览，原文都在盘上，
**可逆**（`-r` 恢复会话时会把指针展开成完整转录）。**默认不开**：要压得在配置里写 `[compaction]`
（没写 `[compaction]` 等于 `compaction = false`，手动 `/compact` 也会回一句“未配置”）。

| 级别 | 压的是什么 | 压成什么 |
| --- | --- | --- |
| 工具级 | 最近 `keep_last_steps`（默认 7）个 step 批次**之外**、行数超过 `head+tail`（默认 30+50）的工具输出 | 头尾预览 + `[工具输出全文已保存: <path>]`，全文落盘 |
| 轮次级 | 已完成的回合（最后一个 user 之前的） | 一条摘要 assistant（只留模型最终输出）+ `[轮次原文已保存: <path>]`，原文落盘 |
| 会话级 | 当前窗口的整段历史（system 与旧窗口摘要除外） | 一个窗口块（`<会话>/windows/window-<hash>`）+ 一条 `[历史窗口: <path>]` 摘要 system 消息（摘要里留头 3 / 尾 5 轮原文）；**只由用户手动 `/clear` 触发** |

- 自动压缩**只看服务端上报的水位**（最近一次 `usage.prompt_tokens`，相对可用输入预算 `context_window - reserved_tokens`，后者就是发给 API 的 `max_tokens`）：
  超过 `soft_ratio`（默认 0.8）就把**工具级 / 轮次级**压到不能再压。**不做 token 估算**——
  本次会话还没发过请求（没有上报）时不压。**会话级（整窗口归档）只由用户手动 `/clear` 触发**：
  换窗口会让当前轮的工作记忆只剩摘要（模型「失忆」），自动做不合适；服务端 400 被认成「上下文超限」时
  只会再强压一次工具级/轮次级，压不动就报错（`notice::warn` 提示 `/clear`）。
  TUI 里可以 `/compact [tools|turns|auto]` 手动压一次（不看水位）；`pie --stat "任务"` 跑完会把上下文占用 / 压缩事件 / API 用量打到 stderr。
- 压缩级别**只升不降**；落盘按内容 sha256 寻址（同一份内容只存一次），落在**会话目录**里（`sessions/<id>/context/`），删会话目录即回收。
- 压掉的是**体积**，不是**结构**：被压走的 exec 代码块会集中保留在 system prompt 末尾那节（见上面 exec 那节）；
  `[轮次原文已保存: …]` / `[历史窗口: …]` 这些指针都是**真路径**，模型可以 `read` 回去。
- 目录分工：一个会话 = 一个目录 `sessions/chat-<ts>/`（真相只有 `session.jsonl`：首行 header + append-only 条目流；
  旁边 `context/` 放压缩原文、`windows/` 放 `/clear` 的窗口块、`files/` 放图 / 文档副本）；
  `<数据根>/files/` 是**没有会话语境**时的全局池。删会话目录即回收。

```toml
[compaction]                 # **默认不压**（不写这一段 = `compaction = false`）；写了即开启，某级 `false` = 只关那一级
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

公开面只有 `Pie`（配置 + 运行时 + 当前会话）＋ 一个惰性链式入口 **`chat`**（一条对话）；
**扇出不在库里**：每条样本自己 `p.fork(..)` 拿句柄，并发/限流/续跑/进度用 tokio 或 asyncio 写
（2026-12-11 删了 `Batch` / `spawn` / 去重器）；细节见 `docs/sdk.md`。

```rust
let p = pie::Pie::open(Path::new("runs/scenes-v3"), pie::Attach::Latest)?;  // = CLI 的 `-r`
// `Attach::Latest` 接上次、`New` 总是新建、`Id("c03")` 按名字、`Dir(&p)` 按路径；
// 配置、scope 根、会话目录全跟这个 workspace 走（`<ws>/.pie/sessions/<id>/`）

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
let brief = p.brief(3000).await?;   // `pie::Brief`：正文 + 8 位 sha（同版 brief 的子会话共享一个快照文件）

// ③ 扇出：每条样本一个句柄（`children/<名字>/`），并发用 tokio 自己管
let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(8));
let mut set = tokio::task::JoinSet::new();
for s in scenes {
    let child = p.fork(pie::Inherit::Brief(&brief), pie::Name::Id(&s.id))?;
    let sem = sem.clone();
    set.spawn(async move {
        let _slot = sem.acquire().await;
        let text = child.chat(format!("为场景 {} 合成 3 条 task", s.id)).await?;
        Ok::<_, pie::Error>((s.id, text.text, child.session_dir()))
    });
}
while let Some(done) = set.join_next().await { /* 自己收集 / 计数 / 落盘 */ }
```

- **工具集**三处：`p.tools(..)`（这个 `Pie` 之后都用）、`p.clone().tools(..)`（同一条对话整链换）、
  `p.chat(..).tools(..)`（**从这一步起**换，不消耗回合）；子会话上同样是 `.tools(..)`。
  输入两种：`"read,ls"`（按 `--tools` 说明裁内置 + shell 白名单；**`""` = 无工具、`"builtin"` = 全量**）
  或一张 `Registry`（唯一能带**扩展提供的工具**的入口）。`p.tools(..)` 对**已有**会话也生效（每回合同步进去）。
- **改 system prompt 只有一个入口**：`p.chat(Prompt::system_user("你是评审", "看这段"))` —— 开头的
  `system` 就是发出去那条（照抄，不拼任何层）；会话里落一条 `custom{system}`，`-r` / `/clear` 之后都在。
- `&p` / `p.clone()` = 同一条对话；`p.fork(..)` = 独立对话（扇出就是它，一条样本一个）。
- 取消只有一个入口 `p.cancel()`：停这一支（在飞打断 + 本链后续回合不跑 + 派生子任务一起停），
  **不粘滞**（下一次 `chat` 照常），**往下传不往上**。要在回合前先留一个句柄用 `Session::cancel_handle()`
  （`Pie` 只有 `cancel()` / `is_cancelled()`）。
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

上面那套是最底层的写法；日常用 SDK 那一层（与 Rust 的 `Pie` 同一个东西）：
`pie.Pie(config=cfg).at("runs/x")` / `.chat("…")` / `.fork(name=…)`，另有 `pie.Registry`（工具集，
含 `<数据根>/extensions/` 里加载的扩展工具）与 `pie.Tool`（用 Python 写一个工具，进程内注册）。
扇出自己写两行：`p.fork(name=s["id"])` + `asyncio.gather(..)`（见 `bindings/pie-py/examples/fanout.py`）。
它能做的、不能做的（可以少绑，**不能自己长新语义**）见 `docs/python-bindings.md`。

## 构建

### 可执行文件 `pie`

`x86_64-unknown-linux-gnu`（本机默认架构）：

```bash
cargo build --release                 # → target/release/pie（默认：cli + tui）
cargo build --release --features wasm   # 带上 wasm 扩展执行器（exec 不需要 feature）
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
- 目标机是 **HarmonyOS / OpenHarmony** 不是这条路（那里用 NDK clang + `build-std`，配在
  `.cargo/config.ohos.toml`；**要显式带 `--config`** —— `build-std` 是全局的，放默认配置会连累所有交叉编译）：
  `cargo --config .cargo/config.ohos.toml build -r --target aarch64-unknown-linux-ohos`。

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
  全局记忆 `<数据根>/memory.md` 永远注入（但仅在 `memory = true` 时这一节才存在）。`/cd` 之后按新 cwd
  重算并重拼（项目根没显式给就一起重找）。
- **记忆默认关**（`memory = false`）：`memory` 那一节**整节不存在**（连那两个文件都不读），
  `AGENTS.md` / `SYSTEM.md` 不受影响。要记忆就在配置里写 `memory = true`；SDK 写 `Pie::memory(true)`，
  ⚠ 要放在 `.at(..)` **之前**（提示词只在建会话 / 重建时拼）。

## 更多

- `MEMORY.md` —— 项目持久记忆（会话开始时拼进 system prompt：当前状态 / 用户偏好 / 红线 / 待办）
- `docs/internals.md` —— 内部结构、代码约定、已知限制（**改代码前读**）
- `docs/wasm-extension.md` —— wasm 扩展：`Ctx` / WIT / host 能力面 / UI / 取消与 epoch / 实测记录
- `docs/tool-contract.md` —— 工具契约（bin 工具的 `--schema` / stdin / 出参 JSON）
- `docs/sdk.md` —— `Pie` / `Chat` 的 API 面与设计原则（SDK 侧）
- [docs/rpc.md](docs/rpc.md) —— Server 接口、传输与交互回执
- `docs/build.md` —— 构建、工具链、代理与 rustls、OHOS 交叉编译与 TUI、踩坑记录
- `docs/CHANGELOG.md` —— 历史决策与变更
- `wit/pie-v1.wit` —— 扩展接口的唯一事实来源（两个 world：`tool` / `extension`）
