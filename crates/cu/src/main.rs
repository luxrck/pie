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
    /// 捕获指定窗口，保存 PNG 并返回坐标映射（macOS 14+）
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
    /// 执行 JSON 动作或动作数组，省略 JSON 时从 stdin 读取
    Act {
        /// 目标窗口 ID。open 和 wait 可省略
        #[arg(long)]
        window: Option<String>,
        /// 仅定向投递到目标应用，不回退到全局输入（macOS）
        #[arg(long, requires = "window")]
        background: bool,
        /// 使用 screenshot 返回的 frame，按图片像素定位
        #[arg(long, requires = "window")]
        frame: Option<Frame>,
        #[arg(value_name = "JSON")]
        action: Option<String>,
    },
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
        } => {
            let shot = pie_cu::screenshot(&window, width)?;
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
            json!({"window":window,"bounds":shot.window.bounds,"width":shot.width,"height":shot.height,"path":path,"frame":shot.frame.to_string()})
        }
        Command::Act {
            window,
            action,
            background,
            frame,
        } => {
            let control = Control { background, frame };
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
