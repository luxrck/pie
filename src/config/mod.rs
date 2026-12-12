//! 配置层：从 `~/.pie/config.toml` 读取（默认值 / 容错 / 落盘排版）+ 文件种类判定 + 时间格式化。
//!
//! 物理上拆成三块（外部路径不变，见下面的 re-export）：
//!   - 这里：`Config` + TOML 读写、`DocKind` / mime 表、时间格式化；
//!   - [`crate::storage`]：`Storage`（数据根 / 作用域 / 原子写）、项目根查找；
//!   - [`crate::prompt`]：分层 system prompt（`prompt_layers` / `SystemPrompt`）。
//!
//! 迁移取舍：只保留**当前**的配置形状 + 少量仍在用的容错，不背历史键迁移链
//! （早期那版 load() 里那一大堆 max_tokens→reserved_tokens、compress_tools→compaction … 已不再维护）。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};

/// `cwd_guard` 是 `#[cfg(test)]` 的，所以 import 也只在这个构建里要。
#[cfg(test)]
use crate::sync::LockExt;

// ---------------------------------------------------------------- 拆分后的 re-export
//
// 这里原来还住着 `Storage`（→ [`crate::storage`]）与分层 system prompt（→ [`crate::prompt`]），
// 已各自成模块。**外部路径一个都不变**：老名字在这一层原样导回去，
// `crate::config::Storage` / `crate::config::SystemPrompt` 继续可用。

pub use crate::prompt::{
    ADDENDUM, MEMORY, PREAMBLE, PROJECT_CONTEXT, RUNTIME, Section, SystemPrompt,
    build_system_prompt, prompt_layers, runtime_state,
};
pub use crate::storage::{
    AGENTS_CANDIDATES, AGENTS_FILE, MEMORY_FILE, PromptFile, SYSTEM_FILE, SetupReport, Storage,
    StoreType, default_project_root_markers, expand_tilde, find_session_dir, global_dir, home_dir,
    pie_dir, project_root_at, scope_dir,
};
#[cfg(test)]
pub use crate::storage::{ENV_LOCK, set_env, unset_env};

// ---------------------------------------------------------------- 常量
//
// ⚠ 默认值**不在这里开 `DEFAULT_*` 常量**：类型自己有 `Default`（`impl Default for Config` /
// `CompactionConfig` / …），值就写在那儿 —— 一处定义、改一处。这里只留**跨模块要用的**东西：
// `THINKING_LEVELS`（`-t` 的合法值，TUI 的 `/thinking` 候选从它派生）、`REASONING_NONE`
//（CLI 的 `-t off` 归一）。

/// 内置的上下文窗口兜底（本部署 deepseek-flash 实测 1,048,576）。
///
/// 只在「`context_window` 是 auto 且问不到服务端」与 `Default` 里用；正常走 `GET /models`。
pub const DEFAULT_CONTEXT_WINDOW: usize = 1_048_576;

/// 思考深度的**全部合法写法**（`-t/--thinking` 收这些）—— **唯一事实来源**：
/// TUI 的 `/thinking` 候选也从它派生（见 [`reasoning_levels`]）。
///
/// 对外写法是 `off`（内部才归一到配置口径 `none`）；`none` 也收 —— 配置文件与 `/thinking`
/// 里写的就是 `none`，顺手敲 `-t none` 也应该能用。
pub const THINKING_LEVELS: [&str; 8] = [
    "off", "none", "minimal", "low", "medium", "high", "xhigh", "max",
];

/// `THINKING_LEVELS` 里**不是配置口径档位**的那些写法：`off` 是 `none` 的人写法，
/// 其余三个是 DeepSeek 的兼容名（服务端自己把 `minimal` 映射到 `low`、`medium`/`xhigh` 映射到 `high`）。
/// 它们照样**原样透传**给服务端（见 `main.rs::apply_overrides`）—— 这里只是不列进 `/thinking` 候选。
const THINKING_ALIASES: [&str; 4] = ["off", "minimal", "medium", "xhigh"];

/// 配置口径的档位（TUI `/thinking` 的候选）= [`THINKING_LEVELS`] 去掉别名。
pub fn reasoning_levels() -> impl Iterator<Item = &'static str> {
    THINKING_LEVELS
        .iter()
        .copied()
        .filter(|level| !THINKING_ALIASES.contains(level))
}

/// `none` = 关闭思考：不发 `reasoning_effort`，改发 `thinking: {type: disabled}`。
pub const REASONING_NONE: &str = "none";

/// 思考深度归一：空串 / `none` = 关闭思考（`None`）。
///
/// 三个消费者共用（`Config::normalized_reasoning_effort`、`LlmClient` 的构造与**按次覆盖**）——
/// 别在别处再写一份。
pub fn normalize_reasoning_effort(effort: &str) -> Option<&str> {
    let e = effort.trim();
    if e.is_empty() || e == REASONING_NONE {
        None
    } else {
        Some(e)
    }
}

// ---------------------------------------------------------------- 落盘名字（id）

/// 内容 id：sha256 前 16 位十六进制——**内容寻址的唯一依据**（同内容 ⇒ 同名字 ⇒ 同一份）。
///
/// 这一处三个一队（[`Storage::store`] 的命名约定：`<前缀>-<hash>[.扩展名]`）：
///   - [`hash_id`]：**内容 → hash**（起名用）；
///   - [`name_of`]：**路径 → 文件名主干**（= id，如 `file-<hash>` / `chat-20261031-103045_123456`）；
///   - [`hash_of`]：**路径 → hash 段**（主干里最后一段，metadata 只想要 hash 时用）。
pub fn hash_id(data: &[u8]) -> String {
    let mut hasher = content_hasher();
    hasher.update(data);
    finish_hash(hasher)
}

/// 流式哈希的句柄（[`content_hasher`] 产出，[`finish_hash`] 收）。
pub type Hasher = Sha256;

/// 流式版的 [`hash_id`] 第一半：边读边 `update`，最后交给 [`finish_hash`]。
///
/// 给「一次调用不能把文件整份读进内存」的地方用（`read` 扫大文件时要把整份字节喂进同一个
/// hash，但只留窗口里的行）。
pub fn content_hasher() -> Hasher {
    Sha256::new()
}

/// 流式版的 [`hash_id`] 第二半：**截断规则只在这里一处**（`hash_id` 自己也走它）。
pub fn finish_hash(hasher: Hasher) -> String {
    hex::encode(hasher.finalize())[..16].to_string()
}

/// 从落盘路径取回**文件名主干**（= id，[`Storage::store`] 命名的正解）：
/// `file-<hash>` / `<前缀>-<hash>` / `chat-<YYYYMMDD-HHMMSS>_<微秒>`（扩展名不算）。
///
/// ⚠ 别拿它当 [`hash_of`] 用：主干是整个 id（带 `file-` 那截前缀），`hash_of` 才只取 hash 段。
/// 消费方：图片副本的 id（`session.rs`，与 `Session.files` 的键同形）、
/// 会话列表的 id（`cli.rs`）。
pub fn name_of(path: &Path) -> String {
    path.file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// `files/` 副本允许的扩展名（白名单）；认不出的落 `.bin`。
///
/// 为什么需要白名单：扩展名会拼进文件名（那是用户数据），而它来自源文件名 / 模型的 `read` 路径 ——
/// 不能让任意字符串（`../x`、超长、非 ASCII）落到 `files/` 下。
///
/// 「同内容同后缀」这条前提因此**放松**成「同一类源文件同后缀」：`a.md` 与 `b.txt` 内容相同会落两份
/// （`file-<hash>.md` / `file-<hash>.txt`）—— 无害，它们本来就该按各自的格式打开。
pub fn safe_ext(ext: &str) -> &'static str {
    const KNOWN: [&str; 19] = [
        ".png", ".jpg", ".gif", ".webp", ".bmp", ".pdf", ".doc", ".docx", ".ppt", ".pptx", ".xls",
        ".xlsx", ".epub", ".mobi", ".txt", ".md", ".csv", ".json", ".bin",
    ];
    KNOWN
        .iter()
        .find(|known| known.eq_ignore_ascii_case(ext))
        .copied()
        .unwrap_or(".bin")
}

/// 图片的规范扩展名（**由 mime 定**，不看源文件名）：生产者落副本 / 拼上传名时用它。
///
/// 它与 [`safe_ext`] 的分工：这里只回答"这个 mime 是哪种图"；`files/` 下能落哪些后缀、
/// 文件名怎么拼，都是 `safe_ext` 的事。白名单之外给空串。
pub fn image_ext(mime: &str) -> &'static str {
    match mime {
        "image/jpeg" => ".jpg",
        "image/png" => ".png",
        "image/gif" => ".gif",
        "image/webp" => ".webp",
        "image/bmp" => ".bmp",
        _ => "",
    }
}

/// 这个扩展名（带点）是不是图片：决定 TTL 用 `image_ttl_days` 还是 `ttl_days`、能不能内联。
pub fn is_image_ext(ext: &str) -> bool {
    matches!(ext, ".png" | ".jpg" | ".jpeg" | ".gif" | ".webp" | ".bmp")
}

