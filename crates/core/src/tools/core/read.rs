//! `read`：文本按 UTF-8 全文 / offset 分页读；图片/文档走附件；其余只报大小。
//!
//! 原在 `src/tools/core.rs`（单文件）里，拆出来时**逻辑一行没改**，只搬位置 + 补 `use`。

use std::path::{Path, PathBuf};

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;

use super::text::*;
use crate::tools::core::*;
// 每个工具**自包含**：只服务它自己的逻辑都写在各自的 `impl Tool` 里，不再往模块级抛小函数。

pub(crate) const IMAGE_NOTE: &str =
    "已读取图片（数据会随本次请求一起发送；看不到内容说明这次没能投递）";

/// 读取文件内容：文本按 UTF-8 全文或 offset（1 起）/ limit 分页读取。
// 结构体即参数：doc 注释 → 参数描述，非 `Option` 即必填，`#[schemars(skip)]` 的是私有参数。
// ⚠ 结构体 doc 的**首行**就是发给模型的工具描述（schemars 把 doc 挂到 schema 根上），
// 所以额外的说明必须写成普通注释，否则会被拼进 description —— 要写多行描述就用
// `#[schemars(description = …)]` 显式给（它盖掉 doc，见下面的 `Edit`）。
#[derive(Deserialize, JsonSchema)]
#[schemars(
    description = "读取文件内容（UTF-8）：默认整份读回（大文件有兜底上限：2000 行 / 128 KiB）；超限只给开头，并在头区给 `lines` / `total` / `next`（`next` 就是继续读的 offset；内容可再生，不落盘）。\n读取图片（PNG / JPEG / GIF / WebP / BMP）时返回图像引用，图片内容会作为多模态图像消息随对话发送给模型（offset / limit 对图片无效）。\n读取文档（PDF / Word / PowerPoint / Excel / EPUB / MOBI）时内容会先解析或转成 Markdown 再随对话发送给模型（offset / limit 无效；没开文档投递时只报大小）。\n其他二进制只报大小。"
)]
pub struct Read {
    /// Path to the file to read (relative or absolute)
    pub path: String,
    /// Line number to start reading from (1-indexed); text files only, ignored for images
    pub offset: Option<usize>,
    /// Maximum number of lines to read; text files only, ignored for images
    pub limit: Option<usize>,
    /// 私有参数：由配置注入，不进 schema（容量/行号都是非负量 → 直接用 `usize`）
    #[schemars(skip)]
    pub _max_lines: Option<usize>,
    #[schemars(skip)]
    pub _max_bytes: Option<usize>,
    #[schemars(skip)]
    pub _max_image_bytes: Option<usize>,
    /// 能不能真的把附件送到服务端（看 `[files] api`）。
    #[schemars(skip)]
    pub _files_api: Option<bool>,
    /// 文档投不投 / 怎么解析：`off` / `text_recognition` / `rich_layout_recognition`。
    #[schemars(skip)]
    pub _document_purpose: Option<String>,
    /// 要解析的文档（PDF / Office）单文件上限（服务端 100 MiB）。
    #[schemars(skip)]
    pub _max_document_bytes: Option<usize>,
    /// 纯文本以外的数据文档（表格 / 电子书）单文件上限（服务端 32 MiB）。
    #[schemars(skip)]
    pub _max_data_bytes: Option<usize>,
}

impl Read {
    /// 文本正文的**行数兜底上限**：`[tools.read] _max_lines` 没配时用它。
    ///
    /// 为什么要有兜底（原本默认是 `None` = 不设上限）：不设上限时读一个几十 MB 的日志 /
    /// 单行 dump，整份内容就进了**一条** tool 消息，之后每个请求都重发它 → 网关（openresty 的
    /// `client_max_body_size`）直接 413，而且压不动（水位只认 API 上报的 `prompt_tokens`，
    /// 413 没有 usage）。
    ///
    /// 取 [`DYNAMIC_LIMITS`] 那一档（2000 行 / 128 KiB）：整个工具层就一个天花板，只有 `bash`
    /// 更紧（1000 行 —— 它的命令重跑一次就有）。read 撞上限**零损失**：内容可再生、不落盘，
    /// 头区的 `next` 直接就是续读的 offset。
    ///
    /// 兜底写在**工具里**而不是 [`crate::config::Config::tool_defaults`]：它是「一条 tool
    /// 消息不许比这更大」的硬天花板，`Registry`（SDK / wasm 的 `call-tool` / 单测）不经过配置
    /// 也得守着；配置只能在这里**覆盖**它（`0` 在参数校验里就被拒了，所以「关掉」得写个大数）。
    const DEFAULT_MAX_LINES: usize = 2000;

