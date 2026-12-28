//! 六个动作的实现：`list` / `status` / `send` / `wait` / `cancel` / `exit`。
//!
//! 三条纪律：
//! - `wait` 默认**不限时**（`once` 的 task 本来就该是长活），但常驻 agent 必须**有界**；
//! - `cancel` 先判 `pid == 0`：排队项的 `killpg(0, …)` 会把自己这一组带走；
//! - `cancel` / `send` / `exit` 都能点**多个目标**：单条逻辑在 `*_one` 里，多目标用
//!   [`each_of`] 聚合（每条一行回执，部分失败不吞）。

use super::*;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::sync::LockExt;

pub(crate) fn list(tasks: &Tasks, children: &Path) -> ToolOutput {
    // 池子那一行放最前面：看列表时首先要知道的正是“还有没有位置”（不然只看到一串 id）。
    // **一次 `collect` 喂两个消费者**：扫两遍会白探一遍锁，两遍之间状态变了还会自相矛盾。
    let rows = collect(tasks, children, false);
    let body: Vec<String> = table_of(&rows, false, WHAT_MAX)
        .into_iter()
        .map(|(text, _)| text)
        .collect();
    ToolOutput::text(format!(
        "{}\n\n{}",
        pool_of(&rows, tasks.max(None)),
        body.join("\n")
    ))
}

/// `info`：看一个 task 现在在干什么 —— **读它的会话轨迹尾巴**，不需要子 agent 配合。
pub(crate) fn info(id: &str, tasks: &Tasks, children: &Path) -> ToolResult {
    match detail(tasks, children, id, true) {
        Some(text) => Ok(ToolOutput::text(text)),
        None => Ok(ToolOutput::failure(format!("没有这个 task: {id}"))),
    }
}

/// **多目标动作的共用小工具**（`cancel` / `send` / `exit`）：逐个做，把每条的结果拼成多行正文。
///
/// 为什么部分失败要留在正文里：这几条动作是**并列**的（`cancel` 两个 agent、同一句话递给三个
/// 会话），一条失败不该让其它几条的结果消失 —— 调用方要能一眼看出“谁成了、谁没成”。
/// 整体状态只在**全成功**时是 `Success`，任一失败就是 `Failed`（不是 `Cancelled`：
/// 那表示“这次调用被取消了”，与“某条目标没做到”是两件事）。
fn each_of(ids: &[String], mut one: impl FnMut(&str) -> ToolResult) -> ToolResult {
    let mut lines: Vec<String> = Vec::with_capacity(ids.len());
    let mut failed = false;
    for id in ids {
        let out = one(id)?;
        failed |= out.status == Status::Failed;
        lines.push(out.body.content.trim_end().to_string());
    }
    let body = lines.join("\n");
    Ok(if failed {
        ToolOutput::failure(body)
    } else {
        ToolOutput::text(body)
    })
}

/// `send`：往**一个**目标递一句话（它在**下一个回合边界**收到，变成一条带 `source` 的 user 消息）。
///
/// `id` 不再只认“我手下的 task”：
///   - 池子 / 账本里的 task id（**做存活检查**：排队中拒、已结束拒）；
///   - `lead` / 兄弟名 / 其它会话 id / 路径（**只投递，不判活**——那个会话可能只是暂时没在跑，
///     它的 `inbox.jsonl` 下次启动/下一步照样会被读到）。
///
/// 之前这两半分属 `task send` 与 `mail` 两个工具，各自实现了寻址（`mail` 还不认识 `lead` 与兄弟）；
/// 现在只有一份：[`crate::inbox::send`]。
fn send_one(id: &str, text: &str, ctx: &Ctx, tasks: &Arc<Tasks>, children: &Path) -> ToolResult {
    let text = text.to_string();
    match send_to(
        id,
        &text,
        &ctx.session.path,
        Host {
            storage: &ctx.config.storage,
            config: Some(&ctx.config),
        },
        tasks,
        children,
        // **模型不重启**：一条 `send` 触发一个完整回合（还要重放整份历史），代价远大于“递句话”，
        // 不把这么个开关交给运气（要接着干就显式 `spawn`）
        false,
        None,
    ) {
        Ok(sent) => Ok(ToolOutput::text(sent.message)),
        Err(e) => Ok(ToolOutput::failure(e)),
    }
}

