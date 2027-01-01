use serde_json::{Value, json};
use std::{
    cell::RefCell,
    ffi::{CStr, c_char},
};
use tauri::ipc::Channel;

// AppKit serializes capture and all callbacks on the main thread. A late
// result from a discarded draft must never reach the next draft's channel.
thread_local! {
    static EVENTS: RefCell<Option<(u32, Channel<Value>)>> = const { RefCell::new(None) };
}

unsafe extern "C" {
    fn pie_dictation_start(id: u32, emit: extern "C" fn(u32, *const c_char, *const c_char));
    fn pie_dictation_stop(id: u32, cancel: bool);
}

extern "C" fn update(id: u32, state: *const c_char, text: *const c_char) {
    // SAFETY: Speech delivers non-null UTF-8 strings valid through this call.
    let (state, text) = unsafe {
        (
            CStr::from_ptr(state).to_string_lossy(),
            CStr::from_ptr(text).to_string_lossy(),
        )
    };
    let channel = EVENTS.with_borrow_mut(|slot| {
        let (token, channel) = slot.as_ref()?;
        if *token != id {
            return None;
        }
        let channel = channel.clone();
        if matches!(state.as_ref(), "final" | "error") {
            slot.take();
        }
        Some(channel)
    });
    if let Some(channel) = channel {
        let _ = channel.send(json!({"state":state,"text":text}));
    }
}

pub fn reset() {
    EVENTS.with_borrow_mut(|slot| slot.take());
    // SAFETY: Only called on the main thread. Zero means any active recording.
    unsafe {
        pie_dictation_stop(0, true);
    }
}

#[tauri::command]
pub fn dictation_start(
    app: tauri::AppHandle,
    id: u32,
    events: Channel<Value>,
) -> Result<(), String> {
    if id == 0 {
        return Err("语音输入编号无效".into());
    }
    app.run_on_main_thread(move || {
        reset();
        EVENTS.with_borrow_mut(|slot| *slot = Some((id, events)));
        unsafe {
            pie_dictation_start(id, update);
        }
    })
    .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn dictation_stop(app: tauri::AppHandle, id: u32, cancel: bool) -> Result<(), String> {
    app.run_on_main_thread(move || unsafe {
        pie_dictation_stop(id, cancel);
    })
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tauri::ipc::InvokeResponseBody;

    #[test]
    fn only_delivers_the_current_recording_until_its_final_result() {
        let (tx, rx) = std::sync::mpsc::channel();
        let channel = Channel::new(move |body| {
            if let InvokeResponseBody::Json(data) = body {
                tx.send(serde_json::from_str::<Value>(&data).unwrap())
                    .unwrap();
            }
            Ok(())
        });
        EVENTS.with_borrow_mut(|slot| *slot = Some((42, channel)));
        update(41, c"final".as_ptr(), c"旧草稿".as_ptr());
        update(42, c"partial".as_ptr(), c"你".as_ptr());
        update(42, c"final".as_ptr(), c"你好".as_ptr());
        update(42, c"partial".as_ptr(), c"迟到".as_ptr());
        assert_eq!(
            rx.try_iter().collect::<Vec<_>>(),
            [
                json!({"state": "partial", "text": "你"}),
                json!({"state": "final", "text": "你好"}),
            ]
        );
        assert!(EVENTS.with_borrow(Option::is_none));
    }
}
