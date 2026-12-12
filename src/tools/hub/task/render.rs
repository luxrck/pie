//! 排版这一半：列表（TUI 面板 / 工具回执）、`status` 的详情文本。
//!
//! 一条纪律：**事实先算好再交给排版**（判活要拿 `.running` 的锁，调用方猜不出来）。
//!
//! （“让子 agent 只负责排版”的模型视图已删：`/task` 直接列账本，
//! 见 [`crate::tui::app::App`] 里那个 `show_task`。差一套“先算事实→拼 prompt→起子进程→
//! 收 markdown”的链路，而版面只好看一点点，值不回一次模型调用的代价。）

use super::*;

use std::path::Path;

use serde_json::Value;

use crate::sync::LockExt;

/// 每个全名取**最短的唯一后缀**（实现在 [`crate::tree::shortest`]：判据只说一遍）。
pub(crate) use crate::tree::shortest;

/// 时长人性化：`42s` / `7m` / `2.6h` / `3d`（列宽固定 6，右对齐）。
pub(crate) fn fmt_secs(secs: u64) -> String {
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3599 => format!("{}m", secs / 60),
        3600..=86399 => format!("{:.1}h", secs as f64 / 3600.0),
        _ => format!("{}d", secs / 86400),
    }
}

/// **工具回执用的入口**：不经过额外一层直接读账本。
///
/// 排版是给**人一眼扫**的：`id / state / time / src` 四列对齐，**不打全路径**
/// （id 就是目录名；要路径用 `/info <id>`）。`src` 只有两档：`mem` = 本进程手里的
/// 句柄、`disk` = 从磁盘恢复的（进程重启过）。
pub(crate) fn snapshot(tasks: &Tasks, children: &Path) -> String {
    snapshot_rows(tasks, children, false, &serde_json::Map::new(), WHAT_MAX)
        .into_iter()
        .map(|(text, _)| text)
        .collect::<Vec<_>>()
        .join("\n")
}

/// 账本里的一行（内存句柄 ∪ 磁盘恢复出来的），**判活与耗时的唯一口径**。
///
/// 消费者：[`snapshot_rows`]（TUI 面板 / 工具回执）、[`detail`]（单个 task 的详情）、
/// [`counts`]（状态栏那行计数）—— 所以判活只看 `.running` 的锁这件事只写在这里。
pub(crate) struct Row {
    /// 显示用的名字 = **最短唯一后缀**（`b`、`t1/a`、`chat-1/t1`，见 [`shortest`]）
    pub(crate) id: String,
    /// 账本里的原名（目录名）：黑板 `status.<name>`、`dir_of` 都认它
    pub(crate) name: String,
    /// 逻辑全名（`chat-1/a1/c3`）：[`shortest`] 用它算显示名
    pub(crate) full: String,
    pub(crate) state: String,
    pub(crate) secs: u64,
    pub(crate) src: &'static str,
    /// **完整**任务描述（不截）。截/折留给展示层：工具回执用 `one_liner(…, 48)`（一行装得下就行，
    /// 要看全叫它 `status`）；TUI 面板要按**终端宽度**折行（中文按显示宽度算，不是字符数）。
    pub(crate) what: String,
}

