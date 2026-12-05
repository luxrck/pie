//! `board`：共享黑板 —— 跨 agent 共享的**事实**（约定 / 已知坑 / 结论）。
//!
//! pull 式：谁需要谁读，不往任何人的上下文里推。`put` 是 upsert（同 key 覆盖），
//! 所以多写者并发也不会“丢一条”（redb 的写事务串行化 + 一次事务内完成读改写）。

use std::path::PathBuf;

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use redb::{ReadableDatabase, ReadableTable};

use super::db;
use crate::tools::core::{Ctx, Tool, ToolError, ToolOutput, ToolResult};

/// 单条 value 的上限：黑板是“事实”，不是仓库。
const MAX_VALUE_BYTES: usize = 4 * 1024;
/// `list` 一次最多给多少条（再多就只报总数）。
const MAX_LIST: usize = 50;

#[derive(Deserialize, JsonSchema)]
pub struct Board {
    /// `list` / `get` / `put`
    pub action: String,
    /// `get` / `put` 的键（建议 `<命名空间>.<名字>`，如 `fixtures.no-network`）
    #[serde(default)]
    pub key: Option<String>,
    /// `put` 的值（纯文本）
    #[serde(default)]
    pub value: Option<String>,
    /// `put` 的标签 / `list` 的过滤条件
    #[serde(default)]
    pub tags: Option<Vec<String>>,
    /// `list` 只取这个前缀的键（如 `status.` / `env.`）—— 白板就是靠它分区的
    #[serde(default)]
    pub prefix: Option<String>,
    /// 私有参数：hub 库路径（默认 `<cwd>/.pie/hub.db`）
    #[schemars(skip)]
    #[serde(default)]
    pub _db: Option<PathBuf>,
}

impl Tool for Board {
    async fn call(self, ctx: Ctx) -> ToolResult {
        let Self {
            action,
            key,
            value,
            tags,
            prefix,
            _db,
        } = self;
        let who = author(&ctx);
        let db = db::open(&db::path_of(&ctx, _db.as_deref())).map_err(ToolError)?;
        match action.as_str() {
            "put" => {
                let Some(key) = key else {
                    return Ok(ToolOutput::failure("put 需要 key"));
                };
                let Some(value) = value else {
                    return Ok(ToolOutput::failure("put 需要 value"));
                };
                if value.len() > MAX_VALUE_BYTES {
                    return Ok(ToolOutput::failure(format!(
                        "value 太长（{} 字节 > {MAX_VALUE_BYTES}）：黑板是事实不是仓库，长内容请写到文件再在板上放路径",
                        value.len()
                    )));
                }
                let entry = json!({
                    "v": value,
                    "by": who,
                    "ts": db::now_ms(),
                    "tags": tags.clone().unwrap_or_default(),
                });
                let txn = db
                    .begin_write()
                    .map_err(|e| ToolError(format!("hub 写事务失败: {e}")))?;
                {
                    let mut table = txn
                        .open_table(db::BOARD)
                        .map_err(|e| ToolError(format!("board 表打不开: {e}")))?;
                    table
                        .insert(key.as_str(), entry.to_string().as_str())
                        .map_err(|e| ToolError(format!("board 写入失败: {e}")))?;
                }
                txn.commit()
                    .map_err(|e| ToolError(format!("board 提交失败: {e}")))?;
                Ok(ToolOutput::text(format!("ok: {key}")))
            }
            "get" => {
                let Some(key) = key else {
                    return Ok(ToolOutput::failure("get 需要 key"));
                };
                let txn = db
                    .begin_read()
                    .map_err(|e| ToolError(format!("hub 读事务失败: {e}")))?;
                let table = txn
                    .open_table(db::BOARD)
                    .map_err(|e| ToolError(format!("board 表打不开: {e}")))?;
                let raw = table
                    .get(key.as_str())
                    .map_err(|e| ToolError(format!("board 读取失败: {e}")))?;
                match raw {
                    Some(v) => Ok(ToolOutput::text(entry_line(&key, v.value()))),
                    None => Ok(ToolOutput::failure(format!("没有这个键: {key}"))),
                }
            }
            "list" => {
                let txn = db
                    .begin_read()
                    .map_err(|e| ToolError(format!("hub 读事务失败: {e}")))?;
                let table = txn
                    .open_table(db::BOARD)
                    .map_err(|e| ToolError(format!("board 表打不开: {e}")))?;
                let want = tags.unwrap_or_default();
                let want_prefix = prefix.unwrap_or_default();
                let mut lines = Vec::new();
                let mut total = 0usize;
                for item in table
                    .iter()
                    .map_err(|e| ToolError(format!("board 遍历失败: {e}")))?
                {
                    let (k, v) = item.map_err(|e| ToolError(format!("board 遍历失败: {e}")))?;
                    let (key, raw) = (k.value().to_string(), v.value().to_string());
                    if !want_prefix.is_empty() && !key.starts_with(&want_prefix) {
                        continue;
                    }
                    if !want.is_empty() && !has_tags(&raw, &want) {
                        continue;
                    }
                    total += 1;
                    if lines.len() < MAX_LIST {
                        lines.push(entry_line(&key, &raw));
                    }
                }
                if total == 0 {
                    return Ok(ToolOutput::text("（黑板是空的）"));
                }
                if total > lines.len() {
                    lines.push(format!(
                        "…还有 {} 条（用 get 取具体键）",
                        total - lines.len()
                    ));
                }
                Ok(ToolOutput::text(lines.join("\n")))
            }
            other => Ok(ToolOutput::failure(format!(
                "未知 action {other:?}（list / get / put）"
            ))),
        }
    }
}

/// 这条消息的署名：会话 id（临时会话可能没有，兜个底）。
pub(super) fn author(ctx: &Ctx) -> String {
    if ctx.session.id.is_empty() {
        "agent".to_string()
    } else {
        ctx.session.id.clone()
    }
}

/// `{key} — {value}`（值过长的截断，黑板列表只要一眼能认出来）。
fn entry_line(key: &str, raw: &str) -> String {
    let v: Value = serde_json::from_str(raw).unwrap_or(Value::Null);
    let body = v.get("v").and_then(Value::as_str).unwrap_or("");
    let by = v.get("by").and_then(Value::as_str).unwrap_or("?");
    let text = if body.chars().count() > 120 {
        format!("{}…", body.chars().take(120).collect::<String>())
    } else {
        body.to_string()
    };
    format!("{key} — {text}  (by {by})")
}

fn has_tags(raw: &str, want: &[String]) -> bool {
    let Ok(v) = serde_json::from_str::<Value>(raw) else {
        return false;
    };
    let tags = v.get("tags").and_then(Value::as_array);
    let Some(tags) = tags else { return false };
    want.iter()
        .any(|w| tags.iter().any(|t| t.as_str() == Some(w.as_str())))
}
