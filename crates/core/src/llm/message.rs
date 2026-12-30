use super::{Purpose, Usage};
use crate::{config, tools::Status};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    io,
    path::{Path, PathBuf},
};

/// A local file. The display name survives content-addressed storage.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Attachment {
    pub path: PathBuf,
    pub name: String,
    pub mime: String,
    pub size: u64,
    pub purpose: Option<Purpose>,
}
impl Attachment {
    pub fn from(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path.as_ref();
        let meta = path.metadata()?;
        if !meta.is_file() {
            return Err(io::Error::other("附件不是普通文件"));
        }
        let ext = Self::extension(path);
        Ok(Self::new(
            path,
            config::mime_of_ext(&ext).unwrap_or("text/plain"),
            meta.len(),
            None,
        ))
    }
    pub(crate) fn new(path: &Path, mime: &str, size: u64, purpose: Option<Purpose>) -> Self {
        Self {
            path: path.to_owned(),
            name: path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            mime: mime.to_owned(),
            size,
            purpose,
        }
    }
    pub(crate) fn extension(path: &Path) -> String {
        format!(
            ".{}",
            path.extension()
                .unwrap_or_default()
                .to_string_lossy()
                .to_ascii_lowercase()
        )
    }
    pub(crate) fn suffix(&self) -> &'static str {
        // read also detects PDF magic when the source has a misleading suffix.
        if self.mime == "application/pdf" {
            return ".pdf";
        }
        let image = config::image_ext(&self.mime);
        if !image.is_empty() {
            return image;
        }
        let ext = config::safe_ext(&Self::extension(Path::new(&self.name)));
        if ext == ".bin" && self.mime.starts_with("text/") {
            ".txt"
        } else {
            ext
        }
    }
    pub(crate) fn document(&self) -> bool {
        config::doc_kind(self.suffix()).is_some()
    }
    pub(crate) fn effective_purpose(&self, config: &config::FilesConfig) -> Option<Purpose> {
        match config::doc_kind(self.suffix()) {
            Some(_) if config.purpose == config::DocPurpose::Off => None,
            Some(config::DocKind::Parsed) => {
                self.purpose.or_else(|| Purpose::from_doc(config.purpose))
            }
            _ => Some(Purpose::UserData),
        }
    }
    pub(crate) fn preview(&self) -> InputAttachment {
        InputAttachment {
            id: self
                .path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            name: self.name.clone(),
            mime: self.mime.clone(),
            size: self.size as usize,
        }
    }
    fn stored_hash(&self) -> Option<&str> {
        let hash = self.path.file_stem()?.to_str()?.strip_prefix("file-")?;
        (self.path.parent()?.ends_with("files")
            && hash.len() == 16
            && hash.bytes().all(|b| b.is_ascii_hexdigit()))
        .then_some(hash)
    }

    pub(crate) fn bytes(&self) -> io::Result<Vec<u8>> {
        use std::io::Read;
        let hash = self.stored_hash();
        if hash.is_some()
            && (self.path.is_symlink() || self.path.parent().is_some_and(Path::is_symlink))
        {
            return Err(io::Error::other("附件路径包含符号链接"));
        }
        let file = std::fs::File::open(&self.path)?;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.len() != self.size {
            return Err(io::Error::other("附件大小或类型已变化"));
        }
        let mut data = Vec::new();
        file.take(self.size.saturating_add(1))
            .read_to_end(&mut data)?;
        if data.len() as u64 != self.size || hash.is_some_and(|h| h != config::hash_id(&data)) {
            return Err(io::Error::other("附件内容已变化"));
        }
        Ok(data)
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(untagged)]
pub enum Content {
    Text(String),
    Parts(Vec<ContentPart>),
}

