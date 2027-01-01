pub(crate) mod settings;
use std::path::PathBuf;
use tauri::Manager;

pub(crate) fn paths(app: &tauri::AppHandle) -> tauri::Result<(PathBuf, PathBuf)> {
    Ok((app.path().app_data_dir()?, app.path().document_dir()?))
}

pub(crate) fn setup(app: &mut tauri::App) -> Result<(), Box<dyn std::error::Error>> {
    unsafe extern "C" {
        fn pie_webview(view: *mut std::ffi::c_void);
    }
    tauri::WebviewWindowBuilder::from_config(app, &app.config().app.windows[0])?
        .with_input_accessory_view_builder(|_| None)
        .build()?
        .with_webview(|platform| {
            // SAFETY: Tauri supplies the live WKWebView on the main thread.
            unsafe { pie_webview(platform.inner().cast()) }
        })?;
    Ok(())
}

// The iOS window owns the status bar. CSS color-scheme only affects WebKit.
#[tauri::command]
pub(crate) fn appearance(webview: tauri::Webview, dark: bool) -> Result<(), String> {
    unsafe extern "C" {
        fn pie_appearance(view: *mut std::ffi::c_void, dark: bool);
    }
    webview
        .with_webview(move |platform| {
            // SAFETY: Tauri supplies the live WKWebView on the main thread.
            unsafe { pie_appearance(platform.inner().cast(), dark) }
        })
        .map_err(|e| e.to_string())
}

// The camera preview and the numeric keypad stay in UIKit. Only the scanned
// invitation or six typed digits cross the boundary to the local device UI.
#[tauri::command]
pub(crate) async fn pair_input(webview: tauri::Webview) -> Result<Option<String>, String> {
    use block2::RcBlock;
    use std::ffi::{CStr, c_char, c_void};
    unsafe extern "C" {
        fn pie_pair_input(view: *mut c_void, done: *mut c_void);
    }
    let (tx, rx) = tokio::sync::oneshot::channel();
    webview
        .with_webview(move |platform| {
            let sender = std::cell::Cell::new(Some(tx));
            let done = RcBlock::new(move |value: *const c_char| {
                if let Some(tx) = sender.take() {
                    // SAFETY: UIKit calls the block on the main thread with a borrowed UTF-8 string.
                    let text = (!value.is_null()).then(|| {
                        unsafe { CStr::from_ptr(value) }
                            .to_string_lossy()
                            .into_owned()
                    });
                    let _ = tx.send(text);
                }
            });
            // SAFETY: the view is borrowed for this call and the controller copies the block.
            unsafe { pie_pair_input(platform.inner().cast(), RcBlock::as_ptr(&done).cast()) }
        })
        .map_err(|e| e.to_string())?;
    rx.await.map_err(|_| "无法打开配对页面".to_owned())
}
