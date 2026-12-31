use clap::{Parser, Subcommand};
use pie_cu::{Action, Control, Frame, Result, Snapshot, Target};
use serde_json::{Value, json};
use std::{io::Write, path::PathBuf};

#[derive(Parser)]
#[command(version, about = "Pie Computer Use · 本地窗口、控件树和键鼠操作")]
struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// 检查平台和权限，不弹出授权请求
    Status,
    /// 列出可见窗口及其 ID
    Windows,
    /// 读取指定窗口的辅助功能树
    Tree {
        #[arg(long)]
        window: String,
        #[arg(long,default_value_t=pie_cu::MAX_DEPTH)]
        depth: usize,
    },
    /// 读取精简控件表，跨请求使用短 ID 时通过 attach 调用 observe
    Observe {
        #[arg(long)]
        window: String,
    },
    /// 捕获指定窗口，保存 PNG 并返回坐标映射（Windows 或 macOS 14+）
    Screenshot {
        #[arg(long)]
        window: String,
        /// 输出路径，默认在临时目录新建文件
        #[arg(long, short)]
        output: Option<PathBuf>,
        /// 图片宽度，默认每个桌面点对应一个像素
        #[arg(long)]
        width: Option<i32>,
    },
    /// 持续观察一个窗口，从 stdin 逐行接收 JSON，动作始终在后台执行
    Attach {
        #[arg(long)]
        window: String,
        #[arg(long)]
        width: Option<i32>,
        /// 无活动自动退出的秒数
        #[arg(long,default_value_t=60,value_parser=clap::value_parser!(u64).range(1..=3600))]
        idle_secs: u64,
    },
    /// 执行 JSON 动作或动作数组，省略 JSON 时从 stdin 读取
    Act {
        /// 目标窗口 ID。open 和 wait 可省略
        #[arg(long)]
        window: Option<String>,
        /// 仅定向投递到目标应用，不回退到全局输入
        #[arg(long, requires = "window")]
        background: bool,
        /// 使用 screenshot 返回的 frame，按图片像素定位
        #[arg(long, requires = "window")]
        frame: Option<Frame>,
        #[arg(value_name = "JSON")]
        action: Option<String>,
    },
}

fn save(shot: pie_cu::Screenshot, output: Option<PathBuf>) -> Result<Value> {
    let path = output.unwrap_or_else(|| {
        std::env::temp_dir().join(format!(
            "pie-cu-{}-{}.png",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ))
    });
    let mut options = std::fs::OpenOptions::new();
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|e| format!("capture_output: {e}"))?;
    if let Err(e) = file.write_all(&shot.png) {
        let _ = std::fs::remove_file(&path);
        return Err(format!("capture_output: {e}"));
    }
    Ok(
        json!({"window":shot.window.id,"bounds":shot.window.bounds,"width":shot.width,"height":shot.height,"path":path,"frame":shot.frame.to_string()}),
    )
}

#[derive(serde::Deserialize)]
#[serde(tag = "op", rename_all = "lowercase", deny_unknown_fields)]
enum Request {
    Screenshot {
        output: Option<PathBuf>,
        #[serde(default)]
        after: u64,
        #[serde(default)]
        wait_ms: u64,
    },
    Tree {
        depth: Option<usize>,
    },
    Observe {},
    Close {},
}

fn actions(mut value: Value, snapshot: Option<&Snapshot>) -> Result<Vec<Action>> {
    let Some(token) = value.as_object_mut().and_then(|v| v.remove("element")) else {
        return serde_json::from_value(value)
            .map(|a| vec![a])
            .map_err(|e| e.to_string());
    };
    let snap = snapshot.ok_or("observe_required")?;
    let row = snap.element(token.as_str().ok_or("invalid_element")?)?;
    if value.get("node").is_some() || value.get("x").is_some() || value.get("y").is_some() {
        return Err("ambiguous_target".into());
    }
    value["node"] = json!(row.id);
    let mut batch = Vec::new();
    let kind = value["action"].as_str().ok_or("invalid_action")?;
    if kind == "type"
        && !matches!(
            row.role.as_str(),
            "TextField" | "TextArea" | "SearchField" | "ComboBox" | "WebArea" | "Document"
        )
    {
        return Err("not_editable".into());
    }
    if kind == "click" || (kind == "type" && !row.focused) {
        let [x, y, w, h] = row
            .rect
            .filter(|b| b[2] > 0 && b[3] > 0)
            .ok_or("element_bounds_unavailable")?;
        let (x, y) = (x + w / 2, y + h / 2);
        if kind == "type" {
            batch.push(Action::Click {
                node: Some(row.id.clone()),
                x,
                y,
                button: Default::default(),
                count: 1,
                modifiers: vec![],
            });
        } else {
            value["x"] = json!(x);
            value["y"] = json!(y);
        }
    }
    batch.push(serde_json::from_value(value).map_err(|e| e.to_string())?);
    Ok(batch)
}

