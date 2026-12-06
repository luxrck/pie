//! `task`：派一个 **subagent**（独立的 `pie` 子进程），再用句柄管它。
//!
//! 为什么是子进程而不是同进程 fork：隔离（崩了/死循环不影响父）、能 kill、能换 `--tools`
//! 与 `-w`，而且**不需要给 `Ctx` 塞 Pie 句柄**。代价是递话只能走文件 —— 那正是
//! `mail` / `Pie::send` 跨进程那条路（`<会话目录>/inbox.jsonl` → 对方的 `drain_inbox_file`）。
//!
//! | action | 干什么 |
//! | --- | --- |
//! | `spawn` | 起一个 `pie <prompt> -s <dir> --mode json` 子进程，**立刻返回 id**（不阻塞） |
//! | `list` | 手上所有 task：状态 / 耗时 / 来源 / 任务摘要 |
//! | `status` | 读它的轨迹尾巴：最近调了什么工具、说了什么（**被动观测**，不打扰它） |
//! | `send` | 往它的 `inbox.jsonl` 递一句话（下一个回合边界变成一条 user 消息） |
//! | `wait` | 等它到“下一步”：`once` = 等退出（返回答案 + 用量）；`resident` = 等下一轮回答 |
//! | `cancel` | 杀掉它的进程组（`killpg`） |
//!
//! 两种生命周期（`mode`）：
//!
//! - `once`（默认）：跑完就退出 → `wait` 拿结果。
//! - `resident`：跑完首轮**不退出**，继续等 `inbox` 消息（`pie --resident`）。谁都能递：
//!   父 agent 的 `task send` / `mail` / 你在 TUI 里 `/task send` / 外部脚本往
//!   `<会话目录>/inbox.jsonl` 追加一行。它的**每一轮回答都落在 `session.jsonl`**，
//!   订阅方用 `/task follow`（或 tail）看；要程序化拿回复就 `send` 后 `wait`（等“下一轮回答”，
//!   默认 600s）。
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

/// 从项目的 `SYSTEM.md` 里**只抽“任务列表渲染”那一节**。
///
/// 为什么不整份用它：`SYSTEM.md` 是**项目总约定**（人设、目录、常用命令、其它规矩…），
/// 里面只有一小节跟 `/task` 有关。整份塞进渲染 prompt 既浪费 token，又容易让模型被
/// 无关的话带跑（例如“先给一句总结”会直接破坏表格）。
///
/// 认的标题（不区分大小写，`contains` 匹配）：`任务列表` / `task list` / `task view`。
/// 抽到**同级或更高级**的下一个标题为止；找不到就是 `None`（调用方用内置默认约定）。
pub(crate) fn task_view_spec(system_md: &str) -> Option<String> {
    fn heading_level(line: &str) -> Option<usize> {
        let hashes = line.chars().take_while(|c| *c == '#').count();
        (hashes > 0 && hashes <= 6 && line[hashes..].starts_with(' ')).then_some(hashes)
    }
    let lines: Vec<&str> = system_md.lines().collect();
    let start = lines.iter().position(|l| {
        heading_level(l).is_some_and(|_| {
            let lower = l.to_lowercase();
            lower.contains("任务列表") || lower.contains("task list") || lower.contains("task view")
        })
    })?;
    let level = heading_level(lines[start]).unwrap_or(2);
    let mut out: Vec<&str> = vec![lines[start]];
    for line in &lines[start + 1..] {
        if heading_level(line).is_some_and(|l| l <= level) {
            break;
        }
        out.push(line);
    }
    let text = out.join("\n").trim().to_string();
    (!text.is_empty()).then_some(text)
}

/// 轮询间隔（`wait` 用；子进程结束没有事件通知，只能轮）。
const POLL: Duration = Duration::from_millis(50);

/// 列表里任务描述列最多几个字符（`/task` 一行要装下 id / state / time / src）。
const WHAT_MAX: usize = 48;

/// 常驻 agent 的 `wait` 默认等多久（“等下一轮回答”，不是等进程死）。
///
/// 它必须**有界**：一个 idle 的常驻 agent 不会自己动，不限时就会把调用方挂到死。
const RESIDENT_WAIT_SECS: u64 = 600;

