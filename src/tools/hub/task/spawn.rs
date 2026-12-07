//! 真起一条子进程：定名字（撞名就归档旧会话）、拼 argv、落 `config.toml` / `agent-system.md`、
//! 后台读它的 stdout/stderr。
//!
//! 这里**不碰 `tasks.map` 的语义**：「立刻起」（[`spawn_now`]）与「从队列里起」
//! （[`super::pool::start_queued`]）共用 [`launch`] 这一段。

use super::*;

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde_json::Value;

/// 派一条 subagent 要的**全部**参数：工具（`TaskOp::Spawn`）、TUI（`/task`）与排队项共用一份。
///
/// 为什么只有**一份**（而不是入参 / 借用 / 排队三份）：同一批字段在三个地方来回搬容易加漏——
/// 加一个旋钮要改四处。排队项必须 owned（要活过调用、住进 `Handle`），所以就以 owned 的这份为准。
pub(crate) struct Spawn {
    /// 任务描述（线上就是 `Task.text` 那一段），变成子 agent 的第一条 user 消息
    pub(crate) text: String,
    pub(crate) name: Option<String>,
    pub(crate) tools: Option<String>,
    pub(crate) workspace: Option<String>,
    /// agent 类型：解析定义（正文 → system prompt；frontmatter → 配置覆盖），也决定默认名
    pub(crate) agent: Option<String>,
    /// `once` / `resident`（已校验：缺省 `once`）
    pub(crate) mode: String,
    pub(crate) pie: Option<String>,
    pub(crate) max_workers: Option<usize>,
    /// 追加 system prompt 的正文（`agent` 定义正文，落 `agent-system.md`）。
    /// **派生字段**：调用方给 `None`，由 [`spawn`] 填
    pub(crate) system: Option<String>,
    /// 子进程的配置文本（父的生效配置 + `agent` 定义的覆盖，落 `config.toml`）。
    /// **派生字段**：调用方给 `None`，由 [`spawn`] 填；`None` = 不传 `-c`
    pub(crate) config: Option<String>,
}

/// **派一条 subagent 的唯一入口**（工具的 `TaskOp::Spawn` 与 TUI 的 `/task <text>` 都走它）：
/// 解析 agent 定义 → 拼 system prompt / 配置 → 定名字 → [`enqueue`]（有槽就起，没槽就排队）。
///
/// `config` 是**父会话的生效配置**（TUI 那条路拿不到就给 `None`，子进程自己按环境解析）。
pub(crate) fn spawn(
    storage: &crate::config::Storage,
    config: Option<&crate::config::Config>,
    tasks: &Arc<Tasks>,
    children: &Path,
    mut spec: Spawn,
) -> Result<String, String> {
    if spec.text.trim().is_empty() {
        return Err("spawn 需要 text（任务描述）".to_string());
    }

    // `agent=<类型>`：定义住 `<作用域根>/agents/<类型>.md`（正文追加进 system prompt，
    // 其余 frontmatter 键覆盖配置）。类型不存在就**报错**，不能静默跑成一个没有角色的 agent
    // （那种错最难查）。
    let def = match spec.agent.as_deref() {
        None => None,
        Some(kind) => match agents::find(storage, kind) {
            agents::Lookup::Found(def) => Some(def),
            agents::Lookup::Missing {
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
    spec.system = def
        .as_ref()
        .map(|def| def.system.trim().to_string())
        .filter(|text| !text.is_empty());

    // 工具集：调用方显式给的优先，否则用 frontmatter 里的。
    if spec.tools.is_none() {
        spec.tools = def.as_ref().and_then(|d| d.tools.clone());
    }

    // **配置继承**：基础 = 父会话的生效配置（含 `-m` / `--no-memory` 这类 CLI 覆盖），
    // 再叠 agent 定义里的 `frontmatter`（任意合法配置键）。子进程用 `-c <文件>` 读它。
    let patch = def
        .as_ref()
        .map(|d| d.config.clone())
        .unwrap_or_else(toml::Table::new);
    spec.config = child_config(config, &patch)?;
    enqueue(spec, tasks, children)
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

/// 名字定下来：显式给的照用；自动名跳过**已存在的目录**与**已占用的名字**（含排队项）。
pub(crate) fn reserve_name(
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
pub(crate) fn launch(
    id: &str,
    dir: &Path,
    spec: &Spawn,
    state: Arc<Mutex<State>>,
    ended: Arc<Mutex<Option<Instant>>>,
    tasks: &Arc<Tasks>,
    children: &Path,
) -> Result<u32, String> {
    std::fs::create_dir_all(dir)
        .map_err(|e| format!("子会话目录建不出来 {}: {e}", dir.display()))?;
    let exe = spec
        .pie
        .clone()
        .or_else(|| {
            std::env::current_exe()
                .ok()
                .map(|p| p.display().to_string())
        })
        .unwrap_or_else(|| "pie".to_string());

    let mode = spec.mode.as_str();
    let mut cmd = tokio::process::Command::new(&exe);
    cmd
        // 任务描述是**位置参数**（`pie [OPTIONS] [TASK]...`）—— **没有** `-p`。
        .arg(&spec.text)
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
    cmd.env("PIE_TASK_PROMPT", &spec.text)
        .env("PIE_TASK_MODE", mode);
    if let Some(tools) = spec.tools.as_deref() {
        cmd.env("PIE_TASK_TOOLS", tools);
        cmd.arg("--tools").arg(tools);
    }
    if let Some(ws) = spec.workspace.as_deref() {
        cmd.arg("-w").arg(ws);
    }
    // 子进程配置：**继承父的生效配置**（+ agent 定义的覆盖），落成它自己的 `config.toml`，
    // 用 `-c <文件>` 交给它（数据目录仍按环境解析，不受影响）。
    if let Some(text) = spec.config.as_deref().filter(|t| !t.trim().is_empty()) {
        let path = dir.join("config.toml");
        if let Err(e) = write_secret(&path, text) {
            return Err(format!("写不进 {}：{e}", path.display()));
        }
        cmd.arg("-c").arg(&path);
    }
    // 追加的 system prompt：落成文件再传（一长段多行文本走 argv 不如走文件稳，
    // 也让人能 `read` 到“这个子 agent 到底被告知了什么”）。落点是子会话目录，跟着它会话一起归档。
    if let Some(system) = spec.system.as_deref().filter(|s| !s.trim().is_empty()) {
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
pub(crate) fn spawn_now(
    name: &str,
    spec: &Spawn,
    tasks: &Arc<Tasks>,
    children: &Path,
) -> Result<String, String> {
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
        spec,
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
            mode: spec.mode.clone(),
            what: spec.text.clone(),
            ended,
            state,
        },
    );
    tasks.starting.fetch_sub(1, Ordering::Relaxed);
    let mut message = started_message(name, pid, &spec.mode, &dir, tasks);
    if let Some(path) = archived {
        message.push_str(&format!(
            "\n（上一个同名 task 的会话已归档 → {}）",
            path.display()
        ));
    }
    Ok(message)
}

pub(crate) fn started_message(id: &str, pid: u32, mode: &str, dir: &Path, tasks: &Tasks) -> String {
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

/// 读一个管道到 EOF（`None` = 没开这个管道）。
pub(crate) async fn drain<R: tokio::io::AsyncRead + Unpin>(reader: Option<R>) -> String {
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
