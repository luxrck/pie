mod output;
mod trace;

use clap::Parser;
use pie_core::{
    cancel::{Cancel, SIGINT},
    config::{Config, FollowUpMode, REASONING_NONE, THINKING_LEVELS, expand_tilde},
    llm::{Content, LlmClient, Message, RequestOptions},
    repl::{
        PythonRepl,
        host::{Interrupt, Outcome, PyHost, Spec},
    },
    session::Session,
    tools::{Registry, ToolOutput},
};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    io::{self, IsTerminal},
    path::PathBuf,
    process::ExitCode,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

#[derive(Parser)]
#[command(
    name = "pie dive",
    about = "默认向模型发送主显示器画面，--app 或 --window 可限制范围。模型生成的 Python 代码在本机执行，Ctrl+C 停止。"
)]
struct Args {
    /// 要完成的任务
    #[arg(required_unless_present_any = ["list_windows", "print_python"], num_args=1..)]
    task: Vec<String>,
    /// 限定一个应用进程的窗口，按名称选择或启动
    #[arg(long, conflicts_with = "window", value_parser = nonempty)]
    app: Option<String>,
    /// 限定一个已打开的窗口，按 ID 或唯一匹配的应用名、窗口标题选择
    #[arg(short, long, value_parser = nonempty)]
    window: Option<String>,
    /// 只列出可选窗口，不调用模型
    #[arg(long, conflicts_with = "task")]
    list_windows: bool,
    /// 输出实际选择的 Python 解释器，不启动 Python 或采集桌面
    #[arg(long, conflicts_with_all = ["task", "list_windows"])]
    print_python: bool,
    /// 只发送控件树，不采集截图
    #[arg(long)]
    tree_only: bool,
    /// 隐藏标记 Dive 操作位置的虚拟指针
    #[arg(long)]
    no_cursor: bool,
    /// macOS / Windows 前台操控，共用系统鼠标和键盘
    #[arg(long)]
    foreground: bool,
    /// 不保留会话、截图和调试记录
    #[arg(long)]
    no_save: bool,
    /// 在 stderr 显示模型回合、动作和观察耗时
    #[arg(long)]
    timings: bool,
    /// 配置文件路径，或包含 config.toml 的目录
    #[arg(short, long)]
    config: Option<PathBuf>,
    /// 本次运行的模型 ID，覆盖配置
    #[arg(short, long)]
    model: Option<String>,
    /// 本次运行的思考强度，off 等同于 none
    #[arg(short = 't', long, value_parser = THINKING_LEVELS)]
    thinking: Option<String>,
    /// 最多请求模型的步数
    #[arg(long, default_value_t=30, value_parser=clap::value_parser!(u32).range(1..))]
    max_steps: u32,
    /// 安装了 IPython 和 pie（bindings/python）的 Python 解释器
    #[arg(long)]
    python: Option<String>,
}

fn nonempty(value: &str) -> Result<String, String> {
    if value.trim().is_empty() {
        return Err("目标不能为空".into());
    }
    Ok(value.trim().to_owned())
}

fn interpreter(config: &Config, python: Option<String>) -> String {
    if let Some(path) = python.or_else(|| config.python_interpreter()) {
        return expand_tilde(&path);
    }
    pie_cu::tool::default_python()
}

async fn cell(host: &PyHost, request: Value, cancel: Option<&Cancel>) -> Result<Value, String> {
    let observing = request.get("result_var").is_some();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    match host
        .request(
            request,
            cancel,
            Some(deadline),
            Interrupt {
                sig: SIGINT,
                grace: Duration::from_secs(1),
            },
        )
        .await?
    {
        Outcome::Reply(reply) => Ok(reply),
        Outcome::TimedOut(_) if observing => Err("等待 Python 返回观察结果超过 30 秒".into()),
        Outcome::TimedOut(_) => Err("CU 代码执行超时（30 秒），部分动作可能已执行，已停止".into()),
        _ => Err("CU 已中断".into()),
    }
}

// Transport observations separately from the tool's public text and history.
async fn control(host: &PyHost, code: &str, cancel: Option<&Cancel>) -> Result<Value, String> {
    let mut reply = cell(host, json!({"code":code,"result_var":"_snapshot"}), cancel).await?;
    if let Some(error) = reply["error"].as_str() {
        return Err(brief(error.lines().last().unwrap_or(error)));
    }
    reply
        .get_mut("result")
        .map(Value::take)
        .ok_or_else(|| "CU 没有返回观察结果".into())
}

