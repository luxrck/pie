//! 只读磁盘的那一半：从 `children/*/` 恢复出 task、读轨迹尾巴、判活（租约），
//! 以及 `wait`（不给 id）用的“谁到下一步了”基线。
//!
//! 一条纪律：**判活只看 `.running` 的独占锁，不看 pid**（pid 会被系统复用）。

use super::*;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::Value;

/// 一条**从磁盘恢复**的 task：父进程重启之后内存句柄没了，账本还在子会话目录里。
pub(crate) struct Found {
    pub(crate) name: String,
    pub(crate) session_dir: PathBuf,
    pub(crate) pid: u32,
    pub(crate) started_ms: u64,
    /// `once` / `resident`（老记录没这个键 → `once`）。
    pub(crate) mode: String,
    /// 任务描述的一行摘要（老记录没这个键 → 空）。
    pub(crate) what: String,
    /// 跑完的那一刻（`session.jsonl` 的 mtime；`None` = 还在跑 / 文件没了）。
    pub(crate) ended_ms: Option<u64>,
}

impl Found {
    /// 还活着吗？**只看租约**（`.running` 的独占锁），不看 pid（它会被人复用）。
    pub(crate) fn alive(&self) -> bool {
        alive(&self.session_dir)
    }

    /// **一共花了多久**（不是在跑的话就定住）。
    ///
    /// 在跑 → `now - started`；已经结束 → `mtime(session.jsonl) - started`
    ///（子进程最后一次写轨迹就是它退出的时候）。`time` 列要的是这个，
    /// 而不是“从开始到现在过了多久”——后者对一小时前跑完的 task 会显示 `1.0h`。
    pub(crate) fn dur_secs(&self) -> u64 {
        let now_ms = crate::config::now().as_millis() as u64;
        let end = if self.alive() {
            now_ms
        } else {
            self.ended_ms.unwrap_or(now_ms).min(now_ms)
        };
        end.saturating_sub(self.started_ms) / 1000
    }
}

/// 文件最后修改时刻（毫秒时间戳）—— 拿不到就 `None`。
pub(crate) fn mtime_ms(path: &Path) -> Option<u64> {
    let m = std::fs::metadata(path).ok()?.modified().ok()?;
    m.duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_millis() as u64)
}

/// 这个会话目录现在有没有进程在跑：**拿不到共享锁 = 有人持独占 = 活着**。
///
/// 只有 `WouldBlock` 才算活着；其他错误（文件不在 / 没权限）一律当"不在跑"。
pub(crate) fn alive(dir: &Path) -> bool {
    let Ok(f) = std::fs::File::open(dir.join(".running")) else {
        return false;
    };
    // ⚠ 错误类型是 `std::fs::TryLockError`（不是 `io::Error`）：`WouldBlock` = 有人持锁。
    matches!(f.try_lock_shared(), Err(std::fs::TryLockError::WouldBlock))
}

/// `custom{runtime}` 里记的东西：子进程启动时自己写的，是恢复的唯一抓手。
pub(crate) struct Runtime {
    pub(crate) pid: u32,
    pub(crate) started_ms: u64,
    /// `once` / `resident`（老记录没这个键 → `once`）。
    pub(crate) mode: String,
    /// 任务描述（store 完整，展示时截断）。
    pub(crate) what: String,
}

/// 读 `custom{runtime}`（pid / started / mode / prompt）。
fn runtime_of(dir: &Path) -> Option<Runtime> {
    let text = std::fs::read_to_string(dir.join(crate::entry::FILE)).ok()?;
    for line in text.lines().rev() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if v.get("type").and_then(Value::as_str) != Some("custom") {
            continue;
        }
        if v.get("custom_type").and_then(Value::as_str) != Some("runtime") {
            continue;
        }
        let data = v.get("data")?;
        let pid = data.get("pid")?.as_u64()? as u32;
        return Some(Runtime {
            pid,
            started_ms: data.get("started").and_then(Value::as_u64).unwrap_or(0),
            mode: data
                .get("mode")
                .and_then(Value::as_str)
                .unwrap_or("once")
                .to_string(),
            what: data
                .get("prompt")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        });
    }
    None
}

/// 一行摘要：压掉换行与连续空白，超长截到 `max` 个字符（按字符边界，中文不会切坏）。
pub(crate) fn one_liner(text: &str, max: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        return flat;
    }
    let head: String = flat.chars().take(max.saturating_sub(1)).collect();
    format!("{head}…")
}

