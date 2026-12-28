//! 每个会话按工具注册名懒启动独立的 IPython 进程。同名调用串行，异名调用互不阻塞。
//! 也可直接使用 [`PythonRepl::execute`]，无需注册工具。
//! 传输、取消和重启由 [`host`] 负责。协议见 `driver.py`。

pub mod host;

use std::sync::Arc;
use std::time::Duration;

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;
use tokio::sync::Mutex as AsyncMutex;

use self::host::{DEFAULT_PYTHON, Interrupt, Outcome, PyHost, Spec};
use crate::cancel::{CANCEL_TEXT, SIGINT};
use crate::tools::{
    Ctx, Header, Limits, Registry, Status, ToolBody, ToolError, ToolOutput, ToolResult,
};

/// 驱动脚本正文（编译期嵌入；它自己用 IPython 的 `InteractiveShell`）。
const DRIVER: &str = include_str!("driver.py");

/// 中断后等驱动回帧的宽限（超时路径用：及时停了就保住状态，停不住才杀）。
const INTERRUPT_GRACE: Duration = Duration::from_secs(3);

#[derive(Default, Deserialize, JsonSchema)]
struct ReplArgs {
    /// 要执行的 Python 代码（可多行；和往 IPython 里敲的一样，支持 `%` 魔法与 `!shell`）
    pub code: String,
    /// 超时秒数（可选；缺省 [`crate::tools::DEFAULT_TIMEOUT_SECS`]，`0` = 不限时）。
    /// `[tools.defaults.<name>] timeout_seconds = N` 会给它一个默认值（模型显式给的优先）。
    pub timeout_seconds: Option<i64>,
    /// 私有参数：解释器（缺省 `[python] interpreter`，没配则 `python3` / Windows `python`；
    /// IPython 装在别的 venv 就指过去；开头的 `~` 会展开成 $HOME）
    #[schemars(skip)]
    pub _python: Option<String>,
    /// 私有参数：输出行/字节上限（超限只留开头 + 落盘全文）
    #[schemars(skip)]
    pub _max_lines: Option<i64>,
    #[schemars(skip)]
    pub _max_bytes: Option<i64>,
    /// 私有参数：覆盖驱动脚本正文（测试用假驱动；正常别配）
    #[schemars(skip)]
    pub _driver: Option<String>,
}

/// 按注册名隔离解释器，初始化代码在每个新进程内执行一次。
#[derive(Default)]
pub struct PythonRepl {
    description: String,
    init: String,
    system_note: Option<String>,
    send_images: bool,
    interpreter: Option<String>,
    fallback_interpreter: Option<String>,
    standalone: std::sync::OnceLock<Ctx>,
}

impl PythonRepl {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn description(mut self, text: impl Into<String>) -> Self {
        self.description = text.into();
        self
    }

    pub fn init(mut self, code: impl Into<String>) -> Self {
        self.init = code.into();
        self
    }

    pub fn system_note(mut self, text: impl Into<String>) -> Self {
        self.system_note = Some(text.into());
        self
    }

    pub fn send_images(mut self, enabled: bool) -> Self {
        self.send_images = enabled;
        self
    }

    pub fn interpreter(mut self, python: impl Into<String>) -> Self {
        self.interpreter = Some(python.into());
        self
    }

    /// 仅在工具参数和用户配置均未指定解释器时使用。
    pub fn fallback_interpreter(mut self, python: impl Into<String>) -> Self {
        self.fallback_interpreter = Some(python.into());
        self
    }

    /// 生成可供独立 PyHost 使用的持久 IPython 驱动。
    pub fn script(&self) -> String {
        let init = serde_json::to_string(&self.init).unwrap();
        DRIVER.replace("# PIE_INIT", &format!("exec({init}, shell.user_ns)"))
    }

    /// 直接执行一个单元格，同一实例共享解释器。异常见返回值的 status 和正文。
    pub async fn execute(&self, code: impl Into<String>) -> ToolResult {
        let ctx = self.standalone.get_or_init(|| Ctx::default().named("repl"));
        ReplArgs {
            code: code.into(),
            _python: self.interpreter.clone(),
            ..Default::default()
        }
        .run(
            ctx.clone(),
            &self.script(),
            self.send_images,
            self.fallback_interpreter.as_deref(),
        )
        .await
    }

    /// 按工具名注册独立 REPL，Python 端的变量名由 init 决定。
    pub fn register(self, registry: Registry, name: &str) -> Registry {
        assert!(crate::tools::valid_tool_name(name), "无效的工具名: {name}");
        let (_, parameters) = crate::tools::schema_of::<ReplArgs>();
        let script: Arc<str> = self.script().into();
        let interpreter = self.interpreter;
        let fallback = self.fallback_interpreter;
        let send_images = self.send_images;
        let registry = registry.with_dynamic(
            name,
            &self.description,
            parameters,
            Arc::new(move |args, ctx| {
                let script = script.clone();
                let interpreter = interpreter.clone();
                let fallback = fallback.clone();
                Box::pin(async move {
                    let mut args: ReplArgs = serde_json::from_value(args)
                        .map_err(|e| ToolError(format!("参数解析失败: {e}")))?;
                    args._python = args._python.or(interpreter);
                    args.run(ctx, &script, send_images, fallback.as_deref())
                        .await
                })
            }),
        );
        registry.with_static_note(name, self.system_note)
    }
}

