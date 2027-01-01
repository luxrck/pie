//! Mobile hosts share the server and the WebView. No subprocess or desktop shell.

use crate::platform;
use serde_json::{Value, json};
use std::sync::Mutex;
use tauri::{State, ipc::Channel};

#[derive(Default)]
pub(crate) struct Server(pub(crate) Mutex<Option<pie_server::Mobile>>);

#[tauri::command]
async fn connect(
    app: tauri::AppHandle,
    server: State<'_, Server>,
    events: Channel<Value>,
) -> Result<(), String> {
    let (root, workspace) = platform::paths(&app).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&root).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&workspace).map_err(|e| e.to_string())?;
    #[cfg(target_os = "ios")]
    let setup = platform::settings::load;
    #[cfg(target_os = "android")]
    let setup = |_: &mut _| {};
    let (host, mut rx) = pie_server::mobile(root, workspace, setup)?;
    server.0.lock().unwrap().replace(host);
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
        .tx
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
    let builder = builder.setup(platform::setup);
    builder
        .invoke_handler(tauri::generate_handler![
            connect,
            send,
            #[cfg(target_os = "ios")]
            platform::appearance,
            #[cfg(target_os = "ios")]
            platform::pair_input,
            #[cfg(target_os = "ios")]
            platform::settings::model_settings,
            #[cfg(target_os = "ios")]
            platform::settings::test_provider,
            #[cfg(target_os = "ios")]
            platform::settings::save_provider
        ])
        .run(tauri::generate_context!())
        .expect("启动 Pie");
}
