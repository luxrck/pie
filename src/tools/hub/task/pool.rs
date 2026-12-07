//! 句柄表与池子：谁在跑、谁在排队、下一个该起谁。
//!
//! 一条纪律：**排队项只在内存里**（不建目录、不花 token）。写进账本会留下一个只有半个
//! `custom{runtime}` 的目录，`scan()` 会把它当 ended，列表从此骗人。

use super::*;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde_json::Value;

/// 一个 task 的一生：`Queued`（池子满了）→ `Running` → 结束（成功 / 失败 / 被杀）。
#[derive(Clone, Debug)]
pub(crate) enum State {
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
    pub(crate) fn label(&self) -> &'static str {
        match self {
            State::Queued => "queued",
            State::Running => "running",
            State::Done { .. } => "done",
            State::Failed { .. } => "failed",
            State::Cancelled => "cancelled",
        }
    }
    /// 结束了吗？**排队不算结束**（它还会起）—— `wait` / 槽位计数都靠这一条。
    pub(crate) fn finished(&self) -> bool {
        matches!(
            self,
            State::Done { .. } | State::Failed { .. } | State::Cancelled
        )
    }
    pub(crate) fn queued(&self) -> bool {
        matches!(self, State::Queued)
    }
}

pub(crate) struct Handle {
    pub(crate) id: String,
    pub(crate) session_dir: PathBuf,
    /// 在跑的 pid；**排队中是 0**（`cancel` 必须认这个 —— `killpg(0, …)` 会杀自己这一组）
    pub(crate) pid: u32,
    pub(crate) started: Instant,
    /// 入队序号：`pump` 按它 FIFO 取（不能靠 `BTreeMap` 的 id 字典序，`task-10` < `task-9`）。
    pub(crate) order: u64,
    /// 还在排队时非空（就是那一份 [`Spawn`]，owned 才能活到槽位空出来）；起来的那一刻被 `take()` 走。
    pub(crate) pending: Option<Spawn>,
    /// `once` / `resident`（决定 `wait` 能不能用）。
    pub(crate) mode: String,
    /// 任务描述的一行摘要 —— 列表里靠它认出"这个 subagent 是干嘛的"。
    pub(crate) what: String,
    /// **跑完的那一刻**（`None` = 还在跑）。
    ///
    /// 列表里的 `time` `是“一共花了多久”，不是“从开始到现在过了多久” —— 后者对已经结束的
    /// task 会一直涨（一小时前跑完的会显示 `1.0h`），那是错的。
    pub(crate) ended: Arc<Mutex<Option<Instant>>>,
    pub(crate) state: Arc<Mutex<State>>,
}

/// 本会话手上的 task（`SessionState` 槽：会话级，跨回合活着）。
#[derive(Default)]
pub(crate) struct Tasks {
    pub(crate) map: Mutex<BTreeMap<String, Handle>>,
    /// 入队序号（`pump` 按它 FIFO；不用 id 字典序 —— `task-10` < `task-9`）。
    pub(crate) order: AtomicU64,
    /// 池子上限；0 = 还没定（用 [`DEFAULT_MAX_WORKERS`]）。
    pub(crate) max: AtomicUsize,
    /// **正在起**的条数（`spawn` 到 `insert` 之间那一小段）：算槽位时必须算上，
    /// 否则两次并发 `pump` 会各自看到“还有位置”，一起超卖。
    pub(crate) starting: AtomicU64,
}

