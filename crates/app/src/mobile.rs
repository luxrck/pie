//! Mobile hosts share the server and the WebView. No subprocess or desktop shell.

use serde_json::{Value, json};
use std::sync::Mutex;
use tauri::{Manager, State, ipc::Channel};
use tokio::sync::mpsc;

#[derive(Default)]
struct Server(Mutex<Option<mpsc::Sender<String>>>);

#[tauri::command]
async fn connect(
    app: tauri::AppHandle,
    server: State<'_, Server>,
    events: Channel<Value>,
) -> Result<(), String> {
    let root = app.path().app_data_dir().map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&root).map_err(|e| e.to_string())?;
    #[cfg(target_os = "ios")]
    let workspace = app.path().document_dir().map_err(|e| e.to_string())?;
    #[cfg(target_os = "android")]
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).map_err(|e| e.to_string())?;
    let (tx, mut rx) = pie_server::mobile(root, workspace)?;
    server.0.lock().unwrap().replace(tx);
    tauri::async_runtime::spawn(async move {
        while let Some(line) = rx.recv().await {
            if let Ok(msg) = serde_json::from_str(&line) {
                let _ = events.send(msg);
            }
        }
        let _ = events.send(json!({"method":"server/disconnected"}));
    });
    Ok(())
}

#[tauri::command]
fn send(server: State<'_, Server>, message: Value) -> Result<(), String> {
    server
        .0
        .lock()
        .unwrap()
        .as_ref()
        .ok_or("尚未连接")?
        .try_send(message.to_string())
        .map_err(|e| e.to_string())
}

// The iOS window owns the status bar. CSS color-scheme only affects WebKit.
#[cfg(target_os = "ios")]
#[tauri::command]
fn appearance(webview: tauri::Webview, dark: bool) -> Result<(), String> {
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
#[cfg(target_os = "ios")]
#[tauri::command]
async fn pair_input(webview: tauri::Webview) -> Result<Option<String>, String> {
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

#[tauri::mobile_entry_point]
pub fn run() {
    // Tauri creates its HTTP client before the first Pie session.
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let builder = tauri::Builder::default().manage(Server::default());
    #[cfg(target_os = "ios")]
    let builder = builder
        .setup(|app| {
            unsafe extern "C" {
                fn pie_keyboard(view: *mut std::ffi::c_void);
            }
            tauri::WebviewWindowBuilder::from_config(app, &app.config().app.windows[0])?
                .with_input_accessory_view_builder(|_| None)
                .build()?
                .with_webview(|platform| {
                    // SAFETY: Tauri supplies the live WKWebView on the main thread.
                    unsafe { pie_keyboard(platform.inner().cast()) }
                })?;
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            connect, send, appearance, pair_input
        ]);
    #[cfg(not(target_os = "ios"))]
    let builder = builder.invoke_handler(tauri::generate_handler![connect, send]);
    builder.run(tauri::generate_context!()).expect("启动 Pie");
}
