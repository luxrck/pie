# pie：工具契约（bin tool / wasm tool）—— 设计稿

> **状态**：L1（`--schema`）**已实现**（`crates/core/src/tools/bintool.rs`）；L3（从 `--help` 推导）**未实现**。本稿定了「工具怎么向 pie 自我介绍、怎么接参数、怎么交结果」。
> ✅ `shplugin` / `pyplugin` 已于 2026-12 删除（`docs/sh-plugins.md` 一并删），本稿是它们的替代品之一
> （另一半是 `docs/wasm-extension.md`）。
> 相关：`docs/internals.md`（代码约定）、`docs/extension.md`（事件 / `S` 代理，仍有效）、`MEMORY.md`。
>
> wasm 执行器（`wasmtime` + WIT）是**第二个执行器，共用本文第 2、7、8 节**；它的 manifest 来自
> 组件自己的 `export manifest: func() -> string`（形状与 `--schema` 的单条**同一份**，信封是列表——
> 一个组件可以贡献多个工具），实例生命周期与扩展面见 **`docs/wasm-extension.md`**（`Ctx` / Registry /
> WIT v1 / 取消 / UI 推拉）。

---

## 0. 一句话

**一个可执行文件 = 一个工具。** 三件事各自只有一条路：

| | 怎么问 | 怎么答 |
| --- | --- | --- |
| **manifest**（schema 是什么） | **两层**：`--schema`（L1，我们自己的工具）> 从 `--help` 推导（L3，外部 CLI） | JSON |
| **入参** | **L1 只走 stdin**（一行 JSON）；L3 走 argv（那是外部 CLI 的语言） | — |
| **出参** | — | **stdout 一份 JSON**（`body` / `state` / `attachments` / `meta`）+ exit code |

`.sh` 插件、`.py` 插件、`dylib`、JSON-lines 长活宿主都不在这条路上。

**放哪儿**：`<数据根>/extensions/`，**与 wasm 扩展混装**。一个目录、按 artifact 自己声明的
能力分派（`crates/core/src/extensions.rs`）：`.wasm` 看导出的 facet（`manifest` = 工具 → 一个组件可以报**多个** /
`pie:ext/events` = 扩展），native 可执行文件（`--schema`）就是一个 bin 工具。不按目录分 ——
放错目录的失败最难查，而 artifact 明明能自报。

| 文件 | 判定 |
| --- | --- |
| `*.wasm` | 组件（哪怕它有执行位） |
| 其它 + 执行位 | bin 工具 |
| 其它 | 忽略（README / 配置文件是正常的） |

---

## 1. 为什么换掉 `pyplugin` / `shplugin`

不是为了 wasm，是为了**取消中间层**：

| 现在 | 代价 |
| --- | --- |
| `pyplugin.rs` 1457 + `pyhost.rs` 707 行 | 一行一 JSON 的传输、`_Proxy` 白名单、清单握手、懒重启、线程池——都在维护「Rust ↔ Python 形状一致」 |
| 加一个能力 | 改 3 处（Rust 侧 match 臂、宿主的 JSON 编码、`_tool.py` 的白名单），**没有一处会因为漏改而报错**（`extension.md §7.1` 自己记了「两边一定会漂」） |
| 插件 schema 是 `parameters: Option<Value>` **原样透传**（`pyplugin.rs:334`） | 零校验：作者写错就是模型看不明白，没有任何 lint 入口 |
| 插件工具就是「一次性调用」 | 却要为它维持一个长活宿主进程 |

工具本来就是「一次调用、一个结果」，所以它天生就是一个进程；**常驻只在扩展（事件回调 / TUI 渲染）那一档才有意义** —— 那部分留给 wasm 实例，不混进工具。

---

## 2. manifest：两层发现（**L2 `@schema` 已去掉**）

### 2.1 只有两层，判据是「谁写的这个工具」

