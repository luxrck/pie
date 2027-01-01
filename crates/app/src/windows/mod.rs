use std::{os::windows::process::CommandExt, process::Command};

// Both child processes communicate over pipes and need no console window.
pub(crate) fn background(cmd: &mut Command) {
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
}

#[tauri::command]
pub(crate) fn dictate(window: tauri::WebviewWindow) -> Result<(), String> {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
    if window.label() != "dive" || !window.is_focused().unwrap_or(false) {
        return Err("请先聚焦 Dive 输入框".into());
    }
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
    Err("无法启动系统听写，请使用系统语音输入快捷键".into())
}
