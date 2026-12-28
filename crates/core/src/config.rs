//! 配置层：从 `~/.pie/config.toml` 读取（默认值 / 容错 / 落盘排版）+ 文件种类判定 + 时间格式化。
//!
//! 物理上拆成三块（外部路径不变，见下面的 re-export）：
//!   - 这里：`Config` + TOML 读写、`DocKind` / mime 表、时间格式化；
//!   - `crate::storage`：`Storage`（数据根 / 作用域 / 原子写）、项目根查找；
//!   - `crate::prompt`：分层 system prompt（`prompt_layers` / `SystemPrompt`）。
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
    ADDENDUM, CAPABILITIES, MEMORY, PREAMBLE, PROJECT_CONTEXT, RUNTIME, Section, SystemPrompt,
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
/// 只给人看、不参与任何判断；换算全在 `local_fields`（秒那截这里不用）。
pub fn fmt_local(secs: i64) -> String {
    let (y, m, d, hh, mm, _ss) = local_fields(secs);
    format!("{y:04}-{m:02}-{d:02} {hh:02}:{mm:02}")
}

/// unix 秒 → **紧凑本地时间戳** `YYYYMMDD-HHMMSS`（会话目录名那段：`chat-20261031-103045_123456`）。
///
/// 与 [`fmt_local`] 同一份换算，只是不要分隔符、要带秒；时区不变时字典序等于时间序。
/// ⚠ 名字里的秒只用来「让人看得懂」：**唯一性靠后面那截微秒**，**排序与「最新会话」一律看
/// `session.jsonl` 的 mtime**（`session::latest_in`）—— 所以 DST 回拨 / 改时区导致的名字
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

/// `[tools]` 段：**装哪些工具**（`spec`）+ **同批是否并发**（`parallel`）+ **每工具默认参数**
/// （`defaults`）。
///
/// 两种拼法都认（语义等价）：
///
/// ```toml
/// tools = ["core", "task"]          # 数组简写：只给清单
/// ```
///
/// ```toml
/// [tools]
/// spec = ["core", "task"]
/// parallel = false
/// defaults = { bash = { _max_lines = 200 } }
/// ```
///
/// 保留键只有三个（`spec` / `parallel` / `defaults`），工具名都住在 `defaults` 下面 ——
/// 不会和保留键抢命名空间。**内存与落盘一律是表形态**：数组简写读进来也折成
/// `spec = [...]`（`to_toml()` / `render()` 写得回来的那一份）。
#[derive(Clone, Debug, Default)]
pub struct ToolsConfig {
    /// 装哪些工具（`--tools` 同语法，见 [`crate::tools::spec`]）。
    /// `None` = 没配（默认集 `read`/`edit`/`writ`/`bash`）；`Some([])` = 一个都不装。
    pub spec: Option<Vec<String>>,
    /// 同一批 `tool_calls` 是否并发。`None` = 没配 → 默认 `true`（见 [`Config::parallel_tools`]）。
    pub parallel: Option<bool>,
    /// 每工具的默认参数（= 老的 `[tools.<name>]`）：`_` 开头的私有键一律注入，其余要 schema 里
    /// 真有这个参数名才注入（见 `inject_arg_defaults`）。
    pub defaults: HashMap<String, toml::Table>,
}

impl ToolsConfig {
    /// `spec` 拼成 `--tools` 的口径（逗号串）。
    ///
    /// **空与不给是两回事**：`None`（没配）→ 不裁；`Some(vec![])` → `Some("")` = 一个都不装。
    pub fn spec_joined(&self) -> Option<String> {
        self.spec.as_ref().map(|tokens| tokens.join(","))
    }
}

/// 读数形态：`tools = [...]`（数组简写）或 `[tools] ...`（表）。
#[derive(Deserialize)]
#[serde(untagged)]
enum ToolsRaw {
    List(Vec<String>),
    Table(ToolsTable),
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ToolsTable {
    #[serde(deserialize_with = "de_tool_spec")]
    spec: Option<Vec<String>>,
    parallel: Option<bool>,
    defaults: HashMap<String, toml::Table>,
}

impl<'de> Deserialize<'de> for ToolsConfig {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(match ToolsRaw::deserialize(d)? {
            ToolsRaw::List(spec) => Self {
                spec: Some(normalize_spec(&spec)),
                ..Self::default()
            },
            ToolsRaw::Table(t) => Self {
                spec: t.spec,
                parallel: t.parallel,
                defaults: t.defaults,
            },
        })
    }
}

impl Serialize for ToolsConfig {
    /// 一律写**表形态**（`spec` / `parallel` / `defaults`）：数组简写读进来已经折进 `spec`，
    /// 落盘与子 agent 继承写的是同一份（形状只有一个）。
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap as _;
        let len = 1 + usize::from(self.spec.is_some()) + usize::from(!self.defaults.is_empty());
        let mut map = s.serialize_map(Some(len))?;
        if let Some(spec) = &self.spec {
            map.serialize_entry("spec", spec)?;
        }
        map.serialize_entry("parallel", &self.parallel.unwrap_or(true))?;
        if !self.defaults.is_empty() {
            map.serialize_entry("defaults", &self.defaults)?;
        }
        map.end()
    }
}

/// `tools.spec` 收两种写法：数组（`["core", "task"]`）或逗号串（`"core,task"`）。
fn de_tool_spec<'de, D>(d: D) -> Result<Option<Vec<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Raw {
        List(Vec<String>),
        Str(String),
    }
    Ok(Option::<Raw>::deserialize(d)?.map(|raw| match raw {
        Raw::List(tokens) => normalize_spec(&tokens),
        Raw::Str(text) => normalize_spec(&[text]),
    }))
}

/// token 清单归一：每个元素还能再按逗号拆（`["core,task"]` 与 `["core","task"]` 等价），
/// trim 后丢掉空 token。
fn normalize_spec(tokens: &[String]) -> Vec<String> {
    tokens
        .iter()
        .flat_map(|token| token.split(','))
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .map(str::to_string)
        .collect()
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
    /// 会话新敲的**真提问**（TUI 层的 `/` 命令不进，见 `App::submit`）。超了丢**最旧**的 —— 大一个数量级也无所谓（一条一条字符串），这个数只是防
    /// 「几万回合的会话全量塞进内存」。
    pub histsize: usize,
    /// 工具**跑着**的时候，正文（实时输出）默认展开吗？默认 `false`。
    ///
    /// `false` = 跑着也收成一行（**安静**，想看就点一下那一行）；`true` = 一跑起来就把输出
    /// 铺在消息流里。与 [`Self::lean`] **正交**：`live_output = true` + `lean = true` 是
    /// “跑时看得见、成功了收成一行”；`lean = false` 时这个旋钮没意义（本来就全展开）。
    ///
    /// 两个开关的分工：`lean` 管**结果**（成功要不要只留一行），`live_output` 管**过程**
    /// （跑的时候要不要看实时输出）。
    pub live_output: bool,
}

