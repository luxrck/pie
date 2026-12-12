//! `board`：共享黑板 —— 跨 agent 共享的**事实**（约定 / 已知坑 / 结论）。
//!
//! pull 式：谁需要谁读，不往任何人的上下文里推。`put` 是 upsert（同 key 覆盖），
//! 所以多写者并发也不会“丢一条”（redb 的写事务串行化 + 一次事务内完成读改写）。
//!
//! 每条写入带一个单调 `seq`：`list since=<上次的号>` 就是“**变了什么**”——
//! 这就是当初 `announce` 想干的事，只是不需要第二张表（也没有它的历史包袱）。

use std::path::{Path, PathBuf};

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

/// 跨会话 / 跨进程的**共享事实板**：`put` 一条带 `seq` 的事实，别人用 `list since=<seq>` 问“变了什么”。
///
/// 何时用：几个 agent（或父会话与子会话）要**对事实** —— 约定好的接口、已查清的结论、
/// 不能碰的红线。键建议 `<命名空间>.<名字>`（`fixtures.no-network`、`status.a1`），
/// 分区靠 `prefix`。它是**事实账，不是仓库**：单条上限 4 KB，别往里塞日志或全文。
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
    /// `list` 只要**比这个序号更新**的条目（返回里带新的 max seq，下次用它当 `since`）
    #[serde(default)]
    pub since: Option<u64>,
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
            since,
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
                // 序号在同一写事务里取：并发下不会重号（与 redb 的写串行化同一个前提）
                let seq = db::next_board_seq(&txn).map_err(ToolError)?;
                let mut entry = entry;
                entry["seq"] = json!(seq);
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
                // 回 `#seq`：调用方可以把它当 `since` 的起点
                Ok(ToolOutput::text(format!("ok: {key} (#{seq})")))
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
                // 返回给调用方的水位：这库里最大的 seq（不管过没过滤），下次当 `since` 用。
                // 没传 `since` 时它只是“现在到几号了”，不往正文里写。
                let mut max_seq = 0u64;
                for item in table
                    .iter()
                    .map_err(|e| ToolError(format!("board 遍历失败: {e}")))?
                {
                    let (k, v) = item.map_err(|e| ToolError(format!("board 遍历失败: {e}")))?;
                    let (key, raw) = (k.value().to_string(), v.value().to_string());
                    let seq = seq_of(&raw);
                    max_seq = max_seq.max(seq);
                    if let Some(since) = since
                        && seq <= since
                    {
                        continue; // 没变过
                    }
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
                    return Ok(ToolOutput::text(match since {
                        Some(since) => format!("（没有比 #{since} 更新的条目；现在到 #{max_seq}）"),
                        None => "（黑板是空的）".to_string(),
                    }));
                }
                if total > lines.len() {
                    lines.push(format!(
                        "…还有 {} 条（用 get 取具体键）",
                        total - lines.len()
                    ));
                }
                // 带了 `since` 就把新水位写进正文：调用方不存的话也能从这一行拿到
                if since.is_some() {
                    lines.insert(0, format!("[{total} 条新条目 · 现在到 #{max_seq}]"));
                }
                Ok(ToolOutput::text(lines.join("\n")))
            }
            other => Ok(ToolOutput::failure(format!(
                "未知 action {other:?}（list / get / put）"
            ))),
        }
    }
}

/// 读出 `prefix` 开头的所有条目，解析成 `{<去掉前缀的键> → 值}`（`/task` 的 `status` 列用）。
///
/// 库文件不在 → 空表，**不建库**（只是读一下，不该有副作用）。
/// 值是 JSON 就解析成对象（约定：`status.<id>` 里放 `{"stage":…}`），否则原样给字符串。
pub(crate) fn statuses(db: &Path, prefix: &str) -> serde_json::Map<String, Value> {
    let mut out = serde_json::Map::new();
    if !db.is_file() {
        return out;
    }
    let Ok(db) = db::open(db) else {
        return out;
    };
    let Ok(txn) = db.begin_read() else {
        return out;
    };
    let Ok(table) = txn.open_table(db::BOARD) else {
        return out;
    };
    for item in table.iter().into_iter().flatten() {
        let Ok((k, v)) = item else { continue };
        let key = k.value().to_string();
        let Some(rest) = key.strip_prefix(prefix) else {
            continue;
        };
        let raw: Value = serde_json::from_str(v.value()).unwrap_or(Value::Null);
        let body = raw.get("v").cloned().unwrap_or(Value::Null);
        let value = match &body {
            Value::String(t) => serde_json::from_str::<Value>(t).unwrap_or(body.clone()),
            other => other.clone(),
        };
        out.insert(rest.to_string(), value);
    }
    out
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

/// 条目的写入序号（老条目没有这个键 → `0`，所以 `list since=<正数>` 不会回它们）。
fn seq_of(raw: &str) -> u64 {
    serde_json::from_str::<Value>(raw)
        .ok()
        .and_then(|v| v.get("seq").and_then(Value::as_u64))
        .unwrap_or(0)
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
