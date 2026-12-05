//! `announce`：公告 —— 「有事发生，关心的人看」（一对多，带 topic 过滤）。
//!
//! 与 [`super::board`] 的分工：公告是**事件流**（append-only，按 cursor 推进），黑板是
//! **当前状态**（upsert，按 key 取）。公告因此只保证“新的能收到”，不保证“订阅前的历史还在”
//! —— 要完整历史用黑板。
//!
//! ⚠ 一次最多回 5 条 / 400 字（合并成一句话）：公告是推给人的，不是灌进上下文的。

use std::path::PathBuf;

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use redb::{ReadableDatabase, ReadableTable};

use super::board::author;
use super::db;
use crate::tools::core::{Ctx, Tool, ToolError, ToolOutput, ToolResult};

/// 单个 agent 一次能收到几条公告（其余折叠成“还有 N 条”）。
const MAX_SHOWN: usize = 5;
/// 合并后正文的上限（字符）。
const MAX_CHARS: usize = 400;

#[derive(Deserialize, JsonSchema)]
pub struct Announce {
    /// `post` / `read`
    pub action: String,
    /// `post` 的话题（如 `env` / `fixtures` / `spec`）
    #[serde(default)]
    pub topic: Option<String>,
    /// `post` 的正文
    #[serde(default)]
    pub text: Option<String>,
    /// `read` 只取这些话题（空 = 全部）
    #[serde(default)]
    pub topics: Option<Vec<String>>,
    /// 私有参数：hub 库路径（默认 `<cwd>/.pie/hub.db`）
    #[schemars(skip)]
    #[serde(default)]
    pub _db: Option<PathBuf>,
}

impl Tool for Announce {
    async fn call(self, ctx: Ctx) -> ToolResult {
        let Self {
            action,
            topic,
            text,
            topics,
            _db,
        } = self;
        let who = author(&ctx);
        let db = db::open(&db::path_of(&ctx, _db.as_deref())).map_err(ToolError)?;
        match action.as_str() {
            "post" => {
                let (Some(topic), Some(text)) = (topic, text) else {
                    return Ok(ToolOutput::failure("post 需要 topic + text"));
                };
                let entry = json!({
                    "topic": topic,
                    "text": text,
                    "from": who,
                    "ts": db::now_ms(),
                });
                let txn = db
                    .begin_write()
                    .map_err(|e| ToolError(format!("hub 写事务失败: {e}")))?;
                let seq = db::next_announce_seq(&txn).map_err(ToolError)?;
                {
                    let mut table = txn
                        .open_table(db::ANNOUNCE)
                        .map_err(|e| ToolError(format!("announce 表打不开: {e}")))?;
                    table
                        .insert(seq, entry.to_string().as_str())
                        .map_err(|e| ToolError(format!("announce 写入失败: {e}")))?;
                }
                txn.commit()
                    .map_err(|e| ToolError(format!("announce 提交失败: {e}")))?;
                Ok(ToolOutput::text(format!("ok: #{seq} [{topic}]")))
            }
            "read" => {
                let cursor = db::read_cursor(&db, &who, "announce").map_err(ToolError)?;
                let want = topics.unwrap_or_default();
                let txn = db
                    .begin_read()
                    .map_err(|e| ToolError(format!("hub 读事务失败: {e}")))?;
                let table = txn
                    .open_table(db::ANNOUNCE)
                    .map_err(|e| ToolError(format!("announce 表打不开: {e}")))?;
                let mut shown: Vec<String> = Vec::new();
                let mut matched = 0usize;
                let mut last = cursor;
                for item in table
                    .range(cursor.saturating_add(1)..)
                    .map_err(|e| ToolError(format!("announce 遍历失败: {e}")))?
                {
                    let (k, v) = item.map_err(|e| ToolError(format!("announce 遍历失败: {e}")))?;
                    last = last.max(k.value());
                    let payload: Value = serde_json::from_str(v.value()).unwrap_or(Value::Null);
                    let topic = payload.get("topic").and_then(Value::as_str).unwrap_or("");
                    if !want.is_empty() && !want.iter().any(|w| w == topic) {
                        continue;
                    }
                    matched += 1;
                    if shown.len() < MAX_SHOWN {
                        let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
                        let from = payload.get("from").and_then(Value::as_str).unwrap_or("?");
                        shown.push(format!("[{topic}] {text}  (by {from})"));
                    }
                }
                // cursor 按 feed 推进（不是按 topic）：公告是“新消息”，订阅前的历史不重放。
                if last > cursor {
                    db::write_cursor(&db, &who, "announce", last).map_err(ToolError)?;
                }
                if matched == 0 {
                    return Ok(ToolOutput::text("（没有新公告）"));
                }
                let mut body = format!("[{matched} 条新公告]\n{}", shown.join("\n"));
                if matched > shown.len() {
                    body.push_str(&format!(
                        "\n…还有 {} 条（用 board 取完整事实）",
                        matched - shown.len()
                    ));
                }
                if body.chars().count() > MAX_CHARS {
                    body = format!("{}…", body.chars().take(MAX_CHARS).collect::<String>());
                }
                Ok(ToolOutput::text(body))
            }
            other => Ok(ToolOutput::failure(format!(
                "未知 action {other:?}（post / read）"
            ))),
        }
    }
}