impl Default for TuiConfig {
    fn default() -> Self {
        Self {
            lean: true,
            live_output: false,
            clipboard: "auto".to_string(),
            histsize: 65_536,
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

/// 老配置搬家（`tools` 段）：
///   - 顶层 `parallel_tools` → `[tools] parallel`
///   - `[tools.<name>]`（每工具默认参数）→ `[tools] defaults.<name>`
///
/// 在**反序列化之前**改 raw TOML：`tools` 现在是「保留键 `spec` / `parallel` / `defaults`，
/// 工具名住在 `defaults` 下」的表 —— 老写法 `[tools.bash]` 落到 serde 那儿就是个谁也不
/// 认识的未知键（静默忽略），不搬就是把用户配的值丢掉。**新键优先**（两边都写就听新的）。
fn migrate_legacy_tools(raw: &mut toml::Table) {
    let old_parallel = raw.remove("parallel_tools");

    // `tools = ["core","task"]`（数组简写）先摊成表形态：接得住 `parallel`，也和下面同一条路
    if let Some(toml::Value::Array(spec)) = raw.get("tools").cloned() {
        let mut table = toml::map::Map::new();
        table.insert("spec".to_string(), toml::Value::Array(spec));
        raw.insert("tools".to_string(), toml::Value::Table(table));
    }
    if old_parallel.is_some() && raw.get("tools").is_none() {
        raw.insert(
            "tools".to_string(),
            toml::Value::Table(toml::map::Map::new()),
        );
    }
    // `tools` 写成了非表（`tools = 1`）：原样交回给反序列化去报错，别吞值
    if raw.get("tools").is_some_and(|v| !v.is_table()) {
        if let Some(value) = old_parallel {
            raw.insert("parallel_tools".to_string(), value);
        }
        return;
    }
    let Some(tools) = raw.get_mut("tools").and_then(|v| v.as_table_mut()) else {
        if let Some(value) = old_parallel {
            raw.insert("parallel_tools".to_string(), value);
        }
        return;
    };

    // ① 顶层 `parallel_tools` → `tools.parallel`
    if let Some(value) = old_parallel {
        if tools.contains_key("parallel") {
            crate::notice::warn(
                "配置里同时写了 `parallel_tools` 与 `[tools] parallel`：听后者（前者已废弃，请删掉）",
            );
        } else {
            tools.insert("parallel".to_string(), value);
            crate::notice::warn(
                "配置里的 `parallel_tools` 已搬到 `[tools] parallel`（这次仍按它生效；请改配置）",
            );
        }
    }

    // ② `[tools.<name>]` → `tools.defaults.<name>`
    const RESERVED: [&str; 3] = ["spec", "parallel", "defaults"];
    let legacy: Vec<String> = tools
        .keys()
        .filter(|key| !RESERVED.contains(&key.as_str()))
        .cloned()
        .collect();
    if legacy.is_empty() {
        return;
    }
    // `defaults` 写成了非表（`defaults = 1`）：同样交回给反序列化报错
    if tools.get("defaults").is_some_and(|v| !v.is_table()) {
        return;
    }
    let mut carried: Vec<(String, toml::Value)> = Vec::new();
    for name in legacy {
        if let Some(value) = tools.remove(&name) {
            carried.push((name, value));
        }
    }
    let Some(defaults) = tools
        .entry("defaults".to_string())
        .or_insert_with(|| toml::Value::Table(toml::map::Map::new()))
        .as_table_mut()
    else {
        return;
    };
    let mut moved: Vec<String> = Vec::new();
    for (name, value) in carried {
        if defaults.contains_key(&name) {
            // 两边都写了：听 `defaults` 里的（新写法）
            crate::notice::warn(format!(
                "`[tools.{name}]` 与 `tools.defaults.{name}` 都写了：听后者（老写法已废弃，请删掉）"
            ));
            continue;
        }
        if value.is_table() {
            defaults.insert(name.clone(), value);
            moved.push(name);
        } else {
            crate::notice::warn(format!(
                "`[tools.{name}]` 不是一张表：忽略（工具参数写成 `defaults.{name} = {{ … }}`）"
            ));
        }
    }
    if !moved.is_empty() {
        crate::notice::warn(format!(
            "配置里的 {} 已搬到 `[tools] defaults` 下（这次仍按它生效；请改配置）",
            moved
                .iter()
                .map(|name| format!("`[tools.{name}]`"))
                .collect::<Vec<_>>()
                .join(" / ")
        ));
    }
}

// ---------------------------------------------------------------- Config

/// How an interactive client submits another message during a turn.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FollowUpMode {
    #[default]
    Steer,
    Queue,
}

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
    pub follow_up: FollowUpMode,
    /// `[tools]` 段：装哪些工具（`spec`）+ 同批是否并行（`parallel`）+ 每工具默认参数（`defaults`）。
    pub tools: ToolsConfig,
    /// `[python]`：解释器（现在只有 `exec` 用它）。
    pub python: PythonConfig,
    pub tui: TuiConfig,
    /// `[files]`：Files API（图片 + 文档上传）的全部配置。
    pub files: FilesConfig,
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
            follow_up: FollowUpMode::default(),
            tools: ToolsConfig::default(),
            python: PythonConfig::default(),
            tui: TuiConfig::default(),
            files: FilesConfig::default(),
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
        let mut config = if storage.explicit_config_file(None).is_some() {
            let mut config = Self::load(None)?;
            config.storage = storage;
            config
        } else {
            Self::load_overlay(&storage)?
        };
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
            None => {
                let storage = Storage::from_env();
                match storage.explicit_config_file(None) {
                    Some(file) => match std::fs::metadata(&file) {
                        Ok(meta) if meta.is_file() => (file, storage),
                        Ok(_) => {
                            return Err(ConfigError::Io(
                                file,
                                "PIE_CONFIG_FILE 必须指向普通文件".to_string(),
                            ));
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                            return Err(ConfigError::Missing(file));
                        }
                        Err(e) => return Err(ConfigError::Io(file, e.to_string())),
                    },
                    None => return Self::load_overlay(&storage),
                }
            }
        };
        let mut config: Config = {
            let text = std::fs::read_to_string(&path)
                .map_err(|e| ConfigError::Io(path.clone(), e.to_string()))?;
            let mut raw: toml::Table = toml::from_str(&text)
                .map_err(|e| ConfigError::Parse(path.clone(), e.to_string()))?;
            // 老键先搬家（`files_api` / `files_ttl_days` → `[files]`；`parallel_tools` /
            // `[tools.<name>]` → `[tools]`），再反序列化：serde 会静默忽略未知顶层键，
            // 不搬就等于把用户配的值丢掉。
            migrate_legacy_files(&mut raw);
            migrate_legacy_tools(&mut raw);
            toml::Value::Table(raw)
                .try_into()
                .map_err(|e| ConfigError::Parse(path.clone(), e.to_string()))?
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
            // 老键先搬家（`files_api` / `files_ttl_days` → `[files]`；`parallel_tools` /
            // `[tools.<name>]` → `[tools]`），否则会被静默忽略
            migrate_legacy_files(&mut raw);
            migrate_legacy_tools(&mut raw);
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

    /// 工具默认参数（`[tools] defaults.<name>`）：`_` 开头的私有键一律注入，
    /// 其余要 schema 里真有这个参数名才注入（`inject_arg_defaults`）。
    /// 派生默认：`read` 的 `_max_image_bytes`（内联 32 MiB / Files API 64 MiB）。
    pub fn tool_defaults(&self) -> HashMap<String, toml::Table> {
        let mut out: HashMap<String, toml::Table> = self.tools.defaults.clone();
        // 图片字节上限：能上报件就是单图 64 MiB；否则只能内联（32 MiB）
        let image_cap = if self.files.api {
            FILES_API_IMAGE_MAX
        } else {
            INLINE_IMAGE_MAX
        };
        // `read` 的私有参数：用户在 `[tools] defaults.read` 里显式写了就听用户的 → 一律 `or_insert`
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
        // 用户在 `[tools] defaults.exec._python` 里显式写了就听用户的。
        if let Some(interpreter) = self.python_interpreter() {
            out.entry("exec".to_string())
                .or_default()
                .entry("_python".to_string())
                .or_insert(toml::Value::String(interpreter));
        }
        out
    }

    /// 同一批 `tool_calls` 是否并发：`[tools] parallel`，缺省 `true`（并发）。
    ///
    /// 老配置的顶层 `parallel_tools` 在加载时已经搬进来（`migrate_legacy_tools`）；
    /// SDK 的 `Pie::parallel_tools(..)` 是运行时覆盖，不经过它。
    pub fn parallel_tools(&self) -> bool {
        self.tools.parallel.unwrap_or(true)
    }

    /// 设同批是否并发（写回 `[tools] parallel`，`save()` 落盘的就是它）。
    pub fn set_parallel_tools(&mut self, on: bool) {
        self.tools.parallel = Some(on);
    }

    /// `[tools] defaults.bash._shells`：候选 shell 的名字（按优先级）。
    ///
    /// 就是 `bash` 工具吃的那个私有参数（`_shells`），这里给**不经工具调用**的消费者看：
    /// TUI 的 `!cmd` / `!!cmd` 也要用同一套候选（见 `tools::resolve_shells`）。
    /// `None` = 没配（用平台默认候选）。
    pub fn bash_shells(&self) -> Option<Vec<String>> {
        self.tools
            .defaults
            .get("bash")
            .and_then(|table| table.get("_shells"))
            .and_then(|value| value.as_array())
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_str().map(str::to_string))
                    .collect()
            })
    }

    /// 归一化后的思考深度：`none` → `None`（不发送 `reasoning_effort`）。
    pub fn normalized_reasoning_effort(&self) -> Option<&str> {
        normalize_reasoning_effort(&self.reasoning_effort)
    }

    /// 解释器解析：显式 `[python] interpreter` → `None`（= 各消费者自己的默认：`python3` / Windows `python`）。
    ///
    /// **不再预设 venv**（2026-12-09 改）：`pie setup` 不建 `envs/base`，环境由用户自己装
    /// （`pip install ipython` / 要跑 SDK 就 `pip install -e bindings/python`）。要指到某个
    /// venv 就在 `[python] interpreter` 或 `[tools] defaults.exec._python` 里写死。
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
    /// `Self::render`，落盘的正文就是它。
    #[allow(dead_code)]
    pub fn save(&self) -> Result<PathBuf, ConfigError> {
        // 没指定路径就按「`-c` > `PIE_CONFIG_FILE` > `<root>/config.toml`」现算（与 load 同一条）。
        let path = self
            .config_file
            .clone()
            .unwrap_or_else(|| self.storage.resolve_config_file(None));
        // 原子替换时保留用户指向共享配置的符号链接。
        let target = if path.is_symlink() {
            path.canonicalize()
                .map_err(|e| ConfigError::Io(path.clone(), e.to_string()))?
        } else {
            path.clone()
        };
        self.storage
            .write_file(&target, self.render().as_bytes())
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
        // `[tools]`：`spec`（没配就不写 = 默认集）/ `parallel` / `defaults`（空就不写，占版面）
        let mut tools = toml::map::Map::new();
        if let Some(spec) = &self.tools.spec {
            tools.insert(
                "spec".to_string(),
                V::Array(spec.iter().map(|t| V::String(t.clone())).collect()),
            );
        }
        tools.insert("parallel".to_string(), V::Boolean(self.parallel_tools()));
        if !self.tools.defaults.is_empty() {
            tools.insert(
                "defaults".to_string(),
                V::Table(
                    self.tools
                        .defaults
                        .iter()
                        .map(|(name, table)| (name.clone(), V::Table(table.clone())))
                        .collect(),
                ),
            );
        }
        put("tools", V::Table(tools));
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
        tui.insert("live_output".to_string(), V::Boolean(self.tui.live_output));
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

/// 配置文件里的键序（和 `to_toml()` 的字典序无关）：先连接身份，再行为，然后是几张表
///（`compaction` / `files` / `tui` / `python` / `tools`）。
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
        // 行内表：`compaction` 的两个子级（`tool` / `session`）与 `[tools]` 的 `defaults`
        //（= `{ bash = { _max_lines = 200 } }`）—— 分节写法要占好几行。
        let inline = matches!(key.as_str(), "tool" | "session" | "defaults");
        let item = if inline {
            config_inline_table(value)?
        } else {
            config_item(value)?
        };
        out.insert(key, item);
    }
    Some(toml_edit::Item::Table(out))
}