/// `send` 的**多目标**入口（工具层）：同一句话**每个目标各递一份**。
///
/// 逐条投递、逐条留回执：前一条已经写进对方的 `inbox.jsonl`，收不回来，所以后面的失败
/// 只该体现在状态与那一行里，不该让整次调用看起来“没发生”。
pub(crate) fn send_many(
    ids: &[String],
    text: &str,
    ctx: &Ctx,
    tasks: &Arc<Tasks>,
    children: &Path,
) -> ToolResult {
    each_of(ids, |id| send_one(id, text, ctx, tasks, children))
}

/// 一次投递的结果：给人看的那句话 + 它是不是“把已结束的 agent 重新启动”了。
///
/// `resumed` 现在**生产路径不读**了（TUI 递成功不再发 toast，队列那行就是回执），
/// 留着是因为它区分了“投给在跑的”与“重启已结束的”两种语义，`task` 的测试靠它钉住这一点。
#[derive(Debug, Clone)]
pub struct Sent {
    pub input_id: Option<String>,
    pub message: String,
    #[allow(dead_code)]
    pub resumed: bool,
}

/// 递话 / 重启要的**宿主侧**两样东西。
///
/// 为什么需要它们（工具跟 TUI 都得给）：重启一个已结束的 agent 要走 [`spawn`]（与 `task spawn`
/// 同一条路）—— 那一步要数据根（agent 定义住 `<作用域根>/agents/`）与父会话的生效配置
///（子进程的 `-c` 文件 = 父配置打底 + agent frontmatter 覆盖）。
#[derive(Clone, Copy)]
pub struct Host<'a> {
    pub storage: &'a crate::config::Storage,
    /// 父会话的生效配置（`None` = 拿不到，子进程自己按环境找）
    pub config: Option<&'a crate::config::Config>,
}