/// 能被 Files API 当**文档**收下的文件，按哪一档处理（`None` = 不是可投递的文档）。
///
/// - [`DocKind::Parsed`]：PDF / Word / PowerPoint —— 服务端**上传时解析**
///   （`text_recognition` / `rich_layout_recognition`），只能靠 `file_id` 引用，**不能当图用**；
/// - [`DocKind::Data`]：表格（XLSX/XLS）与电子书（EPUB/MOBI）—— 走 `user_data`，服务端转成
///   Markdown，这类**上传不计费**。
///
/// 纯文本（txt/md/csv/json/代码）**不在这里**：`read` 直接读全文更好（行号分页 + 快照 + 可 edit）。
/// 判定只靠扩展名：PDF 另有 `%PDF-` 魔数兜底（见 `read`）；zip 家族（docx/xlsx/pptx/epub）
/// **不去解包** —— 为了认它引一个 zip crate 不值得。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DocKind {
    Parsed,
    Data,
}

/// 扩展名（带点、小写）→ 文档档位，见 [`DocKind`]。
pub fn doc_kind(ext: &str) -> Option<DocKind> {
    Some(match ext {
        ".pdf" | ".doc" | ".docx" | ".ppt" | ".pptx" => DocKind::Parsed,
        ".xls" | ".xlsx" | ".epub" | ".mobi" => DocKind::Data,
        _ => return None,
    })
}

/// 扩展名（带点、小写）→ MIME：上传时填 multipart 的 `Content-Type`。
///
/// 服务端**按内容判格式**（不以 MIME 为准），所以这张表只为让请求体像个正常请求；
/// 猜不出给 `None`（调用方该让人用 `--mime` 指定）。
pub fn mime_of_ext(ext: &str) -> Option<&'static str> {
    Some(match ext {
        ".png" => "image/png",
        ".jpg" | ".jpeg" => "image/jpeg",
        ".gif" => "image/gif",
        ".webp" => "image/webp",
        ".bmp" => "image/bmp",
        ".pdf" => "application/pdf",
        ".doc" => "application/msword",
        ".docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        ".ppt" => "application/vnd.ms-powerpoint",
        ".pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        ".xls" => "application/vnd.ms-excel",
        ".xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        ".epub" => "application/epub+zip",
        ".mobi" => "application/x-mobipocket-ebook",
        ".txt" => "text/plain",
        ".md" => "text/markdown",
        ".csv" => "text/csv",
        ".json" => "application/json",
        _ => return None,
    })
}

/// 从落盘路径取回 hash 段（[`Storage::store`] 那套命名的**逆运算**：`<前缀>-<hash>[.扩展名]`）。
///
/// 落盘只给路径、不返回 id，要 hash 的地方（`raw_hash` 之类的元数据）就靠这个反推；
/// 消费方：`session.rs` 的压缩流水（`compaction` 条目里的 `details`）与窗口块元数据。
///
/// ⚠ 别拿它处理**附件副本**：`file-<hash>.<ext>` 的 id 是整段主干（用 [`name_of`]），
/// 这里只认压缩流水那种 `<前缀>-<hash>`。
pub fn hash_of(path: &Path) -> String {
    path.file_stem()
        .and_then(|s| s.to_str())
        .and_then(|s| s.rsplit('-').next())
        .unwrap_or_default()
        .to_string()
}

/// 默认 workspace：cwd 往上最近的含 `.git` 的目录（`project_root_markers` 的默认值）。
///
/// 只用于**配置还没读出来之前**猜一次作用域根；真正的 workspace（含 `-w`）由 `Config` 定，
/// 之后 `Storage::resync_scope` 纠正。
// ---------------------------------------------------------------- 时间（没日期库，自己换算）
//
// 只有一个时钟出口 `now()`，其余都是**纯函数**（unix 秒 → 文本）。落盘的 unix 时间戳一律取
// `now().as_secs()`：数字没有「带不带时区后缀」「T 还是空格」这类歧义，跨版本也比大小省事。

/// 当前时刻——**唯一碰 `SystemTime` 的地方**。
///
/// 秒与纳秒都从这一个 `Duration` 取：落盘的 unix 时间戳用 `now().as_secs()`、文件名要微秒用
/// `now().subsec_micros()`、退避 jitter 用 `now().subsec_nanos()`。系统时钟早于 1970（实际
/// 不会发生）→ 0。
pub fn now() -> Duration {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
}

/// unix 秒 → 本地时间的日历字段 `(年, 月, 日, 时, 分, 秒)`。
///
/// 两个消费者：[`fmt_local`]（给人看的 `YYYY-MM-DD HH:MM`）与 [`fmt_local_stamp`]（会话目录名的
/// 紧凑戳 `YYYYMMDD-HHMMSS`）—— 所以它自己不是「单一消费者的私有辅助」。
///
/// 换算就两步——先加本地时区偏移，再把 unix 秒拆成年月日时分秒（日历换算的来历见下面注释）。
fn local_fields(secs: i64) -> (i64, u32, u32, u32, u32, u32) {
    /// 本地时区相对 UTC 的偏移（秒，含夏令时）——**不给 UTC 时区**。
    ///
    /// 用 `localtime_r`（POSIX，线程安全）拿到带 DST 的 `struct tm`，取 `tm_gmtoff`；
    /// 非 unix 平台没这套东西 → 回退 0（显示成 UTC）：比引一个带时区库的依赖划算。
    /// ⚠ 它**不会**自己重读 `TZ`（glibc 下得显式 `tzset()`）——用例里改 `TZ` 后必须调一次。
    #[cfg(unix)]
    fn local_utc_offset(secs: i64) -> i64 {
        // SAFETY: `localtime_r` 把结果写进我们给的 `tm`（返回的不是共享缓冲）
        unsafe {
            // `libc::time_t` 在 musl / OHOS（libc 的 musl 分支）上被标了 deprecated：上游为「musl 1.2
            // 把 32 位 time_t 改成 64 位」留的提醒（libc#1848）。但我们要的就是 **libc 自己那个类型**
            // —— 换 `c_long` 在 musl32 的 time64 下就是拿 4 字节指针喂 8 字节参数（UB），所以只静音。
            #[allow(deprecated)]
            let t = secs as libc::time_t;
            let mut tm: libc::tm = std::mem::zeroed();
            if libc::localtime_r(&t, &mut tm).is_null() {
                return 0;
            }
            tm.tm_gmtoff as i64
        }
    }
    #[cfg(not(unix))]
    fn local_utc_offset(_secs: i64) -> i64 {
        0
    }

    let secs = secs + local_utc_offset(secs);
    // unix 秒 → 年月日：Howard Hinnant 的 `civil_from_days`（不引日期库）。
    // `div_euclid`/`rem_euclid` 向下取整，负值（1970 前）也对。
    let days = secs.div_euclid(86_400);
    let tod = secs.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (
        if m <= 2 { y + 1 } else { y },
        m as u32,
        d as u32,
        (tod / 3600) as u32,
        ((tod % 3600) / 60) as u32,
        (tod % 60) as u32,
    )
}

/// unix 秒 → 本地时间 `YYYY-MM-DD HH:MM`（`pie sessions` / `files list` 的时间列）。
///
/// 只给人看、不参与任何判断；换算全在 [`local_fields`]（秒那截这里不用）。
pub fn fmt_local(secs: i64) -> String {
    let (y, m, d, hh, mm, _ss) = local_fields(secs);
    format!("{y:04}-{m:02}-{d:02} {hh:02}:{mm:02}")
}

/// unix 秒 → **紧凑本地时间戳** `YYYYMMDD-HHMMSS`（会话目录名那段：`chat-20261031-103045_123456`）。
///
/// 与 [`fmt_local`] 同一份换算，只是不要分隔符、要带秒；时区不变时字典序等于时间序。
/// ⚠ 名字里的秒只用来「让人看得懂」：**唯一性靠后面那截微秒**，**排序与「最新会话」一律看
/// `messages.jsonl` 的 mtime**（`session::latest_in`）—— 所以 DST 回拨 / 改时区导致的名字
/// 顺序抖动不影响任何行为。
pub fn fmt_local_stamp(secs: i64) -> String {
    let (y, m, d, hh, mm, ss) = local_fields(secs);
    format!("{y:04}{m:02}{d:02}-{hh:02}{mm:02}{ss:02}")
}

/// 千分位（`1234567` → `1,234,567`）：Rust 的 format 没有千分位语法，只能自己加。
pub fn thousands(n: i64) -> String {
    let digits = n.unsigned_abs().to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    if n < 0 { format!("-{out}") } else { out }
}

/// 环境变量覆盖：`OPENAI_API_KEY` → `api_key`，**优先于配置文件**（设了就盖掉文件里的值）。
/// 空串 / 全空白视为没设。
pub fn env_api_key() -> Option<String> {
    non_empty_var("OPENAI_API_KEY")
}

/// 环境变量覆盖：`OPENAI_BASE_URL` → `base_url`，**优先于配置文件**（设了就盖掉文件里的值）。
/// 空串 / 全空白视为没设。
pub fn env_base_url() -> Option<String> {
    non_empty_var("OPENAI_BASE_URL")
}

fn non_empty_var(name: &str) -> Option<String> {
    match std::env::var(name) {
        Ok(v) if !v.trim().is_empty() => Some(v),
        _ => None,
    }
}

// ---------------------------------------------------------------- 压缩配置