    /// 文本正文的**字节**兜底上限（128 KiB，同 [`DYNAMIC_LIMITS`]）：理由同上。
    /// 单行超长（minified js/json / 一整段 base64）也受限 —— 一行都装不下时行内切到预算处。
    const DEFAULT_MAX_BYTES: usize = 128 * 1024;
}

/// 一次流式扫的结果。
struct Scan {
    total: usize,
    /// 窗口里的行（已剥掉行尾 `\r` / `\n`）
    lines: Vec<String>,
    /// 首行超预算时：`(正文留了几个字节, 这一行本身多少字节)`
    cut: Option<(usize, usize)>,
    /// 整文件内容的 id（流式算的，与 `config::hash_id(全文)` 逐字相同）
    hash: String,
}

/// 流式按行扫一个文件：**内存 O(窗口)**，不是 O(文件)。
///
/// `read` 只要三样东西：从第 `start` 行起的若干行正文、`total` 行数、整文件内容的 hash
/// （`edit` 靠它判断「文件在我读完之后变没变」）。`read_to_string` + `lines()` 会为了这三样把
/// 整份文件拉进内存（一个 500 MB 的日志也一样，还要再叠一份行索引），所以这里逐块读 64 KiB
/// 缓冲区，边扫边分三件事：
///
/// - **窗口外**的行只数字节/行数，一个字节都不留；
/// - **窗口内**整行装得下就整行留；第一行就超预算时按字符边界切出前 `max_bytes` 字节（与
///   `read` 的「行内切」语义一致），之后不再留行 —— 但**仍然扫到 EOF**（`total` 要精确、
///   hash 要覆盖整份）；
/// - 任何一行都**不会整行驻留**：超长行最多存 `max_bytes + 4` 字节（切点一定在预算内）。
///
/// UTF-8 也在这里增量校验（与 `read_to_string` 同口径：任何一处非法 → 整份当二进制）。
/// `total` 保持**精确**是刻意的：多扫一遍顺序 I/O 换掉「整份驻留」，也是 `../pi`
/// （`selectLinesFromStream`）的同一个取舍。
struct TextScan {
    file: std::fs::File,
    start: usize,
    max_lines: usize,
    max_bytes: usize,
    /// 下一行的 0 起下标
    index: usize,
    lines: Vec<String>,
    /// 已留行的字节数（每行算 `len + 1`，与旧口径一致）
    kept: usize,
    /// 窗口已满：后面只数行 / 算 hash
    full: bool,
    cut: Option<(usize, usize)>,
    /// 当前行（只在可能进窗口时装；最多 `max_bytes + 4` 字节）
    line: Vec<u8>,
    /// 当前行累计字节数（含 `\r`，不含 `\n`）
    line_bytes: usize,
    /// 当前行最后一个字节（判行尾 `\r` 用；不装的时候也得知道）
    last: Option<u8>,
    /// 这一行要不要装
    store: bool,
    /// 增量 UTF-8 校验的尾巴：上一块尾部被切断的多字节字符
    tail: Vec<u8>,
    hasher: crate::config::Hasher,
}

impl TextScan {
    /// 打开并扫完。`Ok(None)` = 不是合法 UTF-8（调用方按「二进制文件」回）。
    fn open(
        path: &Path,
        start: usize,
        max_lines: usize,
        max_bytes: usize,
    ) -> std::io::Result<Option<Scan>> {
        let mut scan = Self {
            file: std::fs::File::open(path)?,
            start,
            max_lines,
            max_bytes,
            index: 0,
            lines: Vec::new(),
            kept: 0,
            full: max_lines == 0,
            cut: None,
            line: Vec::new(),
            line_bytes: 0,
            last: None,
            store: false,
            tail: Vec::new(),
            hasher: crate::config::content_hasher(),
        };
        scan.store = scan.want_line();
        scan.run()
    }