/// `send` 的**唯一入口**（工具 `task send` 与 TUI 的 `/send` / tab 里回车共用）。
///
/// `resume` = 对**已经结束**的目标要不要重启它（走 [`spawn`]，与 `task spawn` 同一套口径）：
/// - **人**（TUI `/send`、在 agent tab 里回车）传 `true`：同名 = 同一份历史（`-s <dir>`），
///   角色定义（`system` + frontmatter 的 `tools`/配置覆盖）、`mode`、`parent` 都按账本还原；
/// - **模型**（`task send`）传 `false`：报错并指路（人可以 `/send`，模型用 `spawn`）—— 一条
///   `send` 触发一个完整回合（重放整份历史），这个开关不该由模型随手按。
#[allow(clippy::too_many_arguments)]
pub fn send_to(
    id: &str,
    text: &str,
    me: &Path,
    host: Host<'_>,
    tasks: &Arc<Tasks>,
    children: &Path,
    resume: bool,
    pie: Option<&str>,
) -> Result<Sent, String> {
    if text.trim().is_empty() {
        return Err("要递的话不能是空的".to_string());
    }
    // 发送方就是“当前这条会话”（目录名即会话名，与 `Pie::send` 同一个口径）
    let from = crate::config::name_of(me);
    let mut messages = [crate::llm::Message::user(text)];
    // 人发来的跨进程递话需要能与子会话中真正读到的同一条消息关联。
    let input_id = resume.then(|| format!("{from}-{}", crate::config::now().as_nanos()));
    messages[0].input_id = input_id.clone();
    // 排队中：它还没起来，现在递的话会在它的第一轮就冒出来（不像“下一轮”），所以干脆拒绝
    if let Some(mode) = tasks
        .map
        .lock_ok()
        .get(id)
        .map(|h| h.state.lock_ok().queued())
        && mode
    {
        return Err(format!(
            "{id} 还在排队（还没起）：等它起来再递话（`task list` 看池子）"
        ));
    }
    // ① 我手下的 task（池子 / 账本）：做存活检查
    if let Ok(dir) = dir_of(tasks, children, id) {
        // **已经结束的就别收**：`once` 跑完就退出，没有人会再读 inbox —— 收下等于石沉大海，
        // 而回执还说“下一个回合边界生效”，是把人往错的方向推。
        let finished = {
            let map = tasks.map.lock_ok();
            map.get(id).map(|h| h.state.lock_ok().finished())
        };
        if finished == Some(true) || (finished.is_none() && !alive(&dir)) {
            if resume {
                // **重启它**：把 `text` 当新一轮的第一句，走**正常的 `spawn`**（同名 = 同一份历史，
                // `-s <dir>` 载入全部上下文）—— 要的就是它那条路上的**角色还原**：agent 定义的
                // 正文重新进 system prompt、frontmatter 的 `tools`/配置覆盖重新叠到父配置上；
                // `mode` 也按账本里记的还原（`resident` 不该被重启成 `once`）。
                let found = walk(children)
                    .into_iter()
                    .find(|f| f.session_dir == dir)
                    .ok_or_else(|| format!("{id} 的账本读不出来（{}）", dir.display()))?;
                // `.idle` 是“被 cancel 之后在等消息”的标记：重启了就不再是那个状态
                let _ = std::fs::remove_file(dir.join(IDLE_MARKER));
                let spec = Spawn {
                    text: text.to_string(),
                    name: Some(id.to_string()),
                    tools: found.tools.clone(),
                    workspace: None,
                    agent: found.agent.clone(),
                    mode: found.mode.clone(),
                    pie: pie.map(str::to_string),
                    max_workers: None,
                    // 这两项由 `spawn`（agent 定义）填
                    system: None,
                    config: None,
                    parent: found.parent.clone().unwrap_or_default(),
                };
                let out = spawn(host.storage, host.config, tasks, children, spec)?;
                return Ok(Sent {
                    message: format!("{id} 已结束 → 已按同一身份重新启动（沿用原有上下文）\n{out}"),
                    input_id: None,
                    resumed: true,
                });
            }
            return Err(format!(
                "{id} 已经结束（不会再读 inbox）。人可以这样接着用：TUI 里 `/send {id} …` 或在它的 tab 里\n\
                 直接输入（会**重启它**并跑一轮）；模型要接着干就在它基础上 `spawn`（同名 = 接续历史）\
                 —— 想让它长期收话就用 `mode=resident`"
            ));
        }
        crate::inbox::deliver(&dir, me, &from, &messages).map_err(|e| e.to_string())?;
        return Ok(Sent {
            message: format!("queued → {id}（下一个回合边界生效）"),
            input_id,
            resumed: false,
        });
    }
    // ② 别名：`lead` / 兄弟 / 其它会话 id / 路径 → 同一份寻址（不判活）
    let sessions = host.storage.sessions();
    match crate::inbox::send(me, id, &from, &messages, Some(&sessions)) {
        Ok(crate::inbox::Delivered::Memory(_)) => Ok(Sent {
            message: format!("已递给 {id}（同一进程，下一步生效）"),
            input_id,
            resumed: false,
        }),
        Ok(crate::inbox::Delivered::File(dir)) => Ok(Sent {
            message: format!(
                "已投递 → {}（对方每一步开头读 inbox；它没在跑也不丢）",
                dir.display()
            ),
            input_id,
            resumed: false,
        }),
        Err(crate::inbox::InboxError::NotFound { .. }) => Err(format!(
            "没有这个 task，也找不到叫 {id:?} 的会话（试过：lead / 兄弟 / 会话 id / 路径）"
        )),
        Err(e) => Err(e.to_string()),
    }
}