#[derive(Deserialize, Clone, Debug, Serialize)]
#[serde(default)]
pub struct ToolCompaction {
    pub head: usize,
    pub tail: usize,
    /// 保护窗口：最近 N 个 step 批次**不碰**（跨批次滚动保护——只工具级有这个概念）。
    pub keep_last_steps: usize,
}

impl Default for ToolCompaction {
    fn default() -> Self {
        Self {
            head: 30,
            tail: 50,
            keep_last_steps: 7,
        }
    }
}

#[derive(Deserialize, Clone, Debug, Serialize)]
#[serde(default)]
pub struct SessionCompaction {
    pub head: usize,
    pub tail: usize,
}

impl Default for SessionCompaction {
    fn default() -> Self {
        Self { head: 3, tail: 5 }
    }
}

/// `true`/`false` 或一张子表 —— 兼容 `tool = false` 这种「显式关闭某级」的写法。
#[derive(Deserialize)]
#[serde(untagged)]
enum TableOrBool<T> {
    Bool(bool),
    Table(T),
}

/// 子表/布尔 → `Option<子表>`。
///
/// - `xx = false` → `None`（关闭这一级）
/// - `xx = true`  → `Some(T::default())`（**开启用默认值**：只写布尔、不给参数 = 用该级的默认配置）
/// - `[compaction.xx]` 子表 → 用它
fn de_level<'de, D, T>(d: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(match TableOrBool::<T>::deserialize(d)? {
        TableOrBool::Bool(false) => None,
        TableOrBool::Bool(true) => Some(T::default()),
        TableOrBool::Table(t) => Some(t),
    })
}

/// 三级压缩的总配置。写了 `[compaction]` 即开启（**不写 = 关**）；某一级为 `false` 表示关闭该级；
/// 整个 compaction 为 `false` 表示不做任何压缩。
#[derive(Deserialize, Clone, Debug, Serialize)]
#[serde(default)]
pub struct CompactionConfig {
    #[serde(deserialize_with = "de_level")]
    pub tool: Option<ToolCompaction>,
    /// 轮次级（level 2）：摘要只保留用户输入 + 模型最终输出。
    pub turn: bool,
    #[serde(deserialize_with = "de_level")]
    pub session: Option<SessionCompaction>,
    /// 软阈值比例（相对可用输入预算），触发自动压缩。
    pub soft_ratio: f64,
    /// **自动**压缩开关（水位到了要不要自己压）。`false` = 只保留**手动** `/compact` 的能力。
    ///
    /// 与"某一级为 false"是两件事：那个是**这一级能不能压**，这个是**要不要自动触发**。
    pub auto: bool,
}

impl Default for CompactionConfig {
    fn default() -> Self {
        Self {
            tool: Some(ToolCompaction::default()),
            turn: true,
            session: Some(SessionCompaction::default()),
            soft_ratio: 0.8,
            auto: true,
        }
    }
}

/// `[python]` 段：Python 相关的东西放一处 —— `interpreter` 给 `exec`（`_python` 的默认值）。
/// 以前 Python 工具宿主也共用它，插件退役后只剩 `exec` 一个消费者。
#[derive(Deserialize, Clone, Debug, Default, Serialize)]
#[serde(default)]
pub struct PythonConfig {
    /// 解释器路径/命令（缺省：各消费者自己的默认 —— `python3`，Windows `python`）。
    /// 现在只有 `exec` 用它（插件宿主已随 pyplugin 退役）。
    pub interpreter: Option<String>,
}

/// `[tui]` 段（TUI 还没移植，先把配置形状收着，保证老配置文件能读进来）。
#[derive(Deserialize, Clone, Debug, Serialize)]
#[serde(default)]
pub struct TuiConfig {
    pub lean: bool,
    /// 框选/拖选复制写哪里：`auto`（默认，SSH/tmux/无图形会话走 OSC 52）/ `osc52` /
    /// `system`（arboard 原生剪贴板）/ `off`（只高亮，不复制）。
    ///
    /// OSC 52 是**终端自己**的剪贴板（`ESC ] 52 ; c ; <base64> BEL`），所以 SSH、容器、
    /// 没有 X11/Wayland 的环境也能复制；前提是终端支持并在设置里允许。
    #[serde(default)]
    pub clipboard: String,
    /// 输入历史最多留多少条（`↑` / `PgUp` 从最新往旧翻）。**`0` = 不留历史**。
    ///
    /// 只活在内存里：`-r` 时按会话里「用户当初敲的话」回填（`Input::seed_history`），加上本次
    /// 会话新敲的。超了丢**最旧**的 —— 大一个数量级也无所谓（一条一条字符串），这个数只是防
    /// 「几万回合的会话全量塞进内存」。
    pub histsize: usize,
    /// `/task` 面板的**模型视图**约定（`/task` 渲染成什么形态：表格 / 分组列表 / 一行摘要都行）。
    ///
    /// 为什么住配置而不是 `SYSTEM.md`：那是**界面呈现**的事，不是 agent 行为 —— 放进 system
    /// prompt 会污染每个 agent（干活的那批根本不看表），还得猜是哪一节。
    ///
    /// 约定里可以写 `{{data}}` 占位：出现时原样替换成数据 JSON（wrapper 完全归你）；
    /// 不写就由 pie 把数据接在后面，并补上“只输出结果 / 你没有工具”两句。
    /// 留空 = 内置默认（三列 `id | state | time` + `status` 的键）。
    #[serde(default)]
    pub task: TuiTaskConfig,
}

/// `[tui.task]`：只看 `/task` 面板的呈现。
#[derive(Deserialize, Clone, Debug, Serialize)]
#[serde(default)]
pub struct TuiTaskConfig {
    /// 见 [`TuiConfig::task`]。默认就是 [`DEFAULT_RENDER_PROMPT`]（内置那份**写进配置**，
    /// 而不是藏在代码里当 fallback）—— 用户能直接看到、直接改。
    #[serde(default = "default_render_prompt")]
    pub render_prompt: Option<String>,
}

fn default_render_prompt() -> Option<String> {
    Some(DEFAULT_RENDER_PROMPT.to_string())
}

impl Default for TuiTaskConfig {
    fn default() -> Self {
        Self {
            render_prompt: default_render_prompt(),
        }
    }
}

/// `/task` 模型视图的**默认呈现约定**（一句一行，写进生成的配置里）。
pub const DEFAULT_RENDER_PROMPT: &str = "输出一张 markdown 表格：固定三列 `id | state | time`，后面接 \
     `status` 里出现过的键（顺序 stage → step → 其他）；一格 ≤ 12 字符，`status` 为 null 写 `—`。\
     只输出表格本身，不要解释。";

impl Default for TuiConfig {
    fn default() -> Self {
        Self {
            lean: true,
            clipboard: "auto".to_string(),
            histsize: 65_536,
            task: TuiTaskConfig::default(),
        }
    }
}

/// 文档解析方式（`[files] purpose`）。
///
/// 协议层只有三个值（`user_data` / `text_recognition` / `rich_layout_recognition`，见
/// [`crate::llm::Purpose`]）；`off` 是本地的"不投递"档 —— 所以**两级枚举**：这里含 `Off`，
/// 协议层不含。`off` 永远走不到上传，"给服务端发 off" 在类型上就构造不出来。
#[derive(Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub enum DocPurpose {
    /// 不把文档送给模型（`read` 对 PDF / Office 只报「无法按文本读取」）。
    #[serde(rename = "off")]
    Off,
    /// 只解析文字：文档里的图表、照片会被丢掉（省 token）。
    #[default]
    #[serde(rename = "text_recognition")]
    Text,
    /// 图文混排：文档里的图裁出来按原位置一起交给模型（占图片配额）。
    #[serde(rename = "rich_layout_recognition")]
    Rich,
}

impl DocPurpose {
    /// TOML / 工具私有参数里用的字符串（`to_toml()` 与 `tool_defaults()` 共用一份）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Text => "text_recognition",
            Self::Rich => "rich_layout_recognition",
        }
    }
}

/// `[files]` 段：Files API（图片 + 文档上传）的全部配置。
///
/// 2026-11-24 由顶层 `files_api` / `files_ttl_days` 聚合而来：老键在 [`Config::load`]
/// 里搬家（`migrate_legacy_files`），`save()` 一次就只剩新形状。
#[derive(Deserialize, Serialize, Clone, Debug)]
#[serde(default)]
pub struct FilesConfig {
    /// 端点有没有 Files API。**默认关**（`false`）→ 图走内联、文档一律不送。
    ///
    /// 关掉的影响面：图片仍能送给模型（靠 [`Self::image_fallback`] 内联 base64），
    /// 但 **PDF / Office / 表格 / 电子书没有任何通路**（协议不认内联文档）。
    pub api: bool,
    /// 文档（PDF / Word / PowerPoint / 表格 / 电子书）投不投递、怎么解析。
    pub purpose: DocPurpose,
    /// 上传件有效期（天）；`0` = 永久（不传 `expires_after`）。
    pub ttl_days: usize,
    /// **图片单独**的有效期（天）；`None` = 跟 `ttl_days`。
    ///
    /// 为什么要分开：文档上传时按页一次性计费，过期重传 = 再付一次；图片重传不花钱。
    pub image_ttl_days: Option<usize>,
    /// 没有 Files API / 上传失败时，图是否回退内联 base64（`INLINE_MAX_BYTES` 上限）。
    ///
    /// **默认开**（`true`）：配得上「`api = false`」那个默认 —— 关了上传还能让模型看见图。
    /// 代价是 base64 永久留在历史里、每轮重发（要省 token 就改成 `api = true`）。
    pub image_fallback: bool,
}

