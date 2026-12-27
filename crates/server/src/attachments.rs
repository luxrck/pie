//! Draft bytes belong to one connection and one session. Never accept a client path
//! as a source of upload bytes. Workspace entries are references only.
use super::{Value, json};
use base64::{Engine, engine::general_purpose::STANDARD};
use pie_core::{config, session::InputFile};
use std::{
    collections::BTreeMap,
    io::{Read, Seek, SeekFrom},
    path::{Component, Path},
};

const CHUNK: usize = 384 * 1024;
const MAX: usize = 32 * 1024 * 1024;
const COUNT: usize = 12;

struct Upload {
    session: String,
    file: InputFile,
    size: usize,
}
#[derive(Default)]
pub(super) struct Uploads {
    next: u64,
    pending: BTreeMap<String, Upload>,
}
impl Uploads {
    pub fn clear(&mut self, sid: &str) {
        self.pending.retain(|_, v| v.session != sid);
    }
    pub fn remove(&mut self, sid: &str, id: &str) -> Result<(), String> {
        if !self.pending.get(id).is_some_and(|v| v.session == sid) {
            return Err("附件不存在".into());
        }
        self.pending.remove(id);
        Ok(())
    }
    pub fn upload(&mut self, sid: &str, p: &Value) -> Result<Value, String> {
        let offset = p["offset"].as_u64().ok_or("需要 offset")?;
        let chunk = p["data"]
            .as_str()
            .filter(|s| s.len() <= CHUNK / 3 * 4)
            .ok_or("分块过大或缺失")?;
        let bytes = STANDARD.decode(chunk).map_err(|_| "无效的 base64")?;
        if bytes.is_empty() {
            return Err("不支持空附件".into());
        }
        let id = if let Some(id) = p.get("attachment_id") {
            id.as_str().ok_or("无效附件 ID")?.to_owned()
        } else {
            let name = p["name"]
                .as_str()
                .filter(|n| {
                    !n.trim().is_empty()
                        && n.len() <= 255
                        && !n.contains(['/', '\\'])
                        && !n.chars().any(char::is_control)
                })
                .ok_or("无效文件名")?;
            let size = p["size"]
                .as_u64()
                .filter(|&n| n > 0 && n <= MAX as u64)
                .ok_or("单个文件限制 32 MiB")? as usize;
            if self.pending.len() >= COUNT
                || self.pending.values().map(|v| v.size).sum::<usize>() + size > MAX
            {
                return Err("暂存附件上限为 12 个、共 32 MiB".into());
            }
            if offset != 0 || bytes.len() > size {
                return Err("无效的起始分块".into());
            }
            self.next += 1;
            let id = format!("att_{}", self.next);
            self.pending.insert(
                id.clone(),
                Upload {
                    session: sid.into(),
                    file: InputFile {
                        name: name.into(),
                        data: Some(Vec::new()),
                    },
                    size,
                },
            );
            id
        };
        let v = self
            .pending
            .get_mut(&id)
            .filter(|v| v.session == sid)
            .ok_or("附件不存在")?;
        let data = v.file.data.as_mut().expect("staged upload");
        if offset != data.len() as u64 || data.len() + bytes.len() > v.size {
            return Err("分块位置或大小不匹配".into());
        }
        data.extend_from_slice(&bytes);
        Ok(json!({"attachment_id":id,"offset":data.len(),"complete":data.len()==v.size}))
    }
    pub fn take(&mut self, sid: &str, p: &Value) -> Result<Vec<InputFile>, String> {
        let list = |key: &str| -> Result<Vec<String>, String> {
            match p.get(key) {
                None => Ok(Vec::new()),
                Some(v) => {
                    serde_json::from_value(v.clone()).map_err(|_| format!("需要 {key} 字符串数组"))
                }
            }
        };
        let ids = list("attachments")?;
        let paths = list("workspace_files")?;
        if ids.len() + paths.len() > COUNT {
            return Err("单条消息最多 12 个附件".into());
        }
        for (i, id) in ids.iter().enumerate() {
            let v = self
                .pending
                .get(id)
                .filter(|v| v.session == sid)
                .ok_or("附件不存在")?;
            if ids[..i].contains(id) || v.file.data.as_ref().map(Vec::len) != Some(v.size) {
                return Err("附件重复或尚未传完".into());
            }
        }
        for path in &paths {
            if path.is_empty()
                || path.len() > 4096
                || path.chars().any(char::is_control)
                || Path::new(path)
                    .components()
                    .any(|c| !matches!(c, Component::Normal(_)))
            {
                return Err("需要工作目录下的相对路径".into());
            }
        }
        let mut files = ids
            .iter()
            .map(|id| self.pending.remove(id).unwrap().file)
            .collect::<Vec<_>>();
        files.extend(paths.into_iter().map(|name| InputFile { name, data: None }));
        Ok(files)
    }
    pub fn preview(&self, sid: &str, root: &Path, id: &str, offset: u64) -> Result<Value, String> {
        if let Some(v) = self.pending.get(id).filter(|v| v.session == sid) {
            let data = v.file.data.as_ref().unwrap();
            let ext = Path::new(&v.file.name)
                .extension()
                .and_then(|v| v.to_str())
                .unwrap_or_default();
            let mime = config::mime_of_ext(&format!(".{}", ext.to_lowercase()))
                .filter(|m| m.starts_with("image/"))
                .ok_or("仅支持预览图片")?;
            if data.len() != v.size || offset >= v.size as u64 {
                return Err("附件未完成或位置无效".into());
            }
            return Ok(slice(&data[offset as usize..], mime, v.size as u64, offset));
        }
        let (stem, ext) = id.split_once('.').ok_or("无效图片 ID")?;
        let hash = stem
            .strip_prefix("file-")
            .filter(|h| h.len() == 16 && h.bytes().all(|c| c.is_ascii_hexdigit()))
            .ok_or("无效图片 ID")?;
        let mime = config::mime_of_ext(&format!(".{ext}"))
            .filter(|m| m.starts_with("image/"))
            .ok_or("仅支持预览图片")?;
        let path = root.join(id);
        if root.is_symlink() || path.is_symlink() || !path.is_file() {
            return Err("图片不存在".into());
        }
        let mut file = std::fs::File::open(path).map_err(|e| e.to_string())?;
        let size = file.metadata().map_err(|e| e.to_string())?.len();
        if offset >= size || size > MAX as u64 {
            return Err("无效图片位置或大小".into());
        }
        file.seek(SeekFrom::Start(offset))
            .map_err(|e| e.to_string())?;
        let mut buf = Vec::new();
        file.take(CHUNK as u64)
            .read_to_end(&mut buf)
            .map_err(|e| e.to_string())?;
        if buf.is_empty() || (buf.len() as u64 == size && config::hash_id(&buf) != hash) {
            return Err("图片副本损坏".into());
        }
        Ok(slice(&buf, mime, size, offset))
    }
}
fn slice(bytes: &[u8], mime: &str, size: u64, offset: u64) -> Value {
    let chunk = &bytes[..bytes.len().min(CHUNK)];
    json!({"data":STANDARD.encode(chunk),"mime":mime,"size":size,"offset":offset+chunk.len() as u64})
}
pub fn workspace(root: &Path) -> Value {
    let mut files = ignore::WalkBuilder::new(root)
        .require_git(false)
        .git_global(false)
        .build()
        .flatten()
        .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
        .filter_map(|e| e.path().strip_prefix(root).ok()?.to_str().map(String::from))
        .take(20001)
        .collect::<Vec<_>>();
    let truncated = files.len() > 20000;
    files.truncate(20000);
    files.sort_unstable();
    json!({"files":files,"truncated":truncated})
}
