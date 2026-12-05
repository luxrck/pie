//! 工具层：内置工具 + **bin 工具（L1）**，以及它们共用的类型。
//!
//! | 模块 | 是什么 |
//! | --- | --- |
//! | [`core`] | 原 `src/tools.rs`：内置 read / edit / writ / bash、统一的 `Headers\n\nBody` 输出格式、`Ctx`、`Registry` |
//! | [`bintool`] | 一个可执行文件就是一个工具：`--schema` 自报 manifest，入参走 stdin、出参走 stdout |
//!
//! 搬家（`src/tools.rs` + `src/bintool.rs` → 这里）**一行逻辑都没动**：下面的
//! `pub use self::core::*` 把 core 的公开符号提到本层，所以外部照旧写 `crate::tools::X`；
//! 唯一变的是 `crate::bintool::X` → `crate::tools::bintool::X`（3 处调用点）。
//!
//! ⚠ `pub use self::core::*` 里的 `self::` 不能省：`core` 也是 std 的 crate 名，
//! 裸写 `use core::*` 会解析到那个 crate。

pub mod bintool;
pub mod core;
pub mod hub;
pub mod task;

pub use self::core::bash::{
    Bash, Ended, ShellMode, collect, exit_code, foreground, grouped, spawn_shell, tail_lines,
};
pub use self::core::edit::{Edit, EditOp};
pub use self::core::read::Read;
pub use self::core::writ::Writ;
pub use self::core::*;
pub use self::task::Task;
