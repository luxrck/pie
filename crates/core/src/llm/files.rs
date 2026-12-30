//! Files API and request-scoped attachment delivery.
use super::{
    Attachment, ContentPart, LlmError, Message,
    http::{HttpClient, Retry, default_retry},
};
use crate::config::{self, FilesConfig};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};
use tokio::sync::Mutex;

/// 上传的重试策略：**文档的超时 / 504 不重试**。
///
/// `default_retry` 把 `Timeout` 当可重试 —— 对文档那是灾难：5 次 × 300s ≈ 半小时，而且重传会让
/// 按页计费的解析再走一遍。`504` 是"解析超过时限"，重试几乎必然再超。
pub(super) fn upload_retry(max_retries: u32, attempt: u32, e: &LlmError) -> Retry {
    if matches!(e, LlmError::Timeout { .. }) || matches!(e, LlmError::Api { status: 504, .. }) {
        return Retry::Give;
    }
    default_retry(max_retries, attempt, e)
}

/// 上传表单的**文本字段**及其顺序：`purpose` 必须在 `file` 那个 part 之前（服务端要求，写反了
/// 返回 400）；`expires_after` 是 DeepSeek 扩展字段（`ttl_days = 0` 就不发，服务端当永久件）。
///
/// 单独抽出来是为了**能测顺序**：`reqwest::multipart::Form` 不暴露已经加进去的 parts，
/// 只能把"字段序列"这一层做成纯函数。
pub(super) fn upload_fields(purpose: Purpose, ttl_days: i64) -> Vec<(&'static str, String)> {
    let mut fields = vec![("purpose", purpose.as_str().to_string())];
    let seconds = ttl_days.clamp(0, TTL_MAX_DAYS) * 86_400;
    if seconds > 0 {
        fields.push(("expires_after[anchor]", "created_at".to_string()));
        fields.push(("expires_after[seconds]", seconds.to_string()));
    }
    fields
}

/// 服务端上传件（`GET /files` 的条目）：字段缺失给 None，别让展示层崩。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct FileObject {
    pub id: String,
    pub filename: Option<String>,
    /// `user_data` / `text_recognition` / `rich_layout_recognition`。按字符串收着而不是枚举：
    /// 服务端多出一个没见过的用途，不该把整个列表搞挂。
    pub purpose: Option<String>,
    pub bytes: Option<i64>,
    pub created_at: Option<i64>,
    pub expires_at: Option<i64>,
}

/// 上传件的用途（`POST /files` 的 `purpose` 字段）。
///
/// 服务端只认这三个。"不投递文档"是本地的档（[`crate::config::DocPurpose::Off`]），它**不映射**
/// 到这里（[`Purpose::from_doc`] → `None`）：给服务端发 `off` 在类型上就构造不出来。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Purpose {
    /// 原样收下：图片 / 纯文本（txt、md、csv、json、代码）/ 表格（XLSX、XLS → md）/ 电子书（EPUB、MOBI → md）。
    UserData,
    /// 只解析文字：PDF / Word / PowerPoint（文档里的图表、照片会被丢掉）。
    TextRecognition,
    /// 图文混排：文档里的图裁出来按原位置一起交给模型（占每个请求的图片配额）。
    RichLayoutRecognition,
}

impl Purpose {
    /// 服务端字段值（上传表单的 `purpose` 与 `GET /files?purpose=` 都用它）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UserData => "user_data",
            Self::TextRecognition => "text_recognition",
            Self::RichLayoutRecognition => "rich_layout_recognition",
        }
    }

    /// 是不是"上传时就解析"的那类（PDF / Office）：决定超时口径与"不能当图用"。
    pub fn is_parsed(self) -> bool {
        !matches!(self, Self::UserData)
    }

    /// 配置层 → 协议层：`off` 给 `None`（不投递），其余一一对应。
    pub fn from_doc(doc: crate::config::DocPurpose) -> Option<Self> {
        match doc {
            crate::config::DocPurpose::Off => None,
            crate::config::DocPurpose::Text => Some(Self::TextRecognition),
            crate::config::DocPurpose::Rich => Some(Self::RichLayoutRecognition),
        }
    }
}

/// 服务端允许的上传有效期上限（天）。
pub const TTL_MAX_DAYS: i64 = 30;