/// `wait` 的入口：按目标数量分派。
///
/// - 没有目标 = 手上**任意一条**先到下一步；
/// - 一个目标 = 就等它；
/// - 多个目标 + `all = false` = 这**几个里**先到位的那一条；
/// - 多个目标 + `all = true` = 全到齐（超时**不是失败**，返回“已完成 + 还在跑”）。
pub(crate) async fn wait(
    ids: &[String],
    all: bool,
    secs: u64,
    tasks: &Arc<Tasks>,
    children: &Path,
) -> ToolResult {
    match ids {
        // 不给目标 = **等任意一条**先到下一步（配合 `spawn` 的排队就是一个 worker pool）
        [] => wait_any(secs, tasks, children).await,
        [one] => wait_one(one, secs, tasks, children).await,
        _ if all => wait_all(ids, secs, tasks, children).await,
        _ => wait_any_of(ids, secs, tasks, children).await,
    }
}

/// 等**一个**目标。
///
/// 默认**不限时**：`once` 的 task 本来就该是长活，拦一个莫名其妙的 10 分钟只会逼人重跑。
/// 常驻的 `wait` 等的是“下一轮回答”（等一次变化，不是等进程死），所以给个有界的默认值
/// ——否则一个 idle 的常驻 agent 能把调用方挂到死。
async fn wait_one(id: &str, secs: u64, tasks: &Arc<Tasks>, children: &Path) -> ToolResult {
    // 句柄在手上：`once` 等 state 变 finished；`resident` 等轨迹里冒出一条**新的** assistant。
    let live = {
        let map = tasks.map.lock_ok();
        map.get(id)
            .map(|h| (Arc::clone(&h.state), h.mode.clone(), h.session_dir.clone()))
    };
    if let Some((state, mode, dir)) = live {
        if mode == "resident" {
            let deadline = deadline_of(secs, RESIDENT_WAIT_SECS);
            return Ok(wait_next_reply(id, &dir, deadline, secs, Some(&state)).await);
        }
        let deadline = deadline_of(secs, 0);
        loop {
            let current = state.lock_ok().clone();
            if current.finished() {
                return Ok(render(id, &current));
            }
            // 被 `/cancel` 打断后在等消息：**立刻返回**，别把人挂在这儿（它可能永远等下去）
            if idle_marker(&dir) {
                return Ok(cancelled_idle(id));
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return Ok(still_running(id, secs, Some(&dir)));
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
        return Ok(wait_next_reply(id, &f.session_dir, deadline, secs, None).await);
    }
    let deadline = deadline_of(secs, 0);
    loop {
        if f.alive() && idle_marker(&f.session_dir) {
            return Ok(cancelled_idle(id));
        }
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
            return Ok(still_running(id, secs, Some(&f.session_dir)));
        }
        tokio::time::sleep(POLL).await;
    }
}

/// 多个目标、**任意一条**先到位：只在点名的这几个里挑，而且**已经到位的直接返回**
/// （点名了说明就关心它，不必再等一轮变化 —— 这是与 [`wait_any`] 的区别）。
async fn wait_any_of(ids: &[String], secs: u64, tasks: &Arc<Tasks>, children: &Path) -> ToolResult {
    let mut cache = MarkCache::new();
    let deadline = deadline_of(secs, 0);
    loop {
        let now = marks(tasks, children, &mut cache);
        let mut known = 0;
        for id in ids {
            let Some(m) = now.get(id.as_str()) else {
                continue;
            };
            known += 1;
            // `done` = `once` 跑完了；`last` 非空 = 常驻 agent 手里已经有一轮回答
            if m.done || !m.last.is_empty() {
                let note = (!m.done).then_some("常驻 agent 答了一轮");
                return Ok(any_done(id, tasks, children, note));
            }
        }
        // 一个都不存在：拼错的 id 不应该被当成“还在跑”挂在这里
        if known == 0 {
            return Ok(ToolOutput::failure(format!(
                "没有这些 task: {}（`task list` 看现有的）",
                ids.join(", ")
            )));
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Ok(still_running_many(ids, secs, children));
        }
        tokio::time::sleep(POLL).await;
    }
}

/// 多个目标、**全到齐**：每到一个记一条，最后一并交回。
///
/// 超时**不失败**：返回「已完成 + 还没到」两段，调用方还能接着 `wait` 剩下那几条 ——
/// 一条卡死的 subagent 不该把整批的结果吞掉。
async fn wait_all(ids: &[String], secs: u64, tasks: &Arc<Tasks>, children: &Path) -> ToolResult {
    let mut cache = MarkCache::new();
    let deadline = deadline_of(secs, 0);
    let mut finished: Vec<(String, String)> = Vec::new();
    loop {
        let now = marks(tasks, children, &mut cache);
        for id in ids {
            if finished.iter().any(|(done, _)| done == id) {
                continue;
            }
            let Some(m) = now.get(id.as_str()) else {
                continue;
            };
            if m.done || !m.last.is_empty() {
                let body =
                    detail(tasks, children, id, true).unwrap_or_else(|| format!("{id} 结束了"));
                finished.push((id.clone(), body));
            }
        }
        if finished.len() == ids.len() {
            let mut out = format!("{} 条都到下一步了\n", ids.len());
            for (_, body) in &finished {
                out.push_str(&format!("\n{body}\n"));
            }
            return Ok(ToolOutput::text(format!(
                "{out}\n{}",
                pool_line(tasks, children)
            )));
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Ok(all_report(ids, &finished, secs, tasks, children));
        }
        tokio::time::sleep(POLL).await;
    }
}

/// [`wait_all`] 超时之后的报告：已完成的一段 + 还没到的一段（**不是失败**）。
fn all_report(
    ids: &[String],
    finished: &[(String, String)],
    secs: u64,
    tasks: &Tasks,
    children: &Path,
) -> ToolOutput {
    let pending: Vec<&str> = ids
        .iter()
        .filter(|id| !finished.iter().any(|(done, _)| done == *id))
        .map(String::as_str)
        .collect();
    let mut out = format!("等满 {secs}s：{}/{} 条到齐\n", finished.len(), ids.len());
    for (_, body) in finished {
        out.push_str(&format!("\n{body}\n"));
    }
    if !finished.is_empty() {
        out.push('\n');
    }
    out.push_str(&format!(
        "还没到：{}。继续 `wait`（`all = true`）就接着等它们，或 `task info id=<其中一个>` 看卡在哪\n",
        pending.join(", ")
    ));
    out.push_str(&pool_line(tasks, children));
    ToolOutput::text(out).with_status(Status::Success)
}

/// [`wait_any_of`] 超时：逐条带上“最近在干什么”，省一次 `status` 往返。
fn still_running_many(ids: &[String], secs: u64, children: &Path) -> ToolOutput {
    let found = scan(children);
    let lines: Vec<String> = ids
        .iter()
        .map(|id| {
            let progress = found
                .iter()
                .find(|f| f.name == *id)
                .map(|f| progress_of(&f.session_dir))
                .unwrap_or_default();
            if progress.is_empty() {
                format!("- {id}：还在跑")
            } else {
                format!("- {id}：{progress}")
            }
        })
        .collect();
    ToolOutput::text(format!(
        "等满 {secs}s，这几条都还没到下一步：\n{}\n\n继续 `wait` 就接着等，或 `task info id=<其中一个>` 看卡在哪",
        lines.join("\n")
    ))
    .with_status(Status::Success)
}

/// **给某个 agent 发信号**（`/cancel` = SIGINT，`/exit` = SIGKILL）。
///
/// 只认本树里的 task（`main` 由调用方处理）。找 pid 的顺序与 `cancel` 一致：内存句柄 → 账本；
/// **先判活再发**（pid 会被系统复用，杀错人比没杀成糟得多）。
pub fn signal(id: &str, tasks: &Arc<Tasks>, children: &Path, sig: i32) -> Result<String, String> {
    let live = {
        let map = tasks.map.lock_ok();
        map.get(id)
            .filter(|h| !h.state.lock_ok().finished())
            .map(|h| (h.pid, h.session_dir.clone()))
    };
    let (pid, dir, inline) = match live {
        Some((pid, dir)) => (pid, dir, false),
        None => {
            // **递归**（`walk`）：账本是真嵌套的，`exec/wf-1/c1` 这种孙代 `scan` 扫不到。
            let f = walk(children)
                .into_iter()
                .find(|f| f.name == id)
                .ok_or_else(|| format!("没有这个 agent：{id}"))?;
            (f.pid, f.session_dir, f.inline)
        }
    };
    if pid == 0 {
        return Err(format!("{id} 还在排队（没起进程）：用 cancel 出队"));
    }
    // **进程内子会话**（`inline`）：pid 是宿主的，`killpg` 会把宿主一起打死 —— 必须拒绝。
    if inline {
        return Err(format!(
            "{id} 是**进程内**子 agent（跑在宿主进程里，pid 就是宿主的）：\n\
             不能对它发信号。要停它：让它自己在下个边界退出，或停它的父（`/cancel <父>`）"
        ));
    }
    if !alive(&dir) {
        return Err(format!("{id} 已经结束（.running 没人持锁）"));
    }
    crate::cancel::signal_group(pid, sig).map_err(|e| format!("无法通知 {id}：{e}"))?;
    Ok(format!(
        "{} {id}（pid {pid}）",
        if sig == crate::cancel::SIGINT {
            "已打断当前回合："
        } else {
            "已结束"
        }
    ))
}

/// 被 `/cancel` 打断、正在等消息的 task：`wait` 见到它就**立刻返回**。
///
/// 为什么不继续等：`cancel` 之后它不会自己退出（等人 `/send` 或 `/exit`），
/// 而 `wait` 对 `once` 的语义是“等它退出” —— 继续等就是永久阻塞。
pub(crate) fn cancelled_idle(id: &str) -> ToolOutput {
    ToolOutput::text(format!(
        "{id} 被 cancel 了，正在等消息（这一轮已作废）：`send` 继续，或 `cancel`/`kill` 收场"
    ))
    .with_status(Status::Success)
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
        "{id} 还在跑（等满 {secs}s）：稍后再 wait，或 task info id={id}{tail}"
    ))
    .with_status(Status::Success)
}

