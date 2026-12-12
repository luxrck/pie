//! 只读磁盘的那一半：从 `children/*/` 恢复出 task、读轨迹尾巴、判活（租约），
//! 以及 `wait`（不给 ids）用的“谁到下一步了”基线。
//!
//! 一条纪律：**判活只看 `.running` 的独占锁，不看 pid**（pid 会被系统复用）。
//!
//! ⚠ “谁是谁的子 / 全名怎么拼 / 还活着吗”这三件事实在 [`crate::tree`]（TUI 和这里共用一份）；
//! 这里只剩**一条 task 的形状**（[`Found`]）加上它自己的轨迹尾巴。

use super::*;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::sync::LockExt;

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
    /// **谁派的**（逻辑全名，如 `chat-1/a1`）。老记录没这个键 → `None`（当作根的直接子）。
    pub(crate) parent: Option<String>,
    /// 跑完的那一刻（`session.jsonl` 的 mtime；`None` = 还在跑 / 文件没了）。
    pub(crate) ended_ms: Option<u64>,
    /// **被 cancel 之后在等消息**（`.idle` 标记存在）。这时它活着、但这一轮已经作废。
    pub(crate) idle: bool,
    /// 角色类型（`.pie/agents/<类型>.md`）：重启时还原同一个人
    pub(crate) agent: Option<String>,
    /// 它当时用的工具集（重启沿用）
    pub(crate) tools: Option<String>,
    /// **进程内子会话**（`Pie::fork` / `Batch` / `Pie::attach` 建的那些）：`pid` 是**宿主**的。
    ///
    /// 取消这种目标**绝不能** `killpg(pid)` —— 那会打死整个宿主（TUI）。`signal()` 认到它就拒绝。
    pub(crate) inline: bool,
}

impl Found {
    /// 树上扫出来的节点 → 一条从磁盘恢复的 task。
    fn of(node: crate::tree::Node) -> Found {
        let crate::tree::Node {
            name,
            dir,
            rt,
            idle,
            ..
        } = node;
        Found {
            ended_ms: mtime_ms(&dir.join(crate::entry::FILE)),
            name,
            session_dir: dir,
            pid: rt.pid,
            started_ms: rt.started_ms,
            mode: rt.mode,
            what: rt.what,
            parent: rt.parent,
            idle,
            agent: rt.agent,
            tools: rt.tools,
            inline: rt.inline,
        }
    }

    /// 逻辑全名：`parent` 是派它的那个 agent（账本记的逻辑 id），拼起来就是 `/chat-1/a1/c3` 去掉前导 `/`。
    pub(crate) fn full(&self) -> String {
        crate::tree::join(self.parent.as_deref(), &self.name)
    }
}

/// “等消息”标记：子进程被 cancel 后写，接到下一条消息前删（见 `main.rs` 的回合循环）。
pub use crate::tree::IDLE_MARKER;

/// 这条 task 现在是不是“cancel 后等消息”。
pub(crate) fn idle_marker(dir: &Path) -> bool {
    crate::tree::idle(dir)
}