| 层 | 来源 | 形态 | 谁用 |
| --- | --- | --- | --- |
| **L1** `--schema` | `<exec> --schema` 的 stdout（一整份 JSON manifest） | 任意 JSON Schema、可多行、可带工具级旋钮 | **我们自己写的工具**（任何语言）；也由 proc-macro 生成 |
| **L3** 推导 | 直接读 `--help`（clap 方言的 5 种排版） | 名字 / 有无占位符 / 必填 / 枚举 / 默认值（类型靠 `[int]` 标记） | **外部现成 CLI**（`rg`、`git`…），作者不为 pie 做任何事 |

**为什么去掉原来的 L2（`@schema`，参数级嵌在 help 里）**：它只对「我们自己写的裸 CLI」有意义 ——
而那种情况本来就该直接写 L1。留着它等于给同一件事开两个口子，而且它把机器协议塞进了人类文档
（help 里多一坨单行 JSON，还得处理缩进 / 折行 / join 回来）。**一个工具只有一条路**：

```
我们自己写 → L1（--schema）        （哪怕只有一个参数）
外部现成 CLI → L3（--help 推导）    （作者零成本）
```

### 2.2 发现顺序

```
试 <exec> --schema        ← L1 是首选：exit 0 且 stdout 是合法 manifest → 用它，结束
  └ 不行（非 0 / 不是 JSON）→ 读 <exec> --help，按 L3 推导
```

为什么不用「先读 help 看有没有 `--schema` 这一行」（旧设计）：L2 去掉之后，**L1 工具根本不需要
`--help`** —— 为它先读一次 help 是白花一次 spawn。反过来，L3 工具（外部 CLI）多付一次失败的
`--schema`（clap 会 `unexpected argument` + 退出码 2，约 2ms），一次性、进程内缓存。

| 工具 | spawn 次数（进程内首次加载时） |
| --- | --- |
| L1 | 1 |
| L3 | 2 |

结果**进程内缓存**，不做磁盘缓存（避免 mtime/size 失效逻辑）。

### 2.3 硬规则

1. **声明坏了不降级**：`--schema` 输出不是合法 JSON / 缺 `parameters` / `contract` 不认识
   → **跳过这个工具 + 告警**，不回退到 L3。
   理由：出参坏了只坏这一次（还能把原文回显给作者看），**schema 坏了是每一次调用都错**；
   「这个工具不加载」是显式可见的失败。整体仍是「拦不住就往过放」：跳过的是**这一个工具**。
2. **名字合法**：`[A-Za-z0-9_-]{1,64}`（OpenAI 对 `function.name` 的硬要求）。缺省 = 文件名主干。

### 2.4 manifest 的形状

```jsonc
// <exec> --schema  → stdout，exit 0
{
  "contract": 1,                   // 必须；只认 1
  "name": "disk_usage",            // 缺省 = 文件名主干；必须匹配 [A-Za-z0-9_-]{1,64}
  "description": "数一下目录里有多少个文件。",
  "parameters": { "type": "object", "properties": { … }, "required": [ … ] },  // 必须有（不接参数写 {}）
  "timeout_seconds": 120           // 可选：工具自报的缺省超时（秒，`0` = 不限时）
}
```

超时的优先级（从高到低）：**调用参数 `timeout_seconds`**（宿主给每个动态工具的 schema 里加了这个参数，
模型能给、也能被配置注入默认值）> **`[tools.defaults.<name>] timeout_seconds`**（注入进 args）> **manifest 里
自报的这个数** > **120s**。工具**收不到**这个参数：宿主算完超时就从 `args` 里摘掉（§7.4）。

其余工具级配置（私有参数取值 / 站点配置）**继续走 `[tools.defaults.<name>]`**，而且**不进 `args` 的私有通道**——
整张表原样进调用载荷的 `config`（见 §7.4）。

---

## 3. L3：从 `--help` 推导（clap 方言）

### 3.1 能推 / 不能推