/// 算 deadline：`secs == 0` = “没给”→ 用 `default`（`default == 0` 则真不限时）。
pub(crate) fn deadline_of(secs: u64, default: u64) -> Option<Instant> {
    let secs = if secs == 0 { default } else { secs };
    if secs == 0 {
        return None;
    }
    Instant::now().checked_add(Duration::from_secs(secs))
}

/// **常驻 agent 的 `wait`**：等它产出一条**新的** assistant（= 答了一轮）。
///
/// 基线是调用那一刻轨迹里最后一条 assistant —— 所以 `task send` 后 `wait` 拿到的就是
/// 它对这一句的回复；没新回复就等到超时（报“现在 idle”）。
async fn wait_next_reply(
    id: &str,
    dir: &Path,
    deadline: Option<Instant>,
    secs: u64,
    state: Option<&std::sync::Mutex<State>>,
) -> ToolOutput {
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
        if let Some(state) = state {
            let current = state.lock_ok();
            if current.finished() {
                return render(id, &current);
            }
        } else if !alive(dir) {
            return ToolOutput::failure(format!(
                "{id} 是常驻 agent，但它的进程已经不在了（看 `task info id={id}` 拿最后的轨迹）"
            ));
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            let progress = progress_of(dir);
            return ToolOutput::text(format!(
                "{id} 现在 idle（等满 {secs}s 没有新回答）：递句话用 `task send`，看轨迹用 `task info`\n{progress}"
            ));
        }
        tokio::time::sleep(POLL).await;
    }
}

