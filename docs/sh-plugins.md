# shell 工具（`shplugin`）—— 契约

> **状态**：已实现（`src/shplugin.rs`，2026-10-26）。示例见 `examples/ohos_vision.sh`
> （最小形状：截一张图、只走 `mktemp -d` + `$PIE_HOME/files/`）。
> 相关：`docs/internals.md`（代码约定）、`MEMORY.md`（当前状态）、`docs/extension.md`（Python 扩展）。

---

## 0. 一句话

**`~/.pie/plugins/` 里丢一个 `*.sh`，模型就多一个工具**：schema 写在 shebang 后面那段注释里，
参数走命令行，stdout 就是工具结果 —— 不需要 Python、不需要装任何包、不需要长活进程。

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

## 1. 位置、加载、命名

- 目录：`<数据根>/plugins/*.sh`（`<数据根>` = `$PIE_HOME` → `./.pie` → `~/.pie`）。
  与 Python 插件**同一个目录**（`.py` 归 `pyplugin`、`.sh` 归 `shplugin`），**存在即加载**、
  不递归、按文件名排序；目录不存在或没有 `*.sh` = 没装（静默，不告警）。
- **一次加载，全程有效**：启动时读一遍文件头，之后一次调用才 spawn 一个脚本。会话中途改脚本
  **下次调用就生效**（注意：改的是 schema 时，模型手上的工具表还是旧的）。
- 工具名 = 文件名主干（`disk_usage.sh` → `disk_usage`），可用 schema 里的 `"name"` 覆盖。
  必须是 `[A-Za-z0-9_-]{1,64}`（OpenAI 对 `function.name` 的硬要求）；与已有工具重名 → 跳过 + 告警。
- 加载失败（没有 schema 块 / JSON 不合法 / 名字非法 / 重名）**只告警、跳过那一个**，不影响会话。

## 2. 契约

### 2.1 schema 块：shebang 后面的注释

**第 1 行必须是 shebang**，`# schema! {` 起、括号配平的那一行止，每行开头的 `#` 与紧跟的
**一个**空格由 pie 剥掉 —— 剥完就是一段原样的 JSON：

```sh
#!/bin/sh
# schema! {
#   "name": "可选的工具名（默认 = 文件名主干）",
#   "description": "一行字符串，或 [\"第一行\", \"第二行\", …]",
#   "parameters": { "type": "object", "properties": { … } },
#   "timeout_seconds": 120
# }
```

| 键 | 缺省 | 说明 |
|---|---|---|
| `description` | 空串 | 字符串或字符串数组（数组按 `\n` 拼）——**模型的唯一说明书**，别省 |
| `parameters` | `{"type":"object","properties":{}}` | 直接发给模型的 JSON Schema |
| `timeout_seconds` | `120` | pie 多久后杀掉它（`[tools.<名字>] _timeout_seconds` 能覆盖） |
| `name` | 文件名主干 | 覆盖工具名 |

为什么放注释里而不是另开清单文件：**脚本自己就是全部事实**。`./tool.sh` 手工跑与 pie 加载
看到的是同一份文件；注释对 shell 完全无副作用；拷一个文件就走。

### 2.2 参数：模型给的走命令行，站点配置走环境

```
--<参数名>=<值>      模型给的（= schema 里的 properties，名字逐字一致；只带这次真给了的）
PIE_ARG_<参数名>     同一份参数的兼容通道（老脚本用；新脚本别依赖）
stdin 一行 JSON      {"args": {…}, "state": {…}}（数组/对象只能从这儿拿）
PIE_HOME             数据根（脚本要往 files/ 放产物时用；`pie files rm` 认得那个位置）
PIE_TOOL             自己的工具名
PIE_STATE_DIR        $PIE_HOME/state/<工具名>/（跨调用缓存的唯一去处，存在即建）
PIE_PLUGIN_DIR       本插件所在目录
PIE_SESSION_ID       当前会话的 id（`sessions/<id>/` 的目录名）
PIE_SESSION_DIR      当前会话的目录（**存在即建**：首次 save 之前它本来不存在）
```

规则细节：

- **只带这次调用里真的给了的参数**（模型没给 = 不带那一条，脚本自己的默认值说话；
  JSON `null` 也算没给）。所以 schema 里写了 `"default": 60`，脚本里的默认值也得是 60
  —— 两处要一致，这是唯一**需要作者自律**的地方。
- 值的字符串化只有一条规矩：字符串原样，其余按 JSON 字面量 —— `--loud=true`、
  `--max_items=20`、`--tags=["a","b"]`（数组/对象要自己 `jq`/`sed` 解析）。