impl FileManager {
    /// 上传一个文件（multipart），返回服务端 `FileObject`。
    ///
    /// - `purpose` 决定服务端怎么收：`user_data` 原样收下；两个 `*_recognition` 是**上传时就解析**
    ///   （解析成功才返回，这类件只能通过 `file_id` 引用、不能当图用）。
    /// - **`purpose` 必须排在 `file` 之前**（服务端硬要求，写反了 400）。reqwest 的 multipart 按加入
    ///   顺序序列化 —— 所以先 `.text("purpose", …)` 再 `.part("file", …)`。
    /// - 超时**统一用 `timeout_seconds`**（静默期口径）：建连 / 发完 body 等响应头 / 逐块读 body，
    ///   三段各自受它限。文档解析期间服务端一个字节都不发，所以「等服务端」那一段的预算就是它 ——
    ///   调大它（默认 3600s）同时放宽了慢网大文件的上传（`req.send()` 覆盖整个 body 上传）。
    /// - `expires_after` 是 DeepSeek 扩展字段，用**方括号展开**的两个表单字段发：
    ///   `expires_after[anchor]=created_at`、`expires_after[seconds]=N` ——
    ///   这是 OpenAI SDK 内部 `_serialize_multipartform`（`stringify_items(array_format="brackets")`）
    ///   干的事，也是**服务端唯一认的编码**：实测把 JSON 串（无论 part 是不是 application/json）
    ///   当单个字段发，响应里 `expires_at` 都是 `null`（= 服务端当永久件收下了）。
    pub async fn upload_bytes(
        &self,
        data: Vec<u8>,
        filename: &str,
        mime: &str,
        purpose: Purpose,
        ttl_days: i64,
    ) -> Result<FileObject, LlmError> {
        let filename = filename.to_string();
        let mime = mime.to_string();
        let parsed = purpose.is_parsed();
        self.http
            .with_retry(
                if parsed {
                    "文档上传"
                } else {
                    "文件上传"
                },
                || {
                    let data = data.clone();
                    let filename = filename.clone();
                    let mime = mime.clone();
                    async move {
                        let part = reqwest::multipart::Part::bytes(data)
                            .file_name(filename)
                            .mime_str(&mime)
                            .map_err(|e| LlmError::Protocol(format!("上传件 mime 非法: {e}")))?;
                        // ⚠ `purpose` 在 `file` 之前（服务端要求；见 `upload_fields`）
                        let mut form = reqwest::multipart::Form::new();
                        for (name, value) in upload_fields(purpose, ttl_days) {
                            form = form.text(name, value);
                        }
                        let request = self
                            .http
                            .request(reqwest::Method::POST, "files")
                            .multipart(form.part("file", part));
                        // 走 `send_json`：等响应头 + **逐块读 body**，两段都受 `timeout_seconds` 限
                        //（以前是裸 `send()`：连接死了就永远挂着）。文档与其它文件**同一条路**
                        // —— 不再为「服务端解析」另加一层总时长（调大 `timeout_seconds` 就够）。
                        self.http.send_json(request).await
                    }
                },
                |attempt, e| {
                    if parsed {
                        upload_retry(self.http.max_retries, attempt, e)
                    } else {
                        default_retry(self.http.max_retries, attempt, e)
                    }
                },
            )
            .await
    }

    /// 列出**本账号**的上传件（`GET /files`，自动翻页）；`purpose` 给了就按用途过滤（服务端支持）。
    pub async fn list(&self, purpose: Option<Purpose>) -> Result<Vec<FileObject>, LlmError> {
        let mut out: Vec<FileObject> = Vec::new();
        let mut after: Option<String> = None;
        let mut seen = HashSet::new();
        loop {
            let mut query: Vec<(&str, String)> = vec![("limit", "100".to_string())];
            if let Some(purpose) = purpose {
                query.push(("purpose", purpose.as_str().to_string()));
            }
            if let Some(after) = &after {
                query.push(("after", after.clone()));
            }
            let page: FileListPage = self
                .http
                .send_json(
                    self.http
                        .request(reqwest::Method::GET, "files")
                        .query(&query),
                )
                .await?;
            let last = page.data.last().map(|f| f.id.clone());
            out.extend(page.data);
            match (page.has_more, last) {
                (true, Some(id)) if !id.is_empty() && seen.insert(id.clone()) => after = Some(id),
                (true, _) => return Err(LlmError::Protocol("文件列表游标无效".into())),
                _ => return Ok(out),
            }
        }
    }

