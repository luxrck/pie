pub mod dictation;

pub(crate) fn configure(builder: tauri::Builder<tauri::Wry>) -> tauri::Builder<tauri::Wry> {
    builder
        .on_page_load(|webview, _| {
            let _ = webview.run_on_main_thread(dictation::reset);
        })
        .on_window_event(|_, event| {
            if let tauri::WindowEvent::Destroyed = event {
                dictation::reset();
            }
        })
}

pub(crate) fn panel(app: &mut tauri::App) {
    app.set_activation_policy(tauri::ActivationPolicy::Accessory);
}
