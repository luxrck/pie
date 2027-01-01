use std::path::PathBuf;
use tauri::Manager;

pub(crate) fn paths(app: &tauri::AppHandle) -> tauri::Result<(PathBuf, PathBuf)> {
    let root = app.path().app_data_dir()?;
    let workspace = root.join("workspace");
    Ok((root, workspace))
}
