# Pie App 与浏览器

```text
桌面窗口 → Tauri → 子进程 stdio ─┐
手机窗口 → Tauri → 进程内通道 ───┤
浏览器   → 本机 WebSocket ───────┴→ pie server → Session
内置 TUI ──────────────────────── 直接调用 Rust ──→ Session
```

[前端](../web/index.html) 由桌面端、移动端和浏览器共用。Framework7 Core 负责弹出菜单、窄屏推拉侧栏、手机设备抽屉、长按和拖动排序。组件随应用离线分发，常规构建无需 Node.js。
[桌面宿主](../crates/app/src/desktop.rs) 管理窗口、目录选择和子进程，[移动宿主](../crates/app/src/mobile.rs) 启动进程内服务。页面通过 Tauri Channel 收取事件。模型配置、工具、
历史和租约均由 [Server](rpc.md) 管理。常规 `cargo build` 不构建 Tauri，也不开网络监听。

[pie-app 后端](../crates/app/src/lib.rs) 按目标系统编译原生能力。桌面和移动宿主各自只注册一次 Tauri 命令，共用逻辑留在宿主。新增系统 API、原生回调和绑定放到对应系统目录。

| 目录 | 职责 |
| --- | --- |
| [macos](../crates/app/src/macos/) | 听写、录音生命周期、Dive 浮窗激活策略 |
| [windows](../crates/app/src/windows/) | 后台启动子进程、在聚焦的 Dive 窗口触发系统听写 |
| [ios](../crates/app/src/ios/) | 文档目录、WebView、键盘、状态栏、扫码、配对码输入与模型配置钥匙串 |
| [android](../crates/app/src/android/) | 应用数据目录与工作区路径 |

macOS 悬浮输入框与电脑操作的独立提案见 [Pie Dive 设计草案](dive.md)。

## 桌面启动

按目标平台准备好 Tauri 2 的系统依赖。在仓库根目录构建两个可执行文件。

```sh
cargo build -p pie -p pie-app
./target/debug/pie app --tools core,exec,task
```

安装后可用 `pie app` 或直接运行 `pie-app`。两种入口都支持 `--tools`，例如 `pie app --tools read,edit` 启动的服务是 `pie --tools read,edit server --app`。省略时沿用配置文件的 `[tools] spec` 和默认值，传入 `--tools ""` 则禁用全部工具。该选项只对本次启动生效。

- `pie app` 先查找与 `pie` 同目录的 `pie-app`，再查找 `PATH`。
- 桌面端优先使用 `PIE_BIN` 指定的服务端。通过 `pie app` 启动时，若未设置该变量，启动器会将其设为当前 `pie` 的绝对路径。
- 直接启动 `pie-app` 且未设置 `PIE_BIN` 时，先查找同目录的 `pie`，再查找 `PATH`。

桌面发行时需要一并提供 `pie`。当前仓库提供源码构建入口，未包含签名安装包。使用 WASM 扩展时用 `cargo build --features wasm` 构建服务端。

## 设备与远程会话

在 App 侧栏底部点击设备名。手机也可点会话标题下方的设备名。展开侧栏时，对话区整体右移，左滑或轻触右侧对话区可收起。勾选表示当前查看的设备。切换后，会话列表、目录、模型和工具都来自所选主机。草稿和待发送的附件按设备隔离。桌面端可点标题查看子任务，手机标题只显示会话名。

手机的设备列表显示本机和全部已配对设备。侧栏底部的当前设备和列表使用相同的状态标记。绿点表示在线，灰点表示离线，转圈表示正在连接。拖动行右侧的手柄调整顺序，顺序保存在这台设备上。长按其他设备的名称，在弹出菜单中点「删除设备」即可断开并撤销配对。点击菜单外部返回原位置。点标题左侧的扫码图标配对，点右侧的二维码图标显示本机配对码。下滑抽屉顶部或轻触抽屉外部即可收起。

