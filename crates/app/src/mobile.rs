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

// Let the WebView keep layout and navigation. Only the floating controls
// are native, and only when UIKit supplies the system glass configuration.
#[cfg(target_os = "ios")]
#[tauri::command]
async fn toolbar(
    webview: tauri::Webview,
    layout: Option<[f64; 3]>,
    dark: bool,
    enabled: bool,
) -> Result<bool, String> {
    use block2::RcBlock;
    use objc2::MainThreadMarker;
    use objc2_core_foundation::{CGPoint, CGRect, CGSize};
    use objc2_foundation::NSString;
    use objc2_ui_kit::{
        NSObjectUIAccessibility, UIAction, UIButton, UIButtonConfiguration,
        UIButtonConfigurationCornerStyle, UIColor, UIUserInterfaceStyle, UIView,
    };
    unsafe extern "C" {
        fn pie_toolbar_icon(config: *const UIButtonConfiguration, compose: bool);
    }

    if !objc2::available!(ios = 26.0) {
        return Ok(false);
    }
    let (tx, rx) = tokio::sync::oneshot::channel();
    let app = webview.app_handle().clone();
    let label = webview.label().to_owned();
    webview.with_webview(move |platform| {
        let Some(mtm) = MainThreadMarker::new() else { return };
        // SAFETY: Tauri lends this WKWebView (a UIView) on the main thread
        // for the duration of the closure. No raw pointers escape it.
        let view = unsafe { &*platform.inner().cast::<UIView>() };
        let Some(parent) = view.superview() else { return };
        for (tag, id, title) in [
            (0x50494501, "sidebar", "展开侧栏"),
            (0x50494502, "new", "新建会话"),
        ] {
            let existing = parent.viewWithTag(tag);
            let Some([inset, top, size]) = layout else {
                if let Some(button) = existing {
                    button.setHidden(true);
                }
                continue;
            };
            let button = if let Some(button) = existing {
                let Ok(button) = button.downcast::<UIButton>() else { return };
                button
            } else {
                let config = UIButtonConfiguration::glassButtonConfiguration(mtm);
                config.setCornerStyle(UIButtonConfigurationCornerStyle::Capsule);
                config.setBaseForegroundColor(Some(&UIColor::labelColor()));
                // SAFETY: UIKit borrows the configuration on this main thread.
                unsafe { pie_toolbar_icon(&*config, id == "new") };
                let app = app.clone();
                let label = label.clone();
                let handler = RcBlock::new(move |_: std::ptr::NonNull<UIAction>| {
                    if let Some(webview) = app.get_webview_window(&label) {
                        let _ = webview.eval(format!(
                            "document.querySelector('body.native-toolbar.fold:not(:has(dialog[open])) #{id}')?.click()"
                        ));
                    }
                });
                // SAFETY: UIAction copies the block, whose captures are owned.
                let action = unsafe { UIAction::actionWithHandler(RcBlock::as_ptr(&handler), mtm) };
                let button = UIButton::buttonWithConfiguration_primaryAction(&config, Some(&action));
                button.setAccessibilityLabel(Some(&NSString::from_str(title)), mtm);
                button.setTag(tag);
                parent.addSubview(&button);
                button
            };
            let x = if id == "new" { view.bounds().size.width - size - inset } else { inset };
            let frame = CGRect::new(CGPoint::new(x, top), CGSize::new(size, size));
            button.setFrame(view.convertRect_toView(frame, Some(&parent)));
            button.setOverrideUserInterfaceStyle(if dark { UIUserInterfaceStyle::Dark } else { UIUserInterfaceStyle::Light });
            button.setEnabled(id == "sidebar" || enabled);
            button.setHidden(false);
        }
        let _ = tx.send(layout.is_some());
    }).map_err(|e| e.to_string())?;
    Ok(rx.await.unwrap_or(false))
}

#[cfg(target_os = "ios")]
#[tauri::command]
async fn device_menu(
    webview: tauri::Webview,
    name: String,
    anchor: [f64; 4],
    dark: bool,
) -> Result<bool, String> {
    use block2::RcBlock;
    use std::ffi::{CString, c_char, c_void};
    unsafe extern "C" {
        fn pie_device_menu(
            view: *mut c_void,
            name: *const c_char,
            anchor: *const f64,
            dark: bool,
            done: *mut c_void,
        );
    }
    let name = CString::new(name).map_err(|_| "设备名称无效")?;
    let (tx, rx) = tokio::sync::oneshot::channel();
    webview
        .with_webview(move |platform| {
            let sender = std::cell::Cell::new(Some(tx));
            let done = RcBlock::new(move |confirmed: u8| {
                if let Some(tx) = sender.take() {
                    let _ = tx.send(confirmed != 0);
                }
            });
            // SAFETY: The main-thread call borrows the view, UTF-8 name and four
            // coordinates. UIKit copies the callback into its action handlers.
            unsafe {
                pie_device_menu(
                    platform.inner().cast(),
                    name.as_ptr(),
                    anchor.as_ptr(),
                    dark,
                    RcBlock::as_ptr(&done).cast(),
                )
            }
        })
        .map_err(|e| e.to_string())?;
    Ok(rx.await.unwrap_or(false))
}

// The camera preview and the numeric keypad stay in UIKit. Only the scanned
// invitation or six typed digits cross the boundary to the local device UI.
#[cfg(target_os = "ios")]
#[tauri::command]
async fn pair_input(webview: tauri::Webview, camera: bool) -> Result<Option<String>, String> {
    use block2::RcBlock;
    use std::ffi::{CStr, c_char, c_void};
    unsafe extern "C" {
        fn pie_pair_input(view: *mut c_void, camera: bool, done: *mut c_void);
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
            unsafe {
                pie_pair_input(
                    platform.inner().cast(),
                    camera,
                    RcBlock::as_ptr(&done).cast(),
                )
            }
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
    let builder = builder.invoke_handler(tauri::generate_handler![
        connect,
        send,
        toolbar,
        device_menu,
        pair_input,
        crate::cloud::cloud
    ]);
    #[cfg(not(target_os = "ios"))]
    let builder = builder.invoke_handler(tauri::generate_handler![connect, send]);
    builder.run(tauri::generate_context!()).expect("启动 Pie");
}