| 信息 | 有没有 | 例子 |
| --- | --- | --- |
| 长名 / 短名 | ✅ | `-m, --model <MODEL>` |
| 描述 | ✅ | 整段（含 Markdown） |
| 有无占位符（= 是开关还是带值） | ✅ | `--stat` vs `--max <MAX>` |
| 枚举 | ✅ 两种排版 | `[possible values: off, none]` / `Possible values:` 列表（带每值描述） |
| 默认值 | ✅ | `[default: text]` |
| 必填（选项） | ⚠️ 只在 `Usage:` 行里，选项列表里没标记 | — |
| **标量类型**（int / number） | ❌ 占位符是作者起的名字 | 靠 `[int]` 标记（§6） |
| **选项多值**（`Vec<String>`） | ❌ **实测看不出** | 靠 `[T[]]` 标记（§6） |
| 互斥 / 依赖 / 条件必填 | ❌ | 工具自己报错 |
| 嵌套 / 判别式联合（`oneOf`） | ❌ | 那个工具该写成 **L1** |

`Vec<String>` 那条是实测的：`pie --help` 里 `--append-system-prompt`（Rust 侧是 `Vec<String>`）
渲染成 `<APPEND_SYSTEM_PROMPT>`，**与标量逐字相同**，没有 `...`，也没有 `[multiple]`。

### 3.2 要处理的排版（全部来自 `pie --help` 实测）

1. 单行内联：`-h, --help  Print help`（描述短）
2. 换行式：选项行 + 缩进描述（描述长时 clap 自己切）
3. 段落内枚举：`[possible values: off, none, …]`
4. 列表式枚举 + 默认值：
   ```
   --mode <MODE>
          Possible values:
          - text:  只输出答案本身（…）
          [default: text]
   ```
5. `Commands:` / `Arguments:` 段

### 3.3 折行：clap 在管道下不折（L3 解析的前提）

**实测：stdout 是管道时，clap 既不读 `COLUMNS` 也不折行** —— `COLUMNS=60` 与 `COLUMNS=120`
输出逐字相同；`pie --help` 里一行 200+ 字符的 `--tools` 描述原样输出不断行。pie 永远是管道
spawn，所以 clap 侧天然安全。

⚠ 只对 clap 成立。别的语言的 help 渲染器（如 argparse 默认按 80 列折行）**必须显式关掉折行**
（argparse：`RawDescriptionHelpFormatter`），否则 §4 的单行 JSON 会被打断（解析侧还有一层
「按行 join」兜底，见 §4.3）。

### 3.4 判据：什么时候**放弃** L3

- 解析出 **0 个选项** → 跳过 + 告警（说明它不是 clap 方言，别硬猜）
- 出现 `Commands:`（除 `help` 外）→ 跳过 + 告警（v1 不支持子命令，拍平会丢语义）
- v1 **不支持位置参数**：工具的参数必须都是 `--name` 形式（模型永远按名字给参数，位置序没有意义）

### 3.5 作者纪律

- **开关不要 `default: true`**：开关只能靠「出现 / 不出现」表达，默认开的开关就没法关。
  要能关就写成 `--no-xxx`（clap `ArgAction::SetFalse`）或走 §7.4 的显式带值形状。
  检测到「无占位符 + `[default: true]`」→ 告警。

---

## 5. L1：`--schema`（整份 manifest）

### 5.1 什么时候用

- schema 需要**多行**、需要工具级旋钮，或想一次声明完；
- **工具不是 Rust/clap 写的**：任何语言实现一个 `--schema` 就能参与，不用伪造 clap 的排版
  —— 这是保留 L1 的最强理由；
- 由 proc-macro / 代码生成器输出（同一份 clap struct 生成 help 与 `--schema`，不重复描述）。

### 5.2 硬约束

1. **确定性**：同一个二进制两次 `--schema` 必须**逐字相同**。
   不许读时钟、不许列设备、不许联网 —— 它的输出是**每次请求**的工具定义（prompt 前缀的一部分），
   变了就等于缓存全废 + 行为不可复现。
2. **无副作用**：加载时会被执行一次，不能做真活。
3. **exit 0 + stdout 是 JSON**；其它情况按 §2.3「坏了不降级」处理。

### 5.3 不需要在 `--help` 里露出来

