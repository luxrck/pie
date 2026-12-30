# Pie 仓库协作约定

## 工作方式

- 默认用中文沟通。用户只要求分析或审阅时，先给结论和依据。已明确要求实现时，直接完成修改和验证，常规步骤无需反复确认。
- 开始前看 `git status` 和相关差异，读 [内部结构与约定](docs/internals.md) 的对应章节。用 `rg` 搜源码，避免遍历 `target/`。
- 只改本次任务涉及的内容，保留用户已有改动。涉及额外的大范围格式化、目录迁移或无关重写时，先确认范围。
- **每轮大改验证通过后，主动在本地提交本轮改动，再开始下一轮。** 提交前检查暂存差异，排除无关文件。沿用仓库的提交格式，如 `refactor(core): 精简上下文管理`。
- **只有用户当次明确要求 push 时才推送**，只推送指定的引用。完成后说明验证结果、未验证项和提交号。

## 设计与实现

- 保持实现精简。先看仓库已有代码和成熟库，权衡依赖成本。单处使用的逻辑优先就地写，避免纯转发、仅为测试拆函数或提前抽象。
- 用短而准确的名字。`Config` 变量叫 `config`，Python 绑定中的核心配置叫 `core_config`。工具名是 `writ` 和 `bash`。事件和 RPC 方法沿用 `域/名称`，如 `session/history`、`message/delta`。
- `Pie` 的方法名优先用一个单词。确实需要表达固定概念（如 `reasoning_effort`）时用两个，最多两个。新增方法前先检查已有入口和职责归属，避免给客户端、会话和界面操作加转发方法。
- 允许破坏性更新。变更接口、配置、协议或日志格式时，同步更新调用方、绑定、测试、示例和文档。不要自行保留旧名、兼容分支或弃用转发。
- 根包 `pie` 提供 CLI 和 SDK。共享逻辑放在 `crates/core`，TUI 直接调用核心，桌面端经 `pie server` 使用 JSON-RPC，界面在 `web/`。平台实现放在对应平台模块。
- 会话私有状态放在 `State`，通过 `Ctx.state` 访问，避免写进可跨会话复用的 `Registry`。`Context` 保存当前消息，`Session` 管理日志和恢复。变更持久化时验证保存、恢复、派生和压缩。
- 系统提示词在 `crates/core/src/prompt.rs` 组装。内置文件用 `prompts/system.md`，项目覆盖用 `SYSTEM.md`。模型消息通过 `Message::to_api()` 转换，日志 ID 等本地字段不进入请求体。
- TUI 运行时避免直接写 stderr。日志和诊断走 `notice`，实时进度走 `ui`。按字节截断文本时保证 UTF-8 字符边界。

## 验证

- 测试离线运行，使用临时目录和模拟服务。**不运行真实上传或产生费用的测试**，包括 Files API 实传。`cargo --offline` 只限制依赖获取，仍需检查测试行为。
- 核心测试优先用 `Storage::at` 隔离数据。必须修改进程环境或工作目录时，共用 `config::ENV_LOCK`，同一用例只取一次。环境变量通过 `config::set_env` 和 `config::unset_env` 修改。
- Rust 使用 edition 2024。先用 `cargo fmt --all -- --check` 检查格式，只格式化相关文件。提交前运行 `git diff --cached --check`。
- 按改动范围选择验证。核心用 `cargo test --offline -p pie-core --lib`，跨包改动用 `cargo test --offline --workspace --all-features`。涉及纯 SDK 时补跑 `cargo check --offline -p pie --no-default-features`。
- 改 Python 绑定后，在 `bindings/python` 的虚拟环境中先运行 `maturin develop --offline`，再运行 `python -m pytest tests -q`。验证本地 Rust 改动时使用本次构建产物，PATH 里的 `pie` 可能是旧版。

构建环境见 [docs/build.md](docs/build.md)，会话与工具契约见 [docs/session-state.md](docs/session-state.md) 和 [docs/tool-contract.md](docs/tool-contract.md)。长期协作规则维护在本文件，项目进度、历史决策和待办留在 [MEMORY.md](MEMORY.md)。