#[derive(Clone, Debug)]
pub enum ContentPart {
    Text(String),
    Attachment(Attachment),
    Raw(Value),
}
impl ContentPart {
    pub(crate) fn text(&self) -> Option<&str> {
        match self {
            Self::Text(t) => Some(t),
            Self::Raw(v) if v["type"] == "text" => v["text"].as_str(),
            _ => None,
        }
    }
}
impl From<Value> for ContentPart {
    fn from(value: Value) -> Self {
        if value["type"] == "text"
            && value.as_object().is_some_and(|o| o.len() == 2)
            && let Some(t) = value["text"].as_str()
        {
            return Self::Text(t.into());
        }
        Self::Raw(value)
    }
}
impl<'de> Deserialize<'de> for ContentPart {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        // Never interpret arbitrary API/extension JSON as permission to open a local file.
        Ok(Value::deserialize(d)?.into())
    }
}
impl Serialize for ContentPart {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Text(t) => json!({"type":"text","text":t}).serialize(s),
            Self::Attachment(a) => json!({
                "type": "attachment",
                "path": format!("files/{}", a.preview().id),
                "name": a.name,
                "mime": a.mime,
                "size": a.size,
                "purpose": a.purpose,
            })
            .serialize(s),
            Self::Raw(v) if v["type"] == "attachment" => {
                json!({"type":"text","text":"[不可用的附件引用]"}).serialize(s)
            }
            Self::Raw(v) => v.serialize(s),
        }
    }
}
impl From<Vec<ContentPart>> for Content {
    fn from(v: Vec<ContentPart>) -> Self {
        Self::Parts(v)
    }
}
impl From<String> for Content {
    fn from(v: String) -> Self {
        Self::Text(v)
    }
}
impl From<&str> for Content {
    fn from(v: &str) -> Self {
        Self::Text(v.to_owned())
    }
}
impl From<&String> for Content {
    fn from(v: &String) -> Self {
        Self::Text(v.clone())
    }
}

