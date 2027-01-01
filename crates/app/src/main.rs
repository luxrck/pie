#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[cfg(target_os = "macos")]
use pie_app_lib::{cloud, dictation};
mod dive;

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
struct Args {
    /// 本次启动使用的工具（如 core,exec,task）。空串禁用全部工具，省略则沿用 Pie 配置
    #[arg(long)]
    tools: Option<String>,
    /// 仅打开 Dive 输入框
    #[arg(long, conflicts_with = "tools")]
    dive: bool,
    #[arg(last = true, requires = "dive", hide = true)]
    options: Vec<std::ffi::OsString>,
}

impl Args {
    fn server_command(&self, pie: PathBuf) -> Command {
        let mut cmd = Command::new(pie);
        if let Some(tools) = &self.tools {
            cmd.arg("--tools").arg(tools);
        }
        cmd.args(["server", "--app"]);
        // GUI 子系统的 pie-app 没有控制台，起 console 子系统的 pie server 时 Windows 会
        // 新开一个控制台窗口；server 只走管道，不需要控制台。
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        cmd
    }
}

#[derive(Default)]
struct Server(Mutex<Option<mpsc::SyncSender<String>>>);

fn executable() -> Result<PathBuf, String> {
    if let Some(path) = std::env::var_os("PIE_BIN") {
        return Ok(path.into());
    }
    let name = format!("pie{}", std::env::consts::EXE_SUFFIX);
    let sibling = std::env::current_exe()
        .map_err(|e| e.to_string())?
        .with_file_name(&name);
    if sibling.is_file() {
        return Ok(sibling);
    }
    Ok(name.into())
}

#[tauri::command]
async fn connect(
    server: State<'_, Server>,
    args: State<'_, Args>,
    events: Channel<Value>,
) -> Result<(), String> {
    let mut cmd = args.server_command(executable()?);
    #[cfg(target_os = "macos")]
    {
        cmd.env_remove("PIE_APP_SETTINGS");
        if let Some(settings) = cloud::load().await {
            cmd.env("PIE_APP_SETTINGS", settings.to_string());
        }
    }
    let mut slot = server.0.lock().map_err(|e| e.to_string())?;
    // A webview reload gets a fresh channel and closes the previous child's stdin.
    slot.take();
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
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

fn main() {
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
                dive::window(app)?;
            }
            Ok(())
        })
        .manage(args)
        .plugin(tauri_plugin_dialog::init())
        .manage(Server::default());
    #[cfg(target_os = "macos")]
    let builder = builder
        .invoke_handler(tauri::generate_handler![
            connect,
            send,
            choose_directory,
            cloud::cloud,
            dictation::dictation_start,
            dictation::dictation_stop,
            dive::submit,
            dive::steer,
            dive::stop,
            dive::resize,
            dive::close
        ])
        .on_page_load(|webview, _| {
            let _ = webview.run_on_main_thread(dictation::reset);
        });
    #[cfg(not(target_os = "macos"))]
    let builder = builder.invoke_handler(tauri::generate_handler![
        connect,
        send,
        choose_directory,
        dive::dictate,
        dive::submit,
        dive::steer,
        dive::stop,
        dive::resize,
        dive::close
    ]);
    builder
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::Destroyed = event {
                #[cfg(target_os = "macos")]
                dictation::reset();
                window.state::<dive::Panel>().stop();
                window.state::<Server>().0.lock().unwrap().take();
            }
        })
        .run(context)
        .expect("启动 Pie");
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
            let cmd = cli.server_command("pie".into());
            assert_eq!(cmd.get_args().collect::<Vec<_>>(), expected);
        }
        assert!(Args::try_parse_from(["pie-app", "--tools"]).is_err());
    }
}
