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

impl Tool for Task {
    async fn call(self, ctx: Ctx) -> ToolResult {
        let tasks: Arc<Tasks> = ctx.state.get_or_init(Tasks::default);
        match self.action.as_str() {
            "spawn" => spawn(self, &ctx, &tasks).await,
            "list" => Ok(list(&tasks)),
            "status" => status(self, &tasks),
            "wait" => wait(self, &tasks).await,
            "cancel" => cancel(self, &tasks),
            other => Ok(ToolOutput::failure(format!(
                "未知 action {other:?}（spawn / list / wait / cancel）"
            ))),
        }
    }
}

async fn spawn(task: Task, ctx: &Ctx, tasks: &Arc<Tasks>) -> ToolResult {
    let Some(prompt) = task.prompt.filter(|p| !p.trim().is_empty()) else {
        return Ok(ToolOutput::failure("spawn 需要 prompt"));
    };
    let name = task.name.unwrap_or_else(|| tasks.next_name());
    let children = task
        ._children
        .map(PathBuf::from)
        .or_else(|| ctx.session_dir.as_ref().map(|d| d.join("children")))
        .unwrap_or_else(|| ctx.session.cwd.join(".pie").join("tasks"));
    let dir = children.join(&name);
    if let Err(e) = std::fs::create_dir_all(&dir) {
        return Ok(ToolOutput::failure(format!(
            "子会话目录建不出来 {}: {e}",
            dir.display()
        )));
    }
    let exe = task
        ._pie
        .or_else(|| {
            std::env::current_exe()
                .ok()
                .map(|p| p.display().to_string())
        })
        .unwrap_or_else(|| "pie".to_string());

    let mut cmd = tokio::process::Command::new(&exe);
    cmd.arg("-p")
        .arg(&prompt)
        .arg("-s")
        .arg(&dir)
        .arg("--mode")
        .arg("json")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(tools) = &task.tools {
        cmd.arg("--tools").arg(tools);
    }
    if let Some(ws) = &task.workspace {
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

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => {
            return Ok(ToolOutput::failure(format!(
                "起不了 subagent（{exe}）: {e}；`[tools.task] _pie` 可以指到 pie 的路径"
            )));
        }
    };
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
    Ok(ToolOutput::text(format!(
        "{id} started（pid {pid}）→ {}\n看进度 `task status id={id}`；收结果 `task wait id={id}`；递话 `mail to={id}`",
        dir.display()
    )))
}

fn list(tasks: &Tasks) -> ToolOutput {
    let map = tasks.map.lock().unwrap_or_else(|e| e.into_inner());
    if map.is_empty() {
        return ToolOutput::text("（没有 task）");
    }
    let mut lines = Vec::new();
    for h in map.values() {
        let state = h.state.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let elapsed = h.started.elapsed().as_secs();
        lines.push(format!(
            "{}  {:8}  {:>4}s  {}",
            h.id,
            state.label(),
            elapsed,
            h.session_dir.display()
        ));
    }
    ToolOutput::text(lines.join("\n"))
}

/// `status`：看一个 task 现在在干什么 —— **读它的会话轨迹尾巴**，不需要子 agent 配合。
fn status(task: Task, tasks: &Tasks) -> ToolResult {
    let Some(id) = task.id else {
        return Ok(ToolOutput::failure("status 需要 id"));
    };
    let map = tasks.map.lock().unwrap_or_else(|e| e.into_inner());
    let Some(h) = map.get(&id) else {
        return Ok(ToolOutput::failure(format!("没有这个 task: {id}")));
    };
    let state = h.state.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let mut out = format!(
        "{id}  {}  {}s  → {}\n",
        state.label(),
        h.started.elapsed().as_secs(),
        h.session_dir.display()
    );
    out.push_str(&progress_of(&h.session_dir));
    Ok(ToolOutput::text(out))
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

async fn wait(task: Task, tasks: &Arc<Tasks>) -> ToolResult {
    let Some(id) = task.id else {
        return Ok(ToolOutput::failure("wait 需要 id"));
    };
    let state = {
        let map = tasks.map.lock().unwrap_or_else(|e| e.into_inner());
        let Some(h) = map.get(&id) else {
            return Ok(ToolOutput::failure(format!("没有这个 task: {id}")));
        };
        Arc::clone(&h.state)
    };
    // 默认**不限时**：task 本来就该是长活，拦一个莫名其妙的 10 分钟只会逼人重跑。
    let secs = task.timeout_seconds.unwrap_or(0);
    let deadline = if secs == 0 {
        None
    } else {
        Some(Instant::now() + Duration::from_secs(secs))
    };
    loop {
        let current = state.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if current.finished() {
            return Ok(render(&id, &current));
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Ok(ToolOutput::text(format!(
                "{id} 还在跑（等满 {secs}s）：先用 task list 看，稍后再 wait"
            ))
            .with_status(Status::Success));
        }
        tokio::time::sleep(POLL).await;
    }
}

fn cancel(task: Task, tasks: &Arc<Tasks>) -> ToolResult {
    let Some(id) = task.id else {
        return Ok(ToolOutput::failure("cancel 需要 id"));
    };
    let map = tasks.map.lock().unwrap_or_else(|e| e.into_inner());
    let Some(h) = map.get(&id) else {
        return Ok(ToolOutput::failure(format!("没有这个 task: {id}")));
    };
    crate::cancel::kill_group(h.pid, crate::cancel::SIGKILL);
    *h.state.lock().unwrap_or_else(|e| e.into_inner()) = State::Cancelled;
    Ok(ToolOutput::text(format!("{id} cancelled（pid {}）", h.pid)))
}

fn render(id: &str, state: &State) -> ToolOutput {
    match state {
        State::Done { answer, usage } => ToolOutput::text(format!(
            "{id} done\n\n{answer}\n\nusage: {}",
            usage
                .get("calls")
                .and_then(Value::as_u64)
                .map(|c| format!("{c} calls"))
                .unwrap_or_else(|| usage.to_string())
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