发现顺序（§2.2）是**直接试 `--schema`**，不看 `--help`（L2 去掉之后 L1 工具根本不需要 help）。
所以 `--schema` 想 `hide` 就 `hide`，不影响加载。

### 5.4 已落地（2026-12）

`crates/core/src/tools/bintool.rs`。三条值得记：
- **探测有上限**（5s）：它跑在启动路径上，卡住的工具不能把 pie 拖死；读管道用线程先读空，
  否则「子进程写满管道 → 等父进程读」互等。
- **`setsid` 但**不** `dup2(1,2)`**（与 `tools::grouped` 的差别）：`kill_group` 要独立进程组，
  而头区必须留在 **stdout 最开头** —— stderr 混进去会把帧顶掉。
- **`[tools.defaults.<name>]` 原样进 `config`**：私有参数不再需要 `_` 前缀（§7.4）。

---

### 工具和扩展的 `system_note`

工具可以提供一段简短的环境说明或使用约定。宿主把非空说明放在角色提示之后的
`<capabilities>` 节，按纯文本转义 XML。工具被裁剪时，其说明也随之移除。
整份覆盖的 system 消息保持原样。函数参数 schema 不携带这些说明。

- Rust 工具实现 `Tool::system_note(ctx)`，可读取工具名、工作目录和默认配置。
  动态注册可用 `Registry::with_system_note`，独立的扩展说明用 `with_extension_note`。
- 原生程序的 `--schema` 可返回字符串字段 `system_note`。
- WASM 工具 manifest 的顶层和每个 `tools[]` 条目均可声明 `system_note`。
  顶层 `name` 默认取文件名主干。同一扩展只输出一次公共说明。
  纯事件组件可以额外导出 `system-note: func() -> string`，加载时读取一次。
- Python 支持静态字符串或同步回调。回调接收含 `name` 和 `cwd` 的字典，返回
  字符串或 `None`，可能在初始化、预览和回合开始时多次执行，请保持轻量且无副作用。

```python
reg = pie.Registry()

@pie.tool(system_note="搜索结果按相关性降序排列。")
async def search(query: str) -> str:
    ...

reg.register(search)
reg.register(name="status", handler=get_status,
             system_note=lambda ctx: f"当前目录为 {ctx['cwd']}")
reg.register_extension_note("workspace", "所有路径均相对于工作目录。")
```

## 6. 类型：闭集标记（只服务 L3）

带占位符的参数**必须**在描述的第一个 token 标注类型，否则**告警**（不静默当 string）。

```
^\[(int|num|bool|str)(\[\])?\](\s|$)
```

| 标记 | JSON Schema | argv | clap 侧形状 |
| --- | --- | --- | --- |
| *（无占位符）* | `{"type":"boolean"}` | `--flag` / 不发送 | `SetTrue` |
| *（`enum == {true,false}`）* | `{"type":"boolean"}` | `--flag=true\|false` | `num_args(0..=1)` + `default_missing_value("true")` |
| `[str]` | `{"type":"string"}` | `--name=value` | `Set` |
| `[int]` | `{"type":"integer"}` | `--name=20` | `Set` + `value_parser!(i64)` |
| `[num]` | `{"type":"number"}` | `--name=0.5` | `Set` + `value_parser!(f64)` |
| `[T[]]` | `{"type":"array","items":{…T}}` | **重复** `--name=v` | `Vec<T>`（append 默认） |

- 标记**只在前缀位置**识别：描述中间出现 `131072 / 128k / auto` 这类不算类型（
  `computer_use` 的 `--reserved-tokens` 就是反例：它真值是 string，扫中间会误判成 int，
  于是模型永远传不出 `auto`）。
- **`[json]` 不做**：OpenAI 的 function schema 里没有 `json` 类型，`dict` 也不是 schema 关键字
  （那是 Python 的叫法，对应 `"object"`）。JSON 参数用 `[str]` + 描述写清（argv 传输本来就是文本）。
- **`[path]` / `[url]` 不做**：对 schema 没有区别，靠描述就够（而且 `format` 会被
  `strip_schema_noise` 摘掉）。