#[derive(Deserialize, JsonSchema)]
pub struct Task {
    /// `spawn` / `list` / `status` / `send` / `wait` / `cancel`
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
    /// `status` / `wait` / `cancel` / `send` 的目标 id
    #[serde(default)]
    pub id: Option<String>,
    /// `send`：要递给它的话（会变成它历史里的一条 user 消息）
    #[serde(default)]
    pub text: Option<String>,
    /// `spawn`：`once`（默认，跑完退出）/ `resident`（常驻，等 `inbox` 消息，
    /// **不会自己结束**）；看进度用 `status` / `follow`，停用 `cancel`
    #[serde(default)]
    pub mode: Option<String>,
    /// `wait` 的上限（秒）。`once`：**不给 = 一直等**；`resident`：不给 = 等 600s
    /// （它等的是“下一轮回答”，不是等进程死）。`0` = 用各自的默认值
    ///（与仓库里 `timeout_seconds` 的全局约定一致：`0` = 不限时；常驻必须有界，例外见上）。
    #[serde(default)]
    pub timeout_seconds: Option<u64>,
    /// 私有参数：`pie` 可执行文件（默认 `current_exe`）
    #[schemars(skip)]
    #[serde(default)]
    pub _pie: Option<String>,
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
    /// `once` / `resident`（决定 `wait` 能不能用）。
    mode: String,
    /// 任务描述的一行摘要 —— 列表里靠它认出"这个 subagent 是干嘛的"。
    what: String,
    /// **跑完的那一刻**（`None` = 还在跑）。
    ///
    /// 列表里的 `time` `是“一共花了多久”，不是“从开始到现在过了多久” —— 后者对已经结束的
    /// task 会一直涨（一小时前跑完的会显示 `1.0h`），那是错的。
    ended: Arc<Mutex<Option<Instant>>>,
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

/// 账本根（子会话目录 `…/children/`）：**从会话目录路径里推**，不需要任何参数、也不需要环境变量。
///
/// - 主 agent的会话目录里没有 `children` 组件 → `<会话目录>/children/`；
/// - 已经是子 agent（`<账本根>/<name>`，而账本根以 `children` 结尾）→ 找到路径里**第一个**
///   `children` 组件，把它前面的部分 + `children` 当账本根。
///
/// 于是**整棵 agent 树自然共用一个账本**（孙子的 `…/children/m01/children/x1` 也回到同一个根），
/// 而且用不着 `PIE_TASK_ROOT` 那种隐式环境变量。
///
/// 没会话目录（临时会话）才兜底 `<cwd>/.pie/tasks`。
pub(crate) fn ledger_root(session_dir: &Path) -> PathBuf {
    let mut base = PathBuf::new();
    for comp in session_dir.components() {
        if comp.as_os_str() == "children" && !base.as_os_str().is_empty() {
            return base.join("children");
        }
        base.push(comp);
    }
    session_dir.join("children")
}

/// 本会话的账本根（见 [`ledger_root`]）。
pub(crate) fn children_for(ctx: &Ctx) -> PathBuf {
    match ctx.session_dir.as_ref() {
        Some(dir) => ledger_root(dir),
        None => ctx.session.cwd.join(".pie").join("tasks"),
    }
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
    snapshot_rows(tasks, children, false, &serde_json::Map::new())
        .into_iter()
        .map(|(text, _)| text)
        .collect::<Vec<_>>()
        .join("\n")
}

/// 账本里的一行（内存句柄 ∪ 磁盘恢复出来的），**判活与耗时的唯一口径**。
///
/// 两个消费者：`snapshot_rows`（TUI/工具的文本表）和 `rows_json`（喂给模型渲染的
/// markdown 表）—— 所以判活只看 `.running` 的锁这件事只写在这里。
struct Row {
    id: String,
    state: String,
    secs: u64,
    src: &'static str,
    what: String,
}

/// 收集 [-，]`running_only` = 只留还在跑的。
fn collect(tasks: &Tasks, children: &Path, running_only: bool) -> Vec<Row> {
    let mut rows: Vec<Row> = Vec::new();
    {
        let map = tasks.map.lock().unwrap_or_else(|e| e.into_inner());
        for h in map.values() {
            let state = h.state.lock().unwrap_or_else(|e| e.into_inner()).clone();
            // 结束的用 `ended - started`（定住），在跑的才用 `now - started`
            let secs = match *h.ended.lock().unwrap_or_else(|e| e.into_inner()) {
                Some(end) => end.saturating_duration_since(h.started).as_secs(),
                None => h.started.elapsed().as_secs(),
            };
            rows.push(Row {
                id: h.id.clone(),
                state: state.label().to_string(),
                secs,
                src: "mem",
                what: one_liner(&h.what, WHAT_MAX),
            });
        }
    }
    let known: std::collections::BTreeSet<String> = rows.iter().map(|r| r.id.clone()).collect();
    for f in scan(children) {
        if known.contains(&f.name) {
            continue;
        }
        let (alive, secs) = (f.alive(), f.dur_secs());
        rows.push(Row {
            id: f.name,
            state: if alive { "running" } else { "ended" }.to_string(),
            secs,
            src: "disk",
            what: one_liner(&f.what, WHAT_MAX),
        });
    }
    if running_only {
        rows.retain(|r| r.state == "running");
    }
    rows
}

/// 给**模型渲染**用的结构化数据：一行一个 task，`status` 是它自己写在黑板上的进度。
///
/// 为什么把事实先算好再交给模型：判断“还活着吗”要拿 `.running` 的锁（`flock(1)` 在
/// macOS 上根本没有，让 guest 自己算就是错），而**排版**才是模型该干的事。
pub(crate) fn rows_json(
    tasks: &Tasks,
    children: &Path,
    running_only: bool,
    statuses: &serde_json::Map<String, Value>,
) -> Value {
    let rows: Vec<Value> = collect(tasks, children, running_only)
        .into_iter()
        .map(|r| {
            Value::Object(
                [
                    ("id".to_string(), Value::String(r.id.clone())),
                    ("state".to_string(), Value::String(r.state)),
                    ("time".to_string(), Value::String(fmt_secs(r.secs))),
                    ("task".to_string(), Value::String(one_liner(&r.what, 60))),
                    (
                        "status".to_string(),
                        statuses.get(&r.id).cloned().unwrap_or(Value::Null),
                    ),
                ]
                .into_iter()
                .collect(),
            )
        })
        .collect();
    Value::Array(rows)
}

/// 同上，但每行带**样式档**（0 plain / 1 dim / 2 accent / 3 warn / 4 error）——
/// TUI 用它把 running 那几行点亮，工具用 [`snapshot`]（纯文本）。
///
/// 五列：`id / state / time / src / what`，再加上（有的话）它自己写在黑板上的 `status`。
/// 最后一列派了七个 subagent 时，"谁在干什么"比"从哪个目录恢复的"有用得多。
///
/// `running_only` = 只列还在跑的（`/task` 用它：监控要看的是“现在在干什么”，
/// 历史进 `task list` 或 `/task all`）。
///
/// `statuses` = 黑板上的 `status.<id>`（键是 **task id**）。有人写了就多一列——
/// **这一步不依赖模型**：`/task` 的表格先给代码版（含 status），模型视图只是排版更好看。
pub(crate) fn snapshot_rows(
    tasks: &Tasks,
    children: &Path,
    running_only: bool,
    statuses: &serde_json::Map<String, Value>,
) -> Vec<(String, u8)> {
    let rows = collect(tasks, children, running_only);
    if rows.is_empty() {
        return vec![(
            if running_only {
                "（现在没有在跑的 task）".to_string()
            } else {
                "（没有 task）".to_string()
            },
            1,
        )];
    }
    let id_w = rows
        .iter()
        .map(|r| r.id.chars().count())
        .max()
        .unwrap_or(2)
        .max(2);
    // 有没有人写 status：决定要不要加那一列
    let any_status = rows.iter().any(|r| statuses.contains_key(&r.id));
    let head = if any_status {
        format!(
            "{:<id_w$}  {:<7}  {:>6}  {:<4}  {:<16}  {}",
            "id", "state", "time", "src", "status", "what"
        )
    } else {
        format!(
            "{:<id_w$}  {:<7}  {:>6}  {:<4}  {}",
            "id", "state", "time", "src", "what"
        )
    };
    let mut out: Vec<(String, u8)> = vec![(head, 1)]; // 表头 dim
    for r in rows {
        // 在跑的用 accent 点亮（其余 plain）——`/task` 面板平时是 faint 的，一眼就看见谁在跑
        let style = u8::from(r.state == "running") * 2;
        let line = if any_status {
            let st = statuses
                .get(&r.id)
                .map(compact_status)
                .unwrap_or_else(|| "—".to_string());
            format!(
                "{:<id_w$}  {:<7}  {:>6}  {:<4}  {:<16}  {}",
                r.id,
                r.state,
                fmt_secs(r.secs),
                r.src,
                st,
                r.what
            )
        } else {
            format!(
                "{:<id_w$}  {:<7}  {:>6}  {:<4}  {}",
                r.id,
                r.state,
                fmt_secs(r.secs),
                r.src,
                r.what
            )
        };
        out.push((line, style));
    }
    out
}

/// 把 `status.<id>` 的值压成一格：`{"stage":"solution","step":"2/4"}` → `solution 2/4`。
///
/// 1. 是对象就按**插入顺序**拼值（键名不进格子：列头已经说了这是 status）；
/// 2. 单个值、或者不是对象就当字符串；
/// 3. 超 16 个字符截断（终端一行放不下更多；`solution 2/4` 这种常见值要放得下）。
fn compact_status(v: &Value) -> String {
    let text = match v {
        Value::Object(map) => map
            .values()
            .map(|x| match x {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            })
            .collect::<Vec<_>>()
            .join(" "),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    if text.chars().count() > 16 {
        format!("{}…", text.chars().take(15).collect::<String>())
    } else {
        text
    }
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
        text: None,
        mode: None,
        timeout_seconds: None,
        _pie: None,
    };
    match cancel(t, tasks, children) {
        Ok(out) => out.body.content,
        Err(e) => e.0,
    }
}

/// 同上，单个 task 的详情（任务描述 + 轨迹尾巴）；找不到 → `None`。
pub(crate) fn detail(tasks: &Tasks, children: &Path, id: &str) -> Option<String> {
    let live = {
        let map = tasks.map.lock().unwrap_or_else(|e| e.into_inner());
        map.get(id).map(|h| {
            (
                h.state.lock().unwrap_or_else(|e| e.into_inner()).clone(),
                h.started.elapsed().as_secs(),
                h.session_dir.clone(),
                h.mode.clone(),
                h.what.clone(),
            )
        })
    };
    if let Some((state, secs, dir, mode, what)) = live {
        let mut out = format!(
            "{id}  {}  {}  {mode}  → {}\n",
            state.label(),
            fmt_secs(secs),
            dir.display()
        );
        if !what.trim().is_empty() {
            out.push_str(&format!("任务：{}\n", one_liner(&what, 200)));
        }
        // **已经结束的补结果**：“这个 task 怎么样了”问的就是那个答复，
        // 只给一行轨迹尾巴不够（`wait` 能给，`status` 也应能给 —— 同一份快照，不同的保证）。
        match &state {
            State::Done { answer, usage } => {
                out.push_str(&format!(
                    "\n结果：\n\n{}\n\nusage: {}",
                    clip_block(answer, &dir),
                    usage_line(usage)
                ));
            }
            State::Failed { reason } => out.push_str(&format!("\n失败：{reason}")),
            _ => out.push_str(&progress_of(&dir)),
        }
        return Some(out);
    }
    let f = scan(children).into_iter().find(|f| f.name == id)?;
    let mut out = format!(
        "{id}  {}  {}  {}  → {}  （从磁盘恢复）\n",
        if f.alive() { "running" } else { "ended" },
        fmt_secs(f.dur_secs()),
        f.mode,
        f.session_dir.display()
    );
    if !f.what.trim().is_empty() {
        out.push_str(&format!("任务：{}\n", one_liner(&f.what, 200)));
    }
    // 同上：磁盘路径下“结束”就看轨迹最后一条 assistant（那就是它的最终答复）
    match (f.alive(), result_of(&f.session_dir)) {
        (false, Some((answer, usage))) => out.push_str(&format!(
            "\n结果：\n\n{}\n\nusage: {}",
            clip_block(&answer, &f.session_dir),
            usage_line(&usage)
        )),
        _ => out.push_str(&progress_of(&f.session_dir)),
    }
    Some(out)
}

impl Tool for Task {
    async fn call(self, ctx: Ctx) -> ToolResult {
        let tasks: Arc<Tasks> = ctx.state.get_or_init(Tasks::default);
        let children = children_for(&ctx);
        match self.action.as_str() {
            "spawn" => spawn(self, &ctx, &tasks, &children).await,
            "list" => Ok(list(&tasks, &children)),
            "status" => status(self, &tasks, &children),
            "send" => send(self, &ctx, &tasks, &children),
            "wait" => wait(self, &tasks, &children).await,
            "cancel" => cancel(self, &tasks, &children),
            other => Ok(ToolOutput::failure(format!(
                "未知 action {other:?}（spawn / list / status / send / wait / cancel）"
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
    /// `once` / `resident`（老记录没这个键 → `once`）。
    mode: String,
    /// 任务描述的一行摘要（老记录没这个键 → 空）。
    what: String,
    /// 跑完的那一刻（`session.jsonl` 的 mtime；`None` = 还在跑 / 文件没了）。
    ended_ms: Option<u64>,
}

impl Found {
    /// 还活着吗？**只看租约**（`.running` 的独占锁），不看 pid（它会被人复用）。
    fn alive(&self) -> bool {
        alive(&self.session_dir)
    }

    /// **一共花了多久**（不是在跑的话就定住）。
    ///
    /// 在跑 → `now - started`；已经结束 → `mtime(session.jsonl) - started`
    ///（子进程最后一次写轨迹就是它退出的时候）。`time` 列要的是这个，
    /// 而不是“从开始到现在过了多久”——后者对一小时前跑完的 task 会显示 `1.0h`。
    fn dur_secs(&self) -> u64 {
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
fn mtime_ms(path: &Path) -> Option<u64> {
    let m = std::fs::metadata(path).ok()?.modified().ok()?;
    m.duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_millis() as u64)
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

/// `custom{runtime}` 里记的东西：子进程启动时自己写的，是恢复的唯一抓手。
struct Runtime {
    pid: u32,
    started_ms: u64,
    /// `once` / `resident`（老记录没这个键 → `once`）。
    mode: String,
    /// 任务描述（store 完整，展示时截断）。
    what: String,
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
fn one_liner(text: &str, max: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        return flat;
    }
    let head: String = flat.chars().take(max.saturating_sub(1)).collect();
    format!("{head}…")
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
fn result_of(dir: &Path) -> Option<(String, Value)> {
    let (_, answer, usage) = last_assistant(dir)?;
    Some((answer, usage))
}

/// 轨迹里最后一条 assistant：`(entry id, 正文, usage)`。
///
/// 带上 **entry id** 是因为常驻 agent 的 `wait` 需要它当基线：
/// "比调用时那一条更新" 才算它答了一轮。
fn last_assistant(dir: &Path) -> Option<(String, String, Value)> {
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
        task.mode.as_deref(),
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
    mode: Option<&str>,
    pie: Option<&str>,
    tasks: &Arc<Tasks>,
    children: &Path,
) -> Result<String, String> {
    let mode = mode.unwrap_or("once").to_string();
    if mode != "once" && mode != "resident" {
        return Err(format!("mode 只能是 once / resident（收到 {mode:?}）"));
    }
    // 自动名：账本可能是**整棵树共用**的，`task-N` 已被别的 agent 用掉就不能再落同一个目录
    let name = match name {
        Some(n) => n.to_string(),
        None => {
            let mut candidate = tasks.next_name();
            while children.join(&candidate).exists() {
                candidate = tasks.next_name();
            }
            candidate
        }
    };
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
    if mode == "resident" {
        cmd.arg("--resident");
    }
    // 让子进程自己把这几样写进它的账本（`custom{runtime}`）—— 父不写子目录。
    cmd.env("PIE_TASK_PROMPT", prompt)
        .env("PIE_TASK_MODE", &mode);
    if let Some(tools) = tools {
        cmd.env("PIE_TASK_TOOLS", tools);
    }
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
    let ended = Arc::new(Mutex::new(None));
    let ended_for_watch = Arc::clone(&ended);

    // 后台读输出 + 等退出：不读会把管道的 64 KiB 写满，子进程直接卡死。
    tokio::spawn(async move {
        let out = drain(stdout).await;
        let err = drain(stderr).await;
        let status = child.wait().await;
        // 先记结束时刻（耗时口径：`ended - started`），再改状态
        *ended_for_watch.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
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
            mode: mode.clone(),
            what: prompt.to_string(),
            ended,
            state,
        },
    );
    let hint = if mode == "resident" {
        format!(
            "常驻（等 inbox）：递话 `task send id={id} text=…` → `task wait id={id}` 等它对这一句的回复\
             （默认最多等 {RESIDENT_WAIT_SECS}s）；看轨迹 `task status id={id}`；停 `task cancel id={id}`"
        )
    } else {
        format!(
            "看进度 `task status id={id}`；收结果 `task wait id={id}`；递话 `task send id={id} text=…`"
        )
    };
    Ok(format!(
        "{id} started（pid {pid}, {mode}）→ {}\n{hint}",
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

/// `cancel_all` 要拿的一行：`(id, pid, state, ended)` —— 杀掉之后还得把**结束时刻**记下，
/// 否则 `time` 列会一直涨（它是“一共花了多久”）。
type LiveTask = (String, u32, Arc<Mutex<State>>, Arc<Mutex<Option<Instant>>>);

/// **TUI 用的入口**：`/task cancel`（无参）= 杀掉所有**还在跑**的（先判活）。
pub(crate) fn cancel_all(tasks: &Arc<Tasks>, children: &Path) -> String {
    let mut killed: Vec<String> = Vec::new();
    let live: Vec<LiveTask> = {
        let map = tasks.map.lock().unwrap_or_else(|e| e.into_inner());
        map.values()
            .map(|h| {
                (
                    h.id.clone(),
                    h.pid,
                    Arc::clone(&h.state),
                    Arc::clone(&h.ended),
                )
            })
            .collect()
    };
    for (id, pid, state, ended) in live {
        let finished = state.lock().unwrap_or_else(|e| e.into_inner()).finished();
        if finished {
            continue;
        }
        crate::cancel::kill_group(pid, crate::cancel::SIGKILL);
        *state.lock().unwrap_or_else(|e| e.into_inner()) = State::Cancelled;
        *ended.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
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

/// `send`：往目标 task 的 `inbox.jsonl` 递一句话（它在**下一个回合边界**收到，
/// 变成一条带 `source` 的 user 消息）。
fn send(task: Task, ctx: &Ctx, tasks: &Tasks, children: &Path) -> ToolResult {
    let (Some(id), Some(text)) = (task.id, task.text) else {
        return Ok(ToolOutput::failure("send 需要 id + text"));
    };
    let from = if ctx.session.id.is_empty() {
        "agent".to_string()
    } else {
        ctx.session.id.clone()
    };
    match send_to(&id, &text, &from, tasks, children) {
        Ok(text) => Ok(ToolOutput::text(text)),
        Err(e) => Ok(ToolOutput::failure(e)),
    }
}

/// **TUI 用的入口**：`/task send <id> <text>`。
pub(crate) fn send_to(
    id: &str,
    text: &str,
    from: &str,
    tasks: &Tasks,
    children: &Path,
) -> Result<String, String> {
    if text.trim().is_empty() {
        return Err("要递的话不能是空的".to_string());
    }
    let dir = dir_of(tasks, children, id).ok_or_else(|| format!("没有这个 task: {id}"))?;
    crate::inbox::deliver_to_file(&dir, from, &[crate::llm::Message::user(text)])
        .map_err(|e| e.to_string())?;
    Ok(format!("queued → {id}（下一个回合边界生效）"))
}

async fn wait(task: Task, tasks: &Arc<Tasks>, children: &Path) -> ToolResult {
    let Some(id) = task.id else {
        return Ok(ToolOutput::failure("wait 需要 id"));
    };
    // 默认**不限时**：`once` 的 task 本来就该是长活，拦一个莫名其妙的 10 分钟只会逼人重跑。
    // 常驻的 `wait` 等的是“下一轮回答”（等一次变化，不是等进程死），所以给个有界的默认值
    // ——否则一个 idle 的常驻 agent 能把调用方挂到死。
    let secs = task.timeout_seconds.unwrap_or(0);

    // 句柄在手上：`once` 等 state 变 finished；`resident` 等轨迹里冒出一条**新的** assistant。
    let live = {
        let map = tasks.map.lock().unwrap_or_else(|e| e.into_inner());
        map.get(&id)
            .map(|h| (Arc::clone(&h.state), h.mode.clone(), h.session_dir.clone()))
    };
    if let Some((state, mode, dir)) = live {
        if mode == "resident" {
            let deadline = deadline_of(secs, RESIDENT_WAIT_SECS);
            return Ok(wait_next_reply(&id, &dir, deadline, secs).await);
        }
        let deadline = deadline_of(secs, 0);
        loop {
            let current = state.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if current.finished() {
                return Ok(render(&id, &current));
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return Ok(still_running(&id, secs, Some(&dir)));
            }
            tokio::time::sleep(POLL).await;
        }
    }

    // 恢复路径（父重启过）：句柄没了 → 看**租约**；租约没了就从轨迹取结果。
    let Some(f) = scan(children).into_iter().find(|f| f.name == id) else {
        return Ok(ToolOutput::failure(format!("没有这个 task: {id}")));
    };
    if f.mode == "resident" {
        if !f.alive() {
            return Ok(ToolOutput::failure(format!(
                "{id} 是常驻 agent，但它的进程已经不在了（.running 没人持锁）"
            )));
        }
        let deadline = deadline_of(secs, RESIDENT_WAIT_SECS);
        return Ok(wait_next_reply(&id, &f.session_dir, deadline, secs).await);
    }
    let deadline = deadline_of(secs, 0);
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
            return Ok(still_running(&id, secs, Some(&f.session_dir)));
        }
        tokio::time::sleep(POLL).await;
    }
}

fn still_running(id: &str, secs: u64, dir: Option<&Path>) -> ToolOutput {
    // 带上“最近在干什么”：不然调用方还得再发一次 `status` 才能判断“继续等还是 cancel”。
    let progress = dir.map(progress_of).unwrap_or_default();
    let tail = if progress.is_empty() {
        String::new()
    } else {
        format!("\n{progress}")
    };
    ToolOutput::text(format!(
        "{id} 还在跑（等满 {secs}s）：稍后再 wait，或 task status id={id}{tail}"
    ))
    .with_status(Status::Success)
}

/// 算 deadline：`secs == 0` = “没给”→ 用 `default`（`default == 0` 则真不限时）。
fn deadline_of(secs: u64, default: u64) -> Option<Instant> {
    let secs = if secs == 0 { default } else { secs };
    (secs > 0).then(|| Instant::now() + Duration::from_secs(secs))
}

/// **常驻 agent 的 `wait`**：等它产出一条**新的** assistant（= 答了一轮）。
///
/// 基线是调用那一刻轨迹里最后一条 assistant —— 所以 `task send` 后 `wait` 拿到的就是
/// 它对这一句的回复；没新回复就等到超时（报“现在 idle”）。
async fn wait_next_reply(id: &str, dir: &Path, deadline: Option<Instant>, secs: u64) -> ToolOutput {
    let baseline = last_assistant(dir).map(|(eid, _, _)| eid);
    let secs = secs.max(1);
    loop {
        if let Some((eid, answer, usage)) = last_assistant(dir)
            && Some(&eid) != baseline.as_ref()
        {
            return ToolOutput::text(format!(
                "{id} 答了一轮\n\n{answer}\n\nusage: {}",
                usage_line(&usage)
            ));
        }
        // 进程没了 → 先说清楚，别让人以为它还会答（判活只看租约，不看 pid）
        if !alive(dir) {
            return ToolOutput::failure(format!(
                "{id} 是常驻 agent，但它的进程已经不在了（看 `task status id={id}` 拿最后的轨迹）"
            ));
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            let progress = progress_of(dir);
            return ToolOutput::text(format!(
                "{id} 现在 idle（等满 {secs}s 没有新回答）：递句话用 `task send`，看轨迹用 `task status`\n{progress}"
            ));
        }
        tokio::time::sleep(POLL).await;
    }
}

fn cancel(task: Task, tasks: &Arc<Tasks>, children: &Path) -> ToolResult {
    let Some(id) = task.id else {
        return Ok(ToolOutput::failure("cancel 需要 id"));
    };
    let live = {
        let map = tasks.map.lock().unwrap_or_else(|e| e.into_inner());
        map.get(&id)
            .map(|h| (h.pid, Arc::clone(&h.state), Arc::clone(&h.ended)))
    };
    if let Some((pid, state, ended)) = live {
        crate::cancel::kill_group(pid, crate::cancel::SIGKILL);
        *state.lock().unwrap_or_else(|e| e.into_inner()) = State::Cancelled;
        // 结束时刻要记下：`time` 列是“一共花了多久”，不记就会一直涨
        *ended.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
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

/// **派一个 subagent 把任务数据“渲染”出来**（形态由项目的 `SYSTEM.md` 定：表格 / 列表 /
/// 仪表盘 / 一行摘要都行；没有 `SYSTEM.md` 就用内置的默认表格）。
///
/// 事实（谁在跑 / 多久 / 它自己写的 `status`）由 [`rows_json`] **先算好**，模型只负责呈现：
///
/// - 判断存活要拿 `.running` 的锁，而 `flock(1)` 在 macOS 上根本不存在 —— 让 guest 自己算
///   就是错（实测：它只能猜，结果把在跑的 task 判成没在跑）；
/// - 于是这个子进程**一个工具都不给**（`--tools ""`）：它只排版。所以约定（`SYSTEM.md`）
///   得由调用方读好、当 `spec` 传进来（它自己读不了文件）。
///
/// 为什么不占本会话的回合：它是独立进程 → **主 agent 跑着的时候照样能按 `/task`**
///（那正是监控最需要的时刻）。失败 / 超时 → `None`（调用方退回上一次缓存或代码渲染）。
pub(crate) async fn render_view(
    rows: &Value,
    spec: Option<&str>,
    timeout: Duration,
) -> Option<String> {
    // 约定**优先**：有 `SYSTEM.md` 就完全听它（不限定形态）；没有才用内置的默认表格。
    let convention = match spec.map(str::trim).filter(|s| !s.is_empty()) {
        Some(spec) => spec.to_string(),
        None => "渲染成一张 markdown 表格：固定三列 `id | state | time`，后面接 `status` 里\\
                 出现过的键（顺序 stage → step → 其他）；一格 ≤ 12 字符，`status` 为 null 写 `—`。"
            .to_string(),
    };
    let prompt = format!(
        "按下面的**渲染约定**把数据呈现出来（形态由约定决定——表格、列表、分组、甚至一行摘要都行）。\n\
         --- 渲染约定（必须遵守）---\n\
         {convention}\n\
         --- 数据（已经是事实：`state` = 是否在跑，`status` = 它自己写的进度，可能为 null）---\n\
         {}\n\
         只输出渲染结果本身；不要解释、不要前后废话。**你没有任何工具，不要尝试调用工具**。",
        serde_json::to_string(rows).ok()?
    );
    let exe = std::env::current_exe().ok()?;
    let mut cmd = tokio::process::Command::new(exe);
    cmd.arg(&prompt)
        .arg("--mode")
        .arg("json")
        // 纯排版：不给任何工具
        .arg("--tools")
        .arg("")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        cmd.as_std_mut().process_group(0);
    }
    let child = cmd.spawn().ok()?;
    let pid = child.id().unwrap_or(0);
    let out = match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(Ok(out)) => out,
        _ => {
            // 超时：连进程组一起收掉
            crate::cancel::kill_group(pid, crate::cancel::SIGKILL);
            return None;
        }
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.lines().rev().find(|l| !l.trim().is_empty())?;
    let v: Value = serde_json::from_str(line).ok()?;
    let answer = v.get("answer")?.as_str()?.trim().to_string();
    // 模型有时会**把工具调用当正文吐出来**（DeepSeek 的 `<||DSML||invoke …>` 那类）：
    // 它不是表格，拿它填面板只会让人一脸问号 → 当失败（调用方退回上一次缓存或代码表）。
    if answer.contains("DSML") || answer.contains("<|") || answer.contains("invoke name=") {
        crate::log::debug(format!(
            "[task] 模型视图返回的是工具调用标记而不是表格，已丢弃：{}",
            answer.chars().take(160).collect::<String>()
        ));
        return None;
    }
    (!answer.is_empty()).then_some(answer)
}

/// 结果正文的展示上限（`status` / `/task info` 共用）：20 行 / 1200 字。
///
/// 两个消费者都要它：工具怕把上下文撑爆，TUI 面板怕长回答把屏幕（和消息流）顶飞。
fn clip_block(text: &str, dir: &Path) -> String {
    const MAX_CHARS: usize = 1200;
    const MAX_LINES: usize = 20;
    let total_lines = text.lines().count();
    let total_chars = text.chars().count();
    let mut out: String = text.lines().take(MAX_LINES).collect::<Vec<_>>().join("\n");
    if out.chars().count() > MAX_CHARS {
        out = out.chars().take(MAX_CHARS).collect();
    }
    if total_lines > MAX_LINES || total_chars > out.chars().count() {
        out.push_str(&format!(
            "\n…（已截断：全文 {total_lines} 行 / {total_chars} 字；原文在 {}）",
            dir.join(crate::entry::FILE).display()
        ));
    }
    out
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
        // 子会话目录 = `<session_dir>/children`，所以这里直接指到 dir
        c.session_dir = Some(dir.to_path_buf());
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
            text: None,
            mode: None,
            _pie: Some(pie.to_string()),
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
            text: None,
            mode: None,
            _pie: None,
        }
    }

    /// 手写一个"子会话目录"：`custom{runtime}`（pid）+ 一条 assistant + 空的 `.running`。
    fn fake_child(children: &Path, name: &str, pid: u32, answer: &str) {
        fake_child_mode(children, name, pid, answer, "once");
    }

    /// 同上，`mode` 可指定（`resident` 用来测 `wait` 的拒绝）。
    fn fake_child_mode(children: &Path, name: &str, pid: u32, answer: &str, mode: &str) {
        fake_child_full(children, name, pid, answer, mode, "干活");
    }

    /// 同上，连 `prompt`（列表里那列 `what` 的来源）也指定。
    fn fake_child_full(
        children: &Path,
        name: &str,
        pid: u32,
        answer: &str,
        mode: &str,
        prompt: &str,
    ) {
        let d = children.join(name);
        std::fs::create_dir_all(&d).unwrap();
        let rt = serde_json::json!({
            "type": "custom", "id": "e2", "timestamp": "2026-12-05T10:00:00",
            "custom_type": "runtime",
            "data": {"pid": pid, "started": 1_700_000_000_000u64, "mode": mode, "prompt": prompt}
        });
        let msg = serde_json::json!({
            "type": "message", "id": "e3",
            "message": {"role": "assistant", "content": answer, "usage": {"calls": 2}}
        });
        std::fs::write(d.join(crate::entry::FILE), format!("{rt}\n{msg}\n")).unwrap();
        std::fs::write(d.join(".running"), "").unwrap();
    }

    /// 代码兜底也要带 `status` 列（它自己写黑板上的进度）——`/task` 不该依赖模型调用
    /// 才能看到“到哪一步了”。
    #[tokio::test]
    async fn snapshot_shows_the_status_column_when_present() {
        let dir = tmp("status-col");
        let children = dir.join("children");
        fake_child(&children, "t-1", 999_999, "…");
        fake_child(&children, "t-2", 999_998, "…");

        let mut statuses = serde_json::Map::new();
        statuses.insert(
            "t-1".into(),
            serde_json::json!({"stage": "solution", "step": "2/4"}),
        );

        let rows: Vec<String> = snapshot_rows(&Tasks::default(), &children, false, &statuses)
            .into_iter()
            .map(|(t, _)| t)
            .collect();
        let body = rows.join("\n");
        assert!(body.contains("status"), "表头该有 status 列：{body}");
        assert!(body.contains("solution 2/4"), "值压成一格：{body}");
        assert!(body.contains('—'), "没写 status 的那行给 —：{body}");

        // 谁都没写 → 不加那一列（表不该为了空列变宽）
        let rows = snapshot_rows(&Tasks::default(), &children, false, &Default::default());
        assert!(
            !rows.iter().any(|(t, _)| t.contains("status")),
            "没人写 status 时不该有那一列"
        );
    }

    /// `time` 列是「**一共花了多久**」，不是「从开始到现在过了多久」。
    ///
    /// 已结束的 task 要定住（`ended - started`），否则一小时前跑完的会显示 `1.0h`。
    /// 磁盘恢复路径的“结束时刻”取 `session.jsonl` 的 mtime（子进程最后一次写轨迹≈退出）。
    #[tokio::test]
    async fn duration_freezes_for_finished_tasks() {
        let dir = tmp("dur");
        let children = dir.join("children");
        let d = children.join("t-1");
        std::fs::create_dir_all(&d).unwrap();
        let now = crate::config::now().as_millis() as u64;
        let started = now.saturating_sub(300_000); // 5 分钟前开始
        let rt = serde_json::json!({
            "type": "custom", "id": "e1", "timestamp": "2026-12-05T10:00:00",
            "custom_type": "runtime",
            "data": {"pid": 999_999, "started": started, "mode": "once"}
        });
        let trace = d.join(crate::entry::FILE);
        std::fs::write(&trace, format!("{rt}\n")).unwrap();
        std::fs::write(d.join(".running"), "").unwrap(); // 有文件但没人持锁 = 已结束

        // 结束时刻 = 4 分钟前 → 一共跑了 1 分钟
        let ended = std::time::UNIX_EPOCH + Duration::from_millis(now.saturating_sub(240_000));
        std::fs::File::options()
            .write(true)
            .open(&trace)
            .unwrap()
            .set_modified(ended)
            .unwrap();

        let mut t = base_task("list");
        let out = t.call(ctx(&dir)).await.unwrap();
        let body = &out.body.content;
        assert!(body.contains("1m"), "该显示一共跑了 1 分钟：{body}");
        assert!(!body.contains("5m"), "不该是“从开始到现在”：{body}");
    }

    /// 列表最后一列是**任务摘要**：派了七个 subagent 时，"谁在干什么"比"从哪个目录恢复的"
    /// 有用得多。多行 prompt 压成一行（否则表格就被撑断了）。
    #[tokio::test]
    async fn list_shows_the_prompt_summary() {
        let dir = tmp("what");
        let children = dir.join("children");
        fake_child_full(
            &children,
            "t-1",
            999_999,
            "…",
            "once",
            "把 t-0013 的测试补边界\n第二行不该换行",
        );
        let mut t = base_task("list");
        let out = t.call(ctx(&dir)).await.unwrap();
        let body = &out.body.content;
        assert!(
            body.contains("把 t-0013 的测试补边界 第二行不该换行"),
            "{body}"
        );
        assert!(body.contains("what"), "表头该有 what 列：{body}");
    }

    /// 超长 prompt 在列表里被截到一列宽（末尾 `…`）——不能把整行撑爆。
    #[test]
    /// 从 `SYSTEM.md` 里**只抽那一节**：不是整份文件，也不能把后面同级的节一起吞进来。
    #[test]
    fn task_view_spec_takes_only_the_render_section() {
        let md = "# 项目总则\n\n你是 pie…\n\n## 渲染任务列表\n\n用分组列表，不要表格。\n超过 8 条压成一行。\n\n### 例外\n\n空列表写（没有在跑的）。\n\n## 其它规矩\n\n提交信息用中文。\n";
        let got = task_view_spec(md).expect("该抽到那一节");
        assert!(got.starts_with("## 渲染任务列表"), "{got}");
        assert!(got.contains("用分组列表"), "{got}");
        assert!(got.contains("### 例外"), "子节该跟着走：{got}");
        assert!(!got.contains("提交信息"), "不能把后面同级的节吞进来：{got}");
        assert!(!got.contains("你是 pie"), "前面的内容不该混进来：{got}");

        // 英文标题也认
        let en = "## Task list\nUse a table.\n";
        assert_eq!(
            task_view_spec(en).as_deref(),
            Some("## Task list\nUse a table.")
        );

        // 没这一节 → None（调用方用内置默认）
        assert!(task_view_spec("# 只有别的\n随便写点。").is_none());
    }

    fn one_liner_truncates_on_char_boundaries() {
        assert_eq!(one_liner("a\n b\t c", 40), "a b c");
        let long = "整理".repeat(30);
        let got = one_liner(&long, 8);
        assert_eq!(got.chars().count(), 8);
        assert!(got.ends_with('…'), "{got}");
    }

    /// **父进程重启过**：内存槽是空的，四个 action 都得能从 `children/*/` 恢复。
    #[tokio::test]
    async fn recovers_tasks_from_disk_after_a_parent_restart() {
        let dir = tmp("recover");
        let children = dir.join("children");
        fake_child(&children, "t-1", 999_999, "做完了");
        let c = ctx(&dir);

        // list：看到它（ended + 从磁盘恢复）
        let mut t = base_task("list");
        let out = t.call(c.clone()).await.unwrap();
        assert!(out.body.content.contains("t-1"), "{}", out.body.content);
        assert!(out.body.content.contains("ended"), "{}", out.body.content);
        assert!(out.body.content.contains("disk"), "{}", out.body.content);

        // status：轨迹尾巴
        let mut t = base_task("status");
        t.id = Some("t-1".into());
        let out = t.call(c.clone()).await.unwrap();
        assert!(out.body.content.contains("做完了"), "{}", out.body.content);

        // wait：租约没人持 → 立刻 done，答案来自轨迹（不依赖父的管道）
        let mut t = base_task("wait");
        t.id = Some("t-1".into());
        let out = t.call(c.clone()).await.unwrap();
        assert!(out.body.content.contains("done"), "{}", out.body.content);
        assert!(out.body.content.contains("做完了"), "{}", out.body.content);
        assert!(out.body.content.contains("2 calls"), "{}", out.body.content);

        // cancel：已结束 → 不杀任何东西
        let mut t = base_task("cancel");
        t.id = Some("t-1".into());
        let out = t.call(c).await.unwrap();
        assert!(
            out.body.content.contains("已经结束"),
            "{}",
            out.body.content
        );
    }

    /// **账本根从会话目录路径里推**：主 agent → `<会话目录>/children`；
    /// 已经是子 agent（目录里带 `children` 组件）→ 回到那个 `children`（孙子也回同一个）。
    #[test]
    fn ledger_root_is_derived_from_the_session_path() {
        let s = Path::new("/w/sessions/chat-1");
        assert_eq!(ledger_root(s), Path::new("/w/sessions/chat-1/children"));

        // 子 agent：`<账本根>/<name>`
        let child = Path::new("/w/sessions/chat-1/children/m01");
        assert_eq!(ledger_root(child), Path::new("/w/sessions/chat-1/children"));

        // 孙子的孙子：回到同一个根（整棵树共用一份账本）
        let deep = Path::new("/w/sessions/chat-1/children/m01/children/x1");
        assert_eq!(ledger_root(deep), Path::new("/w/sessions/chat-1/children"));

        // 相对路径也不炸
        assert_eq!(ledger_root(Path::new("s")), Path::new("s/children"));
    }

    /// 共用账本时，自动名 `task-N` 撞到别人用过的目录就继续往后找（不能两条挤一个目录）。
    #[tokio::test]
    async fn auto_names_skip_dirs_taken_by_someone_else() {
        let dir = tmp("argv-shared");
        let argv_file = dir.join("argv.txt");
        let pie = fake_pie(
            &dir,
            &format!("printf '%s\\n' \"$@\" > {}", argv_file.display()),
        );
        let c = ctx(&dir);
        // 提前占掉 task-1 / task-2（模拟“别的 agent 已经用过”）
        for n in ["task-1", "task-2"] {
            std::fs::create_dir_all(children_for(&c).join(n)).unwrap();
        }
        let mut t = spawn_task(&pie, "ignored");
        t.name = None; // 要自动名
        let out = t.call(c).await.unwrap();
        assert!(
            out.body.content.contains("task-3"),
            "该跳到 task-3：{}",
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

    /// `mode=resident` 时命令里多一个 `--resident`。
    #[tokio::test]
    async fn resident_mode_adds_the_flag() {
        let dir = tmp("argv-resident");
        let argv_file = dir.join("argv.txt");
        let pie = fake_pie(
            &dir,
            &format!("printf '%s\\n' \"$@\" > {}", argv_file.display()),
        );
        let c = ctx(&dir);
        let mut t = spawn_task(&pie, "res");
        t.mode = Some("resident".into());
        t.call(c).await.unwrap();
        for _ in 0..200 {
            if argv_file.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let argv = std::fs::read_to_string(&argv_file).unwrap_or_default();
        assert!(argv.lines().any(|l| l == "--resident"), "{argv}");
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
        let out = t.call(ctx(&dir)).await.unwrap();
        assert!(out.body.content.contains("running"), "{}", out.body.content);
        drop(lease);

        // 锁释放之后 → ended
        let mut t = base_task("list");
        let out = t.call(ctx(&dir)).await.unwrap();
        assert!(out.body.content.contains("ended"), "{}", out.body.content);
    }

    /// **常驻 agent 的 `wait` = 等“下一轮回答”**（不是等进程死）：`task send` 之后调它，
    /// 拿到的是它对这一句的回复。基线是调用那一刻轨迹里最后一条 assistant。
    #[tokio::test]
    async fn wait_on_a_resident_returns_the_next_reply() {
        let dir = tmp("resident-next");
        let children = dir.join("children");
        fake_child_mode(&children, "r-1", 999_999, "旧回答", "resident");
        let child_dir = children.join("r-1");
        // 持住租约 = 进程还活着（判活只看锁）
        let lease = std::fs::File::create(child_dir.join(".running")).unwrap();
        lease.lock().unwrap();

        // 100ms 后它“答了一轮”
        let trace = child_dir.join(crate::entry::FILE);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let line = serde_json::json!({
                "type": "message", "id": "e4",
                "message": {"role": "assistant", "content": "新回答", "usage": {"calls": 3}}
            });
            use std::io::Write as _;
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&trace)
                .unwrap();
            writeln!(f, "{line}").unwrap();
        });

        let mut t = base_task("wait");
        t.id = Some("r-1".into());
        t.timeout_seconds = Some(5);
        let out = t.call(ctx(&dir)).await.unwrap();
        assert_eq!(out.status, Status::Success, "{}", out.body.content);
        assert!(out.body.content.contains("新回答"), "{}", out.body.content);
        assert!(!out.body.content.contains("旧回答"), "{}", out.body.content);
        assert!(out.body.content.contains("3 calls"), "{}", out.body.content);
    }

    /// 常驻 agent 没新回答 → 超时回“现在 idle”（带进度），**不能**挂死也不能报错。
    #[tokio::test]
    async fn wait_on_an_idle_resident_times_out_with_progress() {
        let dir = tmp("resident-idle");
        let children = dir.join("children");
        fake_child_mode(&children, "r-1", 999_999, "旧回答", "resident");
        let lease = std::fs::File::create(children.join("r-1").join(".running")).unwrap();
        lease.lock().unwrap();

        let mut t = base_task("wait");
        t.id = Some("r-1".into());
        t.timeout_seconds = Some(1);
        let out = t.call(ctx(&dir)).await.unwrap();
        assert_eq!(out.status, Status::Success, "{}", out.body.content);
        assert!(out.body.content.contains("idle"), "{}", out.body.content);
        assert!(
            out.body.content.contains("task send"),
            "{}",
            out.body.content
        );
    }

    /// `status` 对**已结束**的 task 要给出最终答复 + usage——不只是轨迹尾巴。
    /// （`wait` 能给的东西，`status` 也应该能给：同一个快照，不同的保证。）
    #[tokio::test]
    async fn status_of_a_finished_task_includes_the_answer() {
        let dir = tmp("status-answer");
        let children = dir.join("children");
        fake_child(&children, "t-1", 999_999, "最终答复");
        let mut t = base_task("status");
        t.id = Some("t-1".into());
        let out = t.call(ctx(&dir)).await.unwrap();
        assert!(out.body.content.contains("结果"), "{}", out.body.content);
        assert!(
            out.body.content.contains("最终答复"),
            "{}",
            out.body.content
        );
        assert!(out.body.content.contains("2 calls"), "{}", out.body.content);
    }

    /// 超长答复要剪：不把上下文（或 TUI 面板）撑爆，并告诉人原文在哪。
    #[test]
    fn clip_block_cuts_long_answers_and_points_at_the_file() {
        let dir = Path::new("/tmp/child");
        let short = "两行\n正文";
        assert_eq!(clip_block(short, dir), short);

        let long = "行\n".repeat(100);
        let got = clip_block(&long, dir);
        assert!(got.contains("已截断"), "{got}");
        assert!(got.contains("100 行"), "{got}");
        assert!(got.ends_with("session.jsonl）"), "{got}");
    }

    /// 常驻 agent 的进程已经不在了（租约没人持）→ 明确说清，而不是傻等。
    #[tokio::test]
    async fn wait_on_a_dead_resident_says_so() {
        let dir = tmp("resident-dead");
        let children = dir.join("children");
        fake_child_mode(&children, "r-1", 999_999, "旧回答", "resident");
        let mut t = base_task("wait");
        t.id = Some("r-1".into());
        t.timeout_seconds = Some(5);
        let out = t.call(ctx(&dir)).await.unwrap();
        assert_eq!(out.status, Status::Failed);
        assert!(
            out.body.content.contains("进程已经不在"),
            "{}",
            out.body.content
        );
    }

    /// `send`：投到目标会话的 `inbox.jsonl`（读端是那个进程的 `drain_inbox_file`）。
    #[tokio::test]
    async fn send_appends_to_the_target_inbox() {
        let dir = tmp("send");
        let children = dir.join("children");
        fake_child(&children, "t-1", 999_999, "…");
        let tasks: Arc<Tasks> = Arc::new(Tasks::default());

        let msg = send_to("t-1", "别改 tests", "lead", &tasks, &children).unwrap();
        assert!(msg.contains("queued"), "{msg}");
        let raw = std::fs::read_to_string(children.join("t-1").join("inbox.jsonl")).unwrap();
        assert!(raw.contains("别改 tests"), "{raw}");
        assert!(raw.contains("\"lead\""), "{raw}");

        // 找不到 id / 空正文：明确报错，不 panic
        assert!(send_to("nope", "x", "lead", &tasks, &children).is_err());
        assert!(send_to("t-1", "  ", "lead", &tasks, &children).is_err());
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
            text: None,
            mode: None,
            _pie: None,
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
            text: None,
            mode: None,
            _pie: None,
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
            text: None,
            mode: None,
            _pie: None,
        }
        .call(c.clone())
        .await
        .unwrap();
        assert_eq!(out.status, Status::Success, "超时只是“还在跑”，不是失败");
        assert!(out.body.content.contains("还在跑"), "{}", out.body.content);
        // 带上进度就省一次 status 往返（这里还没写出轨迹，所以提示里会提 status）
        assert!(
            out.body.content.contains("task status"),
            "{}",
            out.body.content
        );

        // 收尾：别把 sleep 30 留着
        let _ = Task {
            action: "cancel".into(),
            prompt: None,
            name: None,
            tools: None,
            workspace: None,
            id: Some("long".into()),
            timeout_seconds: None,
            text: None,
            mode: None,
            _pie: None,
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
            text: None,
            mode: None,
            _pie: None,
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
            text: None,
            mode: None,
            _pie: None,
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
            text: None,
            mode: None,
            _pie: None,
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
            text: None,
            mode: None,
            _pie: None,
        }
        .call(c)
        .await
        .unwrap();
        assert_eq!(wait.status, Status::Cancelled);
    }
}
