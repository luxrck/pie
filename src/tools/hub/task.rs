//! `task`：派一个 **subagent**（独立的 `pie` 子进程），再用句柄管它。
//!
//! 为什么是子进程而不是同进程 fork：隔离（崩了/死循环不影响父）、能 kill、能换 `--tools`
//! 与 `-w`，而且**不需要给 `Ctx` 塞 Pie 句柄**。代价是递话只能走文件 —— 那正是
//! `mail` / `Pie::send` 跨进程那条路（`<会话目录>/inbox.jsonl` → 对方的 `drain_inbox_file`）。
//!
//! | action | 干什么 |
//! | --- | --- |
//! | `spawn` | 起一个 `pie -p <prompt> -s <dir> --mode json` 子进程，**立刻返回 id**（不阻塞） |
//! | `list` | 手上所有 task：状态 / 耗时 / 会话目录 |
//! | `status` | 读它的轨迹尾巴：最近调了什么工具、说了什么（**被动观测**，不打扰它） |
//! | `wait` | 等一个 task 结束（默认**不限时**），返回它的答案与用量 |
//! | `cancel` | 杀掉它的进程组（`killpg`） |
//!
//! 子进程的会话目录默认在 `<当前会话目录>/children/<name>`（与 `Pie::fork_named` 同一形状），
//! 所以那个 task 事后可以 `pie -r <目录>` 接管。
//!
//! ⚠ 子进程**不随父进程退出而死**（没有 kill_on_drop）：父被打断时让它跑完、自己落盘更安全。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;

use crate::tools::core::{Ctx, Status, Tool, ToolOutput, ToolResult};

/// 轮询间隔（`wait` 用；子进程结束没有事件通知，只能轮）。
const POLL: Duration = Duration::from_millis(50);

#[derive(Deserialize, JsonSchema)]
pub struct Task {
    /// `spawn` / `list` / `wait` / `cancel`
    pub action: String,
    /// `spawn`：交给 subagent 的任务描述（它自己会跑完整回合）
    #[serde(default)]
    pub prompt: Option<String>,
    /// `spawn`：子会话名（决定目录名，默认 `task-<序号>`）
    #[serde(default)]
    pub name: Option<String>,
    /// `spawn`：工具集（`--tools` 同一套说明，如 `"read,edit,bash"`）
    #[serde(default)]
    pub tools: Option<String>,
    /// `spawn`：工作根（`-w`），默认继承父进程
    #[serde(default)]
    pub workspace: Option<String>,
    /// `status` / `wait` / `cancel` 的目标 id
    #[serde(default)]
    pub id: Option<String>,
    /// `wait` 的上限（秒）。**不给 = 一直等**（task 本来就是长活）；`0` 同义
    /// （与仓库里 `timeout_seconds` 的全局约定一致：`0` = 不限时）。
    #[serde(default)]
    pub timeout_seconds: Option<u64>,
    /// 私有参数：`pie` 可执行文件（默认 `current_exe`）
    #[schemars(skip)]
    #[serde(default)]
    pub _pie: Option<String>,
    /// 私有参数：子会话目录的父目录（默认 `<当前会话目录>/children`）
    #[schemars(skip)]
    #[serde(default)]
    pub _children: Option<String>,
}

/// 一个 task 的一生：`Running` → 结束（成功 / 失败 / 被杀）。
#[derive(Clone, Debug)]
enum State {
    Running,
    Done { answer: String, usage: Value },
    Failed { reason: String },
    Cancelled,
}

impl State {
    fn label(&self) -> &'static str {
        match self {
            State::Running => "running",
            State::Done { .. } => "done",
            State::Failed { .. } => "failed",
            State::Cancelled => "cancelled",
        }
    }
    fn finished(&self) -> bool {
        !matches!(self, State::Running)
    }
}

struct Handle {
    id: String,
    session_dir: PathBuf,
    pid: u32,
    started: Instant,
    state: Arc<Mutex<State>>,
}

/// 本会话手上的 task（`SessionState` 槽：会话级，跨回合活着）。
#[derive(Default)]
pub(crate) struct Tasks {
    map: Mutex<BTreeMap<String, Handle>>,
    seq: AtomicU64,
}

impl Tasks {
    fn next_name(&self) -> String {
        format!("task-{}", self.seq.fetch_add(1, Ordering::Relaxed) + 1)
    }
}

/// 子会话目录的父目录：`_children` 优先，否则 [`children_for`]。
fn children_dir(task: &Task, ctx: &Ctx) -> PathBuf {
    task._children
        .as_ref()
        .map(PathBuf::from)
        .unwrap_or_else(|| children_for(ctx))
}

/// 默认的子会话目录（`<当前会话目录>/children`）。
///
/// TUI 的 `/task` 也用这个：它拿不到 `[tools.task] _children`（那是工具参数注入），
/// 所以**只认默认路径** —— 改过 `_children` 的会话在 TUI 里看不到（工具里照常）。
pub(crate) fn children_for(ctx: &Ctx) -> PathBuf {
    ctx.session_dir
        .as_ref()
        .map(|d| d.join("children"))
        .unwrap_or_else(|| ctx.session.cwd.join(".pie").join("tasks"))
}