impl Default for FilesConfig {
    /// 默认**不开 Files API、图片内联**（2026-12-03 拍板）：端点有没有 `/files` 是运气，
    /// 而「图看不到」是硬故障 —— 宁可多花点 token 也要让模型看得见。要上传（省 token、
    /// 历史里只存 `file_id`）就显式 `[files] api = true`。
    fn default() -> Self {
        Self {
            api: false,
            purpose: DocPurpose::Text,
            ttl_days: 30,
            image_ttl_days: None,
            image_fallback: true,
        }
    }
}

impl FilesConfig {
    /// 图片上传用的有效期（天）：`image_ttl_days` 缺省就跟 `ttl_days`。
    pub fn image_ttl(&self) -> usize {
        self.image_ttl_days.unwrap_or(self.ttl_days)
    }
}

/// 内联 base64 的单图上限（只看大小；真内联再受 `session::INLINE_MAX_BYTES` 那 8 MiB 捏）。
const INLINE_IMAGE_MAX: i64 = 32 * 1024 * 1024;
/// Files API 单图上限。
const FILES_API_IMAGE_MAX: i64 = 64 * 1024 * 1024;
/// 要解析的文档（PDF / Word / PowerPoint）单文件上限。
const DOC_PARSE_MAX: i64 = 100 * 1024 * 1024;
/// 不解析的文档（纯文本 / 表格 / 电子书）单文件上限。
const DOC_DATA_MAX: i64 = 32 * 1024 * 1024;

/// 老配置搬家：顶层的 `files_api` / `files_ttl_days` → `[files]` 的 `api` / `ttl_days`。
///
/// 在**反序列化之前**改 raw TOML：serde 会静默忽略未知的顶层键，不搬就等于把用户配的值丢掉。
/// 新键优先（`[files]` 里显式写了就听新的）。
fn migrate_legacy_files(raw: &mut toml::Table) {
    // `vision` 已移除（2026-11）：图片送不送由 `[files] api` / `image_fallback` 决定
    if raw.remove("vision").is_some() {
        crate::notice::warn(
            "配置里的 `vision` 已移除：图片投递改看 `[files] api` / `image_fallback`",
        );
    }
    let api = raw.remove("files_api");
    let ttl = raw.remove("files_ttl_days");
    if api.is_none() && ttl.is_none() {
        return;
    }
    let files = raw
        .entry("files".to_string())
        .or_insert_with(|| toml::Value::Table(toml::map::Map::new()));
    let Some(files) = files.as_table_mut() else {
        return; // `[files]` 写成了非表（比如 `files = 1`）→ 交给反序列化去报错
    };
    if let Some(value) = api
        && !files.contains_key("api")
    {
        files.insert("api".to_string(), value);
    }
    if let Some(value) = ttl
        && !files.contains_key("ttl_days")
    {
        files.insert("ttl_days".to_string(), value);
    }
}

// ---------------------------------------------------------------- Config

#[derive(Deserialize, Serialize, Clone, Debug)]
#[serde(default)]
pub struct Config {
    pub model: String,
    pub base_url: String,
    pub api_key: String,
    pub reasoning_effort: String,
    #[serde(deserialize_with = "de_reserved_tokens")]
    pub reserved_tokens: Option<usize>,
    /// 上下文窗口（**输入 + 输出一起算**）。`None` = **auto**：问服务端（`GET /models` 的
    /// `context_window`），拿不到就用 [`DEFAULT_CONTEXT_WINDOW`]。
    #[serde(deserialize_with = "de_context_window")]
    pub context_window: Option<usize>,
    /// `None` = 不做任何上下文压缩（**默认**：配置文件里没写 `[compaction]` 就是它）。
    #[serde(deserialize_with = "de_compaction")]
    pub compaction: Option<CompactionConfig>,
    /// 「等不到数据」的上限（秒，**默认 3600**）：建连 / 等响应头 / 流式两个数据块之间。**不是**
    /// 整个请求的总时长：非流式请求整体受它限制，流式只要数据还在流就不会被它砍。
    ///
    /// 下限 1 秒（`LlmClient::new` 里 `.max(1.0)`），**不能写 `none` / 0 表示不限时**；
    /// 默认取大值是靠「静默期」口径兜住卡死的连接 —— 只要还在进字节就不算超时。
    pub timeout_seconds: f64,
    pub max_retries: usize,
    pub max_retry_delay_seconds: f64,
    pub theme: String,
    /// 按工具名设默认私有参数（下划线开头，不进 schema）。
    pub tools: HashMap<String, toml::Value>,
    /// `[python]`：解释器（现在只有 `exec` 用它）。
    pub python: PythonConfig,
    pub tui: TuiConfig,
    /// `[files]`：Files API（图片 + 文档上传）的全部配置。
    pub files: FilesConfig,
    /// 同一批 tool_calls 是否并发执行。
    pub parallel_tools: bool,
    /// 是否把**记忆**拼进 system prompt（默认 `false`）。
    ///
    /// 默认整节跳过：全局 `<数据根>/memory.md` 与项目 `MEMORY.md` 都不读（`AGENTS.md` /
    /// `SYSTEM.md` 不受影响）；要的人显式写 `memory = true`（适合「不要跨会话记忆」的默认：
    /// 别人的事实清单只会干扰，且这份文件可能很大）。
    ///
    /// SDK 侧：[`crate::pie::Pie::memory`]。⚠ 与其它提示词配置一样，在建会话 / 重建提示词
    /// （`-r` / `/clear` / `/cd`）时才生效 —— 已经建好的会话不会跑到一半换掉提示词。
    pub memory: bool,

    /// 运行时属性（不落盘）：服务端解析到的窗口（`GET /models` 的 `context_window`）。
    #[serde(skip)]
    pub resolved_context_window: Option<usize>,
    /// 运行时属性（不落盘）：服务端解析到的单次输出上限（`max_tokens` 的天花板）。
    #[serde(skip)]
    pub resolved_max_output: Option<usize>,
    /// 运行时属性（不落盘）：配置来源路径。
    #[serde(skip)]
    pub config_file: Option<PathBuf>,
    /// 运行时属性（不落盘）：CLI `--auto-compact-threshold` 一次性覆盖软阈值。
    #[serde(skip)]
    pub auto_compact_threshold: Option<usize>,
    /// 运行时属性（不落盘）：CLI `--system-prompt`（替换基础提示：文本或文件内容）。
    #[serde(skip)]
    pub system_prompt: Option<String>,
    /// 运行时属性（不落盘）：CLI `--append-system-prompt`（可重复）。
    #[serde(skip)]
    pub append_system_prompt: Vec<String>,
    /// 运行时属性（不落盘）：数据存储（默认 `PIE_HOME` / `./.pie` / `~/.pie`；测试可注入临时 root）。
    #[serde(skip)]
    pub storage: Storage,
    /// **项目根标记**：从 cwd 往上找最近一个含这些名字的目录当项目根（默认 `[".git"]`）。
    ///
    /// 配置里可改：`project_root_markers = [".git", "Cargo.toml"]`；空数组 = 不自动找。
    pub project_root_markers: Vec<String>,

    /// 运行时属性（不落盘）：**工作区（项目根）** —— `MEMORY.md` / `AGENTS.md` / `SYSTEM.md` 从这儿取。
    ///
    /// `None` = 不属于任何项目。谁会设它：
    ///   - `Pie::at(ws)` / `Pie::load(ws)`：= `ws`（显式，**不往上找**）；
    ///   - CLI：`-w/--workspace` 显式给 > 启动时自动往上找（[`project_root_at`] + `project_root_markers`）。
    #[serde(skip)]
    pub workspace: Option<PathBuf>,

    /// 运行时属性（不落盘）：**工具的工作目录**（`bash` 的 `current_dir`、`read`/`writ`/`edit`
    /// / `exec` 的相对路径都按它解析），**同时也是提示词里最深的那一层**
    /// （`prompt_layers` 用它把 `AGENTS.md` / `SYSTEM.md` / `MEMORY.md` 逐层拼进 system prompt）。
    ///
    /// 一个字段管两件事是故意的：它们永远是同一个值（CLI 是进程 cwd，SDK 是
    /// `Pie::open(dir)` 的 dir）。曾有第二个字段 `prompt_cwd` 只喂提示词层，结果是
    /// “工具在 A、提示词按 B”这种半生效状态没人能一眼看出来 —— 已合并。
    ///
    /// `None` = 用进程 cwd。
    #[serde(skip)]
    pub cwd: Option<PathBuf>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            model: "deepseek-flash".to_string(),
            base_url: "https://api.deepseek.com/".to_string(),
            // 默认不内置 key：空串 = 用户没配（`OPENAI_API_KEY` 兜底，见 `Config::load`）
            api_key: String::new(),
            reasoning_effort: "high".to_string(),
            reserved_tokens: Some(128_000),
            context_window: Some(DEFAULT_CONTEXT_WINDOW),
            // 默认**不压**：压缩会改写模型看到的历史，要的人自己写 `[compaction]`。
            compaction: None,
            timeout_seconds: 3600.0,
            max_retries: 5,
            max_retry_delay_seconds: 10.0,
            theme: "catppuccin".to_string(),
            tools: HashMap::new(),
            python: PythonConfig::default(),
            tui: TuiConfig::default(),
            files: FilesConfig::default(),
            parallel_tools: true,
            // 默认**不注入记忆**：全局 `memory.md` + 项目 `MEMORY.md` 要的人写 `memory = true`。
            memory: false,
            resolved_context_window: None,
            resolved_max_output: None,
            config_file: None,
            auto_compact_threshold: None,
            system_prompt: None,
            append_system_prompt: Vec::new(),
            storage: Storage::default(),
            project_root_markers: default_project_root_markers(),
            workspace: None,
            cwd: None,
        }
    }
}