- 标记从描述里**剥掉**再给模型（类型已经在 schema 里）。

---

## 7. 入参

### 7.1 L1：**只走 stdin**，一行 JSON

```sh
echo '{"args":{…},"config":{…},"state":{…},"tool":"disk_usage"}' | <exec>
```

| 键 | 内容 |
| --- | --- |
| `args` | **模型给的参数**（就是 `tool_call.arguments`，原样；`_` 开头的键会被摘掉，见 §7.4） |
| `config` | `[tools.defaults.<name>]` 那张表**原样**（站点级配置：路径 / 设备号 / 上限…） |
| `state` | 本会话里这个工具上次交回的状态（没有就是 `{}`，见 §8.2） |
| `tool` | 注册名（一个二进制也可以按名字分支） |

**为什么只走 stdin、不投影 argv**：argv 是文本接口，从 JSON 往 argv 投要给每种类型发明形状 ——
布尔两种形态（裸 flag / `=true`）、数组要不要重复 flag、`--name=` 的转义与空值、以 `-` 开头的值…
而且工具侧还得把这些**反解一遍**。stdin 直接送 JSON：两端只面对**一份形状**，那整层规则就不存在了。

代价（认）：`echo '{}' | tool` 是唯一的手跑方式；工具自己的 `--help` 怎么用是它自己的事，pie 不生成 argv。

### 7.2 L3：argv（外部 CLI 的语言）

外部 CLI 不认识我们的 JSON，只能给 argv。这一档的规则（**只服务 L3**）：

- 一律 `--name=value`：字符串原样、其余按 JSON 字面量（`--max=20`、`--loud=true`）。
  永远用 `=` 连接，值可以空、可以带空格、可以以 `-` 开头。
- **数组 → 重复 flag**（`--tags=a --tags=b`）：clap 对 `Vec<T>` 天然 append。空数组不可表达（当省略）。
- 填充三条：模型给了 → 发；没给但有 `default` → 发 default；都没有 → 不发。
- **开关两种形状**：裸 flag（默认 false 时正确）／带值 `--flag=true|false`（clap 用
  `num_args(0..=1) + default_missing_value("true")`，人手工 `--flag` 仍能用）。
  默认 true 的裸 flag 关不掉 → §3.5 告警。

### 7.3 结构化参数（数组里套对象）

L1 直接收（schema 自己在 `--schema` 里声明，值就在 `args` 里）。L3 表达不了 ——
外部 CLI 的参数本来也没有那个形状；要就写个 L1 wrapper（见 §11.4）。

### 7.4 工具级配置 `[tools.defaults.<name>]`：两条路，别混

> 每工具的默认参数住在 `config.toml` 的 **`[tools]`** 段的 `defaults` 下（同段还有 `spec` = 装哪些工具、
> `parallel` = 同批是否并发）。老写法 `[tools.<name>]` 仍认：加载时搬到 `defaults` 下并发一条 warn。

**① 参数默认值（注入进 `args`）** —— 所有工具都吃这一条，包括动态工具：

- 键名 = **参数名**。模型显式给了就听模型的，没给就用配置里的（`inject_arg_defaults`）；
- 只注入**schema 里真有的参数**（写错键名不会悄悄变成参数）—— 动态工具因为宿主给 schema 加了
  `timeout_seconds`，所以 `[tools.defaults.my_tool] timeout_seconds = 600` 是有效的（盖掉 manifest 的数）；
- `_` 开头 = **私有参数**：不进 `parameters`（模型看不见）、但一律注入，由工具的私有字段接住
  （内置工具用的就是这条：`_max_lines` / `_max_bytes` / `_allow_cmds` / `_shells` / `_python` …）。动态工具没有
  「私有字段」这回事，所以它们的 `_` 键注入到 `args` 后会被宿主**再摘掉**，等于没写 —— 站点配置请走 ②。