/// 时长人性化：`42s` / `7m` / `2.6h` / `3d`（列宽固定 6，右对齐）。
fn fmt_secs(secs: u64) -> String {
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3599 => format!("{}m", secs / 60),
        3600..=86399 => format!("{:.1}h", secs as f64 / 3600.0),
        _ => format!("{}d", secs / 86400),
    }
}

/// **TUI 用的入口**：不经过工具调用直接读账本（省一次模型调用）。
///
/// 排版是给**人一眼扫**的：`id / state / time / src` 四列对齐，**不打全路径**
/// （id 就是目录名；要路径用 `/task info <id>`）。`src` 只有两档：`mem` = 本进程手里的
/// 句柄、`disk` = 从磁盘恢复的（进程重启过）。
pub(crate) fn snapshot(tasks: &Tasks, children: &Path) -> String {
    snapshot_rows(tasks, children)
        .into_iter()
        .map(|(text, _)| text)
        .collect::<Vec<_>>()
        .join("\n")
}

/// 同上，但每行带**样式档**（0 plain / 1 dim / 2 accent / 3 warn / 4 error）——
/// TUI 用它把 running 那几行点亮，工具用 [`snapshot`]（纯文本）。
pub(crate) fn snapshot_rows(tasks: &Tasks, children: &Path) -> Vec<(String, u8)> {
    // (id, state, 秒, src)
    let mut rows: Vec<(String, String, u64, &'static str)> = Vec::new();
    {
        let map = tasks.map.lock().unwrap_or_else(|e| e.into_inner());
        for h in map.values() {
            let state = h.state.lock().unwrap_or_else(|e| e.into_inner()).clone();
            rows.push((
                h.id.clone(),
                state.label().to_string(),
                h.started.elapsed().as_secs(),
                "mem",
            ));
        }
    }
    let known: std::collections::BTreeSet<String> = rows.iter().map(|r| r.0.clone()).collect();
    for f in scan(children) {
        if known.contains(&f.name) {
            continue;
        }
        let (alive, secs) = (f.alive(), f.elapsed_secs());
        rows.push((
            f.name,
            if alive { "running" } else { "ended" }.to_string(),
            secs,
            "disk",
        ));
    }
    if rows.is_empty() {
        return vec![("（没有 task）".to_string(), 1)];
    }
    let id_w = rows
        .iter()
        .map(|r| r.0.chars().count())
        .max()
        .unwrap_or(2)
        .max(2);
    let mut out: Vec<(String, u8)> = vec![(
        format!("{:<id_w$}  {:<7}  {:>6}  {}", "id", "state", "time", "src"),
        1, // 表头 dim
    )];
    for (id, state, secs, src) in rows {
        // 在跑的用 accent 点亮（其余 plain）——`/task` 面板平时是 faint 的，一眼就看见谁在跑
        let style = u8::from(state == "running") * 2;
        out.push((
            format!(
                "{:<id_w$}  {:<7}  {:>6}  {}",
                id,
                state,
                fmt_secs(secs),
                src
            ),
            style,
        ));
    }
    out
}

/// 给状态栏用的计数：`(总, 在跑)`（内存句柄表 ∪ 磁盘恢复的）。
///
/// 每秒钟被 TUI 调一次，所以**必须便宜**：只做一次 `kill(0)` 级别的探测（`try_lock_shared`），
/// 不读轨迹。
pub(crate) fn counts(tasks: &Tasks, children: &Path) -> (usize, usize) {
    let (mut total, mut running) = (0usize, 0usize);
    let mut seen = std::collections::BTreeSet::new();
    {
        let map = tasks.map.lock().unwrap_or_else(|e| e.into_inner());
        for h in map.values() {
            seen.insert(h.id.clone());
            total += 1;
            if !h.state.lock().unwrap_or_else(|e| e.into_inner()).finished() {
                running += 1;
            }
        }
    }
    for f in scan(children) {
        if seen.contains(&f.name) {
            continue;
        }
        total += 1;
        if f.alive() {
            running += 1;
        }
    }
    (total, running)
}

/// 账本里的 id（内存 ∪ 磁盘），给 TUI 的子命令补全用。
pub(crate) fn ids(tasks: &Tasks, children: &Path) -> Vec<String> {
    let mut out: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    {
        let map = tasks.map.lock().unwrap_or_else(|e| e.into_inner());
        for h in map.values() {
            out.insert(h.id.clone());
        }
    }
    for f in scan(children) {
        out.insert(f.name);
    }
    out.into_iter().collect()
}

/// **TUI 用的入口**：`/task cancel <id>`。返回给人看的一句话。
pub(crate) fn cancel_by(id: &str, tasks: &Arc<Tasks>, children: &Path) -> String {
    let t = Task {
        action: "cancel".into(),
        prompt: None,
        name: None,
        tools: None,
        workspace: None,
        id: Some(id.to_string()),
        timeout_seconds: None,
        _pie: None,
        _children: None,
    };
    match cancel(t, tasks, children) {
        Ok(out) => out.body.content,
        Err(e) => e.0,
    }
}

/// 同上，单个 task 的详情（轨迹尾巴）；找不到 → `None`。
pub(crate) fn detail(tasks: &Tasks, children: &Path, id: &str) -> Option<String> {
    let live = {
        let map = tasks.map.lock().unwrap_or_else(|e| e.into_inner());
        map.get(id).map(|h| {
            (
                h.state.lock().unwrap_or_else(|e| e.into_inner()).clone(),
                h.started.elapsed().as_secs(),
                h.session_dir.clone(),
            )
        })
    };
    if let Some((state, secs, dir)) = live {
        let mut out = format!(
            "{id}  {}  {}  → {}\n",
            state.label(),
            fmt_secs(secs),
            dir.display()
        );
        out.push_str(&progress_of(&dir));
        return Some(out);
    }
    let f = scan(children).into_iter().find(|f| f.name == id)?;
    let mut out = format!(
        "{id}  {}  {}  → {}  （从磁盘恢复）\n",
        if f.alive() { "running" } else { "ended" },
        fmt_secs(f.elapsed_secs()),
        f.session_dir.display()
    );
    out.push_str(&progress_of(&f.session_dir));
    Some(out)
}

impl Tool for Task {
    async fn call(self, ctx: Ctx) -> ToolResult {
        let tasks: Arc<Tasks> = ctx.state.get_or_init(Tasks::default);
        let children = children_dir(&self, &ctx);
        match self.action.as_str() {
            "spawn" => spawn(self, &ctx, &tasks, &children).await,
            "list" => Ok(list(&tasks, &children)),
            "status" => status(self, &tasks, &children),
            "wait" => wait(self, &tasks, &children).await,
            "cancel" => cancel(self, &tasks, &children),
            other => Ok(ToolOutput::failure(format!(
                "未知 action {other:?}（spawn / list / status / wait / cancel）"
            ))),
        }
    }
}

/// 一条**从磁盘恢复**的 task：父进程重启之后内存句柄没了，账本还在子会话目录里。
struct Found {
    name: String,
    session_dir: PathBuf,
    pid: u32,
    started_ms: u64,
}

impl Found {
    /// 还活着吗？**只看租约**（`.running` 的独占锁），不看 pid（它会被人复用）。
    fn alive(&self) -> bool {
        alive(&self.session_dir)
    }
    fn elapsed_secs(&self) -> u64 {
        (crate::config::now().as_millis() as u64).saturating_sub(self.started_ms) / 1000
    }
}

/// 这个会话目录现在有没有进程在跑：**拿不到共享锁 = 有人持独占 = 活着**。
///
/// 只有 `WouldBlock` 才算活着；其他错误（文件不在 / 没权限）一律当"不在跑"。
fn alive(dir: &Path) -> bool {
    let Ok(f) = std::fs::File::open(dir.join(".running")) else {
        return false;
    };
    // ⚠ 错误类型是 `std::fs::TryLockError`（不是 `io::Error`）：`WouldBlock` = 有人持锁。
    matches!(f.try_lock_shared(), Err(std::fs::TryLockError::WouldBlock))
}

/// 读 `custom{runtime}`（pid / started）：子进程启动时写的，是恢复的唯一抓手。
fn runtime_of(dir: &Path) -> Option<(u32, u64)> {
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
        let started = data.get("started").and_then(Value::as_u64).unwrap_or(0);
        return Some((pid, started));
    }
    None
}