/// 测试用：串行化「**进程级状态**」（`cwd` / env）的用例。
///
/// 为什么必须有：`/cd` 类用例会 `set_current_dir(tmp)`，而 **cwd 是进程级**的 —— 两个这样的
/// 用例并行跑时，各自保存的「原 cwd」可能是对方临时目录；先结束的那个把它删掉，后走的那个
/// 就停在「已删除的目录」里，于是**任何并行的起子进程用例**都会看到
/// `shell-init: error retrieving current directory ...`（本仓踩过，`killed_shell_is_a_failure` 偶发红）。
///
/// 为什么和 [`ENV_LOCK`] 是**同一把锁**：`cwd` 与 `env` 都是进程级的，用两把锁就必然出现
/// 「A 持 env 等 cwd、B 持 cwd 等 env」—— `prompt_files_…_then_cwd`（cwd→env）和
/// `scope_root_…_existing_cwd_pie`（env→cwd）就是这么撞上的，**整个测试二进制挂死**
///（`cargo test --lib` 偶发卡几分钟，`sample` 一看十几个用例线程全在 `__psynch_mutexwait`）。
/// 一把锁 = 结构上不可能 ABBA；代价是这两类用例串行跑（测试里几乎不计）。
///
/// ⚠ 所以**一个用例只能取一次**（同一个线程取第二次 = 自己等自己，也是死锁）。
#[cfg(test)]
pub(crate) fn cwd_guard() -> std::sync::MutexGuard<'static, ()> {
    ENV_LOCK.lock_ok()
}

impl Config {
    /// 工具 / 提示词实际用的工作目录：`cwd`（`Pie::open(dir)` / `Pie::cwd(dir)` 设的）> 进程 cwd。
    ///
    /// 连进程 cwd 都取不到（目录被删 / 权限）时退回 `"."`，**不是空 `PathBuf`**：`"."` 交给
    /// 子进程、`open`、`chdir` 都还是「当前目录」这个语义；空路径在多数接口里等于「没给」
    /// （`chdir("")` 直接 `ENOENT`，相对路径则是跟着父进程走 —— 未必是同一件事）。
    pub fn effective_cwd(&self) -> PathBuf {
        self.cwd
            .clone()
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
    }

    /// 从配置文件加载。`explicit` 收**目录**或**文件**：
    ///
    ///   - **目录** → 读 `<dir>/config.toml`（**缺了就报错**），且**数据根 = `dir`**；
    ///   - **文件** → 读它（**缺了就报错**），数据根仍按 `PIE_HOME` → `<cwd>/.pie` → `~/.pie`；
    ///   - `None` → `PIE_CONFIG_FILE` → `<数据根>/config.toml` → 都没有就用默认值
    ///     （CLI 的日常路径：装机即用；要“补齐默认件”走 `ensure_config_file`）。
    ///
    /// **显式给了路径就不静默退化**：路径敲错 / 目录里没 `config.toml` 一律
    /// [`ConfigError::Missing`]——否则“打错字”会伪装成“跑得好好的”。
    ///
    /// ⚠ **数据根只在这里定一次**：之后 TUI 的 `/cd` 只切工作目录，不会再动它
    /// （要换根就重启：`pie -c <dir>` 或 `PIE_HOME`）。
    ///
    /// **环境变量优先**：`OPENAI_API_KEY` / `OPENAI_BASE_URL` 设了就盖掉配置文件里的
    /// `api_key` / `base_url`（脚本 / CI / 容器里换 key、换端点不用改文件）；环境变量没设
    /// （缺变量 / 空串 / 全空白）才用文件里的。只改内存、不写回配置文件（`save()` 照旧落盘当前值）。
    /// **按 workspace 读配置**：scope 根先钉在 `<ws>/.pie`，再走覆盖式加载（全局打底 → 作用域盖上）。
    ///
    /// 与 [`Config::load`] 的唯一区别：那个用**进程 cwd** 定 scope（`Storage::from_env`），
    /// 这个用你给的 `ws`。`Pie::open(ws, ..)` 走这条 —— 否则会出现“会话落在 ws、配置来自 cwd”。
    pub fn load_for(ws: &Path) -> Result<Self, ConfigError> {
        let mut storage = Storage::from_env();
        storage.resync_scope(Some(ws));
        let mut config = Self::load_overlay(&storage)?;
        config.workspace = Some(ws.to_path_buf());
        Ok(config)
    }