type HostSlot = Arc<AsyncMutex<Option<Arc<PyHost>>>>;

#[derive(Default)]
struct ReplSessions(AsyncMutex<std::collections::HashMap<String, HostSlot>>);

/// 驱动回的一帧。
#[derive(Deserialize, Default)]
struct Reply {
    #[serde(default)]
    stdout: String,
    #[serde(default)]
    stderr: String,
    #[serde(default)]
    error: Option<String>,
    /// 本次执行产出的图片绝对路径（matplotlib 或 emit_image）。
    #[serde(default)]
    images: Vec<String>,
}

impl ReplArgs {
    async fn run(
        self,
        ctx: Ctx,
        script: &str,
        send_images: bool,
        fallback: Option<&str>,
    ) -> ToolResult {
        let Self {
            code,
            timeout_seconds,
            _python,
            _max_lines,
            _max_bytes,
            _driver,
        } = self;

        // 空代码不启动解释器（别为个空串把 IPython 拉起来）。
        if code.trim().is_empty() {
            return Ok(ToolOutput::text(""));
        }
        let name = &ctx.call.name;
        let python = _python
            .or_else(|| ctx.config.python_interpreter())
            .unwrap_or_else(|| fallback.unwrap_or(DEFAULT_PYTHON).to_string());
        let python = crate::config::expand_tilde(&python);
        let mut spec = Spec::new(name, &python, _driver.as_deref().unwrap_or(script));
        spec.cwd = Some(ctx.session.cwd.clone());
        if let Some(path) = ctx.transcript() {
            // 解释器的 `history()` 读活的 `session.jsonl`（`Ctx::transcript()` 从会话目录派生）
            spec.env
                .push(("PIE_TRANSCRIPT".to_string(), path.display().to_string()));
        }
        // 账本中的节点位于 `<宿主会话>/children/<工具名>`。`/tab`、`/info`、`/task`
        // 靠的是这个目录里有一条 `session/state (runtime)`（driver 写）：
        //   - `PIE_RUN_DIR`：那个目录。按工具注册名隔离 —— 父目录本身唯一，重启接回同一个节点；
        //   - `PIE_PARENT`：宿主会话的逻辑全名（树靠它拼层级）。
        if let Some(dir) = ctx.session_dir() {
            spec.env.push((
                "PIE_RUN_DIR".to_string(),
                dir.join("children").join(name).display().to_string(),
            ));
            spec.env.push((
                "PIE_PARENT".to_string(),
                crate::tree::logical_id(&ctx.config.storage.sessions(), dir),
            ));
        }
        // 暂存会话首次保存后目录会变，不能一直沿用解释器启动时的路径。
        let payload = json!({
            "code": code,
            "transcript": ctx.transcript().map(|p| p.display().to_string()),
            "run_dir": ctx.session_dir().map(|dir| dir.join("children").join(name).display().to_string()),
        });
        // 超时与 bash 同一套口径：参数 `timeout_seconds`（模型给的 / 配置注入的默认值）> 缺省；
        // `0` / 负数 = 不限时。
        let timeout = crate::tools::effective_timeout(timeout_seconds, None);
        let secs = timeout.map_or(0, |t| t.as_secs() as i64);
        let deadline = timeout.and_then(|t| tokio::time::Instant::now().checked_add(t));
        // 取消/超时都先 `SIGINT`：解释器能把 `KeyboardInterrupt` 变成一帧回执，状态保住。
        let interrupt = Interrupt {
            sig: SIGINT,
            grace: INTERRUPT_GRACE,
        };

        // 只在取槽时锁住映射，跨 await 仅持有该工具自己的解释器锁。
        let sessions = ctx.state.get_or_init(ReplSessions::default);
        let slot = sessions
            .0
            .lock()
            .await
            .entry(name.clone())
            .or_default()
            .clone();
        let not_started = || {
            ToolOutput::text(format!("[{name}] 等待解释器超过 {secs}s，代码未执行"))
                .with_status(Status::Timeout { secs })
        };
        let cancelled = || ToolOutput::text(CANCEL_TEXT).cancelled();
        let guard = tokio::select! {
            biased;
            reason = host::stopped(ctx.cancel.as_ref(), deadline) => return Ok(match reason {
                Outcome::Cancelled => cancelled(),
                _ => not_started(),
            }),
            ready = async {
                let mut guard = slot.lock().await;
                if guard.is_none() {
                    let (host, _) = PyHost::start(&spec).await.map_err(ToolError)?;
                    *guard = Some(host);
                }
                Ok::<_, ToolError>(guard)
            } => ready?,
        };
        let host = guard.as_ref().expect("已启动解释器");
        let key = ctx.stream_key().to_string();
        let ui = ctx.state.ui.clone();
        host.on_event(Arc::new(move |value: &serde_json::Value| {
            if value.get("event").and_then(serde_json::Value::as_str) == Some("stream")
                && let Some(chunk) = value.get("chunk").and_then(serde_json::Value::as_str)
            {
                ui.stream(&key, chunk.to_owned());
            }
        }));
        let outcome = host
            .request(payload, ctx.cancel.as_ref(), deadline, interrupt)
            .await
            .map_err(ToolError)?;
        let render = |value| {
            let reply = serde_json::from_value::<Reply>(value)
                .map_err(|e| ToolError(format!("[{name}] 解释器返回了非法回执: {e}")))?;
            Ok::<_, ToolError>(format_reply(
                reply,
                &ctx,
                _max_lines,
                _max_bytes,
                send_images,
            ))
        };
        match outcome {
            Outcome::Reply(value) => render(value),
            Outcome::Cancelled => Ok(cancelled()),
            Outcome::NotStarted => Ok(not_started()),
            Outcome::TimedOut(reply) => {
                let out = match reply {
                    Some(value) => render(value)?,
                    None => ToolOutput::text(format!(
                        "[{name}] 执行超过 {secs}s 仍未停下，解释器已结束（之前的变量丢失）"
                    )),
                };
                Ok(out.with_status(Status::Timeout { secs }))
            }
        }
    }
}

