//! 工具层：内置工具 + **bin 工具（L1）**，以及它们共用的类型。
//!
//! | 模块 | 是什么 | `--tools` 组名 |
//! | --- | --- | --- |
//! | [`core`] | read / edit / writ / bash + 输出格式 / `Ctx` / `Registry` | `core` |
//! | [`hub`] | 多 agent 协作：board / announce / mail / task | `hub` |
//! | [`bintool`] | 一个可执行文件就是一个工具：`--schema` 自报 manifest | （自动加载）|
//!
//! “编译进去” ≠ “模型看得到”：hub 那一组**默认不注册**，要 `--tools "hub"` 点名。

pub mod bintool;
pub mod core;
pub mod hub;

pub use self::core::bash::{
    Bash, Ended, ShellMode, collect, exit_code, foreground, grouped, spawn_shell, tail_lines,
};
pub use self::core::edit::{Edit, EditOp};
pub use self::core::read::Read;
pub use self::core::writ::Writ;
pub use self::core::*;
pub use self::hub::Task;