    /// 删除一个上传件（`DELETE /files/{id}`）。
    pub async fn delete(&self, id: &str) -> Result<(), LlmError> {
        if id.is_empty()
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return Err(LlmError::Protocol("非法文件 ID".into()));
        }
        // 只关心状态码（body 不要）：`send` 已经包了“等响应头 + 读错误体”那段的超时
        self.http
            .send(
                self.http
                    .request(reqwest::Method::DELETE, &format!("files/{id}")),
            )
            .await?;
        self.cache.lock().await.entries.retain(|_, v| v.id != id);
        Ok(())
    }
}

#[derive(Deserialize)]
struct FileListPage {
    data: Vec<FileObject>,
    #[serde(default)]
    has_more: bool,
}

const MAX_DOCUMENT_PARTS: usize = 20;
pub(crate) const INLINE_MAX_BYTES: usize = 8 * 1024 * 1024;
pub(crate) const TEXT_MAX_BYTES: usize = 256 * 1024;

type Key = (String, Purpose);
#[derive(Default, Debug)]
struct UploadCache {
    synced: bool,
    entries: HashMap<Key, FileObject>,
    uploading: HashMap<Key, Arc<Mutex<()>>>,
}

/// Scoped to one endpoint and credential. Clones share uploads, independent clients do not.
#[derive(Clone, Debug)]
pub struct FileManager {
    pub(super) http: Arc<HttpClient>,
    pub(crate) config: FilesConfig,
    cache: Arc<Mutex<UploadCache>>,
}

impl FileObject {
    fn usable(&self) -> bool {
        !self.id.is_empty()
            && self
                .expires_at
                .is_none_or(|t| t > config::now().as_secs() as i64 + 60)
    }
    fn key(&self) -> Option<Key> {
        let name = self.filename.as_deref()?;
        let (stem, ext) = name.split_once('.')?;
        let hash = stem
            .strip_prefix("file-")
            .or_else(|| stem.strip_prefix("img-"))?;
        if hash.len() != 16
            || !hash.bytes().all(|c| c.is_ascii_hexdigit())
            || config::safe_ext(&format!(".{ext}")) != format!(".{ext}")
        {
            return None;
        }
        let purpose = match self.purpose.as_deref()? {
            "user_data" => Purpose::UserData,
            "text_recognition" => Purpose::TextRecognition,
            "rich_layout_recognition" => Purpose::RichLayoutRecognition,
            _ => return None,
        };
        Some((hash.into(), purpose))
    }
}

impl UploadCache {
    fn merge(&mut self, items: Vec<FileObject>) {
        for item in items {
            if item.usable()
                && let Some(key) = item.key()
            {
                self.entries.entry(key).or_insert(item);
            }
        }
    }
}