- `bash` 的 `_shells = ["pwsh", "cmd"]`：**候选 shell 名**（按优先级，起不来就换下一个），
  认得的名字见 `Shell::by_name`（`bash`/`git-bash`/`sh`/`zsh`/`cmd`/`powershell`/`pwsh`）；不配 = 平台默认
  （Unix `bash→sh`，Windows `pwsh→powershell→cmd`）。
  Windows 下 `bash` 指向 WSL 的 `System32\bash.exe`，`git-bash` 按 PATH 中的
  `git.exe`、Git for Windows 注册表项和常见安装目录查找 `bin\bash.exe`。
  例如在 `[tools.defaults.bash]` 设置 `_shells = ["git-bash", "pwsh"]`。
  Linux、macOS 和 WSL 内部的 `bash` 直接使用当地的 Bash。

**② 站点配置（进调用载荷的 `config`）** —— 只服务 L1（bin / wasm）工具：

`[tools.defaults.<name>]` 整张表原样进 `config`，工具自己读（`hdc` / 设备号 / 路径…）。宿主**自己只消费一个键**：
`timeout_seconds`（而且只用来算超时，不从 `config` 里删——工具读到它也没关系）。

### 7.5 环境

```
PIE_HOME          数据根（产物放 files/）
PIE_TOOL_NAME     自己的工具名
PIE_STATE_DIR     <数据根>/state/<工具名>/（跨调用缓存，存在即建）
PIE_SESSION_DIR   会话目录（有会话时）
cwd               跟着 pie 走（`/cd` 之后是新目录）
```

---

## 8. 出参：输出 schema

### 8.1 三个出口，各管一件事

1. **exit code = 成败的唯一权威**：`0` = ok、非 0 = failed、被信号杀 = cancelled、超时由宿主记。
2. **stdout = 一份 JSON**（下面 8.2）。不是合法 JSON = **Failed**，原文前 2000 字回显给模型/作者。
3. **stderr 并进正文**（与 `bash` 一致）：先把 stderr 拼在 `body` 后面，再算落盘。

### 8.2 出参形状（= `tools::Reply`）

```json
{
  "body": "正文（模型看到的主体）",
  "limits": { "lines": 0 },
  "state": { "last_seen": [1, 2, 3] },
  "attachments": ["/path/a.png"],
  "meta": { "device": "emulator-5554", "actions": 2 }
}
```

键全部可选（`{}` 也是个合法回执）；`serde(deny_unknown_fields)` —— 打错键名直接报错，不当没写。

| 键 | 谁消费 | 说明 |
| --- | --- | --- |
| `body` | 模型 | 一个字符串，**或** `{"content": "预览", "spill": "/路径"}` |
| `body.spill` | 宿主 | 工具**自己**落的全文：正文只给预览；宿主认它（渲染 `saved`、保住不被 gc 回收），**不再截断、也不再落第二份** |
| `limits` | 宿主 | 落盘预算（形状同内置 `bash` 的 `_max_lines` / `_max_bytes`）。`{"lines": 0}` = **全文落盘、正文空**（“模型自己去 `read`”）。缺省 `2000 行 / 128 KB`；`body.spill` 在时忽略 |
| `state` | 宿主 | **整份覆盖** `meta["state"][<tool>]`，下次调用经 stdin 的 `state` 递回（跟着会话走，`-r` 还在）；模型看不到 |
| `attachments` | 宿主 | 路径 / 路径数组 / `{"path":…,"purpose":…}` → `ToolOutput::take_attachments` 校验图片和文档，`Pie::settle_output` 保存副本。声明本身不进模型请求 |
| `meta` | 模型 | 工具自定义的头区键，**宿主负责渲染**（`header!` 块）。撞上宿主保留键（`state` / `attachments` / `saved` / `bytes` / `status` / `timeout_secs`）→ **只丢那一键 + 告警** |

### 8.3 为什么不是 `header!` 帧（v1 → v2 的拍板）

以前工具自己在 stdout 拼 `header! { … }` 块。三个问题：

1. **工具得复刻宿主的渲染器**：`examples/computer_use.py` 手写了 30 行 `render_header()`，注释还是
   「与 `crates/core/src/tools/header.rs::render` 逐字同一形状」—— 两边一漂，模型看到的就是错的东西。
