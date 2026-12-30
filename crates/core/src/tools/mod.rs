//! 工具层：内置工具 + **bin 工具（L1）**，以及它们共用的类型。
//!
//! | 模块 | 是什么 | `--tools` 组名 |
//! | --- | --- | --- |
//! | [`core`] | read / edit / writ / bash + 输出格式 / `Ctx` / `Registry` | `core` |
//! | [`task`] | 派生 subagent（独立 `pie` 子进程）并管它 | `task`（点名才装）|
//! | [`bintool`] | 一个可执行文件就是一个工具：`--schema` 自报 manifest | （自动加载）|
//!
//! “编译进去” ≠ “模型看得到”：`task` **默认不注册**，要 `--tools "core,task"` 点名。

pub mod bintool;
pub mod core;
pub mod exec;
/// 工具输出的头区协议，供工具、会话回放和前端共用。
pub(crate) mod header;
pub mod spec;
pub mod task;

pub use self::core::bash::{
    Bash, Ended, SHELL_NAMES, Shell, ShellChild, ShellMode, collect, exit_code, foreground,
    grouped, resolve_shells, spawn_shell, tail_lines,
};
pub use self::core::edit::{Edit, EditOp};
pub use self::core::read::Read;
pub use self::core::writ::Writ;
pub use self::task::Task;
// `spec` 的 `tools_from_spec` / `valid_tool_name` 从根上照旧可达：`core` 也重新导出了同一批
// 名字（`crate::tools::core::tools_from_spec` 是既有路径）。这里保持同一份导出。
pub use self::core::*;
pub use self::spec::*;