impl FileManager {
    pub(super) fn new(http: Arc<HttpClient>, config: FilesConfig) -> Self {
        Self {
            http,
            config,
            cache: Default::default(),
        }
    }
    /// Explicit upload. Automatic delivery separately observes the Files API switch.
    pub async fn upload(&self, file: &Attachment) -> Result<FileObject, LlmError> {
        let bytes = file
            .bytes()
            .map_err(|e| LlmError::Protocol(format!("{}: {e}", file.name)))?;
        let purpose = file
            .purpose
            .or_else(|| file.effective_purpose(&self.config))
            .ok_or_else(|| LlmError::Protocol("未启用文档解析".into()))?;
        self.cached(file, &bytes, purpose).await
    }
    async fn cached(
        &self,
        file: &Attachment,
        data: &[u8],
        purpose: Purpose,
    ) -> Result<FileObject, LlmError> {
        let key = (config::hash_id(data), purpose);
        let gate = {
            let mut cache = self.cache.lock().await;
            if !cache.synced {
                match self.list(None).await {
                    Ok(items) => cache.merge(items),
                    Err(e) => crate::notice::warn(format!("附件缓存同步失败: {e}")),
                }
                cache.synced = true;
            }
            cache.uploading.entry(key.clone()).or_default().clone()
        };
        // Only identical uploads wait for each other. Dropping this future releases the permit.
        let _permit = gate.lock().await;
        if let Some(entry) = self.cache.lock().await.entries.get(&key)
            && entry.usable()
            && entry.bytes.is_none_or(|n| n == data.len() as i64)
        {
            return Ok(entry.clone());
        }
        let filename = format!("file-{}{}", key.0, file.suffix());
        let ttl = if file.mime.starts_with("image/") {
            self.config.image_ttl()
        } else {
            self.config.ttl_days
        };
        let uploaded = self
            .upload_bytes(data.to_vec(), &filename, &file.mime, purpose, ttl as i64)
            .await?;
        if !uploaded.usable() {
            return Err(LlmError::Protocol(
                "服务端返回的文件 ID 为空或即将过期".into(),
            ));
        }
        self.cache
            .lock()
            .await
            .entries
            .insert(key, uploaded.clone());
        Ok(uploaded)
    }
    async fn deliver(&self, file: &Attachment) -> Result<Value, LlmError> {
        let doc = file.document();
        let image = file.mime.starts_with("image/");
        let purpose = file
            .effective_purpose(&self.config)
            .ok_or_else(|| LlmError::Protocol("文档解析已关闭".into()))?;
        if doc && !self.config.api {
            return Err(LlmError::Protocol("Files API 已关闭".into()));
        }
        let data = file
            .bytes()
            .map_err(|e| LlmError::Protocol(e.to_string()))?;
        let text = if !doc && !image {
            Some(validate_text(&data)?)
        } else {
            None
        };
        let error = if self.config.api {
            match self.cached(file, &data, purpose).await {
                Ok(remote) => return Ok(json!({"type":"file","file_id":remote.id})),
                Err(e) => e,
            }
        } else {
            LlmError::Protocol("Files API 已关闭".into())
        };
        if let Some(t) = text {
            return Ok(
                json!({"type":"text","text":format!("文件 {:?} 的内容：\n{}",file.name,crate::text::sanitize(t))}),
            );
        }
        if image && self.config.image_fallback && data.len() <= INLINE_MAX_BYTES {
            use base64::Engine;
            let encoded = base64::engine::general_purpose::STANDARD.encode(data);
            return Ok(
                json!({"type":"image_url","image_url":{"url":format!("data:{};base64,{encoded}",file.mime)}}),
            );
        }
        Err(error)
    }
}

pub(crate) fn validate_text(bytes: &[u8]) -> Result<&str, LlmError> {
    if bytes.len() > TEXT_MAX_BYTES {
        return Err(LlmError::Protocol(
            "文本附件上限 256 KiB，项目内的大文件请使用工作区引用".into(),
        ));
    }
    std::str::from_utf8(bytes)
        .ok()
        .filter(|s| !s.contains('\0'))
        .ok_or_else(|| LlmError::Protocol("不支持此文件类型".into()))
}

/// A slot refers to the request body only. The saved message is never rewritten.
pub(super) struct Slot<'a> {
    message: usize,
    part: usize,
    required: bool,
    file: Option<&'a Attachment>,
}
impl Slot<'_> {
    fn value<'a>(&self, body: &'a mut Value) -> &'a mut Value {
        &mut body["messages"][self.message]["content"][self.part]
    }
    fn omit(&self, body: &mut Value, why: &str) -> Result<(), LlmError> {
        let name = self.file.map_or("历史文件", |a| a.name.as_str());
        let notice = format!("附件 {name:?} 无法发送：{why}");
        if self.required {
            return Err(LlmError::Protocol(notice));
        }
        crate::notice::warn(notice.clone());
        *self.value(body) = json!({"type":"text","text":notice});
        Ok(())
    }
    async fn fill(&self, body: &mut Value, manager: &FileManager) -> Result<(), LlmError> {
        let Some(file) = self.file else {
            return self.omit(body, "远端文件已失效，缺少本地副本");
        };
        match manager.deliver(file).await {
            Ok(v) => *self.value(body) = v,
            Err(e) => self.omit(body, &e.to_string())?,
        }
        Ok(())
    }
}