2. **正文可能被误当头区**：工具输出用户数据，恰好以 `header! {` 开头就被剥掉。
3. **同一份元数据渲染两遍**：工具渲染一次 → 宿主解析成 `Header` → 宿主再渲染一次。

所以 v2 起：**工具只交数据，渲染只有宿主一份**。入参是 JSON、出参也是 JSON，一个工具只需要一套
序列化代码；bin 与 wasm 两个执行器共用这同一份形状（`tools::Reply`）。

### 8.4 边界决定

- **空回执合法**：`{}` = 空正文、无状态、无附件。
- **失败仍要给 JSON**：`{"body": "为什么失败"}` + exit 非 0 最常用（模型读得到理由）。
  非 0 但给了合法 JSON → 正文照收，状态记 failed。
- **截断 / 落盘默认由宿主做**：`limits` 只是让工具能覆盖预算（或要求“全落盘”）。
- **附件只走路径**，绝不让字节上 stdout。
- **失败且正文为空** → 宿主补 `status: failed`（现有 `SILENT_FAIL` 行为）。

### 8.5 与 `ToolOutput` 的映射

| 出参 | `ToolOutput` |
| --- | --- |
| `meta` 里的自由键 | `headers`（顺序保留 → 渲染成 `header!` 块给模型） |
| `body` | `body.content`（经 `ToolBody::fit`，除非给了 `body.spill`） |
| `body.spill` | `body.spill`（→ `saved` / `bytes` 键 + `Message.spill`） |
| `state` | 进 `headers`，随后被 `aturn` 的 `header::take` 收进会话状态 |
| `attachments` | 进 `headers`，随后由 `ToolOutput::take_attachments` 提取，生成投递附件或仅供展示的预览 |
| exit code | `status` |

---

## 9. `strict` 的结论

**bin 工具默认不支持，且不建议开。**

| strict 要求 | bin 的设计 |
| --- | --- |
| 每个 object 带 `additionalProperties: false` | 根对象是我们自己生成的，能加 ✅ |
| 所有 property 进 `required` | 可选性只能表达成「不在 `required`」❌（要改成 `["T","null"]` + 全 required） |
| 只用受支持的 keyword | 类型闭集，天然满足 ✅ |
| `oneOf` / `const` | `oneOf` 不支持；`const` 用单值 `enum` 替代 |

即使把可选性改成 null 联合，**模型会被迫给每个可选参数都填值**（包括瞎填），而我们的 argv
传输层对缺字段天然宽容 —— **收益接近 0**。所以：

- 默认 `strict: false`；
- 不做 per-tool 混用（同一批工具两种约定，模型会犯迷糊）；
- 唯一值得记住的例外：`computer_use` 那类 20 变体的工具**永远不可能** strict 化（要拍平就丢设计目标）。

---

## 10. 分层职责（避免两套 manifest）

| | 参数 schema | 工具描述 | 超时 / 输出上限 | 名字覆盖 |
| --- | --- | --- | --- | --- |
| L1 `--schema` | ✅ 全套 | ✅ 可含 | ✅ 可含 | ✅ |
| L3 推导 + 标记 | 只管结构 + 类型 | ❌ | ❌ | ❌ |
| `[tools.defaults.<name>]` 配置 | ❌ | ❌ | ✅（现有机制） | ❌ |

---

## 11. 不做的

### 11.1 ~~把 schema 原文塞进 description~~

错了两次，留档：

- **要让模型看**：`{"type":"string","description":"<7000 字节的 JSON Schema>"}` 实测 **9844 字节**
  —— 比直接把 schema 放进 `parameters`（7339）**更大**，因为每个 `"` 都要转义成 `\"`；
  而且模型看到的是一坨转义 JSON，可读性更差、还完全没有约束力。
- **要让 pie 解析**：那就别放描述里 —— 写成 **L1**（`--schema` 吐结构化字段），而不是在散文里挖 JSON。

### 11.2 tuple 形式的 `items`

