use super::Args;
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Write},
    path::PathBuf,
    process::{ChildStdin, Command, Stdio},
    sync::{Arc, Mutex},
};
use tauri::{State, WebviewUrl, WebviewWindow, WebviewWindowBuilder, ipc::Channel};

#[derive(Default)]
enum Task {
    #[default]
    Idle,
    Running(ChildStdin),
    Stopping,
}

#[derive(Default)]
pub struct Panel {
    input: Arc<Mutex<Task>>,
}

impl Panel {
    pub fn stop(&self) {
        let mut task = self.input.lock().unwrap();
        if matches!(*task, Task::Running(_)) {
            *task = Task::Stopping;
        }
    }
}

fn placement(monitor: &tauri::Monitor, height: f64) -> (f64, f64, f64) {
    let scale = monitor.scale_factor();
    let area = monitor.work_area();
    let width = (area.size.width as f64 / scale).min(422.);
    let x = (area.position.x as f64 + area.size.width as f64 / 2.) / scale - width / 2.;
    let y = (area.position.y as f64 + area.size.height as f64) / scale - height - 18.;
    (x.round(), y.round(), width)
}

const HEIGHT: f64 = 68.;

pub fn window(app: &mut tauri::App) -> tauri::Result<()> {
    #[cfg(target_os = "macos")]
    app.set_activation_policy(tauri::ActivationPolicy::Accessory);
    let mut builder = WebviewWindowBuilder::new(app, "dive", WebviewUrl::App("dive.html".into()))
        .title("Pie Dive")
        .decorations(false)
        .transparent(true)
        .shadow(false)
        .resizable(false)
        .skip_taskbar(true)
        .always_on_top(true)
        .content_protected(true)
        .inner_size(422., HEIGHT);
    if let Some(monitor) = app.primary_monitor()? {
        let (x, y, width) = placement(&monitor, HEIGHT);
        builder = builder.position(x, y).inner_size(width, HEIGHT);
    }
    builder.build()?.set_focus()
}

#[tauri::command]
pub fn resize(window: WebviewWindow, expanded: bool) -> Result<(), String> {
    if window.label() != "dive" {
        return Err("仅限 Dive 浮窗".into());
    }
    let height = if expanded { HEIGHT + 126. } else { HEIGHT };
    if let Some(monitor) = window.primary_monitor().map_err(|e| e.to_string())? {
        let (x, y, width) = placement(&monitor, height);
        window
            .set_size(tauri::LogicalSize::new(width, height))
            .map_err(|e| e.to_string())?;
        window
            .set_position(tauri::LogicalPosition::new(x, y))
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[tauri::command]
pub fn close(window: WebviewWindow) -> Result<(), String> {
    if window.label() == "dive" {
        window.close().map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[tauri::command]
pub fn stop(panel: State<'_, Panel>) {
    panel.stop();
}

fn command(args: &Args) -> Result<Command, String> {
    let name = format!("pie-dive{}", std::env::consts::EXE_SUFFIX);
    let path = if let Some(path) = std::env::var_os("PIE_DIVE_BIN") {
        PathBuf::from(path)
    } else {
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
    cmd.args(&args.options)
        .env("PIE_DIVE_PANEL_PID", std::process::id().to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    Ok(cmd)
}

#[tauri::command]
pub fn steer(panel: State<'_, Panel>, text: String) -> Result<(), String> {
    let mut task = panel.input.lock().unwrap();
    let Task::Running(pipe) = &mut *task else {
        return Err("任务已经结束".into());
    };
    writeln!(pipe, "{}", json!(text)).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn submit(
    args: State<'_, Args>,
    panel: State<'_, Panel>,
    text: String,
    events: Channel<Value>,
) -> Result<(), String> {
    if !args.dive || text.trim().is_empty() {
        return Err("缺少 Dive 任务".into());
    }
    let input = panel.input.clone();
    let mut slot = input.lock().unwrap();
    let line = json!(text);
    if !matches!(*slot, Task::Idle) {
        return Err("已有任务正在执行".into());
    }
    let mut child = command(&args)?
        .spawn()
        .map_err(|e| format!("无法启动 pie-dive。{e}"))?;
    let mut pipe = child.stdin.take().unwrap();
    if let Err(e) = writeln!(pipe, "{line}") {
        drop(pipe);
        let _ = child.wait();
        return Err(e.to_string());
    }
    *slot = Task::Running(pipe);
    drop(slot);
    std::thread::spawn(move || {
        let mut result = None;
        for line in BufReader::new(child.stdout.take().unwrap())
            .lines()
            .map_while(Result::ok)
        {
            let Ok(event) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            match event["state"].as_str() {
                Some("step" | "steered") => {
                    let _ = events.send(event);
                }
                Some("done" | "error") => result = Some(event),
                _ => {}
            }
        }
        let status = child.wait();
        let stopped = matches!(std::mem::take(&mut *input.lock().unwrap()), Task::Stopping);
        let result = if stopped {
            json!({"state":"stopped"})
        } else {
            result.unwrap_or_else(
                || json!({"state":"error","text":format!("Dive 意外退出。{status:?}")}),
            )
        };
        let _ = events.send(result);
    });
    Ok(())
}

#[cfg(not(target_os = "macos"))]
#[tauri::command]
pub fn dictate(window: WebviewWindow) -> Result<(), String> {
    if window.label() != "dive" || !window.is_focused().unwrap_or(false) {
        return Err("请先聚焦 Dive 输入框".into());
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
        // System voice typing writes into the focused text field and owns the microphone.
        let keys = [
            (VK_LWIN, 0),
            (VK_H, 0),
            (VK_H, KEYEVENTF_KEYUP),
            (VK_LWIN, KEYEVENTF_KEYUP),
        ]
        .map(|(key, flags)| INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: key,
                    dwFlags: flags,
                    ..Default::default()
                },
            },
        });
        // SAFETY: all four keyboard records are initialized and live until SendInput returns.
        if unsafe { SendInput(4, keys.as_ptr(), size_of::<INPUT>() as i32) } == 4 {
            return Ok(());
        }
    }
    Err("无法启动系统听写，请使用系统语音输入快捷键".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn panel_preserves_scope_and_model_options() {
        for options in [
            vec![],
            vec!["--window", "12:34", "--model", "test", "--no-save"],
        ] {
            let args = Args::try_parse_from(
                ["pie-app", "--dive", "--"]
                    .into_iter()
                    .chain(options.clone()),
            )
            .unwrap();
            assert!(args.dive);
            assert_eq!(
                command(&args).unwrap().get_args().collect::<Vec<_>>(),
                options
            );
        }
        assert!(Args::try_parse_from(["pie-app", "--dive", "--tools", "bash"]).is_err());
    }
}
