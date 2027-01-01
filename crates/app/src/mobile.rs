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
    #[cfg(target_os = "ios")]
    let settings = crate::cloud::load().await;
    #[cfg(not(target_os = "ios"))]
    let settings = None;
    let (tx, mut rx) = pie_server::mobile(root, workspace, settings)?;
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

#[tauri::mobile_entry_point]
pub fn run() {
    // Tauri creates its HTTP client before the first Pie session.
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let builder = tauri::Builder::default().manage(Server::default());
    #[cfg(target_os = "ios")]
    let builder =
        builder.invoke_handler(tauri::generate_handler![connect, send, crate::cloud::cloud]);
    #[cfg(not(target_os = "ios"))]
    let builder = builder.invoke_handler(tauri::generate_handler![connect, send]);
    builder.run(tauri::generate_context!()).expect("启动 Pie");
}
