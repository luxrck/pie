# Pie Dive Windows 交接记录

本轮起点是 `c441e25`。工作区里还有之前几轮的 CU、Dive、安装脚本和绑定改动。接手先看 `git status --short`，包括未跟踪的 `cursor_windows.py`、`pointer.md`、`output.rs`。它们是构建输入。当前运行说明见 [dive.md](dive.md) 开头，文档后半段的早期设计不代表已经实现的 API。

## 先查看上次运行

从终端打印的会话路径打开 `session.jsonl` 和 `dive/trace.jsonl`。用第 N−1 步的截图定位第 N 步的操作坐标，再查看第 N 步的动作耗时和新观察。指针操作已取消像素校验，不再生成差异图。对照 [trace.rs](../crates/dive/src/trace.rs) 和 [使用说明](dive.md#查看运行记录)。默认持久化只影响本地留档，模型仍收到最新一份观察。真实会话可能含有私人内容，优先用假模型和临时目录回归。

## 先定位等待发生在哪一段

```powershell
pie dive --print-python
pie dive --list-windows
pie dive --timings -t none --app Notepad "在空白测试文档中输入 hello，不要保存"
```

只在准备好的测试窗口执行输入。默认范围会把主显示器发给配置的模型。做本地回归优先用下文的假模型测试。不要用真实邮件验证输入或发送。

| stderr 字段 | 含义 | 接下来查哪里 |
|---|---|---|
| `startup` | 初始化 Python 运行环境至首帧返回 | 启动、选窗、第一次 UIA 和截图 |
| `model` | step 准备好消息至助手回复完成 | 含上传、服务端和生成时间。没有单测首 token 或建连时间 |
| `cell` | 整个 IPython 单元格 | 包含动作、显式 wait、Python 和进程通信 |
| `move`、`click`、`type` 等 | 单个动作从 Python 调用到本地返回 | 已计入 cell，不要重复相加 |
| `observe` | 单元格返回后取新观察和等待稳定 | 计入新采样、遮挡处理、编码和返回。观察失败时可能拿不到动作明细 |

计时由 [main.rs](../crates/dive/src/main.rs) 输出，默认关闭，不随截图发给模型。Dive 每次启动只创建一个 [LlmClient](../crates/core/src/llm.rs)，整个 Session 共享 reqwest 连接池。尚未测量真实模型的网络延迟或连接复用率。

## 这次解决了什么

旧路径的 sampler 和 act 在相同事件循环内持同一把锁。每次指针动作又从共享的 `_dispatch` 进入完整桌面采集。遇到 `frame_window_mismatch` 最多重复三次。即使完全断开模型，一次点击也能耗时近 10 秒。

- [dive.py](../crates/dive/src/dive.py) 的 `_Dive.sample` 在所有模式通过 `asyncio.to_thread` 采样。动作串行，成功后更新 generation，丢掉执行前已开始的旧样本。单元格结束后 `present` 唤醒采样器，只接受此后开始的帧。固定 `--window` 的 Windows 控件树查询也在采样线程中完成，避免与后台输入共用截图流的任务队列。重连和投递互斥。
- 参考 Freefall 的 `clients/core/src/session.rs` 和 `clients/windows/src/win/input.rs`。前后台的 move、click、drag、wheel 都复用已展示的坐标映射，核对窗口身份和几何信息。桌面及应用模式还检查实时布局与命中。指针投递不再主动抓图、比较像素或重扫控件树。窗口内的控件重排可能不会被发现。观察器仍用图像指纹判断画面稳定性。
- [desktop.rs](../crates/cu/src/desktop.rs) 在派发前重新检查窗口和命中区域。即使是后台消息，默认桌面模式也按可见画面选目标。`--app` 仅在目标进程内合成，`--window` 固定 HWND。应用内模态父窗口须留在合成图层中，但不能接收动作。
- [windows.rs](../crates/cu/src/windows.rs) 新增 `privacy_masks`，通过 [Python 绑定](../bindings/python/src/cu.rs) 暴露。目标进程仍读完整树。其他应用的可见窗口只取 UIA Control View 的密码标记和边界，最多两个工作线程，额外等待 180 ms。失败或超时就遮挡并禁止命中。超时不会杀死已经进入 COM 的查询，同 HWND 未完成时不再排队。旧绑定会退回完整树扫描。
- [Freefall e264420](https://github.com/walidboulanouar/freefall/tree/e264420) 本地在 `D:\freefall`。可读 `clients/windows/src/win/ax.rs` 的绑定目标和缓存查询、`src/freefall/capture/ring.py` 的帧时间戳、`src/freefall/brain/settle.py` 的本地等待判断。Pie 仍有整屏模式，需要单独处理非目标窗口隐私。

## 实测和踩坑

本机 Windows，独立 WinForms 测试窗，真实 UIA、截图和后台消息，无网络。下面是少量单次样本，桌面内容和窗口数量在变化，不能作为 Outlook 延迟承诺。

| 阶段 | 原实现 | 调整后一次连续测试 |
|---|---:|---:|
| move | 4217 ms | 14、9 ms |
| click | 9957 ms，其中树查询累计 9624 ms | 167、160 ms |
| type | 未记录同条件样本 | 114 ms |
| 单元格后观察 | 未记录同条件样本 | 654、2748 ms，均为 settled=false |

1. 并发遍历所有应用的完整树曾触发 UIA `0x80004005`，还会让扫描超时。先初始化目标树，再提交其他应用的轻量查询。对目标首次附加的这个错误重新观察，不重放输入。真实 WinForms 密码框的遮挡边界已和完整树比对。
2. Enter 等动作只投递一次。旧版在还没收到任何采样结果时只等 5 秒，甚至比明确报不一致时更短。现在从单元格结束起，慢采样和不一致重试共用 15 秒上限（固定窗口 7.5 秒），已有有效帧时仍可提前结束。超时会报告等待时长和在途采样耗时。画面变化时仍可能出现 `frame_window_mismatch`。采样时仍核对目标窗口标题，动作投递只核对身份与几何信息，位置、层叠关系、目标身份和隐私遮罩仍须一致。后续优先按原因统计布局不一致次数和采样耗时，避免记录窗口标题、正文或原图。不要直接删除一致性校验。
3. 后台 `PostMessage` 成功只代表消息已投递。Outlook 撰写窗和收件箱可能属于同进程的不同 HWND。检查 `_keyboard`、`_check_input` 和 [windows_background.rs](../crates/cu/src/windows_background.rs) 的实际焦点。保留密码框、终端、模态窗口和错误焦点保护。后台组合键仍不支持，真实 Outlook 完整起草流程尚未验收。
4. 曾出现点击正文后跨单元格把文字写进主题的情况。`present()` 会重置上次动作，须另保留 `pending_click` 供下次键盘操作核对原点击位置。回归用例为 `test_desktop_body_click_cannot_redirect_text_to_subject_next_cell`。长循环按退格导致的 30 秒单元格超时曾被误报成观察失败。只有调用 `_dive.present()` 失败才应标记观察失败。用四次 `await cu.wait(10000)` 测试执行超时，无需改动真实窗口。
5. Dive 只允许先 `await cu.move(x, y)` 再 `await cu.click()`，每次点击或拖动都要重新移动。滚动用 `wheel`，拖动用 `drag(x, y)`。不提供 `cu.observe()` 或按控件编号点击。界面切换后结束单元格，下一次调用再输入。通用 CU 工具的接口与 Dive 不完全相同。

## Outlook 实机焦点复现

在经典 Outlook 的收件箱用 Pie Dive 点击“新建电子邮件”，对新窗口使用 `--window`。本机空白邮件的主题是 `RichEdit20WPT`，正文是 `_WwG`。先按最新控件矩形移动并单击主题，再移动并单击正文。不要硬编码 HWND、坐标或编号。

修复前，第二次点击命中正文，`GetGUIThreadInfo` 的 `hwndCaret` 已指向正文，`hwndFocus` 仍是主题，等待 900 ms 后也未改变。画面中的插入光标不能证明键盘输入目标。单纯延长等待、把光标窗口当焦点或删除输入校验都会漏掉这个问题。

[windows_background.rs](../crates/cu/src/windows_background.rs) 的 `finish_editor_click` 按窗口行为判断。普通左键单击前记录线程状态，点击后若原焦点没变、光标在目标 HWND 上，且没有菜单或鼠标捕获，再用 UIA 确认是同进程、独立 HWND、可聚焦、已启用且非密码的 Edit 或 Document。重新检查命中和焦点后，向同线程的最近一个 `#32770` 父对话框投递一次 `WM_NEXTDLGCTL`。弹窗关闭后线程可能没有焦点和光标。对原生 Edit 和 Word 编辑窗口，允许在无光标或旧光标未移动时请求修复。普通容器或多个虚拟输入框共用一个宿主 HWND 时不推测具体字段。后续输入仍须通过真实焦点校验。

实测 Outlook 撰写窗不在前台时，主题和正文先后成为键盘焦点，UIA 表、`editor_focus_at` 和下一单元格的 `_check_input` 校验一致。使用本地测试端点，未输入内容、未发送邮件。未确认窗口完全被遮挡时的行为。另用独立 Win32 测试对话框拦截鼠标消息，只给被点击控件创建光标，不主动设置焦点。依次点击按钮、密码框和普通 Edit，只有普通 Edit 触发了焦点修复。

## Windows 前台输入

用 `--foreground --app Outlook` 做前台测试。前台与后台共享观察和坐标换算，前台在激活目标后使用 `SendInput`。不要在回归中朝用户正在编辑的文档发送测试文本。实测独立 WinForms 文本框，移动、点击、Ctrl+A 和输入后回读成功。旧版逐像素校验曾因插入光标闪烁误拦截，移除后实测 move 3 ms、click 17 ms，单元格后的观察另用 599 ms。这是独立测试窗的单次结果。

`_Drive` 在前台动作之间比较最近输入时间和系统指针位置。原生层在输入各 Unicode 字符之间检查接管、前台窗口和焦点，点击、拖动和组合键整批投递。检测到接管后锁定本次运行，即使 Python 捕获异常也无法继续投递。输入时间戳不能识别事件来源，投递期间可能漏检或误报。后台模式不使用接管检测。

## 同一段代码内的动作

- Observer 持续采样，动作使用本轮已经展示的坐标映射。临时 UIA 超时或采样不一致不会打断动作。每个单元格结束后，仍要求新观察成功才能继续。停止共享、窗口失效、遮挡、越界和前台接管等检查保留。
- 标题和控件内容不参与动作目标身份比较。Windows 采样记录焦点节点的 UIA Runtime ID。投递前 `input_focus` 只查当前焦点和密码保护，不读取文本。标准 Edit、RichEdit 和 Word 编辑器还核对实际焦点 HWND。虚拟控件点击、未提供 Runtime ID、后台共享宿主或旧绑定可能回查目标窗口树。不要用模型看到的控件编号作为焦点身份。
- 对照 Freefall `brain/loop.py` 的 `_replan_watch` 和 `server/dispatch.py` 的 `stale`。Pie 在单元格边界判断新画面，没有增加单元格内的模型复判或局部像素比较。标题或内容变化可能伴随同一窗口内部重排，遇到需要依据画面选择下一步的操作应结束单元格。

## Blender 5.3 前台输入

Windows 的 Blender 控制台能响应回车，仍可能丢弃 `KEYEVENTF_UNICODE`。在独立进程的 Python Console 中用定时器读 `space.history[-1].body`，无需执行输入的内容。旧版回读为空，修复后完整回读 `print('ICE_READY') 0.18`，中文布局也恢复为 `0x8040804`。测试时用 `--factory-startup --gpu-backend opengl`，避免 Vulkan 错误弹窗吞键。不要在用户工程里运行测试脚本。

`window_class` 返回小写类名。仅前台 `ghost_windowclass` 走按键加扫描码，整段预检，禁止生成 Ctrl/Alt 快捷键。中日韩布局临时请求已安装的美式英语布局，退出时尝试恢复。没有对应布局时会报告 `blender_requires_english_layout`。不支持的字符返回 `text_not_mappable`。中文正文、后台消息、建模工具模态输入尚未验收。另有一条 7456 字节的脚本触发单次 4096 字节上限，现由 Python 提前报告实际字节数。

## Windows 资源管理器侧边栏

`--app explorer` 的后台左键可能只选中导航树的一行，标题和文件列表仍停在旧目录。回归时同时检查选中状态和窗口标题。仅对资源管理器 `CabinetWClass` 内 `NamespaceTreeControl` 下的 `SysTreeView32`，无修饰左键单击或双击后等待 100 ms，再核对唯一选中行、点击位置和树的当前选中项。若窗口未导航、未进入编辑、没有按住修饰键且命中仍有效，向该树定向投递一次 Enter，回执为 `post_message_navigation`。这是控件内的补充动作，不能据此认定目录已切换。不要把这条路径扩大到文件列表、其他应用或树的展开箭头。

## 构建与回归

本轮 Windows 验证通过 67 个 Dive 集成测试、44 个 Rust 测试和 11 个 Python 绑定测试。另有 2 个 Rust 测试忽略、1 个 Python 测试跳过。release 版 `pie-dive` 和 `pie-cu` 已复制到当前用户的 Cargo bin 目录并核对哈希，Python 3.14 绑定已重装。未在 macOS 上复测。

```powershell
.\install.ps1
python -c "from pie import cu; print(cu.__file__, callable(cu.privacy_masks))"
cargo test -p pie-cu -p pie-dive --all-features
python -m pytest bindings/python/tests/test_cu.py -q
$env:PYTHONUTF8 = '1'
$env:PIE_BIN = (Resolve-Path target/release/pie.exe).Path
python crates/dive/tests/test_dive.py
```

改动内嵌的 Python 或提示词后要重新构建 `pie-dive`，改原生 CU 或 PyO3 后还要重装本地绑定。确认 `pie dive --print-python` 指向的解释器和安装解释器一致。PowerShell 安装脚本的单个 `--user` 要保持数组类型，字符串 splatting 曾导致 pip 收到单独的 `-`。

重点回归用例在 [test_dive.py](../crates/dive/tests/test_dive.py)。`test_pointer_does_not_wait_for_desktop_tree_scan` 故意卡住后台树读取，验证 move 和 click 均不触发控件树查询。`test_unreadable_window_is_masked_and_cannot_be_clicked` 和 `test_modal_is_selected_only_within_app_scope` 分别覆盖遮挡与弹窗。另用 `test_enter_waits_for_slow_observer_without_replaying_input` 在投递 Enter 后阻塞采样 6 秒，验证收到新观察且按键只投递一次。真实应用有额外的 COM、捕获和焦点行为，假模型通过不能代替实机验收。
