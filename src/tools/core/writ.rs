//! `writ`：整份覆盖写。
//!
//! 原在 `src/tools/core.rs`（单文件）里，拆出来时**逻辑一行没改**，只搬位置 + 补 `use`。

use std::path::Path;

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;

use super::text::file_lock;
use crate::tools::core::*;
/// 把 content 写入 path，覆盖已有内容并自动创建父目录。
#[derive(Deserialize, JsonSchema)]
pub struct Writ {
    /// Path to the file to write (relative or absolute)
    pub path: String,
    /// Content to write to the file
    pub content: String,
}

impl Tool for Writ {
    async fn call(self, ctx: Ctx) -> ToolResult {
        let Self { path, content } = self;
        let p = super::resolve_path(&ctx, &path);
        // 与 `edit` 共用同一把按路径的锁：一批工具并发时，「写完再改」不能交错。
        let _lock = file_lock(&p).lock_owned().await;
        if let Some(parent) = p.parent()
            && !parent.as_os_str().is_empty()
            && let Err(e) = std::fs::create_dir_all(parent)
        {
            return err(format!("创建目录失败 {}: {e}", parent.display()));
        }
        match std::fs::write(p, &content) {
            Ok(()) => Ok(ToolOutput {
                headers: vec![
                    ("wrote".into(), json!(content.chars().count())),
                    ("lines".into(), json!(content.matches('\n').count() + 1)),
                ],
                ..ToolOutput::text("")
            }),
            Err(e) => err(format!("写入失败 {path}: {e}")),
        }
    }
}
