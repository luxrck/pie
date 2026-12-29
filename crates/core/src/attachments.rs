//! 输入和工具输出共用的附件处理。上传缓存随 Agent 存活，每次处理借用当前会话路径。
use crate::cancel::Cancel;
use crate::config::{self, Config};
use crate::llm::{
    Content, Delivered, InputAttachment, LlmClient, LlmError, Message, Purpose, ToolCall,
};
use crate::tools::{Attachment, ToolOutput};
use crate::turn::InputFile;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// 内联 base64 的字节上限：内联的图会留在历史里、每轮请求重发，太大直接打爆上下文
/// （超过就只留正文那行文本描述）。
const INLINE_MAX_BYTES: usize = 8 * 1024 * 1024;

/// 附件登记：会话内副本的 `file_id` 缓存 + 文档预算流水。
///
/// **运行时数据、不落盘**：能从 `GET /files` 重建（见 `Files::sync_files`），丢了只是重传一次。
#[derive(Debug, Clone, Default)]
pub(crate) struct Attachments {
    /// `<本地副本主干>#<purpose>`（`file-<hash>#user_data`）→ 上传件。
    pub files: HashMap<String, FileEntry>,
    /// `files` 是否已跟服务端同步过（一次会话一次；失败也置位，别每条消息都试）。
    synced: bool,
}

/// 一份附件（图 / 文档）的上传缓存（**运行时**，不落盘）：能从 `GET /files` 重建，
/// 所以丢了只重传。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileEntry {
    /// 服务端上传件 id（历史消息里的 `file` 块引用的就是它）。
    pub file_id: String,
    /// 过期时间（unix 秒）；`None` = 服务端永久件。`Some(0)` = 已被标失效 → 下次重传。
    pub expires_at: Option<i64>,
    /// 图还是文档（文档有“每请求最多 20 个块”的预算，见 `Files::enforce_document_budget`）。
    pub kind: FileKind,
}

/// 附件种类：只有文档要算预算。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FileKind {
    Image,
    Doc,
}

impl FileKind {
    /// 按文件扩展名认：认识的是文档（pdf / office / 表格 / 电子书），其余当图。
    fn of_ext(ext: &str) -> Self {
        if crate::config::doc_kind(ext).is_some() {
            FileKind::Doc
        } else {
            FileKind::Image
        }
    }
}

impl FileEntry {
    /// 还能不能直接用：未标失效、未过期（留 1 分钟余量，别卡在过期边缘）。
    pub(crate) fn usable(&self) -> bool {
        match self.expires_at {
            None => true,
            Some(t) => config::now().as_secs_f64() < t as f64 - 60.0,
        }
    }
}