/// 把一帧回执拼成工具输出：stdout / stderr / traceback 依次接上；超限则头部截断 + 落盘。
fn format_reply(
    reply: Reply,
    ctx: &Ctx,
    max_lines: Option<i64>,
    max_bytes: Option<i64>,
    send_images: bool,
) -> ToolOutput {
    // 统一保存临时图，send_images 决定是否交给会话的图片通道投递。
    let mut figures: Vec<String> = Vec::new();
    let mut attachments = Vec::new();
    for src in &reply.images {
        let Ok(data) = std::fs::read(src) else {
            continue;
        };
        let (ext, mime) = if data.starts_with(&[0xff, 0xd8, 0xff]) {
            (".jpg", "image/jpeg")
        } else {
            (".png", "image/png")
        };
        match ctx.config.storage.store(
            ctx.session_dir(),
            crate::config::StoreType::Blob { data: &data, ext },
        ) {
            Ok(path) => {
                figures.push(path.display().to_string());
                if send_images {
                    attachments.push(crate::tools::Attachment::Image {
                        path,
                        mime: mime.into(),
                        size: data.len() as u64,
                        dim: None,
                    });
                    continue;
                }
                attachments.push(crate::tools::Attachment::Preview(
                    crate::llm::InputAttachment {
                        id: path
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .into_owned(),
                        name: format!("图 {}{ext}", figures.len()),
                        mime: mime.into(),
                        size: data.len(),
                    },
                ));
            }
            Err(e) => crate::notice::warn(format!("{} 图副本写入失败: {e}", ctx.call.name)),
        }
    }
    let reply_errored = reply.error.is_some();
    let mut body = String::new();
    for part in [
        reply.stdout.as_str(),
        reply.stderr.as_str(),
        reply.error.as_deref().unwrap_or(""),
    ] {
        if part.is_empty() {
            continue;
        }
        if !body.is_empty() && !body.ends_with('\n') {
            body.push('\n');
        }
        body.push_str(part);
    }

    for (i, path) in figures.iter().enumerate() {
        if !body.is_empty() && !body.ends_with('\n') {
            body.push('\n');
        }
        body.push_str(&format!("（图 {} 已存盘：{path}）", i + 1));
    }

    // 单元格输出一旦被消费就没了（不可再生）→ 超限把**全文**落盘、正文只留头段预览
    // （截断/落盘/指针的规矩都在 `ToolBody::fit` 里一处；落盘前缀取 `ctx.call.name`）。
    ToolOutput {
        // **不带头区**（2026-12-09）：`exec` / `defined` / `new` 那三行没信息量（模型自己写的代码，
        // 它知道里面有什么），反而每次调用都吃一段上下文。正文就是唯一的结果。
        headers: Header::new(),
        body: ToolBody::fit(
            ctx,
            &body,
            Limits {
                lines: max_lines,
                bytes: max_bytes,
            },
        ),
        attachments,
        // 代码抛异常（driver 给了 traceback）= 这次调用失败，界面标 ✗
        status: if reply_errored {
            Status::Failed
        } else {
            Status::Success
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cancel::Cancel;
    use crate::config::Storage;
    use crate::tools::Registry;
    use serde_json::json;
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};

    /// 假驱动：不依赖 IPython，只按协议回帧。`call#N` 里的 N 证明**进程被复用**。
    const FAKE: &str = r#"
import json, os, sys, time
inp = os.fdopen(os.dup(sys.stdin.fileno()), "r", encoding="utf-8", buffering=1)
out = os.fdopen(os.dup(sys.stdout.fileno()), "w", encoding="utf-8", buffering=1)
out.write(json.dumps({"ready": True}) + "\n"); out.flush()
count = 0
while True:
    line = inp.readline()
    if not line:
        break
    request = json.loads(line)
    rid = request.get("id")
    code = request.get("code", "")
    count += 1
    if code == "stall":
        time.sleep(10)
    if code == "stderr":
        payload = {"stdout": "", "stderr": "oops\n", "error": None}
    elif code == "error":
        payload = {"stdout": "", "stderr": "", "error": "ValueError: boom"}
    elif code.startswith("events:"):
        # 先发一帧不带 id 的 stream 事件，再回那一帧带 id 的应答：验证事件不会打乱 id 配对
        payload = {"stdout": "done\n", "stderr": "", "error": None}
        out.write(json.dumps({"event": "stream", "stream": "stdout", "chunk": "tick\n"}) + "\n")
        out.flush()
    elif code.startswith("ns:"):
        # 一段足够长的输出（测截断）
        payload = {"stdout": "".join("line%d\n" % i for i in range(1, 20)),
                   "stderr": "", "error": None}
    else:
        payload = {"stdout": "call#%d: %s\n" % (count, code), "stderr": "", "error": None}
    payload["id"] = rid
    out.write(json.dumps(payload) + "\n"); out.flush()
"#;

    /// 一启动就报错退出的假驱动（模拟「解释器里没装 IPython」）。
    const CRASH: &str = r#"
import sys
sys.stderr.write("ModuleNotFoundError: No module named 'IPython'\n")
sys.exit(3)
"#;

    /// 把「输入 code」当成一个文件路径回帧的假驱动：用它验证**图从临时目录转存进 `files/`**
    /// （不依赖 IPython / matplotlib）。
    const FAKE_IMAGES: &str = r#"
import json, os, sys
inp = os.fdopen(os.dup(sys.stdin.fileno()), "r", encoding="utf-8", buffering=1)
out = os.fdopen(os.dup(sys.stdout.fileno()), "w", encoding="utf-8", buffering=1)
out.write(json.dumps({"ready": True}) + "\n"); out.flush()
while True:
    line = inp.readline()
    if not line:
        break
    request = json.loads(line)
    path = str(request.get("code", "")).strip()
    images = [path] if os.path.isfile(path) else []
    payload = {"id": request.get("id"), "stdout": "", "stderr": "", "error": None, "images": images}
    out.write(json.dumps(payload) + "\n"); out.flush()
"#;

    /// 有 python3 才跑（本工具本来就要解释器；没有就跳过）。
    fn python3() -> Option<&'static str> {
        let ok = std::process::Command::new(DEFAULT_PYTHON)
            .args(["-c", "pass"])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        ok.then_some(DEFAULT_PYTHON)
    }

    fn tempdir(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("pie-repl-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn registry() -> Registry {
        crate::tools::exec::register(Registry::empty(HashMap::new()), "exec")
    }

    fn ctx_at(tmp: &Path) -> Ctx {
        let mut ctx = Ctx::default()
            .in_session(&tmp.join("session"))
            .named("exec");
        Arc::make_mut(&mut ctx.config).storage = Storage::at(tmp);
        ctx
    }

    async fn run_code(reg: &Registry, ctx: &Ctx, py: &str, code: &str) -> ToolOutput {
        let args = json!({"code": code, "_python": py, "_driver": FAKE});
        reg.dispatch("exec", &args, ctx.clone()).await.unwrap()
    }

    #[tokio::test]
    async fn state_persists_within_a_session_only() {
        let Some(py) = python3() else { return };
        let tmp = tempdir("state");
        let reg = registry();
        let ctx = ctx_at(&tmp);

        let a = run_code(&reg, &ctx, py, "hello").await;
        let b = run_code(&reg, &ctx, py, "world").await;
        assert!(a.to_text().starts_with("call#1:"), "{a:?}");
        assert!(
            b.to_text().starts_with("call#2:"),
            "同一会话应复用同一进程: {b:?}"
        );

        // 另一个会话（另一个 state）→ 全新进程
        let other = ctx_at(&tmp);
        let c = run_code(&reg, &other, py, "hello").await;
        assert!(
            c.to_text().starts_with("call#1:"),
            "新会话应是新进程: {c:?}"
        );
    }

    #[tokio::test]
    async fn stderr_and_traceback_are_joined_into_the_body() {
        let Some(py) = python3() else { return };
        let reg = registry();
        let ctx = ctx_at(&tempdir("body"));

        let e = run_code(&reg, &ctx, py, "stderr").await;
        assert_eq!(e.to_text(), "oops\n");
        let t = run_code(&reg, &ctx, py, "error").await;
        assert_eq!(t.to_text(), "ValueError: boom");
        // 异常是 REPL 的正常输出，不是工具失败（dispatch 返回 Ok）
    }

    /// **事件帧不影响应答**：驱动先发一帧 `stream`（不带 `id`），再回那一帧带 `id` 的应答 ——
    /// `request` 必须照旧拿到自己的应答（事件走的是另一条路，不参与 `id` 配对）。
    #[tokio::test]
    async fn event_frames_do_not_disturb_the_reply() {
        let Some(py) = python3() else { return };
        let reg = registry();
        let ctx = ctx_at(&tempdir("events"));
        let out = run_code(&reg, &ctx, py, "events:any").await;
        assert_eq!(out.to_text(), "done\n", "{out:?}");
    }

    /// `exec` **不带头区**（`exec`/`defined`/`new` 那三行已删）：正文就是全部结果。
    #[tokio::test]
    async fn no_header_block_at_all() {
        let Some(py) = python3() else { return };
        let reg = registry();
        let ctx = ctx_at(&tempdir("ns"));

        let out = run_code(&reg, &ctx, py, "hello").await;
        let text = out.to_text();
        assert!(out.headers.is_empty(), "不该有头区：{out:?}");
        assert!(
            !text.starts_with("header!"),
            "正文里也不该出现 header 块：{text:?}"
        );
        assert!(text.starts_with("call#"), "{text:?}");
    }

    /// 输出超限落盘时：头区里只有**指针**（`lines`/`total`/`saved`），不再有解释器状态那几行。
    #[tokio::test]
    async fn spill_keeps_only_the_pointer_header() {
        let Some(py) = python3() else { return };
        let tmp = tempdir("ns-spill");
        let reg = registry();
        let ctx = ctx_at(&tmp);

        let args = json!({
            "code": "ns:long", "_python": py, "_driver": FAKE, "_max_lines": 2
        });
        let out = reg.dispatch("exec", &args, ctx.clone()).await.unwrap();
        let text = out.to_text();
        assert!(text.starts_with("header! {"), "{out:?}");
        let (headers, _) = crate::header::split_header_body(&text);
        assert!(
            !headers.iter().any(|(k, _)| k == "exec"),
            "解释器状态不再进头区：{out:?}"
        );
        assert!(text.contains("\"saved\""), "落盘指针还在：{out:?}");
        assert!(
            out.to_text().contains("line1\nline2\n"),
            "只留开头两行：{out:?}"
        );
        assert!(out.body.spill.is_some());
    }

    /// 真驱动要 IPython（系统 `python3` 通常没有）→ 优先 `pie setup` 建的 `~/.pie/envs/base`
    /// （旧的手工约定 `~/.pie/repl` 仍然认），再退到 `python3`。
    fn python_with_ipython() -> Option<String> {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let candidates = [".pie/envs/base/bin/python", ".pie/repl/bin/python"];
        candidates
            .into_iter()
            .filter_map(|rel| {
                home.clone()
                    .map(|h| h.join(rel).to_string_lossy().into_owned())
            })
            .chain([DEFAULT_PYTHON.to_string()])
            .find(|py| {
                std::process::Command::new(py)
                    .args(["-c", "import IPython"])
                    .status()
                    .map(|s| s.success())
                    .unwrap_or(false)
            })
    }

    /// 跑**真驱动**（不传 `_driver`）——`history()` 那条路只有真解释器才有。
    async fn run_code_real(reg: &Registry, ctx: &Ctx, py: &str, code: &str) -> ToolOutput {
        let args = json!({"code": code, "_python": py});
        reg.dispatch("exec", &args, ctx.clone()).await.unwrap()
    }

    /// `history()`：解释器里能拿到**本会话的完整转录**，压缩指针默认展开。
    #[tokio::test]
    async fn history_reads_the_session_file_and_expands_compaction() {
        let Some(py) = python_with_ipython() else {
            return;
        };
        let tmp = tempdir("history");
        // V4 主日志保留原消息。归档缺失也能查看工具调用和全文指针。
        let session_dir = tmp.join("session");
        std::fs::create_dir_all(&session_dir).unwrap();
        let mut lines = vec![
            json!({"type":"session/header","format":4,"id":"s","timestamp":"0","cwd":"."})
                .to_string(),
        ];
        for (i,mut row) in [
            json!({"type":"message/user","content":"第一问"}),
            json!({"type":"message/assistant","tool_calls":[{"id":"c1","type":"function","function":{"name":"exec","arguments":"{\"code\": \"df = 42\"}"}}]}),
            json!({"type":"message/tool","name":"exec","call_id":"c1","content":"42"}),
            json!({"type":"compaction/turn","range":["e2","e3"],"text":"42","folded":2,"path":"missing"}),
            json!({"type":"message/user","content":"第二\u{2028}问"}),
            json!({"type":"message/tool","name":"bash","call_id":"c2","content":"<head>","spill":"/tmp/全文.txt"}),
            json!({"type":"message/assistant","content":"error"}),
            json!({"type":"message/drop","target":"e7"}),
        ].into_iter().enumerate(){
            row["id"]=json!(format!("e{}",i+1));
            row["timestamp"]=json!("0");
            if i>0{row["parent_id"]=json!(format!("e{i}"));}
            lines.push(row.to_string());
        }
        std::fs::write(
            session_dir.join(crate::entry::FILE),
            lines.join("\n") + "\n",
        )
        .unwrap();

        use std::io::Write;
        std::fs::OpenOptions::new()
            .append(true)
            .open(session_dir.join(crate::entry::FILE))
            .unwrap()
            .write_all(b"{\"type\":\"message/user\",\"content\":\"\xe4")
            .unwrap();
        let reg = registry();
        let ctx = ctx_at(&tmp);
        let out = run_code_real(
            &reg,
            &ctx,
            &py,
            "print([(e['role'], e['turn']) for e in history()])\n\
             print(len(history(expand=False)), len(history(turn=0)))\n\
             print(history()[1]['tool_calls'][0]['function']['arguments'])\n\
             print(history()[4]['full_output_path'])\n",
        )
        .await;

        // 展开后：user(0) + 归档里的 assistant(0)/tool(0) + user(1) + tool(1)
        assert!(
            out.to_text()
                .contains("[('user', 0), ('assistant', 0), ('tool', 0), ('user', 1), ('tool', 1)]"),
            "{out:?}"
        );
        assert!(
            out.to_text().contains("4 3"),
            "expand=False 是压缩态（4 条）、turn=0 只那一轮（3 条）：{out:?}"
        );
        assert!(
            out.to_text().contains(r#"{"code": "df = 42"}"#),
            "归档里的代码要能被查到：{out:?}"
        );
        assert!(
            out.to_text().contains("/tmp/全文.txt"),
            "落盘全文的路径要带出来：{out:?}"
        );
    }

    /// 解释器里**不预置任何东西**（没有 `p`、没有 `progress`）：就是一个标准 Python REPL。
    /// 但 `<会话>/children/exec` 仍要在账本里（`/tab exec`、`/info`、`/task` 看得见）：
    /// 由驱动自己写一条 `session/state (runtime)`（不依赖 pie 绑定）。
    #[tokio::test]
    async fn a_plain_repl_without_injected_p_but_still_in_the_ledger() {
        let Some(py) = python_with_ipython() else {
            return;
        };
        let tmp = tempdir("announce");
        let reg = registry();
        let ctx = ctx_at(&tmp);
        let out = run_code_real(
            &reg,
            &ctx,
            &py,
            "print('p' in globals(), 'progress' in globals())",
        )
        .await;
        assert!(
            out.to_text().contains("False False"),
            "不该往命名空间里塞东西：{out:?}"
        );

        // 账本里的那个节点：`children/exec` 下有一条 runtime 记录（pid = 解释器进程）
        let exec_dir = tmp.join("session").join("children").join("exec");
        let rt = crate::tree::runtime(&exec_dir).expect("该写出 session/state (runtime)");
        assert!(rt.pid > 0, "pid = 解释器进程：{rt:?}");
        assert!(rt.inline, "不是能用 killpg 调度的 task：{rt:?}");
        assert!(
            rt.parent.is_some(),
            "parent = 宿主会话的逻辑全名（树靠它拼层级）：{rt:?}"
        );
    }

    #[tokio::test]
    async fn overflow_truncates_head_and_spills_full_text() {
        let Some(py) = python3() else { return };
        let tmp = tempdir("spill");
        let reg = registry();
        let ctx = ctx_at(&tmp);

        let args = json!({
            "code": "l1\nl2\nl3\nl4", "_python": py, "_driver": FAKE, "_max_lines": 2
        });
        let out = reg.dispatch("exec", &args, ctx.clone()).await.unwrap();
        assert!(out.to_text().starts_with("header! {"), "{out:?}");
        assert!(
            out.to_text().contains("\"saved\""),
            "落盘指针在头区: {out:?}"
        );
        assert!(
            out.to_text().contains("call#1: l1\nl2\n"),
            "只留开头两行: {out:?}"
        );
        let spill = out.body.spill.expect("应落盘");
        let full = std::fs::read_to_string(&spill).unwrap();
        assert!(full.contains("l4"), "落盘件应是全文: {full:?}");
        assert_eq!(spill.parent().unwrap(), tmp.join("session").join("context"));
    }

    #[tokio::test]
    async fn missing_interpreter_is_a_tool_error() {
        let reg = registry();
        let ctx = ctx_at(&tempdir("nointerp"));
        let args = json!({"code": "1", "_python": "definitely-not-an-interpreter-xyz"});
        let e = reg.dispatch("exec", &args, ctx).await.unwrap_err();
        assert!(e.0.contains("启动解释器失败"), "{:?}", e.0);
    }

    #[tokio::test]
    async fn lost_reply_never_replays_a_cell() {
        let Some(py) = python3() else { return };
        let tmp = tempdir("no-replay");
        let mark = tmp.join("calls");
        let driver = r#"
import json, sys
print("{}", flush=True)
msg = json.loads(sys.stdin.readline())
with open(msg["code"], "a", newline="") as log:
    log.write("ran\n")
"#;
        let args = json!({"code": mark, "_python": py, "_driver": driver});
        let err = registry()
            .dispatch("exec", &args, ctx_at(&tmp))
            .await
            .unwrap_err();
        assert!(err.0.contains("没有应答"), "{err:?}");
        assert_eq!(std::fs::read_to_string(mark).unwrap(), "ran\n");
    }

    #[tokio::test]
    async fn child_crash_surfaces_its_stderr() {
        let Some(py) = python3() else { return };
        let reg = registry();
        let ctx = ctx_at(&tempdir("crash"));
        let args = json!({"code": "1", "_python": py, "_driver": CRASH});
        let e = reg.dispatch("exec", &args, ctx).await.unwrap_err();
        assert!(e.0.contains("IPython"), "应带上子进程 stderr: {:?}", e.0);
    }

    #[tokio::test]
    async fn cancel_returns_the_cancel_sentinel() {
        let Some(py) = python3() else { return };
        let reg = registry();
        let cancel = Cancel::new();
        let mut ctx = ctx_at(&tempdir("cancel"));
        ctx.cancel = Some(cancel.clone());

        let c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            c.cancel();
        });
        let args = json!({"code": "stall", "_python": py, "_driver": FAKE});
        let out = reg.dispatch("exec", &args, ctx).await.unwrap();
        assert_eq!(out.body.content, CANCEL_TEXT);
        assert_eq!(out.status, Status::Cancelled);
    }

    #[tokio::test]
    async fn timeout_is_reported() {
        let Some(py) = python3() else { return };
        let reg = registry();
        let ctx = ctx_at(&tempdir("timeout"));
        let args = json!({"code": "stall", "_python": py, "_driver": FAKE, "timeout_seconds": 1});
        let out = reg.dispatch("exec", &args, ctx).await.unwrap();
        assert!(out.to_text().contains("超过 1s"), "{out:?}");
        assert_eq!(out.status, Status::Timeout { secs: 1 });
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cooperative_timeout_keeps_output_and_interpreter() {
        let Some(py) = python3() else { return };
        let reg = registry();
        let ctx = ctx_at(&tempdir("cooperative"));
        let driver = r#"
import json, sys, time
print("{}", flush=True)
for i, line in enumerate(sys.stdin):
    msg = json.loads(line)
    try:
        if i == 0:
            time.sleep(10)
    except KeyboardInterrupt:
        pass
    print(json.dumps({"id": msg["id"], "stdout": str(i)}), flush=True)
"#;
        let args = json!({"code":"run", "_python":py, "_driver":driver, "timeout_seconds":1});
        let out = reg.dispatch("exec", &args, ctx.clone()).await.unwrap();
        assert_eq!(out.status, Status::Timeout { secs: 1 });
        assert_eq!(out.body.content, "0");
        let next = reg.dispatch("exec", &args, ctx).await.unwrap();
        assert_eq!(next.status, Status::Success);
        assert_eq!(next.body.content, "1");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_job_interrupt_keeps_interpreter_and_restarts_on_hang() {
        let Some(py) = python_with_ipython() else {
            return;
        };
        let reg = registry();
        let ctx = ctx_at(&tempdir("windows-interrupt"));
        let first = run_code_real(&reg, &ctx, &py, "import os; x = 314; print(os.getpid())").await;
        assert_eq!(first.status, Status::Success, "{first:?}");
        for code in ["while True: pass", "import time; time.sleep(15)"] {
            let args = json!({"code":code, "_python":py, "timeout_seconds":1});
            let out = reg.dispatch("exec", &args, ctx.clone()).await.unwrap();
            assert_eq!(out.status, Status::Timeout { secs: 1 }, "{out:?}");
            let next = run_code_real(&reg, &ctx, &py, "import os; print(os.getpid())").await;
            assert_eq!(next.status, Status::Success, "{next:?}");
            if code.starts_with("while") {
                assert_eq!(next.body.content, first.body.content);
                assert_eq!(
                    run_code_real(&reg, &ctx, &py, "print(x)")
                        .await
                        .body
                        .content
                        .trim(),
                    "314"
                );
            } else {
                assert_ne!(next.body.content, first.body.content);
            }
        }
    }

    #[tokio::test]
    async fn cancel_during_handshake_does_not_wait_for_ready() {
        let Some(py) = python3() else { return };
        let reg = registry();
        let mut ctx = ctx_at(&tempdir("cancel-start"));
        let cancel = Cancel::new();
        ctx.cancel = Some(cancel.clone());
        let args = json!({"code":"run", "_python":py, "_driver":"import time; time.sleep(10)"});
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            cancel.cancel();
        });
        let out = tokio::time::timeout(Duration::from_secs(2), reg.dispatch("exec", &args, ctx))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(out.status, Status::Cancelled);
    }

    #[tokio::test]
    async fn real_driver_keeps_protocol_and_history_after_promotion() {
        let Some(py) = python_with_ipython() else {
            return;
        };
        let tmp = tempdir("promotion");
        let reg = registry();
        let mut ctx = ctx_at(&tmp);
        let args = json!({
            "code":"import os\nn = 42\nassert os.read(0, 1) == b''\n_ = os.write(1, b'noise')",
            "_python":py, "timeout_seconds":5
        });
        let first = reg.dispatch("exec", &args, ctx.clone()).await.unwrap();
        assert_eq!(first.status, Status::Success, "{first:?}");
        let dir = tmp.join("saved");
        std::fs::rename(ctx.session_dir().unwrap(), &dir).unwrap();
        std::fs::write(
            dir.join(crate::entry::FILE),
            concat!(
                "{\"role\":\"user\",\"content\":\"one\"}\n",
                "{\"role\":\"user\",\"synthetic\":true,\"content\":\"image\"}\n",
                "{\"role\":\"user\",\"content\":\"two\"}\n"
            ),
        )
        .unwrap();
        ctx = ctx.in_session(&dir);
        let out = run_code_real(&reg, &ctx, &py, "print(n, [m['turn'] for m in history()])").await;
        assert!(out.body.content.contains("42 [0, 0, 1]"), "{out:?}");
        assert!(!tmp.join("session").exists());
        let log = crate::entry::read(&dir.join("children/exec/session.jsonl")).unwrap();
        assert_eq!(
            crate::entry::walk(&log, None).unwrap().len(),
            log.entries.len()
        );
        assert!(
            std::fs::read_to_string(dir.join("children/exec/session.jsonl"))
                .unwrap()
                .contains("print(n,")
        );
    }

    #[tokio::test]
    async fn blocked_stdin_is_bounded_and_restarts_cleanly() {
        let Some(py) = python3() else { return };
        let reg = registry();
        let ctx = ctx_at(&tempdir("blocked-stdin"));
        let driver = r#"
import json, os, sys, time
path = os.environ['PIE_RUN_DIR']
print('{}', flush=True)
if not os.path.isdir(path):
    os.makedirs(path)
    warmup = json.loads(sys.stdin.readline())
    print(json.dumps({"id": warmup["id"], "stdout": "ready"}), flush=True)
    time.sleep(12)
msg = json.loads(sys.stdin.readline())
print(json.dumps({"id": msg["id"], "stdout": msg["code"]}), flush=True)
"#;
        // 将解释器冷启动与管道阻塞分开，确保一秒超时真正覆盖大请求写入。
        let mut args = json!({"code":"warmup", "_python":py, "_driver":driver});
        let ready = reg.dispatch("exec", &args, ctx.clone()).await.unwrap();
        assert_eq!(ready.body.content, "ready");
        args["code"] = json!("x".repeat(2_000_000));
        args["timeout_seconds"] = json!(1);
        let out = tokio::time::timeout(
            Duration::from_secs(4),
            reg.dispatch("exec", &args, ctx.clone()),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(out.status, Status::Timeout { secs: 1 });
        args["code"] = json!("fresh");
        args["timeout_seconds"] = json!(10);
        let next = reg.dispatch("exec", &args, ctx).await.unwrap();
        assert_eq!(next.body.content, "fresh");
    }

    /// driver 出的图是**临时** PNG → 工具层转存成 `files/file-<hash>.png`，并把**路径写进正文**
    /// （模型仍收到路径，界面通过同一份副本预览）。
    #[tokio::test]
    async fn driver_images_land_in_the_local_store() {
        let Some(py) = python3() else { return };
        let tmp = tempdir("images");
        let reg = registry();
        let ctx = ctx_at(&tmp);
        // 模拟 driver 落的临时图（内容不要求是真 PNG——工具层只读字节转存）
        let src = tmp.join("fig-tmp.png");
        std::fs::write(&src, b"fake-png-bytes").unwrap();

        let args = json!({
            "code": src.display().to_string(), "_python": py, "_driver": FAKE_IMAGES
        });
        let out = reg.dispatch("exec", &args, ctx).await.unwrap();
        let [crate::tools::Attachment::Preview(preview)] = &out.attachments[..] else {
            panic!("exec 图只供界面预览：{out:?}");
        };
        let text = out.to_text();
        assert!(text.contains("图 1 已存盘"), "正文里得告诉它图在哪：{text}");
        let path = text
            .split("图 1 已存盘：")
            .nth(1)
            .expect("带路径")
            .trim_end_matches('）')
            .trim();
        let stored = std::path::PathBuf::from(path);
        assert_eq!(
            stored.parent().unwrap(),
            tmp.join("session").join("files"),
            "转存进会话的 files/：{stored:?}"
        );
        assert_eq!(
            stored.file_name().unwrap().to_str(),
            Some(preview.id.as_str())
        );
        assert!(stored.to_string_lossy().ends_with(".png"), "{stored:?}");
        assert_eq!(std::fs::read(&stored).unwrap(), b"fake-png-bytes");
    }

    /// 对模型暴露的 schema：只有 `code`（必填）+ `timeout_seconds`，私有参数不进。
    #[test]
    fn schema_exposes_code_and_hides_private_params() {
        let spec = registry().tool_specs().remove(0);
        assert_eq!(spec["function"]["name"], "exec");
        assert!(
            spec["function"]["description"]
                .as_str()
                .unwrap()
                .contains("IPython")
        );
        let params = &spec["function"]["parameters"];
        assert_eq!(params["required"], json!(["code"]));
        assert!(params["properties"].get("timeout_seconds").is_some());
        assert!(
            params["properties"].get("timeout").is_none(),
            "旧名 `timeout` 已改成 `timeout_seconds`：{params}"
        );
        for hidden in ["_python", "_max_lines", "_max_bytes", "_driver"] {
            assert!(
                params["properties"].get(hidden).is_none(),
                "私有参数不该进 schema: {hidden}"
            );
        }
    }

    /// `_python` 开头的 `~` 会展开成 $HOME（从错误信息里能看出用的是展开后的绝对路径）。
    #[tokio::test]
    async fn tilde_in_python_path_is_expanded() {
        let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))
        else {
            return;
        };
        let home = home.to_string_lossy();
        let reg = registry();
        let ctx = ctx_at(&tempdir("tilde"));
        let args = json!({"code": "1", "_python": "~/no-such-python-xyz"});
        let e = reg.dispatch("exec", &args, ctx).await.unwrap_err();
        assert!(
            e.0.contains(&format!("{home}/no-such-python-xyz")),
            "~ 未展开: {:?}",
            e.0
        );
    }
    #[tokio::test]
    async fn named_repls_keep_independent_state_and_run_init_once() {
        let Some(py) = python_with_ipython() else {
            return;
        };
        let tmp = tempdir("named");
        let ctx = ctx_at(&tmp);
        let repl = PythonRepl::new().init("x = 40").send_images(true);
        let reg = repl.register(registry(), "desktop");
        let args = json!({"code":"x += 2", "_python":py});
        let out = reg.dispatch("desktop", &args, ctx.clone()).await.unwrap();
        assert_eq!(out.status, Status::Success, "{out:?}");
        assert_eq!(
            run_code_real(&reg, &ctx, &py, "print('x' in globals())")
                .await
                .body
                .content
                .trim(),
            "False"
        );
        let args = json!({"code":"print(x); emit_image(b'\\x89PNG\\r\\n\\x1a\\n')", "_python":py});
        let out = reg.dispatch("desktop", &args, ctx).await.unwrap();
        assert!(out.body.content.starts_with("42"), "{out:?}");
        assert!(
            matches!(out.attachments.as_slice(), [crate::tools::Attachment::Image {path, ..}] if path.is_file())
        );
        assert!(crate::tree::runtime(&tmp.join("session/children/desktop")).is_some());
    }

    #[tokio::test]
    async fn standalone_repl_preserves_state() {
        let Some(py) = python_with_ipython() else {
            return;
        };
        let repl = PythonRepl::new().interpreter(py).init("x = 41");
        assert_eq!(
            repl.execute("x += 1").await.unwrap().status,
            Status::Success
        );
        assert_eq!(
            repl.execute("print(x)").await.unwrap().body.content.trim(),
            "42"
        );
    }
}