fn post(
    control: &Control,
    target: Target<'_>,
    input: Value,
    snapshot: Option<&Snapshot>,
) -> Result<Value> {
    let single = !input.is_array();
    let items = match input {
        Value::Array(a) => a,
        item => vec![item],
    };
    let mut batch = vec![];
    let mut ends = vec![];
    for item in items {
        batch.extend(actions(item, snapshot)?);
        ends.push(batch.len() - 1);
    }
    let results = control.act(target, &batch)?;
    if single {
        Ok(json!(results.last()))
    } else {
        Ok(Value::Array(
            ends.into_iter().map(|i| json!(results[i])).collect(),
        ))
    }
}

fn request(
    capture: &pie_cu::Capture,
    control: &Control,
    snapshot: &mut Option<Snapshot>,
    line: &str,
) -> Result<Option<Value>> {
    let input: Value = serde_json::from_str(line).map_err(|e| e.to_string())?;
    let response = if input.get("op").is_some() {
        match serde_json::from_value(input).map_err(|e| e.to_string())? {
            Request::Close {} => return Ok(None),
            Request::Tree { depth } => {
                json!(capture.tree(depth.unwrap_or(pie_cu::MAX_DEPTH))?)
            }
            Request::Observe {} => {
                *snapshot = None;
                let tree = capture.tree(pie_cu::MAX_DEPTH)?;
                let current = tree.snapshot(Some(capture.frame().width()), 150, "")?;
                let data = json!(current);
                *snapshot = Some(current);
                data
            }
            Request::Screenshot {
                output,
                after,
                wait_ms,
            } => {
                let (seq, shot) = capture.read(after, wait_ms)?;
                let mut result = save(shot, output)?;
                result["seq"] = json!(seq);
                result
            }
        }
    } else {
        post(control, Target::Capture(capture), input, snapshot.as_ref())?
    };
    Ok(Some(response))
}

fn terminal_capture_error(error: String) -> Option<String> {
    // A missing surface pauses input. The same capture can resume.
    (!matches!(error.as_str(), "stream_suspended" | "window_minimized")).then_some(error)
}