- **总是 `--名字=值` 形式**，不写 `--名字 值`：值可以是空串、可以带空格/引号/换行、
  可以以 `-` 开头，脚本侧也不用管 `$2` 被吃掉的问题。
- 参数名可能带下划线（`--max_items=20`）：**不做 `-`/`_` 转换**，schema 里叫什么这里就
  是什么 —— 一条对不上的参数只会静默退回默认值，所以宁可不做花样。
- 私有参数 `_hdc` 照样 `--_hdc=…` 送（另给 `PIE_ARG__hdc`）。
- **`stdin` 是一行 compact JSON**：`{"args": {…}, "state": {…}}`（契约 v3）。
  `args` 是这次调用的完整参数（数组/对象只能从这儿拿，`$(cat)` 或 `jq` 自取）；
  `state` 是这个会话里该工具上次交回来的状态（没有就是 `{}`）。脚本可以不读 stdin。
- `cwd` 跟着 pie 走（`/cd` 之后也是新目录）。

### 2.3 输出、成败、超时

| | |
|---|---|
| stdout | **正文**（可选头区是 `header! { … }` 块 + 空行 + 正文，见 `header-protocol`） |
| stderr | **并进正文**（`dup2`，与 `bash` 一致；顺序稳定） |
| `exit != 0` | 失败（TUI 画 ✗，`status` 落进会话文件） |
| 失败且**什么也没输出** | pie 自动补 `header! { "status": "failed" }`（否则模型只拿到空串） |
| 超时 | 杀**整个进程组**（`timeout_seconds`）；回一句「超过 Ns 超时」并标失败 |
| `Esc` 取消 | 杀整个进程组，回 `CANCEL_TEXT`（与 `bash` 同一条收尾路径） |
| 输出超限 | `[tools.<名字>] _max_lines` / `_max_bytes` 截断 + **全文落盘**（与 `bash` 同一套 `ToolBody::fit`） |

**交附件**：头区里写 `attachments`（路径 / 路径数组 / `{"path": …, "purpose": …}`）。
它是**宿主消费的键**（与 `state` 同款）：pie 读出来就从头区摘掉（模型看不到那行 JSON），
按扩展名解析成图 / 文档，跟 `read` 读到图走同一条投递路 —— 脚本因此不需要知道 Files API 存在，
模型也不必再 `read` 一遍截图。认不出的扩展名 / 文件不在 → 只告警跳过（不是脚本失败）。

**会话级状态**：一次调用一个进程，但有两条通道给「要跟着这次对话活下来」的那几行：

- **进**：`stdin` 的 `"state"` 字段（上次交回来的那份，没有就是 `{}`）；
- **出**：头区 `header! { "state": { … } }` —— 宿主**摘掉它**（模型看不到，这是工具的内部记账）
  存进会话的 `meta["state"][<工具名>]`，下次调用再递回来。

它跟着**会话**走（`-r` 回来还在、会话目录被搬走也跟着），跟「工具级缓存」是两回事：
后者（索引、token、下载物）仍旧自己往 `$PIE_HOME/state/<工具名>/`（`PIE_STATE_DIR`）里写。

两类文件别混（示例就按这个来）：

| | 放哪 | 例子 |
|---|---|---|
| **跨调用的状态**（就那几行，要活过本次调用） | `$PIE_HOME/state/<工具名>/` | 「上次看到哪些元素」（算 `[变化]` 用） |
| **一次调用内的临时件**（用完就删） | `mktemp -d` / `$TMPDIR` | `ohos_vision` 拉回来的那张原图（最后 `mv` 进 `files/`） |
| **产物**（要能 `read`、要能被 `pie files rm` 认） | `$PIE_HOME/files/`（内容寻址） | 截图、`dumpLayout` 的落盘件 |

⚠ 没有跨调用状态就别造状态目录（`ohos_vision` 一个文件都不留，全在 `mktemp -d` 里）；
`$PIE_HOME` 根下堆临时文件没人替你清。

实现分工（给改代码的人看）：这条进程管线**整条住 `src/shplugin.rs`**（`spawn_script` / `wait_script`：
exec 认 shebang、退 `sh`、两根管道、超时与取消杀组），**不借 `bash` 工具那一套** —— 那个是
「一条命令、一条流、`bash -c`」，这个是「一个脚本文件、两根流、exec」，形似但不同一件事。
两边真正共用的只有两条约定：杀进程组的原语（`cancel::kill_group`）与退出码口径（`tools::exit_code`）。

## 3. 为什么参数走命令行，而不是环境变量（权衡）