/// **`wait` 不给 ids**：等**任意一条**到下一步（结束 / 常驻 agent 答了一轮），返回那一条。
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
    let body = detail(tasks, children, id, true).unwrap_or_else(|| format!("{id} 结束了"));
    let note = note.map(|n| format!("\n（{n}）")).unwrap_or_default();
    ToolOutput::text(format!("{body}{note}\n\n{}", pool_line(tasks, children)))
}

/// `cancel`：**温和**地打断**一个** agent 的当前回合（SIGINT，进程不退）；排队中的 = 出队。
///
/// 多目标见 [`cancel_many`]。
fn cancel_one(id: &str, tasks: &Arc<Tasks>, children: &Path) -> ToolResult {
    let schedule = tasks.schedule.lock_ok();
    let live = {
        let map = tasks.map.lock_ok();
        map.get(id)
            .map(|h| (h.pid, Arc::clone(&h.state), Arc::clone(&h.ended)))
    };
    if let Some((pid, state, ended)) = live {
        if state.lock_ok().finished() {
            return Ok(ToolOutput::text(format!("{id} 已经结束")));
        }
        // **还在排队：pid 是 0**。`killpg(0, …)` 杀的是“我所在的进程组” —— 会把自己带走。
        if pid == 0 {
            *state.lock_ok() = State::Cancelled;
            *ended.lock_ok() = Some(Instant::now());
            drop(schedule);
            tasks.report(id, "cancelled");
            pump(tasks, children);
            return Ok(ToolOutput::text(format!(
                "{id} 已出队（它还没起，没花过 token）"
            )));
        }
        // **温和**：SIGINT 让子进程取消当前回合（它装了处理器，不会退出）。
        // 槽位**不释放** —— 进程还在跑（在等消息），要看它收场得 `exit`。
        if let Err(e) = crate::cancel::signal_group(pid, crate::cancel::SIGINT) {
            return Ok(ToolOutput::failure(format!("无法通知 {id}：{e}")));
        }
        return Ok(ToolOutput::text(format!(
            "{id} 已打断当前回合（pid {pid}）：它还在，可继续 send；要结束用 exit"
        )));
    }
    let Some(f) = scan(children).into_iter().find(|f| f.name == id) else {
        return Ok(ToolOutput::failure(format!("没有这个 task: {id}")));
    };
    // **先判活再杀**：pid 会被系统复用，杀掉一个无辜进程比"没杀成"糟得多。
    if f.inline {
        return Ok(ToolOutput::failure(format!(
            "{id} 是进程内子 agent，不能向宿主发送信号"
        )));
    }
    if !f.alive() {
        return Ok(ToolOutput::text(format!(
            "{id} 已经结束了（.running 没人持锁）：没有可杀的进程"
        )));
    }
    if let Err(e) = crate::cancel::signal_group(f.pid, crate::cancel::SIGINT) {
        return Ok(ToolOutput::failure(format!("无法通知 {id}：{e}")));
    }
    Ok(ToolOutput::text(format!(
        "{id} 已打断当前回合（pid {}，从磁盘恢复）：要结束用 exit",
        f.pid
    )))
}

