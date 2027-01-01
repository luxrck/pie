use crate::dive;
use clap::Parser;
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Write},
    path::PathBuf,
    process::{Command, Stdio},
    sync::{Mutex, mpsc},
};
use tauri::{Manager, State, ipc::Channel};

#[derive(Parser)]
#[command(name = "pie-app", version, about = "启动 Pie 桌面端")]
pub(crate) struct Args {
    /// 本次启动使用的工具（如 core,exec,task）。空串禁用全部工具，省略则沿用 Pie 配置
    #[arg(long)]
    tools: Option<String>,
    /// 仅打开 Dive 输入框
    #[arg(long, conflicts_with = "tools")]
    pub(crate) dive: bool,
    #[arg(last = true, requires = "dive", hide = true)]
    pub(crate) options: Vec<std::ffi::OsString>,
}

impl Args {
    fn server_command(&self) -> Result<Command, String> {
        let mut cmd = command("pie", "PIE_BIN")?;
        if let Some(tools) = &self.tools {
            cmd.arg("--tools").arg(tools);
        }
        cmd.args(["server", "--app"]);
        Ok(cmd)
    }
}

#[derive(Default)]
struct Server(Mutex<Option<mpsc::SyncSender<String>>>);

pub(crate) fn command(name: &str, variable: &str) -> Result<Command, String> {
    let path = if let Some(path) = std::env::var_os(variable) {
        PathBuf::from(path)
    } else {
        let name = format!("{name}{}", std::env::consts::EXE_SUFFIX);
        let sibling = std::env::current_exe()
            .map_err(|e| e.to_string())?
            .with_file_name(&name);
        if sibling.is_file() {
            sibling
        } else {
            name.into()
        }
    };
    let mut cmd = Command::new(path);
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped());
    #[cfg(windows)]
    crate::windows::background(&mut cmd);
    Ok(cmd)
}

#[tauri::command]
async fn connect(
    server: State<'_, Server>,
    args: State<'_, Args>,
    events: Channel<Value>,
) -> Result<(), String> {
    let mut cmd = args.server_command()?;
    let mut slot = server.0.lock().map_err(|e| e.to_string())?;
    // A webview reload gets a fresh channel and closes the previous child's stdin.
    slot.take();
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("无法启动 pie server，请检查 PIE_BIN。{e}"))?;
    let mut input = child.stdin.take().unwrap();
    let output = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::sync_channel::<String>(128);
    *slot = Some(tx);
    std::thread::spawn(move || {
        for line in rx {
            if writeln!(input, "{line}").is_err() {
                break;
            }
        }
        // EOF asks the server to cancel work, save and release leases.
    });
    std::thread::spawn(move || {
        for line in BufReader::new(output).lines().map_while(Result::ok) {
            if let Ok(msg) = serde_json::from_str(&line) {
                let _ = events.send(msg);
            }
        }
        let _ = child.wait();
        let _ = events.send(json!({"method":"server/disconnected"}));
    });
    Ok(())
}

#[tauri::command]
fn send(server: State<'_, Server>, message: Value) -> Result<(), String> {
    server
        .0
        .lock()
        .map_err(|e| e.to_string())?
        .as_ref()
        .ok_or("尚未连接")?
        .try_send(message.to_string())
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn choose_directory(app: tauri::AppHandle, cwd: PathBuf) -> Result<Option<PathBuf>, String> {
    use tauri_plugin_dialog::DialogExt;
    app.dialog()
        .file()
        .set_directory(cwd)
        .blocking_pick_folder()
        .map(|path| path.into_path().map_err(|e| e.to_string()))
        .transpose()
}

pub fn run() {
    let args = Args::parse();
    let mut context = tauri::generate_context!();
    let panel = args.dive;
    if panel {
        context.config_mut().app.windows.clear();
    }
    let builder = tauri::Builder::default()
        .manage(dive::Panel::default())
        .setup(move |app| {
            if panel {
                #[cfg(target_os = "macos")]
                crate::macos::panel(app);
                dive::window(app)?;
            }
            Ok(())
        })
        .manage(args)
        .plugin(tauri_plugin_dialog::init())
        .manage(Server::default());
    #[cfg(target_os = "macos")]
    let builder = crate::macos::configure(builder);
    builder
        .invoke_handler(tauri::generate_handler![
            connect,
            send,
            choose_directory,
            #[cfg(target_os = "macos")]
            crate::dictation::dictation_start,
            #[cfg(target_os = "macos")]
            crate::dictation::dictation_stop,
            #[cfg(windows)]
            crate::windows::dictate,
            #[cfg(not(any(windows, target_os = "macos")))]
            dictate,
            dive::submit,
            dive::steer,
            dive::stop,
            dive::resize,
            dive::close
        ])
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::Destroyed = event {
                window.state::<dive::Panel>().stop();
                window.state::<Server>().0.lock().unwrap().take();
            }
        })
        .run(context)
        .expect("启动 Pie");
}

#[cfg(not(any(windows, target_os = "macos")))]
#[tauri::command]
fn dictate() -> Result<(), String> {
    Err("请使用系统语音输入快捷键".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_forwards_tools_before_server_on_every_connect() {
        for (args, expected) in [
            (vec![], vec!["server", "--app"]),
            (
                vec!["--tools", "core,exec,task"],
                vec!["--tools", "core,exec,task", "server", "--app"],
            ),
            (
                vec!["--tools=read,edit"],
                vec!["--tools", "read,edit", "server", "--app"],
            ),
            (vec!["--tools", ""], vec!["--tools", "", "server", "--app"]),
        ] {
            let cli = Args::try_parse_from(std::iter::once("pie-app").chain(args)).unwrap();
            let cmd = cli.server_command().unwrap();
            assert_eq!(cmd.get_args().collect::<Vec<_>>(), expected);
        }
        assert!(Args::try_parse_from(["pie-app", "--tools"]).is_err());
    }
}
