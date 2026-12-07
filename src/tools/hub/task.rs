//! `task`：派一个 **subagent**（独立的 `pie` 子进程），再用句柄管它。
//!
//! 为什么是子进程而不是同进程 fork：隔离（崩了/死循环不影响父）、能 kill、能换 `--tools`
//! 与 `-w`，而且**不需要给 `Ctx` 塞 Pie 句柄**。代价是递话只能走文件 —— 那正是
//! `mail` / `Pie::send` 跨进程那条路（`<会话目录>/inbox.jsonl` → 对方的 `drain_inbox_file`）。
//!
//! | action | 干什么 |
//! | --- | --- |
//! | `spawn` | 起一个 `pie <prompt> -s <dir> --mode json` 子进程，**立刻返回 id**（不阻塞） |
//! | `list` | 手上所有 task：状态 / 耗时 / 来源 / 任务摘要（含排队数与池子上限） |
//! | `status` | 读它的轨迹尾巴：最近调了什么工具、说了什么（**被动观测**，不打扰它） |
//! | `send` | 往它的 `inbox.jsonl` 递一句话（下一个回合边界变成一条 user 消息） |
//! | `wait` | 等它到“下一步”：`once` = 等退出（返回答案 + 用量）；`resident` = 等下一轮回答；**不给 `id` = 等任意一条** |
//! | `cancel` | 杀掉它的进程组（`killpg`）；还在排队的 = 出队 |
//!
//! ## 池子（`[tools.task] _max_workers`，默认 8）
//!
//! `spawn` 满了**排队**而不是失败：对调用方（多半是模型）来说，排队的代价是时间（还能取消），
//! 失败的代价是**一个回合**去参悟“我是不是该重试” —— 资源保护不该变成 prompt 里的调度逻辑。
//! `wait`（不给 id）+ 池子 = 一个最朴素的 worker pool：`spawn` N 条，然后一条条收。
//!
//! ⚠ 排队项**只在内存里**（没建目录、没花过 token）：父进程重启后不会自己起来。这是故意的 ——
//! 写进账本会留下一个“只有半个 runtime 记录”的目录，`scan()` 会把它当 ended，列表就开始骗人。
//! ⚠ 池子是**每个 agent 进程各自一份**（`Tasks` 住 `SessionState`）：子 agent 再 fan-out 不受父的
//! 上限约束。整棵树的账本仍是一个目录（`children/`），所以 `/task` 看得到别人的 task。
//! ⚠ `resident` 也占槽位（它是活进程），要 `cancel` 才让位。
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

use super::agent_def;

/// 轮询间隔（`wait` 用；子进程结束没有事件通知，只能轮）。
const POLL: Duration = Duration::from_millis(50);

/// 列表里任务描述列最多几个字符（`/task` 一行要装下 id / state / time / src）。
const WHAT_MAX: usize = 48;

/// 常驻 agent 的 `wait` 默认等多久（“等下一轮回答”，不是等进程死）。
///
/// 它必须**有界**：一个 idle 的常驻 agent 不会自己动，不限时就会把调用方挂到死。
const RESIDENT_WAIT_SECS: u64 = 600;

/// 池子上限的默认值（`[tools.task] _max_workers` 可以改）。
///
/// 8 这个数的来历：一个 subagent 就是一条模型流 + 一个子进程；再往上加，瓶颈立刻变成网关
/// 与磁盘（`odata run --parallel 70` 那次白等就是同一类错误）。
const DEFAULT_MAX_WORKERS: usize = 8;

#[derive(Deserialize, JsonSchema)]
pub struct Task {
    /// 要做什么（见 [`Action`]；schema 里是六个值之一）
    pub action: Action,
    /// `spawn`：子会话名（决定目录名，默认 `task-<序号>`）
    #[serde(default)]
    pub name: Option<String>,
    /// `spawn`：工具集（`--tools` 同一套说明，如 `"read,edit,bash"`）
    #[serde(default)]
    pub tools: Option<String>,
    /// `spawn`：工作根（`-w`），默认继承父进程
    #[serde(default)]
    pub workspace: Option<String>,
    /// `spawn`：agent **类型**（`<作用域根>/agents/<类型>.md`，见 [`super::agent_def`]）。
    /// 它的正文会**追加**到子 agent 的 system prompt（`--append-system-prompt`），
    /// frontmatter 还能覆盖任何配置键（`tools` / `model` / `memory` / `compaction` / …）。
    /// 目录：`<作用域根>/agents/`（优先）→ `<全局根>/agents/`
    #[serde(default)]
    pub agent: Option<String>,
    /// `status` / `wait` / `cancel` / `send` 的目标 id。**`wait` 不给 = 等任意一条**
    /// （哪条先到下一步就返回哪条：配合 `spawn` 的排队就是一个 worker pool）
    #[serde(default)]
    pub id: Option<String>,
    /// 给这个 subagent 的**话**（一段文本，一进一出都用它）：
    /// - `spawn`：它的**初始任务描述**（变成它自己的第一条 user 消息）；
    /// - `send`：递给**已经在跑**的会话的下一句话（在下一个 step 边界插进去）。
    #[serde(default)]
    pub text: Option<String>,
    /// `spawn`：生命周期。`once`（默认，跑完退出）/ `resident`（常驻，等 `inbox` 消息，
    /// **不会自己结束**）；看进度用 `status` / `follow`，停用 `cancel`
    #[serde(default)]
    pub mode: Option<Mode>,
    /// `wait` 的上限（秒）。`once`：**不给 = 一直等**；`resident`：不给 = 等 600s
    /// （它等的是“下一轮回答”，不是等进程死）。`0` = 用各自的默认值
    ///（与仓库里 `timeout_seconds` 的全局约定一致：`0` = 不限时；常驻必须有界，例外见上）。
    #[serde(default)]
    pub timeout_seconds: Option<u64>,
    /// 私有参数：`pie` 可执行文件（默认 `current_exe`）
    #[schemars(skip)]
    #[serde(default)]
    pub _pie: Option<String>,
    /// 私有参数：池子上限（`[tools.task] _max_workers`，默认 8）。满了**排队**，不失败
    #[schemars(skip)]
    #[serde(default)]
    pub _max_workers: Option<usize>,
}

/// `task` 的六个动作（**唯一拼写来源**）：
/// - `spawn`：起一个 subagent（立刻返回 id；池子满了排队）
/// - `list`：手上的 task（首行池子，下面 `id/state/time/src/what`）
/// - `status`：现在什么样（不阻塞；结束的附答复 + usage）
/// - `send`：递给运行中的会话一句话（下一个 step 边界生效）
/// - `wait`：等下一步（不给 id = 等任意一条）
/// - `cancel`：`killpg` 整个进程组；排队中的 = 出队
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Spawn,
    List,
    Status,
    Send,
    Wait,
    Cancel,
}

/// 生命周期：`once` 跑完退出；`resident` 不退出，等 `inbox` 消息。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    #[default]
    Once,
    Resident,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Once => "once",
            Mode::Resident => "resident",
        }
    }
}

/// `spawn` 的**已经校验过**的参数（`text` 非空、`mode` 只有两种）。
pub(crate) struct Spawn {
    pub text: String,
    pub name: Option<String>,
    pub tools: Option<String>,
    pub workspace: Option<String>,
    pub agent: Option<String>,
    /// `once` / `resident`（缺省 `once`）
    pub mode: String,
    pub pie: Option<String>,
    pub max_workers: Option<usize>,
}

/// 一次调用的**意图**：每个动作只带自己的参数，`Tool::call` 对它做穷尽 match。
///
/// 为什么要有这一层：工具的**入参**必须是一个平铺对象（`action` + 所有动作参数的并集），
/// 那是模型侧最好用的 schema；但业务代码不该在那堆 `Option` 里自己拼 —— 于是先用
/// [`TaskOp::try_from`] 把「形状 + 必填」校验掉，再交给各自的实现。
pub(crate) enum TaskOp {
    Spawn(Spawn),
    List,
    Status {
        id: String,
    },
    Send {
        id: String,
        text: String,
    },
    Wait {
        id: Option<String>,
        /// 0 = 用默认值（`once` 不限时 / `resident` 600s）
        timeout_seconds: u64,
    },
    Cancel {
        id: String,
    },
}

impl TryFrom<Task> for TaskOp {
    type Error = String;

    fn try_from(task: Task) -> Result<Self, String> {
        let Task {
            action,
            text,
            name,
            tools,
            workspace,
            agent,
            id,
            mode,
            timeout_seconds,
            _pie,
            _max_workers,
        } = task;
        let mode = mode.unwrap_or_default();
        Ok(match action {
            Action::Spawn => TaskOp::Spawn(Spawn {
                text: non_empty(text, "spawn 需要 text（任务描述）")?,
                name,
                tools,
                workspace,
                agent,
                mode: mode.as_str().to_string(),
                pie: _pie,
                max_workers: _max_workers,
            }),
            Action::List => TaskOp::List,
            Action::Status => TaskOp::Status {
                id: required(id, "status 需要 id")?,
            },
            Action::Send => TaskOp::Send {
                id: required(id, "send 需要 id")?,
                text: non_empty(text, "send 需要 text（要递的话）")?,
            },
            Action::Wait => TaskOp::Wait {
                id,
                timeout_seconds: timeout_seconds.unwrap_or(0),
            },
            Action::Cancel => TaskOp::Cancel {
                id: required(id, "cancel 需要 id")?,
            },
        })
    }
}

fn non_empty(value: Option<String>, what: &str) -> Result<String, String> {
    match value {
        Some(text) if !text.trim().is_empty() => Ok(text),
        _ => Err(what.to_string()),
    }
}

fn required(value: Option<String>, what: &str) -> Result<String, String> {
    value.ok_or_else(|| what.to_string())
}

/// 一个 task 的一生：`Queued`（池子满了）→ `Running` → 结束（成功 / 失败 / 被杀）。
#[derive(Clone, Debug)]
enum State {
    /// **还没起**：只在本进程的内存里，没有目录、没有花过 token。
    Queued,
    Running,
    Done {
        answer: String,
        usage: Value,
    },
    Failed {
        reason: String,
    },
    Cancelled,
}

impl State {
    fn label(&self) -> &'static str {
        match self {
            State::Queued => "queued",
            State::Running => "running",
            State::Done { .. } => "done",
            State::Failed { .. } => "failed",
            State::Cancelled => "cancelled",
        }
    }
    /// 结束了吗？**排队不算结束**（它还会起）—— `wait` / 槽位计数都靠这一条。
    fn finished(&self) -> bool {
        matches!(
            self,
            State::Done { .. } | State::Failed { .. } | State::Cancelled
        )
    }
    fn queued(&self) -> bool {
        matches!(self, State::Queued)
    }
}