impl FileManager {
    pub(super) async fn prepare<'a>(
        &self,
        body: &mut Value,
        messages: &[&'a Message],
    ) -> Result<Vec<Slot<'a>>, LlmError> {
        let latest = messages.iter().rposition(|m| m.starts_turn());
        let mut slots = Vec::new();
        for (message, m) in messages.iter().enumerate() {
            for (part, p) in m.api_parts().iter().enumerate() {
                let file = match p {
                    ContentPart::Attachment(file) => Some(file),
                    ContentPart::Raw(v) if v["type"] == "file" => None,
                    _ => continue,
                };
                slots.push(Slot {
                    message,
                    part,
                    required: Some(message) == latest,
                    file,
                })
            }
        }
        let mut excess = slots
            .iter()
            .filter(|s| s.file.is_some_and(Attachment::document))
            .count()
            .saturating_sub(MAX_DOCUMENT_PARTS);
        if slots
            .iter()
            .filter(|s| s.required && s.file.is_some_and(Attachment::document))
            .count()
            > MAX_DOCUMENT_PARTS
        {
            return Err(LlmError::Protocol("单次提交的文档不能超过 20 个".into()));
        }
        let mut sent = Vec::new();
        for slot in slots {
            if let Some(file) = slot.file {
                if file.document() && excess > 0 && !slot.required {
                    excess -= 1;
                    slot.omit(body, "超出每次请求 20 个文档的上限")?;
                    continue;
                }
                slot.fill(body, self).await?;
            }
            if slot.value(body)["type"] == "file" {
                sent.push(slot);
            }
        }
        // Hash filenames are opaque to the model. Name uploaded text files just as
        // inline text does. Keep labels out of the journal and update retry positions.
        let mut last = None;
        let mut offset = 0;
        for slot in &mut sent {
            if last != Some(slot.message) {
                last = Some(slot.message);
                offset = 0;
            }
            slot.part += offset;
            if let Some(file) = slot.file
                && !file.document()
                && !file.mime.starts_with("image/")
            {
                let parts = body["messages"][slot.message]["content"]
                    .as_array_mut()
                    .unwrap();
                parts.insert(
                    slot.part,
                    json!({"type":"text","text":format!("文件 {:?}：", file.name)}),
                );
                slot.part += 1;
                offset += 1;
            }
        }
        Ok(sent)
    }

    pub(super) async fn recover(
        &self,
        body: &mut Value,
        sent: &[Slot<'_>],
        error: &LlmError,
    ) -> Result<bool, LlmError> {
        if error.is_file_limit_error() {
            // Legacy file_id blocks have no local type information. Never count
            // known images or text files against the document limit.
            let documents = || {
                sent.iter()
                    .filter(|s| s.file.is_none_or(Attachment::document))
            };
            let count = documents().count().saturating_sub(MAX_DOCUMENT_PARTS);
            if documents().filter(|s| !s.required).count() < count {
                return Ok(false);
            }
            for slot in documents().filter(|s| !s.required).take(count) {
                slot.omit(body, "服务端文件数量超限")?;
            }
            return Ok(count > 0);
        }
        if sent.is_empty() || !error.is_stale_file_error() {
            return Ok(false);
        }
        let LlmError::Api { body: reason, .. } = error else {
            return Ok(false);
        };
        let tokens: HashSet<_> = reason
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_')
            .collect();
        let ids: HashSet<_> = sent
            .iter()
            .filter_map(|s| s.value(body)["file_id"].as_str().map(str::to_owned))
            .collect();
        let mut stale: HashSet<_> = ids
            .iter()
            .filter(|id| tokens.contains(id.as_str()))
            .cloned()
            .collect();
        {
            let mut cache = self.cache.lock().await;
            if stale.is_empty() {
                if !self.config.api {
                    return Ok(false);
                }
                // A vague error does not justify resubmitting every paid document.
                let Ok(items) = self.list(None).await else {
                    return Ok(false);
                };
                stale = ids;
                for item in items.iter().filter(|i| i.usable()) {
                    stale.remove(&item.id);
                }
                cache.entries.retain(|_, v| !stale.contains(&v.id));
                cache.merge(items);
            } else {
                cache.entries.retain(|_, v| !stale.contains(&v.id));
            }
        }
        let mut changed = false;
        for slot in sent {
            let old = slot.value(body).clone();
            if old["file_id"].as_str().is_some_and(|id| stale.contains(id)) {
                slot.fill(body, self).await?;
                changed |= old != *slot.value(body);
            }
        }
        Ok(changed)
    }
}
