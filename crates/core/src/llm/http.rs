//! Shared transport, timeouts and retry notifications.
use super::{Config, LlmError, wrong_json_message};
use crate::event::Topic;
use futures_util::StreamExt;
use std::time::Duration;

#[derive(Clone)]
pub(super) struct HttpClient {
    pub(crate) ui: crate::ui::Ui,
    http: reqwest::Client,
    api_key: String,
    base_url: String,
    pub(super) max_retries: u32,
    max_retry_delay: f64,
    /// 「等不到数据」的上限：建连 / 等响应头 / 流式两个数据块之间。**不是**整个请求的总时长。
    pub(super) timeout: Duration,
    /// 同一个数的秒值（只用于报错文案）。
    timeout_secs: f64,
}
impl std::fmt::Debug for HttpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpClient")
            .field("timeout", &self.timeout)
            .field("max_retries", &self.max_retries)
            .finish_non_exhaustive()
    }
}

/// 重试等待的上限：再长也不把一个回合卡死。
const RETRY_AFTER_MAX: f64 = 60.0;

/// 一次失败的处置（交给 `with_retry` 的判定闭包回答）。
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Retry {
    /// 退避后重试（占一次重试额度）
    Backoff,
    /// 立刻重试：不占额度、不退避——只给「重发本身就能解决」的情形（如摘掉 `stream_options`）
    Now,
    /// 放弃，把错误原样抛出去
    Give,
}

/// 默认判定：还留着额度且这个错误值得重试 → 退避重试；否则放弃。
pub(super) fn default_retry(max_retries: u32, attempt: u32, e: &LlmError) -> Retry {
    if attempt < max_retries && e.retryable() {
        Retry::Backoff
    } else {
        Retry::Give
    }
}

impl super::LlmClient {
    pub(crate) fn provider(&mut self, config: &Config) {
        let http = std::sync::Arc::make_mut(&mut self.http);
        http.base_url = config.base_url.trim_end_matches('/').to_owned();
        http.api_key.clone_from(&config.api_key);
        // Uploaded file IDs belong to the old endpoint and account.
        self.files = super::FileManager::new(self.http.clone(), config.files.clone());
        self.catalog = None;
    }
}