    /// 当前这一行要不要装进缓冲（窗口内、窗口还没满）。
    fn want_line(&self) -> bool {
        !self.full
            && self.cut.is_none()
            && self.index >= self.start
            && self.lines.len() < self.max_lines
    }

    fn run(mut self) -> std::io::Result<Option<Scan>> {
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = std::io::Read::read(&mut self.file, &mut buf)?;
            if n == 0 {
                break;
            }
            let chunk = &buf[..n];
            if !self.check_utf8(chunk) {
                return Ok(None);
            }
            sha2::Digest::update(&mut self.hasher, chunk);
            self.feed(chunk);
        }
        // 尾部还挂着半截多字节字符 = 非法 UTF-8（`read_to_string` 同样会失败）
        if !self.tail.is_empty() {
            return Ok(None);
        }
        // 最后一行没有 `\n` 收尾：还没结算
        if self.line_bytes > 0 {
            self.finish_line(false);
        }
        Ok(Some(Scan {
            total: self.index,
            lines: self.lines,
            cut: self.cut,
            hash: crate::config::finish_hash(self.hasher),
        }))
    }

    /// 增量 UTF-8 校验：上一块尾部被切断的多字节字符留到下一块一起验。
    fn check_utf8(&mut self, chunk: &[u8]) -> bool {
        let joined;
        let bytes: &[u8] = if self.tail.is_empty() {
            chunk
        } else {
            joined = [self.tail.as_slice(), chunk].concat();
            &joined
        };
        match std::str::from_utf8(bytes) {
            Ok(_) => {
                self.tail.clear();
                true
            }
            // `error_len() == None` = 只是尾部不完整（多字节字符被块边界切开）→ 留到下一块
            Err(e) if e.error_len().is_none() => {
                self.tail.clear();
                self.tail.extend_from_slice(&bytes[e.valid_up_to()..]);
                true
            }
            Err(_) => false,
        }
    }

    /// 一块字节 → 一行行（末段可能没结束，留给下一块）。
    fn feed(&mut self, chunk: &[u8]) {
        let mut pos = 0usize;
        while pos < chunk.len() {
            match chunk[pos..].iter().position(|&b| b == b'\n') {
                Some(i) => {
                    let at = pos + i;
                    self.seg(&chunk[pos..at], true);
                    pos = at + 1;
                }
                None => {
                    self.seg(&chunk[pos..], false);
                    pos = chunk.len();
                }
            }
        }
    }

    /// 喂一段（同一行内的连续字节）；`terminated` = 这一段的末字节是 `\n`。
    fn seg(&mut self, seg: &[u8], terminated: bool) {
        self.line_bytes += seg.len();
        if let Some(&b) = seg.last() {
            self.last = Some(b);
        }
        if self.store && !seg.is_empty() {
            // 只装到 `max_bytes + 4`：切点一定落在预算以内，再多也用不上
            let cap = self.max_bytes.saturating_add(4);
            if self.line.len() < cap {
                let room = cap - self.line.len();
                let take = room.min(seg.len());
                self.line.extend_from_slice(&seg[..take]);
            }
        }
        if terminated {
            self.finish_line(true);
        }
    }

    /// 一行结束：决定留不留、留多少，然后清掉行状态。
    fn finish_line(&mut self, terminated: bool) {
        // 行尾 `\r`：与 `str::lines()` 一致 —— **只有被 `\n` 终止的**才剥（EOF 的最后一行不剥）
        let strip_cr = terminated && self.line_bytes > 0 && self.last == Some(b'\r');
        let len = self.line_bytes - usize::from(strip_cr);
        if self.store && self.kept + len < self.max_bytes {
            let text = self.decode(len);
            self.lines.push(text);
            self.kept += len + 1;
        } else if self.store && self.lines.is_empty() {
            // 第一行本身就超预算 → 行内切到预算处（退到字符边界）
            let text = self.decode(self.max_bytes.min(len));
            // 行尾预留的一个字节装不下，但正文恰好完整时不要误报截断。
            if text.len() < len {
                self.cut = Some((text.len(), len));
            }
            self.lines.push(text);
            self.full = true;
        } else if self.store {
            self.full = true; // 装不下且已经有行了：到此为止（后面只数行 / 算 hash）
        }
        if self.lines.len() >= self.max_lines {
            self.full = true;
        }
        self.index += 1;
        self.line.clear();
        self.line_bytes = 0;
        self.last = None;
        self.store = self.want_line();
    }

    /// 取当前行的前 `upto` 字节（整份已验过 UTF-8，这里只需退回字符边界）。
    fn decode(&self, upto: usize) -> String {
        let bytes = &self.line[..upto.min(self.line.len())];
        match std::str::from_utf8(bytes) {
            Ok(s) => s.to_string(),
            Err(e) => String::from_utf8_lossy(&bytes[..e.valid_up_to()]).into_owned(),
        }
    }
}

