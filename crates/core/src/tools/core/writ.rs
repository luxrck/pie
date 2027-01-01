use super::text::{file_lock, write_target};
use crate::tools::core::*;
use serde_json::json;

/// 把 content 写入 path，覆盖已有内容并自动创建父目录。
#[crate::op(tool)]
pub async fn writ(
    ctx: Ctx,
    /// Path to the file to write (relative or absolute)
    path: String,
    /// Content to write to the file
    content: String,
) -> OpResult {
    let p = match write_target(resolve_path(&ctx, &path)) {
        Ok(p) => p,
        Err(e) => return err(format!("写入失败 {path}: {e}")),
    };
    // 与 `edit` 共用同一把按路径的锁：一批工具并发时，「写完再改」不能交错。
    let _lock = file_lock(&p).lock_owned().await;
    if let Some(parent) = p.parent()
        && !parent.as_os_str().is_empty()
        && let Err(e) = std::fs::create_dir_all(parent)
    {
        return err(format!("创建目录失败 {}: {e}", parent.display()));
    }
    // 原子写：写到一半崩 / 盘满不能把旧内容也弄没了（`fs::write` 是就地截断）。
    match crate::storage::write_atomic(&p, content.as_bytes()) {
        Ok(()) => Ok(Output {
            headers: vec![
                ("wrote".into(), json!(content.chars().count())),
                ("lines".into(), json!(content.matches('\n').count() + 1)),
            ],
            ..Output::text("")
        }),
        Err(e) => err(format!("写入失败 {path}: {e}")),
    }
}