impl HttpClient {
    pub fn new(config: &Config) -> Result<Self, LlmError> {
        // TLS 的 crypto provider 只用 ring（reqwest 0.13 默认是 aws-lc-rs，要多一套 cmake/NASM 构建）；
        // 装过一次就全局生效，重复装会返回 Err —— 忽略即可。
        //
        // ⚠ `ring::default_provider` 从 rustls 0.23.48 起标了 deprecated（"no support for
        // post-quantum algorithms"）。这是**已知且接受**的取舍：我们连的是模型 API，握手不需要
        // 后量子抗性；而换 aws-lc-rs 会拉进 cmake/NASM 的 C 构建链，与本仓「零 C 依赖」冲突。
        // 上游没给不 deprecate 的 ring 入口（`Ring` / `SUPPORTED_SIG_ALGS` 都是 `pub(crate)`），
        // 所以就地 allow —— 不要因为这条 warning 就真去改 provider。
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let duration = |name: &str, secs: f64| {
            Duration::try_from_secs_f64(secs.max(1.0))
                .ok()
                .filter(|d| secs.is_finite() && std::time::Instant::now().checked_add(*d).is_some())
                .ok_or_else(|| LlmError::Protocol(format!("{name} 超出有效范围: {secs}")))
        };
        let timeout = duration("timeout_seconds", config.timeout_seconds)?;
        duration("max_retry_delay_seconds", config.max_retry_delay_seconds)?;
        let timeout_secs = config.timeout_seconds.max(1.0);
        let http = reqwest::Client::builder()
            // ⚠ **不**设 client 级 `.timeout()`：那作用在**整个请求（含 body）**上，流式长回答
            // （尤其 high 思考 + 大上下文）超过了就被砍，而且 reqwest 会把它归成 Decode，
            // 报成误导的「error decoding response body」。这里只限建连，其余等待点各自限时：
            // `send` 限响应头和错误体，成功响应的流式和非流式都按**静默期**限数据块。
            .connect_timeout(timeout)
            .user_agent(concat!("pie/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(LlmError::Transport)?;
        Ok(Self {
            http,
            ui: Default::default(),
            api_key: config.api_key.clone(),
            base_url: config.base_url.trim_end_matches('/').to_string(),
            max_retries: config.max_retries as u32,
            max_retry_delay: config.max_retry_delay_seconds,
            timeout,
            timeout_secs,
        })
    }

    pub(super) fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        self.http
            .request(method, format!("{}/{}", self.base_url, path))
            .bearer_auth(&self.api_key)
    }
    pub(super) fn timeout_error(&self, what: &'static str) -> LlmError {
        LlmError::Timeout {
            what,
            secs: self.timeout_secs,
        }
    }

    /// 发请求 + 检查状态码：**等响应头**（含读错误体）这一段受 `timeout` 限制。
    pub(super) async fn send(
        &self,
        req: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, LlmError> {
        let deadline = tokio::time::Instant::now() + self.timeout;
        let resp = tokio::time::timeout_at(deadline, req.send())
            .await
            .map_err(|_| self.timeout_error("响应头"))?
            .map_err(LlmError::Transport)?;
        let status = resp.status();
        if status.is_success() {
            return Ok(resp);
        }
        // 读错误体沿用原截止时间。即便读不完，也要按已收到的状态码决定是否重试。
        let retry_after = resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<f64>().ok());
        let body = match tokio::time::timeout_at(deadline, resp.text()).await {
            Ok(Ok(body)) => body,
            Ok(Err(e)) => format!("读取错误响应失败: {e}"),
            Err(_) => "读取错误响应超时".into(),
        };
        Err(LlmError::Api {
            status: status.as_u16(),
            body,
            retry_after,
        })
    }

    /// 非流式的一次完整往返：发请求 → 读完整 JSON。
    ///
    /// 超时口径与流式**一致**：`timeout` 是「**等不到数据**」的上限（建连 / 等响应头 / 任意两次
    /// 数据块之间），**不是**整条请求的总时长。以前这里是一个 timeout 包住整次往返，于是
    /// “服务端还在往里发字节、但总时长过了 60s” 会被误杀（慢链路 / 大 body / 边算边发的后端）。
    /// 现在进一块就重置一次：只要还在进数据，就不超时。
    ///
    /// ⚠ 它治不了“服务端算完才发”（真非流式后端在中途一个字节都没有）—— 那里要开流式，
    /// 让 reasoning/正文的增量把静默期打散。
    pub(super) async fn send_json<T>(&self, req: reqwest::RequestBuilder) -> Result<T, LlmError>
    where
        T: serde::de::DeserializeOwned,
    {
        let resp = self.send(req).await?; // 等响应头（含状态码）：一段静默
        let status = resp.status().as_u16();
        let ctype = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let mut body = Vec::new();
        let mut chunks = resp.bytes_stream();
        loop {
            match tokio::time::timeout(self.timeout, chunks.next()).await {
                Ok(Some(Ok(chunk))) => body.extend_from_slice(&chunk),
                Ok(Some(Err(e))) => return Err(LlmError::Transport(e)),
                Ok(None) => break, // body 正常结束
                Err(_) => return Err(self.timeout_error("响应")),
            }
        }
        serde_json::from_slice(&body)
            .map_err(|e| LlmError::Protocol(wrong_json_message(status, &ctype, &body, &e)))
    }

    /// **重试驱动器**（全文件唯一的重试循环）：跑 `op`，失败后由 `decide` 决定怎么办。
    ///
    /// 总共最多 `1 + max_retries` 次退避重试（`Retry::Now` 不占额度，见 `Retry` 的说明）。
    /// 三个调用点（`complete` / `models` / `stream`）差异都在各自那个 `decide` 里；
    /// `op` 每次调用都重新发一遍请求（流式在闭包里重建自己的累积状态）。
    pub(super) async fn with_retry<T, F, Fut, D>(
        &self,
        what: &str,
        mut op: F,
        mut decide: D,
    ) -> Result<T, LlmError>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Result<T, LlmError>>,
        D: FnMut(u32, &LlmError) -> Retry,
    {
        use crate::event::Topic;
        let mut attempt = 0u32;
        let mut progress = RetryGuard::new(&self.ui, what, 1);
        let result = loop {
            let tries = progress.tries;
            if tries > 1 {
                self.ui.bus.emit(
                    Topic::RetryStarted,
                    || serde_json::json!({"what":what,"attempt":tries}),
                );
            }
            match op().await {
                Ok(v) => break Ok(v),
                Err(e) => match decide(attempt, &e) {
                    Retry::Give => break Err(e),
                    Retry::Now => {
                        progress.tries += 1;
                        let tries = progress.tries;
                        self.ui.bus.emit(
                            Topic::RetryScheduled,
                            || serde_json::json!({"what":what,"attempt":tries,"delay":0}),
                        );
                    }
                    Retry::Backoff => {
                        attempt += 1;
                        progress.tries += 1;
                        let tries = progress.tries;
                        self.sleep_before_retry(attempt, tries, what, &e).await;
                    }
                },
            }
        };
        progress.finish(result.is_ok());
        result
    }

    async fn sleep_before_retry(&self, attempt: u32, tries: u32, what: &str, e: &LlmError) {
        let delay = retry_delay(self.max_retry_delay, e.retry_after());
        // 退避重试：**结构化**交出去（第几次 / 共几次 / 等多久），TUI 侧把它显示在状态栏
        // 右下角（`Retry 1/5 after 2.1s`，带倒计时），不进消息流。
        self.ui.bus.emit(
            crate::event::Topic::RetryScheduled,
            || serde_json::json!({"what":what,"attempt":tries,"delay":delay}),
        );
        self.ui
            .send(crate::ui::Msg::Notice(crate::ui::Notice::Progress {
                key: what.into(),
                retry: Some(crate::ui::Retry {
                    attempt,
                    total: self.max_retries,
                    delay,
                }),
                text: Some(format!(
                    "[retry] {what}失败（{}），{delay:.1}s 后第 {attempt}/{} 次重试",
                    e.brief(),
                    self.max_retries
                )),
            }));
        tokio::time::sleep(Duration::from_secs_f64(delay)).await;
    }
}

impl LlmError {
    fn retry_after(&self) -> Option<f64> {
        match self {
            LlmError::Api { retry_after, .. } => *retry_after,
            _ => None,
        }
    }
}

/// 本次重试前等待的秒数：**优先服务端 `Retry-After`**，否则 `max(1.0, random(0, max_delay))`。
///
/// 429/503 常带 `Retry-After`（服务端说多久后再来，比瞎退避准），夹在 `[1.0, 60.0]`：
/// 太短的限流等待没意义，太长会把一个回合卡死。没有该头时随机退避避免同时撞回来。
pub fn retry_delay(max_delay_seconds: f64, retry_after: Option<f64>) -> f64 {
    if let Some(ra) = retry_after {
        return RETRY_AFTER_MAX.min(1.0f64.max(ra));
    }
    // 不引 rand 依赖：拿当前时间的小数部分当 jitter 源足够（目的只是打散同时重试）
    let nanos = crate::config::now().subsec_nanos() as f64 / 1e9;
    1.0f64.max(nanos * max_delay_seconds.max(0.0))
}

pub(super) struct RetryGuard<'a> {
    ui: &'a crate::ui::Ui,
    what: &'a str,
    tries: u32,
    success: Option<bool>,
}
impl Drop for RetryGuard<'_> {
    fn drop(&mut self) {
        if self.tries > 1 {
            self.ui.bus.emit(Topic::RetryCompleted, || {
                serde_json::json!({
                    "what":self.what,"attempt":self.tries,"success":self.success.unwrap_or(false),
                    "cancelled":self.success.is_none()
                })
            });
            self.ui
                .send(crate::ui::Msg::Notice(crate::ui::Notice::Progress {
                    key: self.what.into(),
                    text: None,
                    retry: None,
                }));
        }
    }
}

impl<'a> RetryGuard<'a> {
    pub(super) fn new(ui: &'a crate::ui::Ui, what: &'a str, tries: u32) -> Self {
        Self {
            ui,
            what,
            tries,
            success: None,
        }
    }
    pub(super) fn finish(mut self, ok: bool) {
        self.success = Some(ok)
    }
}
