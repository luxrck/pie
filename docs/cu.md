# Pie CU

`pie-cu` 是独立的本地桌面操作程序，`pie cu` 透传参数给它。Rust 库名为 `pie_cu`，根包开启 `cu` feature 后可从 `pie::cu` 使用。两端共用 [同一套 Rust 接口](../crates/cu/src/native.rs)。原生后端由默认的 `native` feature 提供，独立运行时不依赖 `pie-core`。

[普通桌面工具](repl-tool.md) 和 [Dive](dive.md) 在各自的持久 IPython 中通过 `pie.cu` 使用同一个原生后端。`tool` feature 提供工具注册和初始化脚本，实际的原生代码编入现有 Python 扩展。

## CU 扩展与 MCP 导出

`cu.extension()` 返回名为 `cu` 的 Registry。注册本身不采集桌面。模型工具 `cu` 对应 `cu/run`，保留独立的持久 IPython。下面六个结构化操作只声明 MCP 出口，使用单独的 JSON 工作进程，不能传入 Python 代码。每个会话独立维护当前观察、输入目标和采集资源。

| Op | 默认 MCP 名称 | 用途 |
|---|---|---|
| `cu/status` | `cu__status` | 查看平台、权限、主显示器和后台输入限制 |
| `cu/apps` | `cu__apps` | 按 `query` 筛选可见应用及系统目录中的应用 |
| `cu/windows` | `cu__windows` | 按 `query` 筛选应用名或窗口标题 |
| `cu/open` | `cu__open` | 按 `name` 选择或启动应用，返回该进程的首次观察 |
| `cu/observe` | `cu__observe` | 观察指定 `window` 或运行中的 `app`，两者都省略时观察主显示器 |
| `cu/act` | `cu__act` | 按 `snapshot` 串行投递 `actions`，默认等待界面稳定并返回下一次观察 |

`cu/apps` 在 macOS 查找系统和用户的 Applications 目录，在 Windows 查询 Shell 的 AppsFolder。它与只枚举可见应用的 Python 函数 `cu.apps()` 用途不同。应用可能在其他目录安装。只读观察不会启动应用。

### 接入 MCP 客户端

在客户端的 stdio 服务配置中指定 `pie`，参数为 `mcp` 和 `cu`。例如使用 `mcpServers` 的客户端可填写以下配置。

```json
{
  "mcpServers": {
    "pie-cu": { "command": "pie", "args": ["mcp", "cu"] }
  }
}
```

如果客户端找不到 `pie`，请将 `command` 改为该程序的绝对路径。调用 CU 需要安装匹配的 Pie Python 绑定，解释器选择见下文。启动和列出工具不要求模型 API Key，也不会采集桌面。可先调用 `cu__status` 检查权限。

完整导出允许客户端读取屏幕、启动应用并控制输入。只对可信客户端开放。要限制为查看权限、窗口和画面，可在 Pie 的 `config.toml` 中写入以下配置。

```toml
[mcp]
spec = ["cu/status", "cu/windows", "cu/observe"]
```

此时 `pie mcp` 和 `pie mcp cu` 都只提供这三个工具。如果还要操作桌面，需在列表中加入 `"cu/act"`。

