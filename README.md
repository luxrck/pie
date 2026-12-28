# pie

Pie 是用 Rust 实现的编程助手，源自 [pi](https://github.com/earendil-works/pi)。可以在终端、桌面或浏览器里使用，也提供 Rust SDK 和 Python 绑定。

## 快速开始

在仓库根目录运行以下命令，将 `pie`、`pie-app`、`pie-cu` 和 `pie-dive` 安装到 `~/.cargo/bin/`。桌面端需要 Tauri 2 构建环境。

Windows（PowerShell）

```powershell
.\install.ps1
pie setup --global
```

可用 `.\install.ps1 -BinDir D:\Tools\bin` 指定安装目录。脚本也支持环境变量 `BINDIR` 和 `CARGO_TARGET_DIR`，相对路径以仓库根目录为准。

macOS / Linux

```sh
make install
pie setup --global
```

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

## 工具

默认内置 `read`、`edit`、`writ` 和 `bash`。工具能直接修改本地文件和执行命令，请在可信项目中使用，勿分享浏览器启动链接。

```sh
pie --tools read                       # 只读文件
pie app --tools core,exec,task         # 增加 Python 解释器和子任务
```

要让所有入口默认使用同一组工具，在 `config.toml` 中设置 `[tools]` 下的 `spec`。

```toml
[tools]
spec = ["core", "exec", "task"]
```

[持久 Python 工具](docs/repl-tool.md) 支持通过 `--tools core,exec,cu` 启用两个独立的 IPython 解释器。`cu` 工具通过 [pie.cu](docs/cu.md) 调用原生桌面后端，可操作本机桌面并将窗口截图发给模型。

[Pie CU](docs/cu.md) 提供 macOS 和 Windows 的窗口枚举、控件树和 10 种操作。`pie cu act` 支持单个动作或动作数组。用 `pie cu status` 查看权限，`pie cu windows` 列出窗口。两端均支持 `act --background` 定向操作，Windows 对焦点和组合键有限制。Windows 和 macOS 14+ 可用 `screenshot` 单次截图或 `attach` 持续观察一个窗口。

[Pie Dive](docs/dive.md) 在终端中自动观察和操作一个窗口。在同一 Python 环境安装 IPython 和本仓库的 Python 绑定后运行 `pie dive "任务"`。默认发送最新截图和控件树，纯文本模型可加 `--tree-only`。Dive 会在本机执行模型生成的多行 Python 代码，没有沙箱。无法确定目标时请用 `--window` 指定窗口。

## 文档

- [桌面与浏览器](docs/gui.md) · [JSON-RPC](docs/rpc.md) · [事件与 Hook](docs/events.md)
- [Rust SDK](docs/sdk.md) · [Python 绑定](docs/python-bindings.md) · [示例](examples/)
- [工具契约](docs/tool-contract.md) · [WASM 扩展](docs/wasm-extension.md) · [子任务](docs/task.md)
- [构建](docs/build.md) · [内部结构](docs/internals.md) · [更新记录](docs/CHANGELOG.md)