impl Attachments {
    pub fn documents(&self) -> std::collections::HashSet<&str> {
        self.files
            .values()
            .filter(|f| f.kind == FileKind::Doc)
            .map(|f| f.file_id.as_str())
            .collect()
    }
    /// 把某个 `file_id` 标成失效（服务端删了 / 换了 key）：下次同图重新上传。
    pub fn invalidate(&mut self, file_id: &str) {
        for entry in self.files.values_mut() {
            if entry.file_id == file_id {
                entry.expires_at = Some(0); // 0 = 早就过期 → 下次同图直接重传
            }
        }
    }
}
pub(crate) struct Files<'a> {
    pub config: &'a Config,
    pub llm: &'a LlmClient,
    pub path: &'a Path,
    pub cancel: &'a Cancel,
    pub attachments: &'a mut Attachments,
}
impl Files<'_> {
    // Unlike tool output, a user-selected attachment must never be silently dropped.
    pub(crate) async fn input_message(
        &mut self,
        text: &str,
        files: Vec<InputFile>,
    ) -> Result<Message, LlmError> {
        if files.is_empty() {
            return Ok(Message::user(text));
        }
        let mut parts = vec![json!({"type":"text","text":text})];
        let mut metadata = Vec::new();
        for InputFile { name, data } in files {
            let Some(data) = data else {
                let path = self.config.effective_cwd().join(&name);
                if !path.is_file()
                    || !path.canonicalize().is_ok_and(|p| {
                        self.config
                            .effective_cwd()
                            .canonicalize()
                            .is_ok_and(|cwd| p.starts_with(cwd))
                    })
                {
                    return Err(LlmError::Protocol(format!("工作区文件已失效：{name}")));
                }
                let reference = format!("工作区文件（需要时使用 read 读取）：{name:?}");
                parts.push(json!({"type":"text","text":reference}));
                metadata.push(crate::llm::InputAttachment {
                    id: String::new(),
                    name,
                    mime: "workspace".into(),
                    size: 0,
                });
                continue;
            };
            let ext = Path::new(&name)
                .extension()
                .and_then(|s| s.to_str())
                .map(|s| format!(".{}", s.to_lowercase()))
                .unwrap_or_default();
            let mut mime = config::mime_of_ext(&ext).unwrap_or("text/plain");
            let size = data.len();
            let hash = config::hash_id(&data);
            let fail = |why: &str| LlmError::Protocol(format!("{name}：{why}"));
            let (suffix, delivered) = if config::is_image_ext(&ext) {
                let reader = image::ImageReader::new(std::io::Cursor::new(&data))
                    .with_guessed_format()
                    .map_err(|_| fail("图片格式无效"))?;
                if reader.format().map(|f| f.to_mime_type()) != Some(mime)
                    || reader.into_dimensions().is_err()
                {
                    return Err(fail("图片损坏或格式与扩展名不符"));
                }
                let suffix = config::image_ext(mime);
                let upload = if self.config.files.api {
                    self.ensure_image_file(&data, mime).await
                } else {
                    None
                };
                let part = if let Some(file_id) = upload {
                    Delivered::Uploaded { file_id }
                } else if self.config.files.image_fallback && size <= INLINE_MAX_BYTES {
                    self.store_copy(&data, suffix)
                        .ok_or_else(|| fail("保存图片失败"))?;
                    Delivered::Inline {
                        mime: mime.into(),
                        data,
                    }
                } else {
                    return Err(fail(
                        "图片上传失败或未启用，内联图片需开启 files.image_fallback 且不超过 8 MiB",
                    ));
                };
                (suffix, Some(part))
            } else if let Some(kind) = config::doc_kind(&ext) {
                if !self.config.files.api || self.config.files.purpose == config::DocPurpose::Off {
                    return Err(fail("文档需要启用 [files] api 和文档解析"));
                }
                let purpose = if kind == config::DocKind::Data {
                    Purpose::UserData
                } else {
                    Purpose::from_doc(self.config.files.purpose)
                        .ok_or_else(|| fail("未启用文档解析"))?
                };
                let file_id = self
                    .ensure_file(&data, mime, &ext, purpose)
                    .await
                    .ok_or_else(|| fail("文档上传失败"))?;
                (
                    config::safe_ext(&ext),
                    Some(Delivered::Uploaded { file_id }),
                )
            } else {
                if size > 256 * 1024 {
                    return Err(fail("文本附件上限 256 KiB，项目内的大文件请使用工作区引用"));
                }
                let body = std::str::from_utf8(&data)
                    .ok()
                    .filter(|t| !t.contains('\0'))
                    .ok_or_else(|| fail("不支持此文件类型"))?;
                mime = "text/plain";
                parts.push(json!({"type":"text","text":format!("文件 {name:?} 的内容：\n{body}")}));
                (".txt", None)
            };
            if let Some(part) = delivered {
                parts.extend(Message::attachment_parts(&[part]));
            }
            metadata.push(crate::llm::InputAttachment {
                id: format!("file-{hash}{suffix}"),
                name,
                mime: mime.into(),
                size,
            });
        }
        Ok(Message {
            role: "user".into(),
            content: Some(Content::Parts(parts)),
            attachments: metadata,
            ..Default::default()
        })
    }

    /// 一批工具产出物的**会话侧收尾**：要送给模型的图 / 文档先上传（拿 `file_id`）。返回该批要投递的
    /// 附件（空 = 这一批没有附件消息）。
    ///
    /// **在消息进历史之前调**：附件由 `Message::user_with_attachments` 一次成型。
    ///
    /// ⚠ 附件不挂 tool 消息：2026-11-29 实测，tool 消息里的 `file` 块服务端**一律当图片** ——
    /// 文档会被回「uploaded for OCR and cannot be used as images」/「unsupported image」。
    /// 所以图文与文档**同一条路**：紧随 tool 消息的一条 `synthetic` user 消息（`synthetic` → 不计轮次、
    /// 不是压缩的轮次边界、TUI 不画成用户输入）。
    ///
    /// **副本与投递是两件事**（[`Files::store_copy`]）：图 / 文档每次都先在会话里落一份
    /// （`<会话>/files/`，删会话即回收），**跟传不传无关**。
    ///
    /// 投递（能不能让模型看到）取决于配置：
    ///
    /// - `files.api` → 先走 Files API 上传：拿到 `file_id` 就只挂 id（历史里不存图）；
    /// - 否则（或上传失败）→ **只有 `image_fallback` 开着才回退内联 base64**（`image_url` data URI）——
    ///   图会留在历史里每轮重发，所以有 `INLINE_MAX_BYTES` 上限，超了只告警不内联；
    /// - 两条都走不通 → 这次不送图（正文那句「已读取图片…」与头区 `image` / `mime` 仍在）。
    ///
    /// 文档只有上传一条路（协议不认内联文档）。源文件被换过（大小对不上）就不送；
    /// `Preview`（只给界面）只登记、不投递。
    ///
    /// **头区的 `attachments` 也由这一组函数解析**（插件交附件的唯一通道）：`*.sh` / `*.py` 只会输出
    /// 文本，拿不到 [`Attachment`] 这个类型 —— 所以它们在头区里写路径（路径 / 路径数组 /
    /// `{"path", "purpose"}`），由 [`Files::take_declared_attachments`] 摘出来变成与内置工具同样的
    /// 附件，走同一条投递路。它是**宿主消费的键**：读出来就从头区删掉，模型看不到（与 `state` 同款）。
    ///
    /// 展示元数据跟随各自的 tool 消息。模型附件仍在整批工具回填后合并投递。
    pub(crate) async fn settle_output(
        &mut self,
        call: &ToolCall,
        out: &mut ToolOutput,
    ) -> (Vec<InputAttachment>, Vec<Delivered>) {
        let declared = self.take_declared_attachments(call, out);
        let mut previews = Vec::new();
        let mut delivered = Vec::new();
        let cancel = self.cancel.clone();
        for att in out.attachments.iter().chain(&declared) {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                preview = self.deliver_attachment(att, &mut delivered) => {
                    if let Some(preview) = preview { previews.push(preview); }
                }
            }
        }
        (previews, delivered)
    }

    /// 头区 `attachments` 键 → 附件列表（**插件交附件的唯一通道**）。
    ///
    /// 与内置工具共用投递逻辑。文件缺失和未知格式会跳过，关闭投递的文档只展示文件信息。
    /// 它是**宿主消费的键**：`header::take` 读出来就从头区删掉，模型看不到（与 `state` 同款）。
    fn take_declared_attachments(&self, call: &ToolCall, out: &mut ToolOutput) -> Vec<Attachment> {
        let name = call.function.name.as_str();
        let mut declared: Vec<Attachment> = Vec::new();
        for value in crate::header::take(&mut out.headers, "attachments") {
            let items: Vec<&Value> = match &value {
                Value::Array(items) => items.iter().collect(),
                single => vec![single],
            };
            for item in items {
                declared.extend(self.declared_attachment(name, item));
            }
        }
        declared
    }

    /// 头区 `attachments` 的**单个条目** → 附件（`None` = 认不出或文件不在，已告警）。
    ///
    /// 条目形状：字符串 = 路径；对象 = `{"path": …, "purpose": …}`（purpose 只给文档用）。
    pub(crate) fn declared_attachment(&self, name: &str, item: &Value) -> Option<Attachment> {
        let (raw, purpose) = match item {
            Value::String(path) => (path.as_str(), None),
            Value::Object(map) => match map.get("path").and_then(Value::as_str) {
                Some(path) => (path, map.get("purpose").and_then(Value::as_str)),
                None => {
                    crate::notice::debug(format!("{name}: attachments 条目没有 path，跳过"));
                    return None;
                }
            },
            _ => {
                crate::notice::debug(format!(
                    "{name}: attachments 条目既不是路径也不是对象，跳过"
                ));
                return None;
            }
        };
        self.classify_declared(name, raw, purpose)
    }

    /// 头区条目里的路径**当场核一遍**再定种类：**不在了 / 不是文件 / 扩展名不认识 → `None`**
    /// （只告警，不算工具错误 —— 插件写错路径不该把整批产出卡住）。
    fn classify_declared(
        &self,
        name: &str,
        raw: &str,
        purpose: Option<&str>,
    ) -> Option<Attachment> {
        let path = Path::new(raw);
        // 与 read 一样保留原始路径，校验和投递都相对会话 cwd。
        let ext = path
            .extension()
            .map(|e| format!(".{}", e.to_string_lossy().to_ascii_lowercase()))
            .unwrap_or_default();
        let Ok(meta) = std::fs::metadata(self.config.effective_cwd().join(path)) else {
            crate::notice::debug(format!(
                "{name}: attachments 里的 {} 不在了，跳过",
                path.display()
            ));
            return None;
        };
        if !meta.is_file() {
            crate::notice::debug(format!(
                "{name}: attachments 里的 {} 不是文件，跳过",
                path.display()
            ));
            return None;
        }
        let Some(mime) = config::mime_of_ext(&ext) else {
            crate::notice::debug(format!(
                "{name}: attachments 里的 {} 不是认识的图片 / 文档扩展名，跳过",
                path.display()
            ));
            return None;
        };
        match config::doc_kind(&ext) {
            Some(kind) => self.declared_doc(name, path, mime, meta.len(), kind, purpose),
            None if mime.starts_with("image/") => {
                // 尺寸不嗅探（插件没必要为一张图再算一遭）：`dim` 只用于给模型的说明文字
                Some(Attachment::Image {
                    path: path.to_path_buf(),
                    mime: mime.to_string(),
                    size: meta.len(),
                    dim: None,
                })
            }
            None => {
                crate::notice::debug(format!(
                    "{name}: attachments 里的 {} 不是图片也不是文档，跳过",
                    path.display()
                ));
                None
            }
        }
    }

    /// 头区声明的**文档**条目 → 附件：解析档听 `[files] purpose`（`off` 是**花钱开关**，
    /// 插件不能靠头区绕过去）；表格 / 电子书固定 `user_data`（与 `read` 同一套判断）。
    fn declared_doc(
        &self,
        name: &str,
        path: &Path,
        mime: &str,
        size: u64,
        kind: config::DocKind,
        purpose: Option<&str>,
    ) -> Option<Attachment> {
        let configured = match purpose {
            None => self.config.files.purpose,
            Some("off") => config::DocPurpose::Off,
            Some("text_recognition") => config::DocPurpose::Text,
            Some("rich_layout_recognition") => config::DocPurpose::Rich,
            Some(other) => {
                crate::notice::debug(format!(
                    "{name}: attachments 里的 purpose={other} 不认识\
                     （认 off / text_recognition / rich_layout_recognition），跳过"
                ));
                return None;
            }
        };
        let purpose = if self.config.files.purpose == config::DocPurpose::Off
            || configured == config::DocPurpose::Off
        {
            None
        } else if kind == config::DocKind::Data {
            Some(Purpose::UserData)
        } else {
            Purpose::from_doc(configured)
        };
        let Some(purpose) = purpose else {
            crate::notice::warn(format!(
                "{name}: `[files] purpose = off`，{} 不投递",
                path.display()
            ));
            return Some(Attachment::document_card(path, mime, size));
        };
        Some(Attachment::File {
            path: path.to_path_buf(),
            mime: mime.to_string(),
            size,
            purpose,
        })
    }

    /// UI 预览与模型投递共用这次读到的字节。源文件移动、重写后仍可回放当时的副本。
    async fn deliver_attachment(
        &mut self,
        att: &Attachment,
        delivered: &mut Vec<Delivered>,
    ) -> Option<InputAttachment> {
        let (path, mime, size, purpose) = match att {
            Attachment::Preview(preview) => return Some(preview.clone()),
            Attachment::Image {
                path, mime, size, ..
            } => (path, mime, *size, None),
            Attachment::File {
                path,
                mime,
                size,
                purpose,
            } => {
                if self.config.files.purpose == config::DocPurpose::Off {
                    return None;
                }
                (path, mime, *size, Some(*purpose))
            }
        };
        let data = std::fs::read(self.config.effective_cwd().join(path)).ok()?;
        if size > 0 && data.len() as u64 != size {
            return None;
        }
        let ext = if purpose.is_none() {
            config::image_ext(mime)
        } else {
            config::safe_ext(&format!(
                ".{}",
                path.extension().unwrap_or_default().to_string_lossy()
            ))
        };
        let local = self.store_copy(&data, ext);
        let preview = local.as_ref().map(|p| InputAttachment {
            id: p
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            name: path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            mime: mime.clone(),
            size: data.len(),
        });
        if let Some(local) = local
            && let Some(file_id) = self
                .upload_copy(
                    &local,
                    &data,
                    mime,
                    ext,
                    purpose.unwrap_or(Purpose::UserData),
                )
                .await
        {
            delivered.push(Delivered::Uploaded { file_id });
        } else if purpose.is_none() && self.config.files.image_fallback {
            if data.len() <= INLINE_MAX_BYTES {
                delivered.push(Delivered::Inline {
                    mime: mime.clone(),
                    data,
                });
            } else {
                crate::notice::warn(format!(
                    "图片 {} 有 {} 字节，超过内联上限 {INLINE_MAX_BYTES}：只留文本描述",
                    path.display(),
                    data.len()
                ));
            }
        }
        preview
    }

    /// 落一份附件副本（内容寻址）→ 落盘路径；写不进去只告警、返回 `None`。
    ///
    /// **与上传无关**：`files.api` 管的是「传不传给服务端」，副本是会话里的原件，两者不绑定。
    /// 作用域跟会话走（`<会话>/files/`，删会话即回收）；**没有会话语境**（插件 / 测试的裸 `Ctx`）
    /// 才回落到全局池 `files/`（与 `exec` 图副本 / TUI 剪贴板同一条兜底）。
    pub(crate) fn store_copy(&self, data: &[u8], ext: &str) -> Option<PathBuf> {
        let scope = Some(self.path);
        match self
            .config
            .storage
            .store(scope, config::StoreType::Blob { data, ext })
        {
            Ok(path) => Some(path),
            Err(e) => {
                crate::notice::warn(format!("附件本地副本写入失败: {e}"));
                None
            }
        }
    }

    /// 保证这份附件（图 / 文档）有一个可用的 `file_id`：先落本地副本 → 命中可用缓存就复用，否则上传。
    ///
    /// 缓存键 = `<本地副本主干>#<purpose>`：同一份 pdf 用 `text_recognition` 传过、`[files] purpose`
    /// 改成 rich 之后**不能**复用旧 id —— 那份解析结果里没有图。
    ///
    /// **副本与上传是两件事**：副本（[`Files::store_copy`]）无论如何都落（那是会话里的原件）；
    /// `files.api = false` 只是不上传 —— 副本已落，返回 `None` 由调用方决定要不要回退内联。
    /// 缓存**不落盘**（[`Files::attachments`] 是运行时数据），第一次用到附件时先跟服务端对一次账。
    async fn ensure_file(
        &mut self,
        data: &[u8],
        mime: &str,
        ext: &str,
        purpose: Purpose,
    ) -> Option<String> {
        // 本地副本（内容寻址：同内容只落一份；扩展名由调用方给，见 `config::safe_ext`）
        let local = self.store_copy(data, ext)?;
        self.upload_copy(&local, data, mime, ext, purpose).await
    }

    async fn upload_copy(
        &mut self,
        local: &Path,
        data: &[u8],
        mime: &str,
        ext: &str,
        purpose: Purpose,
    ) -> Option<String> {
        if !self.config.files.api {
            return None; // 副本已经在会话里了，只是不传
        }
        let name = config::name_of(local); // `file-<hash>`
        let key = format!("{name}#{}", purpose.as_str());
        self.sync_files().await;
        if let Some(entry) = self.attachments.files.get(&key)
            && entry.usable()
        {
            return Some(entry.file_id.clone());
        }
        // 上传名就用本地副本的文件名（**不带** purpose）：`sync_files` 靠服务端回的 `purpose`
        // 把缓存键那一截补回来（服务端不去重，但至少不会因为缓存丢了就重复上传）。
        let filename = local
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| format!("{name}.bin"));
        // 有效期跟文件类走：图片重传不花钱（`image_ttl_days`），文档重传要重新按页计费（`ttl_days`）
        let ttl = if config::is_image_ext(ext) {
            self.config.files.image_ttl()
        } else {
            self.config.files.ttl_days
        };
        let uploaded = match self
            .llm
            .upload_file(data.to_vec(), &filename, mime, purpose, ttl as i64)
            .await
        {
            Ok(v) => v,
            Err(e) => {
                // 上传失败由调用方决定要不要回退内联（`settle_output`），这里只记一笔
                crate::notice::warn(format!("附件上传失败: {e}"));
                return None;
            }
        };
        // 是不是文档由**扩展名**认（`purpose` 只决定服务端怎么解析：图片也走 UserData）
        let kind = FileKind::of_ext(ext);
        self.attachments.files.insert(
            key,
            FileEntry {
                file_id: uploaded.id.clone(),
                expires_at: uploaded.expires_at,
                kind,
            },
        );
        Some(uploaded.id)
    }

    /// 图片那条：内部就是 `ensure_file(.., Purpose::UserData)`。
    pub(crate) async fn ensure_image_file(&mut self, data: &[u8], mime: &str) -> Option<String> {
        let ext = config::image_ext(mime);
        self.ensure_file(data, mime, ext, Purpose::UserData).await
    }

    /// 跟服务端对一次账（**一次会话一次**，失败也置位）：`GET /files` 里名字是 `file-<hash>…`
    /// （老件 `img-<hash>…`）的条目就是我们的上传件 → 重建 [`Files::attachments`]。
    ///
    /// 这张表**不落盘**，所以它是"丢了能重建"的缓存：换机器 / 缓存被清 → 靠这次同步认回来，
    /// 不用重传。列表是账号级的（会带别的会话 / 别的工具传的件），无害 —— 它只是一个
    /// `本地 id → file_id` 的表。
    ///
    /// ⚠ 两个前缀都要认，而且是**永久**的：服务端老件的名字是 `img-…`，改不了。
    async fn sync_files(&mut self) {
        if self.attachments.synced {
            return;
        }
        let result = self.llm.list_files(None).await;
        self.attachments.synced = true;
        let items = match result {
            Ok(items) => items,
            Err(e) => {
                crate::notice::warn(format!("附件缓存同步失败（用本地缓存继续）: {e}"));
                return;
            }
        };
        for item in items {
            let Some(name) = item.filename.as_deref().map(str::to_owned) else {
                continue;
            };
            let Some((stem, _ext)) = name.split_once('.') else {
                continue;
            };
            // 缓存键归一成 `file-<hash>`（老件是 `img-<hash>`；服务端改名不了，所以两个前缀长期都认）
            let id = match stem.strip_prefix("img-") {
                Some(rest) => format!("file-{rest}"),
                None => match stem.strip_prefix("file-") {
                    Some(rest) => format!("file-{rest}"),
                    None => continue, // 不是我们传的（`pie files upload` 之类）
                },
            };
            // 文档（PDF / Office / 表格 / 电子书）按扩展名认回来（预算计算要用）
            let kind = FileKind::of_ext(&format!(".{}", _ext.to_ascii_lowercase()));
            // 缓存键带 purpose（与 `ensure_file` 一致）。缺字段的老件/图片当 `user_data`。
            let purpose = item.purpose.as_deref().unwrap_or("user_data");
            let entry = FileEntry {
                file_id: item.id,
                expires_at: item.expires_at,
                kind,
            };
            if entry.usable() && !entry.file_id.is_empty() {
                self.attachments
                    .files
                    .insert(format!("{id}#{purpose}"), entry);
            }
        }
    }
}