struct State {
    trace: Option<trace::Trace>,
    frame: Result<Value, String>,
    recent: VecDeque<String>,
    corrections: Vec<String>,
    refresh: bool,
    requested: bool,
    limit: bool,
}

impl State {
    fn remember(&mut self, note: String) {
        if self.recent.len() == 12 {
            self.recent.pop_front();
        }
        self.recent.push_back(note);
    }

    fn input(&self, task: &str) -> Result<Vec<Message>, String> {
        let mut frame = self.frame.as_ref().map_err(Clone::clone)?.clone();
        let image = frame
            .as_object_mut()
            .ok_or("无效的窗口状态")?
            .remove("image");
        let corrections = if self.corrections.is_empty() {
            String::new()
        } else {
            format!(
                "\nUser corrections (latest takes priority): {}",
                json!(self.corrections)
            )
        };
        let text = format!(
            "Task: {task}{corrections}\nRecent actions: {}\nCurrent observation: {frame}",
            json!(self.recent)
        );
        let mut user = Message::user(&text);
        let user_has_image = image.is_some();
        if let Some(url) = image {
            user.content = Some(Content::Parts(vec![
                json!({"type":"text","text":text}),
                json!({"type":"image_url","image_url":{"url":url}}),
            ]));
        }
        let screen = frame["scope"] == "screen";
        let scope = if screen {
            "   Scope: main display. If the task names an app and it is not the current target, including when no target is selected, first call only await cu.open(name) with the requested name. End the cell. Check the next observation before interacting. Screen coordinates hit the frontmost window."
        } else if frame["scope"] == "app" {
            "   Scope: one application. Stay within its windows. App coordinates refer to the private app image."
        } else {
            "   Scope: one pinned window. Stay in that window."
        };
        let foreground = frame["foreground"] == true;
        let pointer = if user_has_image {
            let modifiers = if cfg!(windows) && foreground {
                "ctrl, shift, alt, win"
            } else if cfg!(windows) {
                "ctrl, shift"
            } else {
                "cmd, ctrl, alt, shift"
            };
            include_str!("pointer.md")
                .trim_end()
                .replace("DRAG_MODIFIERS", modifiers)
        } else {
            "Tree-only mode: use keyboard navigation. Check the next tree for focused before typing. Mouse actions are unavailable.".to_owned()
        };
        let mut keyboard = if cfg!(windows) && foreground {
            r#"  await cu.key("ctrl+a")       # Windows foreground supports in-app shortcuts
Use one chord string or await cu.key("a", modifiers=["ctrl"]). Allowed modifiers are
ctrl, shift, alt, win. Use lowercase, no spaces or duplicates. Do not mix the two forms."#
                .into()
        } else if cfg!(windows) {
            let fallback = if user_has_image {
                "Use the visible menu or toolbar instead. For a new email, locate New Email, move to it, click, then end the cell."
            } else {
                "Navigate with single keys and verify focus in the next tree. If a shortcut is required, report the limitation."
            };
            format!(
                "Windows background accepts one unmodified key only.\n\
                 Never attempt keyboard shortcuts such as Ctrl+N, Ctrl+A, Shift+Tab or Alt+F4. \
                 For cu.key omit modifiers and never combine keys with +. \
                 {fallback}"
            )
        } else {
            r#"  await cu.key("cmd+shift+p")  # macOS in-app shortcut
Use one chord string or await cu.key("p", modifiers=["cmd", "shift"]). Allowed modifiers
are cmd, ctrl, alt, shift. Use lowercase, no spaces or duplicates. Do not mix the two forms."#
                .into()
        };
        if foreground {
            keyboard.push_str("\nThe real mouse and keyboard are shared. Never send global shortcuts. If focus changes, check the next observation before acting. Never blindly retry.");
        }
        let prompt = include_str!("prompt.md")
            .replace(
                "INPUT_MODE",
                if foreground {
                    "foreground"
                } else {
                    "background"
                },
            )
            .replace("SCOPE_RULE", scope)
            .replace(
                "OPEN_API",
                if screen {
                    "  await cu.open(name)          # open or select an app, then end the cell"
                } else {
                    ""
                },
            )
            .replace("POINTER_API", &pointer)
            .replace("KEY_NAMES", &pie_cu::tool::key_names())
            .replace("PLATFORM_INPUT", &keyboard);
        Ok(vec![Message::system(prompt), user])
    }
}

fn brief(text: &str) -> String {
    text.trim()
        .chars()
        .filter(|c| !c.is_control() || *c == '\n')
        .take(500)
        .collect()
}

