use clap::{Parser, Subcommand};
use pie_cu::{Action, Control, Frame, Result};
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
    Close {},
}

fn request(session: &pie_cu::Session, line: &str) -> Result<Option<Value>> {
    let input: Value = serde_json::from_str(line).map_err(|e| e.to_string())?;
    let response = if input.is_array() {
        let actions: Vec<Action> = serde_json::from_value(input).map_err(|e| e.to_string())?;
        json!(session.act_many(&actions)?)
    } else if input.get("op").is_some() {
        match serde_json::from_value(input).map_err(|e| e.to_string())? {
            Request::Close {} => return Ok(None),
            Request::Tree { depth } => {
                json!(session.tree_at_depth(depth.unwrap_or(pie_cu::MAX_DEPTH))?)
            }
            Request::Screenshot {
                output,
                after,
                wait_ms,
            } => {
                let (seq, shot) = session.screenshot_after(after, wait_ms)?;
                let mut result = save(shot, output)?;
                result["seq"] = json!(seq);
                result
            }
        }
    } else {
        let action: Action = serde_json::from_value(input).map_err(|e| e.to_string())?;
        json!(session.act(&action)?)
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
    let session = pie_cu::Session::attach(window, width)?;
    let send = |v: Value| -> Result<()> {
        let mut out = std::io::stdout().lock();
        writeln!(out, "{v}")
            .and_then(|_| out.flush())
            .map_err(|e| e.to_string())
    };
    send(
        json!({"event":"attached","window":session.window()?,"frame":session.frame().to_string()}),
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
                    match request(&session, &line) {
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
        if let Some(reason) = session.window().err().and_then(terminal_capture_error) {
            break reason;
        }
    };
    drop(session);
    Ok(json!({"event":"detached","reason":reason}))
}

fn run() -> Result<Value> {
    Ok(match Args::parse().command {
        Command::Status => json!(pie_cu::status()),
        Command::Windows => json!(pie_cu::windows()?),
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
            let control = Control::new(background, frame);
            let a: Value = match action {
                Some(s) => serde_json::from_str(&s),
                None => serde_json::from_reader(std::io::stdin().lock()),
            }
            .map_err(|e| e.to_string())?;
            if a.is_array() {
                let actions: Vec<Action> = serde_json::from_value(a).map_err(|e| e.to_string())?;
                json!(control.act_many(window.as_deref(), &actions)?)
            } else {
                let action: Action = serde_json::from_value(a).map_err(|e| e.to_string())?;
                json!(control.act(window.as_deref(), &action)?)
            }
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
