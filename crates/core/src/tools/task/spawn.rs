//! 真起一条子进程：定名字（撞名就归档旧会话）、拼 argv、落 `config.toml` / `agent-system.md`、
//! 后台读它的 stdout/stderr。
//!
//! [`launch`] 只管**进程**（建目录、argv、watcher），**句柄**由调用方维护：`pool::enqueue`
//! 的「立刻起」与 `pool::start_queued` 的「从队列里起」共用这一段。

use super::*;

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde_json::Value;

use crate::sync::LockExt;

/// 会话目录 → **逻辑全名**（实现在 [`crate::tree::logical_id`]：名字只说一遍）。
pub use crate::tree::logical_id;

/// 派一条 subagent 要的**全部**参数：工具（`TaskOp::Spawn`）、TUI（`/task`）与排队项共用一份。
///
/// 为什么只有**一份**（而不是入参 / 借用 / 排队三份）：同一批字段在三个地方来回搬容易加漏——
/// 加一个旋钮要改四处。排队项必须 owned（要活过调用、住进 `Handle`），所以就以 owned 的这份为准。
pub struct Spawn {
    /// 任务描述（线上就是 `Task.text` 那一段），变成子 agent 的第一条 user 消息
    pub text: String,
    pub name: Option<String>,
    pub tools: Option<String>,
    pub workspace: Option<String>,
    /// agent 类型：解析定义（正文 → system prompt；frontmatter → 配置覆盖），也决定默认名
    pub agent: Option<String>,
    /// `once` / `resident`（已校验：缺省 `once`）
    pub mode: String,
    pub pie: Option<String>,
    pub max_workers: Option<usize>,
    /// 追加 system prompt 的正文（`agent` 定义正文，落 `agent-system.md`）。
    /// **派生字段**：调用方给 `None`，由 [`spawn`] 填
    pub system: Option<String>,
    /// 子进程的配置文本（父的生效配置 + `agent` 定义的覆盖，落 `config.toml`）。
    /// **派生字段**：调用方给 `None`，由 [`spawn`] 填；`None` = 不传 `-c`
    pub config: Option<String>,
    /// 谁派的：**父的逻辑全名**（`chat-1/a1`）。派生字段，由 [`spawn`] 从 `storage` + 会话目录算
    pub parent: String,
}

/// 从 `children/` 目录反推**它所属的会话目录**：`<会话>/children` → `<会话>`。
fn parent_dir(children: &Path) -> PathBuf {
    children
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| children.to_path_buf())
}