- **Pie 配对**　在电脑上点「添加设备」，在手机的设备抽屉中点左上角的扫码图标打开全屏相机。同一局域网下也可以在扫码页切换到「输入配对码」，输入二维码下方的 6 位数字。关闭全屏配对页会直接回到设备列表。需要手机出码时，点设备列表右上角的二维码图标。数字右侧的蓝色圆环显示剩余时间。停留在手机出码页时，配对码过期后自动更新。收到配对请求后停止换码。核对两端显示的八个字符，一致时在两台设备上分别点「允许配对」。二维码和 PIN 在两分钟内有效，共用五次尝试机会。确认时任一端拒绝或取消，两个码同时失效。请勿分享二维码或数字。配对即授予双方访问会话和调用对方工具的权限，只与可信设备配对。桌面可在「管理设备」中移除设备以撤销本机授权。手机端只支持 Pie 连接。
- **SSH（仅桌面）**　首次连接输入主机、端口、用户名，选择密码或 SSH 私钥。先核对主机指纹再登录。只保存主机信息、指纹和可选的本机密钥路径。密码、口令和导入的私钥不落盘。远端非交互式 shell 的 PATH 需要能找到同版本的 `pie`。macOS 和其他 Unix 主机上，`pie server --attach` 优先接入同一账号、同一全局数据目录的 Pie App。找不到运行中的 App 时以及 Windows 上会启动独立的 stdio 服务，该服务随 SSH 连接退出。
- **接入正在运行的会话**　保持主机 App 在运行，选中该主机后打开会话。可查看正在生成的内容，发送引导或排队消息，回答问题和停止回合。断开远程连接或切换设备不会停止主机回合。显式关闭会话对所有查看者生效。
- **外出使用**　首次配对请将两端升级到新版。已有配对记录继续有效。通过 PIN 配对后也可以跨网重连。早期未保存中继标识的设备如需中继重连，须在两端启用中继后重新配对。出门前完成配对，让 Mac 保持唤醒并运行 Pie。手机打开 Pie 后在设备列表里切换到 Mac。网络切换后，检测到断线并重新连接可能需要约一分钟。手机被系统挂起后无法保证接受连接。
- **连接与隐私**　手输 PIN 仅限同一局域网直连。跨网首次配对请扫码，优先尝试全局 IPv6、IPv4。二维码使用独立的一次性密钥，不含 PIN。打开配对页时，Pie 也会向 [Magic Wormhole 公共中继](https://github.com/magic-wormhole/magic-wormhole-transit-relay) 登记临时会合号。扫码直连不可用时，两端可通过中继建立端到端加密连接。中继可以看到双方的网络地址、会合标识、流量大小和时间，不会收到 PIN 或二维码密钥，也无法读取会话内容。自动重连使用单独的随机标识。公共服务或网络不可用时无法保证跨网连接。启动前设置 `PIE_RELAY=off` 可关闭中继，或在两端用 `PIE_RELAY=host:port` 指定同一自建 Transit v1 服务。`PIE_DISCOVERY=off` 可关闭局域网发现和 PIN 配对。

### 手机界面

展开侧栏后，顶部搜索框按标题或会话 ID 筛选。轻点会话打开，长按可置顶、重命名、派生新会话或删除。选择「重命名」后直接在列表里编辑，按键盘上的完成键保存，点击其他位置取消。轻点底部设备名打开设备抽屉，当前手机名称后显示「本机」，勾选标记表示正在使用的设备。下滑抽屉顶部可关闭。设备名右侧的按钮用于切换明暗模式。

iOS 使用 Framework7 的 iOS 主题和内置玻璃样式，Android 使用 Material 主题。工具栏和设备菜单均在页面内呈现。设备抽屉内的前进和返回使用 Framework7 主题的页面转场，开启「减少动态效果」后跳过动画。开启「降低透明度」或「增强对比度」时，界面改用实色。iOS 隐藏键盘上方的网页表单工具条。键盘弹出时，顶部导航保持原位，输入框跟随可视区域上移。输入栏和底部弹出菜单使用不透明底色，避免正文透过控件。已滚到底部的对话跟随输入框，正在阅读的历史消息保持原位。新对话的欢迎语和快捷提示随键盘轻微缩小，收起键盘后恢复。

### iOS

点击标题下的设备名，再点「iPhone 本机」右边的齿轮，可设置本机的 Base URL、API Key 和默认模型。地址使用 HTTPS，兼容 OpenAI 的服务如需 `/v1`，请一并填写。「测试连接」请求该地址下的 `GET /models`，不会发起对话。服务不支持列出模型时，可以手动输入模型 ID。右上角勾号保存，返回放弃修改。

本机配置保存在 iOS 钥匙串，优先于文件中的模型配置。已有密钥不会回传给页面，眼睛按钮只显示新输入的值。更换地址必须重新填写密钥。默认模型用于新对话，更换服务地址时已打开的本机会话也会切到新模型。本机任务运行时请等结束再更换地址或密钥。设置不会切换当前设备，也不会改动配对设备的配置。

扫码和输入配对码都在 UIKit 全屏页面完成。扫码使用 AVFoundation 识别二维码，相机画面不离开手机。

在安装了 Xcode、Tauri 2 CLI 和对应 Rust target 的 Mac 上，从 `crates/app` 运行 `cargo tauri ios init` 生成本地工程，再用 `cargo tauri ios dev` 选择设备。真机需要开发签名和开发者模式。只编译 Rust 库可在仓库根目录运行：

```sh
cargo build -p pie-app --lib --target aarch64-apple-ios-sim
cargo build -p pie-app --lib --target aarch64-apple-ios
```

访问 Mac 上的会话无需在手机上配置模型。手机也可以托管本地会话，使用「文件」中 Pie 文档目录下的 `config.toml`，启动时加载。手机本地没有桌面 shell 工具。会话日志和设备身份文件放在应用私有目录。

## 浏览器启动

```sh
cargo run --features web -- server 0
```

打开终端打印的本机链接。`pie server 0` 自动分配端口，`pie server 8080` 等同于 `pie server 127.0.0.1:8080`。
需要 WASM 时用 `--features web,wasm`。浏览器资源在编译时嵌入，
修改前端后重新构建。浏览器和桌面各自拥有会话，切换客户端前先关闭原会话。

## 使用与验证

- 标题栏左侧依次为侧栏开关、搜索会话（⌘K / Ctrl+K）、新建会话（⌘N / Ctrl+N）。收起侧栏不改变这三个按钮的位置。搜索按标题或会话 ID 匹配，Enter 打开首条结果，Esc 关闭。侧栏底部点击月亮或太阳切换明暗。首次使用跟随系统，手动选择后记住偏好。
- 侧栏默认宽 245px，按住它与主界面之间的边界左右拖动可改宽度（190–460px，窄窗口的推拉侧栏不出拖动条），松手后记住，下次打开和收起再展开都沿用。
- macOS 桌面使用系统窗口按钮，拖动顶部空白区域可移动窗口。浏览器和桌面共用同一套布局，窄窗口自动收起侧栏。
- 输入后按 Enter 发送，Shift+Enter 换行。输入法合成期间的 Enter 只提交候选，不会发送。停止按钮或 Esc 取消当前回合。
- 工具调用按「图标、工具名 · 参数摘要」展示，和 TUI 共用摘要规则。失败、超时或被拒绝时标红。展开后标题区换行显示完整命令、路径或代码，下方只显示工具输出。生成期间可看思考和工具输出。思考以折叠卡片展示，标题同 TUI 的 `Thought for 3.4s`（耗时取消息的 `thought_ms`；流式思考期间不显示卡片，只有底部活动行，思考完毕（首个正文增量）后才出现）；草稿结算后挂在那条消息上（调用工具时不会消失）。完整消息结算后用成品替换草稿。
- 运行中，输入框上方的活动行会转圈并计时（转圈 + `正在思考… 3.4s`），耗时口径同 TUI 状态栏；空闲时只留文字。
- 桌面端单击顶部标题打开子任务搜索框。浏览器也保留侧栏底部的「子任务」。运行中的任务排在前面，每条只显示一行描述。按名称、描述或状态筛选，↑↓ 选择，Enter 打开，Esc 关闭。悬停在活动任务上可打断或结束任务。
- 桌面端双击顶部标题或侧栏会话标题可就地重命名，Enter 保存，Esc 取消。侧栏按最后一次提交新消息的时间排序和分组，空会话使用创建时间。查看、重命名、重试、保存和关闭会话不会改变分组。悬停会话行可置顶、派生新会话或删除。派生不需要先打开原会话。删除直接移除会话，没有撤销。删除前需停止运行中的回合，等排队和运行中的子任务结束，常驻子任务需先退出。
- 手机输入框底部的「＋」打开系统文件选择器，附件在发送时才上传到当前设备。连接远程主机后，轻点旁边的文件夹按钮，可输入主机路径或选择最近目录。
- 桌面本机的目录按钮打开系统文件夹选择器，取消不创建会话。桌面连接远程设备时和电脑浏览器中可输入主机路径或选择最近目录。
- 主对话模型名左侧的圆环显示最近一次上报的输入 tokens 占模型总窗口的比例。低于 75% 为绿色，达到 75% 变黄。手动摘要和归档后按实测结果更新。没有用量上报时显示灰色空环。手机上轻点圆环，输入框上方显示占比和 token 用量，2.5 秒后自动消失，再点一次可提前收起。桌面端悬停查看用量，点击查看详情。回合结束后，两端都可用 `/status` 查看完整报告。
- 连接时后台加载一次模型列表，点击输入框右下角的模型名即可选择模型或调节思考强度。列表保持服务端顺序，切换时只移动勾选标记。滑块按当前模型的档位生成，最左侧关闭思考。悬停查看原始 ID，也可以用 `/model <id>` 切换未列出的模型。
- 扩展提问会显示来源和所属会话。问题按到达顺序展示，关闭或取消后撤销。
- `cargo test --all-features --test cli_server` 用回环模拟端点和隔离目录验证真实二进制。
  如需覆盖 WASM 弹窗，先构建 [safe_bash](../examples/wasm-safe-bash)，再用环境变量
  `PIE_WASM_SAFE_BASH` 指定组件路径。该测试用 `echo rm` 触发示例的词匹配。

## 输入框命令

在输入框开头键入 `/` 可以浏览命令。用 ↑ ↓ 选择、Tab 补全、Enter 执行，Esc 先关闭候选。键入 `@` 搜索工作区文件，点击候选或按 Tab、Enter 将相对路径添加为可移除的引用。带多段目录的绝对路径仍作为普通消息发送。

- `/help`、`/status`、`/balance` 分别查看命令、会话信息和账号余额。`/status` 包含用量、工作目录、工具和扩展信息。余额查询需要端点提供该接口。
- `/cd ~/Projects`、`/model <id>`、`/thinking high` 只影响当前会话。无参数时显示目录或打开相应菜单。
- `/compact` 调用当前模型生成交接摘要，`/clear` 在本地归档较早消息。上下文变化后，应用会把保留的上下文发给模型测量用量。两者都原样保留最近 `keep_last_turns` 轮，默认 1 轮。历史仍可回看。`/save` 显式保存。
- `/task` 查看运行中的任务，`/task all` 查看全部。`/task name=review 检查测试` 直接派发子任务。`/info` 查看当前 Agent 和子节点。
- `/tab review` 或点击子任务列表中的任务，打开子对话。子对话与主对话共用消息气泡、Markdown、思考和工具卡片。运行时每 1.5 秒检查一次历史更新。点击顶部路径可回到任意上级，`/tab main` 或 Esc 返回主对话。各对话分别保留草稿、滚动位置和卡片展开状态。
- 在子对话里输入文字可直接递话，也可以用 `/send review 先看集成测试` 指定目标。已结束的直属任务会沿用其历史重启。附件、工作目录、模型选择和重试只在主对话提供。
- `/cancel` 打断当前视图对应的回合，`/exit review` 结束指定子任务。两者可用 `review*` 等模式选择本会话内的子任务。`/exit` 保存并关闭当前会话，桌面应用继续运行。

命令目录来自 [Rust 共享定义](../crates/core/src/commands.rs)，由 [Web 命令入口](../web/commands.js) 映射到菜单和领域 RPC。命令本身不写进聊天记录。创建任务和递话可能触发模型调用。终端专用的 `!cmd`、`!!cmd` 不在桌面命令表中。

## 输入附件

点击「＋」直接选择本机文件或图片，支持多选。也可以拖入文件，或在输入框粘贴截图。
点击缩略图放大预览，点击 × 移除。发送前原件只保存在本地页面内存里，切换会话会保留草稿，刷新页面会丢失未发送的内容。发送后文件副本保存在会话目录中，模型请求按需上传或内联。

- 图片支持 PNG、JPEG、WebP、GIF 和 BMP。默认以 Base64 内联，单张上限 8 MiB。
- UTF-8 文本、代码、Markdown、CSV 和 JSON 单个上限 256 KiB。启用 Files API 时优先上传，关闭或上传失败时随正文发送。较大的项目文件可通过 `@` 引用，只发送相对路径，模型需要时调用 `read`。
- PDF、Word、PowerPoint、Excel、EPUB 和 MOBI 需要模型端点支持 Files API，并在配置里启用。默认关闭上传；启用后会优先上传图片，文档解析可能收费。
- 每条消息最多 12 项，上传合计最多 32 MiB。用户消息写入会话后清空草稿，后续模型请求失败时可使用会话副本重试。协议见 [用户附件](rpc.md#用户附件)。

```toml
[files]
api = true
purpose = "text_recognition"
```

## 浏览器回归测试

`tests/web.cjs` 使用临时会话和本机模拟模型，覆盖流式输出时的卡片与滚动位置保持、侧栏拖动、子任务搜索与切换、上下文圆环、Markdown 表格、回到底部按钮和流式思考卡片。测试需要 Node.js、`playwright-core` 和 Chromium。可用环境变量 `CHROMIUM` 指定浏览器可执行文件路径。

```sh
cargo build --all-features
node --test tests/web.cjs
```

## 历史方案存档

以下 §0–§11 保留早期 **Tauri 进程内持有 Session** 的讨论，便于查阅终端与桌面的行为差异。
其中关于跳过 RPC、全局改造 `ask`、构建入口和工期的结论仅适用于旧方案。当前实施顺序见 [事件设计 §8](events.md#8-文件布局与实施顺序)。

<details>
<summary>展开旧版 Tauri 进程内方案</summary>

## 0. 一句话

**Tauri 比「浏览器 + 协议」省一层（传输 + 安全 + 守护进程），但最贵的两层（无头控制器 + 前端）
一个也少不了。** 收敛点：**接口已经存在**（`ui::Msg` 那份数据契约，现有 TUI / CLI 两个实现），
要做的不是引进 trait，而是把 `ask` 的回执从 `Msg` 里拆出去，并补上方向相反的「前端 → 库」契约。

成本：**1–1.5 周**到能日常用（不含打包分发）；对齐 TUI 细节再一周。

---

## 1. 为什么 Tauri，不是 Electron

| | Tauri | Electron |
| --- | --- | --- |
| 后端 | **pie 自己那个进程**（`Session` 直接进程内用） | 要么**走 sidecar**（＝把省掉的协议层加回来），要么重写 |
| 运行时 | 系统 webview（WKWebView / WebView2 / WebKitGTK） | 带 node（包体 150 MB+） |
| 唯一优势 | — | webview 版本统一（固定 Chromium） |

Electron 的后端约束是结构性的：它拿不到 Rust 的 `Session`，只能重新引入一层进程间协议。放弃。

---

## 2. 相比「浏览器 + 协议」方案，Tauri 省掉了什么

| web / RPC 方案要做的 | Tauri 下 |
| --- | --- |
| HTTP + WS 服务端（新引 axum / tungstenite） | **不需要**，Tauri 自带 IPC |
| 绑定 localhost + token + 远程访问策略 | **不需要**（没有端口） |
| daemon 化 / `docs/rpc.md §5` 的 A vs A′ 之争 | **不需要**，`Session` 进程内 |
| 跨进程状态回执、缓存一致性 | **不需要**，读同一份内存 |

`docs/rpc.md` 最纠结的三节（§5 会话归谁、§7 安全、§4 传输无关）在桌面 GUI 这条路**整节作废**。

---

## 3. 工作量分解

| 层 | 量 | 说明 |
| --- | --- | --- |
| **无头控制器**（Rust） | 600–1200 行（MVP）/ 1500+（对齐 TUI） | **主要成本**，Tauri 一行都不帮 |
| **命令集 + 事件通道**（Rust） | 200–400 行 | `#[tauri::command]` + `Channel`/`emit` |
| **前端**（web 技术） | 800–1500 行（MVP）/ ~3000（对齐） | markdown / ANSI→HTML / 高亮都有现成库 |
| 打包分发 | +1–3 天 | `cargo tauri build` + macOS 签名/notarize + Linux 依赖说明 |

控制器为什么这么贵：`crates/tui/src/app.rs` **总计 8604 行、非测试约 3980 行、267 个方法**，其中渲染
（`render*`，`app.rs:3337`→`3582`）只占 ~250 行，其余全是状态机——回合怎么起、`Fact` 怎么应用到
消息流、`Snapshot` 怎么刷、**15 条 `/` 命令**（`crates/tui/src/commands.rs:21`）、子 agent 与 tab
（`tabs.rs` / `agents.rs`）、`@` 文件索引、模型与思考档、ask 弹窗。**抽出来或照写一份精简版，
两条路都得走一遍。**

---

## 4. 「和 Rust 紧密嵌合」要打三折

1. **JS ↔ Rust 仍是一条 JSON 序列化边界**。`message/delta` 是**每 token 一条**，Tauri 的 channel
   也是序列化 + webview postMessage，照样痛 → **增量合并必须在 Rust 侧做**（每 ~50 ms 一批）。
   这与 `docs/rpc.md §4` 的 `coalesceMs` 是同一件事，别因为「进程内」就省掉。
2. **别把渲染搬回 Rust**。`tui-markdown → ratatui Text` 是终端约束的产物；GUI 侧该让 JS 做
   markdown / 高亮，「贴 Rust」在这层收益是负的。
3. 真正的好处只有一条但很值：**类型与状态同源**——命令集错了编译器报、事件名复用
   `Topic::name()`（`crates/core/src/event.rs`）、`Ask` / `Answer` 直接序列化，不用手写两份。

---

## 5. Tauri 特有的坑（按会先撞上的顺序）

1. **运行时冲突（第一小时就撞）**：`main()` 现在是 `let rt = Runtime::new(); rt.block_on(run(cli))`
   （`src/main.rs:213-214`），而 Tauri 自己跑 tokio。在 Tauri 的异步命令里再 `block_on` 一个新
   runtime 会 panic（*cannot start a runtime from within a runtime*）。解法：GUI 分支**别建自己的
   runtime**，反过来把我们的 handle 注入 Tauri（`tauri::async_runtime::set(rt.handle().clone())`），
   `main` 线程上只 `Builder::run`（macOS 要求主线程跑事件循环）。
2. **`ui::ask` 是阻塞的**：`std::sync::mpsc::recv_timeout`（`crates/core/src/ui.rs:277`），从 `crates/core/src/wasm.rs:486`
   的阻塞线程上调。GUI 里**不能落在 tokio worker 上**（默认 4–8 个，几个弹窗就占满）→ 专用线程或
   `spawn_blocking`。
3. **`!!cmd` 的「让出终端」不存在**：`App::run` 里 `pending_foreground` / `suspend_terminal`
   （`crates/tui/src/app.rs:583`、`:590`）在 GUI 没有对应物 → GUI 下 `!` / `!!` 改成**捕获输出 + 面板流式**。
   这是一处真实的行为分叉，要提前定。
4. **`ui::install` 是进程级单例**（`OnceLock`，`crates/core/src/ui.rs:225`）：一个进程只装一个前端出口。单窗口
   没问题；多窗口共享一条会话要先把 sink 改成扇出（~50 行 + `Msg` 全量 `Clone`）。
5. **依赖与 feature 门控**：仓库现在**零系统 C 依赖**（`docs/build.md:13` 专门强调）、**没有
   `build.rs`**。Tauri 要新增 `build.rs` + `tauri.conf.json` + `frontendDist`，且 `ui` feature
   **不能默认开**（否则所有 CLI 用户背编译时间与体积）、**绝不能进 Python 绑定**（照 `tui` 的
   `default-features = false` 隔离，`src/lib.rs:108,112`）。`Cargo.toml:24`
   `required-features = ["cli", "tui"]` 要改，否则 `--features ui` 建不出 bin。
6. **前端资产可以零构建**：`dist/` 放原生 HTML+JS，`withGlobalTauri` 拿
   `window.__TAURI__.core.invoke`，**不需要 node/npm**。上 Svelte/React 才要工具链。这个决定
   最好在 M0 就定。
7. **OHOS 直接不可用**：Tauri 不支持。`ui` feature 在 `target_env = "ohos"` 要像 `wasm` 那样显式
   挡掉（`docs/build.md:24` 那条 TUI 路继续保留）。
8. **GUI 没有 `render_to_string` 那样的快照测试**：TUI 有 `app.rs:3582` 的 buffer 快照兜底，
   webview 不可测 → **前端逻辑尽量拆纯函数**，否则只能手工验收。
9. **Tauri 2 的 capabilities / ACL** 与插件（文件对话框、剪贴板都要换掉现在的 `arboard`）——
   具体行为**未实测**，M0 开空窗口那一步验证。

---

## 6. 接口抽象：`ui::` **已经**是接口（而且是数据，不是 trait）

```rust
type Sink = Box<dyn Fn(Msg) + Send>;                    // crates/core/src/ui.rs:223
pub fn install(sink: impl Fn(Msg) + Send + 'static) -> Guard;   // crates/core/src/ui.rs:237
pub enum Msg { Tab, Status, Ask, Notice }               // crates/core/src/ui.rs:184（四个子域）
```

`sink` 是 `Fn(Msg)` 的 trait object（动态分发已经有了），`Msg` 是**数据契约**。装 sink 的地方
现在就有**两个产品前端**：

| 实现 | 位置 | 说明 |
| --- | --- | --- |
| TUI | `crates/tui/src/app.rs:544` | 闭包把 `Msg` 转成 `UiEvent` 塞主循环 |
| CLI（无界面） | `src/main.rs:240` | 只认 `Notice`，往 stderr 打 `\r\x1b[K` |

**CLI 那个就是「另一个实现」，它证明了这条接口形状够用**（~60 行闭包，库一行没改）。
GUI 要做的只是第三个同形状的闭包：`Fn(Msg)` → 序列化 → webview。

⚠ 别混层：guest 扩展看到的那层是 **WIT**（`wit/v1/pie.wit:82-126`，`tab-open/tab-push/status/
notify/select/confirm/input` 已是同步强类型契约）。GUI 只动 `ui::` 这层，WIT 一个字不改。

### 6.1 为什么**不该**改成 `trait Frontend`

1. trait 是语言内、同进程的；GUI 的边界在 JS 那边，trait 过不去，最后还是要序列化成数据。
2. trait 是**静态形状**：加一个 UI 能力 = 改 trait + 改 N 个 impl，**没有一处会因漏改而报错**
   ——正是 `docs/rpc.md §2.1` 记的 pyplugin 死法之二。
3. TUI 的「实现」本质上就是一个闭包（`app.rs:544` 只做一个 `tx.send`），trait 只是多套一层。

**判据：跨边界的东西只能是数据。** 要的是可序列化、可广播、能写 golden JSON 测的契约 → `Msg` 这类
数据，不是 `trait`。

---

## 7. `ask` 是唯一的破口

四个分支里三个是 fire-and-forget（`Tab` / `Status` / `Notice`）。`Ask` 是唯一的**同步反向等**，
于是把一条回执通道塞进了 `Msg`：

```rust
Ask { ask: Ask, reply: Sender<Answer> },   // crates/core/src/ui.rs:184
```

| 后果 | 证据 |
| --- | --- |
| **`Msg` 不可 `Clone` / 不可 `Serialize`** | `crates/core/src/ui.rs:183` 注释明写「没有 `Clone`/`PartialEq`：`Ask` 里握着一条 `Sender`，那是**一次性的**」 |
| **不能广播、不能多前端** | `install` 是覆盖式单槽（`OnceLock`，`crates/core/src/ui.rs:225`） |
| **把「前端必须能同步回答」写进契约** | `ask()` 用 `mpsc::recv_timeout(100ms)` 分片阻塞（`crates/core/src/ui.rs:277`、`ASK_SLICE` `:268`）——这是**调用方**（wasm 宿主线程，`crates/core/src/wasm.rs:486`）的性质 |

第三条最要命：一旦抽成 `trait Frontend { fn ask(&self, …) -> Answer }`，就等于**强迫所有实现同步
阻塞**，而 webview 天生事件驱动。

### 7.1 正确的抽象：把回执挪出 `Msg`

```rust
// 下行（库 → 前端）：可 Clone + Serialize 了
enum Msg {
    Tab { key: String, op: TabOp },
    Status { key: String, text: Option<String> },
    Notice(Notice),
    Ask { id: AskId, ask: Ask },        // ← 只带 id
}

// 上行（前端 → 库）：对称的新入口
pub fn answer(id: AskId, ans: Answer);
```

`ask()` 内部改成 `HashMap<AskId, Sender<Answer>>`（现在那个 tx 随 `Msg` 走）。**约 100–150 行**。

为什么是正确抽象而不只是语法修补：**`ask` 的回答在方向上属于「前端 → 库」**，寄居在「库 → 前端」
的 `Msg` 里是方向归错了。

改完的效果：
- `Msg` 全部可 `Clone + Serialize`（`Ask` / `AskKind` / `Choice` / `Notice` 已经都是
  `derive(Clone, PartialEq)`，只有那条 `Sender` 卡着）。
- **TUI 的实现只需改一行**（从 `Msg` 读 `id`）；**CLI 那个实现一行不改**（本来不看 `Ask`）。
- **GUI 的实现形状自然浮现**：`Fn(Msg)` → webview（Tauri channel）；`answer` 从
  `#[tauri::command]` 进来。

⚠ **重构时别把有界等待改成无界**：`ask()` 那 100 ms 分片 + 查 `cancel` 是给 wasm epoch 用的
（配合 `Ctx::awaiting_user` 旗标，见 `crates/core/src/ui.rs:275` 的注释）——无界阻塞会让 epoch 心跳白白烧掉
工具的预算。

---

## 8. 真正缺的抽象在**另一个方向**

`ui::` 管「**库 → 前端**」。GUI 还需要「**前端 → 库**」（用户能做的事）：

- 这一层**目前没有接口**：TUI 是直接 `Arc<Mutex<Session>>` + `app.rs` 里 15 条 `/` 命令的私有方法。
- 但形状已经有了：`Actions`（`crates/core/src/action.rs`）就是 `submit(method, args) -> Value`，还分
  **立即档 / 排队档**（`IMMEDIATE` / `QUEUED`）——因为要 `&mut Session` 的方法只能在 apply point
  执行。这正是现成的样板。

所以整套抽象是**两份方向相反的数据契约**：

| 方向 | 契约 | 现状 |
| --- | --- | --- |
| 库 → 前端 | `ui::Msg`（4 分支） | **已有**，只需把 ask 回执拆出去（§7.1） |
| 前端 → 库 | `Request`（prompt / cancel / set_model / switch_session / compact …） | **缺**；`Actions` 是一半样板 |

`ask` 的回答在方向上属于第二份——这从另一角度印证了「它不该待在 `Msg` 里」。

已有的可用接缝（GUI 的 `Request` 直接投影这几样，不另造 API）：

| 接口 | 位置 |
| --- | --- |
| `Pie::on(name, f)` 订阅事件 | `crates/core/src/pie.rs` |
| `pie.cancel.clone()` 获取取消信号 | `crates/core/src/pie.rs` |
| `pie.bus.clone()` 获取事件总线 | `crates/core/src/pie.rs` |
| `pie.ctx().ui.install(handler)` 注册宿主界面回调 | `crates/core/src/ui.rs` |
| `Pie::turn(..)` 以独占借用运行一轮 | `crates/core/src/pie.rs` |
| `Session::context()` 和 `Session::history()` 读取模型上下文和完整历史 | `crates/core/src/session.rs` |
| `Pie` / `Chat`（进程内 SDK） | `crates/core/src/pie.rs` |

---

## 9. 明确**不要**抽象的两样

1. **不要抽象「渲染」**。TUI 是 ratatui 逐帧重绘 + `pane::layout` 自己折行（`pane.rs`，2124 行）；
   GUI 是 DOM diff。**两者之间没有可共享的渲染抽象**，可共享的只有数据契约。
   （`docs/rpc.md §6` 说的「渲染零改动」只对**TUI 自己**成立，对 GUI 不成立。）
2. **不要把等待策略塞进契约**。`ask` 的分片间隔、超时、取消语义是**调用方**的事，不是前端的事；
   前端只负责「显示一问、收集一答」。

---

## 10. 落地顺序

| 步 | 内容 | 量 |
| --- | --- | --- |
| **M0**（半天） | `--bundle tui\|ui` + `ui` feature + 空窗口 + 一条 `invoke("ping")` 通；同时验证 runtime 注入与 ACL | ~150 行 |
| **M1**（2–3 天） | 控制器最小面 + `prompt`/`cancel` + 事件流（增量合并）+ 消息流 UI | ~600 Rust + ~400 JS |
| **M2**（2–3 天） | 工具卡片、markdown、模型/思考档、会话列表/切换、ask 弹窗 | ~400 + ~600 |
| **M3**（1 周） | 对齐 TUI：`/` 命令面板、`@` 补全、图片粘贴、tab / 子 agent、任务面板、`!` 面板化 | ~800 + ~1500 |
| **M4** | 打包分发：`cargo tauri build`、macOS 签名/notarize、Linux webkit2gtk 说明 | 工程活，非功能 |

**前置项（可先做，对 TUI / CLI 零行为变化）**：§7.1 拆 `ask` 回执（~100–150 行，单独一个提交）。

CLI 侧的改动点（M0 全部落在这几处）：

- `src/main.rs:33` `struct Cli` —— 加 `--bundle <tui|ui>`（`ValueEnum`，缺省 `tui`）
- `src/main.rs:221` `is_tui(cli)` —— 判据同时决定「要不要往 stderr 画」（`:240` `init_progress_sink`）
  与 `interactive`（`:528`）；`ui` 形态也要一并纳进来
- `src/main.rs:603` `pie::run_tui(...)` —— 前面加一层分发
- `Cargo.toml:24` + `src/lib.rs:108,112` —— 新 `ui` feature 的隔离

---

## 11. 待定

1. **前端技术选型**：零构建原生 JS（最快、不引 node）vs Svelte/React（长期体验好，要 node）
   ——决定 `dist/` 的组织方式，越早定越好。
2. **功能终点**：轻量控制台（M1–M2 就收）vs 复刻 TUI 的 tab / 子 agent / 任务面板（M3 那周）。
3. **多窗口 / 多会话**：一窗口一条会话（`Arc<Mutex<Session>>`，最简单）vs 多窗口共享或并发多条
   （要动 `ui::install` 单例 + tab 那套模型）。

</details>