/// 扫 `children/*/`：每个带 `custom{runtime}` 的子会话目录都是一条 task。
fn scan(children: &Path) -> Vec<Found> {
    let Ok(rd) = std::fs::read_dir(children) else {
        return Vec::new();
    };
    let mut out: Vec<Found> = Vec::new();
    for e in rd.flatten() {
        let dir = e.path();
        if !dir.is_dir() {
            continue;
        }
        let Some((pid, started_ms)) = runtime_of(&dir) else {
            continue;
        };
        out.push(Found {
            name: e.file_name().to_string_lossy().into_owned(),
            session_dir: dir,
            pid,
            started_ms,
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// 从轨迹里取"最终结果"：最后一条 assistant 的正文 + 它的 usage。
///
/// 这是父进程重启后 `wait` 还能给答案的原因 —— 结果在**子会话自己的磁盘**上，不在父的管道里。
fn result_of(dir: &Path) -> Option<(String, Value)> {
    let text = std::fs::read_to_string(dir.join(crate::entry::FILE)).ok()?;
    for line in text.lines().rev() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if v.get("type").and_then(Value::as_str) != Some("message") {
            continue;
        }
        let msg = v.get("message")?;
        if msg.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let answer = msg
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let usage = msg.get("usage").cloned().unwrap_or(Value::Null);
        return Some((answer, usage));
    }
    None
}

/// `usage` 的一行摘要（句柄路径与恢复路径共用）。
fn usage_line(usage: &Value) -> String {
    usage
        .get("calls")
        .and_then(Value::as_u64)
        .map(|c| format!("{c} calls"))
        .unwrap_or_else(|| usage.to_string())
}

async fn spawn(task: Task, _ctx: &Ctx, tasks: &Arc<Tasks>, children: &Path) -> ToolResult {
    let Some(prompt) = task.prompt.filter(|p| !p.trim().is_empty()) else {
        return Ok(ToolOutput::failure("spawn 需要 prompt"));
    };
    match spawn_now(
        &prompt,
        task.name.as_deref(),
        task.tools.as_deref(),
        task.workspace.as_deref(),
        task._pie.as_deref(),
        tasks,
        children,
    ) {
        Ok(text) => Ok(ToolOutput::text(text)),
        Err(e) => Ok(ToolOutput::failure(e)),
    }
}

/// **起一个 subagent 的同步核心**（工具与 TUI 共用）。
///
/// `tokio::process::Command::spawn` 本身是同步的；后台读管道用 `tokio::spawn`（要求调用方
/// 在 runtime 里 —— CLI 和 TUI 都是）。所以这个函数不需要 `async`，TUI 的 `/task <prompt>`
/// 才能直接调。
#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn_now(
    prompt: &str,
    name: Option<&str>,
    tools: Option<&str>,
    workspace: Option<&str>,
    pie: Option<&str>,
    tasks: &Arc<Tasks>,
    children: &Path,
) -> Result<String, String> {
    let name = name
        .map(str::to_string)
        .unwrap_or_else(|| tasks.next_name());
    // 同名不能有两条**在跑的**（覆盖句柄 = 前一个进程变孤儿，`wait` 还会打到错的 task 上）；
    // 但**已结束**的可以复用这个名字（重跑一个失败/结束的 task 是最常见的用法）。
    let busy = {
        let map = tasks.map.lock().unwrap_or_else(|e| e.into_inner());
        map.get(&name)
            .is_some_and(|h| !h.state.lock().unwrap_or_else(|e| e.into_inner()).finished())
    };
    if busy {
        return Err(format!(
            "已经有个叫 {name} 的 task 在跑：换个 name，或者先 wait / cancel 它"
        ));
    }
    let dir = children.join(&name);
    if alive(&dir) {
        return Err(format!(
            "{} 已经有一个活着的进程（.running 被持有）：换个 name",
            dir.display()
        ));
    }
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("子会话目录建不出来 {}: {e}", dir.display()))?;
    let exe = pie
        .map(str::to_string)
        .or_else(|| {
            std::env::current_exe()
                .ok()
                .map(|p| p.display().to_string())
        })
        .unwrap_or_else(|| "pie".to_string());

    let mut cmd = tokio::process::Command::new(&exe);
    cmd
        // 任务描述是**位置参数**（`pie [OPTIONS] [TASK]...`）—— **没有** `-p`。
        .arg(prompt)
        .arg("-s")
        .arg(&dir)
        .arg("--mode")
        .arg("json")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(tools) = tools {
        cmd.arg("--tools").arg(tools);
    }
    if let Some(ws) = workspace {
        cmd.arg("-w").arg(ws);
    }
    // 独立进程组：`cancel` 用 `killpg` 一次收掉孙进程。
    // ⚠ **不能用 `tools::grouped`**：它带 `dup2(1, 2)`（把 stderr 并进 stdout，那是给 bash 用的），
    // 而这里要的是干净的 stdout —— `--mode json` 只该有一行 JSON，混进错误信息就没法解析。
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        cmd.as_std_mut().process_group(0);
    }

    let mut child = cmd.spawn().map_err(|e| {
        format!("起不了 subagent（{exe}）: {e}；`[tools.task] _pie` 可以指到 pie 的路径")
    })?;
    let pid = child.id().unwrap_or(0);
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let state = Arc::new(Mutex::new(State::Running));
    let state_for_watch = Arc::clone(&state);

    // 后台读输出 + 等退出：不读会把管道的 64 KiB 写满，子进程直接卡死。
    tokio::spawn(async move {
        let out = drain(stdout).await;
        let err = drain(stderr).await;
        let status = child.wait().await;
        let mut slot = state_for_watch.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(*slot, State::Cancelled) {
            return;
        }
        *slot = match status {
            Ok(s) if s.success() => match parse_answer(&out) {
                Some((answer, usage)) => State::Done { answer, usage },
                None => State::Failed {
                    reason: format!(
                        "退出码 0 但 stdout 不是约定的 JSON（`--mode json` 只输出一行）：{}",
                        clip(&out)
                    ),
                },
            },
            Ok(s) => State::Failed {
                reason: format!("退出码 {}: {}", s.code().unwrap_or(-1), clip(&err)),
            },
            Err(e) => State::Failed {
                reason: format!("等子进程失败: {e}"),
            },
        };
    });

    let id = name.clone();
    tasks.map.lock().unwrap_or_else(|e| e.into_inner()).insert(
        id.clone(),
        Handle {
            id: id.clone(),
            session_dir: dir.clone(),
            pid,
            started: Instant::now(),
            state,
        },
    );
    Ok(format!(
        "{id} started（pid {pid}）→ {}\n看进度 `task status id={id}`；收结果 `task wait id={id}`；递话 `mail to={id}`",
        dir.display()
    ))
}