/// **派一条 subagent 的唯一入口**（工具的 `TaskOp::Spawn` 与 TUI 的 `/task <text>` 都走它）：
/// 解析 agent 定义 → 拼 system prompt / 配置 → 定名字 → [`enqueue`]（有槽就起，没槽就排队）。
///
/// `config` 是**父会话的生效配置**（TUI 那条路拿不到就给 `None`，子进程自己按环境解析）。
pub fn spawn(
    storage: &crate::Storage,
    config: Option<&crate::config::Config>,
    tasks: &Arc<Tasks>,
    children: &Path,
    mut spec: Spawn,
) -> Result<String, String> {
    if spec.text.trim().is_empty() {
        return Err("spawn 需要 text（任务描述）".to_string());
    }
    // 谁派的：调用方（`Task::call`）已经按**当前会话目录**算好了（见那里的注释）。
    // 这里只兜底：TUI 那条路也走 `spawn`，它同样会填。
    if spec.parent.is_empty() {
        spec.parent = logical_id(&storage.sessions(), &parent_dir(children));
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
    enqueue(spec, storage, tasks, children)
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
    crate::config::merge_tables(&mut table, patch);
    // ① 类型/结构校验：反序列化不过就是作者写错了
    let cfg: crate::config::Config = toml::Value::Table(table.clone())
        .try_into()
        .map_err(|e| format!("agent 定义的配置覆盖不合法：{e}"))?;
    // ② 有没有被静默忽略的键
    let effective = cfg.to_table().unwrap_or_default();
    for path in crate::config::leaf_paths(patch) {
        if crate::config::value_at(&effective, &path).is_none() {
            crate::notice::warn(format!(
                "agent 定义里的 `{}` 不是可配置项（会被忽略）",
                path.join(".")
            ));
        }
    }
    toml::to_string(&toml::Value::Table(table))
        .map(Some)
        .map_err(|e| format!("配置转 TOML 文本失败：{e}"))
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
    if name.trim() != name
        || name.is_empty()
        || name == "."
        || name == ".."
        || name.contains(['/', '\\'])
        || name.chars().any(char::is_control)
    {
        return Err(format!("task name 必须是单个非空目录名：{name:?}"));
    }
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

/// 把一个只给子进程看的文件（`0600`）落盘，再把它的**路径**作为 `flag <path>` 交给子进程。
///
/// 为什么走文件而不是 argv：一长段多行文本（配置 / system prompt）走 argv 不如走文件稳，
/// 也让人能 `read` 到“这个子 agent 到底被告知了什么”。落点是子会话目录，跟着它会话一起归档。
/// （`0600`：里面是它的 system prompt，不该被别的用户读到。）
fn pass_secret_file(
    cmd: &mut tokio::process::Command,
    path: &Path,
    text: Option<&str>,
    flag: &str,
) -> Result<(), String> {
    let Some(text) = text.filter(|t| !t.trim().is_empty()) else {
        return Ok(());
    };
    crate::storage::write_tmp(path, text.as_bytes(), Some(0o600), true)
        .map_err(|e| format!("写不进 {}：{e}", path.display()))?;
    cmd.arg(flag).arg(path);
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
    storage: &crate::Storage,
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
    cmd.arg("-s")
        .arg(dir)
        .arg("--mode")
        .arg("json")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if mode == "resident" {
        cmd.arg("--resident");
    }
    // 让子进程自己把这几样写进它的账本（`session/state (runtime)`）—— 父不写子目录。
    cmd.env("PIE_TASK_ROOT", &storage.root)
        .env("PIE_TASK_GLOBAL", &storage.global)
        .env("PIE_TASK_PROMPT", &spec.text)
        // 重启要能还原**同一个角色**（`.pie/agents/<类型>.md` 带 tools + 配置覆盖），
        // 所以类型名也由子进程自己记进账本
        // 谁派的：逻辑全名（`chat-1/a1`）。层级 ID 靠它重建（磁盘是扁平的）
        .env("PIE_TASK_PARENT", &spec.parent)
        .env("PIE_TASK_MODE", mode);
    if let Some(agent) = spec.agent.as_deref() {
        cmd.env("PIE_TASK_AGENT", agent);
    }
    if let Some(tools) = spec.tools.as_deref() {
        cmd.env("PIE_TASK_TOOLS", tools);
        cmd.arg("--tools").arg(tools);
    }
    if let Some(ws) = spec.workspace.as_deref() {
        cmd.arg("-w").arg(ws);
    }
    // 子进程配置：**继承父的生效配置**（+ agent 定义的覆盖），落成它自己的 `config.toml`，
    // 用 `-c <文件>` 交给它（数据根通过 PIE_TASK_ROOT 和 PIE_TASK_GLOBAL 传递）。
    pass_secret_file(
        &mut cmd,
        &dir.join("config.toml"),
        spec.config.as_deref(),
        "-c",
    )?;
    // 追加的 system prompt（`agent` 定义的正文）：落成文件再传。
    pass_secret_file(
        &mut cmd,
        &dir.join("agent-system.md"),
        spec.system.as_deref(),
        "--append-system-prompt",
    )?;
    // 独立进程组：`cancel` 用 `killpg` 一次收掉孙进程。
    // ⚠ **不能用 `tools::grouped`**：它带 `dup2(1, 2)`（把 stderr 并进 stdout，那是给 bash 用的），
    // 而这里要的是干净的 stdout —— `--mode json` 只该有一行 JSON，混进错误信息就没法解析。
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        cmd.as_std_mut().process_group(0);
    }

    // 任意任务正文（包括以 - 开头的列表）都作为一个位置参数。
    cmd.arg("--").arg(&spec.text);
    #[cfg(windows)]
    let spawned = crate::cancel::windows::spawn(&mut cmd, true);
    #[cfg(not(windows))]
    let spawned = cmd.spawn().map(|child| (child, ()));
    let (mut child, _job) = spawned.map_err(|e| {
        format!("起不了 subagent（{exe}）: {e}；`[tools.task] _pie` 可以指到 pie 的路径")
    })?;
    let pid = child.id().unwrap_or(0);
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    // 起来了才敢说 Running：**先改状态再挂 watcher**，否则一个秒退的子进程
    // （watcher 先把它设成 Done）会被调用方的“Running”盖回去。
    *state.lock_ok() = State::Running;

    let watch_id = id.to_string();
    let watch_dir = dir.to_path_buf();
    let resident = spec.mode == "resident";
    let state_for_watch = Arc::clone(&state);
    let ended_for_watch = Arc::clone(&ended);
    let tasks_for_watch = Arc::clone(tasks);
    // 后台读输出 + 等退出：不读会把管道的 64 KiB 写满，子进程直接卡死。
    tokio::spawn(async move {
        #[cfg(windows)]
        let _job = _job;
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let status = {
            let pipes = async {
                tokio::join!(drain(stdout, &mut out), drain(stderr, &mut err));
            };
            tokio::pin!(pipes);
            let activity = async {
                let mut idle = false;
                loop {
                    tokio::time::sleep(Duration::from_millis(400)).await;
                    let next = idle_marker(&watch_dir);
                    if next != idle {
                        idle = next;
                        tasks_for_watch.report(&watch_id, if idle { "idle" } else { "running" });
                    }
                }
            };
            tokio::select! {
                _=activity,if resident=>unreachable!(),
                _ = &mut pipes => child.wait().await,
                status = child.wait() => {
                    // 孙进程可能还持有写端。保留已读结果，不能让已退出的任务一直占槽。
                    let _ = tokio::time::timeout(std::time::Duration::from_millis(500), pipes).await;
                    status
                }
            }
        };
        let out = String::from_utf8_lossy(&out);
        let err = String::from_utf8_lossy(&err);
        // 先记结束时刻（耗时口径：`ended - started`），再改状态
        *ended_for_watch.lock_ok() = Some(Instant::now());
        {
            let mut slot = state_for_watch.lock_ok();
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
        let label = state_for_watch.lock_ok().label();
        tasks_for_watch.report(&watch_id, label);
        // 空出一个槽位 → 按队列顺序起下一条
        pump(&tasks_for_watch);
    });

    Ok(pid)
}

pub(crate) fn started_message(id: &str, pid: u32, mode: &str, dir: &Path, tasks: &Tasks) -> String {
    let hint = if mode == "resident" {
        format!(
            "常驻（等 inbox）：递话 `task send ids=[\"{id}\"] text=…` → `task wait ids=[\"{id}\"]` 等它对这一句的回复\
             （默认最多等 {RESIDENT_WAIT_SECS}s）；看轨迹 `task info id={id}`；停 `task cancel ids=[\"{id}\"]`"
        )
    } else {
        format!(
            "看进度 `task info id={id}`；收结果 `task wait ids=[\"{id}\"]`（不给 ids = 等任意一条）；\
             递话 `task send ids=[\"{id}\"] text=…`"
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
async fn drain<R: tokio::io::AsyncRead + Unpin>(reader: Option<R>, buf: &mut Vec<u8>) {
    let Some(mut reader) = reader else {
        return;
    };
    use tokio::io::AsyncReadExt;
    // 上限：`--mode json` 只有一行，stderr 才可能啰嗦；1 MiB 足够且防爆内存。
    let _ = (&mut reader).take(1024 * 1024).read_to_end(buf).await;
    // 达到保留上限后继续排空管道，避免长活进程下一次输出收到 broken pipe。
    if buf.len() == 1024 * 1024 {
        let _ = tokio::io::copy(&mut reader, &mut tokio::io::sink()).await;
    }
}

/// `--mode json` 的那一行 → `(answer, usage)`。
fn parse_answer(out: &str) -> Option<(String, Value)> {
    let line = out.lines().rev().find(|l| !l.trim().is_empty())?;
    let v: Value = serde_json::from_str(line).ok()?;
    let answer = v.get("answer")?.as_str()?.to_string();
    Some((answer, v.get("usage").cloned().unwrap_or(Value::Null)))
}