/// 收集账本里的 task：**递归扫整棵子树**（`children/` 是每个 agent 自己的），
/// 再用内存句柄覆盖判活与耗时（盘上的状态只有“活着/结束”，内存里的更准）。
///
/// `running_only` = 只留还在跑的。
pub(crate) fn collect(tasks: &Tasks, children: &Path, running_only: bool) -> Vec<Row> {
    let mut found = walk(children);
    let mut rows: Vec<Row> = Vec::new();
    {
        let map = tasks.map.lock_ok();
        for h in map.values() {
            let state = h.state.lock_ok().clone();
            // 结束的用 `ended - started`（定住），在跑的才用 `now - started`；
            // **排队的是 0**（它一秒都没花过）
            let secs = if state.queued() {
                0
            } else {
                match *h.ended.lock_ok() {
                    Some(end) => end.saturating_duration_since(h.started).as_secs(),
                    None => h.started.elapsed().as_secs(),
                }
            };
            // 盘上有同一条（按**目录**认亲，名字可能重）：内存的状态更准，覆盖它
            match found.iter_mut().find(|f| f.session_dir == h.session_dir) {
                Some(f) => {
                    f.pid = h.pid;
                    rows.push(Row {
                        id: String::new(),
                        name: f.name.clone(),
                        state: state.label().to_string(),
                        secs,
                        src: "mem",
                        what: h.what.clone(),
                        full: f.full(),
                    });
                    f.name.clear(); // 标记：已经由内存那一行代表了
                }
                // 还没有目录（排队中 / 正在起）：只有内存这一份
                None => rows.push(Row {
                    id: String::new(),
                    name: h.id.clone(),
                    state: state.label().to_string(),
                    secs,
                    src: "mem",
                    what: h.what.clone(),
                    full: h.id.clone(),
                }),
            }
        }
    }
    for f in found {
        if f.name.is_empty() {
            continue;
        }
        let alive = f.alive();
        rows.push(Row {
            id: String::new(),
            name: f.name.clone(),
            state: if alive { "running" } else { "ended" }.to_string(),
            secs: f.dur_secs(),
            src: "disk",
            what: f.what.clone(),
            full: f.full(),
        });
    }
    // 显示名：每个 task 取**最短的唯一后缀**（`/t1/a/b` 与 `/t2/a/c` → `b`、`c`；
    // 两个 `a` 撞了 → `t1/a`、`t2/a`）。这样面板里同名不同分支也不会看错。
    let names = shortest(&rows.iter().map(|r| r.full.clone()).collect::<Vec<_>>());
    for (r, n) in rows.iter_mut().zip(names) {
        r.id = n;
    }
    if running_only {
        rows.retain(|r| r.state == "running");
    }
    rows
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
/// `/task` 要看“到哪一步了”，而那是 task 自己写的（不靠猜）。
pub(crate) fn snapshot_rows(
    tasks: &Tasks,
    children: &Path,
    running_only: bool,
    statuses: &serde_json::Map<String, Value>,
    what_max: usize,
) -> Vec<(String, u8)> {
    table_of(
        &collect(tasks, children, running_only),
        running_only,
        statuses,
        what_max,
    )
}

/// 排版（只吃现成的 `rows`）：**一次 `collect` 要喂两个消费者**（表 + 池子那一行），
/// 否则同样的账本扫两遍、判活探两遍 —— 两遍之间状态变了还会自相矛盾。
///
/// `what_max` 是 `what` 列留几个**字符**：工具回执传 [`WHAT_MAX`]（一行装得下就行），
/// TUI 传 `usize::MAX`（它按显示宽度自己折行，见 `tui::app::wrap_line`）。
pub(crate) fn table_of(
    rows: &[Row],
    running_only: bool,
    statuses: &serde_json::Map<String, Value>,
    what_max: usize,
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
    let any_status = rows.iter().any(|r| statuses.contains_key(&r.name));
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
        let what = one_liner(&r.what, what_max);
        let line = if any_status {
            let st = statuses
                .get(&r.name)
                .map(compact_status)
                .unwrap_or_else(|| "—".to_string());
            format!(
                "{:<id_w$}  {:<7}  {:>6}  {:<4}  {:<16}  {}",
                r.id,
                r.state,
                fmt_secs(r.secs),
                r.src,
                st,
                what
            )
        } else {
            format!(
                "{:<id_w$}  {:<7}  {:>6}  {:<4}  {}",
                r.id,
                r.state,
                fmt_secs(r.secs),
                r.src,
                what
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
        let map = tasks.map.lock_ok();
        for h in map.values() {
            seen.insert(h.id.clone());
            total += 1;
            let state = h.state.lock_ok();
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

/// 同上，单个 task 的详情（任务描述 + 轨迹尾巴）；找不到 → `None`。
///
/// `show_usage`：结束的 task 末尾要不要那行 `usage: N calls`。工具回执要它（模型据此判断花了多少），
/// TUI 的 `/info` 不要 —— 它上面已经有一行「用量 in X · N calls · 模型 Y」了，再来一行 1 开始重复。
pub(crate) fn detail(tasks: &Tasks, children: &Path, id: &str, show_usage: bool) -> Option<String> {
    let live = {
        let map = tasks.map.lock_ok();
        map.get(id).map(|h| {
            // 耗时口径与列表一致：结束的用 `ended - started`（定住），在跑的才 `now - started`
            let secs = match *h.ended.lock_ok() {
                Some(end) => end.saturating_duration_since(h.started).as_secs(),
                None => h.started.elapsed().as_secs(),
            };
            (
                h.state.lock_ok().clone(),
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
            out.push_str(&format!("任务：\n{}\n", task_text(&what, &dir)));
        }
        // **已经结束的补结果**：“这个 task 怎么样了”问的就是那个答复，
        // 只给一行轨迹尾巴不够（`wait` 能给，`status` 也应能给 —— 同一份快照，不同的保证）。
        match &state {
            State::Done { answer, usage } => {
                out.push_str(&format!("\n结果：\n\n{}", clip_block(answer, &dir)));
                if show_usage {
                    out.push_str(&format!("\n\nusage: {}", usage_line(usage)));
                }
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
        out.push_str(&format!("任务：\n{}\n", task_text(&f.what, &f.session_dir)));
    }
    // 同上：磁盘路径下“结束”就看轨迹最后一条 assistant（那就是它的最终答复）
    match (f.alive(), result_of(&f.session_dir)) {
        (false, Some((answer, usage))) => {
            out.push_str(&format!(
                "\n结果：\n\n{}",
                clip_block(&answer, &f.session_dir)
            ));
            if show_usage {
                out.push_str(&format!("\n\nusage: {}", usage_line(&usage)));
            }
        }
        _ => out.push_str(&progress_of(&f.session_dir)),
    }
    Some(out)
}

/// 任务描述：**不压成一行**（多行任务照原样），只缩进 —— 压扁会丢结构（步骤列表看不出是列表）。
/// 超长仍走 [`clip_block`]（任务描述原文就在 `custom{runtime}` 里，指路指向同一个会话文件）。
fn task_text(what: &str, dir: &Path) -> String {
    indent(&clip_block(what.trim(), dir), "  ")
}

/// 一行池子快照：`池子：3/8 在跑 · 2 排队 · 共 7 条`。
pub(crate) fn pool_line(tasks: &Tasks, children: &Path) -> String {
    pool_of(&collect(tasks, children, false), tasks.max(None))
}

/// 池子那行（只吃现成的 `rows`：`list` 已经扫过了）。
pub(crate) fn pool_of(rows: &[Row], max: usize) -> String {
    let running = rows.iter().filter(|r| r.state == "running").count();
    let queued = rows.iter().filter(|r| r.state == "queued").count();
    format!(
        "池子：{running}/{max} 在跑 · {queued} 排队 · 共 {} 条",
        rows.len()
    )
}

/// 结果正文的展示上限（`status` / `/info` 共用）：20 行 / 1200 字。
///
/// 两个消费者都要它：工具怕把上下文撑爆，TUI 面板怕长回答把屏幕（和消息流）顶飞。
pub(crate) fn clip_block(text: &str, dir: &Path) -> String {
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
pub(crate) fn clip(text: &str) -> String {
    const MAX: usize = 500;
    if text.chars().count() <= MAX {
        return text.to_string();
    }
    let mut out: String = text.chars().take(MAX).collect();
    out.push('…');
    out
}

/// 多行文本统一缩进（跟在 `任务：` / `最近：` / `说：` 后面时看得出属于哪一段）。
pub(crate) fn indent(text: &str, pad: &str) -> String {
    text.lines()
        .map(|l| format!("{pad}{l}"))
        .collect::<Vec<_>>()
        .join("\n")
}