/// 排队等着起的参数。
///
/// 为什么要单独一份：`SpawnReq` 里全是 `&str`（工具参数的生命周期），而排队项要活到
/// 槽位空出来的那一刻 —— 那时上面那个请求早就返回了。
struct Pending {
    prompt: String,
    tools: Option<String>,
    workspace: Option<String>,
    mode: String,
    pie: Option<String>,
    /// agent 类型（只用于起名与列表里认人）
    agent: Option<String>,
    /// 已经拼好的"追加 system prompt"正文（`agent` 定义正文），启动时落文件
    system: Option<String>,
    /// 已经合并好的子进程配置文本（继承父 + frontmatter 覆盖），启动时落 `config.toml`
    config: Option<String>,
}

struct Handle {
    id: String,
    session_dir: PathBuf,
    /// 在跑的 pid；**排队中是 0**（`cancel` 必须认这个 —— `killpg(0, …)` 会杀自己这一组）
    pid: u32,
    started: Instant,
    /// 入队序号：`pump` 按它 FIFO 取（不能靠 `BTreeMap` 的 id 字典序，`task-10` < `task-9`）。
    order: u64,
    /// 还在排队时非空；起来的那一刻被 `take()` 走。
    pending: Option<Pending>,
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
    /// 入队序号（`pump` 按它 FIFO；不用 id 字典序 —— `task-10` < `task-9`）。
    order: AtomicU64,
    /// 池子上限；0 = 还没定（用 [`DEFAULT_MAX_WORKERS`]）。
    max: std::sync::atomic::AtomicUsize,
    /// **正在起**的条数（`spawn` 到 `insert` 之间那一小段）：算槽位时必须算上，
    /// 否则两次并发 `pump` 会各自看到“还有位置”，一起超卖。
    starting: AtomicU64,
}

impl Tasks {
    fn next_order(&self) -> u64 {
        self.order.fetch_add(1, Ordering::Relaxed)
    }
    /// 池子上限：显式给过（配置 / 参数）就记住，之后不给也沿用。
    fn max(&self, given: Option<usize>) -> usize {
        if let Some(n) = given {
            self.max.store(n.max(1), Ordering::Relaxed);
        }
        match self.max.load(Ordering::Relaxed) {
            0 => DEFAULT_MAX_WORKERS,
            n => n,
        }
    }
    /// 占着槽位的条数 = **在跑**的句柄 + 正在起的。
    ///
    /// ⚠ 排队的不算：它们没占任何资源；若算进去，`pump` 就会得出“已经满了”，
    /// 队列永远动不了（踩过一次：w1 取消后 w2 一直坐着）。
    fn busy(&self) -> usize {
        let live = {
            let map = self.map.lock().unwrap_or_else(|e| e.into_inner());
            map.values()
                .filter(|h| {
                    let s = h.state.lock().unwrap_or_else(|e| e.into_inner());
                    !s.finished() && !s.queued()
                })
                .count()
        };
        live + self.starting.load(Ordering::Relaxed) as usize
    }
    fn queued_count(&self) -> usize {
        let map = self.map.lock().unwrap_or_else(|e| e.into_inner());
        map.values()
            .filter(|h| h.state.lock().unwrap_or_else(|e| e.into_inner()).queued())
            .count()
    }
    /// 这个名字被占着吗（在跑 / 排队）。**已结束的不算**：重跑一个失败的是常见用法。
    fn taken(&self, name: &str) -> bool {
        let map = self.map.lock().unwrap_or_else(|e| e.into_inner());
        map.get(name)
            .is_some_and(|h| !h.state.lock().unwrap_or_else(|e| e.into_inner()).finished())
    }
}

/// `spawn` 的参数（工具 / TUI / 队列共用）。
///
/// 从 8 个位置参数改成结构体，是因为「立刻起」和「排队后起」必须走**同一段**代码：
/// 参数得能存进队列（见 [`Pending`]）。
pub(crate) struct SpawnReq<'a> {
    pub prompt: &'a str,
    pub name: Option<&'a str>,
    pub tools: Option<&'a str>,
    pub workspace: Option<&'a str>,
    pub mode: Option<&'a str>,
    pub pie: Option<&'a str>,
    /// agent 类型（**只用于起名**：`<agent>-<hash>`；定义正文早就并进 `system` 了）
    pub agent: Option<&'a str>,
    /// 追加 system prompt 的正文（已合并：agent 定义正文 + 显式 `system`）；空 = 不追加
    pub system: Option<String>,
    /// 子进程的**配置文本**（父的生效配置 + agent 定义的覆盖）。`None` = 不传 `-c`，
    /// 让它自己按环境找配置（单测 / 没有会话语境的调用）。
    pub config: Option<String>,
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
            // 结束的用 `ended - started`（定住），在跑的才用 `now - started`；
            // **排队的是 0**（它一秒都没花过）
            let secs = if state.queued() {
                0
            } else {
                match *h.ended.lock().unwrap_or_else(|e| e.into_inner()) {
                    Some(end) => end.saturating_duration_since(h.started).as_secs(),
                    None => h.started.elapsed().as_secs(),
                }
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
    table_of(
        &collect(tasks, children, running_only),
        running_only,
        statuses,
    )
}