fn cell_output(reply: &Value) -> ToolOutput {
    let stdout = reply["stdout"].as_str().unwrap_or("");
    let stderr = reply["stderr"].as_str().unwrap_or("");
    let mut text = [stdout, stderr]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    if let Some(error) = reply["error"].as_str() {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(error);
        return ToolOutput::failure(text);
    }
    ToolOutput::text(if text.is_empty() { "ok".into() } else { text })
}

fn registry(
    host: Arc<PyHost>,
    state: Arc<Mutex<State>>,
    timings: bool,
    foreground: bool,
) -> Registry {
    let schema = json!({
        "type": "object",
        "properties": {"code": {"type": "string", "description": if foreground {
            "Foreground input. In-app keyboard shortcuts are supported."
        } else if cfg!(windows) {
            "Windows background: cu.key accepts one unmodified key. Never attempt keyboard shortcuts."
        } else {
            "Python code using the available cu methods."
        }}},
        "required": ["code"],
        "additionalProperties": false
    });
    Registry::empty(Default::default()).with_dynamic(
        "cu",
        "Run one IPython cell using only the listed cu methods. End the cell to receive the next observation automatically, including after errors. Work on one field per cell.",
        schema,
        Arc::new(move |args, ctx| {
            let host = host.clone();
            let state = state.clone();
            Box::pin(async move {
                let code = args["code"].as_str().unwrap_or("");
                let cancel = ctx.cancel.as_ref();
                // Even a failed cell may have delivered input. Always re-observe.
                // A broken transport must stop the turn rather than replay an action.
                let started = Instant::now();
                let reply = cell(&host, json!({"code": code}), cancel).await;
                let cell_ms = started.elapsed().as_millis();
                let observe = Instant::now();
                let (output, mut frame) = match reply {
                    Ok(reply) => {
                        let next = "_snapshot = await _dive.run(_dive.observe_cell())";
                        let frame = control(&host, next, cancel).await
                            .and_then(|v| if v.is_object() { Ok(v) } else { Err("无效的观察结果".into()) })
                            .map_err(|e| format!("窗口观察失败，已停止操作。{e}"));
                        (cell_output(&reply), frame)
                    }
                    Err(e) => (ToolOutput::failure(&e), Err(e)),
                };
                let observe_ms = observe.elapsed().as_millis();
                let mut actions = json!([]);
                if let Ok(Value::Object(fields)) = &mut frame {
                    if let Some(a) = fields.remove("_timings") { actions = a; }
                    if let Some(e) = fields.remove("_error") {
                        frame = Err(format!("窗口观察失败，已停止操作。{}", brief(e.as_str().unwrap_or_default())));
                    }
                }
                if timings {
                    let detail = actions.as_array().into_iter().flatten()
                        .filter_map(Value::as_str).map(brief).collect::<Vec<_>>().join(" ");
                    eprintln!("[timing] cell={cell_ms}ms observe={observe_ms}ms {detail}");
                }
                let mut s = state.lock().unwrap();
                if let Some(trace) = &mut s.trace {
                    let event = json!({"event":"cell","code":code,"status":format!("{:?}",output.status),
                        "cell_ms":cell_ms,"observe_ms":observe_ms,"actions":actions});
                    if let Err(e) = trace.observation(&frame,event) {
                        eprintln!("Dive · 调试记录写入失败，后续不再保存截图。{e}");
                        s.trace = None;
                    }
                }
                s.frame = frame;
                s.remember(format!(
                    "{} -> {:?}: {}",
                    brief(code),
                    output.status,
                    brief(if output.status == pie_core::tools::Status::Success {
                        &output.body.content
                    } else {
                        output.body.content.lines().last().unwrap_or_default()
                    })
                ));
                Ok(output)
            })
        }),
    )
}

