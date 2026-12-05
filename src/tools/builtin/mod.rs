//! 内置工具：read / edit / writ / bash。
//!
//! 一个工具一个文件，**自包含**：只服务它自己的逻辑写在各自的 `impl Tool` 里，不往模块级抛小函数。
//! 跨工具共用的几件住在 [`text`]（文本处理 / read 快照 / 文件锁）与 [`super::core`]
//! （`head_prefix` / `Ctx` / `Registry` / `ToolBody`）。
//!
//! 这里只做**搬家和再导出**：`pub use` 把原本 `crate::tools::X` 能直接拿到的名字放回同一层，
//! 所以外部（`Session` / TUI / 绑定）一个字都不用改。

pub mod bash;
pub mod edit;
pub mod read;
pub mod text;
pub mod writ;

pub use bash::{
    Bash, Ended, ShellMode, collect, exit_code, foreground, grouped, spawn_shell, tail_lines,
};
pub use edit::{Edit, EditOp};
pub use read::Read;
pub use writ::Writ;