/// 一张表 → 行内表（`{ head = 30, tail = 50 }`）。里面再套表照样折（`tools.defaults` 就是
/// 两层：`{ bash = { _max_lines = 200 } }`）；`tool = false` 那种布尔值照旧当标量写。
fn config_inline_table(value: &toml::Value) -> Option<toml_edit::Item> {
    Some(toml_edit::Item::Value(inline_value(value)?))
}

/// [`config_inline_table`] 的值的那一半（自带递归：表 → 行内表）。
fn inline_value(value: &toml::Value) -> Option<toml_edit::Value> {
    let toml::Value::Table(table) = value else {
        return config_value(value);
    };
    let mut out = toml_edit::InlineTable::new();
    for (key, value) in table {
        out.insert(key, inline_value(value)?);
    }
    Some(toml_edit::Value::InlineTable(out))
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
mod tests {
    use super::*;

    #[test]
    fn workspace_load_honors_explicit_env_file() {
        let _g = ENV_LOCK.lock_ok();
        let old = std::env::var_os("PIE_CONFIG_FILE");
        let dir = std::env::temp_dir().join(format!("pie-load-for-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("override.toml");
        std::fs::write(&file, "model = 'override'").unwrap();
        set_env("PIE_CONFIG_FILE", &file);
        let result = Config::load_for(&dir);
        std::fs::remove_file(&file).unwrap();
        let missing = Config::load_for(&dir);
        match old {
            Some(v) => set_env("PIE_CONFIG_FILE", v),
            None => unset_env("PIE_CONFIG_FILE"),
        }
        let config = result.unwrap();
        assert_eq!(config.model, "override");
        assert_eq!(config.workspace.as_ref(), Some(&dir));
        assert!(matches!(missing, Err(ConfigError::Missing(p)) if p == file));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 覆盖式加载：**全局打底，作用域根赢**；嵌套表递归合并，数组整体替换。
    #[test]
    fn config_layers_overlay_global_then_scope() {
        let base = std::env::temp_dir().join(format!("pie-config-overlay-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let global = base.join("global");
        let scope = base.join("ws");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(&scope).unwrap();
        std::fs::write(
            global.join("config.toml"),
            "model = \"from-global\"\nmax_retries = 2\n\n[compaction]\nauto = true\nsoft_ratio = 0.7\n",
        )
        .unwrap();
        std::fs::write(
            scope.join("config.toml"),
            "max_retries = 9\n\n[compaction]\nauto = false\n",
        )
        .unwrap();

        let storage = Storage::at_split(&scope, &global);
        assert_eq!(
            storage.config_layers(),
            vec![global.join("config.toml"), scope.join("config.toml")],
            "低 → 高：全局在前"
        );

        let config = Config::load_overlay(&storage).expect("该加载出来");
        assert_eq!(config.model, "from-global", "没被覆盖的键沿用全局");
        assert_eq!(config.max_retries, 9, "后一层赢");
        let compaction = config.compaction.expect("compaction 该有");
        assert!(!compaction.auto, "嵌套表：作用域只写 auto，其余沿用全局");
        assert!(
            (compaction.soft_ratio - 0.7).abs() < 1e-9,
            "soft_ratio 该从全局来"
        );
        assert_eq!(
            config.config_file.as_deref(),
            Some(scope.join("config.toml").as_path()),
            "回写落点 = 最后一层"
        );

        // 只有全局那份时也能加载，且回写落点指向它
        std::fs::remove_file(scope.join("config.toml")).unwrap();
        let only_global = Config::load_overlay(&storage).expect("该加载出来");
        assert_eq!(only_global.max_retries, 2);
        assert_eq!(
            only_global.config_file.as_deref(),
            Some(global.join("config.toml").as_path())
        );

        // 一层都没有 → 全是默认值，落点是全局根（`pie setup` 会建它）
        std::fs::remove_file(global.join("config.toml")).unwrap();
        assert!(storage.config_layers().is_empty());
        let none = Config::load_overlay(&storage).expect("该加载出来");
        assert_eq!(
            none.config_file.as_deref(),
            Some(global.join("config.toml").as_path())
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// `[tools]` 的层叠合并：全局的 `defaults.bash` + 项目层面的 `defaults.read` 两者都在
    ///（`merge_tables` 递归合并表）；老写法 `[tools.<name>]` / `parallel_tools` 在**读文件**那条
    /// 路上就被搬进新位置（`load_overlay` → `from_layers`）。
    #[test]
    fn tools_defaults_merge_across_layers_and_legacy_keys_migrate_on_load() {
        let base = std::env::temp_dir().join(format!("pie-config-tools-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let global = base.join("global");
        let scope = base.join("ws");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(&scope).unwrap();
        std::fs::write(
            global.join("config.toml"),
            "parallel_tools = false\n\n[tools.bash]\n_max_lines = 7\n",
        )
        .unwrap();
        std::fs::write(
            scope.join("config.toml"),
            "[tools.defaults.read]\n_max_image_bytes = 321\n",
        )
        .unwrap();

        let config = Config::load_overlay(&Storage::at_split(&scope, &global)).expect("该加载出来");
        let defaults = config.tool_defaults();
        assert_eq!(
            defaults["bash"]["_max_lines"].as_integer(),
            Some(7),
            "全局那份（老写法）搬家后还在"
        );
        assert_eq!(
            defaults["read"]["_max_image_bytes"].as_integer(),
            Some(321),
            "作用域那份与全局那份合并，不是谁顶掉谁"
        );
        assert!(
            !config.parallel_tools(),
            "老 `parallel_tools` 在加载时被搬进 `[tools] parallel`"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// `to_table()` 是子 agent 继承父配置的底座：必须**能原样读回来**，
    /// 而且里面不能有 null（TOML 没有那个值 —— 这就是先过 JSON 剪 null 的原因）。
    #[test]
    fn config_round_trips_through_toml_for_child_inheritance() {
        let mut config = Config::default();
        config.model = "demo-1".to_string();
        config.memory = false;
        config.timeout_seconds = 600.0;
        config.max_retries = 3;
        config.compaction = Some(CompactionConfig::default());
        config
            .tools
            .defaults
            .insert("task".to_string(), toml::Table::new());

        let table = config.to_table().expect("该能转成 TOML");
        let text = toml::to_string(&toml::Value::Table(table.clone())).expect("该能写成文本");
        let back: Config = toml::from_str(&text).expect("该能读回来");

        assert_eq!(back.model, "demo-1");
        assert!(!back.memory);
        assert_eq!(back.timeout_seconds, 600.0);
        assert_eq!(back.max_retries, 3);
        assert!(back.compaction.is_some(), "Some 该原样写出去");
        assert!(back.tools.defaults.contains_key("task"));
        // 运行时字段不进文件（否则子进程会被父的存储路径带跑）
        assert!(!text.contains("config_file"), "{text}");
        assert!(!text.contains("system_prompt"), "{text}");
    }

    /// `fmt_local` 的日历换算钉住已知时刻：`TZ` 用 **POSIX 串**（`UTC0` / `CST-8`，不依赖 tzdata，
    /// 后者就是 UTC+8），并且**必须显式 `tzset()`**——glibc 的 `localtime_r` 不会自己重读 `TZ`。
    #[cfg(unix)]
    #[test]
    fn fmt_local_matches_known_instants() {
        // `libc` crate 只在 windows 那份里声明了 `tzset`（unix 那份没有）→ 自己声明
        unsafe extern "C" {
            fn tzset();
        }

        let _g = ENV_LOCK.lock_ok();
        let old = std::env::var_os("TZ");
        let set_tz = |tz: &str| {
            set_env("TZ", tz);
            // SAFETY: 只动 libc 的时区缓存；`ENV_LOCK` 保证没有别的用例同时读它
            unsafe { tzset() };
        };

        set_tz("UTC0");
        assert_eq!(fmt_local(0), "1970-01-01 00:00");
        assert_eq!(fmt_local(1_700_000_000), "2023-11-14 22:13");
        assert_eq!(fmt_local(-1), "1969-12-31 23:59"); // 负值（1970 前）也对
        set_tz("CST-8"); // POSIX 串里的符号与 `date +%z` 相反：`CST-8` = UTC+8
        assert_eq!(fmt_local(0), "1970-01-01 08:00");
        assert_eq!(fmt_local(1_700_000_000), "2023-11-15 06:13");

        match old {
            Some(v) => set_env("TZ", v),
            None => unset_env("TZ"),
        }
        unsafe { tzset() };
    }

    /// 会话目录名那段的时间戳（`YYYYMMDD-HHMMSS`）：跟 [`fmt_local`] 同一份换算，只是带秒、无分隔符。
    #[cfg(unix)]
    #[test]
    fn fmt_local_stamp_matches_known_instants() {
        unsafe extern "C" {
            fn tzset();
        }

        let _g = ENV_LOCK.lock_ok();
        let old = std::env::var_os("TZ");
        let set_tz = |tz: &str| {
            set_env("TZ", tz);
            // SAFETY: 只动 libc 的时区缓存；`ENV_LOCK` 保证没有别的用例同时读它
            unsafe { tzset() };
        };

        set_tz("UTC0");
        assert_eq!(fmt_local_stamp(0), "19700101-000000");
        assert_eq!(fmt_local_stamp(1_700_000_000), "20231114-221320"); // 与 fmt_local 的 :13 同一时刻，这里带秒
        assert_eq!(fmt_local_stamp(-1), "19691231-235959"); // 负值（1970 前）也对
        set_tz("CST-8"); // UTC+8
        assert_eq!(fmt_local_stamp(1_700_000_000), "20231115-061320");

        match old {
            Some(v) => set_env("TZ", v),
            None => unset_env("TZ"),
        }
        unsafe { tzset() };
    }

    #[test]
    fn parse_reserved_tokens_variants() {
        assert_eq!(parse_reserved_tokens("auto").unwrap(), None);
        assert_eq!(parse_reserved_tokens("").unwrap(), None);
        assert_eq!(parse_reserved_tokens("0").unwrap(), None);
        assert_eq!(parse_reserved_tokens("64k").unwrap(), Some(64_000));
        assert_eq!(parse_reserved_tokens("384K").unwrap(), Some(384_000));
        assert_eq!(parse_reserved_tokens("65536").unwrap(), Some(65_536));
        assert!(parse_reserved_tokens("abc").is_err());
    }

    #[test]
    fn reasoning_levels_derive_from_thinking_levels() {
        // `/thinking` 的候选从**唯一那张表**（`-t` 的合法值）派生：四档配置口径，别名不列
        let levels: Vec<&str> = reasoning_levels().collect();
        assert_eq!(levels, ["none", "low", "high", "max"]);
        assert!(levels.iter().all(|lv| THINKING_LEVELS.contains(lv)));
        // `off` 只是人写法，`minimal` / `medium` / `xhigh` 是服务端兼容名：都收、都原样透传，
        // 但不进 `/thinking` 候选
        for alias in ["off", "minimal", "medium", "xhigh"] {
            assert!(THINKING_LEVELS.contains(&alias), "{alias} 要能被 -t 收下");
            assert!(!levels.contains(&alias), "{alias} 不该进候选");
        }
    }

    /// `context_window` 认 `auto` / 简写；生效值按「服务端 > 配置 > 默认」；
    /// `reserved_tokens` 被服务端 `max_output_tokens` 夹住（夹了才不会每请求 400）。
    #[test]
    fn context_window_auto_and_reserved_clamp() {
        // 缺键 → 沿用默认（不是 auto）：老配置行为不变
        let c: Config = toml::from_str("model = \"m\"\n").unwrap();
        assert_eq!(c.context_window, Some(DEFAULT_CONTEXT_WINDOW));
        assert_eq!(c.effective_context_window(), DEFAULT_CONTEXT_WINDOW);

        // `"auto"` / `0` → 问服务端；问不到用内置默认
        for raw in ["context_window = \"auto\"", "context_window = 0"] {
            let c: Config = toml::from_str(raw).unwrap();
            assert_eq!(c.context_window, None, "{raw}");
            assert_eq!(c.effective_context_window(), DEFAULT_CONTEXT_WINDOW);
        }
        // 简写
        let c: Config = toml::from_str("context_window = \"512k\"").unwrap();
        assert_eq!(c.context_window, Some(512_000));
        // 服务端解析到就优先（哪怕配置写了数字）
        let mut c: Config = toml::from_str("context_window = \"512k\"").unwrap();
        c.resolved_context_window = Some(2_000_000);
        assert_eq!(c.effective_context_window(), 2_000_000);

        // reserved_tokens 被服务端上限夹住（它就是要发的 max_tokens）
        let mut c = Config::default(); // 128_000
        c.resolved_max_output = Some(64_000);
        assert_eq!(c.effective_reserved_tokens(), Some(64_000));
        assert_eq!(c.context_budget(), DEFAULT_CONTEXT_WINDOW - 64_000);
        // 没超就不动
        c.resolved_max_output = Some(393_216);
        assert_eq!(c.effective_reserved_tokens(), Some(128_000));

        // 落盘：`None` 写成 `"auto"`（与 reserved_tokens 同一条约定）
        let auto: Config = toml::from_str("context_window = \"auto\"").unwrap();
        assert_eq!(auto.to_toml()["context_window"].as_str(), Some("auto"));
        let num: Config = Config::default();
        assert_eq!(
            num.to_toml()["context_window"].as_integer(),
            Some(1_048_576)
        );
    }

    #[test]
    fn budget_and_limits() {
        let config = Config::default();
        assert_eq!(
            config.context_budget(),
            config.effective_context_window() - 128_000
        );
        assert_eq!(
            config.soft_limit(),
            (config.context_budget() as f64 * 0.8) as usize
        );
    }

    #[test]
    fn real_config_toml_loads() {
        // 用户现有的 config.toml 形状必须能读进来
        let text = r#"
model = "deepseek-flash"
base_url = "https://api.deepseek.com/"
api_key = "sk-x"
reasoning_effort = "high"
reserved_tokens = 128000
context_window = 1048576
timeout_seconds = 60.0
max_retries = 5
parallel_tools = true

[compaction]
turn = true
soft_ratio = 0.8

[compaction.tool]
head = 30
tail = 50

[compaction.session]
head = 3
tail = 5

[tui]
lean = true
"#;
        let config: Config = toml::from_str(text).unwrap();
        assert_eq!(config.model, "deepseek-flash");
        assert_eq!(config.reserved_tokens, Some(128_000));
        let comp = config.compaction.unwrap();
        assert_eq!(comp.tool.unwrap().head, 30);
        assert_eq!(comp.session.unwrap().tail, 5);
        assert!(comp.turn);
        assert!(config.tui.lean);
        // `[tui] histsize` 没写 → 65536（老配置文件不带这个键也不能突然没历史）
        assert_eq!(config.tui.histsize, 65_536);
        // `[tui] live_output` 没写 → false（安静是默认：实时输出点开才看）
        assert!(!config.tui.live_output);
    }

    /// `[tui] live_output`：跑着的工具行要不要默认展开实时输出；默认真 false 且**写进**生成的配置。
    #[test]
    fn tui_live_output_is_configurable_and_rendered() {
        assert!(!Config::default().tui.live_output, "默认安静");
        assert!(
            Config::default().render().contains("live_output = false"),
            "默认值也要写出来（否则没人知道有这个键）：{}",
            Config::default().render()
        );
        let c: Config = toml::from_str("[tui]\nlive_output = true\n").unwrap();
        assert!(c.tui.live_output);
        assert!(c.render().contains("live_output = true"), "{}", c.render());
    }

    /// `[tui] histsize`：显式给了就听它（`0` = 不留历史），并且能原样写回文件。
    #[test]
    fn tui_histsize_is_configurable_and_rendered() {
        let c: Config = toml::from_str("[tui]\nhistsize = 20\n").unwrap();
        assert_eq!(c.tui.histsize, 20);
        let text = c.render();
        assert!(text.contains("histsize = 20"), "{text}");
        // 默认值也要出现在生成的配置里（否则用户不知道有这个键）
        assert!(
            Config::default().render().contains("histsize = 65536"),
            "{}",
            Config::default().render()
        );
    }

    /// `[files]` 段：三档 purpose 的字符串形状，以及没写的键取什么默认值。
    #[test]
    fn files_section_parses_purposes_and_defaults() {
        let c: Config = toml::from_str("[files]\npurpose = \"rich_layout_recognition\"\n").unwrap();
        assert_eq!(c.files.purpose, DocPurpose::Rich);
        assert_eq!(c.files.purpose.as_str(), "rich_layout_recognition");
        assert!(!c.files.api, "默认不开 Files API");
        assert_eq!(c.files.ttl_days, 30);
        assert_eq!(c.files.image_ttl(), 30, "image_ttl_days 缺省跟 ttl_days");
        assert!(c.files.image_fallback, "关着上传时图片照样内联给模型");

        let off: Config =
            toml::from_str("[files]\npurpose = \"off\"\nimage_ttl_days = 7\n").unwrap();
        assert_eq!(off.files.purpose, DocPurpose::Off);
        assert_eq!(off.files.image_ttl(), 7, "图片单独的有效期");
        assert_eq!(off.files.ttl_days, 30, "文档那边不受影响");
    }

    /// 老配置（顶层 `files_api` / `files_ttl_days`）搬家到 `[files]`；`[files]` 里显式写了就听新的。
    #[test]
    fn legacy_files_keys_migrate_into_the_files_section() {
        let mut raw: toml::Table =
            toml::from_str("files_api = false\nfiles_ttl_days = 7\n").unwrap();
        migrate_legacy_files(&mut raw);
        let c: Config = toml::Value::Table(raw).try_into().unwrap();
        assert!(!c.files.api);
        assert_eq!(c.files.ttl_days, 7);

        let mut raw: toml::Table =
            toml::from_str("files_api = false\n[files]\napi = true\n").unwrap();
        migrate_legacy_files(&mut raw);
        let c: Config = toml::Value::Table(raw).try_into().unwrap();
        assert!(c.files.api, "新键优先");

        // 一个老键都没写 → 什么都不动
        let mut raw: toml::Table = toml::from_str("model = \"x\"\n").unwrap();
        migrate_legacy_files(&mut raw);
        assert!(!raw.contains_key("files"), "{raw:?}");
    }

    /// `[tools]` 段：数组简写 / 表形态 / 逗号串三种写法都收，语义同一条；
    /// 不写 = 默认集（`None`），`[]` = 一个都不装（`Some("")`）。
    #[test]
    fn tools_section_takes_a_list_or_a_table() {
        // ① 数组简写：只给清单
        let list: Config = toml::from_str("tools = [\"core\", \"task\"]\n").unwrap();
        assert_eq!(list.tools.spec_joined().as_deref(), Some("core,task"));
        assert!(list.tools.defaults.is_empty());
        assert!(list.parallel_tools(), "`parallel` 没写 = 默认并发");

        // ② 表形态：清单 + 开关 + 每工具默认参数
        let table: Config = toml::from_str(
            r#"
[tools]
spec = ["core", "task"]
parallel = false

[tools.defaults.bash]
_max_lines = 200
"#,
        )
        .unwrap();
        assert_eq!(table.tools.spec_joined().as_deref(), Some("core,task"));
        assert!(!table.parallel_tools());
        assert_eq!(
            table.tool_defaults()["bash"]["_max_lines"].as_integer(),
            Some(200)
        );

        // ③ `spec` 写逗号串也行（数组的等价写法，token 顺手 trim）
        let joined: Config = toml::from_str("[tools]\nspec = \"core, task\"\n").unwrap();
        assert_eq!(joined.tools.spec_joined().as_deref(), Some("core,task"));

        // ④ 不写 = 默认集；`[]` = 一个都不装（与 `--tools ""` 同一条路）
        assert_eq!(Config::default().tools.spec, None);
        assert_eq!(Config::default().tools.spec_joined(), None);
        let none: Config = toml::from_str("tools = []\n").unwrap();
        assert_eq!(none.tools.spec_joined().as_deref(), Some(""));
    }

    /// 老配置搬家：`[tools.<name>]` → `tools.defaults.<name>`、顶层 `parallel_tools` →
    /// `[tools] parallel`；**新键优先**（两边都写就听新的）。
    #[test]
    fn legacy_tools_fold_into_the_tools_section() {
        let mut raw: toml::Table =
            toml::from_str("parallel_tools = false\n\n[tools.bash]\n_max_lines = 7\n").unwrap();
        migrate_legacy_tools(&mut raw);
        let c: Config = toml::Value::Table(raw).try_into().unwrap();
        assert!(
            !c.parallel_tools(),
            "顶层 `parallel_tools` 要搬进 `[tools] parallel`"
        );
        assert_eq!(
            c.tool_defaults()["bash"]["_max_lines"].as_integer(),
            Some(7),
            "`[tools.bash]` 要搬进 `tools.defaults.bash`"
        );

        // 新写法优先：`[tools] parallel` / `tools.defaults.bash` 都在时听新的
        let mut raw: toml::Table = toml::from_str(
            "parallel_tools = false\n\n[tools]\nparallel = true\n\n[tools.bash]\n_max_lines = 7\n\n[tools.defaults.bash]\n_max_lines = 9\n",
        )
        .unwrap();
        migrate_legacy_tools(&mut raw);
        let c: Config = toml::Value::Table(raw).try_into().unwrap();
        assert!(c.parallel_tools(), "新键 `[tools] parallel` 优先");
        assert_eq!(
            c.tool_defaults()["bash"]["_max_lines"].as_integer(),
            Some(9)
        );

        // 数组简写 + 老的 `parallel_tools`：简写得先摊成表形态才接得住 `parallel`
        let mut raw: toml::Table =
            toml::from_str("tools = [\"core\"]\nparallel_tools = false\n").unwrap();
        migrate_legacy_tools(&mut raw);
        let c: Config = toml::Value::Table(raw).try_into().unwrap();
        assert_eq!(c.tools.spec_joined().as_deref(), Some("core"));
        assert!(!c.parallel_tools());

        // 一个老键都没写 → 什么都不动
        let mut raw: toml::Table = toml::from_str("model = \"x\"\n").unwrap();
        migrate_legacy_tools(&mut raw);
        assert!(!raw.contains_key("tools"), "{raw:?}");
    }

    /// `[tools] defaults.bash._shells`（候选 shell 名）——`bash_shells()` 把它给不经工具调用的
    /// 消费者（TUI 的 `!cmd`）看，与 `bash` 工具吃的那个私有参数是同一个键。
    #[test]
    fn bash_shells_come_from_tools_defaults() {
        let c: Config =
            toml::from_str("[tools]\ndefaults = { bash = { _shells = [\"pwsh\", \"cmd\"] } }\n")
                .unwrap();
        assert_eq!(
            c.bash_shells().as_deref(),
            Some(&["pwsh".to_string(), "cmd".to_string()][..])
        );
        assert_eq!(
            Config::default().bash_shells(),
            None,
            "没配 = 用平台默认候选"
        );
    }

    /// `[tools]` 落盘：`defaults` 折成**行内表**（一行），`spec` 写数组；读回来还是同一份。
    #[test]
    fn tools_defaults_render_inline_and_round_trip() {
        let c: Config = toml::from_str(
            "[tools]\nspec = [\"core\", \"task\"]\nparallel = false\n\n[tools.defaults.bash]\n_max_lines = 200\n\n[tools.defaults.read]\n_max_image_bytes = 123\n",
        )
        .unwrap();
        let text = c.render();
        assert!(
            text.contains(
                "defaults = { bash = { _max_lines = 200 }, read = { _max_image_bytes = 123 } }"
            ),
            "defaults 该是一行行内表：\n{text}"
        );
        assert!(text.contains("spec = [\"core\", \"task\"]"), "\n{text}");
        assert!(text.contains("parallel = false"), "\n{text}");
        assert!(!text.contains("[tools.defaults"), "别摊成分节：\n{text}");

        // 用户写了的键优先：`read` 的派生素默认不该把它盖掉
        assert_eq!(
            c.tool_defaults()["read"]["_max_image_bytes"].as_integer(),
            Some(123)
        );

        let back: Config = toml::from_str(&text).expect("默认配置要能读回");
        assert_eq!(back.tools.spec, c.tools.spec);
        assert_eq!(back.parallel_tools(), c.parallel_tools());
        assert_eq!(back.tools.defaults, c.tools.defaults);
        assert_eq!(back.to_toml(), c.to_toml(), "排版不能改语义：\n{text}");
    }

    /// `files/` 副本的扩展名白名单：认不出的落 `.bin`。    ///
    /// 扩展名会拼进文件名（用户数据），而它来自源文件名 / 模型的 `read` 路径 —— 不能让它把
    /// 任意字符串写进 `files/` 下。
    #[test]
    fn safe_ext_whitelists_and_falls_back() {
        assert_eq!(safe_ext(".pdf"), ".pdf");
        assert_eq!(safe_ext(".PDF"), ".pdf", "大小写归一");
        assert_eq!(safe_ext(""), ".bin");
        assert_eq!(safe_ext("../x"), ".bin");
        assert_eq!(safe_ext(".bin"), ".bin");
        assert_eq!(safe_ext(".png"), ".png");
    }

    /// 文档档位与 MIME 只看扩展名（`read` 与 `pie files upload` 共用这两张表）。
    #[test]
    fn doc_kind_and_mime_come_from_the_extension() {
        for ext in [".pdf", ".doc", ".docx", ".ppt", ".pptx"] {
            assert_eq!(doc_kind(ext), Some(DocKind::Parsed), "{ext}");
        }
        for ext in [".xls", ".xlsx", ".epub", ".mobi"] {
            assert_eq!(doc_kind(ext), Some(DocKind::Data), "{ext}");
        }
        // 纯文本不走这条（`read` 直接读全文更好）+ 图片不是文档
        for ext in [".txt", ".md", ".csv", ".json", ".png", ""] {
            assert_eq!(doc_kind(ext), None, "{ext}");
        }
        assert_eq!(mime_of_ext(".pdf"), Some("application/pdf"));
        assert_eq!(mime_of_ext(".epub"), Some("application/epub+zip"));
        assert_eq!(mime_of_ext(".png"), Some("image/png"));
        assert_eq!(mime_of_ext(".bin"), None, "猜不出就让调用方要 --mime");
        assert!(is_image_ext(".jpg") && !is_image_ext(".pdf"));
    }

    /// `read` 的私有参数：`_files_api` 看「配置开关 × 模型白名单」，文档那三样跟着 `[files]` 走。
    #[test]
    fn tool_defaults_carry_files_switches_for_read() {
        let mut c = Config::default();
        assert_eq!(c.model, "deepseek-flash", "默认模型认 file 块");
        let read = c.tool_defaults().remove("read").unwrap();
        assert_eq!(read["_files_api"].as_bool(), Some(false), "默认不上传");
        assert_eq!(read["_document_purpose"].as_str(), Some("text_recognition"));
        assert_eq!(
            read["_max_document_bytes"].as_integer(),
            Some(100 * 1024 * 1024)
        );
        assert_eq!(read["_max_data_bytes"].as_integer(), Some(32 * 1024 * 1024));

        // `purpose = off` → `read` 据此不投递文档
        c.files.purpose = DocPurpose::Off;
        let read = c.tool_defaults().remove("read").unwrap();
        assert_eq!(read["_document_purpose"].as_str(), Some("off"));

        // 打开 api → 图能上报件，上限抬到 64 MiB
        c.files.api = true;
        let read = c.tool_defaults().remove("read").unwrap();
        assert_eq!(read["_files_api"].as_bool(), Some(true));
        assert_eq!(
            read["_max_image_bytes"].as_integer(),
            Some(64 * 1024 * 1024)
        );
    }

    /// 解释器解析：显式 `[python] interpreter` > `envs/base`（**存在才算**）> `None`。
    /// 后者是「`pie setup` 建了环境，`exec` 自动就用它」的那条线。
    #[test]
    fn python_interpreter_resolution_prefers_explicit_then_base_env() {
        let config: Config = toml::from_str("[python]\ninterpreter = \"/x/python3\"").unwrap();
        assert_eq!(config.python.interpreter.as_deref(), Some("/x/python3"));

        // 旧配置里的插件键（`[python] tools` / `[python] plugins`）已退役：**不报错**，ignored 掉
        let legacy: Config = toml::from_str("[python]\ntools = [\"a.py\"]").unwrap();
        assert_eq!(legacy.python.interpreter, None, "未知键不该把配置搞崩");
    }

    #[test]
    fn python_interpreter_prefers_explicit_then_base_env() {
        let dir = std::env::temp_dir().join(format!("pie-pyenv-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let storage = Storage::at(&dir);
        let mut config = Config {
            storage: storage.clone(),
            ..Config::default()
        };

        // 环境还没建 → None（各消费者退到自己的 `python3` / Windows `python`），
        // 也就没有什么 `_python` 默认值好注入
        let repl_python = |config: &Config| {
            config
                .tool_defaults()
                .get("exec")
                .and_then(|t| t.get("_python"))
                .and_then(|v| v.as_str())
                .map(str::to_string)
        };
        assert_eq!(config.python_interpreter(), None);
        assert_eq!(repl_python(&config), None);

        // **不再预设 venv**（2026-12-09）：`envs/base` 存在也不算数 —— 只有显式配置才给 `_python`

        // 显式配置最高优先
        config.python.interpreter = Some("~/my/python".to_string());
        assert_eq!(config.python_interpreter().as_deref(), Some("~/my/python"));
        assert_eq!(repl_python(&config), Some("~/my/python".to_string()));

        // 工具级 `_python` 仍然最高（用户显式写的那层）
        let mut table = toml::Table::new();
        table.insert("_python".to_string(), toml::Value::String("python3".into()));
        config.tools.defaults.insert("exec".to_string(), table);
        assert_eq!(repl_python(&config), Some("python3".to_string()));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `save` → `load` 往返：TOML 没有 null，`reserved_tokens = None` 要写成 `"auto"` 再读回 None；
    /// `compaction` 是 `false` / 表（子级关掉写成 `tool = false`）。
    #[test]
    fn config_round_trips_through_toml() {
        let dir = std::env::temp_dir().join(format!("pie-config-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");

        let config = Config {
            model: "deepseek-v4-pro".into(),
            reserved_tokens: None, // → "auto"
            context_window: Some(12_345),
            compaction: Some(CompactionConfig {
                tool: None, // → tool = false
                ..Default::default()
            }),
            config_file: Some(path.clone()),
            ..Default::default()
        };
        config.save().expect("save");

        let back = Config::load(Some(&path)).expect("load");
        assert_eq!(back.model, "deepseek-v4-pro");
        assert_eq!(back.reserved_tokens, None, "\"auto\" 要读回 None");
        assert_eq!(back.context_window, Some(12_345));
        let comp = back.compaction.as_ref().expect("compaction");
        assert!(comp.tool.is_none(), "tool = false 读回 None（该级关闭）");
        assert!(comp.session.is_some(), "session 没关就还是表");
        assert_eq!(back.max_retries, config.max_retries);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 以前 `to_toml()` 漏了两项（`[compaction.tool] keep_last_steps` / `project_root_markers`）：
    /// 配置文件里写了也白写 —— 一次 `save()` 就洗回默认值。这条把它们钉住。
    #[test]
    fn save_keeps_tool_window_and_project_root_markers() {
        let dir = std::env::temp_dir().join(format!("pie-config-keep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");

        let config = Config {
            compaction: Some(CompactionConfig {
                tool: Some(ToolCompaction {
                    head: 10,
                    tail: 20,
                    keep_last_steps: 3,
                }),
                ..Default::default()
            }),
            project_root_markers: vec![".git".into(), "Cargo.toml".into()],
            config_file: Some(path.clone()),
            ..Default::default()
        };
        config.save().expect("save");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
            let alias = dir.join("alias.toml");
            std::os::unix::fs::symlink(&path, &alias).unwrap();
            let mut via_link = config.clone();
            via_link.config_file = Some(alias.clone());
            via_link.save().unwrap();
            assert!(alias.is_symlink());
        }

        let back = Config::load(Some(&path)).expect("load");
        let tool = back
            .compaction
            .clone()
            .expect("compaction")
            .tool
            .expect("tool");
        assert_eq!(
            (tool.head, tool.tail, tool.keep_last_steps),
            (10, 20, 3),
            "保护窗口得活过落盘"
        );
        assert_eq!(back.project_root_markers, [".git", "Cargo.toml"]);

        // 空数组是个**有意义的**值（= 不自动找项目根），不能被当成「没写」盖回默认
        let mut config = back;
        config.project_root_markers.clear();
        config.save().expect("save");
        assert!(
            Config::load(Some(&path))
                .expect("load")
                .project_root_markers
                .is_empty(),
            "`[]` 得活过落盘"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 默认配置落盘的**形状**：值是默认值（与 `to_toml()` 对拍，漂移靠这一条守），
    /// 排版是给人看的（键序 / 行内表 / 空的不落地）。
    #[test]
    fn default_config_file_is_compact_and_round_trips() {
        let config = Config::default();
        let text = config.render();

        // ① 空 `api_key` 不落地，但文件里得说清楚它去哪儿了（开头注释里那个反例不算）
        assert!(
            !text.lines().any(|line| line.starts_with("api_key =")),
            "空 key 不该写进去：\n{text}"
        );
        assert!(text.contains("OPENAI_API_KEY"), "得讲明兜底：\n{text}");
        // ② 压缩**默认关** → 就一行 `compaction = false`；打开后两个子级折成行内表
        // （分节写法要 8 行）。`keep_last_steps` 与 `project_root_markers` 以前根本写不下来，一并钉住
        assert!(text.contains("\ncompaction = false"), "\n{text}");
        assert!(!text.contains("[compaction"), "\n{text}");
        let opened = Config {
            compaction: Some(CompactionConfig::default()),
            ..Config::default()
        };
        let on = opened.render();
        assert!(
            on.contains("tool = { head = 30, keep_last_steps = 7, tail = 50 }"),
            "\n{on}"
        );
        assert!(on.contains("session = { head = 3, tail = 5 }"), "\n{on}");
        assert!(!on.contains("[compaction.tool]"), "\n{on}");
        assert!(
            text.contains("project_root_markers = [\".git\"]"),
            "\n{text}"
        );
        // ③ 空表不占版面；键序是「身份 → 行为 → 四张表」，不是字典序
        assert!(!text.contains("[python]"), "\n{text}");
        // `[tools]` 一定有（`parallel` 是总写出来的默认值），但空的 `spec` / `defaults` 不占版面
        assert!(text.contains("[tools]\nparallel = true"), "\n{text}");
        assert!(!text.contains("defaults"), "空 defaults 不该落盘：\n{text}");
        assert!(!text.contains("spec"), "没配 spec 就不写：\n{text}");
        let at = |key: &str| text.find(&format!("\n{key} =")).unwrap_or(usize::MAX);
        assert!(at("model") < at("base_url"), "\n{text}");
        assert!(at("base_url") < at("reasoning_effort"), "\n{text}");

        // ④ 读回来必须还是默认值：排版不能改语义
        let back: Config = toml::from_str(&text).expect("默认配置要能读回");
        assert_eq!(
            back.to_toml(),
            config.to_toml(),
            "文件里的值必须与 `Config::default()` 逐字段一致：\n{text}"
        );
    }

    /// `Config::load(Some(p))` 的两种形态：**目录**（数据根 = 那个目录）与**文件**
    /// （数据根照环境算）；以及「显式给了却不存在」必须报错，不许静默退化成默认值。
    #[test]
    fn load_accepts_dir_or_file_and_never_silently_defaults() {
        let _g = ENV_LOCK.lock_ok();
        let saved_pie = std::env::var_os("PIE_HOME");
        let root = std::env::temp_dir().join(format!("pie-load-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let proj = root.join("proj");
        std::fs::create_dir_all(&proj).unwrap();

        // ① 目录模式：`<dir>/config.toml` 有 → 数据根 = dir
        std::fs::write(proj.join("config.toml"), "model = \"from-dir\"\n").unwrap();
        let config = Config::load(Some(&proj)).expect("目录模式");
        assert_eq!(config.model, "from-dir");
        assert_eq!(config.storage.root, proj, "数据根 = 那个目录");
        assert_eq!(
            config.config_file.as_deref(),
            Some(proj.join("config.toml").as_path())
        );

        // ② 目录下没 config.toml → Missing（不静默用默认值）
        let empty = root.join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        match Config::load(Some(&empty)) {
            Err(ConfigError::Missing(p)) => assert_eq!(p, empty.join("config.toml")),
            other => panic!("应当 Missing，实际：{other:?}"),
        }

        // ③ 文件模式：数据根仍由环境决定（这里用 `PIE_HOME` 明确钉住）
        let file = root.join("custom.toml");
        std::fs::write(&file, "model = \"from-file\"\n").unwrap();
        set_env("PIE_HOME", root.join("home"));
        let config = Config::load(Some(&file)).expect("文件模式");
        assert_eq!(config.model, "from-file");
        assert_eq!(config.storage.root, root.join("home"), "文件模式不动数据根");

        // ④ 文件不存在 → Missing（“路径敲错”必须说出来）
        match Config::load(Some(&root.join("nope.toml"))) {
            Err(ConfigError::Missing(p)) => assert!(p.ends_with("nope.toml")),
            other => panic!("应当 Missing，实际：{other:?}"),
        }

        // ⑤ 路径连都不存在 → 也是 Missing（同一条“路径写错了”的路）
        assert!(matches!(
            Config::load(Some(&root.join("ghost"))),
            Err(ConfigError::Missing(_))
        ));

        match saved_pie {
            Some(v) => set_env("PIE_HOME", v),
            None => unset_env("PIE_HOME"),
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// **环境变量优先**：`OPENAI_API_KEY` / `OPENAI_BASE_URL` 设了就用它（盖掉配置文件里的值）；
    /// 没设（空串 / 全空白 = 没设）才用文件里的。
    #[test]
    fn env_wins_over_config_file() {
        let _g = ENV_LOCK.lock_ok();
        let dir = std::env::temp_dir().join(format!("pie-env-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(
            &path,
            "base_url = \"https://file.example/\"\napi_key = \"sk-file\"\n",
        )
        .unwrap();

        let prev_key = std::env::var("OPENAI_API_KEY").ok();
        let prev_url = std::env::var("OPENAI_BASE_URL").ok();

        // 环境变量设了就**盖掉**配置文件里的值
        set_env("OPENAI_API_KEY", "sk-env");
        set_env("OPENAI_BASE_URL", "https://env.example/v1");
        let config = Config::load(Some(&path)).expect("load");
        assert_eq!(config.api_key, "sk-env", "环境变量优先");
        assert_eq!(config.base_url, "https://env.example/v1", "环境变量优先");
        assert_eq!(config.config_file.as_deref(), Some(path.as_path()));

        // 环境变量是空串 / 全空白 = 没设 → 用配置文件里的值
        std::fs::write(
            &path,
            "api_key = \"sk-file\"\nbase_url = \"https://file.example/\"\n",
        )
        .unwrap();
        set_env("OPENAI_API_KEY", "   ");
        set_env("OPENAI_BASE_URL", "");
        let config = Config::load(Some(&path)).expect("load");
        assert_eq!(config.api_key, "sk-file", "环境变量没设时用文件里的");
        assert_eq!(config.base_url, "https://file.example/");

        // 两处都没给 → 默认值
        let bare = dir.join("bare.toml");
        std::fs::write(&bare, "model = \"m\"\n").unwrap();
        let config = Config::load(Some(&bare)).expect("load");
        assert_eq!(config.api_key, "", "没 key 就是空串");
        assert_eq!(config.base_url, Config::default().base_url);

        match prev_key {
            Some(v) => set_env("OPENAI_API_KEY", v),
            None => unset_env("OPENAI_API_KEY"),
        }
        match prev_url {
            Some(v) => set_env("OPENAI_BASE_URL", v),
            None => unset_env("OPENAI_BASE_URL"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compaction_can_be_disabled() {
        let config: Config = toml::from_str("compaction = false").unwrap();
        assert!(config.compaction.is_none());
        let config: Config =
            toml::from_str("[compaction]\ntool = false\nturn = false\nsession = false").unwrap();
        let c = config.compaction.unwrap();
        assert!(c.tool.is_none() && !c.turn && c.session.is_none());
    }

    /// `tool = true` / `session = true`（只写布尔、不给参数）= **开启用默认值**。
    #[test]
    fn level_boolean_true_means_enabled_with_defaults() {
        let config: Config = toml::from_str("[compaction]\ntool = true\nsession = true").unwrap();
        let c = config.compaction.unwrap();
        assert_eq!(c.tool.unwrap().head, 30, "默认 head");
        assert_eq!(c.session.unwrap().tail, 5, "默认 tail");
    }
}