    pub fn load(explicit: Option<&Path>) -> Result<Self, ConfigError> {
        // ① 先定「读哪个文件」与「数据根」：显式路径分目录/文件两种，其余走环境解析
        let (path, storage) = match explicit.filter(|p| !p.as_os_str().is_empty()) {
            Some(p) => match std::fs::metadata(p) {
                // 目录 → 配置在 `<dir>/config.toml`，数据根也钉在这个目录
                Ok(meta) if meta.is_dir() => {
                    let file = p.join("config.toml");
                    if !file.is_file() {
                        return Err(ConfigError::Missing(file));
                    }
                    (file, Storage::at(p))
                }
                // 文件 → 只换配置文件，数据根照旧由环境决定
                Ok(meta) if meta.is_file() => (p.to_path_buf(), Storage::from_env()),
                // 存在但不是普通文件/目录（管道、设备…）→ 不猜
                Ok(_) => {
                    return Err(ConfigError::Io(
                        p.to_path_buf(),
                        "既不是目录也不是普通文件".to_string(),
                    ));
                }
                // 路径不存在 → “找不到配置”，不是 I/O 故障（文案要能直接指认是路径写错了）
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return Err(ConfigError::Missing(p.to_path_buf()));
                }
                Err(e) => return Err(ConfigError::Io(p.to_path_buf(), e.to_string())),
            },
            // `PIE_CONFIG_FILE` 指了文件 → 只读那一份（与「显式给文件」同一条路）。
            // 没指 → 走**覆盖式**两层（全局根 → 作用域根），这是 CLI 的常规口径。
            None => match Storage::from_env().explicit_config_file(None) {
                Some(file) => match std::fs::metadata(&file) {
                    Ok(meta) if meta.is_file() => (file, Storage::from_env()),
                    Ok(_) => {
                        return Err(ConfigError::Io(
                            file,
                            "PIE_CONFIG_FILE 既不是目录也不是普通文件".to_string(),
                        ));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        return Err(ConfigError::Missing(file));
                    }
                    Err(e) => return Err(ConfigError::Io(file, e.to_string())),
                },
                None => return Self::load_overlay(&Storage::from_env()),
            },
        };
        let mut config = if path.exists() {
            let text = std::fs::read_to_string(&path)
                .map_err(|e| ConfigError::Io(path.clone(), e.to_string()))?;
            let mut raw: toml::Table = toml::from_str(&text)
                .map_err(|e| ConfigError::Parse(path.clone(), e.to_string()))?;
            // 老键先搬家（`files_api` / `files_ttl_days` → `[files]`），再反序列化：
            // serde 会静默忽略未知顶层键，不搬就等于把用户配的值丢掉。
            migrate_legacy_files(&mut raw);
            toml::Value::Table(raw)
                .try_into()
                .map_err(|e| ConfigError::Parse(path.clone(), e.to_string()))?
        } else {
            Config::default()
        };
        // **环境变量优先**：`OPENAI_*` 一设就盖掉配置文件里的值（换 key / 换端点
        // 不该非去改文件）；空串 / 全空白仍然算没设（见 `non_empty_var`）。
        config.api_key = env_api_key().unwrap_or(config.api_key);
        config.base_url = env_base_url().unwrap_or(config.base_url);
        config.storage = storage;
        config.config_file = Some(path);
        Ok(config)
    }

    /// 生效配置 → `toml::Table`（给子 agent **继承**用）。
    ///
    /// `None` 字段会被丢掉：TOML 没有 null，而 `Config` 里 `Option` 很多 —— 先过一遗
    /// `serde_json::Value` 把 null 剪掉，再转 TOML（比给每个字段挂 `skip_serializing_if` 稳，
    /// 也不会因新加字段而漏挂）。
    ///
    /// ⚠ 里面含 `api_key`：调用方写文件时必须 `0600`。
    pub fn to_table(&self) -> Result<toml::Table, String> {
        let mut json = serde_json::to_value(self).map_err(|e| format!("配置序列化失败：{e}"))?;
        drop_nulls(&mut json);
        match toml::Value::deserialize(json) {
            Ok(toml::Value::Table(table)) => Ok(table),
            Ok(_) => Err("配置不是一个表".to_string()),
            Err(e) => Err(format!("配置转 TOML 失败：{e}")),
        }
    }

    /// **覆盖式加载**：`<全局根>/config.toml` 打底，`<作用域根>/config.toml` 盖在上面。
    ///
    /// 与 `-c` 的区别：`-c` 是**显式指定**，只读那一个文件（不合并）；这里是“没指定时”的默认行为。
    fn load_overlay(storage: &Storage) -> Result<Self, ConfigError> {
        let layers = storage.config_layers();
        let mut config = Self::from_layers(&layers)?;
        // **环境变量优先**：`OPENAI_*` 一设就盖掉文件里的值（换 key / 换端点不该非去改文件）
        config.api_key = env_api_key().unwrap_or(config.api_key);
        config.base_url = env_base_url().unwrap_or(config.base_url);
        config.storage = storage.clone();
        // 回写的落点 = **最后一层**（作用域根那份）；一层都没有就落到全局根（`pie setup` 会建它）
        config.config_file = Some(
            layers
                .last()
                .cloned()
                .unwrap_or_else(|| storage.global.join("config.toml")),
        );
        Ok(config)
    }

    /// 按顺序把若干 `config.toml` 叠起来（**后一个赢**）；不存在的层跳过。
    fn from_layers(paths: &[PathBuf]) -> Result<Self, ConfigError> {
        let mut merged = toml::Table::new();
        for path in paths {
            let text = std::fs::read_to_string(path)
                .map_err(|e| ConfigError::Io(path.clone(), e.to_string()))?;
            let mut raw: toml::Table = toml::from_str(&text)
                .map_err(|e| ConfigError::Parse(path.clone(), e.to_string()))?;
            // 老键先搬家（`files_api` / `files_ttl_days` → `[files]`），否则会被静默忽略
            migrate_legacy_files(&mut raw);
            merge_tables(&mut merged, &raw);
        }
        toml::Value::Table(merged)
            .try_into()
            .map_err(|e| ConfigError::Parse(PathBuf::from("config.toml（合并后）"), e.to_string()))
    }

    /// 可用输入预算：服务端按「输入 tokens + max_tokens ≤ 窗口」判超限。
    pub fn context_budget(&self) -> usize {
        // 预留比窗口还大时（配置写错）按 1 算，别让减法下溢
        self.effective_context_window()
            .saturating_sub(self.effective_reserved_tokens().unwrap_or(0))
            .max(1)
    }

    /// 生效的上下文窗口：服务端解析到的 > 配置里的 > 内置默认。
    ///
    /// `context_window` 写 `"auto"`（或省掉）＝「问服务端」；拉不到 / 老端点没这个字段就退回
    /// [`DEFAULT_CONTEXT_WINDOW`]（那一步只告警一次，不失败）。
    pub fn effective_context_window(&self) -> usize {
        self.resolved_context_window
            .or(self.context_window)
            .unwrap_or(DEFAULT_CONTEXT_WINDOW)
    }

    /// 生效的 `reserved_tokens`：**它就是发给 API 的 `max_tokens`**（也是这里减掉的那份预留）。
    /// 解析到服务端上限就夹住 —— 写超了（比如 500000 > 393216）会让**每个**请求 400。
    pub fn effective_reserved_tokens(&self) -> Option<usize> {
        match (self.reserved_tokens, self.resolved_max_output) {
            (Some(reserved), Some(limit)) => Some(reserved.min(limit)),
            (reserved, _) => reserved,
        }
    }

    /// 软阈值比例（未配置 `[compaction]` 时给**默认那套**的值）——触发自动压缩的水位，`/stat` 也展示它。
    pub fn soft_ratio(&self) -> f64 {
        self.compaction.clone().unwrap_or_default().soft_ratio
    }

    /// 软阈值：触发自动压缩的 token 水位。
    pub fn soft_limit(&self) -> usize {
        // CLI 一次性覆盖（`--auto-compact-threshold`）优先
        if let Some(n) = self.auto_compact_threshold {
            return n.max(1);
        }
        (((self.context_budget() as f64) * self.soft_ratio()).max(1.0)) as usize
    }

    /// 工具私有默认参数（下划线开头，由 dispatch 注入）。
    /// 派生默认：`read` 的 `_max_image_bytes`（内联 32 MiB / Files API 64 MiB）。
    pub fn tool_defaults(&self) -> HashMap<String, toml::Table> {
        let mut out: HashMap<String, toml::Table> = self
            .tools
            .iter()
            .filter_map(|(k, v)| v.as_table().cloned().map(|t| (k.clone(), t)))
            .collect();
        // 图片字节上限：能上报件就是单图 64 MiB；否则只能内联（32 MiB）
        let image_cap = if self.files.api {
            FILES_API_IMAGE_MAX
        } else {
            INLINE_IMAGE_MAX
        };
        // `read` 的私有参数：用户在 `[tools.read]` 里显式写了就听用户的 → 一律 `or_insert`
        let read = out.entry("read".to_string()).or_default();
        read.entry("_max_image_bytes".to_string())
            .or_insert(toml::Value::Integer(image_cap));
        // 能不能真的上报件：只看 `[files] api`（**不再按模型名猜**）
        read.entry("_files_api".to_string())
            .or_insert(toml::Value::Boolean(self.files.api));
        // 文档投不投、怎么解析（`off` = 不投）
        read.entry("_document_purpose".to_string())
            .or_insert(toml::Value::String(self.files.purpose.as_str().to_string()));
        // 服务端硬限制：要解析的文档 100 MiB，纯文本/表格/电子书 32 MiB
        read.entry("_max_document_bytes".to_string())
            .or_insert(toml::Value::Integer(DOC_PARSE_MAX));
        read.entry("_max_data_bytes".to_string())
            .or_insert(toml::Value::Integer(DOC_DATA_MAX));
        // `[python] interpreter`（没写就不给）→ `exec` 的 `_python` 默认值。
        // 用户在 `[tools.exec] _python` 里显式写了就听用户的。
        if let Some(interpreter) = self.python_interpreter() {
            out.entry("exec".to_string())
                .or_default()
                .entry("_python".to_string())
                .or_insert(toml::Value::String(interpreter));
        }
        out
    }

    /// 归一化后的思考深度：`none` → `None`（不发送 `reasoning_effort`）。
    pub fn normalized_reasoning_effort(&self) -> Option<&str> {
        normalize_reasoning_effort(&self.reasoning_effort)
    }

    /// 解释器解析：显式 `[python] interpreter` → `None`（= 各消费者自己的默认：`python3` / Windows `python`）。
    ///
    /// **不再预设 venv**（2026-12-09 改）：`pie setup` 不建 `envs/base`，环境由用户自己装
    /// （`pip install ipython` / 要跑 SDK 就 `pip install -e bindings/pie-py`）。要指到某个
    /// venv 就在 `[python] interpreter` 或 `[tools.exec] _python` 里写死。
    pub fn python_interpreter(&self) -> Option<String> {
        self.python.interpreter.clone()
    }

    /// 写回配置文件（`config_file`，默认 `~/.pie/config.toml`）。
    ///
    /// ⚠ 入口只有「首次落盘一份默认配置」（`ensure_config_file`）与测试。**`/model` / `/thinking`
    /// 不走这里**：那两个是会话级的（见 `Session::model`）——会话里的尝试不该改全局默认值。
    /// 两个 TOML 没有的东西要转写（与 `Deserialize` 侧对称）：
    ///   - `reserved_tokens = None` 写成 `"auto"`（TOML 没有 null）；
    ///   - `compaction = None` 写成 `false`（**默认就是它**），某一级关掉写成 `tool = false`；
    ///
    /// 运行时字段（`config_file`）不写进去。**排版**另说（键序 / 行内表 / 注释）——见
    /// [`Self::render`]，落盘的正文就是它。
    #[allow(dead_code)]
    pub fn save(&self) -> Result<PathBuf, ConfigError> {
        // 没指定路径就按「`-c` > `PIE_CONFIG_FILE` > `<root>/config.toml`」现算（与 load 同一条）。
        let path = self
            .config_file
            .clone()
            .unwrap_or_else(|| self.storage.resolve_config_file(None));
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| ConfigError::Io(parent.to_path_buf(), e.to_string()))?;
        }
        std::fs::write(&path, self.render())
            .map_err(|e| ConfigError::Io(path.clone(), e.to_string()))?;
        Ok(path)
    }

    /// 配置文件正文（`save()` 落盘的就是它）。
    ///
    /// 值仍然只来自 [`Self::to_toml`]（字段列表只有那一份），这里只管**排版** —— 直接
    /// `toml::to_string()` 出来的默认配置又长又难改：
    ///
    ///   - 键按字典序（`toml::Value` 那张表是 BTreeMap）：`api_key` 排到 `model` 前面；
    ///   - 子表一律摊成分节，`[compaction.tool]` / `[compaction.session]` 各占 4 行，
    ///     而 `tool = { head = 30, tail = 50 }` 一行就够（**读**那边本来就认行内表）；
    ///   - 空 `api_key` 写成 `api_key = ""`，看着像「配了个空 key」，实际语义是「用环境变量」。
    ///
    /// 为什么是 `toml_edit` 不是 `toml` 的序列化器：行内表在它那儿是**一等值类型**
    /// （`Value::InlineTable`），`toml::Value` 没有这个变体（它内部那个 `Map::set_inline` 是
    /// `pub(crate)`，`Value` 往返之后也丢）。
    fn render(&self) -> String {
        let toml::Value::Table(top) = self.to_toml() else {
            unreachable!("to_toml() 永远是一张表")
        };
        let mut doc = toml_edit::DocumentMut::new();
        // 先按固定顺序，再补 `to_toml()` 里多出来的键（将来加字段不会静默丢掉）
        let rest = top
            .keys()
            .map(String::as_str)
            .filter(|key| !CONFIG_KEY_ORDER.contains(key));
        for key in CONFIG_KEY_ORDER.iter().copied().chain(rest) {
            let Some(value) = top.get(key) else { continue };
            // 空 `api_key` = 没配（`OPENAI_API_KEY` 兜底）：文件里那句说明在 [`CONFIG_HEADER`]
            if key == "api_key" && value.as_str() == Some("") {
                continue;
            }
            if let Some(item) = config_item(value) {
                doc.as_table_mut().insert(key, item);
            }
        }
        // 三级压缩那几个键光看名字猜不出含义，表头挂一句
        if let Some(toml_edit::Item::Table(table)) = doc.as_table_mut().get_mut("compaction") {
            table.decor_mut().set_prefix(CONFIG_COMPACTION_NOTE);
        }
        // `[tui.task]` 默认为空（空表会被省掉）——但那个旋钮得让人找得到
        if let Some(toml_edit::Item::Table(table)) = doc.as_table_mut().get_mut("tui") {
            table.decor_mut().set_prefix(CONFIG_TUI_NOTE);
        }
        format!("{CONFIG_HEADER}{doc}")
    }

    /// `Config` → TOML 值（形状与配置文件一致）。
    /// 配置 → TOML 值（**只含持久字段**：`#[serde(skip)]` 的运行时字段不在里面）。
    ///
    /// `save()` 用它落盘；绑定侧 `Config.to_dict()` / `update()` 也以它为基准（字段列表只有这一份）。
    pub fn to_toml(&self) -> toml::Value {
        use toml::Value as V;
        let mut t = toml::map::Map::new();
        let mut put = |key: &str, value: V| {
            t.insert(key.to_string(), value);
        };
        put("model", V::String(self.model.clone()));
        put("base_url", V::String(self.base_url.clone()));
        put("api_key", V::String(self.api_key.clone()));
        put("reasoning_effort", V::String(self.reasoning_effort.clone()));
        put(
            "reserved_tokens",
            match self.reserved_tokens {
                Some(n) => V::Integer(n as i64),
                None => V::String("auto".to_string()),
            },
        );
        put(
            "context_window",
            match self.context_window {
                Some(n) => V::Integer(n as i64),
                None => V::String("auto".to_string()),
            },
        );
        put(
            "compaction",
            match &self.compaction {
                Some(c) => {
                    let mut comp = toml::map::Map::new();
                    comp.insert(
                        "tool".to_string(),
                        match &c.tool {
                            Some(tool) => {
                                let mut m = toml::map::Map::new();
                                m.insert("head".to_string(), V::Integer(tool.head as i64));
                                m.insert("tail".to_string(), V::Integer(tool.tail as i64));
                                // 以前漏了这一项：`save()` 一次就把用户的保护窗口洗回默认值
                                m.insert(
                                    "keep_last_steps".to_string(),
                                    V::Integer(tool.keep_last_steps as i64),
                                );
                                V::Table(m)
                            }
                            None => V::Boolean(false),
                        },
                    );
                    comp.insert("turn".to_string(), V::Boolean(c.turn));
                    comp.insert(
                        "session".to_string(),
                        match &c.session {
                            Some(s) => {
                                let mut m = toml::map::Map::new();
                                m.insert("head".to_string(), V::Integer(s.head as i64));
                                m.insert("tail".to_string(), V::Integer(s.tail as i64));
                                V::Table(m)
                            }
                            None => V::Boolean(false),
                        },
                    );
                    comp.insert("soft_ratio".to_string(), V::Float(c.soft_ratio));
                    comp.insert("auto".to_string(), V::Boolean(c.auto));
                    V::Table(comp)
                }
                None => V::Boolean(false),
            },
        );
        put("timeout_seconds", V::Float(self.timeout_seconds));
        put("max_retries", V::Integer(self.max_retries as i64));
        put(
            "max_retry_delay_seconds",
            V::Float(self.max_retry_delay_seconds),
        );
        put("theme", V::String(self.theme.clone()));
        put(
            "tools",
            V::Table(
                self.tools
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect(),
            ),
        );
        let mut python = toml::map::Map::new();
        if let Some(interpreter) = &self.python.interpreter {
            python.insert("interpreter".to_string(), V::String(interpreter.clone()));
        }
        put("python", V::Table(python));
        let mut tui = toml::map::Map::new();
        tui.insert("lean".to_string(), V::Boolean(self.tui.lean));
        tui.insert(
            "clipboard".to_string(),
            V::String(self.tui.clipboard.clone()),
        );
        tui.insert("histsize".to_string(), V::Integer(self.tui.histsize as i64));
        // `[tui.task] render_prompt`：**默认값 就写出来**（内置那份），用户能直接看到/改；
        // 不写的话这个旋钮就藏起来了（空表还会被 `render()` 省掉）。
        if let Some(prompt) = &self.tui.task.render_prompt {
            let mut task = toml::map::Map::new();
            task.insert("render_prompt".to_string(), V::String(prompt.clone()));
            tui.insert("task".to_string(), V::Table(task));
        }
        put("tui", V::Table(tui));
        let mut files = toml::map::Map::new();
        files.insert("api".to_string(), V::Boolean(self.files.api));
        files.insert(
            "purpose".to_string(),
            V::String(self.files.purpose.as_str().to_string()),
        );
        files.insert(
            "ttl_days".to_string(),
            V::Integer(self.files.ttl_days as i64),
        );
        if let Some(days) = self.files.image_ttl_days {
            files.insert("image_ttl_days".to_string(), V::Integer(days as i64));
        }
        files.insert(
            "image_fallback".to_string(),
            V::Boolean(self.files.image_fallback),
        );
        put("files", V::Table(files));
        put("parallel_tools", V::Boolean(self.parallel_tools));
        put("memory", V::Boolean(self.memory));
        // 以前漏了这一项：`save()` 一次就把「`[]` = 不自动找项目根」这类配置洗回默认值
        put(
            "project_root_markers",
            V::Array(
                self.project_root_markers
                    .iter()
                    .map(|marker| V::String(marker.clone()))
                    .collect(),
            ),
        );
        V::Table(t)
    }
}