在同一连接内，先用 `cu__observe` 取得 `snapshot`，再把它与 `actions` 传给 `cu__act`。连接重启或操作取消后请重新观察，避免重放已经执行的动作。多扩展与别名见 [stdio MCP 服务](extension.md#stdio-mcp-服务)。

### Python 宿主

Python 宿主也可以直接检查声明、解析导出名并调用。MCP 筛选只控制导出，受信任的 SDK 仍可通过规范名调用已注册的 Op。处理外部请求时，只从筛选后的导出表解析名称。

```python
import pie
from pie import cu

config = pie.Config()
config.update({"mcp": {"spec": ["cu/*"]}})
registry = pie.Registry.from_spec("", config)
print(registry.specs("mcp"))
methods = registry.exports("mcp")
session = pie.Session.ephemeral(config, pie.LlmClient(config), registry)
windows = session.apply(methods["cu__windows"], query="Editor")["windows"]
if len(windows) == 1:
    view = session.apply(methods["cu__observe"], window=windows[0]["id"], image=False)
    print(view["elements"])
    refreshed = session.apply(methods["cu__act"], snapshot=view["snapshot"],
                              actions=[{"action": "wait", "ms": 100}])
```

需要同时安装模型工具时，直接用 `registry.merge(cu.extension())` 合并到空注册表或内置工具表，或使用 `--tools cu`。显式配置的 `[python] interpreter` 优先。`cu.extension()` 默认使用当前 Python 解释器，CLI 与 `from_spec` 默认使用 Dive 环境或系统 Python。解释器需要安装匹配的 Pie 绑定。

观察时可传 `image=False` 只取控件表，或 `tree=False` 只取图。两者不能同时关闭。`query` 和 `limit` 控制可见控件表，最多 150 行。带图时 SDK 返回 `pie.Output`，从 `content` 读取快照，从 `attachments` 读取遮挡已知密码区域的 PNG。新观察替换旧快照，控件使用完整 ID，坐标使用对应截图像素。纯控件树模式下可用 `press`、受支持的 `focus` 和经过焦点确认的键盘输入，不能使用指针动作。

`actions` 是 1 到 64 个带 `action` 字段的对象。支持 `press`、`focus`、`move`、`click`、`drag`、`scroll`、`key`、`type` 和 `wait`。例如双击可以传 `{"action":"click","x":40,"y":80,"count":2}`。参数见 `registry.specs("mcp")`。后台输入沿用各平台的限制。每次请求最多等待 60 秒。

动作开始投递后消耗快照。成功时 `completed` 表示完整执行的动作数，实际效果需检查新画面和 `settled`。失败时从 `pie.OpError.output.content` 查看 `completed`、从零开始的 `failed_index` 和错误信息。投递失败后默认也尝试返回新观察。错误或超时可能已有部分输入生效，勿重放整批。传 `observe=False` 时不自动取新画面，下次操作前须再次观察。

## 原生实现

[macOS](../crates/cu/src/macos/) 和 [Windows](../crates/cu/src/windows/) 按相同的职责组织。各自的 `mod.rs` 负责窗口、控件树和输入，`apps.rs` 查找及启动应用，`background.rs` 处理后台输入，`capture.rs` 负责截图和持续采集，`cursor.rs` 负责显示虚拟指针。

两端共用 [指针图形与动画](../crates/cu/src/cursor.rs)。Python 通过 `with cu.Cursor() as cursor` 管理指针，用 `cursor.show(x, y, "arrow", "move")` 更新桌面坐标。这个调用只更新指针，实际鼠标事件由输入接口投递。


## 在 Python 中使用

从仓库根目录执行 `python -m pip install ./bindings/python`。直接调用同步 API 仅需安装这一份绑定。导入模块不会开始采集。先用 `cu.status()` 查看平台与权限，用 `cu.windows()` 确认目标窗口的 `id`、`app`、`title` 和 `bounds`。

```python
from pie import cu

def inspect_window(window_id):
    with cu.capture(window_id, width=960) as window:
        shot = window.read(wait_ms=1000)
        snapshot = window.tree()
        shot = cu.mask_protected(snapshot, shot)
        table = cu.compact_tree(snapshot, shot["width"], shot["height"])
        return shot["png"], table["nodes"]
```

- `cu.tree(id)` 返回原始树。`cu.compact_tree` 返回 `nodes` 和 `truncated`，裁剪到窗口范围，去掉匿名容器和屏幕外节点，保护字段不含原文。默认最多 150 行。先列出打开的菜单、浮层、附属面板和对话框中的控件。每层优先列出可用控件，同类控件按从上到下、从左到右的顺序排列。超限时在各层内优先保留焦点。每行保留原始 `id`，`rect` 表示窗口内的 x、y、宽、高，传截图尺寸后使用截图像素。
- 单次截图用 `shot = cu.screenshot(id)`，PNG 数据在 `shot["png"]`。使用截图位置时给 `cu.act(id, {"action": "click", "x": x, "y": y}, frame=shot["frame"])` 传入帧令牌。省略令牌时坐标为桌面单位。动作可传单个字典或有序列表。默认后台投递，显式传 `background=False` 可使用前台模式。`cu.open(name)` 可能激活应用。
- `cu.capture(id)` 持续采集单个窗口。可用 `window.read(after=shot["seq"], wait_ms=300)` 等待更新，超时抛出 `RuntimeError("frame_timeout")`。使用 `with` 或 `close()` 释放采集资源。窗口尺寸变化后需重新绑定。
- `Capture` 只负责采集，`Control` 负责输入。`control.click(stream, x, y)` 以截图像素定位，只允许后台投递。`control.click(window_id, x, y)` 使用桌面坐标。`control.act` 还可接受窗口信息字典，投递前复核窗口层级和遮挡。

### 按控件操作

```python
snapshot = cu.observe(window_id)  # image=False 可只读取控件树
for item in snapshot.table():
    print(item.id, item.role, item.label, item.layer, item.dialog, item.rect)

# 已核实第 2 行是目标编辑器
control = cu.Control()
control.type(window_id, "Hello", element=snapshot[2])
```

`cu.observe` 默认返回遮挡已知受保护区域的截图和精简表。短 ID 参考 [cua-driver 的 element token](https://github.com/trycua/cua/blob/main/libs/cua-driver/rust/crates/cua-driver-core/src/element_token.rs)。例如 `s00000001:2` 由一个快照编号和从 0 开始的表内序号组成。快照编号从每个进程的随机起点递增。可以用 `snapshot[item.id]` 查回同一个控件。传入其他快照的 ID 会报 `stale_element`。

`item.layer` 可能是 `menu`、`popover`、`sheet`、`dialog` 或 `None`。`dialog` 带有对话框标题和静态说明，`ancestor` 给出无名控件最近的具名容器。`help`、`placeholder` 和 `value` 分别保留控件提示、占位文字和当前值。macOS 的搜索框在精简表中显示为 `SearchField`。Windows 标为离屏的节点不进入精简表。Dive 在多窗口模式下将被遮挡的行标为 `covered` 并禁用其坐标操作。

每份快照单独持有表，原生路径留在本地。实际执行时重新核对窗口、控件路径、角色、名称、边界、可用性和保护状态。按控件输入前还要确认该控件实际持有焦点。若点击已投递但输入被拒绝，应先观察，不要重放整批动作。

普通 CU 工具、Dive 和 `cu.observe` 在交出截图前会独立检查输入焦点，遮挡已识别的密码区域。原始树被截断时会另查遮挡范围。仅精简表超过 150 行时无需重扫。目标窗口无法确认敏感区域时，当前帧不交给模型。其他窗口查询失败时遮挡对应可见区域。自绘界面或未被系统标记的敏感文字仍可能出现在画面上。`cu.screenshot`、`Capture.read` 和 CLI 的原始截图不自动脱敏，分享前请按上例调用 `cu.mask_protected`。

macOS 的[辅助功能实现](../crates/cu/src/macos/accessibility.rs) 会查找应用菜单、弹出按钮和独立菜单窗口，复核进程和窗口归属。对支持的 Chromium 和 Electron 应用，读取期间按需启用 `AXManualAccessibility`。最后一个持有者释放时只恢复 Pie 自己打开的开关。

## 多窗口采集

`cu.desktop_layout()` 返回主显示器的采集源和按前后顺序排列的窗口。显示器源仅供采集，不能直接接收输入。传入 `(pid, process_start)` 时只返回该进程对应的窗口和裁剪范围。Dive 按范围采集，验证控件、窗口归属和截图后，使用 `control.act(window, action, private=...)` 向该窗口投递。后台模式下 `private=True` 只检查同一应用的遮挡。前台模式始终检查真实桌面。普通 CU 先 `await cu.observe(w)`，再 `await cu.move(w, x, y)` 和 `await cu.click(w)`。

[桌面范围和输入路由](../crates/cu/src/desktop.rs) 参考 [Freefall 9c899c0](https://github.com/walidboulanouar/freefall/tree/9c899c04a16f013cac4e5ec325580dcf4c4253e4/clients) 的窗口裁剪、遮挡和敏感区域处理。Pie 直接使用自己的 `Window`、`Rect` 和帧坐标转换。应用模式逐窗解码，用 `image` 在黑底上合成后缩放。

## 从源码运行

```sh
cargo build --locked -p pie -p pie-cu
./target/debug/pie cu status
./target/debug/pie cu windows
```

用 `make install` 安装后，可直接运行 `pie cu` 或 `pie-cu`。下文的 `$W` 取自 `windows` 的 `id`，不要用列表序号或窗口标题代替。结果是 JSON。运行时错误写入 stderr 并以非零状态退出。

```sh
pie cu tree --window "$W" --depth 5
```

`tree` 给出窗口和按深度优先顺序排列的 `nodes`。通过 `parent` 恢复层次，根节点深度为 0。每个节点包含角色、名称、可选值、全局位置和大小、启用状态、焦点状态及密码标记。角色沿用平台提供的名称。未知属性可能为 null。默认深度上限为 32，每个窗口最多 4000 个节点。因深度或数量限制未展开的树标记为 `truncated`。标为密码的控件会跳过名称、值和子树。普通文本也可能包含敏感信息。

## 窗口截图与后台操作

Windows 的 `status` 会尝试初始化 UI Automation，并检测 Windows Graphics Capture 与 D3D11 设备是否可用。结果对应 `accessibility` 和 `screen_capture`。输入权限依目标窗口而定，因此 `input` 为 `null`。探测成功仍可能无法读取受保护的窗口。

Windows 的 `windows` 排除最小化、DWM 隐藏、桌面和任务栏窗口。全屏布局仍保留系统窗口的遮挡区域。共享宿主窗口的 `app` 使用打包应用 ID。Python 可调用 `cu.application("计算器")` 查询 `executable`、`app_id` 和已打开的 `windows`，该查询不会启动应用。macOS 通过进程名、本地化名称、可执行文件名和 Bundle ID 匹配运行中的应用窗口。

Windows 原始树使用与系统语言无关的角色，例如 `UIATextField`。精简树去掉前缀和系统标题栏，控件有对应模式时会在标签中显示勾选、选择、展开状态和数值。UIA 连接和单次事务的超时均设置为 500 毫秒，整棵树的读取可能耗时更久。独立对话框有自己的窗口 ID，不会合并进父窗口的控件树。

`windows` 列出窗口，`tree` 读取指定窗口的辅助功能树，`screenshot` 抓取这个窗口当前的画面。Windows 使用 Windows Graphics Capture 和 D3D11，按窗口采集，目标被遮挡时仍能截图。最小化、受保护或不支持采集的窗口可能无法获取画面。macOS 需要 14 及以上版本和屏幕录制权限。可用 `pie cu status` 查看 `screen_capture` 权限和平台是否实现了 `background`。按需抓一张 PNG，无需启动常驻服务。

```sh
pie cu screenshot --window "$W" --width 900 -o window.png
```

省略 `--width` 时每个桌面点对应一个像素。指定宽度时等比缩放。单边上限 16384 像素，整张图最多 3200 万像素。省略 `-o` 时写入系统临时目录。CLI 只创建新文件。Windows 使用目录继承的访问权限，Unix 文件权限为 0600。低层 API 和 CLI 返回本地原图，可能包含敏感信息，使用后自行清理。Rust 库直接返回 PNG 字节，不写磁盘。

返回值中的 `path` 指向图片，`bounds` 是桌面坐标，`width` 和 `height` 是实际图片尺寸。系统能提供进程创建时间时，窗口信息含 `process_start`，帧令牌和控件编号也会绑定该进程。将 `frame` 原样传给 `act`，即可用图片左上角为原点的像素坐标执行 `move`、`click`、`drag` 和 `scroll`。下例使用 macOS 的后台操作和 jq。Windows 也可使用 `--background`，支持范围见下文。点击位置仅为示例，先查看自己的截图再选点。

```sh
shot=$(pie cu screenshot --window "$W")
printf '%s\n' "$shot" | jq -r .path
frame=$(printf '%s\n' "$shot" | jq -r .frame)
pie cu act --background --window "$W" --frame "$frame" '{"action":"click","x":210,"y":112}'
pie cu tree --window "$W"
```

- `--frame` 和 `--background` 独立。省略前者时保留原有全局坐标。窗口移动后重新计算原点，尺寸变化返回 `stale_frame`，窗口不符返回 `frame_window_mismatch`，像素越界返回 `outside_frame`。映射只检查几何信息，内容变化后应重新观察。
- `--background` 允许目标被其他应用遮挡。截图按窗口捕获，不包含独立弹窗。两端都会检查同一进程的其他窗口是否遮挡目标点或拖动路径，遇到遮挡时拒绝投递。最小化或已关闭的窗口可能无法获取。
- macOS 后台 `press` 和 `focus` 使用 AX。文本输入优先通过可写的 `AXSelectedText` 替换选区或在光标处插入，并回读验证。明确不支持时使用键盘事件。写入后无法确认会返回 `ax_insert_unconfirmed`，请检查界面，避免重复输入。键鼠动作只投递到目标进程，不移动系统指针，不调用激活应用的 API，不回退到全局输入。键盘操作要求目标窗口拥有该应用内部的焦点，无法确认或焦点位于密码框时拒绝。后台模式拒绝 `open`。
- macOS 上，访达的“前往文件夹”面板会暂时接管焦点。确认面板挂在目标窗口后，控件树只返回该面板及其子节点，输入继续使用原窗口 ID。访达的内联重命名框还要核对应用、主窗口、焦点和边界。其他独立窗口不会自动接管输入。
- 扫描中个别 macOS 子节点失效时，跳过无法读取的分支并标记 `truncated`。根节点读取失败、权限错误和执行前的节点校验失败仍会返回错误。
- Windows 后台 `press` 使用 UI Automation 的 Invoke、Toggle 或 Select。后台 `focus` 和 `open` 会被拒绝。需要指定控件时优先使用 `press`。
- Windows 的 `move`、`click`、`drag`、`scroll` 通过 [PostMessageW](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-postmessagew) 定向投递到目标客户区或同进程的子窗口。拖动始终发给起点所在控件。标题栏等非客户区不支持。
- Blender 的 GHOST 画布在失去焦点时可能忽略鼠标按键。Windows 后台模式会为该画布的点击、拖动和滚动投递配对的 `WM_ACTIVATE` 通知，不调用 `SetForegroundWindow`。后台按键和文字输入返回 `background_keyboard_unsupported`，需要键盘时使用前台模式。
- Windows 后台点击和拖动仅支持 Ctrl、Shift。包含 Alt 或 Win 的动作在预检时返回 `background_modifier_unsupported`，整批动作均不会执行。
- Windows 后台 `type` 和单键 `key` 优先查找目标窗口的 Win32 焦点。主线程没有焦点时，继续检查同进程可见子窗口的线程。多个控件共用一个窗口句柄时，在该窗口的 UI Automation 子树内复核焦点。
- Windows 后台普通左键单击原生编辑器后，控制器会记住点击位置和目标。下一次输入前重新命中测试，检查窗口身份、位置、子窗口句柄、线程和控件类型。若焦点已移到另一个字段，本次输入失败。此时应重新观察并点击目标，避免直接重试输入。
- Win32 焦点为空时，优先使用 UI Automation 标记为聚焦的原生编辑器。两者都没有焦点时，只有 `type` 可以使用刚刚点过且能重新验证的原生编辑器（包括 Word 文档）。未点击时，要求窗口只有一个 Edit 或 Document 候选，且它是可见、可用、可编辑的同进程 Unicode Edit 或 RichEdit（含 Direct2D）。`key` 仍要求明确焦点。密码框和目标不明确的输入会被拒绝。
- 消息仅进入目标队列，CU 不移动系统指针、不切换前台窗口，也不会回退到 SendInput。实测 WinForms 按钮和编辑框可能自行激活窗口。
- 应用可能忽略后台事件、调整层级或主动切到前台，快捷键也可能依赖应用菜单。回执只说明调用路径。执行后用 `tree` 或 `screenshot` 验证效果，不要盲目重试。
- macOS 后台坐标事件使用 CoreGraphics 未公开文档化的窗口路由字段 51 和 `CGEventSetWindowLocation`。系统版本变化可能影响兼容性。符号不可用或窗口号未写入时返回 `background_pointer_unsupported`。此时仍可尝试 `press` 等语义操作。

Rust 调用示例

```rust
use pie_cu::{Action, Control, Target, Result, screenshot};

fn hover(window: &str) -> Result<()> {
    let shot = screenshot(window, Some(900))?;
    let control = Control::new(true);
    control.act(Target::Frame(window, &shot.frame), &[Action::Move { x: shot.width / 2, y: shot.height / 2 }])?;
    Ok(())
}
```

## 输入状态的作用范围

Rust 和 Python 的每个 `Control` 独立维护输入状态。Rust 的 `Control::clone()` 共享同一份状态。更换 `Capture` 不会重置已有控制器。每批动作串行投递。控制器只跟踪最近操作的一个窗口，切换后不会自动恢复上一个窗口的状态。需要分别记住多个窗口的点击目标时，可为每个窗口各保留一个 `Control`。单独执行两次 `pie cu act` 或调用两次模块级 `cu.act()` 不共享状态。CLI 可以在一次 `act` 中传入动作数组，或使用 `attach` 跨请求保留状态。

Python 无需启动截图流就能连续投递。下例假定 `window` 是目标窗口 ID，`x, y` 是已经核实的编辑区桌面坐标。

```python
from pie import cu

control = cu.Control()
control.act(window, {"action": "move", "x": x, "y": y})
control.act(window, {"action": "click", "x": x, "y": y})
control.act(window, {"action": "type", "text": "abcdefg"})
```

`pointer` 记录最近一次成功投递的指针位置，始终使用桌面坐标。`editor_window` 只表示控制器记住了该窗口中的原生编辑器，实际输入时仍会复核。等待和读取画面保留目标。切换到其他窗口操作、点击其他区域、拖动、滚动或按 Tab、Shift+Tab、Enter、Escape 后需重新确认输入位置。每个动作自行释放按键和鼠标按钮。

macOS 在投递左键点击前识别原生编辑器。后续输入文字或按键时，CU 会核对窗口、辅助功能控件身份、当前焦点和原点击位置。焦点转移或控件被替换时会拒绝输入，直接重试仍会复核原目标。需要更换输入位置时，请重新定位并点击。网页、弹窗和无法确认身份的控件仍按原有焦点规则处理。

## 持续观察一个窗口（Windows、macOS 14+）

`attach` 适合在同一窗口反复观察和操作。进程持续运行，macOS 可在目标窗口左上角显示紫色共享标志。用 `windows` 取得窗口 ID 后，在终端执行

```sh
pie cu attach --window "$W" --idle-secs 60
```

收到 `attached` 后，每行输入一个 JSON 请求。每次截图会返回独立的 PNG 路径。示例里的 `after` 应替换为上次截图实际返回的 `seq`。

```jsonl
{"op":"screenshot"}
{"op":"tree","depth":5}
{"op":"observe"}
{"op":"screenshot","after":1,"wait_ms":500}
{"op":"close"}
```

- **控件引用**　`{"op":"observe"}` 返回当前快照和精简表，坐标使用采集尺寸。把返回的行 ID 用在同一连接内，例如 `{"action":"click","element":"s00000001:2"}` 或 `{"action":"type","element":"s00000001:2","text":"Hello"}`。下一次 observe 使之前的短 ID 失效。独立命令 `pie cu observe --window "$W"` 只能查看，跨进程操作可用 `tree` 的原始路径和 `press` 或 `focus`。
- **输入**　两端均支持 `act` 相同的单个动作或动作数组。会话始终使用后台投递，拒绝 `open`，坐标按当前会话的图片像素解释。无需再传 `--background` 或 `--frame`。可在启动时用 `--width` 固定截图宽度。`tree` 节点的 `bounds` 仍为桌面全局坐标，操作控件时可直接使用节点 ID。
- **画面**　Windows 使用 [Windows Graphics Capture](../crates/cu/src/windows/capture.rs) 的自由线程帧池。macOS 的 [SCStream](../crates/cu/src/macos/capture.rs) 只采集目标窗口画面，最高 8 帧每秒，不采集音频。缓存只保留最新的完整帧，请求截图时才编码 PNG。可用 `{"op":"screenshot","output":"shot.png"}` 指定新文件。共享标志由系统绘制，可能出现在截图里。
- **时序**　`seq` 只在本次会话内有意义。`after` 要求帧号严格大于给定值，默认 0。`wait_ms` 默认 0，最多 10000 毫秒。窗口静止没有更新时返回 `frame_timeout`。在 macOS 上，采集暂停会清空旧帧，`attach` 保持连接并暂停输入，仍受空闲超时约束。可以指定 `wait_ms` 等待恢复。等待结束仍处于暂停状态时返回 `stream_suspended`，此时绑定窗口禁止投递动作。系统动画也可能产生新帧。请检查实际内容来判断操作结果。
- **结束**　CLI 收到 `close`、stdin 结束、窗口关闭或捕获停止时释放会话，最后输出 `detached` 和原因。默认无成功请求 60 秒后退出，`--idle-secs` 可设为 1 到 3600。移动窗口后自动更新原点。窗口大小变化会触发 `stale_frame`，需重新连接。命令级错误返回 `{"error":"…"}`，可继续向有效会话发送请求。

Rust 释放 `Capture` 时停止采集。需要缩放时把第二个参数设为 `Some(900)` 等目标宽度。

```rust
fn observe(window: &str) -> pie_cu::Result<()> {
    let capture = pie_cu::Capture::open(window, None)?;
    let (seq, shot) = capture.read(0, 1000)?;
    let tree = capture.tree(pie_cu::MAX_DEPTH)?;
    let snapshot = tree.snapshot(Some(shot.width), 150, "")?;
    println!("frame {seq}, {} controls", snapshot.table.nodes.len());
    Ok(())
}
```

`Control::act` 的第一个参数决定投递范围。用 `Target::Capture(&capture)` 绑定采集流，每个动作前复核流状态。用 `Target::Desktop(&window)` 或 `Target::App(&window)` 校验桌面或应用内的窗口层级。

## 执行动作

`pie cu act` 接收一个 JSON 对象或一个动作数组。可以把 JSON 作为最后一个参数，也可以从 stdin 读取。单个动作返回一份回执，数组按顺序执行并返回回执数组。

**`open` 和 `wait` 可以省略 `--window`**。其余动作必须指定窗口，默认要求目标在前台。打开应用可能改变焦点，CU 不会自动把后续动作改发到新窗口。打开应用后，先用 `windows` 获取新窗口的 ID。

```sh
pie cu act '{"action":"open","target":"Safari"}'
pie cu act '{"action":"wait","ms":300}'
pie cu windows
```

下面的 `$W` 是目标窗口 ID，`$N` 是从该窗口的 `tree` 读到的节点 ID。直接在终端执行时焦点通常在终端，请让宿主在目标窗口处于前台时调用。

```sh
pie cu act --window "$W" "{\"action\":\"press\",\"node\":\"$N\"}"
pie cu act --window "$W" "{\"action\":\"focus\",\"node\":\"$N\"}"
pie cu act --window "$W" '{"action":"move","x":420,"y":315}'
pie cu act --window "$W" '{"action":"click","x":420,"y":315,"button":"left","count":2}'
pie cu act --window "$W" '{"action":"drag","x1":80,"y1":90,"x2":230,"y2":180,"modifiers":["shift"]}'
pie cu act --window "$W" '{"action":"scroll","x":420,"y":315,"dx":2,"dy":-3}'
pie cu act --window "$W" '{"action":"key","key":"shift+tab"}'
printf '%s' '{"action":"type","text":"你好，Pie"}' | pie cu act --window "$W"
```

| 动作 | 约定 |
| --- | --- |
| `press` | 激活指定控件，具体行为由控件提供 |
| `focus` | 请求指定控件获得键盘焦点 |
| `move` | 移动指针到目标位置，可用于悬停 |
| `click` | `button` 可选 `left`、`right`、`middle`，默认左键。`count` 取 1 至 3，默认 1。支持 `modifiers` |
| `drag` | 左键按下，沿直线拖动并释放。起点和终点须在同一窗口内且位置不同。支持 `modifiers` |
| `scroll` | 按行滚动，`dx` 正值向右，`dy` 正值向上。每轴范围为 −100 至 100，默认 0，至少一轴非零。兼容旧字段 `lines`，等价于 `dy` |
| `key` | 单键或以 `+` 连接的组合键，例如 `cmd+shift+p`。支持小写英文字母、数字、enter、escape、tab、space、backspace、delete、方向键 left/right/up/down、home、end、pageup、pagedown 和 f1 至 f12 |
| `type` | 向当前焦点输入 Unicode 文本，无须控件 ID。上限为 4096 个 UTF-8 字节，不能是空串或包含 NUL。替换文本可先全选再输入 |
| `open` | 打开应用或已有目录。macOS 接受应用名或 .app 路径，Windows 接受可执行文件名、已注册的显示名称、打包应用 ID 或 .exe 路径。目标参数不接受 URL 或命令行参数 |
| `wait` | 暂停当前线程，`ms` 为 0 至 10000 的整数。等待结束不保证界面已就绪 |

不传 `--frame` 时鼠标使用桌面全局坐标，macOS 为点，Windows 为物理像素，副屏坐标可为负。前台模式下，修饰键数组 `modifiers` 和快捷键均支持 ctrl、shift、alt，另有 macOS 的 cmd 和 Windows 的 win。修饰键只作用于当前动作。macOS 快捷键按当前键盘布局映射字母和数字。Rust 宿主在工作线程投递字符键前，需要在主线程调用 `pie_cu::refresh_keyboard_layout()`，切换布局后重新调用。内置工具会自动刷新。

### 多行文本

在 Dive 中用 `await cu.type("第一行\n\n第三行")` 输入带空行的文本。使用 `pie cu attach` 时，一次请求仍占一行，用 JSON 转义表示换行。

```json
{"action":"type","text":"第一行\n\n第三行"}
```

macOS 上，`AXTextField`、`AXSearchField` 和 `AXComboBox` 收到含 CR 或 LF 的文本时，会在写入前返回 `multiline_unsupported`。`AXTextArea` 允许多行输入。

Windows 的多行 Edit、RichEdit 和 Word 文档（含 Outlook 正文）将 LF、CRLF 和 CR 各视为一次换行。原生单行 Edit 和 RichEdit 收到多行文本会在写入前返回 `multiline_unsupported`。其他控件如何处理换行取决于应用。输入文本不会模拟按下 Enter，避免触发提交。

### 组合动作

没有控件 ID 时，可以点击已知位置再输入。需要跨请求保留编辑器时使用同一个 `attach` 会话。若焦点不确定，建议先回读 `tree`。避免将敏感文本放入命令行参数。

```sh
pie cu act --window "$W" <<'JSON'
[
  {"action":"click","x":420,"y":315},
  {"action":"wait","ms":150},
  {"action":"type","text":"你好，Pie"}
]
JSON
```

数组执行前统一校验动作参数，执行每个窗口动作前重新检查目标。出错立即停止，错误中的 `action[i]` 从 0 计数。已经执行的动作不会回滚。回执中的 `via` 标识调用路径，可能是 `ax_insert`、`ax_background`、`cg_event_pid`、`ax`、`uia`、`uia_background`、`post_message`、`post_message_navigation`、`cg_event`、`send_input`、`open` 或 `wait`。通过 `tree`、`screenshot` 或 `windows` 核实实际结果后再决定是否重试。

Rust 调用与 CLI 共用同一个执行器。异步宿主应在工作线程中调用阻塞操作。

```rust
use pie_cu::{Action, Control, Result, Target};

fn input(window: &str, node: &str) -> Result<()> {
    Control::new(false).act(Target::Window(Some(window)), &[
        Action::Focus { node: node.into() },
        Action::Wait { ms: 100 },
        Action::Type { text: "Pie".into(), node: Some(node.into()) },
    ])?;
    Ok(())
}
```

## 平台与权限

| 能力 | [macOS](../crates/cu/src/macos/mod.rs) | [Windows](../crates/cu/src/windows/mod.rs) |
| --- | --- | --- |
| 可见窗口 | Quartz 窗口列表 | EnumWindows |
| 控件树 | AXUIElement | UI Automation Control View |
| 控件操作 | AXPress、AXFocused | Invoke、Toggle、Select、SetFocus |
| 单窗口截图与持续观察 | SCScreenshotManager、SCStream | Windows Graphics Capture |
| 后台事件 | AX、CGEventPostToPid | UI Automation、PostMessageW |
| 前台事件 | Core Graphics CGEvent | Win32 SendInput |

鼠标事件独立于控件树。键盘输入仍检查焦点及密码标记，无法确认焦点安全时会拒绝输入。

macOS 的控件和事件操作通过 Rust 调用系统框架，打开应用和目录使用系统自带的 `/usr/bin/open`。用 `status` 检查辅助功能与事件发送权限，程序不会弹出授权请求。如有需要，在系统设置的「隐私与安全性 → 辅助功能」检查运行它的宿主或程序。窗口标题不可见时可能只显示应用名。按进程和窗口位置匹配 AX 窗口，多个窗口无法区分时拒绝执行。

Windows 的采集后端在进程内保留一次 COM MTA 引用，使 WinRT 缓存的工厂在采集线程退出后仍然可用。参考 Freefall 的 [Windows 初始化](https://github.com/walidboulanouar/freefall/blob/e2644207c196d70f737a4a4260e30a34baefe470/clients/windows/src/win/mod.rs#L30-L37)。用 `cargo test -p pie-cu winrt_factories_survive_sampler_thread_exit -- --ignored` 验证跨线程重建帧池。

Windows 可在交互式桌面运行 `cargo build -p pie-cu` 和 `.\tests\cu_windows.ps1`，用两个相互遮挡的测试窗口验证截图、帧更新、移动、调整大小和关闭。加上 `-InputTests` 可验证 WinForms 和 WPF 控件输入、修饰键、遮挡拦截和密码框保护，测试窗口可能短暂获得焦点。

Windows 通过 ShellExecuteW 打开应用和目录。权限依赖目标进程，`status` 的权限字段为 null。执行操作可能受进程完整性级别限制。嵌入 Rust 程序时建议在独立工作线程调用，UI Automation 初始化使用 COM MTA。

## 设计取舍

macOS 的批量属性读取、文本插入和键盘映射参考了 Freefall 的 [AX.swift](https://github.com/walidboulanouar/freefall/blob/9c899c04a16f013cac4e5ec325580dcf4c4253e4/app/Sources/FreefallClient/AX.swift)、[Executor.swift](https://github.com/walidboulanouar/freefall/blob/9c899c04a16f013cac4e5ec325580dcf4c4253e4/app/Sources/FreefallClient/Executor.swift) 和 [KeyboardLayout.swift](https://github.com/walidboulanouar/freefall/blob/9c899c04a16f013cac4e5ec325580dcf4c4253e4/app/Sources/FreefallClient/KeyboardLayout.swift)。相关版权声明见仓库根目录的 [MIT 许可](../LICENSE)。

参考 Freefall 的 [macOS 控件封装](https://github.com/walidboulanouar/freefall/blob/f5e19abac1d4d8f6868625b83ff0ccc30ab6e65d/app/Sources/FreefallClient/AX.swift)、[事件投递](https://github.com/walidboulanouar/freefall/blob/f5e19abac1d4d8f6868625b83ff0ccc30ab6e65d/app/Sources/FreefallClient/EventPoster.swift)、[Windows 后端](https://github.com/walidboulanouar/freefall/blob/f5e19abac1d4d8f6868625b83ff0ccc30ab6e65d/clients/windows/src/lib.rs) 和 [执行前复核](https://github.com/walidboulanouar/freefall/blob/f5e19abac1d4d8f6868625b83ff0ccc30ab6e65d/clients/core/src/session.rs#L904)。Pie CU 只实现本地能力。宿主负责选择动作、用户确认、停止、重试和任务完成判断。

节点 ID 包含路径和指纹，执行时沿路径复核窗口、祖先、角色、名称、原生标识和位置。目标变化时返回 `stale_node`，调用方应重新读取。指纹不能可靠识别所有同名同位置的替换控件。坐标动作会检查窗口边界和遮挡，但系统投递和检查之间仍可能发生焦点变化。控件操作失败不会自动改用坐标点击。

单窗口观察使用 Apple 的 [ScreenCaptureKit](https://developer.apple.com/videos/play/wwdc2022/10155/)。后台路由参考 [Freefall 的进程定向投递](https://github.com/walidboulanouar/freefall/blob/9c899c04a16f013cac4e5ec325580dcf4c4253e4/app/Sources/FreefallClient/EventPoster.swift) 和 [winctl 的窗口命中测试](https://github.com/NSExceptional/winctl#readme)。持续观察按需返回最新帧，不自动上传图片或计算 Diff。接入 agent 时优先把一次观察或操作映射为一次工具调用，沿用 Pie 的回合循环和工具事件。交互动作按顺序执行，界面发生变化后重新观察。