impl Found {
    /// 还活着吗？**只看租约**（`.running` 的独占锁），不看 pid（它会被人复用）。
    pub(crate) fn alive(&self) -> bool {
        crate::tree::alive(&self.session_dir)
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

/// 这个会话目录现在有没有进程在跑（判据见 [`crate::tree::alive`]：只看 `.running` 的锁）。
pub(crate) fn alive(dir: &Path) -> bool {
    crate::tree::alive(dir)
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

/// 扫 `children/*/` 一层：每个带 `custom{runtime}` 的子会话目录都是一条 task（按名字排）。
pub(crate) fn scan(children: &Path) -> Vec<Found> {
    crate::tree::children(children)
        .into_iter()
        .map(Found::of)
        .collect()
}

/// 递归扫一整棵子树（账本是真嵌套的：每个 agent 的工人在它自己的 `children/` 下）。
///
/// 排的是**全名**，所以父子在列表里相邻。
pub(crate) fn walk(children: &Path) -> Vec<Found> {
    crate::tree::walk(children)
        .into_iter()
        .map(Found::of)
        .collect()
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

/// 从 `<会话目录>/session.jsonl` 里读“跑到哪了”：累计工具调用数、最后一次活动距今多久、
/// 最近那条工具调用（**参数全文**）、以及它最后说的那句话（**全文**）。
///
/// 这是**被动观测**（读它的轨迹）—— task 不用配合，也不需要谁上报。
///
/// “距今”取的是**会话文件的 mtime**：那是最后一条记录写进来的时刻，正是“最后一次活动”。
/// 不解析 entry 里的 `timestamp`（本地时间字符串，反解还得猜时区，容易错）。
/// 这也是“卡没卡住”的判据 —— 光看“调了哪个工具”区分不了“在跑长命令”和“卡死”。
pub(crate) fn progress_of(dir: &Path) -> String {
    let file = dir.join(crate::entry::FILE);
    let Ok(text) = std::fs::read_to_string(&file) else {
        return "（还没有轨迹：会话文件尚未写出）".to_string();
    };
    let mut calls = 0usize;
    // `(工具名, 原始 JSON 参数)` —— 参数**不在这里截**，交给调用方决定要多长。
    let mut tool: Option<(String, String)> = None;
    let mut said: Option<String> = None;
    for line in text.lines().rev() {
        // 便宜的预筛：tool 结果行可能占大半体积，`from_str` 不必为它们花时间。
        if !line.contains("\"role\":\"assistant\"") {
            continue;
        }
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
        if let Some(arr) = msg.get("tool_calls").and_then(Value::as_array) {
            calls += arr.len();
            if tool.is_none()
                && let Some(call) = arr.first()
            {
                let name = call
                    .pointer("/function/name")
                    .and_then(Value::as_str)
                    .unwrap_or("?");
                let args = call
                    .pointer("/function/arguments")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                tool = Some((name.to_string(), args.to_string()));
            }
        }
        if said.is_none()
            && let Some(t) = msg.get("content").and_then(Value::as_str)
            && !t.trim().is_empty()
        {
            said = Some(t.to_string());
        }
    }

    if calls == 0 && tool.is_none() && said.is_none() {
        return "（轨迹里还没有 assistant 消息）".to_string();
    }

    // 头一行：累计 + 停滞判据（两个数字都是单调的，好看出“在推进还是卡住了”）
    let mut out = format!("进度：已调 {calls} 次工具");
    if let Some(m) = mtime_ms(&file) {
        let now = crate::config::now().as_millis() as u64;
        out.push_str(&format!(
            " · 最近活动 {} 前",
            fmt_secs(now.saturating_sub(m) / 1000)
        ));
    }
    if let Some((name, args)) = tool {
        out.push_str(&format!("\n最近：调了 {name}\n"));
        out.push_str(&indent(&clip_block(&args, dir), "  "));
    }
    if let Some(s) = said {
        out.push_str(&format!("\n说：\n{}", indent(&clip_block(&s, dir), "  ")));
    }
    out
}

/// 列表那一列「最近」：最后调用的工具名 + 距最后一次活动多久（`bash·3s`）。
///
/// 与 [`progress_of`] 同一份数据（轨迹），但**只读尾巴**（最后 64 KiB）：这一列每个在跑的
/// task、每次列表 / 每秒面板刷新都要算一遍，长轨迹整份读会被拖住。
///
/// 读不到（还没起 / 没调过工具）→ `None`，表格里那一格写 `—`。
pub(crate) fn recent_of(dir: &Path) -> Option<String> {
    const TAIL: u64 = 64 * 1024;
    let file = dir.join(crate::entry::FILE);
    let len = std::fs::metadata(&file).ok()?.len();
    // 从文件尾往回读一小段；起点不在行首时，丢掉被切断的那半行（否则解析不到）。
    let tail = {
        use std::io::{Read as _, Seek as _, SeekFrom};
        let mut f = std::fs::File::open(&file).ok()?;
        let start = len.saturating_sub(TAIL);
        f.seek(SeekFrom::Start(start)).ok()?;
        let mut buf = Vec::new();
        f.read_to_end(&mut buf).ok()?;
        let mut text = String::from_utf8_lossy(&buf).into_owned();
        if start > 0
            && let Some(nl) = text.find('\n')
        {
            text.drain(..=nl);
        }
        text
    };
    let mut tool = None;
    for line in tail.lines().rev() {
        // 与 `progress_of` 同一个预筛：tool 结果行占大半体积，不必为它们 `from_str`。
        if !line.contains("\"role\":\"assistant\"") {
            continue;
        }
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
        if let Some(name) = msg
            .pointer("/tool_calls/0/function/name")
            .and_then(Value::as_str)
        {
            tool = Some(name.to_string());
            break;
        }
    }
    let tool = tool?;
    Some(match mtime_ms(&file) {
        Some(m) => {
            let now = crate::config::now().as_millis() as u64;
            format!("{tool}·{}", fmt_secs(now.saturating_sub(m) / 1000))
        }
        None => tool,
    })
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
    let done = h.state.lock_ok().finished();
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
        let map = tasks.map.lock_ok();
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