async fn run(args: Args) -> Result<(), String> {
    if args.foreground && !cfg!(any(windows, target_os = "macos")) {
        return Err("--foreground 目前仅支持 macOS 和 Windows".into());
    }
    let mut config = Config::load(args.config.as_deref()).map_err(|e| e.to_string())?;
    if let Some(model) = args.model {
        config.model = model;
    }
    if let Some(level) = args.thinking {
        config.reasoning_effort = if level == "off" {
            REASONING_NONE.into()
        } else {
            level
        };
    }
    config.compaction = None;
    let python = interpreter(&config, args.python);
    if args.print_python {
        println!("{python}");
        return Ok(());
    }
    let script = PythonRepl::new()
        .init(format!(
            "{}\n{}",
            pie_cu::tool::INIT,
            include_str!("dive.py")
        ))
        .script();
    let (host, _) = PyHost::start(&Spec::new("dive", &python, &script))
        .await
        .map_err(|e| {
            format!("{e}\n请检查 {python} 是否安装了 ipython 和 pie（bindings/python）")
        })?;
    if args.list_windows {
        let list = control(&host, "_snapshot = await _dive.run(_dive.windows())", None).await?;
        for w in list.as_array().ok_or("窗口列表无效")? {
            println!(
                "{}\t{}\t{}",
                w[1].as_str().unwrap_or(""),
                brief(w[2].as_str().unwrap_or("")),
                brief(w[3].as_str().unwrap_or(""))
            );
        }
        return Ok(());
    }
    let task = args.task.join(" ");
    if task.trim().is_empty() {
        return Err("任务不能为空".into());
    }
    let llm = LlmClient::new(&config).map_err(|e| e.to_string())?;
    if !args.tree_only && args.app.is_none() && args.window.is_none() {
        eprintln!("Dive · 将向模型发送主显示器画面，可用 --app 或 --window 限制范围");
    }
    if args.foreground {
        eprintln!("Dive · 前台操控使用系统鼠标和键盘，请勿同时操作。切走窗口会阻止输入。");
    }
    let init = format!(
        "_snapshot = await _dive.run(_dive.start({}, {}, {}, {}, {}))",
        json!(args.window.unwrap_or_default()),
        json!(args.app.unwrap_or_default()),
        if args.tree_only { "True" } else { "False" },
        if args.foreground { "True" } else { "False" },
        if args.no_cursor { "False" } else { "True" }
    );
    let timings = args.timings;
    let saved = (!args.no_save).then(|| {
        config
            .storage
            .session_dir(&format!("dive-{}", pie_core::session::timestamp()))
    });
    let mut trace = if let Some(dir) = &saved {
        let mut log =
            trace::Trace::create(dir).map_err(|e| format!("无法创建 Dive 记录目录。{e}"))?;
        eprintln!(
            "Dive · 会话和观察记录 {}（含控件树及可用截图，临时运行用 --no-save）",
            dir.display()
        );
        log.event(json!({"event":"start","model":config.model,"task":task}))
            .map_err(|e| e.to_string())?;
        Some(log)
    } else {
        None
    };
    let initial = Instant::now();
    let mut initial_frame = control(&host, &init, None).await;
    if let Some(f) = initial_frame.as_mut().ok().and_then(Value::as_object_mut) {
        f.remove("_timings");
    }
    if let Some(log) = &mut trace {
        log.observation(
            &initial_frame,
            json!({"event":"initial","startup_ms":initial.elapsed().as_millis()}),
        )
        .map_err(|e| format!("无法写入初始观察。{e}"))?;
    }
    let frame = initial_frame?;
    if timings {
        eprintln!("[timing] startup={}ms", initial.elapsed().as_millis());
    }
    eprintln!(
        "Dive · {} · {} · {} · 输入修正后按回车 · Ctrl+C 停止",
        match (frame["app"].as_str(), frame["window_id"].as_str()) {
            (Some(app), Some(id)) => format!("{} #{id}", brief(app)),
            _ => "等待选择目标应用".to_string(),
        },
        config.model,
        if args.tree_only {
            "控件树"
        } else {
            "截图 + 控件树"
        }
    );
    let state = Arc::new(Mutex::new(State {
        trace,
        frame: Ok(frame),
        recent: VecDeque::new(),
        corrections: Vec::new(),
        refresh: false,
        requested: false,
        limit: false,
    }));
    let tools = registry(host.clone(), state.clone(), timings, args.foreground);
    let mut session = match saved.as_deref() {
        Some(dir) => Session::new(&config, Some(dir), llm, tools),
        None => Session::staging(&config, llm, tools),
    };
    if session.is_durable() {
        session.save()?;
    }
    let interactive = io::stdout().is_terminal() && io::stderr().is_terminal();
    let transcript = Arc::new(Mutex::new(output::Transcript::default()));
    let bus = session.bus_handle();
    let model_start = Arc::new(Mutex::new(None::<Instant>));
    let mut subscriptions = Vec::new();
    for topic in [
        "reasoning/delta",
        "message/delta",
        "message/completed",
        "tool/requested",
        "tool/completed",
    ] {
        let output = transcript.clone();
        let timer = model_start.clone();
        let record = state.clone();
        subscriptions.push(bus.sink(topic, move |fact| {
            let _ = output
                .lock()
                .unwrap()
                .render(&mut io::stderr().lock(), fact.topic, &fact.data);
            if topic == "message/completed" && fact.data["message"]["role"] == "assistant" {
                let start = timer.lock().unwrap().take();
                let Some(start) = start else { return };
                let ms = start.elapsed().as_millis();
                if timings {
                    eprintln!("[timing] model={ms}ms");
                }
                if let Some(log) = &mut record.lock().unwrap().trace
                    && let Err(e) = log.event(json!({"event":"model","model_ms":ms}))
                {
                    eprintln!("Dive · 模型计时写入失败。{e}");
                }
            }
        })?);
    }
    let input = session.follow_up.clone();
    subscriptions.push(bus.sink("turn/started", move |_| {
        let input = input.clone();
        // The session consumes steering at a tool batch boundary. A blocking
        // stdin reader must not hold up runtime shutdown when the task ends.
        std::thread::spawn(move || {
            for line in io::stdin().lines().map_while(Result::ok) {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                if let Err(error) = input.submit(None, FollowUpMode::Steer, line.to_owned(), vec![])
                {
                    eprintln!("Dive · 修正未接收。{error}");
                    break;
                }
                eprintln!("Dive · 已收到修正，下一步生效");
            }
        });
    })?);
    let updates = state.clone();
    subscriptions.push(bus.sink("message/completed", move |fact| {
        let m = &fact.data["message"];
        if m["role"] == "user"
            && m["follow_up"] == "steer"
            && let Some(text) = m["text"].as_str()
        {
            let mut s = updates.lock().unwrap();
            s.corrections.push(text.to_owned());
            s.refresh = true;
        }
    })?);
    let view = state.clone();
    let goal = task.clone();
    let _step = session.on("step/started", move |event, _| {
        // A correction can arrive while the user is editing the UI or
        // while a model request is still in flight. Refresh once per batch.
        let refresh = {
            let mut s = view.lock().unwrap();
            // A correction cannot recover a failed interpreter or capture.
            s.frame.as_ref().map_err(Clone::clone)?;
            std::mem::take(&mut s.refresh)
        };
        if refresh {
            let fresh = tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(control(
                    &host,
                    "_snapshot = await _dive.run(_dive.correct())",
                    None,
                ))
            });
            let mut s = view.lock().unwrap();
            if let Some(log) = &mut s.trace
                && let Err(e) = log.observation(&fresh, json!({"event":"correction"}))
            {
                eprintln!("Dive · 调试记录写入失败。{e}");
                s.trace = None;
            }
            s.frame = fresh;
        }
        let mut s = view.lock().unwrap();
        s.requested = false;
        event.messages = s.input(&goal)?;
        event.replace_history = true;
        *model_start.lock().unwrap() = Some(Instant::now());
        Ok(())
    })?;
    let pending = session.follow_up.clone();
    let calls = state.clone();
    let _request = session.on("tool/requested", move |event, _| {
        if !pending.pending().is_empty() {
            return Err("Skipped: user correction pending.".into());
        }
        let mut s = calls.lock().unwrap();
        if s.requested
            || event.data["name"] != "cu"
            || event.data["arguments"]["code"]
                .as_str()
                .is_none_or(|code| code.trim().is_empty())
        {
            let reason =
                "Skipped: send one cu call per step. Check the new observation before continuing.";
            s.remember(reason.into());
            return Err(reason.into());
        }
        s.requested = true;
        Ok(())
    })?;
    let end = state.clone();
    let _done = session.on("turn/completed", move |event, _| {
        end.lock().unwrap().limit = event.data["status"] == "max_steps_reached";
        Ok(())
    })?;
    let answer = session
        .aturn(
            &task,
            Some(args.max_steps as usize),
            Some(false),
            RequestOptions::default().with_stream(Some(interactive)),
        )
        .await;
    let end = state.lock().unwrap();
    // The step hook rejects a missing observation before the next request.
    // Prefer the original capture error over the generic hook protocol error.
    if let Err(error) = &end.frame {
        return Err(error.clone());
    }
    let answer = answer.map_err(|e| e.to_string())?;
    if end.limit {
        return Err(format!("已达到 {} 步上限，停止执行", args.max_steps));
    }
    if !transcript.lock().unwrap().final_streamed {
        println!("{answer}");
    }
    Ok(())
}

#[tokio::main]
async fn main() -> ExitCode {
    tokio::select! {
        result = run(Args::parse()) => match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("Dive: {e}");
                ExitCode::FAILURE
            }
        },
        _ = tokio::signal::ctrl_c() => {
            eprintln!("Dive 已中断");
            ExitCode::from(130)
        }
    }
}
