# pie

Pie 是用 Rust 实现的编程助手，源自 [pi](https://github.com/earendil-works/pi)。可以在终端、桌面或浏览器里使用，也提供 Rust SDK 和 Python 绑定。

## 快速开始

在仓库根目录运行以下命令，将 `pie`、`pie-app`、`pie-cu` 和 `pie-dive` 安装到 `~/.cargo/bin/`。桌面端需要 Tauri 2 构建环境。

Windows（PowerShell）

```powershell
.\install.ps1
pie setup --global
```

脚本还会为 Dive 选用的 Python 安装 IPython 和本仓库的 Pie 绑定。需要 Python 3.9+ 和 pip，使用不含 pip 的虚拟环境时可用 uv。系统 Python 使用当前用户目录。只安装 Rust 程序可用 `.\install.ps1 -SkipPython`。解释器选择和验证见 [Dive 安装说明](docs/dive.md)。

可用 `.\install.ps1 -BinDir D:\Tools\bin` 指定安装目录。脚本也支持环境变量 `BINDIR` 和 `CARGO_TARGET_DIR`，相对路径以仓库根目录为准。

macOS / Linux

```sh
make install
pie setup --global
```

`make install` 同时更新 Dive 用的 IPython 环境和本地 Python 绑定。若未配置解释器且没有现成环境，会创建 `~/.pie/envs/dive`。只安装 Rust 程序可用 `make install SKIP_PYTHON=1`。

只安装命令行和 Web 端可用 `cargo install --path . --features web`。

默认使用 DeepSeek。在 `~/.pie/config.toml` 中填写 `api_key`，或设置环境变量 `OPENAI_API_KEY`。接入其他兼容服务时，修改 `base_url` 和 `model`。

```sh
pie                         # 进入交互式终端
pie "看看这个项目的结构"     # 执行一次任务
pie -r                      # 继续上次会话
pie sessions                # 查看历史会话
pie --help                  # 查看全部选项
```

回合运行时，按 Enter 追加消息，默认在下一次模型请求前引导当前任务。在 `~/.pie/config.toml` 顶层设置 `follow_up = "queue"` 可改为排队，默认值是 `"steer"`。单条消息可用 ⌘ Enter（其他平台 Ctrl Enter，终端 Alt Enter）切换到另一种方式。

会话使用 [V4 日志](docs/session-state.md)。旧版会话无法直接恢复，Pie 不会自动迁移或改写它们。

## 桌面与浏览器

```sh
pie app                         # 后台启动桌面端，终端立即可用
pie server 0                    # 用浏览器打开终端打印的链接
pie server 8080                 # 固定本机端口
```

`pie app` 会在 `pie` 同目录和 `PATH` 中查找 `pie-app`。启动后可以关闭终端。需要在前台调试时可直接运行 `pie-app`。无参数的 `pie server` 通过标准输入输出提供 JSON-RPC。

在手机上点会话标题下方的设备名，[扫码配对](docs/gui.md#设备与远程会话)或在同一局域网内输入六位 PIN。双方确认后就能继续操作 Mac 上的会话。桌面端也支持 SSH。

macOS 桌面端点击发送键左侧的麦克风开始听写。首次使用请允许麦克风访问，从终端启动时授权弹窗可能显示终端名称。点击勾号完成，按 Esc 取消并恢复原文。识别结果留在草稿里，确认后再发送。听写使用系统当前语言和本机识别，单次最长 2 分钟，切到其他应用时自动结束。不支持本机识别时不会改用云端。

## 工具

默认内置 `read`、`edit`、`writ` 和 `bash`。工具能直接修改本地文件和执行命令，请在可信项目中使用，勿分享浏览器启动链接。

```sh
pie --tools read                       # 只读文件
pie app --tools core,exec,task         # 增加 Python 解释器和子任务
```

要让所有入口默认使用同一组工具，在 `config.toml` 中设置 `[expose]` 下的 `tools`。

```toml
[expose]
tools = ["core", "exec", "task"]
```

[持久 Python 工具](docs/repl-tool.md) 支持通过 `--tools core,exec,cu` 启用两个独立的 IPython 解释器。`cu` 工具通过 [pie.cu](docs/cu.md) 调用原生桌面后端，可操作本机桌面并将窗口截图发给模型。

在 `[expose]` 添加 `mcp = ["cu"]`，Pie 就能通过 MCP 调用本地 CU。也可以[连接外部 stdio 或 HTTP 服务](docs/extension.md#mcp-客户端)。

用 `pie mcp --list` 查看支持 MCP 的扩展，`pie mcp --list cu` 查看 CU 工具。外部 MCP 客户端可用 `pie mcp cu` 启动 [CU 服务](docs/cu.md#接入-mcp-客户端)，或用 `pie mcp` 按[配置](docs/extension.md#stdio-mcp-服务)导出。

[Pie CU](docs/cu.md) 提供 macOS 和 Windows 的窗口枚举、控件树和 10 种操作。`pie cu act` 支持单个动作或动作数组。用 `pie cu status` 查看权限，`pie cu windows` 列出窗口。两端均支持 `act --background` 定向操作，Windows 对焦点和组合键有限制。Windows 和 macOS 14+ 可用 `screenshot` 单次截图或 `attach` 持续观察一个窗口。

[Pie Dive](docs/dive.md) 支持跨应用操作。安装 IPython 和本仓库的 Python 绑定后，运行 `pie dive` 打开屏幕底部的语音输入框，或用 `pie dive "任务"` 直接在终端执行。默认会把主显示器画面和当前应用的控件树发送给模型。用 `--app` 或 `--window` 限定范围，`--tree-only` 关闭截图。运行中在同一个输入框或终端提交修正即可引导当前任务。macOS 和 Windows 加 `--foreground` 可使用系统鼠标和键盘执行前台操作。默认在会话目录保留调试记录、控件树和截图，临时运行用 `--no-save`。模型生成的 Python 在本机执行，没有沙箱。

## 文档

- [桌面与浏览器](docs/gui.md) · [JSON-RPC](docs/rpc.md) · [事件与 Hook](docs/events.md)
- [Rust SDK](docs/sdk.md) · [Python 绑定](docs/python-bindings.md) · [示例](examples/)
- [工具契约](docs/tool-contract.md) · [WASM 扩展](docs/wasm-extension.md) · [子任务](docs/task.md)
- [构建](docs/build.md) · [内部结构](docs/internals.md) · [更新记录](docs/CHANGELOG.md)
