//! 六个动作的实现：`list` / `status` / `send` / `wait` / `cancel`。
//!
//! 两条纪律：
//! - `wait` 默认**不限时**（`once` 的 task 本来就该是长活），但常驻 agent 必须**有界**；
//! - `cancel` 先判 `pid == 0`：排队项的 `killpg(0, …)` 会把自己这一组带走。

use super::*;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub(crate) fn list(tasks: &Tasks, children: &Path) -> ToolOutput {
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
pub(crate) fn status(id: &str, tasks: &Tasks, children: &Path) -> ToolResult {
    match detail(tasks, children, id) {
        Some(text) => Ok(ToolOutput::text(text)),
        None => Ok(ToolOutput::failure(format!("没有这个 task: {id}"))),
    }
}

/// `send`：往目标递一句话（它在**下一个回合边界**收到，变成一条带 `source` 的 user 消息）。
///
/// `id` 不再只认“我手下的 task”：
///   - 池子 / 账本里的 task id（**做存活检查**：排队中拒、已结束拒）；
///   - `lead` / 兄弟名 / 其它会话 id / 路径（**只投递，不判活**——那个会话可能只是暂时没在跑，
///     它的 `inbox.jsonl` 下次启动/下一步照样会被读到）。
///
/// 之前这两半分属 `task send` 与 `mail` 两个工具，各自实现了寻址（`mail` 还不认识 `lead` 与兄弟）；
/// 现在只有一份：[`crate::inbox::send`]。
pub(crate) fn send(id: &str, text: &str, ctx: &Ctx, tasks: &Tasks, children: &Path) -> ToolResult {
    let text = text.to_string();
    let sessions = ctx.storage.sessions();
    match send_to(
        id,
        &text,
        &ctx.session.path,
        Some(&sessions),
        tasks,
        children,
    ) {
        Ok(text) => Ok(ToolOutput::text(text)),
        Err(e) => Ok(ToolOutput::failure(e)),
    }
}

/// **TUI 用的入口**：`/task send <id> <text>`。
pub(crate) fn send_to(
    id: &str,
    text: &str,
    me: &Path,
    sessions: Option<&Path>,
    tasks: &Tasks,
    children: &Path,
) -> Result<String, String> {
    if text.trim().is_empty() {
        return Err("要递的话不能是空的".to_string());
    }
    // 发送方就是“当前这条会话”（目录名即会话名，与 `Pie::send` 同一个口径）
    let from = crate::config::name_of(me);
    let messages = [crate::llm::Message::user(text)];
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
    // ① 我手下的 task（池子 / 账本）：做存活检查
    if let Some(dir) = dir_of(tasks, children, id) {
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
        crate::inbox::deliver(&dir, me, &from, &messages).map_err(|e| e.to_string())?;
        return Ok(format!("queued → {id}（下一个回合边界生效）"));
    }
    // ② 别名：`lead` / 兄弟 / 其它会话 id / 路径 → 同一份寻址（不判活）
    match crate::inbox::send(me, id, &from, &messages, sessions) {
        Ok(crate::inbox::Delivered::Memory(_)) => {
            Ok(format!("已递给 {id}（同一进程，下一步生效）"))
        }
        Ok(crate::inbox::Delivered::File(dir)) => Ok(format!(
            "已投递 → {}（对方每一步开头读 inbox；它没在跑也不丢）",
            dir.display()
        )),
        Err(crate::inbox::InboxError::NotFound { .. }) => Err(format!(
            "没有这个 task，也找不到叫 {id:?} 的会话（试过：lead / 兄弟 / 会话 id / 路径）"
        )),
        Err(e) => Err(e.to_string()),
    }
}

pub(crate) async fn wait(
    id: Option<&str>,
    secs: u64,
    tasks: &Arc<Tasks>,
    children: &Path,
) -> ToolResult {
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

pub(crate) fn still_running(id: &str, secs: u64, dir: Option<&Path>) -> ToolOutput {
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
pub(crate) fn deadline_of(secs: u64, default: u64) -> Option<Instant> {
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

pub(crate) fn cancel(id: &str, tasks: &Arc<Tasks>, children: &Path) -> ToolResult {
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

/// **TUI 用的入口**：`/task cancel <id>`。返回给人看的一句话。
pub(crate) fn cancel_by(id: &str, tasks: &Arc<Tasks>, children: &Path) -> String {
    match cancel(id, tasks, children) {
        Ok(out) => out.body.content,
        Err(e) => e.0,
    }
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

pub(crate) fn render(id: &str, state: &State) -> ToolOutput {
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