/// `cancel` 的**多目标**入口（工具层）：逐个打断，每条一行回执。
///
/// 一条不存在不该让其它几条停手（点名了就都试一遍），所以照做，只是整体算 `Failed`。
pub fn cancel_many(ids: &[String], tasks: &Arc<Tasks>, children: &Path) -> ToolResult {
    each_of(ids, |id| cancel_one(id, tasks, children))
}

/// **结束**一个 agent（SIGKILL）：进程不在了，槽位释放、`time` 定住。
///
/// 与 [`cancel_one`] 的区别就是“要不要它活着”：cancel 只作废这一轮，exit 直接收摊。
fn exit_one(id: &str, tasks: &Arc<Tasks>, children: &Path) -> ToolResult {
    let schedule = tasks.schedule.lock_ok();
    let live = {
        let map = tasks.map.lock_ok();
        map.get(id)
            .map(|h| (h.pid, Arc::clone(&h.state), Arc::clone(&h.ended)))
    };
    if let Some((pid, state, ended)) = live {
        if state.lock_ok().finished() {
            return Ok(ToolOutput::text(format!("{id} 已经结束")));
        }
        if pid == 0 {
            *state.lock_ok() = State::Cancelled;
            *ended.lock_ok() = Some(Instant::now());
            tasks.map.lock_ok().remove(id);
            drop(schedule);
            tasks.report(id, "cancelled");
            pump(tasks, children);
            return Ok(ToolOutput::text(format!("{id} 已出队（它还没起）")));
        }
        if let Err(e) = crate::cancel::signal_group(pid, crate::cancel::SIGKILL) {
            return Ok(ToolOutput::failure(format!("无法通知 {id}：{e}")));
        }
        *state.lock_ok() = State::Cancelled;
        *ended.lock_ok() = Some(Instant::now());
        drop(schedule);
        tasks.report(id, "cancelled");
        pump(tasks, children);
        return Ok(ToolOutput::text(format!(
            "{id} 已结束（SIGKILL，pid {pid}）"
        )));
    }
    let Some(f) = scan(children).into_iter().find(|f| f.name == id) else {
        return Ok(ToolOutput::failure(format!("没有这个 task: {id}")));
    };
    // **先判活再杀**：pid 会被系统复用，杀掉一个无辜进程比“没杀成”糟得多。
    if f.inline {
        return Ok(ToolOutput::failure(format!(
            "{id} 是进程内子 agent，不能向宿主发送信号"
        )));
    }
    if !f.alive() {
        return Ok(ToolOutput::text(format!(
            "{id} 已经结束了（没有可杀的进程）"
        )));
    }
    if let Err(e) = crate::cancel::signal_group(f.pid, crate::cancel::SIGKILL) {
        return Ok(ToolOutput::failure(format!("无法通知 {id}：{e}")));
    }
    Ok(ToolOutput::text(format!(
        "{id} 已结束（SIGKILL，pid {}，从磁盘恢复）",
        f.pid
    )))
}