impl Tasks {
    pub(crate) fn next_order(&self) -> u64 {
        self.order.fetch_add(1, Ordering::Relaxed)
    }
    /// 池子上限：显式给过（配置 / 参数）就记住，之后不给也沿用。
    pub(crate) fn max(&self, given: Option<usize>) -> usize {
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
    pub(crate) fn busy(&self) -> usize {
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
    pub(crate) fn queued_count(&self) -> usize {
        let map = self.map.lock().unwrap_or_else(|e| e.into_inner());
        map.values()
            .filter(|h| h.state.lock().unwrap_or_else(|e| e.into_inner()).queued())
            .count()
    }
    /// 这个名字被占着吗（在跑 / 排队）。**已结束的不算**：重跑一个失败的是常见用法。
    pub(crate) fn taken(&self, name: &str) -> bool {
        let map = self.map.lock().unwrap_or_else(|e| e.into_inner());
        map.get(name)
            .is_some_and(|h| !h.state.lock().unwrap_or_else(|e| e.into_inner()).finished())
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

/// **把一份 [`Spawn`] 变成进程或排队项**（有槽就起、满了就排）。
///
/// 两种结果都是 `Ok` —— 返回值里的 `started` / `queued（第 N 位）` 就是全部区别。
pub(crate) fn enqueue(spawn: Spawn, tasks: &Arc<Tasks>, children: &Path) -> Result<String, String> {
    let mode = spawn.mode.clone();
    if mode != "once" && mode != "resident" {
        return Err(format!("mode 只能是 once / resident（收到 {mode:?}）"));
    }
    let name = reserve_name(
        spawn.name.as_deref(),
        &spawn.text,
        spawn.agent.as_deref(),
        tasks,
    )?;
    let max = tasks.max(spawn.max_workers);
    if tasks.busy() < max {
        // **先占位再起**：工具是并发执行的（`parallel_tools` 默认开），同一批里两条 `spawn`
        // 会同时读到“还有位置”，两个都起就超卖了。`starting` 就是这个窗口里的占位，
        // 包含下面所有提前返回的路径 —— 漏一处就会“槽位永久占着”，队列再也不动。
        tasks.starting.fetch_add(1, Ordering::Relaxed);
        let started = (|| {
            let dir = children.join(&name);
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
            let pid = launch(
                &name,
                &dir,
                &spawn,
                Arc::clone(&state),
                Arc::clone(&ended),
                tasks,
                children,
            )?;
            tasks.map.lock().unwrap_or_else(|e| e.into_inner()).insert(
                name.clone(),
                Handle {
                    id: name.clone(),
                    session_dir: dir.clone(),
                    pid,
                    started: Instant::now(),
                    order: tasks.next_order(),
                    pending: None,
                    mode: spawn.mode.clone(),
                    what: spawn.text.clone(),
                    ended,
                    state,
                },
            );
            let mut message = started_message(&name, pid, &spawn.mode, &dir, tasks);
            if let Some(path) = archived {
                message.push_str(&format!(
                    "\n（上一个同名 task 的会话已归档 → {}）",
                    path.display()
                ));
            }
            Ok(message)
        })();
        tasks.starting.fetch_sub(1, Ordering::Relaxed);
        return started;
    }
    // 满了 → 排队。**不建目录、不花钱**：写进账本会留下半个 runtime 记录，列表就开始骗人。
    let id = name;
    let order = tasks.next_order();
    let what = spawn.text.clone();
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
                pending: Some(spawn),
                mode: mode.clone(),
                what,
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

/// 把一条排队项变成真进程（参数就是它自己的 `pending` 那份，名字一直没变）。
fn start_queued(id: &str, tasks: &Arc<Tasks>, children: &Path) -> Result<(), String> {
    let (spec, dir, state, ended) = {
        let mut map = tasks.map.lock().unwrap_or_else(|e| e.into_inner());
        let Some(h) = map.get_mut(id) else {
            return Err(format!("{id} 不在队列里"));
        };
        let Some(spec) = h.pending.take() else {
            return Err(format!("{id} 不在队列里（没有待起参数）"));
        };
        (
            spec,
            h.session_dir.clone(),
            Arc::clone(&h.state),
            Arc::clone(&h.ended),
        )
    };
    let pid = launch(id, &dir, &spec, state, ended, tasks, children)?;
    let mut map = tasks.map.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(h) = map.get_mut(id) {
        // pid 与计时改成“真起来”的那一刻（排队等的时间不算它花的）
        h.pid = pid;
        h.started = Instant::now();
    }
    Ok(())
}
