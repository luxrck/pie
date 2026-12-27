//! 会话 / 图片文件**列表**这些子命令的数据源：`pie sessions`、`pie files list|rm|upload`。
//!
//! ⚠ **没有 `context gc` / `files gc`**：引用追踪那一层已退场（`docs/session-state.md §6`），
//! `context/` 与 `windows/` 里的落盘原文目前**不过期、不回收**。
//!
//! 为什么单独一处：`session.rs` 那边是**会话本身**（加载 / 落盘 / 回合循环 / 图片上传），
//! 这里则是「扫 `sessions/`、`files/`，按 id 找文件，算谁可以被回收」这类**只读磁盘的批量逻辑**——
//! 不改任何会话状态。
//!
//! ⚠ 模块名 `cli` 是**按用途**取的（命令行子命令的数据源），不是「只在 CLI 编译进来」：它一直在 lib 里，
//! TUI（同一个二进制）与 Python 绑定（`pie.list_sessions`）也都用它。

use std::path::PathBuf;

use serde_json::Value;

use crate::config::{self, name_of};

/// 历史会话概览（`pie sessions` 用）。
#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub id: String,
    pub path: PathBuf,
    /// 真相文件的 mtime（unix 秒）——列表按它降序。
    pub mtime: i64,
    /// 最后一次可见用户输入的本地日志时间。空会话用创建时间，旧格式用消息文件时间。
    pub activity_at: String,
    pub size: u64,
    /// 真实用户消息数（`synthetic` 的图片消息不算）。
    pub turns: usize,
    /// 累计 API 请求数（`custom{usage}.calls`；老会话回退 `meta.json` 的 `usage.calls`）。
    pub api_calls: i64,
    /// 标题（`title` 条目），没有就用首个用户消息；老会话回退 `meta.json` 的 `title`。
    pub first_query: String,
}

/// 读会话的 `parent`（`None` = 主会话 / 读不出来）：**先看 header**（新格式），老会话回退 `meta.json`。
fn session_parent(dir: &std::path::Path) -> Option<String> {
    if let Some(header) = crate::entry::read_header(&dir.join(crate::entry::FILE)) {
        return header.parent.map(|p| p.session);
    }
    let text = std::fs::read_to_string(dir.join("meta.json")).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    value
        .get("parent")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
}

/// 目录里**该给 `-r` 的那条**会话：先看 cwd，再看 workspace。
///
/// 阶梯（每级都只看**主会话**，即 header 里没 `parent` 的）：
///   1. `cwd` **完全相等**的里面，取 mtime 最新的一个；
///   2. 一个都没有 → **同一个 workspace（项目根）里**的（`cwd` 落在它之内，含子目录），取最新的；
///      调用方**只在找到 `.git` / `.pie` 边界时**才给这个参数：没边界时 workspace 只是 cwd 的兜底，
///      拿它当“项目之内”就等于在 `/tmp`、`~` 里接上整棵目录树下最新的会话；
///   3. 还是没 → **没找到**（返回 `None`，调用方新建）。
///
/// 为什么第二级是「之**内**」而不是「完全相等」：在项目里换个子目录干活是常态，
/// 那些会话都是同一个项目的上下文；而**项目之外**的旧对话不是「上次」，不拿来凑数
/// （要跨项目接旧会话用 `-s`）。跨项目以前靠「全局最新」兜底，那会把别人的对话接进来。
///
/// **按 `session.jsonl` 的 mtime 排**（老会话回退 `messages.jsonl`），不能按目录 mtime：
/// 目录只在增删条目时变，改文件内容不动它 —— 那样「最近的会话」会选错。
/// 子会话（header 里有 `parent`）不参与：它一跑就会抢走 `-r`。
///
/// 这是**调用方的策略**（以前在 `Session::resume` 里），`Session` 只负责 `load(目录)`。
pub fn latest_session(
    sessions: &std::path::Path,
    cwd: Option<&str>,
    workspace: Option<&str>,
) -> Option<PathBuf> {
    let mut dirs: Vec<(std::time::SystemTime, PathBuf, Option<String>)> =
        std::fs::read_dir(sessions)
            .ok()?
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            // **暂存会话不算历史**：`sessions/.staging/<id>/` 还没 `save()` 提升，
            // `-r` / `sessions -l` 不该挑中它（它是“活不过进程”的那半）。
            .filter(|p| {
                p.file_name()
                    .is_some_and(|n| n != crate::session::STAGING_DIR)
            })
            // 旧版本移到废纸篓的会话仍在磁盘上，不能被 -r 恢复。
            .filter(|p| !p.join(".trashed").exists() && session_parent(p).is_none())
            .filter_map(|session| {
                let file = [crate::entry::FILE, "messages.jsonl"]
                    .iter()
                    .map(|name| session.join(name))
                    .find(|p| p.exists())?;
                let mtime = file.metadata().ok()?.modified().ok()?;
                // cwd 顺手读好（下面两级都要用，别每次重读 header）
                let cwd = session_cwd(&session);
                Some((mtime, session, cwd))
            })
            .collect();
    dirs.sort_by_key(|f| std::cmp::Reverse(f.0)); // mtime 降序
    let newest_where = |want: &dyn Fn(&str) -> bool| {
        dirs.iter()
            .find(|(_, _, c)| c.as_deref().is_some_and(want))
            .map(|(_, p, _)| p.clone())
    };
    // 一级：同一个 cwd
    if let Some(cwd) = cwd
        && let Some(path) = newest_where(&|c| c == cwd)
    {
        return Some(path);
    }
    // 二级：同一个项目根（cwd 在它之内，**按路径分量**算：`/a/bc` 不算 `/a/b` 的子目录）
    if let Some(ws) = workspace
        && let Some(path) = newest_where(&|c| under(c, ws))
    {
        return Some(path);
    }
    None
}