// ---------------------------------------------------------------- 配置文件排版
//
// [`Config::render`] 用：值来自 `to_toml()`，这里只有「写成人能读的样子」这一层。

/// 配置文件里的键序（和 `to_toml()` 的字典序无关）：先连接身份，再行为，然后三张表。
const CONFIG_KEY_ORDER: &[&str] = &[
    "model",
    "base_url",
    "api_key",
    "reasoning_effort",
    "context_window",
    "reserved_tokens",
    "timeout_seconds",
    "max_retries",
    "max_retry_delay_seconds",
    "theme",
    "parallel_tools",
    "memory",
    // 项目根的判定（空数组 = 不自动找，全靠 `-w` / `Pie::at`），跟身份那几行连着
    "project_root_markers",
    "compaction",
    "files",
    "tui",
    "python",
    "tools",
];

/// 文件开头：`api_key` 不落地，就得在文件里说清楚它去哪儿了。
const CONFIG_HEADER: &str = "\
# pie 的配置文件（`pie setup` 写的就是这一份；不写某个键 = 用它内置的默认值）
# api_key 默认不写：用环境变量 OPENAI_API_KEY（环境变量优先：设了就盖掉这里写的值）

";

/// `[compaction]` 表头那行说明（`turn` / `tool` / `session` 光看名字猜不出含义）。
/// 前面带一个空行：`toml_edit` 只在本就分节的表之间自动空行，挂 prefix 不会。
const CONFIG_COMPACTION_NOTE: &str = "\n# 三级压缩：turn = 轮次级、tool = 工具输出级、session = 会话级（head / tail = 保留头尾几行、几条）\n";

/// `[tui]` 表头那句：`task.render_prompt` 默认会**写出内置那份**，这里只提醒它可以占位。
const CONFIG_TUI_NOTE: &str =
    "\n# `/task` 的模型视图约定（可写 {{data}} 占位完全接管；留空 = 内置默认）\n";