/// 某个 task 的会话目录（先内存句柄，再磁盘扫描）——`/task tail` 要它。
pub(crate) fn dir_of(tasks: &Tasks, children: &Path, id: &str) -> Option<PathBuf> {
    {
        let map = tasks.map.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(h) = map.get(id) {
            return Some(h.session_dir.clone());
        }
    }
    scan(children)
        .into_iter()
        .find(|f| f.name == id)
        .map(|f| f.session_dir)
}

/// **TUI 用的入口**：`/task cancel`（无参）= 杀掉所有**还在跑**的（先判活）。
pub(crate) fn cancel_all(tasks: &Arc<Tasks>, children: &Path) -> String {
    let mut killed: Vec<String> = Vec::new();
    let live: Vec<(String, u32, Arc<Mutex<State>>)> = {
        let map = tasks.map.lock().unwrap_or_else(|e| e.into_inner());
        map.values()
            .map(|h| (h.id.clone(), h.pid, Arc::clone(&h.state)))
            .collect()
    };
    for (id, pid, state) in live {
        let finished = state.lock().unwrap_or_else(|e| e.into_inner()).finished();
        if finished {
            continue;
        }
        crate::cancel::kill_group(pid, crate::cancel::SIGKILL);
        *state.lock().unwrap_or_else(|e| e.into_inner()) = State::Cancelled;
        killed.push(id);
    }
    for f in scan(children) {
        if !f.alive() {
            continue;
        }
        crate::cancel::kill_group(f.pid, crate::cancel::SIGKILL);
        killed.push(f.name);
    }
    if killed.is_empty() {
        "没有在跑的 task".to_string()
    } else {
        format!("cancelled: {}", killed.join(", "))
    }
}