/// `cwd` 是否落在 `workspace` 里（分量级：`/a/bc` **不**算 `/a/b` 的子目录）。
fn under(cwd: &str, workspace: &str) -> bool {
    std::path::Path::new(cwd).starts_with(workspace)
}

/// 会话的工作目录：**先看 header**（新格式），老会话回退 `meta.json`。
fn session_cwd(dir: &std::path::Path) -> Option<String> {
    if let Some(header) = crate::entry::read_header(&dir.join(crate::entry::FILE)) {
        return Some(header.cwd);
    }
    let text = std::fs::read_to_string(dir.join("meta.json")).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    value
        .get("cwd")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
}

/// 列出历史会话（按真相文件 `session.jsonl` 的 mtime 降序；老会话回退 `messages.jsonl`）。
///
/// ⚠ **mtime 取那个文件**，不能取会话目录：目录只在增删条目时变，改文件内容不动它。
/// 两个文件都没有的目录跳过（`save` 写到一半崩掉的残留）。
pub fn list_sessions(
    storage: &config::Storage,
    limit: Option<usize>,
    include_children: bool,
) -> Vec<SessionInfo> {
    session_catalog(storage, limit, include_children)
}

pub(crate) fn session_catalog(
    storage: &config::Storage,
    limit: Option<usize>,
    include_children: bool,
) -> Vec<SessionInfo> {
    // 作用域根 → 全局根（**两处都列**；同名以作用域根为准 —— 那才是 `-s` 会打开的那条）
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut all: Vec<PathBuf> = Vec::new();
    for root in storage.lookup_roots() {
        let Ok(entries) = std::fs::read_dir(root.join("sessions")) else {
            continue;
        };
        for dir in entries.flatten().map(|e| e.path()).filter(|p| p.is_dir()) {
            if let Some(name) = dir.file_name().map(|n| n.to_string_lossy().into_owned())
                && seen.insert(name)
            {
                all.push(dir);
            }
        }
    }
    // 排序用 `SystemTime`（**不是秒**：同一秒里连开两个会话，秒级排序会任意选）
    let mut dirs: Vec<(std::time::SystemTime, PathBuf, u64)> = all
        .into_iter()
        .filter(|p| !p.join(".trashed").exists())
        // 子会话（header 里 `parent` 非空 = 某个工具开的）默认不列：它们不是"跟用户的对话"
        .filter(|p| include_children || session_parent(p).is_none())
        .filter_map(|dir| {
            // 新格式是 `session.jsonl`；老会话回退到 `messages.jsonl`
            let file = [crate::entry::FILE, "messages.jsonl"]
                .iter()
                .map(|name| dir.join(name))
                .find(|p| p.exists())?;
            let meta = file.metadata().ok()?;
            let mtime = meta.modified().ok()?;
            Some((mtime, dir, meta.len()))
        })
        .collect();
    dirs.sort_by_key(|f| std::cmp::Reverse(f.0));
    if let Some(limit) = limit {
        dirs.truncate(limit);
    }
    dirs.into_iter()
        .map(|(mtime, dir, size)| {
            let modified = mtime
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default();
            let mtime = modified.as_secs() as i64;
            let mut activity_at = crate::entry::local_timestamp(modified);
            let mut turns = 0usize;
            let mut api_calls = 0i64;
            let mut first_query = String::new();
            // 新格式：标题 / 用量 / 用户消息都在日志里；老会话回退到 meta + messages.jsonl
            let log_path = dir.join(crate::entry::FILE);
            if let Ok(text) = std::fs::read_to_string(&log_path)
                && let Ok(log) = crate::entry::parse(&text)
            {
                let mut activity = &log.header.timestamp;
                for entry in &log.entries {
                    match entry {
                        crate::entry::Entry::Usage { usage, .. } => api_calls = usage.calls,
                        crate::entry::Entry::Title { title, .. } => first_query = title.clone(),
                        crate::entry::Entry::Message { base, message }
                            if message.role == "user" && !message.synthetic =>
                        {
                            if !message.hidden && message.source.is_none() {
                                activity = &base.timestamp;
                            }
                            turns += usize::from(message.starts_turn());
                            if first_query.is_empty() {
                                first_query = message.content_text().trim().to_string();
                            }
                        }
                        _ => {}
                    }
                }
                activity_at.clone_from(activity);
            }
            // 老会话（只有 meta + messages.jsonl）的 fallback
            if turns == 0
                && let Ok(text) = std::fs::read_to_string(dir.join("meta.json"))
                && let Ok(meta) = serde_json::from_str::<Value>(&text)
            {
                api_calls = api_calls.max(
                    meta.get("usage")
                        .and_then(|u| u.get("calls"))
                        .and_then(Value::as_i64)
                        .unwrap_or(0),
                );
                if first_query.is_empty()
                    && let Some(t) = meta.get("title").and_then(Value::as_str)
                {
                    first_query = t.to_string();
                }
            }
            if turns == 0
                && let Ok(text) = std::fs::read_to_string(dir.join("messages.jsonl"))
            {
                for line in text.lines().filter(|l| !l.trim().is_empty()) {
                    let Ok(v) = serde_json::from_str::<Value>(line) else {
                        continue;
                    };
                    if v.get("role").and_then(Value::as_str) == Some("user")
                        && !v.get("synthetic").and_then(Value::as_bool).unwrap_or(false)
                    {
                        turns += 1;
                        if first_query.is_empty()
                            && let Some(c) = v.get("content").and_then(Value::as_str)
                        {
                            first_query = c.trim().to_string();
                        }
                    }
                }
            }
            SessionInfo {
                id: name_of(&dir),
                path: dir,
                mtime,
                activity_at,
                size,
                turns,
                api_calls,
                first_query,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Storage;

    /// `sessions -l` 的数据源：一个会话 = 一个目录，`id` = 目录名；列表按 **`messages.jsonl`
    /// 的 mtime** 排（目录 mtime 只在增删条目时变，改内容不动它）。
    #[test]
    fn sessions_are_directories_sorted_by_messages_mtime() {
        let dir = std::env::temp_dir().join(format!("pie-cli-list-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let storage = Storage::at(&dir);
        let write = |id: &str, title: &str| {
            let session = storage.session_dir(id);
            std::fs::create_dir_all(&session).unwrap();
            std::fs::write(
                session.join("meta.json"),
                serde_json::json!({"usage": {"calls": 2}, "title": title}).to_string(),
            )
            .unwrap();
            std::fs::write(
                session.join("messages.jsonl"),
                "{\"role\":\"user\",\"content\":\"hi\"}\n",
            )
            .unwrap();
            session
        };
        write("a", "先的");
        std::thread::sleep(std::time::Duration::from_millis(20));
        write("b", "后的");
        // 没有 messages.jsonl 的目录 = 崩溃残留 → 跳过
        std::fs::create_dir_all(storage.session_dir("half-saved")).unwrap();

        let rows = list_sessions(&storage, None, false);
        let ids: Vec<&str> = rows.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, ["b", "a"], "按时间倒序、跳过没有 messages 的目录");
        assert_eq!(rows[0].first_query, "后的");
        assert_eq!(rows[0].api_calls, 2);
        assert_eq!(rows[0].turns, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