/// `exit` 的**多目标**入口（工具层）：逐个收摊，每条一行回执（同 [`cancel_many`] 的口径）。
pub fn exit_many(ids: &[String], tasks: &Arc<Tasks>, children: &Path) -> ToolResult {
    each_of(ids, |id| exit_one(id, tasks, children))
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
pub(crate) fn dir_of(tasks: &Tasks, children: &Path, id: &str) -> Result<PathBuf, String> {
    let id = id.trim().trim_start_matches('/');
    {
        let map = tasks.map.lock_ok();
        if let Some(h) = map.get(id) {
            return Ok(h.session_dir.clone());
        }
    }
    // 账本是嵌套的：**递归**找子孙（根能看到整棵树，子 agent 只看自己这棵）
    let tree = walk(children);
    if let Some(f) = tree.iter().find(|f| f.full() == id) {
        return Ok(f.session_dir.clone());
    }
    let hits: Vec<&Found> = tree.iter().filter(|f| f.name == id).collect();
    match hits.len() {
        0 => Err(format!("没有这个 task: {id}")),
        1 => Ok(hits[0].session_dir.clone()),
        n => Err(format!(
            "有 {n} 个 task 叫 {id}：{}（写全名）",
            hits.iter()
                .map(|f| format!("/{}", f.full()))
                .collect::<Vec<_>>()
                .join("、")
        )),
    }
}