fn list(tasks: &Tasks, children: &Path) -> ToolOutput {
    ToolOutput::text(snapshot(tasks, children))
}

/// `status`：看一个 task 现在在干什么 —— **读它的会话轨迹尾巴**，不需要子 agent 配合。
fn status(task: Task, tasks: &Tasks, children: &Path) -> ToolResult {
    let Some(id) = task.id else {
        return Ok(ToolOutput::failure("status 需要 id"));
    };
    match detail(tasks, children, &id) {
        Some(text) => Ok(ToolOutput::text(text)),
        None => Ok(ToolOutput::failure(format!("没有这个 task: {id}"))),
    }
}

/// 从 `<会话目录>/session.jsonl` 里读“最近在干什么”：最后一条 assistant 的工具调用 + 它说的话。
///
/// 这是**被动观测**（读它的轨迹），所以不需要子 agent 配合、也不会打扰它。
/// 想让 task **主动上报**更结构化的进度（阶段 / 计数），让它自己调 `board put status.<id> …`
/// —— 那需要 spawn 时把 `board` 放进 `--tools`。
fn progress_of(dir: &Path) -> String {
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

async fn wait(task: Task, tasks: &Arc<Tasks>, children: &Path) -> ToolResult {
    let Some(id) = task.id else {
        return Ok(ToolOutput::failure("wait 需要 id"));
    };
    // 默认**不限时**：task 本来就该是长活，拦一个莫名其妙的 10 分钟只会逼人重跑。
    let secs = task.timeout_seconds.unwrap_or(0);
    let deadline = if secs == 0 {
        None
    } else {
        Some(Instant::now() + Duration::from_secs(secs))
    };

    // 句柄在手上：等它的 state 变 finished。
    let live_state = {
        let map = tasks.map.lock().unwrap_or_else(|e| e.into_inner());
        map.get(&id).map(|h| Arc::clone(&h.state))
    };
    if let Some(state) = live_state {
        loop {
            let current = state.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if current.finished() {
                return Ok(render(&id, &current));
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return Ok(still_running(&id, secs));
            }
            tokio::time::sleep(POLL).await;
        }
    }

    // 恢复路径（父重启过）：句柄没了 → 看**租约**；租约没了就从轨迹取结果。
    let Some(f) = scan(children).into_iter().find(|f| f.name == id) else {
        return Ok(ToolOutput::failure(format!("没有这个 task: {id}")));
    };
    loop {
        if !f.alive() {
            return Ok(match result_of(&f.session_dir) {
                Some((answer, usage)) => ToolOutput::text(format!(
                    "{id} done（从磁盘恢复）\n\n{answer}\n\nusage: {}",
                    usage_line(&usage)
                )),
                None => ToolOutput::failure(format!(
                    "{id} 已经结束（.running 没人持锁），但轨迹里没有 assistant 回复"
                )),
            });
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Ok(still_running(&id, secs));
        }
        tokio::time::sleep(POLL).await;
    }
}

fn still_running(id: &str, secs: u64) -> ToolOutput {
    ToolOutput::text(format!(
        "{id} 还在跑（等满 {secs}s）：先用 task list 看，稍后再 wait"
    ))
    .with_status(Status::Success)
}

fn cancel(task: Task, tasks: &Arc<Tasks>, children: &Path) -> ToolResult {
    let Some(id) = task.id else {
        return Ok(ToolOutput::failure("cancel 需要 id"));
    };
    let live = {
        let map = tasks.map.lock().unwrap_or_else(|e| e.into_inner());
        map.get(&id).map(|h| (h.pid, Arc::clone(&h.state)))
    };
    if let Some((pid, state)) = live {
        crate::cancel::kill_group(pid, crate::cancel::SIGKILL);
        *state.lock().unwrap_or_else(|e| e.into_inner()) = State::Cancelled;
        return Ok(ToolOutput::text(format!("{id} cancelled（pid {pid}）")));
    }
    let Some(f) = scan(children).into_iter().find(|f| f.name == id) else {
        return Ok(ToolOutput::failure(format!("没有这个 task: {id}")));
    };
    // **先判活再杀**：pid 会被系统复用，杀掉一个无辜进程比"没杀成"糟得多。
    if !f.alive() {
        return Ok(ToolOutput::text(format!(
            "{id} 已经结束了（.running 没人持锁）：没有可杀的进程"
        )));
    }
    crate::cancel::kill_group(f.pid, crate::cancel::SIGKILL);
    Ok(ToolOutput::text(format!(
        "{id} cancelled（pid {}，从磁盘恢复）",
        f.pid
    )))
}

fn render(id: &str, state: &State) -> ToolOutput {
    match state {
        State::Done { answer, usage } => ToolOutput::text(format!(
            "{id} done\n\n{answer}\n\nusage: {}",
            usage_line(usage)
        )),
        State::Failed { reason } => ToolOutput::failure(format!("{id} failed: {reason}")),
        State::Cancelled => {
            ToolOutput::text(format!("{id} cancelled")).with_status(Status::Cancelled)
        }
        State::Running => ToolOutput::text(format!("{id} running")),
    }
}

/// 读一个管道到 EOF（`None` = 没开这个管道）。
async fn drain<R: tokio::io::AsyncRead + Unpin>(reader: Option<R>) -> String {
    let Some(mut reader) = reader else {
        return String::new();
    };
    use tokio::io::AsyncReadExt;
    let mut buf = Vec::new();
    // 上限：`--mode json` 只有一行，stderr 才可能啰嗦；1 MiB 足够且防爆内存。
    let _ = (&mut reader).take(1024 * 1024).read_to_end(&mut buf).await;
    String::from_utf8_lossy(&buf).into_owned()
}

/// `--mode json` 的那一行 → `(answer, usage)`。
fn parse_answer(out: &str) -> Option<(String, Value)> {
    let line = out.lines().rev().find(|l| !l.trim().is_empty())?;
    let v: Value = serde_json::from_str(line).ok()?;
    let answer = v.get("answer")?.as_str()?.to_string();
    Some((answer, v.get("usage").cloned().unwrap_or(Value::Null)))
}

/// 正文裁剪（错误信息不该把整段 stdout 塞进上下文）。
fn clip(text: &str) -> String {
    const MAX: usize = 500;
    if text.chars().count() <= MAX {
        return text.to_string();
    }
    let mut out: String = text.chars().take(MAX).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn tmp(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("pie-task-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    /// 用 shell 脚本冒充 `pie`（`--mode json` 只输出一行）。
    fn fake_pie(dir: &Path, body: &str) -> String {
        let path = dir.join("pie");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        path.display().to_string()
    }

    fn ctx(dir: &Path) -> Ctx {
        let mut c = Ctx::default();
        c.session.cwd = dir.to_path_buf();
        c.session_dir = Some(dir.join("session"));
        c
    }

    fn spawn_task(pie: &str, name: &str) -> Task {
        Task {
            action: "spawn".into(),
            prompt: Some("干活".into()),
            name: Some(name.into()),
            tools: None,
            workspace: None,
            id: None,
            timeout_seconds: None,
            _pie: Some(pie.to_string()),
            _children: None,
        }
    }

    /// 一个 task 的默认参数（测试里只改需要的那几个字段）。
    fn base_task(action: &str) -> Task {
        Task {
            action: action.into(),
            prompt: None,
            name: None,
            tools: None,
            workspace: None,
            id: None,
            timeout_seconds: None,
            _pie: None,
            _children: None,
        }
    }

    /// 手写一个"子会话目录"：`custom{runtime}`（pid）+ 一条 assistant + 空的 `.running`。
    fn fake_child(children: &Path, name: &str, pid: u32, answer: &str) {
        let d = children.join(name);
        std::fs::create_dir_all(&d).unwrap();
        let rt = serde_json::json!({
            "type": "custom", "id": "e2", "timestamp": "2026-12-05T10:00:00",
            "custom_type": "runtime",
            "data": {"pid": pid, "started": 1_700_000_000_000u64}
        });
        let msg = serde_json::json!({
            "type": "message", "id": "e3",
            "message": {"role": "assistant", "content": answer, "usage": {"calls": 2}}
        });
        std::fs::write(d.join(crate::entry::FILE), format!("{rt}\n{msg}\n")).unwrap();
        std::fs::write(d.join(".running"), "").unwrap();
    }

    /// **父进程重启过**：内存槽是空的，四个 action 都得能从 `children/*/` 恢复。
    #[tokio::test]
    async fn recovers_tasks_from_disk_after_a_parent_restart() {
        let dir = tmp("recover");
        let children = dir.join("children");
        fake_child(&children, "t-1", 999_999, "做完了");
        let c = ctx(&dir);
        let kids = children.display().to_string();

        // list：看到它（ended + 从磁盘恢复）
        let mut t = base_task("list");
        t._children = Some(kids.clone());
        let out = t.call(c.clone()).await.unwrap();
        assert!(out.body.content.contains("t-1"), "{}", out.body.content);
        assert!(out.body.content.contains("ended"), "{}", out.body.content);
        assert!(out.body.content.contains("disk"), "{}", out.body.content);

        // status：轨迹尾巴
        let mut t = base_task("status");
        t.id = Some("t-1".into());
        t._children = Some(kids.clone());
        let out = t.call(c.clone()).await.unwrap();
        assert!(out.body.content.contains("做完了"), "{}", out.body.content);

        // wait：租约没人持 → 立刻 done，答案来自轨迹（不依赖父的管道）
        let mut t = base_task("wait");
        t.id = Some("t-1".into());
        t._children = Some(kids.clone());
        let out = t.call(c.clone()).await.unwrap();
        assert!(out.body.content.contains("done"), "{}", out.body.content);
        assert!(out.body.content.contains("做完了"), "{}", out.body.content);
        assert!(out.body.content.contains("2 calls"), "{}", out.body.content);

        // cancel：已结束 → 不杀任何东西
        let mut t = base_task("cancel");
        t.id = Some("t-1".into());
        t._children = Some(kids);
        let out = t.call(c).await.unwrap();
        assert!(
            out.body.content.contains("已经结束"),
            "{}",
            out.body.content
        );
    }

    /// spawn 传给子进程的 argv 形状：任务描述是**位置参数**（`pie [TASK]...`），**没有** `-p`。
    ///
    /// （这个 bug 溜过一次：假 pie 不校验参数，所以整条链路"看起来能跑"。）
    #[tokio::test]
    async fn spawn_passes_the_prompt_as_a_positional_arg() {
        let dir = tmp("argv");
        let argv_file = dir.join("argv.txt");
        // 假 pie：把 argv 写成文件（stdout 是 `--mode json` 的通道，不能混）。
        let pie = fake_pie(
            &dir,
            &format!("printf '%s\\n' \"$@\" > {}", argv_file.display()),
        );
        let c = ctx(&dir);
        spawn_task(&pie, "argv").call(c.clone()).await.unwrap();

        for _ in 0..200 {
            if argv_file.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let argv = std::fs::read_to_string(&argv_file).unwrap_or_default();
        assert!(!argv.lines().any(|l| l == "-p"), "不该有 `-p`：{argv}");
        assert!(
            argv.lines().any(|l| l == "干活"),
            "prompt 该是位置参数：{argv}"
        );
        assert!(argv.lines().any(|l| l == "-s"), "该有 `-s <目录>`：{argv}");
        assert!(
            argv.lines().any(|l| l == "--mode"),
            "该有 `--mode json`：{argv}"
        );
    }

    /// 租约被持有 = 还在跑（判活只看 `.running` 的锁，不看 pid）。
    #[tokio::test]
    async fn a_held_lease_means_the_task_is_still_running() {
        let dir = tmp("recover-alive");
        let children = dir.join("children");
        fake_child(&children, "t-2", 999_999, "…");
        // 模拟“子进程还活着”：另一个句柄持独占锁
        let lease = std::fs::OpenOptions::new()
            .write(true)
            .open(children.join("t-2").join(".running"))
            .unwrap();
        lease.lock().unwrap();

        let mut t = base_task("list");
        t._children = Some(children.display().to_string());
        let out = t.call(ctx(&dir)).await.unwrap();
        assert!(out.body.content.contains("running"), "{}", out.body.content);
        drop(lease);

        // 锁释放之后 → ended
        let mut t = base_task("list");
        t._children = Some(children.display().to_string());
        let out = t.call(ctx(&dir)).await.unwrap();
        assert!(out.body.content.contains("ended"), "{}", out.body.content);
    }

    /// 同名 spawn 直接报错（覆盖句柄 = 前一个进程变孤儿，`wait` 还会打到错的那个上）。
    #[tokio::test]
    async fn spawn_refuses_a_duplicate_name() {
        let dir = tmp("dup-name");
        let pie = fake_pie(&dir, "sleep 5");
        let c = ctx(&dir);
        let mut first = spawn_task(&pie, "same");
        first.tools = None;
        first.call(c.clone()).await.unwrap();

        let second = spawn_task(&pie, "same");
        let out = second.call(c.clone()).await.unwrap();
        assert_eq!(out.status, Status::Failed);
        assert!(
            out.body.content.contains("已经有个叫 same"),
            "{}",
            out.body.content
        );

        // 收尾
        let mut k = base_task("cancel");
        k.id = Some("same".into());
        let _ = k.call(c).await;
    }

    #[tokio::test]
    async fn spawn_wait_and_list_round_trip() {
        let dir = tmp("spawn");
        let pie = fake_pie(
            &dir,
            r#"echo '{"answer":"做完了","session":"x","turns":1,"usage":{"calls":1}}'"#,
        );
        let c = ctx(&dir);

        let out = spawn_task(&pie, "t-1").call(c.clone()).await.unwrap();
        assert_eq!(out.status, Status::Success);
        assert!(
            out.body.content.contains("t-1 started"),
            "{}",
            out.body.content
        );

        let wait = Task {
            action: "wait".into(),
            prompt: None,
            name: None,
            tools: None,
            workspace: None,
            id: Some("t-1".into()),
            timeout_seconds: Some(10),
            _pie: None,
            _children: None,
        }
        .call(c.clone())
        .await
        .unwrap();
        assert!(
            wait.body.content.contains("做完了"),
            "{}",
            wait.body.content
        );
        assert!(
            wait.body.content.contains("1 calls"),
            "{}",
            wait.body.content
        );

        let list = Task {
            action: "list".into(),
            prompt: None,
            name: None,
            tools: None,
            workspace: None,
            id: None,
            timeout_seconds: None,
            _pie: None,
            _children: None,
        }
        .call(c)
        .await
        .unwrap();
        assert!(list.body.content.contains("t-1"), "{}", list.body.content);
        assert!(list.body.content.contains("done"), "{}", list.body.content);
    }

    /// `status` 的实质是读它的轨迹尾巴：最后一条 assistant 的工具调用 + 它说的话。
    #[test]
    fn progress_reads_the_last_tool_call_and_text() {
        let dir = tmp("progress");
        let line = serde_json::json!({
            "type": "message",
            "message": {
                "role": "assistant",
                "content": "先跑测试",
                "tool_calls": [{
                    "function": {"name": "bash", "arguments": "{\"command\":\"pytest -q\"}"}
                }]
            }
        });
        std::fs::write(dir.join(crate::entry::FILE), format!("{line}\n")).unwrap();
        let out = progress_of(&dir);
        assert!(out.contains("bash("), "{out}");
        assert!(out.contains("先跑测试"), "{out}");

        // 没有轨迹 → 一句话说明，不报错
        let empty = tmp("progress-empty");
        assert!(progress_of(&empty).contains("还没有轨迹"));
    }

    /// `wait` 给了上限就按时返回“还在跑”（不是失败），之后 `cancel` 收尾。
    #[tokio::test]
    async fn wait_with_a_limit_reports_still_running() {
        let dir = tmp("wait-limit");
        let pie = fake_pie(&dir, "sleep 30");
        let c = ctx(&dir);
        spawn_task(&pie, "long").call(c.clone()).await.unwrap();

        let out = Task {
            action: "wait".into(),
            prompt: None,
            name: None,
            tools: None,
            workspace: None,
            id: Some("long".into()),
            timeout_seconds: Some(1),
            _pie: None,
            _children: None,
        }
        .call(c.clone())
        .await
        .unwrap();
        assert_eq!(out.status, Status::Success, "超时只是“还在跑”，不是失败");
        assert!(out.body.content.contains("还在跑"), "{}", out.body.content);

        // 收尾：别把 sleep 30 留着
        let _ = Task {
            action: "cancel".into(),
            prompt: None,
            name: None,
            tools: None,
            workspace: None,
            id: Some("long".into()),
            timeout_seconds: None,
            _pie: None,
            _children: None,
        }
        .call(c)
        .await;
    }

    #[tokio::test]
    async fn failed_child_reports_stderr_tail() {
        let dir = tmp("fail");
        let pie = fake_pie(&dir, "echo '崩了' >&2; exit 3");
        let c = ctx(&dir);
        spawn_task(&pie, "bad").call(c.clone()).await.unwrap();
        let wait = Task {
            action: "wait".into(),
            prompt: None,
            name: None,
            tools: None,
            workspace: None,
            id: Some("bad".into()),
            timeout_seconds: Some(10),
            _pie: None,
            _children: None,
        }
        .call(c)
        .await
        .unwrap();
        assert_eq!(wait.status, Status::Failed);
        assert!(wait.body.content.contains("崩了"), "{}", wait.body.content);
    }

    #[tokio::test]
    async fn wait_on_unknown_id_is_a_failure_not_a_panic() {
        let dir = tmp("unknown");
        let out = Task {
            action: "wait".into(),
            prompt: None,
            name: None,
            tools: None,
            workspace: None,
            id: Some("nope".into()),
            timeout_seconds: Some(1),
            _pie: None,
            _children: None,
        }
        .call(ctx(&dir))
        .await
        .unwrap();
        assert_eq!(out.status, Status::Failed);
        assert!(
            out.body.content.contains("没有这个 task"),
            "{}",
            out.body.content
        );
    }

    /// `cancel` 真的能杀掉一个长跑的子进程（`killpg`），状态变 cancelled。
    #[tokio::test]
    async fn cancel_kills_the_child_process_group() {
        let dir = tmp("cancel");
        let pie = fake_pie(&dir, "sleep 30");
        let c = ctx(&dir);
        spawn_task(&pie, "slow").call(c.clone()).await.unwrap();

        let out = Task {
            action: "cancel".into(),
            prompt: None,
            name: None,
            tools: None,
            workspace: None,
            id: Some("slow".into()),
            timeout_seconds: None,
            _pie: None,
            _children: None,
        }
        .call(c.clone())
        .await
        .unwrap();
        assert!(
            out.body.content.contains("cancelled"),
            "{}",
            out.body.content
        );

        let wait = Task {
            action: "wait".into(),
            prompt: None,
            name: None,
            tools: None,
            workspace: None,
            id: Some("slow".into()),
            timeout_seconds: Some(10),
            _pie: None,
            _children: None,
        }
        .call(c)
        .await
        .unwrap();
        assert_eq!(wait.status, Status::Cancelled);
    }
}