/// `toml::Value` → `toml_edit` 的项。
///
/// 表走**分节**（`[files]`），但 `compaction` 的两个子级（`tool` / `session`）折成**行内表**
/// （`tool = { head = 30, tail = 50 }`）—— 分节写法要占 8 行。空表返回 `None`：
/// `[tools]` / `[python]` 默认就是空的，写出来只是占版面。
fn config_item(value: &toml::Value) -> Option<toml_edit::Item> {
    let toml::Value::Table(table) = value else {
        return config_value(value).map(toml_edit::Item::Value);
    };
    if table.is_empty() {
        return None;
    }
    let mut out = toml_edit::Table::new();
    // 排版：标量在前、子表（含折成行内表的）在后 —— 分节表本来就只能排在标量后面，
    // 行内表跟着一起走，读起来才是「先几个开关，再两张小表」。
    let mut entries: Vec<(&String, &toml::Value)> = table.iter().collect();
    entries.sort_by_key(|(key, value)| (matches!(value, toml::Value::Table(_)), key.as_str()));
    for (key, value) in entries {
        let inline = matches!(key.as_str(), "tool" | "session");
        let item = if inline {
            config_inline_table(value)?
        } else {
            config_item(value)?
        };
        out.insert(key, item);
    }
    Some(toml_edit::Item::Table(out))
}

/// 一张表 → 行内表（`{ head = 30, tail = 50 }`）。只服务 `tool` / `session` 这种扁平小表，
/// 里面再套表就放弃（配置里没有，TOML 的行内表也不该这么写）。
fn config_inline_table(value: &toml::Value) -> Option<toml_edit::Item> {
    let toml::Value::Table(table) = value else {
        // 该级关掉时是布尔（`tool = false`），照旧当标量写
        return config_value(value).map(toml_edit::Item::Value);
    };
    let mut out = toml_edit::InlineTable::new();
    for (key, value) in table {
        out.insert(key, config_value(value)?);
    }
    Some(toml_edit::Item::Value(toml_edit::Value::InlineTable(out)))
}

/// 标量 / 数组 → `toml_edit` 的值（表不在这儿：它要先决定分节还是行内，见 [`config_item`]）。
fn config_value(value: &toml::Value) -> Option<toml_edit::Value> {
    use toml_edit::Value as V;
    Some(match value {
        toml::Value::String(s) => V::from(s.clone()),
        toml::Value::Integer(i) => V::from(*i),
        toml::Value::Float(f) => V::from(*f),
        toml::Value::Boolean(b) => V::from(*b),
        // 配置里没有 datetime（`project_root_markers` 是字符串数组）；真出现就按字符串写，不丢值
        toml::Value::Datetime(d) => V::from(d.to_string()),
        toml::Value::Array(items) => {
            let mut out = toml_edit::Array::new();
            for item in items {
                out.push(config_value(item)?);
            }
            V::Array(out)
        }
        toml::Value::Table(_) => return None,
    })
}

#[derive(Debug)]
pub enum ConfigError {
    Io(PathBuf, String),
    Parse(PathBuf, String),
    /// 显式指定的配置**不存在**（目录下没 `config.toml` / 文件本身不在）。
    ///
    /// 显式给了路径就**不能静默退化成默认值**（那会把 “把路径敲错” 伪装成 “跑得好好的”）。
    Missing(PathBuf),
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConfigError::Io(p, e) => write!(f, "读取配置失败 {}: {e}", p.display()),
            ConfigError::Parse(p, e) => write!(f, "解析配置失败 {}: {e}", p.display()),
            ConfigError::Missing(p) => write!(f, "找不到配置文件 {}", p.display()),
        }
    }
}

impl std::error::Error for ConfigError {}

// ---------------------------------------------------------------- serde 助手

#[derive(Deserialize)]
#[serde(untagged)]
enum ReservedRaw {
    Int(i64),
    Str(String),
}

/// `reserved_tokens` 容错：允许 `"auto"` / `"64k"` / `384K` 这类手写值；
/// 0/负数按「不发送 max_tokens」处理（`None`）。
///
/// 键**缺失**时不走这里 —— `Config` 上的 `#[serde(default)]` 会拿 `Config::default()`
/// 的值补上（`Some(128_000)`）—— 没写就用默认值。
fn de_reserved_tokens<'de, D>(d: D) -> Result<Option<usize>, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(match ReservedRaw::deserialize(d)? {
        ReservedRaw::Int(n) => (n >= 1).then_some(n as usize),
        ReservedRaw::Str(s) => parse_reserved_tokens(&s).ok().flatten(),
    })
}

/// `context_window` 容错：整数，或 `"auto"` / `"default"`（= 问服务端）与 `1m` / `512k` 简写。
///
/// 0 按 auto 处理（别因为手滑写个 0 就变成"窗口无穷大"）。
fn de_context_window<'de, D>(d: D) -> Result<Option<usize>, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(match ReservedRaw::deserialize(d)? {
        // 0 = auto（手滑写个 0 别变成"窗口无穷大"）；**负数要报错**（那是打错字，不是意图）
        ReservedRaw::Int(0) => None,
        ReservedRaw::Int(n) if n < 0 => {
            return Err(serde::de::Error::custom("context_window 不能为负"));
        }
        ReservedRaw::Int(n) => Some(n as usize),
        ReservedRaw::Str(s) => parse_context_window(&s).map_err(serde::de::Error::custom)?,
    })
}

/// 解析 `context_window` 输入：auto/default/""/0 → `None`（问服务端）；支持 `512k` / `1m`。
pub fn parse_context_window(raw: &str) -> Result<Option<usize>, String> {
    parse_reserved_tokens(raw).map_err(|_| {
        format!("无法识别的 context_window: {raw:?}（例：1048576 / 1m / 512k / auto）")
    })
}

/// 解析 `reserved_tokens` 输入：auto/default/none/0/空 → `None`；支持 `64k` / `384K` 简写。
pub fn parse_reserved_tokens(raw: &str) -> Result<Option<usize>, String> {
    let text = raw.trim().to_ascii_lowercase();
    if ["auto", "default", "none", "0", ""].contains(&text.as_str()) {
        return Ok(None);
    }
    let (multiplier, digits) = if let Some(rest) = text.strip_suffix('k') {
        (1000.0, rest)
    } else if let Some(rest) = text.strip_suffix('m') {
        (1_000_000.0, rest)
    } else {
        (1.0, text.as_str())
    };
    let value = digits
        .parse::<f64>()
        .map(|v| (v * multiplier) as usize)
        .map_err(|_| format!("无法识别的 token 数: {raw:?}（例：65536 / 64k / auto）"))?;
    if value < 1 {
        return Err("reserved_tokens 必须 ≥ 1（要恢复默认请用 auto）".to_string());
    }
    Ok(Some(value))
}

#[derive(Deserialize)]
#[serde(untagged)]
enum CompactionRaw {
    Off(bool),
    Table(CompactionConfig),
}

/// `[compaction]` 可以为 `false`（整体关闭）或一张表；**不写 = `false`（默认不压）**，
/// 写 `compaction = true` = 三级全开（各级用默认参数）。
/// 递归剪掉 JSON 里的 `null`（TOML 没有这个值，转过去会报错）。
fn drop_nulls(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            map.retain(|_, v| !v.is_null());
            for v in map.values_mut() {
                drop_nulls(v);
            }
        }
        serde_json::Value::Array(items) => {
            items.retain(|v| !v.is_null());
            for v in items {
                drop_nulls(v);
            }
        }
        _ => {}
    }
}

fn de_compaction<'de, D>(d: D) -> Result<Option<CompactionConfig>, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(match CompactionRaw::deserialize(d)? {
        CompactionRaw::Off(false) => None,
        CompactionRaw::Off(true) => Some(CompactionConfig::default()),
        CompactionRaw::Table(c) => Some(c),
    })
}

/// 深合并 TOML 表：**嵌套表递归合并，其余（标量 / 数组）后层整体覆盖**。
///
/// 表格整体替换会让「全局写 `[compaction]` 的默认值、仓库里只关掉 `auto`」变不可能 ——
/// 所以表要递归，数组不递归（数组的“合并”语义没法通用）。
/// `agent` 定义的 frontmatter 也叠在这一份（`task::spawn::child_config`），语义只写在这里。
pub(crate) fn merge_tables(base: &mut toml::Table, over: &toml::Table) {
    for (key, value) in over {
        match (base.get_mut(key), value) {
            (Some(toml::Value::Table(target)), toml::Value::Table(source)) => {
                merge_tables(target, source);
            }
            _ => {
                base.insert(key.clone(), value.clone());
            }
        }
    }
}

/// 表里所有叶子路径（`[compaction] auto = false` → `["compaction", "auto"]`）。
///
/// 用途：合并完再跟「反序列化回去的生效配置」逐个比对 —— 对不上的键就是写错的名字
/// （`Config` 没有 `deny_unknown_fields`，一个拼错的键会被静默忽略，那是最难查的一类）。
pub(crate) fn leaf_paths(table: &toml::Table) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    for (key, value) in table {
        match value {
            toml::Value::Table(inner) if !inner.is_empty() => {
                for mut path in leaf_paths(inner) {
                    path.insert(0, key.clone());
                    out.push(path);
                }
            }
            _ => out.push(vec![key.clone()]),
        }
    }
    out
}

/// 按路径取一个值（`["compaction", "auto"]` → `false`）。
pub(crate) fn value_at<'a>(table: &'a toml::Table, path: &[String]) -> Option<&'a toml::Value> {
    let (head, rest) = path.split_first()?;
    let value = table.get(head)?;
    if rest.is_empty() {
        return Some(value);
    }
    value.as_table().and_then(|t| value_at(t, rest))
}

#[cfg(test)]
mod tests;