fn attach(window: &str, width: Option<i32>, idle_secs: u64) -> Result<Value> {
    use std::{
        io::BufRead,
        sync::mpsc,
        time::{Duration, Instant},
    };
    let capture = pie_cu::Capture::open(window, width)?;
    let control = Control::new(true);
    let mut snapshot = None;
    let send = |v: Value| -> Result<()> {
        let mut out = std::io::stdout().lock();
        writeln!(out, "{v}")
            .and_then(|_| out.flush())
            .map_err(|e| e.to_string())
    };
    send(
        json!({"event":"attached","window":capture.window()?,"frame":capture.frame().to_string()}),
    )?;
    let (tx, rx) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let idle = Duration::from_secs(idle_secs);
    let mut last = Instant::now();
    let reason = loop {
        let timeout = idle
            .saturating_sub(last.elapsed())
            .min(Duration::from_millis(500));
        match rx.recv_timeout(timeout) {
            Ok(line) => {
                let line = line.map_err(|e| e.to_string())?;
                if !line.trim().is_empty() {
                    match request(&capture, &control, &mut snapshot, &line) {
                        Ok(Some(v)) => {
                            send(v)?;
                            last = Instant::now()
                        }
                        Ok(None) => break "close".to_string(),
                        Err(error) => send(json!({"error":error}))?,
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break "eof".to_string(),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        if last.elapsed() >= idle {
            break "idle_timeout".to_string();
        }
        if let Some(reason) = capture.window().err().and_then(terminal_capture_error) {
            break reason;
        }
    };
    drop(capture);
    Ok(json!({"event":"detached","reason":reason}))
}

fn run() -> Result<Value> {
    Ok(match Args::parse().command {
        Command::Status => json!(pie_cu::status()),
        Command::Windows => json!(pie_cu::windows()?),
        Command::Observe { window } => json!(pie_cu::observe(&window)?),
        Command::Tree { window, depth } => json!(pie_cu::tree(&window, depth)?),
        Command::Screenshot {
            window,
            output,
            width,
        } => return save(pie_cu::screenshot(&window, width)?, output),
        Command::Attach {
            window,
            width,
            idle_secs,
        } => return attach(&window, width, idle_secs),
        Command::Act {
            window,
            action,
            background,
            frame,
        } => {
            let control = Control::new(background);
            let a: Value = match action {
                Some(s) => serde_json::from_str(&s),
                None => serde_json::from_reader(std::io::stdin().lock()),
            }
            .map_err(|e| e.to_string())?;
            let target = match (&frame, window.as_deref()) {
                (Some(f), Some(id)) => Target::Frame(id, f),
                (_, id) => Target::Window(id),
            };
            post(&control, target, a, None)?
        }
    })
}
fn main() -> std::process::ExitCode {
    match run() {
        Ok(v) => {
            println!("{v}");
            std::process::ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{}", json!({"error":e}));
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suspension_allows_the_next_request_but_stop_does_not() {
        assert_eq!(terminal_capture_error("stream_suspended".into()), None);
        assert_eq!(terminal_capture_error("window_minimized".into()), None);
        for reason in [
            "stream_stopped",
            "window_not_found",
            "stale_frame",
            "window_owner_changed",
        ] {
            assert_eq!(
                terminal_capture_error(reason.into()).as_deref(),
                Some(reason)
            );
        }
    }

    #[test]
    fn attached_actions_bind_to_the_advertised_row() {
        let bounds = pie_cu::Rect {
            x: -10,
            y: 40,
            width: 80,
            height: 24,
        };
        let raw = pie_cu::Tree {
            window: pie_cu::Window {
                id: "w".into(),
                title: String::new(),
                app: "app".into(),
                pid: 1,
                process_start: None,
                bounds,
            },
            nodes: vec![
                serde_json::from_value(
                    json!({"id":"local","depth":1,"role":"AXTextField","bounds":bounds}),
                )
                .unwrap(),
            ],
            truncated: false,
        };
        let snap = raw.snapshot(Some(40), 150, "").unwrap();
        let data = json!(snap);
        assert!(!data.to_string().contains("local"));
        let id = &data["nodes"][0]["id"];
        let write = json!({"action":"type","text":"abc","element":id});
        let batch = actions(write.clone(), Some(&snap)).unwrap();
        assert!(
            matches!(&batch[..],[Action::Click{x:20,y:6,node:Some(a),..},Action::Type{node:Some(b),..}] if a=="local" && b==a)
        );
        assert_eq!(
            actions(write.clone(), None).unwrap_err(),
            "observe_required"
        );
        assert_eq!(
            actions(write, Some(&raw.snapshot(None, 150, "").unwrap())).unwrap_err(),
            "stale_element"
        );
        assert_eq!(
            actions(json!({"action":"click","x":3,"element":id}), Some(&snap)).unwrap_err(),
            "ambiguous_target"
        );
    }
    #[test]
    fn attach_lifetime_and_request_scope() {
        let args = Args::try_parse_from(["pie-cu", "attach", "--window", "42:1"]).unwrap();
        assert!(matches!(
            args.command,
            Command::Attach { idle_secs: 60, .. }
        ));
        for invalid in ["0", "3601"] {
            assert!(
                Args::try_parse_from([
                    "pie-cu",
                    "attach",
                    "--window",
                    "42:1",
                    "--idle-secs",
                    invalid
                ])
                .is_err()
            );
        }
        let req: Request =
            serde_json::from_str(r#"{"op":"screenshot","after":5,"wait_ms":500}"#).unwrap();
        assert!(matches!(
            req,
            Request::Screenshot {
                after: 5,
                wait_ms: 500,
                output: None
            }
        ));
        for invalid in [
            r#"{"op":"screenshot","window":"another"}"#,
            r#"{"op":"close","extra":1}"#,
            r#"{"op":"tree","depth":-1}"#,
        ] {
            assert!(serde_json::from_str::<Request>(invalid).is_err());
        }
    }
}
