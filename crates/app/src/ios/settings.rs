//! The local WebView can replace the key, but never reads a saved key.
use crate::mobile::Server;
use pie_core::{config::Config, llm::LlmClient};
use security_framework::passwords::{get_generic_password, set_generic_password};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tauri::State;

const SERVICE: &str = "dev.pie.app.model";
const ACCOUNT: &str = "local";

#[derive(Deserialize, Serialize)]
pub(crate) struct Provider {
    base_url: String,
    api_key: String,
    model: String,
}

impl Provider {
    fn apply(&self, config: &mut Config) {
        config.base_url.clone_from(&self.base_url);
        config.api_key.clone_from(&self.api_key);
        config.model.clone_from(&self.model);
    }

    fn validate(&mut self, config: &Config) -> Result<(), String> {
        let url = tauri::Url::parse(self.base_url.trim()).map_err(|_| "请填写完整的 HTTPS 地址")?;
        if url.scheme() != "https"
            || !url.has_host()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err("请使用不含账号、参数或片段的 HTTPS 地址".into());
        }
        self.base_url = url.as_str().trim_end_matches('/').into();
        self.api_key = self.api_key.trim().into();
        if self.api_key.is_empty() {
            if self.base_url != config.base_url.trim_end_matches('/') {
                return Err("更换地址后请重新填写 API Key".into());
            }
            self.api_key.clone_from(&config.api_key);
        }
        if self.api_key.is_empty() || !self.api_key.bytes().all(|b| b.is_ascii_graphic()) {
            return Err("请填写有效的 API Key".into());
        }
        self.model = self.model.trim().into();
        if self.model.is_empty() || self.model.contains(char::is_control) {
            return Err("请填写默认模型 ID".into());
        }
        Ok(())
    }
}

pub(crate) fn load(config: &mut Config) {
    if let Ok(bytes) = get_generic_password(SERVICE, ACCOUNT)
        && let Ok(provider) = serde_json::from_slice::<Provider>(&bytes)
    {
        provider.apply(config);
    }
}

#[tauri::command]
pub(crate) fn model_settings(server: State<'_, Server>) -> Result<Value, String> {
    let config = server
        .0
        .lock()
        .unwrap()
        .as_ref()
        .ok_or("尚未连接")?
        .config();
    Ok(
        json!({"base_url":config.base_url.trim_end_matches('/'), "has_key":!config.api_key.is_empty(), "model":config.model}),
    )
}

#[tauri::command]
pub(crate) async fn test_provider(
    server: State<'_, Server>,
    mut provider: Provider,
) -> Result<Vec<String>, String> {
    let mut config = server
        .0
        .lock()
        .unwrap()
        .as_ref()
        .ok_or("尚未连接")?
        .config();
    provider.validate(&config)?;
    provider.apply(&mut config);
    config.max_retries = 0;
    let client = LlmClient::new(&config).map_err(|_| "无法创建模型连接")?;
    let models = tokio::time::timeout(std::time::Duration::from_secs(12), client.models())
        .await
        .map_err(|_| "连接超时，请检查地址和网络")?
        .map_err(|e| match e.status() {
            Some(401 | 403) => "认证失败，请检查 API Key",
            Some(404 | 405) => "未找到模型列表，请检查地址或手动填写模型 ID",
            Some(429) => "请求过于频繁，请稍后再试",
            _ => "无法获取模型列表，请检查地址和网络",
        })?;
    let mut ids: Vec<_> = models.into_iter().map(|m| m.id).collect();
    ids.sort();
    ids.dedup();
    Ok(ids)
}

#[tauri::command]
pub(crate) fn save_provider(
    server: State<'_, Server>,
    mut provider: Provider,
) -> Result<(), String> {
    let host = server.0.lock().unwrap();
    let host = host.as_ref().ok_or("尚未连接")?;
    let mut config = host.config();
    provider.validate(&config)?;
    provider.apply(&mut config);
    // Save the endpoint and its credential together so a failed update cannot mix accounts.
    let bytes = serde_json::to_vec(&provider).map_err(|_| "无法保存模型配置")?;
    host.configure(&config, || {
        set_generic_password(SERVICE, ACCOUNT, &bytes)
            .map_err(|_| "无法写入本机钥匙串，请解锁后重试".into())
    })
}