/// 排版（只吃现成的 `rows`）：**一次 `collect` 要喂两个消费者**（表 + 池子那一行），
/// 否则同样的账本扫两遍、判活探两遍 —— 两遍之间状态变了还会自相矛盾。
fn table_of(
    rows: &[Row],
    running_only: bool,
    statuses: &serde_json::Map<String, Value>,
) -> Vec<(String, u8)> {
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

/// 给状态栏用的计数：`(总, 在跑, 排队)`（内存句柄表 ∪ 磁盘恢复的）。
///
/// 每秒钟被 TUI 调一次，所以**必须便宜**：只做一次 `kill(0)` 级别的探测（`try_lock_shared`），
/// 不读轨迹。
pub(crate) fn counts(tasks: &Tasks, children: &Path) -> (usize, usize, usize) {
    let (mut total, mut running, mut queued) = (0usize, 0usize, 0usize);
    let mut seen = std::collections::BTreeSet::new();
    {
        let map = tasks.map.lock().unwrap_or_else(|e| e.into_inner());
        for h in map.values() {
            seen.insert(h.id.clone());
            total += 1;
            let state = h.state.lock().unwrap_or_else(|e| e.into_inner());
            match *state {
                State::Queued => queued += 1,
                ref s if !s.finished() => running += 1,
                _ => {}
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
    (total, running, queued)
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
    match cancel(id, tasks, children) {
        Ok(out) => out.body.content,
        Err(e) => e.0,
    }
}

/// 同上，单个 task 的详情（任务描述 + 轨迹尾巴）；找不到 → `None`。
pub(crate) fn detail(tasks: &Tasks, children: &Path, id: &str) -> Option<String> {
    let live = {
        let map = tasks.map.lock().unwrap_or_else(|e| e.into_inner());
        map.get(id).map(|h| {
            // 耗时口径与列表一致：结束的用 `ended - started`（定住），在跑的才 `now - started`
            let secs = match *h.ended.lock().unwrap_or_else(|e| e.into_inner()) {
                Some(end) => end.saturating_duration_since(h.started).as_secs(),
                None => h.started.elapsed().as_secs(),
            };
            (
                h.state.lock().unwrap_or_else(|e| e.into_inner()).clone(),
                secs,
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
            State::Queued => out.push_str("\n排队中：还没起（没有目录、没花过 token）"),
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
        // 先把「形状 + 必填」校验掉，再进各自实现：业务代码不必在 Option 堆里自己拼。
        let op = match TaskOp::try_from(self) {
            Ok(op) => op,
            Err(e) => return Ok(ToolOutput::failure(e)),
        };
        let tasks: Arc<Tasks> = ctx.state.get_or_init(Tasks::default);
        let children = children_for(&ctx);
        match op {
            TaskOp::Spawn(spawn_req) => spawn(spawn_req, &ctx, &tasks, &children).await,
            TaskOp::List => Ok(list(&tasks, &children)),
            TaskOp::Status { id } => status(&id, &tasks, &children),
            TaskOp::Send { id, text } => send(&id, &text, &ctx, &tasks, &children),
            TaskOp::Wait {
                id,
                timeout_seconds,
            } => wait(id.as_deref(), timeout_seconds, &tasks, &children).await,
            TaskOp::Cancel { id } => cancel(&id, &tasks, &children),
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

async fn spawn(req: Spawn, ctx: &Ctx, tasks: &Arc<Tasks>, children: &Path) -> ToolResult {
    let spec = ManualSpawn {
        prompt: req.text,
        agent: req.agent,
        tools: req.tools,
        name: req.name,
        mode: Some(req.mode),
        workspace: req.workspace,
        pie: req.pie,
        max_workers: req.max_workers,
    };
    match manual_spawn(&ctx.storage, ctx.config.as_deref(), tasks, children, spec) {
        Ok(text) => Ok(ToolOutput::text(text)),
        Err(e) => Ok(ToolOutput::failure(e)),
    }
}

/// 手动派一条的**全部输入**（工具与 TUI 共用）。
pub(crate) struct ManualSpawn {
    pub prompt: String,
    /// agent 类型：解析定义（正文 → system prompt；frontmatter → 配置覆盖），也决定默认名
    pub agent: Option<String>,
    pub tools: Option<String>,
    pub name: Option<String>,
    /// `once` / `resident`（缺省 `once`）
    pub mode: Option<String>,
    pub workspace: Option<String>,
    pub pie: Option<String>,
    pub max_workers: Option<usize>,
}

/// **派一条 subagent 的唯一入口**（工具的 `spawn` 与 TUI 的 `/task <text>` 都走它）：
/// 解析 agent 定义 → 拼 system prompt / 配置 → 定名字 → `enqueue`。
///
/// `config` 是**父会话的生效配置**（TUI 那条路拿不到就给 `None`，子进程自己按环境解析）。
pub(crate) fn manual_spawn(
    storage: &crate::config::Storage,
    config: Option<&crate::config::Config>,
    tasks: &Arc<Tasks>,
    children: &Path,
    spec: ManualSpawn,
) -> Result<String, String> {
    let prompt = spec.prompt;
    if prompt.trim().is_empty() {
        return Err("spawn 需要 text（任务描述）".to_string());
    }

    // `agent=<类型>`：定义住 `<作用域根>/agents/<类型>.md`（正文追加进 system prompt，
    // 其余 frontmatter 键覆盖配置）。类型不存在就**报错**，不能静默跑成一个没有角色的 agent
    // （那种错最难查）。
    let def = match spec.agent.as_deref() {
        None => None,
        Some(kind) => match agent_def::find(storage, kind) {
            agent_def::Lookup::Found(def) => Some(def),
            agent_def::Lookup::Missing {
                available,
                problems,
            } => {
                let mut message = format!("没有叫 {kind:?} 的 agent 类型");
                if available.is_empty() {
                    message += &format!(
                        "（{} 下没有 agent 定义）",
                        storage.root.join("agents").display()
                    );
                } else {
                    message += &format!("\n可选（{}）：", storage.root.join("agents").display());
                    for (name, description) in &available {
                        message += &match description.trim() {
                            "" => format!("\n  - {name}"),
                            text => format!("\n  - {name}：{text}"),
                        };
                    }
                }
                for problem in &problems {
                    message += &format!("\n⚠ {problem}");
                }
                return Err(message);
            }
        },
    };

    // 追加的 system prompt 只有一个来源：agent 定义的正文。
    let system = def
        .as_ref()
        .map(|def| def.system.trim().to_string())
        .filter(|text| !text.is_empty());

    let tools = spec
        .tools
        .or_else(|| def.as_ref().and_then(|d| d.tools.clone()));

    // **配置继承**：基础 = 父会话的生效配置（含 `-m` / `--no-memory` 这类 CLI 覆盖），
    // 再叠 agent 定义里的 `frontmatter`（任意合法配置键）。子进程用 `-c <文件>` 读它。
    let patch = def
        .as_ref()
        .map(|d| d.config.clone())
        .unwrap_or_else(toml::Table::new);
    let config_text = child_config(config, &patch)?;

    let mode = spec.mode.unwrap_or_else(|| "once".to_string());
    let req = SpawnReq {
        prompt: &prompt,
        name: spec.name.as_deref(),
        agent: spec.agent.as_deref(),
        tools: tools.as_deref(),
        workspace: spec.workspace.as_deref(),
        mode: Some(&mode),
        pie: spec.pie.as_deref(),
        system,
        config: config_text,
    };
    enqueue(req, spec.max_workers, tasks, children)
}

/// 子进程的配置文本：**父的生效配置**打底，叠上 agent 定义里的 `frontmatter`。
///
/// - 没有父配置可继承、也没有覆盖 → `None`（不传 `-c`，让它自己按环境找配置）；
/// - 合并后**先反序列化一次**：写错的键（类型不对 / 路径写错）在这里就报出来，
///   而不是等子进程启动一半才崩；
/// - 再跟“反序列化回去的生效配置”比对：对不上的键**告警**（`Config` 没有 deny_unknown_fields，
///   一个拼错的键会被静默忽略 —— 那是最难查的一类）。
fn child_config(
    base: Option<&crate::config::Config>,
    patch: &toml::Table,
) -> Result<Option<String>, String> {
    if base.is_none() && patch.is_empty() {
        return Ok(None);
    }
    let mut table = match base {
        Some(cfg) => cfg.to_table()?,
        None => toml::Table::new(),
    };
    merge(&mut table, patch);
    // ① 类型/结构校验：反序列化不过就是作者写错了
    let cfg: crate::config::Config = toml::Value::Table(table.clone())
        .try_into()
        .map_err(|e| format!("agent 定义的配置覆盖不合法：{e}"))?;
    // ② 有没有被静默忽略的键
    let effective = cfg.to_table().unwrap_or_default();
    for path in leaf_paths(patch) {
        if lookup(&effective, &path).is_none() {
            crate::log::warn(format!(
                "agent 定义里的 `{}` 不是可配置项（会被忽略）",
                path.join(".")
            ));
        }
    }
    toml::to_string(&toml::Value::Table(table))
        .map(Some)
        .map_err(|e| format!("配置转 TOML 文本失败：{e}"))
}

/// 深合并（表递归，其余覆盖）。
fn merge(base: &mut toml::Table, patch: &toml::Table) {
    for (key, value) in patch {
        match (base.get_mut(key), value) {
            (Some(toml::Value::Table(target)), toml::Value::Table(source)) => merge(target, source),
            _ => {
                base.insert(key.clone(), value.clone());
            }
        }
    }
}

/// 所有叶子路径（`[compaction] auto = false` → `["compaction", "auto"]`）。
fn leaf_paths(table: &toml::Table) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    for (key, value) in table {
        match value {
            toml::Value::Table(inner) if !inner.is_empty() => {
                for mut path in leaf_paths(inner) {
                    path.insert(0, key.clone());
                    out.push(path);
                }
            }
            _ => out.push(vec![key.clone()]),
        }
    }
    out
}

fn lookup<'a>(table: &'a toml::Table, path: &[String]) -> Option<&'a toml::Value> {
    let (head, rest) = path.split_first()?;
    let value = table.get(head)?;
    if rest.is_empty() {
        return Some(value);
    }
    value.as_table().and_then(|t| lookup(t, rest))
}

/// **派一个 subagent 的唯一入口**（工具 `spawn` 与 TUI 的 `/task <prompt>` 都走它）。
///
/// 有槽位就立刻起；满了就**排队**（`State::Queued`，只在内存里）。两种结果都是 `Ok` ——
/// 返回值里的 `started` / `queued（第 N 位）` 就是全部区别。
pub(crate) fn enqueue(
    req: SpawnReq<'_>,
    max_workers: Option<usize>,
    tasks: &Arc<Tasks>,
    children: &Path,
) -> Result<String, String> {
    let mode = req.mode.unwrap_or("once").to_string();
    if mode != "once" && mode != "resident" {
        return Err(format!("mode 只能是 once / resident（收到 {mode:?}）"));
    }
    let name = reserve_name(req.name, req.prompt, req.agent, tasks)?;
    let max = tasks.max(max_workers);
    if tasks.busy() < max {
        // **先占位再起**：工具是并发执行的（`parallel_tools` 默认开），同一批里两条 `spawn`
        // 会同时读到“还有位置”，两个都起就超卖了。`starting` 就是这个窗口里的占位。
        tasks.starting.fetch_add(1, Ordering::Relaxed);
        return spawn_now(&name, &req, tasks, children);
    }
    // 满了 → 排队。**不建目录、不花钱**：写进账本会留下半个 runtime 记录，列表就开始骗人。
    let id = name;
    let order = tasks.next_order();
    {
        let mut map = tasks.map.lock().unwrap_or_else(|e| e.into_inner());
        map.insert(
            id.clone(),
            Handle {
                id: id.clone(),
                session_dir: children.join(&id),
                pid: 0,
                started: Instant::now(),
                order,
                pending: Some(Pending {
                    prompt: req.prompt.to_string(),
                    tools: req.tools.map(str::to_string),
                    workspace: req.workspace.map(str::to_string),
                    mode: mode.clone(),
                    pie: req.pie.map(str::to_string),
                    agent: req.agent.map(str::to_string),
                    system: req.system.clone(),
                    config: req.config.clone(),
                }),
                mode: mode.clone(),
                what: req.prompt.to_string(),
                ended: Arc::new(Mutex::new(None)),
                state: Arc::new(Mutex::new(State::Queued)),
            },
        );
    }
    // 排完**再 pump 一次**：`busy()` 与插入之间可能刚好有人跑完（那一轮 pump 还没看到我），
    // 不补这一下，这条会一直坐着等下一个事件。
    pump(tasks, children);
    let (queued, pid, pos) = {
        let map = tasks.map.lock().unwrap_or_else(|e| e.into_inner());
        let (queued, pid) = match map.get(&id) {
            Some(h) => {
                // ⚠ **先把这个 state guard 放掉再数位置**：下面的 `filter` 会再锁到
                // **同一个** Mutex（它自己也在这张表里）。std 的 Mutex 不可重入 →
                // 就自己锁死自己（踩过：三条队列用例全挂在那里，tool 调用一直等到超时）
                let q = h.state.lock().unwrap_or_else(|e| e.into_inner()).queued();
                (q, h.pid)
            }
            None => (true, 0),
        };
        let pos = map
            .values()
            .filter(|o| {
                o.state.lock().unwrap_or_else(|e| e.into_inner()).queued() && o.order <= order
            })
            .count();
        (queued, pid, pos)
    };
    if !queued {
        // 刚才那个窗口里它已经被 pump 起来了
        return Ok(started_message(&id, pid, &mode, &children.join(&id), tasks));
    }
    Ok(format!(
        "{id} queued（第 {pos} 位；池子上限 {max}，现在有位置空出来就自动起）\n\
         排队项只活在本进程里：父进程重启后不会自己起来（也没花过 token）；\
         看队列 `task list`；不想等就 `task cancel id={id}`；\
         起来后 `task wait`（不给 id = 等任意一条先到下一步）就能收到它"
    ))
}

/// 名字定下来：显式给的照用；自动名跳过**已存在的目录**与**已占用的名字**（含排队项）。
fn reserve_name(
    want: Option<&str>,
    prompt: &str,
    agent: Option<&str>,
    tasks: &Tasks,
) -> Result<String, String> {
    let name = match want {
        Some(n) => n.to_string(),
        None => {
            // 默认名 = `<agent 或 task>-<prompt 的 hash 前 8 位>`：
            //   - 同一个 prompt 重跑 = 同名 → 旧会话会被归档（`archive_previous`），不污染新会话；
            //   - **不**用 `task-1` 这种序号（它既不说明干什么，也看不出是不是同一条活）。
            // 只有被“**活着**的 task”占着才加 `-2`/`-3`（已结束的同名走归档，不换名）。
            let base = default_name(prompt, agent);
            let mut candidate = base.clone();
            let mut n = 2;
            while tasks.taken(&candidate) {
                candidate = format!("{base}-{n}");
                n += 1;
            }
            candidate
        }
    };
    // 同名不能有两条**没结束的**（覆盖句柄 = 前一个进程变孤儿，`wait` 还会打到错的 task 上；
    // 排队的也一样，它的参数还在句柄里）；**已结束**的可以复用（重跑一个失败/结束的是常见用法）。
    if tasks.taken(&name) {
        return Err(format!(
            "已经有个叫 {name} 的 task 在跑（或还在排队）：换个 name，或者先 wait / cancel 它"
        ));
    }
    Ok(name)
}

/// 自动名：`<agent 或 task>-<prompt 的 hash 前 8 位>`。
pub(crate) fn default_name(prompt: &str, agent: Option<&str>) -> String {
    let prefix = agent
        .map(str::trim)
        .filter(|a| !a.is_empty())
        .unwrap_or("task");
    let hash = crate::config::hash_id(prompt.trim().as_bytes());
    format!("{prefix}-{}", &hash[..8])
}

/// 复用同名时：把**上一条（已结束）**的会话目录挪走，让新那条从干净历史开始。
///
/// 不挪的后果：`-s <目录>` 是“已存在就**载入**”，新 agent 会接着旧 agent 的历史说下去
/// —— 上下文污染、token 白花，`wait` 甚至可能读到旧答复。
///
/// 挪到 `<children>/.prev/<名字>-<戳>/`：可查（`read` / `pie -s` 都能打开），而且
/// `scan()` 不会把它当任务（那个目录里没有 `session.jsonl`）。
fn archive_previous(dir: &Path, children: &Path) -> Result<Option<PathBuf>, String> {
    if !dir.exists() {
        return Ok(None);
    }
    let name = dir
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("task")
        .to_string();
    let keep = children.join(".prev");
    std::fs::create_dir_all(&keep)
        .map_err(|e| format!("建不了归档目录 {}：{e}", keep.display()))?;
    let stamp = crate::config::fmt_local_stamp(crate::config::now().as_secs() as i64);
    let mut target = keep.join(format!("{name}-{stamp}"));
    let mut n = 1;
    while target.exists() {
        target = keep.join(format!("{name}-{stamp}-{n}"));
        n += 1;
    }
    // 挪不动就**失败**：继续下去等于悄悄接上旧历史（比报错糟得多）。
    std::fs::rename(dir, &target).map_err(|e| {
        format!(
            "同名会话目录挪不开（{} → {}）：{e}；手工挪走或换个 name",
            dir.display(),
            target.display()
        )
    })?;
    Ok(Some(target))
}

/// 写一个只给子进程看的文件（`0600`：里面是它的 system prompt，不该被别的用户读到）。
fn write_secret(path: &Path, text: &str) -> std::io::Result<()> {
    std::fs::write(path, text)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

/// **真起一条**：建目录 → spawn → 挂后台读数。**不碰 `tasks.map`**（句柄由调用方维护，
/// 「立刻起」与「从队列里起」共用这一段）。
#[allow(clippy::too_many_arguments)]
fn launch(
    id: &str,
    dir: &Path,
    req: &SpawnReq<'_>,
    mode: &str,
    state: Arc<Mutex<State>>,
    ended: Arc<Mutex<Option<Instant>>>,
    tasks: &Arc<Tasks>,
    children: &Path,
) -> Result<u32, String> {
    std::fs::create_dir_all(dir)
        .map_err(|e| format!("子会话目录建不出来 {}: {e}", dir.display()))?;
    let exe = req
        .pie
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
        .arg(req.prompt)
        .arg("-s")
        .arg(dir)
        .arg("--mode")
        .arg("json")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if mode == "resident" {
        cmd.arg("--resident");
    }
    // 让子进程自己把这几样写进它的账本（`custom{runtime}`）—— 父不写子目录。
    cmd.env("PIE_TASK_PROMPT", req.prompt)
        .env("PIE_TASK_MODE", mode);
    if let Some(tools) = req.tools {
        cmd.env("PIE_TASK_TOOLS", tools);
    }
    if let Some(tools) = req.tools {
        cmd.arg("--tools").arg(tools);
    }
    if let Some(ws) = req.workspace {
        cmd.arg("-w").arg(ws);
    }
    // 子进程配置：**继承父的生效配置**（+ agent 定义的覆盖），落成它自己的 `config.toml`，
    // 用 `-c <文件>` 交给它（数据目录仍按环境解析，不受影响）。
    if let Some(text) = req.config.as_deref().filter(|t| !t.trim().is_empty()) {
        let path = dir.join("config.toml");
        if let Err(e) = write_secret(&path, text) {
            return Err(format!("写不进 {}：{e}", path.display()));
        }
        cmd.arg("-c").arg(&path);
    }
    // 追加的 system prompt：落成文件再传（一长段多行文本走 argv 不如走文件稳，
    // 也让人能 `read` 到“这个子 agent 到底被告知了什么”）。落点是子会话目录，跟着它会话一起归档。
    if let Some(system) = req.system.as_deref().filter(|s| !s.trim().is_empty()) {
        let path = dir.join("agent-system.md");
        if let Err(e) = write_secret(&path, system) {
            return Err(format!("写不进 {}：{e}", path.display()));
        }
        cmd.arg("--append-system-prompt").arg(&path);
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
    // 起来了才敢说 Running：**先改状态再挂 watcher**，否则一个秒退的子进程
    // （watcher 先把它设成 Done）会被调用方的“Running”盖回去。
    *state.lock().unwrap_or_else(|e| e.into_inner()) = State::Running;

    let state_for_watch = Arc::clone(&state);
    let ended_for_watch = Arc::clone(&ended);
    let tasks_for_watch = Arc::clone(tasks);
    let children_for_watch = children.to_path_buf();
    // 后台读输出 + 等退出：不读会把管道的 64 KiB 写满，子进程直接卡死。
    tokio::spawn(async move {
        let out = drain(stdout).await;
        let err = drain(stderr).await;
        let status = child.wait().await;
        // 先记结束时刻（耗时口径：`ended - started`），再改状态
        *ended_for_watch.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
        {
            let mut slot = state_for_watch.lock().unwrap_or_else(|e| e.into_inner());
            if matches!(*slot, State::Cancelled) {
                // 被 cancel 了：槽位由 cancel 自己让出来（它也会 pump）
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
        } // ← 状态锁先放开再 pump（锁序是 map → state，别的路径也这么拿）
        // 空出一个槽位 → 按队列顺序起下一条
        pump(&tasks_for_watch, &children_for_watch);
    });

    let _ = id;
    Ok(pid)
}

/// 立刻起（不排队）：名字已定好，这里只做「确实能起」的检查。
fn spawn_now(
    name: &str,
    req: &SpawnReq<'_>,
    tasks: &Arc<Tasks>,
    children: &Path,
) -> Result<String, String> {
    let mode = req.mode.unwrap_or("once").to_string();
    let dir = children.join(name);
    if alive(&dir) {
        return Err(format!(
            "{} 已经有一个活着的进程（.running 被持有）：换个 name",
            dir.display()
        ));
    }
    // 同名意味着“重建这个 worker”：上一条已结束的会话要挪走，否则新那条会载入它的历史。
    let archived = archive_previous(&dir, children)?;
    let state = Arc::new(Mutex::new(State::Queued));
    let ended = Arc::new(Mutex::new(None));
    // `starting` 由**调用方**（`enqueue`）在检查槽位之前占好位，这里只负责在结束时还回去
    let pid = match launch(
        name,
        &dir,
        req,
        &mode,
        Arc::clone(&state),
        Arc::clone(&ended),
        tasks,
        children,
    ) {
        Ok(pid) => pid,
        Err(e) => {
            tasks.starting.fetch_sub(1, Ordering::Relaxed);
            return Err(e);
        }
    };
    tasks.map.lock().unwrap_or_else(|e| e.into_inner()).insert(
        name.to_string(),
        Handle {
            id: name.to_string(),
            session_dir: dir.clone(),
            pid,
            started: Instant::now(),
            order: tasks.next_order(),
            pending: None,
            mode: mode.clone(),
            what: req.prompt.to_string(),
            ended,
            state,
        },
    );
    tasks.starting.fetch_sub(1, Ordering::Relaxed);
    let mut message = started_message(name, pid, &mode, &dir, tasks);
    if let Some(path) = archived {
        message.push_str(&format!(
            "\n（上一个同名 task 的会话已归档 → {}）",
            path.display()
        ));
    }
    Ok(message)
}

fn started_message(id: &str, pid: u32, mode: &str, dir: &Path, tasks: &Tasks) -> String {
    let hint = if mode == "resident" {
        format!(
            "常驻（等 inbox）：递话 `task send id={id} text=…` → `task wait id={id}` 等它对这一句的回复\
             （默认最多等 {RESIDENT_WAIT_SECS}s）；看轨迹 `task status id={id}`；停 `task cancel id={id}`"
        )
    } else {
        format!(
            "看进度 `task status id={id}`；收结果 `task wait id={id}`（不给我 id = 等任意一条）；\
             递话 `task send id={id} text=…`"
        )
    };
    format!(
        "{id} started（pid {pid}, {mode}）→ {}\n{hint}\n池子：{}/{} 在跑，{} 条排队",
        dir.display(),
        tasks.busy(),
        tasks.max(None),
        tasks.queued_count()
    )
}

/// 有空槽就按**入队顺序**起下一条。三个地方调：一条跑完（watcher）、`cancel` 完、`spawn` 之后。
pub(crate) fn pump(tasks: &Arc<Tasks>, children: &Path) {
    loop {
        if tasks.busy() >= tasks.max(None) {
            return;
        }
        // 挑 `order` 最小的排队项。**句柄不删**：名字一直占着，别人抢不走。
        let next = {
            let map = tasks.map.lock().unwrap_or_else(|e| e.into_inner());
            map.values()
                .filter(|h| h.state.lock().unwrap_or_else(|e| e.into_inner()).queued())
                .min_by_key(|h| h.order)
                .map(|h| h.id.clone())
        };
        let Some(id) = next else {
            return;
        };
        tasks.starting.fetch_add(1, Ordering::Relaxed);
        let got = start_queued(&id, tasks, children);
        tasks.starting.fetch_sub(1, Ordering::Relaxed);
        if let Err(e) = got {
            // 起不来就标失败：留在队列里会无限重试，而且看着像“马上就起”
            let map = tasks.map.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(h) = map.get(&id) {
                *h.state.lock().unwrap_or_else(|e| e.into_inner()) = State::Failed { reason: e };
                *h.ended.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
            }
        }
    }
}

/// 把一条排队项变成真进程（参数从它自己的 `pending` 里取，名字一直没变）。
fn start_queued(id: &str, tasks: &Arc<Tasks>, children: &Path) -> Result<(), String> {
    let (pending, dir, mode, state, ended) = {
        let mut map = tasks.map.lock().unwrap_or_else(|e| e.into_inner());
        let Some(h) = map.get_mut(id) else {
            return Err(format!("{id} 不在队列里"));
        };
        let Some(p) = h.pending.take() else {
            return Err(format!("{id} 不在队列里（没有待起参数）"));
        };
        (
            p,
            h.session_dir.clone(),
            h.mode.clone(),
            Arc::clone(&h.state),
            Arc::clone(&h.ended),
        )
    };
    let req = SpawnReq {
        prompt: &pending.prompt,
        name: Some(id),
        agent: pending.agent.as_deref(),
        tools: pending.tools.as_deref(),
        workspace: pending.workspace.as_deref(),
        mode: Some(&pending.mode),
        pie: pending.pie.as_deref(),
        system: pending.system.clone(),
        config: pending.config.clone(),
    };
    let pid = launch(id, &dir, &req, &mode, state, ended, tasks, children)?;
    let mut map = tasks.map.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(h) = map.get_mut(id) {
        // pid 与计时改成“真起来”的那一刻（排队等的时间不算它花的）
        h.pid = pid;
        h.started = Instant::now();
    }
    Ok(())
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
        // **排队中的 pid 是 0**：`killpg(0, …)` 杀的是自己所在的进程组。出队就够了。
        if pid != 0 {
            crate::cancel::kill_group(pid, crate::cancel::SIGKILL);
        }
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
    // 槽位空出来了（但队列也被清空了，pump 会什么也不做）
    pump(tasks, children);
    if killed.is_empty() {
        "没有在跑的 task".to_string()
    } else {
        format!("cancelled: {}", killed.join(", "))
    }
}

fn list(tasks: &Tasks, children: &Path) -> ToolOutput {
    // 池子那一行放最前面：看列表时首先要知道的正是“还有没有位置”（不然只看到一串 id）。
    // **一次 `collect` 喂两个消费者**：扫两遍会白探一遍锁，两遍之间状态变了还会自相矛盾。
    let rows = collect(tasks, children, false);
    let body: Vec<String> = table_of(&rows, false, &serde_json::Map::new())
        .into_iter()
        .map(|(text, _)| text)
        .collect();
    ToolOutput::text(format!(
        "{}\n\n{}",
        pool_of(&rows, tasks.max(None)),
        body.join("\n")
    ))
}

/// `status`：看一个 task 现在在干什么 —— **读它的会话轨迹尾巴**，不需要子 agent 配合。
fn status(id: &str, tasks: &Tasks, children: &Path) -> ToolResult {
    match detail(tasks, children, id) {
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
fn send(id: &str, text: &str, ctx: &Ctx, tasks: &Tasks, children: &Path) -> ToolResult {
    let text = text.to_string();
    let from = if ctx.session.id.is_empty() {
        "agent".to_string()
    } else {
        ctx.session.id.clone()
    };
    match send_to(id, &text, &from, tasks, children) {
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
    // 排队中：它还没起来，现在递的话会在它的第一轮就冒出来（不像“下一轮”），所以干脆拒绝
    if let Some(mode) = tasks
        .map
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(id)
        .map(|h| h.state.lock().unwrap_or_else(|e| e.into_inner()).queued())
        && mode
    {
        return Err(format!(
            "{id} 还在排队（还没起）：等它起来再递话（`task list` 看池子）"
        ));
    }
    let dir = dir_of(tasks, children, id).ok_or_else(|| format!("没有这个 task: {id}"))?;
    // **已经结束的就别收**：`once` 跑完就退出，没有人会再读 inbox —— 收下等于石沉大海，
    // 而回执还说“下一个回合边界生效”，是把人往错的方向推。
    let finished = {
        let map = tasks.map.lock().unwrap_or_else(|e| e.into_inner());
        map.get(id)
            .map(|h| h.state.lock().unwrap_or_else(|e| e.into_inner()).finished())
    };
    if finished == Some(true) || (finished.is_none() && !alive(&dir)) {
        return Err(format!(
            "{id} 已经结束（不会再读 inbox）：要接着干就在它基础上新起一条（`spawn` + `prompt`）\
             —— 想让它长期收话就用 `mode=resident`"
        ));
    }
    crate::inbox::deliver_to_file(&dir, from, &[crate::llm::Message::user(text)])
        .map_err(|e| e.to_string())?;
    Ok(format!("queued → {id}（下一个回合边界生效）"))
}

async fn wait(id: Option<&str>, secs: u64, tasks: &Arc<Tasks>, children: &Path) -> ToolResult {
    // 默认**不限时**：`once` 的 task 本来就该是长活，拦一个莫名其妙的 10 分钟只会逼人重跑。
    // 常驻的 `wait` 等的是“下一轮回答”（等一次变化，不是等进程死），所以给个有界的默认值
    // ——否则一个 idle 的常驻 agent 能把调用方挂到死。
    let Some(id) = id else {
        // 不给 id = **等任意一条**先到下一步（配合 `spawn` 的排队就是一个 worker pool）
        return wait_any(secs, tasks, children).await;
    };

    // 句柄在手上：`once` 等 state 变 finished；`resident` 等轨迹里冒出一条**新的** assistant。
    let live = {
        let map = tasks.map.lock().unwrap_or_else(|e| e.into_inner());
        map.get(id)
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

/// 一条 task「到哪一步了」：结束与否 + 常驻 agent 的最新回答（entry id）。
#[derive(Clone)]
struct Mark {
    done: bool,
    /// 常驻 agent：最后一条 assistant 的 entry id（`once` 恒为空）。
    last: String,
}

/// `(mtime, entry id)` 缓存：常驻 agent 的「最新回答」要读整份 `session.jsonl`，
/// 而 `wait` 是 50ms 一轮 —— 文件没变就别再读。
type MarkCache = BTreeMap<String, (Option<u64>, String)>;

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
fn marks(tasks: &Tasks, children: &Path, cache: &mut MarkCache) -> BTreeMap<String, Mark> {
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

/// **`wait` 不给 id**：等**任意一条**到下一步（结束 / 常驻 agent 答了一轮），返回那一条。
///
/// 为什么需要它：`spawn` 满了会排队，而池子满了之后调用方要做的就是“收一条、放一条”；
/// 串行 `wait <id>` 会让**最慢的那条决定节奏**（快的几条白等），按波 spawn 又会浪费槽位。
///
/// 语义与 `wait <id>` 一致：`once` 等它退出、`resident` 等它答一轮；默认**不限时**
/// （给了 `timeout_seconds` 就按时返回“谁还在跑”）。
async fn wait_any(secs: u64, tasks: &Arc<Tasks>, children: &Path) -> ToolResult {
    let mut cache = MarkCache::new();
    let mut base = marks(tasks, children, &mut cache);
    if base.is_empty() {
        return Ok(ToolOutput::failure(
            "现在手上没有 task（`task spawn` 起一个，或 `/task <prompt>`）",
        ));
    }
    let deadline = deadline_of(secs, 0);
    loop {
        let now = marks(tasks, children, &mut cache);
        for (id, m) in &now {
            match base.get(id) {
                // 开局没见过的：现在结束了 = 它是在我等的时候跑完的（排队的起来了又完了也算）
                None => {
                    if m.done {
                        return Ok(any_done(id, tasks, children, None));
                    }
                    base.insert(id.clone(), m.clone());
                }
                Some(b) => {
                    if !b.done && m.done {
                        return Ok(any_done(id, tasks, children, None));
                    }
                    // 常驻 agent 答了一轮（它永远不“结束”）
                    if !m.last.is_empty() && b.last != m.last {
                        return Ok(any_done(id, tasks, children, Some("常驻 agent 答了一轮")));
                    }
                }
            }
        }
        // 基线里有、现在没了（句柄被清 / 目录被删）：也算“到下一步”，否则会傻等到超时
        if let Some(gone) = base.keys().find(|k| !now.contains_key(*k)).cloned() {
            return Ok(ToolOutput::text(format!(
                "{gone} 不见了（句柄与目录都没了）\n\n{}",
                pool_line(tasks, children)
            )));
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Ok(ToolOutput::text(format!(
                "等满 {secs}s 还没有一条到下一步：\n{}",
                snapshot(tasks, children)
            )));
        }
        tokio::time::sleep(POLL).await;
    }
}

fn any_done(id: &str, tasks: &Tasks, children: &Path, note: Option<&str>) -> ToolOutput {
    let body = detail(tasks, children, id).unwrap_or_else(|| format!("{id} 结束了"));
    let note = note.map(|n| format!("\n（{n}）")).unwrap_or_default();
    ToolOutput::text(format!("{body}{note}\n\n{}", pool_line(tasks, children)))
}

/// 一行池子快照：`池子：3/8 在跑 · 2 排队 · 共 7 条`。
fn pool_line(tasks: &Tasks, children: &Path) -> String {
    pool_of(&collect(tasks, children, false), tasks.max(None))
}

/// 池子那行（只吃现成的 `rows`：`list` 已经扫过了）。
fn pool_of(rows: &[Row], max: usize) -> String {
    let running = rows.iter().filter(|r| r.state == "running").count();
    let queued = rows.iter().filter(|r| r.state == "queued").count();
    format!(
        "池子：{running}/{max} 在跑 · {queued} 排队 · 共 {} 条",
        rows.len()
    )
}

fn cancel(id: &str, tasks: &Arc<Tasks>, children: &Path) -> ToolResult {
    let live = {
        let map = tasks.map.lock().unwrap_or_else(|e| e.into_inner());
        map.get(id)
            .map(|h| (h.pid, Arc::clone(&h.state), Arc::clone(&h.ended)))
    };
    if let Some((pid, state, ended)) = live {
        // **还在排队：pid 是 0**。`killpg(0, …)` 杀的是“我所在的进程组” —— 会把自己带走。
        if pid == 0 {
            *state.lock().unwrap_or_else(|e| e.into_inner()) = State::Cancelled;
            *ended.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
            pump(tasks, children);
            return Ok(ToolOutput::text(format!(
                "{id} 已出队（它还没起，没花过 token）"
            )));
        }
        crate::cancel::kill_group(pid, crate::cancel::SIGKILL);
        *state.lock().unwrap_or_else(|e| e.into_inner()) = State::Cancelled;
        // 结束时刻要记下：`time` 列是“一共花了多久”，不记就会一直涨
        *ended.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
        // 槽位空出来了 → 起下一条排队的
        pump(tasks, children);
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
        State::Queued => ToolOutput::text(format!("{id} queued（还没起）")),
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

/// 拼渲染 prompt：`spec`（= `[tui.task] render_prompt`）为空 → 内置默认表格；
/// 写了 `{{data}}` → 整段归作者（只做占位替换，不额外加任何话）。
///
/// 抠出来是为了能单测：真正起子进程那段只能验“话有没有说清楚”。
fn view_prompt(rows: &str, spec: Option<&str>) -> String {
    let spec = spec.map(str::trim).filter(|s| !s.is_empty());
    if let Some(spec) = spec {
        // 作者写了 `{{data}}` → 整段归作者（只做占位替换）
        if spec.contains("{{data}}") {
            return spec.replace("{{data}}", rows);
        }
        return format!(
            "按下面的**渲染约定**把数据呈现出来（形态由约定决定——表格、列表、分组、甚至一行摘要都行）。\n\
             --- 渲染约定（必须遵守）---\n\
             {spec}\n\
             --- 数据（已经是事实：`state` = 是否在跑，`status` = 它自己写的进度，可能为 null）---\n\
             {rows}\n\
             只输出渲染结果本身；不要解释、不要前后废话。**你没有任何工具，不要尝试调用工具**。"
        );
    }
    // 没给（老配置把键删了 / 显式留空）→ 用同一份内置默认（`config::DEFAULT_RENDER_PROMPT`）：
    // 一处定义，配置里的默认值和这里的 fallback 不可能漂。
    format!(
        "把下面这份数据渲染成表格。\n\
         --- 渲染约定（必须遵守）---\n\
         {}\n\
         --- 数据（已经是事实：`state` = 是否在跑，`status` = 它自己写的进度，可能为 null）---\n\
         {rows}\n\
         只输出渲染结果本身；不要解释、不要前后废话。**你没有任何工具，不要尝试调用工具**。",
        crate::config::DEFAULT_RENDER_PROMPT
    )
}

/// **派一个 subagent 把任务数据“渲染”出来**（形态由 `[tui.task] render_prompt` 定：表格 /
/// 列表 / 仪表盘 / 一行摘要都行；留空就用内置的默认表格）。
///
/// 事实（谁在跑 / 多久 / 它自己写的 `status`）由 [`rows_json`] **先算好**，模型只负责呈现：
///
/// - 判断存活要拿 `.running` 的锁，而 `flock(1)` 在 macOS 上根本不存在 —— 让 guest 自己算
///   就是错（实测：它只能猜，结果把在跑的 task 判成没在跑）；
/// - 于是这个子进程**一个工具都不给**（`--tools ""`）：它只排版。
///
/// 为什么不占本会话的回合：它是独立进程 → **主 agent 跑着的时候照样能按 `/task`**
///（那正是监控最需要的时刻）。失败 / 超时 → `None`（调用方退回上一次缓存或代码渲染）。
pub(crate) async fn render_view(
    rows: &Value,
    spec: Option<&str>,
    timeout: Duration,
) -> Option<String> {
    // 约定来自 `[tui.task] render_prompt`（可写 `{{data}}` 占位）；留空 = 内置默认表格。
    let prompt = view_prompt(&serde_json::to_string(rows).ok()?, spec);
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
        fake_exe(dir, "pie", body)
    }

    /// 同一个目录里多个假 `pie`（池子测试要“快的”和“慢的”各一个）。
    fn fake_exe(dir: &Path, name: &str, body: &str) -> String {
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        path.display().to_string()
    }

    /// 假 `pie` 把 argv 写进 `argv.txt`，**先写临时文件再 rename**：
    /// 否则测试一看到 `argv.txt` 存在就去读，而那时 shell 可能才写了一半个 —— 内容是飘的。
    fn fake_pie_argv(dir: &Path) -> (String, PathBuf) {
        let argv = dir.join("argv.txt");
        let pie = fake_pie(
            dir,
            &format!(
                "printf '%s\\n' \"$@\" > {}.tmp && mv {}.tmp {}",
                argv.display(),
                argv.display(),
                argv.display()
            ),
        );
        (pie, argv)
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
            action: Action::Spawn,
            text: Some("干活".into()),
            name: Some(name.into()),
            tools: None,
            workspace: None,
            agent: None,
            id: None,
            timeout_seconds: None,
            mode: None,
            _pie: Some(pie.to_string()),
            _max_workers: None,
        }
    }

    /// 一个 task 的默认参数（测试里只改需要的那几个字段）。
    fn base_task(action: Action) -> Task {
        Task {
            action,
            name: None,
            tools: None,
            workspace: None,
            agent: None,
            id: None,
            timeout_seconds: None,
            text: None,
            mode: None,
            _pie: None,
            _max_workers: None,
        }
    }

    #[test]
    fn dbg_schema() {
        let schema = serde_json::to_value(schemars::schema_for!(Task)).unwrap();
        println!("{}", schema["$defs"]["Action"]);
    }

    /// schema 里 `action` 必须是**六个值的枚举**（不是任意字符串）—— 这是模型侧唯一能
    /// 提前拒绝拼错的地方；同时也是 `Action` 与文档同步的守门人。
    #[test]
    fn schema_lists_the_six_actions() {
        let schema = serde_json::to_value(schemars::schema_for!(Task)).unwrap();
        let action = &schema["properties"]["action"];
        // 生产用的生成器会把 `$ref` 内联（`inline_subschemas`），这里直接跑 `schema_for!`
        // 拿到的是 `{"$ref": "#/$defs/Action"}` —— 两种形状都认。
        let node = action
            .get("enum")
            .map(|_| action)
            .or_else(|| {
                action["$ref"]
                    .as_str()
                    .and_then(|r| r.rsplit('/').next())
                    .and_then(|name| schema.get("$defs").and_then(|d| d.get(name)))
            })
            .unwrap_or_else(|| panic!("action 该是枚举：{action}"));
        let values: Vec<&str> = node["enum"]
            .as_array()
            .unwrap_or_else(|| panic!("action 该是枚举：{node}"))
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert_eq!(
            values,
            ["spawn", "list", "status", "send", "wait", "cancel"]
        );
        assert!(
            schema["required"]
                .as_array()
                .is_some_and(|r| r.iter().any(|v| v == "action")),
            "action 该是必填：{schema}"
        );
    }

    /// 每个动作只认自己的必填参数：缺了就在**进实现之前**报清楚。
    #[test]
    fn each_action_checks_its_own_required_params() {
        let cases: Vec<(Action, Task)> = vec![
            (Action::Spawn, base_task(Action::Spawn)), // 没 text
            (Action::Status, base_task(Action::Status)),
            (Action::Send, base_task(Action::Send)),
            (Action::Cancel, base_task(Action::Cancel)),
        ];
        for (action, task) in cases {
            let err = TaskOp::try_from(task).err().unwrap_or_else(|| {
                panic!("{action:?} 缺参数该报错");
            });
            assert!(err.contains("需要"), "{action:?} → {err}");
        }
        // `wait` 是唯一允许不给 id 的（= 等任意一条）
        assert!(matches!(
            TaskOp::try_from(base_task(Action::Wait)),
            Ok(TaskOp::Wait { id: None, .. })
        ));
        // `mode` 现在是枚举：拼错在**反序列化**就报（不是运行时）
        assert!(
            serde_json::from_value::<Task>(
                serde_json::json!({"action": "spawn", "mode": "resident "})
            )
            .is_err(),
            "mode 拼错该在解析阶段被拒"
        );
    }

    /// 默认名 = `<agent 或 task>-<prompt 的 hash 前 8 位>`（不再用 `task-1` 这种序号）。
    #[test]
    fn default_names_carry_the_agent_and_a_prompt_hash() {
        let a = default_name("修 cases/by-ext-01", None);
        let b = default_name("修 cases/by-ext-01", Some("case-fixer"));
        assert!(
            a.starts_with("task-") && a.len() == "task-".len() + 8,
            "{a}"
        );
        assert!(
            b.starts_with("case-fixer-") && b.len() == "case-fixer-".len() + 8,
            "{b}"
        );
        // 同一个 prompt → 同一个名字（重跑 = 同名重建，旧会话会被归档）
        assert_eq!(default_name("修 cases/by-ext-01", None), a);
        // 不同 prompt → 不同名字
        assert_ne!(default_name("修 cases/by-ext-02", None), a);
    }

    /// 同名重建：上一条（已结束）的会话目录该被**挪走**，新那条从干净历史开始
    /// —— `-s <目录>` 是“已存在就载入”，不挪就等于让新 agent 接着旧 agent 说下去。
    #[tokio::test]
    async fn reusing_a_name_archives_the_finished_session() {
        let dir = tmp("reuse-name");
        let (pie, _argv_file) = fake_pie_argv(&dir);
        let c = ctx(&dir);
        let children = children_for(&c);

        // 上一条：跑完了（有痕迹、没有锁）
        fake_child(&children, "w1", 4242, "上一轮的答复");
        let old = children.join("w1");
        assert!(old.join(crate::entry::FILE).exists());

        let out = spawn_task(&pie, "w1").call(c.clone()).await.unwrap();
        let text = &out.body.content;
        assert!(text.contains("w1 started"), "{text}");
        assert!(text.contains("已归档"), "回执要告诉人旧会话去哪了：{text}");

        // 旧内容进了 `.prev/`，新目录是干净的（假 pie 不写会话，所以只有建好的空目录）
        let prev: Vec<_> = std::fs::read_dir(children.join(".prev"))
            .expect(".prev 该建出来")
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(prev.len(), 1, "{prev:?}");
        assert!(prev[0].starts_with("w1-"), "{prev:?}");
        let moved = children.join(".prev").join(&prev[0]);
        assert!(
            moved.join(crate::entry::FILE).exists(),
            "旧会话该整份搬过去"
        );
        assert!(
            !old.join(crate::entry::FILE).exists(),
            "新目录里不该还留着旧历史"
        );
        // `.prev` 不会被当成一条 task
        assert!(
            !scan(&children).iter().any(|f| f.name == ".prev"),
            "归档目录不该出现在 task 列表里"
        );
    }

    /// 模拟“子进程还活着”：独占锁住 `.running`，`File` 丢掉的时侯自动释放。
    fn hold_lease(dir: &Path) -> std::fs::File {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(dir.join(".running"))
            .expect("该有 .running");
        file.lock().expect("该能持锁");
        file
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

        let t = base_task(Action::List);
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
        let t = base_task(Action::List);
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
    fn one_liner_truncates_on_char_boundaries() {
        assert_eq!(one_liner("a\n b\t c", 40), "a b c");
        let long = "整理".repeat(30);
        let got = one_liner(&long, 8);
        assert_eq!(got.chars().count(), 8);
        assert!(got.ends_with('…'), "{got}");
    }

    /// `[tui.task] render_prompt` 怎么变成 prompt：约定块 + 数据 + 两句约束；
    /// 写了 `{{data}}` 则 wrapper 完全归作者（不额外加任何话）。
    #[test]
    fn view_prompt_uses_the_configured_convention() {
        let rows = "[{\"id\":\"t-1\"}]";

        // 默认：内置表格约定 + 数据
        let got = view_prompt(rows, None);
        assert!(got.contains("markdown 表格"), "{got}");
        assert!(got.contains(rows), "{got}");
        assert!(got.contains("不要尝试调用工具"), "{got}");

        // 自定义约定：它进“必须遵守”那一块，数据接在后面
        let got = view_prompt(rows, Some("画成分组列表，不要表格。"));
        assert!(got.contains("画成分组列表，不要表格。"), "{got}");
        assert!(got.contains(rows), "{got}");
        assert!(!got.contains("markdown 表格"), "约定优先：{got}");

        // `{{data}}` → 完全归作者
        let got = view_prompt(rows, Some("只输出这些：{{data}}"));
        assert_eq!(got, format!("只输出这些：{rows}"));

        // 空白约定 = 没给
        assert!(view_prompt(rows, Some("   ")).contains("markdown 表格"));
    }

    /// **父进程重启过**：内存槽是空的，四个 action 都得能从 `children/*/` 恢复。
    #[tokio::test]
    async fn recovers_tasks_from_disk_after_a_parent_restart() {
        let dir = tmp("recover");
        let children = dir.join("children");
        fake_child(&children, "t-1", 999_999, "做完了");
        let c = ctx(&dir);

        // list：看到它（ended + 从磁盘恢复）
        let t = base_task(Action::List);
        let out = t.call(c.clone()).await.unwrap();
        assert!(out.body.content.contains("t-1"), "{}", out.body.content);
        assert!(out.body.content.contains("ended"), "{}", out.body.content);
        assert!(out.body.content.contains("disk"), "{}", out.body.content);

        // status：轨迹尾巴
        let mut t = base_task(Action::Status);
        t.id = Some("t-1".into());
        let out = t.call(c.clone()).await.unwrap();
        assert!(out.body.content.contains("做完了"), "{}", out.body.content);

        // wait：租约没人持 → 立刻 done，答案来自轨迹（不依赖父的管道）
        let mut t = base_task(Action::Wait);
        t.id = Some("t-1".into());
        let out = t.call(c.clone()).await.unwrap();
        assert!(out.body.content.contains("done"), "{}", out.body.content);
        assert!(out.body.content.contains("做完了"), "{}", out.body.content);
        assert!(out.body.content.contains("2 calls"), "{}", out.body.content);

        // cancel：已结束 → 不杀任何东西
        let mut t = base_task(Action::Cancel);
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

    /// 自动名撞到**活着的**同名时才加 `-2`；已结束的同名走归档、不换名。
    #[tokio::test]
    async fn auto_names_only_step_aside_for_a_live_clash() {
        let dir = tmp("argv-clash");
        let (pie, _argv_file) = fake_pie_argv(&dir);
        let c = ctx(&dir);
        let children = children_for(&c);
        let base = default_name("干活", None);

        // ① 已结束的同名目录在，但没人持锁 → 复用这个名字（旧会话会被归档）
        std::fs::create_dir_all(children.join(&base)).unwrap();
        let out = spawn_task(&pie, &base).call(c.clone()).await.unwrap();
        assert!(
            out.body.content.contains(&format!("{base} started")),
            "{}",
            out.body.content
        );

        // ② 活着的同名 → 加 `-2`（`fake_child` 造出 `.running`，再独占锁住 = 活着）
        fake_child(&children, &base, 0, "…");
        let lease = hold_lease(&children.join(&base));
        let mut t = spawn_task(&pie, "ignored");
        t.name = None; // 要自动名
        t.mode = Some(Mode::Resident); // resident 不会自己结束，名字一直被占着
        let out = t.call(c.clone()).await.unwrap();
        assert!(
            out.body.content.contains(&format!("{base}-2 started")),
            "{}",
            out.body.content
        );
        drop(lease);
    }

    /// spawn 传给子进程的 argv 形状：任务描述是**位置参数**（`pie [TASK]...`），**没有** `-p`。
    ///
    /// （这个 bug 溜过一次：假 pie 不校验参数，所以整条链路"看起来能跑"。）
    #[tokio::test]
    async fn spawn_passes_the_prompt_as_a_positional_arg() {
        let dir = tmp("argv");
        // 假 pie：把 argv 写成文件（stdout 是 `--mode json` 的通道，不能混）。
        let (pie, argv_file) = fake_pie_argv(&dir);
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

    /// `agent=<名字>`：正文落成文件 → `--append-system-prompt`；frontmatter 是**配置覆盖**，
    /// 基础值是**父会话的生效配置**（继承），子进程用 `-c <它自己的 config.toml>` 读。
    #[tokio::test]
    async fn agent_definition_inherits_parent_config_and_overrides_it() {
        let dir = tmp("agent-role");
        let (pie, argv_file) = fake_pie_argv(&dir);
        let mut c = ctx(&dir);
        // agent 定义在作用域根（`<storage.root>/agents/`）里
        let root = dir.join("scope");
        std::fs::create_dir_all(root.join("agents")).unwrap();
        std::fs::write(
            root.join("agents/fixer.md"),
            r#"---
description = "修一条 case"
tools = ["read", "bash"]
model = "fast-1"
memory = false
compaction = false
timeout_seconds = 600
---
你是修复者。
只读证据，别改阈值。
"#,
        )
        .unwrap();
        c.storage.root = root.clone();
        c.storage.global = dir.join("global");
        // 父会话的生效配置（子 agent 要继承它）
        let mut parent = crate::config::Config::default();
        parent.max_retries = 7;
        parent.model = "parent-model".to_string();
        c.config = Some(std::sync::Arc::new(parent));

        let mut t = spawn_task(&pie, "fixer-run");
        t.agent = Some("fixer".into());
        let out = t.call(c.clone()).await.unwrap();
        assert!(!out.body.content.contains("失败"), "{}", out.body.content);

        for _ in 0..200 {
            if argv_file.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let argv: Vec<String> = std::fs::read_to_string(&argv_file)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect();

        // ① 角色正文 → --append-system-prompt <子会话>/agent-system.md
        let idx = argv
            .iter()
            .position(|l| l == "--append-system-prompt")
            .unwrap_or_else(|| panic!("该有 --append-system-prompt：{argv:?}"));
        let prompt_file = std::path::PathBuf::from(&argv[idx + 1]);
        let text = std::fs::read_to_string(&prompt_file).expect("system prompt 文件要能读");
        assert!(text.contains("你是修复者"), "{text}");
        assert!(text.contains("只读证据"), "{text}");
        assert!(
            prompt_file.ends_with("fixer-run/agent-system.md"),
            "{}",
            prompt_file.display()
        );

        // ② 配置：继承父 + frontmatter 覆盖 → `-c <子会话>/config.toml`
        let idx = argv
            .iter()
            .position(|l| l == "-c")
            .unwrap_or_else(|| panic!("该有 `-c <配置>`：{argv:?}"));
        let cfg_path = std::path::PathBuf::from(&argv[idx + 1]);
        assert!(
            cfg_path.ends_with("fixer-run/config.toml"),
            "{}",
            cfg_path.display()
        );
        let cfg: crate::config::Config =
            toml::from_str(&std::fs::read_to_string(&cfg_path).expect("配置要能读"))
                .expect("写出去的配置该是合法的");
        assert_eq!(cfg.max_retries, 7, "父的配置该被继承");
        assert_eq!(cfg.model, "fast-1", "frontmatter 该覆盖父的 model");
        assert!(!cfg.memory);
        assert!(cfg.compaction.is_none(), "compaction: false 该整块关掉");
        assert_eq!(cfg.timeout_seconds, 600.0);

        // ③ 工具集来自 frontmatter（调用方没显式给 tools）
        assert_eq!(
            argv.iter()
                .position(|l| l == "--tools")
                .map(|i| argv[i + 1].as_str()),
            Some("read,bash"),
            "{argv:?}"
        );
        // 父的 model 不能被当成 CLI 覆盖再传一遍（一切走配置文件）
        assert!(!argv.iter().any(|l| l == "--model"), "{argv:?}");
    }

    /// 配置覆盖里写错的键：类型不对 → 直接失败；不存在的键 → 只告警不拦。
    #[tokio::test]
    async fn bad_agent_config_fails_loudly() {
        let dir = tmp("agent-badcfg");
        let mut c = ctx(&dir);
        let root = dir.join("scope-bad");
        std::fs::create_dir_all(root.join("agents")).unwrap();
        std::fs::write(
            root.join("agents/bad.md"),
            "---\ntimeout_seconds = \"不是数字\"\n---\n正文\n",
        )
        .unwrap();
        c.storage.root = root;
        c.storage.global = dir.join("global");

        let mut t = spawn_task("true", "x");
        t.agent = Some("bad".into());
        let out = t.call(c).await.unwrap();
        assert!(
            out.body.content.contains("配置覆盖不合法"),
            "{}",
            out.body.content
        );
    }

    /// 名字不存在时**报错并列出可选项**（不能静默跑成一个没角色的 agent）。
    #[tokio::test]
    async fn unknown_agent_name_fails_with_the_list() {
        let dir = tmp("agent-missing");
        let mut c = ctx(&dir);
        let root = dir.join("scope2");
        std::fs::create_dir_all(root.join("agents")).unwrap();
        std::fs::write(
            root.join("agents/fixer.md"),
            "---\ntools = \"read\"\n---\n正文\n",
        )
        .unwrap();
        c.storage.root = root;
        c.storage.global = dir.join("global");

        let mut t = spawn_task("true", "x");
        t.agent = Some("nope".into());
        let out = t.call(c).await.unwrap();
        assert!(out.body.content.contains("没有叫"), "{}", out.body.content);
        assert!(
            out.body.content.contains("fixer"),
            "该列可选项：{}",
            out.body.content
        );
    }

    /// 给**已经结束**的 task 递话要被拒：`once` 跑完就退出，没人会再读 inbox ——
    /// 收下等于石沉大海，而回执还说“下一个回合边界生效”。
    #[tokio::test]
    async fn send_to_a_finished_task_is_rejected() {
        let dir = tmp("send-finished");
        let c = ctx(&dir);
        fake_child(&children_for(&c), "done-1", 0, "做完了");

        let mut t = base_task(Action::Send);
        t.id = Some("done-1".into());
        t.text = Some("再补一句".into());
        let out = t.call(c.clone()).await.unwrap();
        assert!(
            out.body.content.contains("已经结束"),
            "{}",
            out.body.content
        );
        assert!(
            !children_for(&c).join("done-1/inbox.jsonl").exists(),
            "被拒的话不该落进 inbox"
        );
    }

    /// `mode=resident` 时命令里多一个 `--resident`。
    #[tokio::test]
    async fn resident_mode_adds_the_flag() {
        let dir = tmp("argv-resident");
        let (pie, argv_file) = fake_pie_argv(&dir);
        let c = ctx(&dir);
        let mut t = spawn_task(&pie, "res");
        t.mode = Some(Mode::Resident);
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

        let t = base_task(Action::List);
        let out = t.call(ctx(&dir)).await.unwrap();
        assert!(out.body.content.contains("running"), "{}", out.body.content);
        drop(lease);

        // 锁释放之后 → ended。
        //
        // ⚠ **轮询而不是立刻断言**：`drop` 释放 flock 是即时的，但同一进程里别的测试正在
        // `fork`（起 subagent / 假 pie）—— 子进程在 `exec` 之前短暂共享那个 open file
        // description，于是锁在这几毫秒里真的还没释放。这不是被测代码的问题，断言不该比
        // 内核快（HEAD 上本来就偶发失败，本机并行时约 1/3）。
        let mut ended = false;
        for _ in 0..100 {
            let t = base_task(Action::List);
            let out = t.call(ctx(&dir)).await.unwrap();
            if out.body.content.contains("ended") {
                ended = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(ended, "租约释放后该判成 ended");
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

        let mut t = base_task(Action::Wait);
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

        let mut t = base_task(Action::Wait);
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
        let mut t = base_task(Action::Status);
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
        let mut t = base_task(Action::Wait);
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
        // 递话要求对方**还活着**（`once` 结束后没人再读 inbox）：这里模拟“子进程持着租约”
        let _lease = hold_lease(&children.join("t-1"));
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
        let mut k = base_task(Action::Cancel);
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
            action: Action::Wait,
            name: None,
            tools: None,
            workspace: None,
            agent: None,
            id: Some("t-1".into()),
            timeout_seconds: Some(10),
            text: None,
            mode: None,
            _pie: None,
            _max_workers: None,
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
            action: Action::List,
            name: None,
            tools: None,
            workspace: None,
            agent: None,
            id: None,
            timeout_seconds: None,
            text: None,
            mode: None,
            _pie: None,
            _max_workers: None,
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
        let pie = fake_pie(&dir, "sleep 3");
        let c = ctx(&dir);
        spawn_task(&pie, "long").call(c.clone()).await.unwrap();

        let out = Task {
            action: Action::Wait,
            name: None,
            tools: None,
            workspace: None,
            agent: None,
            id: Some("long".into()),
            timeout_seconds: Some(1),
            text: None,
            mode: None,
            _pie: None,
            _max_workers: None,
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

        // 收尾：别把这条长活留着
        let _ = Task {
            action: Action::Cancel,
            name: None,
            tools: None,
            workspace: None,
            agent: None,
            id: Some("long".into()),
            timeout_seconds: None,
            text: None,
            mode: None,
            _pie: None,
            _max_workers: None,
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
            action: Action::Wait,
            name: None,
            tools: None,
            workspace: None,
            agent: None,
            id: Some("bad".into()),
            timeout_seconds: Some(10),
            text: None,
            mode: None,
            _pie: None,
            _max_workers: None,
        }
        .call(c)
        .await
        .unwrap();
        assert_eq!(wait.status, Status::Failed);
        assert!(wait.body.content.contains("崩了"), "{}", wait.body.content);
    }

    /// 池子满了**排队**（不失败）：列表看得到、**不建目录**、取消只是出队。
    #[tokio::test]
    async fn max_workers_queues_instead_of_failing() {
        let dir = tmp("pool");
        let pie = fake_pie(&dir, "sleep 3");
        let c = ctx(&dir);

        let mut a = spawn_task(&pie, "w1");
        a._max_workers = Some(1);
        let out = a.call(c.clone()).await.unwrap();
        assert!(
            out.body.content.contains("w1 started"),
            "{}",
            out.body.content
        );

        let mut b = spawn_task(&pie, "w2");
        b._max_workers = Some(1);
        let out = b.call(c.clone()).await.unwrap();
        // **排队是 Ok**：调用方该看文字，不该把“满了”当成错误去重试
        assert_eq!(out.status, Status::Success);
        assert!(
            out.body.content.contains("w2 queued"),
            "{}",
            out.body.content
        );
        assert!(out.body.content.contains("第 1 位"), "{}", out.body.content);
        // 排队项**只在内存里**：没目录（写进账本会留下半个 runtime 记录，列表就开始骗人）
        assert!(!dir.join("children").join("w2").exists());

        let out = base_task(Action::List).call(c.clone()).await.unwrap();
        assert!(out.body.content.contains("queued"), "{}", out.body.content);
        assert!(
            out.body.content.contains("池子：1/1"),
            "{}",
            out.body.content
        );

        // 取消排队项 = 出队（**绝不能 killpg(0)**：pid 0 是“我自己所在的进程组”）
        let mut k = base_task(Action::Cancel);
        k.id = Some("w2".into());
        let out = k.call(c.clone()).await.unwrap();
        assert!(out.body.content.contains("已出队"), "{}", out.body.content);

        let mut k = base_task(Action::Cancel);
        k.id = Some("w1".into());
        let _ = k.call(c).await;
    }

    /// 一个槽位空出来（cancel / 跑完）→ 队列里那一条**自己**起来。
    #[tokio::test]
    async fn a_freed_slot_starts_the_next_queued_worker() {
        let dir = tmp("pool-pump");
        let pie = fake_pie(&dir, "sleep 3");
        let c = ctx(&dir);

        let mut a = spawn_task(&pie, "w1");
        a._max_workers = Some(1);
        a.call(c.clone()).await.unwrap();
        let mut b = spawn_task(&pie, "w2");
        b._max_workers = Some(1);
        b.call(c.clone()).await.unwrap();

        let mut k = base_task(Action::Cancel);
        k.id = Some("w1".into());
        k.call(c.clone()).await.unwrap();

        // pump 在 cancel 里同步跑（起进程也是同步的）—— 给几轮呼吸时间，别假设 0ms
        let mut started = false;
        for _ in 0..100 {
            let mut s = base_task(Action::Status);
            s.id = Some("w2".into());
            let out = s.call(c.clone()).await.unwrap();
            if out.body.content.contains("running") {
                started = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(started, "w1 让出槽位后 w2 该自己起");

        let mut k = base_task(Action::Cancel);
        k.id = Some("w2".into());
        let _ = k.call(c).await;
    }

    /// `wait` **不给 id** = 等任意一条先到下一步（快的先回，慢的拖着）。
    #[tokio::test]
    async fn wait_without_id_returns_the_first_to_finish() {
        let dir = tmp("wait-any");
        let fast = fake_exe(
            &dir,
            "pie-fast",
            r#"sleep 0.1; echo '{"answer":"快的","usage":{"calls":1}}'"#,
        );
        let slow = fake_exe(&dir, "pie-slow", "sleep 3");
        let c = ctx(&dir);

        let mut s = spawn_task(&slow, "slow");
        s._max_workers = Some(4);
        s.call(c.clone()).await.unwrap();
        let mut f = spawn_task(&fast, "fast");
        f._max_workers = Some(4);
        f.call(c.clone()).await.unwrap();

        let mut w = base_task(Action::Wait);
        w.timeout_seconds = Some(10);
        let out = w.call(c.clone()).await.unwrap();
        assert_eq!(out.status, Status::Success, "{}", out.body.content);
        assert!(out.body.content.contains("fast"), "{}", out.body.content);
        assert!(out.body.content.contains("快的"), "{}", out.body.content);
        // 顺手告诉调用方还有谁在跑（不然它得再发一次 list）
        assert!(out.body.content.contains("池子"), "{}", out.body.content);

        let mut k = base_task(Action::Cancel);
        k.id = Some("slow".into());
        let _ = k.call(c).await;
    }

    /// 没 task 的时候 `wait`（任意一条）要说清楚，不能挂死也不能 panic。
    #[tokio::test]
    async fn wait_without_id_on_an_empty_pool_says_so() {
        let dir = tmp("wait-any-empty");
        let out = base_task(Action::Wait).call(ctx(&dir)).await.unwrap();
        assert_eq!(out.status, Status::Failed);
        assert!(
            out.body.content.contains("没有 task"),
            "{}",
            out.body.content
        );
    }

    /// 排队中的 task 也能 `wait <id>`：它会一直等到“起来 → 跑完”（同一个句柄，不会换对象）。
    #[tokio::test]
    async fn wait_on_a_queued_task_follows_it_through_the_queue() {
        let dir = tmp("pool-wait");
        let exe = fake_exe(
            &dir,
            "pie-slow",
            r#"sleep 0.3; echo '{"answer":"慢的","usage":{"calls":1}}'"#,
        );
        let c = ctx(&dir);

        let mut a = spawn_task(&exe, "w1");
        a._max_workers = Some(1);
        a.call(c.clone()).await.unwrap();
        let mut b = spawn_task(&exe, "w2");
        b._max_workers = Some(1);
        let out = b.call(c.clone()).await.unwrap();
        assert!(out.body.content.contains("queued"), "{}", out.body.content);

        let mut w = base_task(Action::Wait);
        w.id = Some("w2".into());
        w.timeout_seconds = Some(15);
        let out = w.call(c).await.unwrap();
        assert_eq!(out.status, Status::Success, "{}", out.body.content);
        assert!(out.body.content.contains("慢的"), "{}", out.body.content);
    }

    #[tokio::test]
    async fn wait_on_unknown_id_is_a_failure_not_a_panic() {
        let dir = tmp("unknown");
        let out = Task {
            action: Action::Wait,
            name: None,
            tools: None,
            workspace: None,
            agent: None,
            id: Some("nope".into()),
            timeout_seconds: Some(1),
            text: None,
            mode: None,
            _pie: None,
            _max_workers: None,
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
        let pie = fake_pie(&dir, "sleep 3");
        let c = ctx(&dir);
        spawn_task(&pie, "slow").call(c.clone()).await.unwrap();

        let out = Task {
            action: Action::Cancel,
            name: None,
            tools: None,
            workspace: None,
            agent: None,
            id: Some("slow".into()),
            timeout_seconds: None,
            text: None,
            mode: None,
            _pie: None,
            _max_workers: None,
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
            action: Action::Wait,
            name: None,
            tools: None,
            workspace: None,
            agent: None,
            id: Some("slow".into()),
            timeout_seconds: Some(10),
            text: None,
            mode: None,
            _pie: None,
            _max_workers: None,
        }
        .call(c)
        .await
        .unwrap();
        assert_eq!(wait.status, Status::Cancelled);
    }
}
