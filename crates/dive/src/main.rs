use clap::Parser;
use pie_core::{
    cancel::{Cancel, SIGINT},
    config::{Config, expand_tilde},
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
    path::PathBuf,
    process::ExitCode,
    sync::{Arc, Mutex},
    time::Duration,
};

#[derive(Parser)]
#[command(
    name = "pie dive",
    about = "默认向模型发送主显示器画面，--app 或 --window 可限制范围。模型生成的 Python 代码在本机执行，Ctrl+C 停止。"
)]
struct Args {
    /// 要完成的任务
    #[arg(required_unless_present="list_windows", num_args=1..)]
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
    /// 只发送控件树，不采集截图
    #[arg(long)]
    tree_only: bool,
    /// 模型 ID，默认使用 Pie 配置
    #[arg(short, long)]
    model: Option<String>,
    /// 最多请求模型的步数
    #[arg(long, default_value_t=30, value_parser=clap::value_parser!(u32).range(1..))]
    max_steps: u32,
    /// 安装了 IPython 和 pie（bindings/python）的 Python 解释器
    #[arg(long)]
    python: Option<String>,
    #[arg(short, long)]
    config: Option<PathBuf>,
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
        Outcome::TimedOut(_) => Err("CU 执行超时，已停止".into()),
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
    frame: Result<Value, String>,
    recent: VecDeque<String>,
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
        let text = format!(
            "Task: {task}\nRecent actions: {}\nCurrent observation: {frame}",
            json!(self.recent)
        );
        let mut user = Message::user(&text);
        if let Some(url) = image {
            user.content = Some(Content::Parts(vec![
                json!({"type":"text","text":text}),
                json!({"type":"image_url","image_url":{"url":url}}),
            ]));
        }
        Ok(vec![Message::system(include_str!("prompt.md")), user])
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
    if let Some(error) = reply["error"].as_str() {
        return ToolOutput::failure(brief(error.lines().last().unwrap_or(error)));
    }
    let stdout = reply["stdout"].as_str().unwrap_or("");
    let stderr = reply["stderr"].as_str().unwrap_or("");
    let text = brief(&format!("{stdout}{stderr}"));
    ToolOutput::text(if text.is_empty() { "ok".into() } else { text })
}

fn registry(host: Arc<PyHost>, state: Arc<Mutex<State>>) -> Registry {
    let schema = json!({
        "type": "object",
        "properties": {"code": {"type": "string"}},
        "required": ["code"],
        "additionalProperties": false
    });
    Registry::empty(Default::default()).with_dynamic(
        "cu",
        "Run a persistent IPython cell. Group predictable cu actions with await, variables and loops. One fresh observation follows the cell.",
        schema,
        Arc::new(move |args, ctx| {
            let host = host.clone();
            let state = state.clone();
            Box::pin(async move {
                let code = args["code"].as_str().unwrap_or("");
                eprintln!("  cu · {}", brief(code));
                let cancel = ctx.cancel.as_ref();
                // Even a failed cell may have delivered input. Always re-observe.
                // A broken transport must stop the turn rather than replay an action.
                let (output, frame) = match cell(&host, json!({"code": code}), cancel).await {
                    Ok(reply) => {
                        let next = "_snapshot = await _dive.run(_dive.present())";
                        (cell_output(&reply), control(&host, next, cancel).await)
                    }
                    Err(e) => (ToolOutput::failure(&e), Err(e)),
                };
                let mut s = state.lock().unwrap();
                s.frame = frame;
                s.remember(format!(
                    "{} -> {:?}: {}",
                    brief(code),
                    output.status,
                    output.body.content
                ));
                eprintln!("  → {}", output.body.content);
                Ok(output)
            })
        }),
    )
}

async fn run(args: Args) -> Result<(), String> {
    let mut config = Config::load(args.config.as_deref()).map_err(|e| e.to_string())?;
    if let Some(model) = args.model {
        config.model = model;
    }
    config.compaction = None;
    let python = interpreter(&config, args.python);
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
    let init = format!(
        "_snapshot = await _dive.run(_dive.start({}, {}, {}))",
        json!(args.window.unwrap_or_default()),
        json!(args.app.unwrap_or_default()),
        if args.tree_only { "True" } else { "False" }
    );
    let frame = control(&host, &init, None).await?;
    eprintln!(
        "Dive · {} · {} · {} · Ctrl+C 停止",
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
        frame: Ok(frame),
        recent: VecDeque::new(),
        requested: false,
        limit: false,
    }));
    let mut session = Session::staging(&config, llm, registry(host, state.clone()));
    let view = state.clone();
    let goal = task.clone();
    let _step = session.on("step/started", move |event, _| {
        let mut s = view.lock().unwrap();
        s.requested = false;
        event.messages = s.input(&goal)?;
        event.replace_history = true;
        eprintln!("[{}] 正在判断下一步…", event.data["step"]);
        Ok(())
    })?;
    let calls = state.clone();
    let _request = session.on("tool/requested", move |event, _| {
        let mut s = calls.lock().unwrap();
        if s.requested
            || event.data["name"] != "cu"
            || event.data["arguments"]["code"]
                .as_str()
                .is_none_or(|code| code.trim().is_empty())
        {
            let reason = "Skipped: send one cu call per step with all predictable actions in its Python cell.";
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
            RequestOptions::default().with_stream(Some(false)),
        )
        .await;
    let end = state.lock().unwrap();
    // The step hook rejects a missing observation before the next request.
    // Prefer the original capture error over the generic hook protocol error.
    if let Err(error) = &end.frame {
        return Err(format!("窗口观察失败，已停止操作。{error}"));
    }
    let answer = answer.map_err(|e| e.to_string())?;
    if end.limit {
        return Err(format!("已达到 {} 步上限，停止执行", args.max_steps));
    }
    println!("{answer}");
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