impl Tool for Read {
    async fn call(self, ctx: Ctx) -> ToolResult {
        // 嗅探只需文件开头这一小段（魔数 + 文件头里的尺寸，不解码全图）
        const READ_HEAD_BYTES: usize = 65_536;

        let Self {
            path,
            offset,
            limit,
            _max_lines,
            _max_bytes,
            _max_image_bytes,
            _files_api,
            _document_purpose,
            _max_document_bytes,
            _max_data_bytes,
        } = self;
        let p = super::resolve_path(&ctx, &path);
        if !p.exists() {
            return err(format!("文件不存在: {path}"));
        }
        if !p.is_file() {
            return err(format!("无法读取 {path}: 不是普通文件"));
        }
        let head = match std::fs::File::open(&p).and_then(|mut f| {
            use std::io::Read;
            let mut buf = vec![0u8; READ_HEAD_BYTES];
            let n = f.read(&mut buf)?;
            buf.truncate(n);
            Ok(buf)
        }) {
            Ok(h) => h,
            Err(e) => return err(format!("无法读取 {path}: {e}")),
        };

        // —— 图片识别：魔数嗅探 + 读头部拿尺寸（**不解码全图**）——
        // 就地写在 call 里：只有 read 用得上（原来是模块级的 `probe_image`）。
        // 用 `image` crate 而不是手写解析——PNG/GIF/BMP 的头、JPEG 的 SOF 段扫描、WebP 的
        // VP8X/VP8/VP8L 三个变体，手写一遍就是几十行容易悄悄出错的位运算（progressive JPEG、
        // 带 EXIF 的 JPEG 都是坑）。实测两者在 Pillow 生成的真图上结果完全一致。
        // ⚠ `guess_format` 的魔数表比这里宽：**即使没开 tiff/ico 的 feature，它照样认出
        // TIFF/ICO**（只是解码器不可用）。所以必须过白名单——只有
        // PNG/JPEG/GIF/WebP/BMP 当图片，其余的仍走文本/二进制分支。
        let image_info = image::guess_format(&head).ok().and_then(|format| {
            let mime = match format {
                image::ImageFormat::Png => "image/png",
                image::ImageFormat::Jpeg => "image/jpeg",
                image::ImageFormat::Gif => "image/gif",
                image::ImageFormat::WebP => "image/webp",
                image::ImageFormat::Bmp => "image/bmp",
                _ => return None, // 魔数认得但不在白名单（TIFF/ICO…）→ 当文本/二进制文件
            };
            // 只读头部、不分配整张图；读不出来也只是少个 dim（尺寸仅供描述，不因它报错）
            let dim =
                image::ImageReader::with_format(std::io::Cursor::new(head.as_slice()), format)
                    .into_dimensions()
                    .ok()
                    .map(|(w, h)| (u64::from(w), u64::from(h)));
            Some((mime, dim))
        });
        if let Some((mime, dim)) = image_info {
            let size = p.metadata().map(|m| m.len()).unwrap_or(0);
            if let Some(max) = _max_image_bytes
                && max > 0
                && size > max as u64
            {
                return err(format!(
                    "图片过大（{size} 字节 > {max} 上限），无法内联发送给模型；请先压缩/裁剪该图片再读取"
                ));
            }
            // 头区只放元数据（`docs/header-protocol.md` §3：`image` / `mime` / `size` / `dim`），
            // 正文留一句人话：内联超限、上传失败时**图根本不在请求里**，
            // 模型只能靠这句话知道“有一张图被读过，但这次看不到”。
            let mut headers = Header::new();
            headers.push(("image".into(), json!(path)));
            headers.push(("mime".into(), json!(mime)));
            headers.push(("size".into(), json!(size)));
            if let Some((w, h)) = dim {
                headers.push(("dim".into(), json!(format!("{w}x{h}"))));
            }
            // 元数据与结构化附件用**同一份数据**拼（不用事后从文本里嗅探回来）。
            // 投不投是 `Session::settle_output` 的事（`[files] api` / `image_fallback`）——
            // 这里只说实话：看不到内容，说明那次没能投递。
            return Ok(ToolOutput {
                headers,
                body: ToolBody {
                    content: IMAGE_NOTE.to_string(),
                    spill: None,
                },
                attachments: vec![Attachment::Image {
                    path: PathBuf::from(&path),
                    mime: mime.to_string(),
                    size,
                    dim,
                }],
                status: Status::Success,
            });
        }

        // —— 文档（PDF / Office / 表格 / 电子书）：交给 Files API 解析或转 Markdown ——
        //
        // 为什么放在图片之后：`%PDF-` 不会被图片魔数认成图，但反过来（一个叫 `.pdf` 的 png）
        // 让图片优先更安全。判定只靠扩展名（pdf 另有魔数兜底），zip 家族不去解包。
        // 文档与图片同档：**不注册 ReadSnapshots**（那是 `edit` 的前提，而文档改不了）。
        let ext = p
            .extension()
            .map(|e| format!(".{}", e.to_string_lossy().to_ascii_lowercase()))
            .unwrap_or_default();
        let doc = match crate::config::doc_kind(&ext) {
            Some(kind) => Some(kind),
            // 扩展名被改过的 pdf：魔数还认得
            None if head.starts_with(b"%PDF-") => Some(crate::config::DocKind::Parsed),
            None => None,
        };
        if let Some(kind) = doc {
            let size = p.metadata().map(|m| m.len()).unwrap_or(0);
            let mime = crate::config::mime_of_ext(&ext).unwrap_or("application/octet-stream");
            let mut headers = Header::new();
            headers.push(("file".into(), json!(path)));
            headers.push(("mime".into(), json!(mime)));
            headers.push(("size".into(), json!(size)));
            // 服务端硬限制：要解析的 100 MiB，表格/电子书 32 MiB（文档页 1000 页 / 解析 120s 客户端预判不了，靠服务端报错）
            let cap = match kind {
                crate::config::DocKind::Parsed => _max_document_bytes,
                crate::config::DocKind::Data => _max_data_bytes,
            };
            if let Some(max) = cap
                && max > 0
                && size > max as u64
            {
                return err(format!(
                    "文档过大（{size} 字节 > {max} 上限），服务端不会接"
                ));
            }
            // 投不投：能上报件（api + 模型吃 `file` 块）且文档开关不是 `off`
            let configured = _document_purpose.as_deref().unwrap_or("off");
            let purpose = if _files_api == Some(false) || configured == "off" {
                None
            } else if kind == crate::config::DocKind::Data {
                Some(crate::llm::Purpose::UserData)
            } else if configured == "rich_layout_recognition" {
                Some(crate::llm::Purpose::RichLayoutRecognition)
            } else {
                Some(crate::llm::Purpose::TextRecognition)
            };
            let Some(purpose) = purpose else {
                headers.push(("purpose".into(), json!("off")));
                return Ok(ToolOutput {
                    headers,
                    body: ToolBody {
                        content: "已读取文档（文档投递关着：`[files] purpose = off` 或当前模型不吃 `file` 块，内容不会发给模型）"
                            .to_string(),
                        spill: None,
                    },
                    attachments: vec![Attachment::document_card(&p, mime, size)],
                    status: Status::Success,
                });
            };
            headers.push(("purpose".into(), json!(purpose.as_str())));
            return Ok(ToolOutput {
                headers,
                body: ToolBody {
                    content: "已读取文档（内容会随本次请求一起发送；看不到说明这次没能投递）"
                        .to_string(),
                    spill: None,
                },
                attachments: vec![Attachment::File {
                    path: PathBuf::from(&path),
                    mime: mime.to_string(),
                    size,
                    purpose,
                }],
                status: Status::Success,
            });
        }

        // 参数校验（与 `total` 无关的那几条先做，别为一个必错的调用把整份文件扫一遍）
        if let Some(l) = limit
            && l == 0
        {
            return err(format!("limit 无效: {l}（必须为正整数）"));
        }
        for (label, v) in [("_max_lines", _max_lines), ("_max_bytes", _max_bytes)] {
            if let Some(v) = v
                && v == 0
            {
                return err(format!("{label} 无效: {v}（必须为正整数或 None）"));
            }
        }
        // 兜底：配置没配就取默认（`0` 已被上面拒掉，所以这里只会是 `None`）
        let _max_lines = _max_lines.unwrap_or(Self::DEFAULT_MAX_LINES);
        let _max_bytes = _max_bytes.unwrap_or(Self::DEFAULT_MAX_BYTES);
        let start = offset.unwrap_or(1).saturating_sub(1);

        // 文本：**流式按行扫**（见 [`TextScan`]）——内存只跟窗口走，不跟文件大小走。
        // 非 UTF-8 / 打不开一律按「二进制文件」回（与以前 `read_to_string` 的口径一致）。
        let scanned = match TextScan::open(
            &p,
            start,
            _max_lines.min(limit.unwrap_or(usize::MAX)),
            _max_bytes,
        ) {
            Ok(Some(scan)) => scan,
            Ok(None) => {
                let size = p.metadata().map(|m| m.len()).unwrap_or(0);
                return Ok(ToolOutput {
                    headers: vec![("bytes".into(), json!(size))],
                    body: ToolBody {
                        content: "二进制文件，无法按文本读取".to_string(),
                        spill: None,
                    },
                    attachments: Vec::new(),
                    status: Status::Success,
                });
            }
            Err(e) => return err(format!("无法读取 {path}: {e}")),
        };
        let total = scanned.total;
        if let Some(o) = offset
            && (o == 0 || o > total)
        {
            return err(format!("offset 无效: {o}（文件共 {total} 行）"));
        }
        let mut want = total - start;
        if let Some(l) = limit {
            want = want.min(l);
        }
        let picked = scanned.lines;
        // 记一笔快照（**整文件** hash + 这次读到的行区间）：`edit` 靠它区分「抄错了 / 手里那份
        // 是旧的 / 压根没读过这一段」。hash 是扫的时候顺手算的，不额外过一遍文件。
        ctx.state.get_or_init(ReadSnapshots::default).record(
            &p,
            scanned.hash,
            (start + 1, start + picked.len()),
        );
        let omitted = want - picked.len();

        let mut body = picked.join("\n");
        if let Some((end, full_line)) = scanned.cut {
            // 半行**必须说出来**：不说模型会当这一行就这么长（还会照抄进 `edit` 的 oldText）。
            // 行区间已经算作读过，`next` 跳过这一行的剩下部分。
            body.push_str(&format!(
                "\n…（第 {} 行共 {} 字节，超过单次读取的字节上限，只显示前 {end} 字节；\
                 整行请用 bash 的 `head -c` / `cut -c` 取）",
                start + 1,
                full_line,
            ));
        }
        let mut headers = Header::new();
        headers.push((
            "lines".into(),
            json!(format!("{}-{}", start + 1, start + picked.len())),
        ));
        headers.push(("total".into(), json!(total)));
        if omitted > 0 {
            // 不落盘：read 的内容可再生（原文件还在），续读拿到的是完整内容。
            headers.push(("next".into(), json!(start + picked.len() + 1)));
        }
        Ok(ToolOutput {
            headers,
            body: ToolBody {
                content: body,
                spill: None,
            },
            attachments: Vec::new(),
            status: Status::Success,
        })
    }
}
