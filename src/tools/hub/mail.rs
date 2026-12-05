//! `mail`：点对点 —— 「这句话只给你」（上下级指令也是这个，只是 `to` 指向自己知道的那个会话）。
//!
//! 投递方式是**往目标会话目录的 `inbox.jsonl` 追加一行**（`O_APPEND`，单条 ≤ 2 KiB ⇒ POSIX
//! 原子）。读端是 pie 的 `drain_inbox`：它在**回合边界**（apply point）把消息变成一条 user
//! 消息 —— 所以指令不会插在 `tool_calls` 与 tool 结果之间。
//!
//! ⚠ 这个工具只管**投递**。消息什么时候被消费由读端的 drain 决定（不是即时的）。

use std::io::Write as _;
use std::path::{Path, PathBuf};

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;

use super::board::author;
use super::db;
use crate::tools::core::{Ctx, Tool, ToolError, ToolOutput, ToolResult};

/// 单条消息正文的上限：留足 JSON 转义余量后仍 < 4 KiB（`O_APPEND` 原子的前提）。
const MAX_TEXT_BYTES: usize = 2 * 1024;

#[derive(Deserialize, JsonSchema)]
pub struct Mail {
    /// `send`（目前只有这一个）
    pub action: String,
    /// 收件人：会话 id（`chat-…` / `children/<name>`）、绝对路径、或含 `/` 的相对路径
    #[serde(default)]
    pub to: Option<String>,
    /// 正文（会变成对方历史里的一条 user 消息）
    #[serde(default)]
    pub text: Option<String>,
}

impl Tool for Mail {
    async fn call(self, ctx: Ctx) -> ToolResult {
        let Self { action, to, text } = self;
        match action.as_str() {
            "send" => {
                let (Some(to), Some(text)) = (to, text) else {
                    return Ok(ToolOutput::failure("send 需要 to + text"));
                };
                if text.len() > MAX_TEXT_BYTES {
                    return Ok(ToolOutput::failure(format!(
                        "正文太长（{} 字节 > {MAX_TEXT_BYTES}）：指令要短，长材料写到文件再在消息里给路径",
                        text.len()
                    )));
                }
                let dir = resolve(&to, &ctx);
                if !dir.is_dir() {
                    return Ok(ToolOutput::failure(format!(
                        "找不到收件人的会话目录: {}（`to` 可以是会话 id / 绝对路径 / 含 `/` 的相对路径）",
                        dir.display()
                    )));
                }
                let ts = db::now_ms();
                // id 只需要“同一次投递能对上”：会话 id + 毫秒 + 纳秒尾数（跨进程也不会撞到同一条）。
                let nanos = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.subsec_nanos())
                    .unwrap_or(0);
                let line = json!({
                    "id": format!("{}-{ts}-{nanos}", author(&ctx)),
                    "from": author(&ctx),
                    "text": text,
                    "ts": ts,
                    "reply_to": null,
                    "hops": 0,
                })
                .to_string()
                    + "\n";
                let file = dir.join("inbox.jsonl");
                let mut f = std::fs::OpenOptions::new()
                    .append(true)
                    .create(true)
                    .open(&file)
                    .map_err(|e| ToolError(format!("打不开 {}: {e}", file.display())))?;
                // **一次 write**：两次 write 会让别的进程插进半条消息。
                f.write_all(line.as_bytes())
                    .map_err(|e| ToolError(format!("写 {} 失败: {e}", file.display())))?;
                Ok(ToolOutput::text(format!("queued → {}", dir.display())))
            }
            other => Ok(ToolOutput::failure(format!(
                "未知 action {other:?}（send）"
            ))),
        }
    }
}

/// `to` → 会话目录。
///
/// 三种写法：绝对路径 / 含 `/` 的相对路径（相对 `cwd`）/ 会话 id（走 `storage.session_dir`）。
fn resolve(to: &str, ctx: &Ctx) -> PathBuf {
    let p = Path::new(to);
    if p.is_absolute() {
        p.to_path_buf()
    } else if to.contains('/') || to.contains(std::path::MAIN_SEPARATOR) {
        ctx.session.cwd.join(p)
    } else {
        ctx.storage.session_dir(to)
    }
}