impl Content {
    pub fn from_value(v: Value) -> Option<Self> {
        serde_json::from_value(v).ok()
    }
    pub fn text(&self) -> String {
        match self {
            Self::Text(t) => t.clone(),
            Self::Parts(parts) => parts
                .iter()
                .filter_map(|p| match p {
                    ContentPart::Text(t) => Some(t.as_str()),
                    ContentPart::Raw(v) if v["type"] == "text" => v["text"].as_str(),
                    ContentPart::Attachment(_) => Some("[附件]"),
                    ContentPart::Raw(v)
                        if matches!(
                            v["type"].as_str(),
                            Some("image_url" | "file" | "attachment")
                        ) =>
                    {
                        Some("[附件]")
                    }
                    _ => None,
                })
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("\n"),
        }
    }
    /// Only the session reader may resolve serialized attachment references.
    pub(crate) fn resolve(&mut self, dir: &Path) -> Result<(), String> {
        let Self::Parts(parts) = self else {
            return Ok(());
        };
        for part in parts {
            let ContentPart::Raw(v) = part else { continue };
            if v["type"] != "attachment" {
                continue;
            }
            let mut a: Attachment =
                serde_json::from_value(v.take()).map_err(|e| format!("附件记录损坏: {e}"))?;
            let id = a.preview().id;
            let hash = a.stored_hash().ok_or("非法会话附件路径")?;
            if a.path.to_str() != Some(&format!("files/{id}"))
                || id != format!("file-{hash}{}", a.suffix())
                || a.name.contains(['/', '\\'])
            {
                return Err("非法会话附件路径".into());
            }
            a.path = dir.join(&a.path);
            if a.path.is_symlink() || dir.join("files").is_symlink() {
                return Err("附件路径包含符号链接".into());
            }
            *part = ContentPart::Attachment(a);
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub struct FunctionCall {
    pub name: String,
    /// JSON 字符串，由 agent 循环负责解析。
    pub arguments: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub struct ToolCall {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub function: FunctionCall,
}

/// 这条消息是怎么被压缩的：变体即级别（tool=1 / summary=2 / session=3），原文路径就在里面。
///
/// 与 [`crate::context::CompactEvent`] 同构（那边也是变体 + `level()` 导出数字）；
/// 所以没有「级别 + 路径」两个要手工保持同步的字段——**非法状态构造不出来**：
/// 工具级（「输出已落盘」的定义）一定有 `path`，只有轮次级会出现「已压过但没落盘」。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Compaction {
    /// 工具级：这条 tool 消息的输出已落盘。
    Tool { path: String },
    /// 语义摘要：区间原文已落盘（`None` = 落盘失败，只剩摘要、没有可回查的指针）。
    #[serde(alias = "turn")]
    Summary {
        path: Option<String>,
        /// 压之前的水位（`prompt_tokens`，`None` = 不知道）。对齐 pi 的 `tokensBefore`：
        /// 记下来才回答得了「这次压掉了多少 token」（审计子命令已退场，值仍在会话文件里）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tokens_before: Option<usize>,
        /// 这条摘要**折叠了原先多少条消息**（`None` = 旧会话没记）。
        ///
        /// 有了它，「回滚 / 换摘要提示词重压」才核对得起来：落盘件里的原文条数必须与它相等；
        /// 也才回答得了「这条摘要代表多少历史」。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        folded: Option<usize>,
    },
    /// 会话级：较早的消息已在本地归档。
    Session {
        path: String,
        /// 同 [`Compaction::Summary`] 的 `tokens_before`。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tokens_before: Option<usize>,
        /// 同 `Compaction::Summary` 的 `folded`（窗口块里归档了几条）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        folded: Option<usize>,
    },
}

impl Compaction {
    pub fn tool(path: &Path) -> Self {
        Self::Tool {
            path: path.display().to_string(),
        }
    }

    /// 语义摘要：`folded` = 这次折叠掉的原文消息条数（`None` = 不知道，只发生在重建窗口摘要时）。
    pub fn summary(path: Option<&Path>, folded: Option<usize>) -> Self {
        Self::summary_at(path, folded, None)
    }

    /// 同上，带"压之前的水位"（`prompt_tokens`）。
    pub fn summary_at(
        path: Option<&Path>,
        folded: Option<usize>,
        tokens_before: Option<usize>,
    ) -> Self {
        Self::Summary {
            path: path.map(|p| p.display().to_string()),
            tokens_before,
            folded,
        }
    }

    /// 会话级：`folded` 见 [`Compaction::summary`]。
    pub fn session(path: &Path, folded: Option<usize>) -> Self {
        Self::session_at(path, folded, None)
    }

    /// 同上，带"压之前的水位"。
    pub fn session_at(path: &Path, folded: Option<usize>, tokens_before: Option<usize>) -> Self {
        Self::Session {
            path: path.display().to_string(),
            tokens_before,
            folded,
        }
    }

    /// 压之前的水位（`prompt_tokens`）；工具级没有这个概念。
    pub fn tokens_before(&self) -> Option<usize> {
        match self {
            Self::Summary { tokens_before, .. } | Self::Session { tokens_before, .. } => {
                *tokens_before
            }
            Self::Tool { .. } => None,
        }
    }

    /// 落盘原文（只有语义摘要落盘失败时是 `None`）。
    pub fn path(&self) -> Option<&str> {
        match self {
            Self::Tool { path } | Self::Session { path, .. } => Some(path),
            Self::Summary { path, .. } => path.as_deref(),
        }
    }

    /// 这条压缩折叠了多少条原始消息（`None` = 旧会话 / 不知道）。
    pub fn folded(&self) -> Option<usize> {
        match self {
            Self::Tool { .. } => None,
            Self::Summary { folded, .. } | Self::Session { folded, .. } => *folded,
        }
    }
}

/// 一条会话消息。字段全部可缺省，构造走下面的便捷方法。
///
/// 带压缩元数据（`compaction`）：这个字段**只进会话文件，不进 API 请求体**
/// （发给模型前统一过 `to_api()`）。字段名与落盘的形状对齐，所以会话文件可以互读
/// （不写冗余的 `cls` 字段——消息没有类层级，靠 `role` 判定即可）。
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub struct Message {
    /// Local display metadata. Never included in the model request.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<InputAttachment>,
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<Content>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// thinking 模式的思考内容：**必须原样回传**，否则 DeepSeek 报 400。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
    /// 工具名（tool 消息）：工具级压缩落盘时当文件名前缀。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    /// 压缩元数据：`None` = 原始消息（写入唯一的入口就是 [`Compaction`] 的三个构造器）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compaction: Option<Compaction>,
    /// 非用户输入注入的消息（如图片）：不构成轮次边界、不计轮数。
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub synthetic: bool,
    /// 工具结局或本地助手消息的失败、取消标记。供会话恢复和界面使用，不传给模型。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<Status>,
    /// 这条 assistant 回复前「思考」了多久（毫秒）：**只进会话文件、不进 API**（`to_api` 不带上它）。
    ///
    /// 实时视图里它是 TUI 现算的一行 `• Thought for 3.4s`；不落盘的话，退出再 `pie -r`
    /// 回来这行就没了（`reasoning_content` 只说明"思考过"，没说明多久）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thought_ms: Option<u64>,
    /// 产生这条回复的**模型**：**只进会话文件、不进 API**。
    ///
    /// `/model` 是会话级的（见 `Pie::model`），配置里只有"当前值"——
    /// 不在消息上留痕，复盘时就回答不了"这条回答是哪个模型跑的"，成本 / 延迟也没法按模型归因。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// 产生这条回复的**思考深度**：同上，只进会话文件。`None` = 这次请求没开思考。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// 界面要不要画这条消息（`message/context` 的 `display = false`）：**只影响渲染**，
    /// 模型照样看得到（`to_api` 不看它）。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hidden: bool,
    /// 这条 assistant 回复**自己那一次调用**的用量（对齐 pi 的 `AssistantMessage.usage`）：
    /// **只进会话文件、不进 API**。
    ///
    /// `Usage`（会话级）是"token 只留最近一次 + calls 累加"的聚合，回答不了
    /// "这一轮花了多少" / "哪个模型花的"；逐条记在这里，才能按轮 / 按模型归因。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    /// **system prompt 的分节**（只有那条 system 消息有）：**只进会话文件、不进 API**。
    ///
    /// 对齐 pi 的 `SystemMessage.sections`：转录里记的是"具名分节"，`content` 是渲染后的文本
    /// （发出去的就是那段）。这样 `-r` 复盘 / 审计能回答"模型当时看到的是哪几节、各是什么"，
    /// 而不是只留一大段拼好的字符串。`None` = 整份照抄（`chat(messages)` 给的 system）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sections: Option<Vec<crate::config::Section>>,
    /// 这条 **user** 消息是谁说的：`None` = 本地输入（用户亲手打的）；
    /// `Some(..)` = 从**收件箱**进来的（另一个 agent / 跨进程客户端）。
    ///
    /// **只进会话文件、不进 API**（`to_api` 只挑它认识的字段），所以模型看不出来源 ——
    /// 但 `-r` 复盘时能回答"这句是哪个 agent 说的"。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<crate::inbox::Source>,
    /// 只供历史回放、压缩和 UI 关联使用，不进入模型请求。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub follow_up: Option<crate::config::FollowUpMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputAttachment {
    pub id: String,
    pub name: String,
    pub mime: String,
    pub size: usize,
}

impl Message {
    pub fn visible(&self) -> bool {
        !self.hidden
            && self.role != "system"
            && (!self.synthetic
                || self
                    .source
                    .as_ref()
                    .is_some_and(|s| s.session.starts_with("context:")))
    }
    pub fn starts_turn(&self) -> bool {
        self.role == "user" && !self.synthetic
    }

    /// 「半条回复」：assistant 既没正文也没 `tool_calls`（只有思考内容不算答案）。
    ///
    /// 来源只有一个：流被截断 / 服务端返回了空回复（见 [`super::LlmError::Incomplete`]）。
    /// **这种消息绝不能进历史** —— 回放时服务端判 `content or tool_calls must be set`（400），
    /// 于是之后每一轮都失败，整个会话报废。写入口（`Pie::turn`）拦一次，读入口（`Pie::load`）
    /// 和每次发请求前再清一次（老会话 / 手改过的文件也救得回来）。
    pub fn is_empty_assistant(&self) -> bool {
        self.role == "assistant"
            && self.tool_calls.as_ref().is_none_or(|c| c.is_empty())
            && self.content_text().trim().is_empty()
    }

    pub fn system(text: impl Into<String>) -> Self {
        Self {
            role: "system".into(),
            content: Some(Content::Text(text.into())),
            ..Default::default()
        }
    }

    /// 一条带**分节**的 system 消息：`content` 是渲染后的文本（发出去的就是它），
    /// `sections` 只进会话文件（对齐 pi 的 `SystemMessage`）。
    pub fn system_with_sections(
        text: impl Into<String>,
        sections: Option<Vec<crate::config::Section>>,
    ) -> Self {
        Self {
            role: "system".into(),
            content: Some(Content::Text(text.into())),
            sections,
            ..Default::default()
        }
    }

    pub fn user(text: impl Into<Content>) -> Self {
        Self {
            role: "user".into(),
            content: Some(text.into()),
            ..Default::default()
        }
    }

    /// 纯文本 assistant（无 `tool_calls` / `reasoning_content`）。
    ///
    /// 带工具调用或思考内容的那条得自己设字段（它们在 `Pie::turn` 里由模型返回值填）。
    pub fn assistant(text: impl Into<String>) -> Self {
        Self {
            role: "assistant".into(),
            content: Some(Content::Text(text.into())),
            ..Default::default()
        }
    }

    /// `content` 的可读文本（没有 content → 空串）。
    ///
    /// 名字不叫 `content()`：`content` 是公开字段（`Option<Content>`），同名方法会让
    /// `m.content` / `m.content()` 一读就错。
    pub fn content_text(&self) -> String {
        self.content.as_ref().map(Content::text).unwrap_or_default()
    }

    pub fn tool_result(
        tool_call_id: impl Into<String>,
        tool_name: impl Into<String>,
        text: impl Into<String>,
    ) -> Self {
        Self {
            role: "tool".into(),
            content: Some(Content::Text(text.into())),
            tool_call_id: Some(tool_call_id.into()),
            tool_name: Some(tool_name.into()),
            ..Default::default()
        }
    }

    /// **附件消息**：紧跟在 tool 消息之后的 `synthetic` user 消息（图片与文档同一条路）。
    ///
    /// 为什么要 user 而不是 tool：tool 消息里的 `file` 块服务端只当图片（实测文档 400）；
    /// 而 user 消息两种都收（文档还能被解析）。`synthetic = true` 保证它**不计轮次**、
    /// 不当压缩的轮次边界、TUI 也不把它画成用户输入。
    pub fn user_with_attachments(text: impl Into<String>, attachments: &[Attachment]) -> Self {
        let mut parts = vec![ContentPart::Text(text.into())];
        parts.extend(attachments.iter().cloned().map(ContentPart::Attachment));
        Self {
            synthetic: true,
            ..Self::user(parts)
        }
    }
    /// 纯附件输入在日志中带一个空提示词。请求和附件定位共用这份切片，
    /// 避免服务端拒绝空文本块，也避免跳过空提示词后错位。
    pub(super) fn api_parts(&self) -> &[ContentPart] {
        let Some(Content::Parts(parts)) = &self.content else {
            return &[];
        };
        match parts.as_slice() {
            [ContentPart::Text(t), rest @ ..]
                if self.role == "user"
                    && t.is_empty()
                    && !rest.is_empty()
                    && !self.attachments.is_empty() =>
            {
                rest
            }
            parts => parts,
        }
    }

    /// 生成请求骨架。本地附件先占位，由 FileManager 按本次请求的预算填入。
    /// 终端样式只在请求中剥离，日志保留原文。
    pub fn to_api(&self) -> Value {
        let content = match &self.content {
            Some(Content::Text(t)) => Value::String(crate::text::sanitize(t)),
            Some(Content::Parts(_)) => {
                Value::Array(self.api_parts().iter().map(api_part).collect())
            }
            None if self.role == "tool" => json!(""),
            None => Value::Null,
        };
        let mut msg = json!({"role":self.role, "content":content});
        if self.role == "tool" {
            msg["tool_call_id"] = json!(self.tool_call_id.as_deref().unwrap_or_default());
        } else if self.role == "assistant" {
            if let Some(calls) = &self.tool_calls {
                msg["tool_calls"] = json!(calls);
            }
            // thinking 模式下带工具调用的助手消息必须提供 reasoning_content。
            if self.reasoning_content.is_some() || self.tool_calls.is_some() {
                msg["reasoning_content"] =
                    json!(self.reasoning_content.as_deref().unwrap_or_default());
            }
        }
        msg
    }
}

/// 只清洗文本，旧版图片、文件和供应商扩展原样透传。
fn api_part(part: &ContentPart) -> Value {
    let mut part = match part {
        ContentPart::Text(t) => return json!({"type":"text","text":crate::text::sanitize(t)}),
        ContentPart::Raw(v) if v["type"] != "attachment" => v.clone(),
        _ => return json!({"type":"text","text":"[附件]"}),
    };
    if let Some(obj) = part.as_object_mut()
        && obj.get("type").and_then(Value::as_str) == Some("text")
        && let Some(t) = obj.get("text").and_then(Value::as_str)
    {
        obj.insert("text".into(), Value::String(crate::text::sanitize(t)));
    }
    part
}