`items: [schemaA, schemaB]` 是**按位置**校验（还要配 `additionalItems`），对「长度不定、每项类型不同」的
数组用不了。异构列表只有一条正确写法：`items: {oneOf: [...]}`（现状 `computer_use` 就是这么写的，
**合法**且正确；它的问题只是 7339 字节太贵 + strict 不收）。

### 11.3 其余

| 不做 | 为什么 |
| --- | --- |
| 子命令（v1） | 拍平成 `"command": enum` 会丢语义 |
| 位置参数（v1） | 模型永远按名字给参数 |
| `[json]` / `[path]` 标记 | §6 |
| 长活 / 常驻 | 那是扩展（wasm 实例）的形态，不是工具的 |
| 插件 schema 原样透传 | 现在 `pyplugin` 的做法，零校验；新契约必须能 lint |

---

## 12. 待实测 / 待定

1. clap 对 `num_args(0..=1)` 的占位符渲染是不是 `[<VAL>]`（§7.4 依赖它）—— 用 fixture 钉住。
2. 非 clap 工具（argparse）关掉折行后的可靠性。
3. 选项的「必填」只能从 `Usage:` 行反推，够不够用（多数情况靠 §7.2「总是发生效值」就绕开了）。

---

## 13. 落地顺序（每步独立可验）

| 步 | 内容 | 验收 |
| --- | --- | --- |
| 1 | ✅ **L1 执行器**（`crates/core/src/tools/bintool.rs`）：`--schema` 探测（5s 上限、`NO_COLOR`、管道读空防互等）+ stdin 载荷（`args`/`config`/`state`/`tool`）+ 超时/取消/杀进程组（复用 `tools::collect`）+ 出参 JSON 解析（`tools::Reply`）+ 正文落盘（`ToolBody::fit`） | ✅ 单测 9 条（stdin 往返 / exit code 与 `meta` / `config` 到达 / 非 L1 拒绝 / 正文含 `header!` / `limits: 0` 全落盘 / `spill` 优先 / 非法 JSON=failed） |
| 2 | ✅ **`state` 收口**：`state` 头区是宿主消费键 → `Session` 在 `settle_output` 里收进会话槽（顺带修掉「wasm 的 state 从没真正往返」） | 单测经 `bintool` 往返 |
| 3 | ✅ **加载入口**：`crates/core/src/extensions.rs` 一个目录按 facet 分派（见 `docs/wasm-extension.md §10`） | ✅ 单测（可执行文件装成 bin 工具） |
| 4 | ⬜ **L3**（`src/binhelp.rs`）：clap 方言解析（5 种排版）+ `[int]`/`[T[]]` 标记 + 告警 + 覆盖报告 | 6 份 fixture：`pie --help` / `pie files --help` / 列表枚举 / 裸 flag+`default:true` 告警 / 非 clap 排版跳过 / 混合 |
| 5 | ✅ `examples/computer_use.py` 迁移成 L1（`--schema` 带 20 个 `oneOf` 变体 / stdin 载荷 / 出参 JSON / `meta` + `attachments`） | ✅ 与契约对拍的单测 `bintool::tests::the_computer_use_example_speaks_the_contract`（假 `hdc`：正常批 / 失败 exit code / 截图附件）；⬜ 真设备手工跑一次 |

---

## 14. 与现有代码的接口

**复用（不改）**：`tools/header.rs`（宿主侧的渲染 / `take`）、`tools/core/contract.rs` 的 `Reply` / `ToolBody::fit` / `ToolOutput::to_text`、
`session.rs` 的 `settle_output`、`cancel::kill_group`、`Registry`（注册与 `tool_specs`）、`config` 的
`[tools.defaults.<name>]`。

**新增**：`src/binhelp.rs`（解析 + manifest 合并）、`crates/core/src/tools/bintool.rs`（`impl Tool` 的执行器）。

**删除（最后一步）**：`src/pyplugin.rs`、`src/pyhost.rs`、`src/shplugin.rs`、`[python]` 配置项、
`_tool.py` 的宿主注入路径（绑定里那份保留给 SDK 用）。
