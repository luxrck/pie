//! Share a small set of App defaults. Never serialize the entire local config.
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::ffi::{CStr, CString, c_char, c_void};

unsafe extern "C" {
    fn pie_cloud(action: *const c_char, contents: *const c_char) -> *mut c_char;
    fn free(ptr: *mut c_void);
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    model: String,
    reasoning_effort: String,
    follow_up: String,
}
fn valid(data: &Settings) -> bool {
    !data.model.trim().is_empty()
        && data.model.len() <= 256
        && !data.model.contains(char::is_control)
        && data.reasoning_effort.len() <= 32
        && !data.reasoning_effort.contains(char::is_control)
        && matches!(data.follow_up.as_str(), "steer" | "queue")
}

fn access(action: &str, settings: Option<Settings>) -> Result<Value, String> {
    let text = match (action, settings) {
        ("save", Some(data)) if valid(&data) => Some(
            CString::new(toml::to_string(&data).map_err(|_| "无法生成共享配置")?)
                .map_err(|_| "无效配置")?,
        ),
        ("read" | "folder" | "off", None) => None,
        ("container", None) if option_env!("PIE_ICLOUD_CONTAINER").is_some() => None,
        _ => return Err("无效的共享配置操作".into()),
    };
    let mode = CString::new(action).unwrap();
    // SAFETY: the native call borrows both strings synchronously and returns strdup'd JSON.
    let mut result: Value = unsafe {
        let raw = pie_cloud(
            mode.as_ptr(),
            text.as_ref().map_or(std::ptr::null(), |t| t.as_ptr()),
        );
        if raw.is_null() {
            return Err("无法读取共享设置".into());
        }
        let parsed = serde_json::from_slice(CStr::from_ptr(raw).to_bytes());
        free(raw.cast());
        parsed.map_err(|_| "共享设置返回无效")?
    };
    result["native"] = json!(option_env!("PIE_ICLOUD_CONTAINER").is_some());
    if let Some(Value::String(text)) = result.as_object_mut().unwrap().remove("text") {
        match toml::from_str::<Settings>(&text) {
            Ok(data) if valid(&data) => result["settings"] = json!(data),
            _ => result["error"] = json!("pie-settings.toml 格式错误，已使用本机配置。"),
        }
    }
    Ok(result)
}

#[tauri::command]
pub async fn cloud(action: String, settings: Option<Settings>) -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || access(&action, settings))
        .await
        .map_err(|e| e.to_string())?
}

pub async fn load() -> Option<Value> {
    cloud("read".into(), None)
        .await
        .ok()?
        .get("settings")
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn shared_settings_exclude_credentials_and_endpoints() {
        let input = "model='example'\nreasoning_effort='high'\nfollow_up='queue'\n";
        let settings: Settings = toml::from_str(input).unwrap();
        assert!(valid(&settings));
        for field in ["api_key", "base_url", "cwd", "tools"] {
            assert!(toml::from_str::<Settings>(&format!("{input}{field}='local'")).is_err());
        }
    }
}