/// 扫 `children/*/`：每个带 `custom{runtime}` 的子会话目录都是一条 task。
pub(crate) fn scan(children: &Path) -> Vec<Found> {
    let Ok(rd) = std::fs::read_dir(children) else {
        return Vec::new();
    };
    let mut out: Vec<Found> = Vec::new();
    for e in rd.flatten() {
        let dir = e.path();
        if !dir.is_dir() {
            continue;
        }
        let Some(rt) = runtime_of(&dir) else {
            continue;
        };
        let ended_ms = mtime_ms(&dir.join(crate::entry::FILE));
        out.push(Found {
            name: e.file_name().to_string_lossy().into_owned(),
            session_dir: dir,
            pid: rt.pid,
            started_ms: rt.started_ms,
            mode: rt.mode,
            what: rt.what,
            ended_ms,
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// 从轨迹里取"最终结果"：最后一条 assistant 的正文 + 它的 usage。
///
/// 这是父进程重启后 `wait` 还能给答案的原因 —— 结果在**子会话自己的磁盘**上，不在父的管道里。
pub(crate) fn result_of(dir: &Path) -> Option<(String, Value)> {
    let (_, answer, usage) = last_assistant(dir)?;
    Some((answer, usage))
}

/// 轨迹里最后一条 assistant：`(entry id, 正文, usage)`。
///
/// 带上 **entry id** 是因为常驻 agent 的 `wait` 需要它当基线：
/// "比调用时那一条更新" 才算它答了一轮。
pub(crate) fn last_assistant(dir: &Path) -> Option<(String, String, Value)> {
    let text = std::fs::read_to_string(dir.join(crate::entry::FILE)).ok()?;
    for line in text.lines().rev() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if v.get("type").and_then(Value::as_str) != Some("message") {
            continue;
        }
        let Some(msg) = v.get("message") else {
            continue;
        };
        if msg.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let id = v
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let answer = msg
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let usage = msg.get("usage").cloned().unwrap_or(Value::Null);
        return Some((id, answer, usage));
    }
    None
}

/// `usage` 的一行摘要（句柄路径与恢复路径共用）。
pub(crate) fn usage_line(usage: &Value) -> String {
    usage
        .get("calls")
        .and_then(Value::as_u64)
        .map(|c| format!("{c} calls"))
        .unwrap_or_else(|| usage.to_string())
}

/// 从 `<会话目录>/session.jsonl` 里读“最近在干什么”：最后一条 assistant 的工具调用 + 它说的话。
///
/// 这是**被动观测**（读它的轨迹），所以不需要子 agent 配合、也不会打扰它。
/// 想让 task **主动上报**更结构化的进度（阶段 / 计数），让它自己调 `board put status.<id> …`
/// —— 那需要 spawn 时把 `board` 放进 `--tools`。
pub(crate) fn progress_of(dir: &Path) -> String {
    let file = dir.join(crate::entry::FILE);
    let Ok(text) = std::fs::read_to_string(&file) else {
        return "（还没有轨迹：会话文件尚未写出）".to_string();
    };
    let mut tool: Option<String> = None;
    let mut said: Option<String> = None;
    for line in text.lines().rev().take(400) {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if v.get("type").and_then(Value::as_str) != Some("message") {
            continue;
        }
        let Some(msg) = v.get("message") else {
            continue;
        };
        if msg.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        if tool.is_none()
            && let Some(call) = msg
                .get("tool_calls")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
        {
            let name = call
                .pointer("/function/name")
                .and_then(Value::as_str)
                .unwrap_or("?");
            let args = call
                .pointer("/function/arguments")
                .and_then(Value::as_str)
                .unwrap_or("");
            tool = Some(format!("{name}({})", clip(args)));
        }
        if said.is_none()
            && let Some(t) = msg.get("content").and_then(Value::as_str)
            && !t.trim().is_empty()
        {
            said = Some(clip(t));
        }
        if tool.is_some() && said.is_some() {
            break;
        }
    }
    match (tool, said) {
        (None, None) => "（轨迹里还没有 assistant 消息）".to_string(),
        (tool, said) => {
            let mut out = String::from("最近：");
            if let Some(t) = &tool {
                out.push_str(&format!("调了 {t}"));
            }
            if let Some(s) = &said {
                if tool.is_some() {
                    out.push_str("；");
                }
                out.push_str(&format!("说「{s}」"));
            }
            out
        }
    }
}

/// 一条 task「到哪一步了」：结束与否 + 常驻 agent 的最新回答（entry id）。
#[derive(Clone)]
pub(crate) struct Mark {
    pub(crate) done: bool,
    /// 常驻 agent：最后一条 assistant 的 entry id（`once` 恒为空）。
    pub(crate) last: String,
}

/// `(mtime, entry id)` 缓存：常驻 agent 的「最新回答」要读整份 `session.jsonl`，
/// 而 `wait` 是 50ms 一轮 —— 文件没变就别再读。
pub(crate) type MarkCache = BTreeMap<String, (Option<u64>, String)>;

fn resident_last(id: &str, dir: &Path, cache: &mut MarkCache) -> String {
    let mt = mtime_ms(&dir.join(crate::entry::FILE));
    if let Some((m, v)) = cache.get(id)
        && *m == mt
    {
        return v.clone();
    }
    let v = last_assistant(dir)
        .map(|(eid, _, _)| eid)
        .unwrap_or_default();
    cache.insert(id.to_string(), (mt, v.clone()));
    v
}

fn mark_of(h: &Handle, cache: &mut MarkCache) -> Mark {
    let done = h.state.lock().unwrap_or_else(|e| e.into_inner()).finished();
    let last = if h.mode == "resident" && !done {
        resident_last(&h.id, &h.session_dir, cache)
    } else {
        String::new()
    };
    Mark { done, last }
}

/// 全量快照（内存句柄 ∪ 磁盘恢复）：`wait`（任意一条）靠它看“谁变了”。
pub(crate) fn marks(
    tasks: &Tasks,
    children: &Path,
    cache: &mut MarkCache,
) -> BTreeMap<String, Mark> {
    let mut out: BTreeMap<String, Mark> = BTreeMap::new();
    {
        let map = tasks.map.lock().unwrap_or_else(|e| e.into_inner());
        for h in map.values() {
            out.insert(h.id.clone(), mark_of(h, cache));
        }
    }
    for f in scan(children) {
        if out.contains_key(&f.name) {
            continue;
        }
        let done = !f.alive();
        let last = if f.mode == "resident" && !done {
            resident_last(&f.name, &f.session_dir, cache)
        } else {
            String::new()
        };
        out.insert(f.name, Mark { done, last });
    }
    out
}