最初的设计（见 `pie.patch`）是**全部走环境变量**：`PIE_ARG_query` / `PIE_ARG__hdc`，另加
stdin 一行 JSON 作为「完整参数」的通道。改成「参数走 argv、私有参数走环境」的理由：

**支持 argv 的**

1. **一次调用自解释**。`ps` / `set -x` / 日志里看到的就是
   `computer_use --query=删除 --max_items=20` —— 拷出来就能手工重跑。这恰恰是
   「用 shell 写工具」的理由（环境受限 → 一切都该能用手边的工具复现）；环境变量版的复现
   需要先记住一张「`query` ↔ `PIE_ARG_query`」的映射表。
2. **分层天然**：模型给的（这次调用的输入）与环境给的（站点配置 / 数据根）本来就是两回事，
   一条规则说清了 —— `_` 开头的键是站点配置 → 环境；其余 → 命令行。而 env 版里
   `PIE_ARG_query` 与 `PIE_ARG__hdc` 只差两个下划线，语义靠命名约定维系。
3. **没有引号问题**：参数是独立 argv 元素，spawn 时**不经过 shell**（`sh -c`），
   空格 / 单双引号 / 换行 / `$` / 以 `-` 开头，原样到脚本里。
4. **数组可以重复给**（将来要支持 `--tag=a --tag=b` 就是现成的），env 版必须塞 JSON。
5. **一次调用一份**，按次覆盖（`_timeout_seconds`）时不用发明「环境变量怎么写才不会串到
   下一次调用」这类规矩。

**反对 argv（以及我们因此保留的）**

1. **每个脚本都得自己解析**（`while [ $# -gt 0 ]; case …`，约 10 行），而 env 版一行
   `${PIE_ARG_query:-}` 就完了 —— 这是真实的成本，缓解办法是「`--名=值` 一种形状 + 文档里
   给模板」，而不是再去发明一层 getopt。
2. **类型只剩字符串**：布尔只能 `--loud=true`（脚本里 `[ "$loud" = true ]`），数字要自己校验。
   env 版也一样，所以不算亏。
3. **复杂值不好看**：数组/对象走 `--tags=["a","b"]`，脚本要 `jq`。真有这需求时它本来也得
   依赖 `jq`，可以接受；**不要**为此再加一条 stdin JSON 通道 —— 两条通道必然分叉
   （哪条优先？两条不一致时谁对？），而 argv 已经够表达。
4. **参数多起来命令行会变长**（几百个字符），`ps` 看起来吵 —— 但 shell 工具的参数本来是个位数。

结论：**argv 为主轴**（可观察、可复现、无引号风险），**环境只承载「不属于这次调用」的东西**
（站点配置 `PIE_CFG_*` 与环境事实 `PIE_HOME` / `PIE_TOOL_NAME`）。**没有** stdin JSON 通道。

如果想手工调试又不想记参数：脚本自己认位置参数即可（`examples/computer_use_ohos.py` 的
`python computer_use_ohos.py /path/dump.json` = 只解析本地 dump，不连设备）。

## 4. 与 `pyplugin` 的分工

| | `pyplugin`（`.py`） | `shplugin`（`.sh`） |
|---|---|---|
| 依赖 | 一个装着 `pie` 的解释器（`[python] interpreter` / `envs/base`） | `sh` + 你脚本里用到的东西 |
| 进程 | 一个**长活**宿主装所有工具 | 一次调用一个脚本进程 |
| 跨调用状态 | 进程内存（Python 变量） | 无（要就自己落盘） |
| 事件订阅 / 改会话（`S`） | ✅ | ❌（做不到，也没有计划） |
| 并发一批调用 | 宿主线程池 / 后台 loop | 各起各的进程（本来就并发） |
| 取消 | 杀宿主进程组，下次懒重启 | 杀那个脚本的进程组 |
| 适用 | 要用库、要状态、要 hook | 环境受限、只想包一条现成命令 |

## 5. 已知限制

- 只吃 Unix。起法两种：**可执行就直接 exec**（`#!/bin/bash` 这类 shebang 说了算）；不可执行就用
  **`sh`** 跑它（所以那种情况下只能用 POSIX sh 语法 —— 要 bash 特性请 `chmod +x` 自己写 shebang）。
- schema 只认上面那四个键；`description` / `parameters` 与 Python 工具一样**逐字**发给模型 ——
  写错了模型就看不懂，没有自动纠错。
- 参数错拼（`--qurey=…`）不会报错：脚本自己的 `*)` 分支要不要 `exit 2` 是作者的责任，
  pie 不校验 argv 与 schema 是否一致。
