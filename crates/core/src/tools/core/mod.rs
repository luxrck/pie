//! 工具层：核心工具（read / edit / writ / bash）+ 统一的「Headers\n\nBody」输出格式、
//! 执行上下文（[`Ctx`]）与注册表（[`Registry`]）。
//!
//! 四个工具各自住在子模块里（[`read`] / [`edit`] / [`writ`] / [`bash`]），跨工具共用的
//! 文本处理与 read 快照在 [`text`]。本模块只留**门面**：
//!
//! | 文件 | 是什么 |
//! | --- | --- |
//! | [`contract`] | 一次调用的契约：`Ctx` / `ToolBody` / `ToolOutput` / `Tool` / `ToolDef` … |
//! | [`registry`] | [`Registry`]：名字 → 工具表、私有参数注入、分发 |
//! | [`crate::tools::spec`] | `--tools` 的 spec 字符串解析（`tools_from_spec`） |
//!
//! 这里只做 `pub use`，让 `crate::tools::core::Ctx` / `::Registry` / `::tools_from_spec`
//! 这些老路径**照旧可用**（公开 API 一行没变，只是文件搬了）。
//!
//! 行为契约：
//!   - 返回文本统一为 `Headers\n\nBody`（headers 一行一个 `[...]`；body 为空则省略空行）；
//!   - 私有参数（下划线开头）不进 schema，由配置按工具名注入；
//!   - read 截断**不落盘**（内容可再生，按 offset 续读）；bash 截断**落盘**（stdout 不可再生）；
//!   - bash 必须独立进程组 + killpg（否则取消/超时会被孙进程持有的管道卡住）。

pub mod bash;
pub mod contract;
pub mod edit;
mod notes;
pub mod read;
pub use notes::{SystemNote, SystemNoteContext};
pub mod registry;
pub mod text;
pub mod writ;

pub use self::contract::*;
pub use self::registry::*;
// `tools_from_spec` 住 `crate::tools::spec`，但 `crate::tools::core::tools_from_spec` 是既有
// 路径（外部调用方这么用），所以这里单独重新导出这一个名字。
pub use crate::tools::spec::tools_from_spec;
