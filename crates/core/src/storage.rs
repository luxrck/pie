//! 管理数据根、项目根查找、文件布局、内容寻址与原子写入。
//!
//! [`crate::Pie`] 和 [`crate::Ctx`] 持有相同的数据根。配置解析由 [`crate::config`] 负责。

use std::path::{Path, PathBuf};

use crate::config::{Config, ConfigError};
use sha2::{Digest, Sha256};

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

// ---------------------------------------------------------------- 路径

/// 提示词文件名（位置不再可配）。
pub const SYSTEM_FILE: &str = "SYSTEM.md";
pub const AGENTS_FILE: &str = "AGENTS.md";
/// `AGENTS.md` 的候选名（顺序即优先级，照 pi）：一个目录只取命中第一份。
pub const AGENTS_CANDIDATES: [&str; 5] = [
    "AGENTS.override.md",
    "AGENTS.md",
    "AGENTS.MD",
    "CLAUDE.md",
    "CLAUDE.MD",
];
pub const MEMORY_FILE: &str = "MEMORY.md";

/// 家目录：HOME → USERPROFILE → 当前目录。
pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// 展开路径开头的 `~` / `~/…` → `$HOME`（其余原样）。
///
/// `Command::new` / `PathBuf` 都不认 `~`，而配置里写 `~/.pie/plugins` 是最自然的写法 ——
/// `exec` 的解释器路径与 `[python]` 段都走这里（**不是 shell，不做变量展开**）。
pub fn expand_tilde(path: &str) -> String {
    if path == "~" || path.starts_with("~/") {
        return format!("{}{}", home_dir().to_string_lossy(), &path[1..]);
    }
    path.to_string()
}

#[cfg(test)]
pub use crate::test_env::{ENV_LOCK, set_env, unset_env};

// ---------------------------------------------------------------- Storage

/// 项目数据根和全局数据根。默认只解析路径，首次写入时创建目录。
/// 可用 [`Storage::at`] 固定单个目录，或用 [`Storage::at_split`] 分开指定。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Storage {
    /// **写落点**（作用域根）：会话 / files / envs / hub.db 都写这儿，见 [`scope_dir`]。
    pub root: PathBuf,
    /// **全局根**：`PIE_HOME` 或 `~/.pie`。`config.toml` / `memory.md` 的兜底和全局记忆都在这儿。
    ///
    /// 为什么要两个：作用域根可能是 `<仓库>/.pie`（会话跟着项目走），而“全局记忆 / 全局配置”
    /// 必须固定在一处 —— 否则仓库里会各长一份 `memory.md`，谁也看不到真正的全局记忆。
    pub global: PathBuf,
}

impl Default for Storage {
    fn default() -> Self {
        Self::resolve(None, default_workspace().as_deref()).0
    }
}

/// 落盘请求：写哪个子目录、名字怎么起，都在这层定。
///
/// 各类数据都**内容寻址**（名字里都是 sha256 前 16 位：同内容 ⇒ 同名字 ⇒ 已存在则不动、只落一份）；
/// 区别只在目录、前缀与权限。⚠ `Window`（`/clear` 归档）本来名字带 unix 秒「每次新建」，2026-09-29
/// 起改成内容寻址——同名 ⇒ 同内容，重复归档同一段内容不会多出文件（"什么时候清的"由会话流水的
/// `ts` 记着）。
pub enum StoreType<'a> {
    /// 附件副本（图 / 文档）→ `files/`：`file-<hash><ext>`（0o600、原子写）。
    ///
    /// `ext` **由调用方给**（带点：`".png"` / `".pdf"`；不在 [`safe_ext`] 白名单里就落 `.bin`）：
    /// `store()` 只管把字节内容寻址地存一份 —— 文本与二进制在它眼里没有分叉，唯一的分叉就是扩展名。
    /// **只有它留扩展名**：那是用户数据（可能被双击 / 拖出去打开），扩展名是"格式"的唯一载体。
    Blob {
        data: &'a [u8],
        ext: &'a str,
    },
    Attachment(&'a crate::llm::Attachment),
    /// 压缩落盘文本 → `context/`：`<prefix>-<hash>`（`prefix` = 工具名 / `turn` / `session`）。
    Raw {
        prefix: &'a str,
        body: &'a str,
    },
    /// `/clear` 归档的窗口块 → `windows/`：`window-<hash>`。
    Window(&'a str),
}

/// 一份**运行时**提示词文件（`SYSTEM.md` / `AGENTS.md` / `MEMORY.md`）：解析出来的路径 + 正文。
///
/// 路径一并给出：拼进 system prompt 时要把“这份提示 / 记忆在哪儿”写给模型 —— 它只知道文件名
/// （项目根本身可能不在 cwd 上）就得自己猜。
#[derive(Clone, Debug)]
pub struct PromptFile {
    pub path: PathBuf,
    pub text: String,
}

// ---------------------------------------------------------------- 落盘原语

/// **原子写（+ 持久）**：同目录临时件 → `sync_all` → `rename` 覆盖到目标。
///
/// ⚠ 只给**用户数据**用（源码 / 配置 / 图片 —— `edit` / `writ` / `Storage::store`）。
/// 写**可再生缓存**请用 [`write_swap`]：它同样原子，但不付 `sync_all` 那笔钱。
///
/// 为什么不直接用 `fs::write`：那是**就地截断重写**。写到一半崩 / 被 OOM 杀 / 盘满，
/// 目标就变成一个半截的文件 —— `edit` / `writ` 改的是用户的源码，那就是直接丢数据。
/// 这里保证读者要么看到旧的整份、要么看到新的整份。
///
/// 几处不显然的地方（每一条都有代价，别顺手化简）：
/// - 临时件必须**和目标同目录**：`rename` 只有同文件系统内才是原子替换，跨 FS 会 `EXDEV`；
/// - `sync_all` 把数据真正推到盘上，否则崩溃后可能 rename 上去一个「名字对、内容空」的文件；
///   它失败**要上报**（说明数据可能没落盘），不能吞；
/// - unix 上要把目标**原来的 mode** 复制到临时件：`File::create` 建的是 `0666 & ~umask`，
///   直接 rename 上去会把可执行位 / `0600` 丢掉；目标不存在就无所谓（新建）；
/// - Windows 上 rename 到已存在的目标可能报 `ERROR_ACCESS_DENIED` / `ERROR_SHARING_VIOLATION`
///   （对方短暂开着句柄），见 `rename_over` 的短重试；ACL 只能继承目录，复制不了。
///
/// **不解决什么**：多进程并发写同一个文件仍然会丢更新 —— 后 rename 的整份盖掉先的，
/// 要 CAS / 文件锁才行。原子写只管「单次写不半截」，不管「谁赢」。
/// 另外只 fsync 了文件本身、没 fsync 目录：断电后 rename 这一步本身仍可能丢（但不会半截）。
pub(crate) fn write_atomic(path: &Path, body: &[u8]) -> std::io::Result<()> {
    write_tmp(path, body, None, true)
}

/// **只原子、不持久**的写：同目录临时件 → `rename`，**不 `fsync`**。
///
/// 给**可再生缓存**用（`.runtime` 快照这类：读不到 / 读坏了就退回重算，丢了无所谓）。
/// 省掉的正是 [`write_atomic`] 里那次 `sync_all` —— 实测 1.65 ms/次（ext4）：
/// 批量写 6000 个子会话就是 10 s（而作为真相的会话日志也不 fsync：`entry::append` 只 `sync_data` 一次）。
/// 承诺的那一半照旧保证：原子替换，读方不会看到半截文件。
///
/// ⚠ 别拿它写用户数据（源码 / 配置 / 图片）：崩溃后可能留下「名字对、内容空」的文件。
pub(crate) fn write_swap(path: &Path, body: &[u8]) -> std::io::Result<()> {
    write_tmp(path, body, None, false)
}

/// [`write_atomic`] / [`write_swap`] 的本体：`mode` = 临时件的权限（`None` = 沿用目标已有的
/// mode），`sync` = 要不要 `sync_all`。
///
/// 分出 `mode` 是因为存储层把图片副本这类用户数据强制成 `0o600`，而工具改源码要**保留**
/// 原来的权限 —— 两种都走同一套「临时件 + rename」，不各写一份。
pub(crate) fn write_tmp(
    path: &Path,
    body: &[u8],
    mode: Option<u32>,
    sync: bool,
) -> std::io::Result<()> {
    use std::io::Write;

    let dir = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    // pid 区分进程，序号区分同一进程里的并发写：撞名会让两份内容写进同一个临时件。
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    let want = {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let want = mode.or_else(|| {
            std::fs::metadata(path)
                .ok()
                .map(|m| m.permissions().mode() & 0o7777)
        });
        if want.is_some() {
            options.mode(0o600);
        }
        want
    };
    #[cfg(not(unix))]
    let _ = mode;

    // 独占创建，撞到遗留的临时件就换名，清理时也只删自己建的文件。
    let (tmp, mut file) = loop {
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp = dir.join(format!(
            ".{}.tmp-{}-{seq}",
            path.file_name().unwrap_or_default().to_string_lossy(),
            std::process::id()
        ));
        match options.open(&tmp) {
            Ok(file) => break (tmp, file),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    };

    let res = (|| -> std::io::Result<()> {
        file.write_all(body)?;
        #[cfg(unix)]
        if let Some(want) = want {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(want))?;
        }
        if sync {
            file.sync_all()?;
        }
        drop(file);
        rename_over(&tmp, path)
    })();
    if res.is_err() {
        // 失败不留垃圾：临时件这会儿已经没用了。
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// `rename` 到目标（可能存在）。unix 上一次就行。
#[cfg(not(windows))]
fn rename_over(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::rename(from, to)
}

/// Windows：`rename` 到**已存在**的目标时，对方（编辑器 / 杀软 / 索引器）短暂开着句柄会报
/// `ERROR_ACCESS_DENIED` / `ERROR_SHARING_VIOLATION`（都映射到 `PermissionDenied`）。
/// 隔十几毫秒重试几次通常就过了；只 3 次 —— 真没权限时别装成卡住，最终失败原样返回。
#[cfg(windows)]
fn rename_over(from: &Path, to: &Path) -> std::io::Result<()> {
    for attempt in 0..4 {
        match std::fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(e) if attempt < 3 && e.kind() == std::io::ErrorKind::PermissionDenied => {
                std::thread::sleep(std::time::Duration::from_millis(15));
            }
            Err(e) => return Err(e),
        }
    }
    unreachable!("循环最多 4 轮，最后一轮必定 return")
}

impl Storage {
    /// 解析默认数据根并尝试创建目录。只需路径时用 [`Storage::default`]。
    ///
    /// **顺手把 root 建出来**：`PIE_HOME` 指到还不存在的目录也照用（用户说“用它”就是用它，
    /// 缺了就建 —— 不然读类子命令会对着一个不存在的路径说“没有东西”）。建不了只当没建成
    /// （没有结果位可用）：真正要写盘的地方会报带路径的错。
    ///
    /// 目录**已经存在就照原样用**（哪怕里面是上一版 pie 的旧配置 / 旧会话）：不迁移、不清空，
    /// 各写入点只补缺的（`ensure_config_file` / `ensure_global_memory_file` 不覆盖已有文件）。
    pub fn from_env() -> Self {
        let storage = Self::default();
        let _ = std::fs::create_dir_all(&storage.root);
        storage
    }

    /// 只解析目录，写入时再创建。显式工作区不受调用进程所在项目影响。
    pub fn for_workspace(workspace: Option<&Path>) -> Self {
        let global = global_dir();
        let root = scope_dir(&global, workspace);
        Self { root, global }
    }

    /// 为 CLI、SDK 与 setup 同时选择数据根和显式配置文件。不读取或创建文件。
    pub fn resolve(explicit: Option<&Path>, workspace: Option<&Path>) -> (Self, Option<PathBuf>) {
        if let Some(dir) = explicit.filter(|p| p.is_dir()) {
            return (Self::at(dir), Some(dir.join("config.toml")));
        }
        // 子进程用 -c 读取继承的配置快照。它可以切换工作目录，数据根仍跟随父会话。
        let storage = match (
            std::env::var_os("PIE_TASK_PARENT"),
            std::env::var_os("PIE_TASK_ROOT"),
            std::env::var_os("PIE_TASK_GLOBAL"),
        ) {
            (Some(_), Some(root), Some(global)) if !root.is_empty() && !global.is_empty() => {
                Self::at_split(root, global)
            }
            _ => Self::for_workspace(workspace),
        };
        let file = storage.explicit_config_file(explicit);
        (storage, file)
    }

    /// 指定 root（测试注入临时目录用）：作用域根与全局根**都**指它（单根，行为跟以前一样）。
    pub fn at(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        Self {
            global: root.clone(),
            root,
        }
    }

    /// 两个根分开指定（要验“作用域根写、全局根兜底”的用例用）。
    pub fn at_split(scope: impl Into<PathBuf>, global: impl Into<PathBuf>) -> Self {
        Self {
            root: scope.into(),
            global: global.into(),
        }
    }

    /// 查找顺序：作用域根 → 全局根（去重）。**先找到先用**（不合并）。
    pub fn lookup_roots(&self) -> Vec<PathBuf> {
        if self.root == self.global {
            vec![self.root.clone()]
        } else {
            vec![self.root.clone(), self.global.clone()]
        }
    }

    /// 会话根：`<root>/sessions/`（下面一个会话一个目录；`sessions` 子命令与 `-r` 都扫它）。
    pub fn sessions(&self) -> PathBuf {
        self.root.join("sessions")
    }

    /// 为独立对话原子分配目录。并发新建或派生时不能复用同名目录。
    pub fn create_session(&self) -> std::io::Result<PathBuf> {
        let root = self.sessions();
        std::fs::create_dir_all(&root)?;
        loop {
            let dir = root.join(format!("chat-{}", crate::session::timestamp()));
            match std::fs::create_dir(&dir) {
                Ok(()) => return Ok(dir),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
    }

    /// 一个会话的目录：`<root>/sessions/<id>/`（id 就是目录名）。
    pub fn session_dir(&self, id: &str) -> PathBuf {
        self.sessions().join(id)
    }

    /// 会话日志文件。
    pub fn session_log(&self, id: &str) -> PathBuf {
        self.session_dir(id).join(crate::entry::FILE)
    }

    /// 会话内的压缩原文目录：`<id>/context/`（随会话目录一起被删）。
    pub fn session_context(&self, id: &str) -> PathBuf {
        self.session_dir(id).join("context")
    }

    /// 会话内的窗口块目录：`<id>/windows/`（`/clear` 归档的原文）。
    pub fn session_windows(&self, id: &str) -> PathBuf {
        self.session_dir(id).join("windows")
    }

    /// 会话内的附件副本目录：`<会话>/files/`（新副本都落这儿，会话删了跟着走）。
    pub fn session_files(&self, session: &Path) -> PathBuf {
        session.join("files")
    }

    /// **全局**附件池：`<root>/files/`。
    /// 只剩一个用途：**没有会话语境的落盘兜底**（ephemeral 会话 / 单测）。正常副本都在
    /// 会话目录里（[`Storage::session_files`]），`pie files` 也不看这里。
    pub fn files(&self) -> PathBuf {
        self.root.join("files")
    }

    /// Python 环境目录：`<root>/envs/`。
    ///
    /// ⚠ **`pie setup` 不再往这里建任何东西**（2026-12-09）：解释器由用户自己装，
    /// `exec` 只认 `[python] interpreter` / `python3`。这个访问器留着是给“用户想自己把
    /// venv 放在这儿”的场合（那时把 `[python] interpreter` 指过来）。
    pub fn envs(&self) -> PathBuf {
        self.root.join("envs")
    }

    /// **扩展目录**：`<root>/extensions/`（`docs/wasm-extension.md` / `docs/tool-contract.md`）。
    ///
    /// **混装**：bin 工具（可执行文件）、wasm 工具（导出 `run`）、wasm 扩展（导出 `pie:ext/events`）
    /// 都放这里 —— 按 artifact 自己声明的能力分派（`crate::extensions::scan`），不按目录分。
    pub fn extensions(&self) -> PathBuf {
        self.root.join("extensions")
    }

    /// **扩展目录的查找顺序**（作用域根 → 全局根，去重）。
    ///
    /// 两处都扫：**同名**（文件名）以作用域根为准（后者被覆盖），不同名的都加载。
    /// 例：`<仓库>/.pie/extensions/my-tool` 会盖掉 `~/.pie/extensions/my-tool`。
    pub fn extension_dirs(&self) -> Vec<PathBuf> {
        self.lookup_roots()
            .into_iter()
            .map(|r| r.join("extensions"))
            .collect()
    }

    /// **旧的插件目录**：`<root>/plugins/`。
    ///
    /// ⚠ 2026-12 起**没有任何消费者**（pyplugin / shplugin 已退役），而且**不会再回来了**：
    /// 新的加载入口是 `<root>/extensions/`（[`Storage::extensions`]）—— bin 工具与 wasm 扩展
    /// **混装在一个目录**，按 artifact 自己声明的 facet 分派（`crate::extensions`）。
    /// 这个访问器留着只因它是公开 API（外部可能引用）—— 不要往这里加消费者。
    pub fn plugins(&self) -> PathBuf {
        self.root.join("plugins")
    }

    /// 未指定配置文件时的写回位置。优先写已有项目覆盖层，否则写全局配置。
    /// 读取时通过 [`Self::config_layers`] 取得需要合并的所有层。
    pub fn config_file(&self) -> PathBuf {
        self.lookup_roots()
            .into_iter()
            .map(|r| r.join("config.toml"))
            .find(|p| p.is_file())
            .unwrap_or_else(|| self.global.join("config.toml"))
    }

    /// 全局记忆：**全局根**下的 `memory.md`（`~/.pie/memory.md`），与作用域根无关。
    ///
    /// 为什么不跟作用域根走：仓库里那份会各长一个种子，然后“先找到先用”把它当成全局记忆 ——
    /// 真正的 `~/.pie/memory.md` 就再也读不到了。
    pub fn global_memory(&self) -> PathBuf {
        self.global.join("memory.md")
    }

    /// 在**给定项目根**里读一份运行时提示词文件（`SYSTEM.md` / `AGENTS.md` / `MEMORY.md`）。
    ///
    /// 绝对路径直接用；相对路径只看 `root` 本身（**不再退回 cwd**：项目根是显式给的）。
    /// 找不到 / 读不出来 = `None`。
    pub fn prompt_file_at(&self, root: &Path, name: &str) -> Option<PromptFile> {
        let name = Path::new(name);
        let path = if name.is_absolute() {
            name.exists().then(|| name.to_path_buf())?
        } else {
            let candidate = root.join(name);
            candidate.exists().then_some(candidate)?
        };
        Some(PromptFile {
            text: std::fs::read_to_string(&path).ok()?,
            path,
        })
    }

    /// 项目自己的 `SYSTEM.md`（角色提示；没有就由调用方退回内置那份）。
    pub fn system_file_at(&self, root: &Path) -> Option<PromptFile> {
        self.prompt_file_at(root, SYSTEM_FILE)
    }

    /// `AGENTS.md`：本项目的 agent 说明（约定、目录结构、常用命令）。
    ///
    /// 候选名与顺序照 pi：`AGENTS.override.md` > `AGENTS.md` > `AGENTS.MD` > `CLAUDE.md` >
    /// `CLAUDE.MD`（**一个目录只取一份**）。`override` 的用处是"本机加几条规则但不动仓库里那份"；
    /// `CLAUDE.md` 是顺手吃 Claude Code 项目的现成配置。
    pub fn agents_file_at(&self, root: &Path) -> Option<PromptFile> {
        for name in AGENTS_CANDIDATES {
            if let Some(file) = self.prompt_file_at(root, name) {
                return Some(file);
            }
        }
        None
    }

    /// `MEMORY.md`：**项目**记忆（⚠ 与 `<root>/memory.md` 那份全局记忆不是一回事，
    /// 见 [`Storage::global_memory`]）。
    pub fn project_memory_at(&self, root: &Path) -> Option<PromptFile> {
        self.prompt_file_at(root, MEMORY_FILE)
    }

    /// 内容寻址落盘：`Blob` 图片副本 / `Raw` 压缩原文 / `Window` 窗口块，见 [`StoreType`]。
    ///
    /// 返回**落盘路径**——文件名主干就是 id（`file-<hash>` / `<prefix>-<hash>` / `window-<hash>`，
    /// 全是内容寻址的：同内容只落一份，已存在则不动），要 hash 段用 [`crate::config::hash_of`]。
    /// 作用域由 `session` 定：`Blob` 进**会话目录**下的 `files/`（没有会话才落全局池），
    /// `Raw` / `Window` 进会话目录下的 `context/` / `windows/`（必须给）。
    pub fn store(&self, session: Option<&Path>, what: StoreType<'_>) -> std::io::Result<PathBuf> {
        fn scope_err(msg: &str) -> std::io::Error {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, msg.to_string())
        }
        let (dir, name, body, mode): (PathBuf, String, &[u8], Option<u32>) = match what {
            StoreType::Attachment(file) => {
                return self.store(
                    session,
                    StoreType::Blob {
                        data: &file.bytes()?,
                        ext: file.suffix(),
                    },
                );
            }
            StoreType::Blob { data, ext } => {
                if let Some(dir) = session
                    && self.session_files(dir).is_symlink()
                {
                    return Err(scope_err("会话附件目录不能是符号链接"));
                }
                // 附件副本跟会话走（会话删了副本跟着走）；没有会话语境才落全局池
                let dir = match session {
                    Some(session) => self.session_files(session),
                    None => self.files(),
                };
                (
                    dir,
                    format!("file-{}{}", hash_id(data), safe_ext(ext)),
                    data,
                    Some(0o600),
                )
            }
            StoreType::Raw { prefix, body } => {
                let Some(session) = session else {
                    return Err(scope_err("Raw（压缩原文）必须给会话目录"));
                };
                if prefix.contains(['/', '\\', ':']) {
                    return Err(scope_err("Raw 前缀不能包含路径分隔符或盘符"));
                }
                (
                    session.join("context"),
                    format!("{prefix}-{}", hash_id(body.as_bytes())),
                    body.as_bytes(),
                    None,
                )
            }
            StoreType::Window(body) => {
                let Some(session) = session else {
                    return Err(scope_err("Window（/clear 归档）必须给会话目录"));
                };
                (
                    session.join("windows"),
                    format!("window-{}", hash_id(body.as_bytes())),
                    body.as_bytes(),
                    None,
                )
            }
        };
        let path = dir.join(name);
        self.write_atomic(&path, body, mode)?;
        Ok(path)
    }

    /// **覆盖写**一个文件（先写同目录临时件再 rename）：快照这类**可变**
    /// 文件走这条。
    ///
    /// 与 [`Storage::store`] 的分界：那边是「名字代表内容 —— 同内容只落一份、已存在就不动」，
    /// 这边是「名字代表身份 —— 每次覆盖」。⚠ 拿 `store` 写 `session.jsonl`，第二次保存会**静默不更新**。
    pub fn write_file(&self, path: &Path, body: &[u8]) -> std::io::Result<()> {
        self.write_bytes(path, body, Some(0o600))
    }

    /// 只有内容相同才复用，损坏的旧文件不能作为新一轮压缩成功的凭据。
    fn write_atomic(&self, path: &Path, body: &[u8], mode: Option<u32>) -> std::io::Result<()> {
        use std::io::{Error, ErrorKind, Read};
        let meta = match std::fs::symlink_metadata(path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == ErrorKind::NotFound => return self.write_bytes(path, body, mode),
            Err(e) => return Err(e),
        };
        let mismatch = || {
            Error::new(
                ErrorKind::InvalidData,
                format!("存储文件与预期内容不符: {}", path.display()),
            )
        };
        if !meta.is_file() || meta.len() != body.len() as u64 {
            return Err(mismatch());
        }
        let mut file = std::fs::File::open(path)?;
        let mut buf = [0; 8192];
        for chunk in body.chunks(buf.len()) {
            file.read_exact(&mut buf[..chunk.len()])?;
            if &buf[..chunk.len()] != chunk {
                return Err(mismatch());
            }
        }
        Ok(())
    }

    /// 存储层的原子写：建目录 + 给错误补路径上下文，落盘本身交给 [`write_tmp`]
    /// （同一套「临时件 + fsync + rename」，`edit` / `writ` 也走它）。
    ///
    /// 目录从 `path` 推（调用方已经 join 好了），所以不用单独传。
    fn write_bytes(&self, path: &Path, body: &[u8], mode: Option<u32>) -> std::io::Result<()> {
        /// 给 io 错误补上路径上下文：std 的 `io::Error` 不带路径，而上层再包一层就又成了
        /// 「每个调用点手写 message」——所以写一次，所有 `store()` 的调用者都受益。
        fn with_path(path: &Path, e: std::io::Error) -> std::io::Error {
            std::io::Error::new(e.kind(), format!("{}: {e}", path.display()))
        }
        let dir = path.parent().unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(dir).map_err(|e| with_path(dir, e))?;
        write_tmp(path, body, mode, true).map_err(|e| with_path(path, e))
    }

    // ---------------------------------------------------------------- 缺省件（`pie setup`）
    //
    // 两样都在这一层：默认配置文件、全局记忆种子（Python 环境不再预设，见 `envs()`）。
    // 落点全由 `self.root` 定（= [`pie_dir`] 的搜索结果：`PIE_HOME` → `<cwd>/.pie` → `~/.pie`），
    // 只有配置文件还能被 `-c` / `PIE_CONFIG_FILE` 改到别处 —— 打印归 CLI，落点与成败在这儿。

    /// 配置路径：显式 `-c` > `PIE_CONFIG_FILE`（非空）> `<root>/config.toml`。
    ///
    /// 两项都跳过**空路径**（`-c ""` / `PIE_CONFIG_FILE=` 跟没给一样）：空路径写下去就是
    /// 相对当前目录的一个名字，不是用户想要的（与 [`pie_dir`] 那两行同一套口径）。
    pub fn resolve_config_file(&self, explicit: Option<&Path>) -> PathBuf {
        self.explicit_config_file(explicit)
            .unwrap_or_else(|| self.config_file())
    }

    /// `-c` / `PIE_CONFIG_FILE` 里**真正给出来的**那个路径（都没给 = `None`）。
    ///
    /// 与 [`Self::resolve_config_file`] 的区别：那个会兜底到「先找到先用」的那份，这个不会。
    /// `pie setup` 靠它区分「用户指了文件」与「我该自己挑落点」。
    pub fn explicit_config_file(&self, explicit: Option<&Path>) -> Option<PathBuf> {
        if let Some(p) = explicit
            && !p.as_os_str().is_empty()
        {
            return Some(p.to_path_buf());
        }
        let raw = std::env::var_os("PIE_CONFIG_FILE")?;
        let path = PathBuf::from(raw);
        (!path.as_os_str().is_empty() && !path.to_string_lossy().trim().is_empty()).then_some(path)
    }

    /// **配置的层级**（低 → 高）：`<全局根>/config.toml` → `<作用域根>/config.toml`。
    ///
    /// 只返回**存在**的文件；两个根相同（`PIE_HOME` 给了）时只有一份。
    /// 加载是**覆盖式**：后一层盖前一层（同一个 key 后层赢；嵌套表递归合并；
    /// 数组整体替换）。所以「全局配好端点 / 仓库里只改 model」是成立的。
    pub fn config_layers(&self) -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> = Vec::new();
        for dir in [&self.global, &self.root] {
            let path = dir.join("config.toml");
            if path.is_file() && !out.contains(&path) {
                out.push(path);
            }
        }
        out
    }

    /// 把默认件写成文件（已存在**一律不覆盖**：里面可能有用户自己的 key / 注释）。
    ///
    /// 落点跟配置层级同一条优先级：
    ///   ① `-c` / `PIE_CONFIG_FILE` 给了 → 只写那一份（内容 = 完整默认）；
    ///   ② 单个根（`PIE_HOME` / 没有 workspace / `--global`）→ `<全局根>/config.toml`（完整默认）；
    ///   ③ 两个根不同 → `<全局根>/config.toml` 补完整默认（**底座**）+ `<作用域根>/config.toml`
    ///      写一份**全注释的覆盖层样板**（原因见 `OVERLAY_TEMPLATE`）。
    ///
    /// 默认值只有一个来源：`Config::default()` —— 与「没有配置文件时 `pie` 的行为」逐字一致。
    /// 返回 `(落点, 是否新建)`；③ 报的是**作用域**那份（那是“这次新在哪建了东西”的正解）。
    pub fn ensure_config_file(
        &self,
        explicit: Option<&Path>,
    ) -> Result<(PathBuf, bool), ConfigError> {
        // ① 显式指定（`-c` / `PIE_CONFIG_FILE`）→ 只写那一份，内容 = 完整默认
        if let Some(path) = self.explicit_config_file(explicit) {
            return self.write_default_config(&path);
        }
        let global = self.global.join("config.toml");
        // ② 单根（`PIE_HOME` 给了 / 没有 workspace / `--global`）→ 就是全局那份，完整默认
        if self.root == self.global {
            return self.write_default_config(&global);
        }
        // ③ 两个根不同（`<ws>/.pie` 或存在的 `<cwd>/.pie`）：
        //    全局那份是**底座**（完整默认，缺就补）；作用域那份是**覆盖层样板**（全注释）。
        self.write_default_config(&global)?;
        let path = self.root.join("config.toml");
        if path.exists() {
            return Ok((path, false));
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| ConfigError::Io(parent.to_path_buf(), e.to_string()))?;
        }
        std::fs::write(&path, OVERLAY_TEMPLATE)
            .map_err(|e| ConfigError::Io(path.clone(), e.to_string()))?;
        Ok((path, true))
    }

    /// 写一份**完整默认**的 `config.toml`（已存在一律不动）。返回 `(路径, 是否新建)`。
    fn write_default_config(&self, path: &Path) -> Result<(PathBuf, bool), ConfigError> {
        if path.exists() {
            return Ok((path.to_path_buf(), false));
        }
        let config = Config {
            config_file: Some(path.to_path_buf()), // 让 save() 写到解析出来的那个路径
            ..Config::default()
        };
        config.save(self)?;
        Ok((path.to_path_buf(), true))
    }

    /// 全局记忆种子：不存在就写一份（`prompts/memory.md` 的正文，编译期嵌入），已存在不动。
    ///
    /// 写不了就算了（权限 / 只读数据根）：这只是个种子，不值得挡住启动。
    pub fn ensure_global_memory(&self) {
        let _ = self.ensure_global_memory_file();
    }

    /// 同上，但把结果交给调用方（`pie setup` 要报「已创建 / 已存在」）：返回 `(路径, 是否新建)`。
    pub fn ensure_global_memory_file(&self) -> std::io::Result<(PathBuf, bool)> {
        let path = self.global_memory();
        if path.exists() {
            return Ok((path, false));
        }
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&path, include_str!("../../../prompts/memory.md"))?;
        Ok((path, true))
    }

    /// `pie setup`：把数据根（[`pie_dir`] 的搜索结果）下缺的默认件补齐 —— 默认配置文件、
    /// 全局记忆种子。**非交互**（只写默认值）、已存在一律不覆盖 → 幂等；
    /// 成败逐项交给调用方打印（见 [`SetupReport`]）。
    pub fn setup(&self, explicit_config: Option<&Path>, global: bool) -> SetupReport {
        let target = self.setup_target(global);
        SetupReport {
            dirs: target.ensure_dirs(),
            config_file: target.ensure_config_file(explicit_config),
            // 全局记忆**永远**在全局根（与落点无关）：仓库里各长一份种子就再也看不到真的了
            memory: target.ensure_global_memory_file(),
        }
    }

    /// `pie setup` 的落点：默认**作用域根**（`<ws>/.pie` → `<cwd>/.pie`(存在) → 全局根，
    /// 与配置层级同一条优先级）；`global=true`（`--global`）强制落到全局根。
    ///
    /// 落点决定 `sessions/` / `files/` / `extensions/` / `config.toml` 写哪儿；
    /// `memory.md` 例外，它永远在全局根（见 [`Self::global_memory`]）。
    pub fn setup_target(&self, global: bool) -> Storage {
        if global {
            // 单根：作用域 = 全局（跟 `PIE_HOME` 给了时的形状一样）
            Storage {
                root: self.global.clone(),
                global: self.global.clone(),
            }
        } else {
            self.clone()
        }
    }

    /// 把数据根下**该有的目录**建出来（幂等）。
    ///
    /// 建这些是为了「一眼看得见该往哪放东西」，不是为了运行时（各处用的时候本来就会 `create_dir_all`）：
    /// 尤其 `extensions/` —— 用户得先知道有这么个目录，才会往里丢工具。
    ///
    /// 返回 `(路径, 是否这次新建)`。
    pub fn ensure_dirs(&self) -> Vec<(PathBuf, bool)> {
        let want = vec![
            self.root.clone(),
            self.sessions(),
            self.files(),
            self.extensions(),
        ];
        // `envs/` **不再预设**（2026-12-09）：Python 环境由用户自己装（`exec` 只找解释器）。
        want.into_iter()
            .map(|path| {
                let created = !path.exists();
                match std::fs::create_dir_all(&path) {
                    // 已经存在 → `created` 是 false；建成功 → 看是不是刚建的
                    Ok(()) => (path, created),
                    Err(_) => (path, false),
                }
            })
            .collect()
    }
}

/// 作用域层 `config.toml` 的模板：**只有注释**（没有任何生效的键）。
///
/// 为什么不往这一层写完整默认值：加载是**覆盖式**（全局打底 → 作用域盖上去），而完整默认值里
/// **每个键都有值** —— 一旦落在作用域层，就会把全局那份真配置整份盖掉（端点 / model / key 全变默认）。
/// 用户只是想在仓库里 `pie setup` 一下，不该把 `~/.pie/config.toml` 里配好的东西弄没。
///
/// 所以：**底座写全局（完整默认），这一层只给样板**；留空/全注释 = 跟全局一样。
const OVERLAY_TEMPLATE: &str = r#"# 仓库这一层的配置覆盖（`pie setup` 生成的样板；全注释 = 不覆盖任何东西）。
#
# 加载是覆盖式：`~/.pie/config.toml` 打底 → 这一份盖上去（同一个 key 后层赢；
# 嵌套表递归合并；数组整体替换）。所以这里只写**要改的那几个键**。
#
# [compaction]
# keep_last_turns = 1    # /compact 与 /clear 原样保留的最近完整轮次
# auto = false           # 自动生成语义摘要会额外调用模型
#
# [tools]                # 这个仓库的 subagent 池子上限（每工具的默认参数在 defaults 下）
# defaults = { task = { _max_workers = 4 } }
"#;

/// `pie setup` 的结果：四样各自成 / 败（落点与成败都在这儿定，打印归 CLI）。
pub struct SetupReport {
    /// 数据根下建出来的目录：`(路径, 是否这次新建)`
    pub dirs: Vec<(PathBuf, bool)>,
    /// 默认配置文件 `(路径, 是否新建)`；`-c` / `PIE_CONFIG_FILE` 能把它指到别处。
    pub config_file: Result<(PathBuf, bool), ConfigError>,
    /// 全局记忆种子 `(路径, 是否新建)`。
    pub memory: std::io::Result<(PathBuf, bool)>,
}

// ---------------------------------------------------------------- 数据根

/// 默认 workspace：cwd 往上最近的含 `.git` 的目录（`project_root_markers` 的默认值）。
///
/// 启动时用默认标记做初选，读取自定义标记后由 `Config::load` 校正。
pub fn default_workspace() -> Option<PathBuf> {
    let cwd = std::env::current_dir().ok()?;
    project_root_at(&cwd, &crate::config::default_project_root_markers())
}

/// 全局根：`PIE_HOME`（非空）→ `~/.pie`。
///
/// `PIE_HOME` 那一档只管“变量里有没有值”，**不管那个目录的实际状态**：不存在就建
/// （`Storage::from_env`），里面已经有上一版 pie 的旧配置 / 旧会话也照用（不迁移、不清空、
/// 不覆盖——只补缺的）。空串 / 全空白 = 没给。
pub fn global_dir() -> PathBuf {
    env_pie_home().unwrap_or_else(|| home_dir().join(".pie"))
}

/// `PIE_HOME` 的值（非空才算）。空串 / 全空白 = 没给。
fn env_pie_home() -> Option<PathBuf> {
    let raw = std::env::var_os("PIE_HOME")?;
    let root = PathBuf::from(raw);
    (!root.as_os_str().is_empty() && !root.to_string_lossy().trim().is_empty()).then_some(root)
}

/// **作用域根**（写落点 + 第一查找顺位）：
///
/// 1. `PIE_HOME` 给了 → 就是它（与全局根同一个目录，等于“单根”）；
/// 2. cwd 在某个 workspace（项目根）里 → **`<ws>/.pie`**（没有就建；不看 cwd）；
/// 3. 否则 `<cwd>/.pie` **存在** → 用它（不存在不建）；
/// 4. 否则 → 全局根（`~/.pie`）。
///
/// 为什么 workspace 那档要“不看 cwd、没有就建”：会话 / 黑板跟着**项目**走 —— 在仓库的
/// 任意子目录跑 pie，都是同一份历史、同一块黑板。
///
/// workspace = `project_root_at(cwd)`（往上最近的含 `.git` 的目录，见 `project_root_markers`）
/// 或 `-w/--workspace` 显式给的那个；判定本身在 `Config::load`（它已经算好了），这里只吃 `Option`。
pub fn scope_dir(global: &Path, workspace: Option<&Path>) -> PathBuf {
    // `PIE_HOME` 显式给了 → 单根（作用域 = 全局）
    if env_pie_home().is_some() {
        return global.to_path_buf();
    }
    if let Some(ws) = workspace {
        return ws.join(".pie");
    }
    if let Ok(cwd) = std::env::current_dir() {
        let local = cwd.join(".pie");
        if local.is_dir() {
            return local;
        }
    }
    global.to_path_buf()
}

/// 数据根目录（= 作用域根）。**兼容入口**：workspace 由 `Config::load` 算，这里取不到，
/// 所以按“无 workspace”的口径；判断 workspace 的调用方请用 [`scope_dir`] 直接给。
pub fn pie_dir() -> PathBuf {
    scope_dir(&global_dir(), None)
}

/// 按**名字**找会话目录：作用域根 → 全局根（**先找到先用**）。
///
/// 都没有 → `None`（调用方回落到“在**作用域根**里新建”）。
pub fn find_session_dir(storage: &Storage, name: &str) -> Option<PathBuf> {
    storage
        .lookup_roots()
        .into_iter()
        .map(|r| r.join("sessions").join(name))
        .find(|dir| dir.is_dir())
}

// ---------------------------------------------------------------- 项目根

/// 默认的项目根标记（与 Codex 的 `project_root_markers` 默认值一致）：只看 `.git`。
///
/// 为什么默认**不含** `.pie`：`.pie` 是**数据根标记**（[`pie_dir`] 见到 `<cwd>/.pie` 就把数据根
/// 钉进项目）。让它兼任项目边界，等于让「数据根目录」冒充成项目 —— 默认的 `~/.pie` 一旦存在，
/// home 下任何没有 git 的项目都会把 `~/MEMORY.md` / `~/AGENTS.md` 当项目文件注入进来。
/// 要老行为就在配置里加回来：`project_root_markers = [".git", ".pie"]`。
pub fn default_project_root_markers() -> Vec<String> {
    vec![".git".to_string()]
}

/// 项目根：从 `from` 往**上**找最近一个含 `markers` 里任一名字的目录；一路到 `/` 都没有 → `None`。
///
/// 语义照 Codex 的 `project_root_markers`：
///   - 只认**最近**的，不越过去找更上层（`from` 自己带标记就是它）；
///   - `markers` 为空 = 关闭自动查找（只有 `-w` / `Pie::at(ws)` 能给出 workspace）；
///   - 判定用 `exists()`：`git worktree` / submodule 的 `.git` 是**文件**，也算标记。
pub fn project_root_at(from: &Path, markers: &[String]) -> Option<PathBuf> {
    if markers.is_empty() {
        return None;
    }
    let start = from.canonicalize().unwrap_or_else(|_| from.to_path_buf());
    start
        .ancestors()
        .find(|dir| markers.iter().any(|m| dir.join(m).exists()))
        .map(Path::to_path_buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, cwd_guard, env_api_key, env_base_url};
    use crate::sync::LockExt;

    /// 数据根目录：`PIE_HOME`（非空）→ `<cwd>/.pie`（存在才算）→ `<home>/.pie`。
    ///
    /// 只测「问环境」那两档：`<cwd>/.pie` 那档要改进程 cwd（会污染并行跑的用例），
    /// 而给 `pie_dir` 开注入参数是为了测试拆代码（不干）——那几行直接读代码。
    #[test]
    fn pie_dir_prefers_env_then_home() {
        let _g = ENV_LOCK.lock_ok();
        let old_dir = std::env::var_os("PIE_HOME");
        let old_home = std::env::var_os("HOME");

        // 1) `PIE_HOME` 非空 → 直接用它（本地就算有 `.pie` 也不看）
        set_env("PIE_HOME", "/tmp/pie-from-env");
        assert_eq!(pie_dir(), PathBuf::from("/tmp/pie-from-env"));

        // 2) 空串 / 全空白 = 没设 → 往下走；cwd 没有 `.pie` 时就是 `$HOME/.pie`
        set_env("HOME", "/tmp/pie-home-stub");
        let cwd_has_pie = std::env::current_dir()
            .map(|d| d.join(".pie").is_dir())
            .unwrap_or(false);
        for blank in ["", "   "] {
            set_env("PIE_HOME", blank);
            if !cwd_has_pie {
                assert_eq!(
                    pie_dir(),
                    PathBuf::from("/tmp/pie-home-stub/.pie"),
                    "`PIE_HOME={blank:?}` 不是个能用的路径 → 当没设"
                );
            }
        }

        match old_dir {
            Some(v) => set_env("PIE_HOME", v),
            None => unset_env("PIE_HOME"),
        }
        match old_home {
            Some(v) => set_env("HOME", v),
            None => unset_env("HOME"),
        }
    }

    /// 作用域根：有 workspace 就 `<ws>/.pie`（不看 cwd）；否则 `<cwd>/.pie`（存在才算）；否则全局。
    #[test]
    fn scope_root_prefers_workspace_then_existing_cwd_pie() {
        let _g = ENV_LOCK.lock_ok(); // cwd 与 env 共用一个锁
        let old = std::env::var_os("PIE_HOME");
        unset_env("PIE_HOME");
        let saved = std::env::current_dir().unwrap();
        // macOS 的 `/var` 是 `/private/var` 的软链：`current_dir()` 拿的是规范化后的路径，
        // 期望值也要用规范化的 base（否则比的是同一个目录的两个拼法）
        let tmp = std::env::temp_dir();
        let base = tmp
            .canonicalize()
            .unwrap_or(tmp)
            .join(format!("pie-scope-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (ws, plain) = (base.join("ws"), base.join("plain"));
        std::fs::create_dir_all(ws.join(".git")).unwrap();
        std::fs::create_dir_all(plain.join(".pie")).unwrap();
        let global = base.join("global");

        // 在 workspace 里（哪怕是它的子目录）→ `<ws>/.pie`
        let nested = ws.join("a").join("b");
        std::fs::create_dir_all(&nested).unwrap();
        std::env::set_current_dir(&nested).unwrap();
        assert_eq!(scope_dir(&global, Some(&ws)), ws.join(".pie"));
        assert_eq!(
            scope_dir(&global, None),
            global.clone(),
            "没有 workspace 信息时只看 cwd/.pie（这里 cwd 是 ws 子目录，没有 .pie）"
        );

        // 普通目录、`<cwd>/.pie` 在 → 用它
        std::env::set_current_dir(&plain).unwrap();
        assert_eq!(scope_dir(&global, None), plain.join(".pie"));

        // 普通目录、没有 `.pie` → 全局根
        let bare = base.join("bare");
        std::fs::create_dir_all(&bare).unwrap();
        std::env::set_current_dir(&bare).unwrap();
        assert_eq!(scope_dir(&global, None), global);

        // `PIE_HOME` 给了 → 单根
        set_env("PIE_HOME", "/tmp/pie-home-stub");
        assert_eq!(
            scope_dir(Path::new("/tmp/pie-home-stub"), Some(&ws)),
            PathBuf::from("/tmp/pie-home-stub")
        );

        std::env::set_current_dir(saved).unwrap();
        match old {
            Some(v) => set_env("PIE_HOME", v),
            None => unset_env("PIE_HOME"),
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    /// `-s <名字>`：**先找到先用**（作用域根 → 全局根），不新建同名空会话。
    #[test]
    fn find_session_dir_prefers_scope_then_global() {
        let base = std::env::temp_dir().join(format!("pie-find-session-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (scope, global) = (base.join("scope"), base.join("global"));
        std::fs::create_dir_all(scope.join("sessions").join("both")).unwrap();
        std::fs::create_dir_all(scope.join("sessions").join("in-scope")).unwrap();
        std::fs::create_dir_all(global.join("sessions").join("both")).unwrap();
        std::fs::create_dir_all(global.join("sessions").join("in-global")).unwrap();
        let st = Storage::at_split(&scope, &global);

        // 两边都有 → 作用域根赢
        assert_eq!(
            find_session_dir(&st, "both"),
            Some(scope.join("sessions").join("both"))
        );
        // 只在全局 → 用全局（不是新建）
        assert_eq!(
            find_session_dir(&st, "in-global"),
            Some(global.join("sessions").join("in-global"))
        );
        // 只在作用域根 → 用它
        assert_eq!(
            find_session_dir(&st, "in-scope"),
            Some(scope.join("sessions").join("in-scope"))
        );
        // 都没有 → None（调用方在作用域根新建）
        assert_eq!(find_session_dir(&st, "nope"), None);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// `PIE_HOME` 指到还不存在的目录：照用它（**不回去找 `~/.pie`**），并就地建出来。
    #[test]
    fn storage_from_env_creates_a_missing_pie_dir() {
        let _g = ENV_LOCK.lock_ok();
        let old_dir = std::env::var_os("PIE_HOME");
        let parent = std::env::temp_dir().join(format!("pie-root-missing-{}", std::process::id()));
        let dir = parent.join("nested");
        let _ = std::fs::remove_dir_all(&parent);

        set_env("PIE_HOME", &dir);
        let storage = Storage::from_env();
        assert_eq!(storage.root, dir, "指定了就用它，不猜别的目录");
        assert!(dir.is_dir(), "不存在就建出来");

        let _ = std::fs::remove_dir_all(&parent);
        match old_dir {
            Some(v) => set_env("PIE_HOME", v),
            None => unset_env("PIE_HOME"),
        }
    }

    /// `PIE_HOME` 指到一个**已经存在、里面是上一版 pie 的旧配置**的目录：照样用它，
    /// 不迁移、不清空、不覆盖 —— `<root>` 下已有的一律原样留着，`ensure_*` 只补缺的。
    #[test]
    fn storage_from_env_reuses_an_existing_pie_dir() {
        let _g = ENV_LOCK.lock_ok();
        let old_dir = std::env::var_os("PIE_HOME");
        let old_config = std::env::var_os("PIE_CONFIG_FILE");
        let root = std::env::temp_dir().join(format!("pie-root-legacy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("sessions")).unwrap();
        // 旧版留下的东西：多一个不认识的表（`[pytool]` 是旧名）、缺一堆新键
        std::fs::write(
            root.join("config.toml"),
            "model = \"legacy-model\"\n[pytool]\nplugins = [\"a.py\"]\n",
        )
        .unwrap();
        std::fs::write(root.join("memory.md"), "旧记忆").unwrap();

        set_env("PIE_HOME", &root);
        set_env("PIE_CONFIG_FILE", ""); // 空 = 没设（不然这一项会把配置指到别处）
        let storage = Storage::from_env();
        assert_eq!(storage.root, root, "指定了就用它（里面有没有东西都一样）");

        // 旧配置读得进来（不认识的键忽略、缺的键走默认），数据根也跟着 `PIE_HOME`
        let (config, loaded) = Config::load(None, None).expect("旧配置要能读");
        assert_eq!(config.model, "legacy-model");
        assert_eq!(loaded.root, root);
        assert_eq!(
            config.config_file.as_deref(),
            Some(storage.config_file().as_path())
        );

        // `pie setup` 那两样只报「已存在」：一个字节都不改
        assert_eq!(
            storage.ensure_config_file(None).unwrap(),
            (storage.config_file(), false)
        );
        assert_eq!(
            storage.ensure_global_memory_file().unwrap(),
            (storage.global_memory(), false)
        );
        assert!(
            std::fs::read_to_string(storage.config_file())
                .unwrap()
                .contains("legacy-model")
        );
        assert_eq!(
            std::fs::read_to_string(storage.global_memory()).unwrap(),
            "旧记忆"
        );

        let _ = std::fs::remove_dir_all(&root);
        match old_dir {
            Some(v) => set_env("PIE_HOME", v),
            None => unset_env("PIE_HOME"),
        }
        match old_config {
            Some(v) => set_env("PIE_CONFIG_FILE", v),
            None => unset_env("PIE_CONFIG_FILE"),
        }
    }

    #[test]
    fn ensure_global_memory_seeds_once_and_never_overwrites() {
        let dir = std::env::temp_dir().join(format!("pie-memory-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let storage = Storage::at(&dir);

        storage.ensure_global_memory();
        let path = storage.global_memory();
        let text = std::fs::read_to_string(&path).expect("种子文件已写入");
        // 种子正文不带一级标题：拼进 system prompt 时外层已经有「## 全局记忆（路径）」
        // 那一行 + 围栏，再来个 `# 全局记忆` 就是重复的两级标题。
        assert!(text.starts_with("跨项目的持久记忆"), "{text}");
        assert!(!text.contains("# 全局记忆"), "别带一级标题：{text}");
        assert!(text.contains("## 编码风格／工具链"), "带分类骨架：{text}");
        assert!(text.contains("说明段落不要删除"), "{text}");

        // 已有内容绝不能被动（这是用户自己的记忆文件）
        std::fs::write(&path, "我的记忆").unwrap();
        storage.ensure_global_memory();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "我的记忆");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ensure_global_memory_reports_whether_it_created_the_file() {
        let dir = std::env::temp_dir().join(format!("pie-memory-report-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let storage = Storage::at(&dir);

        // 数据根不存在：连父目录一起建，并报「已创建」
        let (path, created) = storage.ensure_global_memory_file().expect("写种子");
        assert!(created, "第一次要报已创建");
        assert_eq!(path, storage.global_memory());
        assert_eq!(path, dir.join("memory.md"), "落在数据根上，不是 ~/.pie");
        assert!(path.exists());

        // 再跑一次：文件已在，报「已存在」且内容不动
        std::fs::write(&path, "我的记忆").unwrap();
        let (_, created) = storage.ensure_global_memory_file().expect("再跑一次");
        assert!(!created, "已存在就不算新建");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "我的记忆");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `pie setup` 建目录 + 拿 Python 环境（`exec` 要用；建不成就告警，不算失败）。
    #[test]
    fn setup_creates_dirs_without_presetting_python() {
        let dir = std::env::temp_dir().join(format!("pie-setup-dirs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let storage = Storage::at(&dir);

        let report = storage.setup(None, false);
        for path in [
            storage.root.clone(),
            storage.sessions(),
            storage.files(),
            storage.extensions(),
        ] {
            assert!(path.is_dir(), "该建出来：{}", path.display());
        }
        assert!(
            report.dirs.iter().any(|(p, _)| p == &storage.sessions()),
            "报告里该列出会话目录：{:?}",
            report.dirs
        );

        // 幂等：再跑一次，一个都不该报「新建」
        let again = storage.setup(None, false);
        assert!(
            again.dirs.iter().all(|(_, created)| !created),
            "第二次不该再建：{:?}",
            again.dirs
        );

        // **不预设 Python 环境**（2026-12-09）：`envs/` 一个目录都不该建出来。
        assert!(
            !storage.envs().exists(),
            "`pie setup` 不该再建 venv：{}",
            storage.envs().display()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `pie setup` 的**落点**跟配置层级同一条优先级：作用域层只放覆盖层样板（全注释），
    /// 完整默认写进全局根（底座）—— 否则全局那份真配置会被默认值整份盖掉。
    #[test]
    fn setup_writes_a_comment_only_overlay_in_the_scope_and_full_defaults_in_global() {
        let _g = ENV_LOCK.lock_ok();
        let old = std::env::var_os("PIE_CONFIG_FILE");
        unset_env("PIE_CONFIG_FILE");
        let base = std::env::temp_dir().join(format!("pie-setup-overlay-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let storage = Storage::at_split(base.join("ws/.pie"), base.join("global"));

        let (scope_path, created) = storage.setup(None, false).config_file.expect("写配置");
        assert_eq!(
            scope_path,
            storage.root.join("config.toml"),
            "报的是作用域那份"
        );
        assert!(created, "第一次该新建");

        // 底座：全局那份是**完整默认**（有真实键）
        let global_text =
            std::fs::read_to_string(storage.global.join("config.toml")).expect("全局底座");
        let global: toml::Value = toml::from_str(&global_text).expect("底座得是合法 TOML");
        assert!(
            global.as_table().is_some_and(|t| t.contains_key("model")),
            "全局那份该是完整默认：{global_text}"
        );

        // 作用域那份：全是注释 → 解析出来是空表（所以一个键都不会盖住全局）
        let scope_text = std::fs::read_to_string(storage.root.join("config.toml")).unwrap();
        let scope: toml::Value = toml::from_str(&scope_text).expect("样板本身得是合法 TOML");
        assert!(
            scope.as_table().is_some_and(toml::Table::is_empty),
            "作用域样板不能有生效的键：{scope_text}"
        );

        // 幂等：再跑一次不重建、也不改内容
        let (_, again) = storage.setup(None, false).config_file.expect("再跑");
        assert!(!again, "已存在不该算新建");
        assert_eq!(
            std::fs::read_to_string(&scope_path).unwrap(),
            scope_text,
            "已有文件一律不动"
        );

        match old {
            Some(v) => set_env("PIE_CONFIG_FILE", v),
            None => unset_env("PIE_CONFIG_FILE"),
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    /// `--global`：连目录带配置全写全局根，作用域根一个字节都不建。
    #[test]
    fn setup_global_writes_everything_into_the_global_root() {
        let _g = ENV_LOCK.lock_ok();
        let old = std::env::var_os("PIE_CONFIG_FILE");
        unset_env("PIE_CONFIG_FILE");
        let base = std::env::temp_dir().join(format!("pie-setup-global-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let storage = Storage::at_split(base.join("ws/.pie"), base.join("global"));

        let report = storage.setup(None, true);
        let (path, created) = report.config_file.expect("写配置");
        assert_eq!(path, storage.global.join("config.toml"));
        assert!(created);
        assert!(
            report
                .dirs
                .iter()
                .any(|(p, _)| p == &storage.global.join("sessions")),
            "目录该建在全局根：{:?}",
            report.dirs
        );
        assert_eq!(
            report.memory.expect("记忆").0,
            storage.global.join("memory.md"),
            "记忆永远在全局根"
        );
        assert!(
            !storage.root.exists(),
            "作用域根不该被建出来：{}",
            storage.root.display()
        );

        match old {
            Some(v) => set_env("PIE_CONFIG_FILE", v),
            None => unset_env("PIE_CONFIG_FILE"),
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    /// `-c` 显式给了文件：只写那一份，不另外建底座、也不碰作用域样板。
    #[test]
    fn setup_with_an_explicit_config_file_writes_only_that_one() {
        let base = std::env::temp_dir().join(format!("pie-setup-explicit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let storage = Storage::at_split(base.join("ws/.pie"), base.join("global"));
        let explicit = base.join("custom.toml");

        let (path, created) = storage
            .setup(Some(&explicit), false)
            .config_file
            .expect("写配置");
        assert_eq!(path, explicit);
        assert!(created && explicit.is_file());
        assert!(
            !storage.global.join("config.toml").exists(),
            "显式指定时不该顺手建全局底座"
        );
        assert!(
            !storage.root.join("config.toml").exists(),
            "也不该建作用域样板"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn ensure_config_file_writes_defaults_once_and_keeps_existing() {
        // 断言里要比 `env_api_key()` / `env_base_url()`：这两项会被其它用例改，得拿住锁
        let _g = ENV_LOCK.lock_ok();
        let dir = std::env::temp_dir().join(format!("pie-setup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let storage = Storage::at(&dir);
        // 不给显式路径 → 落在数据根上（`-c` / `PIE_CONFIG_FILE` 才会把它指到别处）；
        // 空 / 全空白的环境变量与空 `-c` 一律当没给
        assert_eq!(storage.resolve_config_file(None), dir.join("config.toml"));
        let old_env = std::env::var_os("PIE_CONFIG_FILE");
        for blank in ["", "  "] {
            set_env("PIE_CONFIG_FILE", blank);
            assert_eq!(
                storage.resolve_config_file(None),
                dir.join("config.toml"),
                "`PIE_CONFIG_FILE={blank:?}` 不是个能用的路径 → 当没设"
            );
        }
        match old_env {
            Some(v) => set_env("PIE_CONFIG_FILE", v),
            None => unset_env("PIE_CONFIG_FILE"),
        }
        assert_eq!(
            storage.resolve_config_file(Some(Path::new(""))),
            dir.join("config.toml"),
            "`-c \"\"` 同理"
        );
        // 父目录故意不存在：`pie setup` 要能把数据根一起建出来
        let path = dir.join("nested").join("config.toml");

        let (written, created) = storage.ensure_config_file(Some(&path)).expect("写默认配置");
        assert_eq!(written, path);
        assert!(created);
        // 写出来的必须能读回来（默认值往返，不是一份手写样板）
        let (back, _) = Config::load(Some(&path), None).expect("读回默认配置");
        let dflt = Config::default();
        assert_eq!(back.model, dflt.model);
        // 环境变量优先：`OPENAI_BASE_URL` 设了就用它，没设才用文件里的默认值
        assert_eq!(
            back.base_url,
            env_base_url().unwrap_or_else(|| dflt.base_url.clone())
        );
        // 例外：默认 key 就是空串（不内置），而「空串 = 没设」→ `OPENAI_API_KEY` 兜底
        // （这一行**不写进文件**：写出来像「配了个空 key」，排版见 `render()`）
        assert!(dflt.api_key.is_empty());
        let written_text = std::fs::read_to_string(&path).unwrap();
        assert!(
            !written_text
                .lines()
                .any(|line| line.starts_with("api_key =")),
            "空 key 不落地：\n{written_text}"
        );
        assert_eq!(back.api_key, env_api_key().unwrap_or_default());
        assert_eq!(back.reserved_tokens, dflt.reserved_tokens);
        assert_eq!(back.context_window, dflt.context_window);
        assert_eq!(back.tui.lean, dflt.tui.lean);

        // 已存在：原样保留，报「已存在」
        std::fs::write(&path, "model = \"mine\"\n").unwrap();
        let (_, created) = storage.ensure_config_file(Some(&path)).expect("再跑一次");
        assert!(!created, "已存在就不算新建");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "model = \"mine\"\n"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 三份运行时提示词文件的解析只有一条路：`Storage::prompt_file_at(dir, name)`；
    /// 项目根 = 从 cwd 往上第一个含 `project_root_markers`（默认 `.git`）的目录，**不越过去**。
    #[test]
    fn prompt_files_resolve_from_project_root_then_cwd() {
        let _cwd = cwd_guard(); // cwd 与 env 共用一个锁（见 cwd_guard 的注释）
        let saved = std::env::current_dir().unwrap();
        let base = std::env::temp_dir().join(format!("pie-prompts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("proj");
        let nested = root.join("a/b");
        std::fs::create_dir_all(nested.join("notes")).unwrap();
        std::fs::write(root.join("AGENTS.md"), "项目说明").unwrap();
        std::fs::write(root.join("MEMORY.md"), "项目记忆").unwrap();
        std::fs::write(nested.join("notes/deep.md"), "cwd 下的相对子路径").unwrap();
        let storage = Storage::at(base.join("data"));
        let root = root.canonicalize().unwrap();
        let nested = nested.canonicalize().unwrap();

        // 从起点往上找**标记**（默认 `.git`）：项目根 = 含 `.git` 的那层
        std::fs::create_dir_all(root.join(".git")).unwrap();
        let markers = default_project_root_markers();
        assert_eq!(project_root_at(&nested, &markers), Some(root.clone()));
        let agents = storage.agents_file_at(&root).expect("AGENTS.md 在项目根");
        assert_eq!(agents.path, root.join("AGENTS.md"));
        assert_eq!(agents.text, "项目说明");
        assert_eq!(storage.project_memory_at(&root).unwrap().text, "项目记忆");
        // 没有就是没有（不是空串、也不是凭空拼一个路径）
        assert!(storage.system_file_at(&root).is_none());
        assert!(storage.prompt_file_at(&root, "NOTHERE.md").is_none());
        // 绝对路径直接用
        let abs = nested.join("notes/deep.md");
        assert_eq!(
            storage
                .prompt_file_at(&root, abs.to_str().unwrap())
                .unwrap()
                .text,
            "cwd 下的相对子路径"
        );
        // **没有标记 → 没有项目根**（不是“越界往上找”）：上层 `MEMORY.md` 一概不看
        // 先把刚建的那个 `.git` 拆了 —— 不然标记还在，“无标记”这个前提就不成立。
        std::fs::remove_dir(root.join(".git")).unwrap();
        std::fs::write(nested.join("MEMORY.md"), "深的记忆").unwrap();
        assert_eq!(
            project_root_at(&nested, &markers),
            None,
            "没有标记 = 没有项目根"
        );
        // 自定义标记：`Cargo.toml` 也算
        std::fs::write(nested.join("Cargo.toml"), "[package]\nname=\"x\"\n").unwrap();
        let custom = vec!["Cargo.toml".to_string()];
        assert_eq!(project_root_at(&nested, &custom), Some(nested.clone()));
        // 空数组 = 关掉自动查找
        assert_eq!(project_root_at(&nested, &[]), None);

        std::env::set_current_dir(&saved).unwrap();
        let _ = std::fs::remove_dir_all(&base);
    }

    /// `write_file` 是**覆盖**语义；`store` 仍是内容寻址
    /// （同名不重写）。两者共用同一个原子写实现 —— ⚠ 拿 `store` 写 `session.jsonl`，第二次保存会**静默不更新**。
    #[test]
    fn write_file_overwrites_while_store_stays_content_addressed() {
        let dir = std::env::temp_dir().join(format!("pie-write-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let storage = Storage::at(&dir);
        let path = storage.session_dir("chat-1").join("test-data");
        storage.write_file(&path, b"one").unwrap();
        storage.write_file(&path, b"two").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"two", "第二次要生效");

        let blob = storage
            .store(
                None,
                StoreType::Blob {
                    data: b"same",
                    ext: ".png",
                },
            )
            .unwrap();
        let again = storage
            .store(
                None,
                StoreType::Blob {
                    data: b"same",
                    ext: ".png",
                },
            )
            .unwrap();
        assert_eq!(blob, again, "同内容 → 同路径（已存在就不动）");
        assert_eq!(std::fs::read(&again).unwrap(), b"same");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn raw_store_rejects_path_prefixes() {
        let dir = atomic_dir("raw-prefix");
        let storage = Storage::at(&dir);
        for prefix in ["../outside", r"..\outside", "sub/dir", "C:relative"] {
            assert!(
                storage
                    .store(
                        Some(&dir),
                        StoreType::Raw {
                            prefix,
                            body: "body"
                        }
                    )
                    .is_err()
            );
        }
        assert!(entries(&dir).is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn store_does_not_reuse_damaged_content() {
        let dir = atomic_dir("damaged");
        let storage = Storage::at(&dir);
        let store = || storage.store(Some(&dir), StoreType::Window("good"));
        let path = store().unwrap();
        std::fs::write(&path, b"oops").unwrap();
        assert!(store().is_err());
        assert_eq!(std::fs::read(path).unwrap(), b"oops");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// 一个空目录（用例自己清）：`<tmp>/pie-atomic-<name>-<pid>`。
    fn atomic_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pie-atomic-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 目录里的条目名（排好序，方便整份断言）。
    fn entries(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    /// 原子写：新文件 → 内容对，且目录里**只有它**（临时件已经 rename 掉）。
    #[test]
    fn write_atomic_creates_file_without_leftovers() {
        let dir = atomic_dir("create");
        let path = dir.join("a.md");
        write_atomic(&path, b"hi\n").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"hi\n");
        assert_eq!(entries(&dir), vec!["a.md".to_string()], "临时件不能留");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 覆盖已有的可执行文件：内容换掉、**mode 保住**（不然 `edit` 一下脚本就不能跑了 ——
    /// rename 上去的是 `File::create` 的默认 mode，不是原文件的）。
    #[cfg(unix)]
    #[test]
    fn write_atomic_overwrite_keeps_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = atomic_dir("mode");
        let path = dir.join("run.sh");
        std::fs::write(&path, "old\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();

        write_atomic(&path, b"new\n").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new\n");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o755, "覆盖写要沿用原来的 mode");
        assert_eq!(entries(&dir), vec!["run.sh".to_string()], "临时件不能留");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 失败路径：父目录不存在 → `Err`（**不**替调用方建目录），且半截文件 / 临时件都不留。
    #[test]
    fn write_atomic_fails_when_parent_missing() {
        let dir = atomic_dir("noparent");
        let path = dir.join("missing/sub/a.md");
        assert!(write_atomic(&path, b"hi").is_err(), "父目录不存在要报错");
        assert!(!path.exists(), "不能留下半截文件");
        assert!(entries(&dir).is_empty(), "临时件也不能留");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `write_swap`（缓存用的、不 fsync 的那份）：照样是「临时件 + rename」——
    /// 新文件内容对、覆盖旧文件生效、临时件不留。
    #[test]
    fn write_swap_replaces_atomically_without_leftovers() {
        let dir = atomic_dir("swap");
        let path = dir.join(".runtime");
        write_swap(&path, b"{\"pid\":1}").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"{\"pid\":1}");
        assert_eq!(entries(&dir), vec![".runtime".to_string()], "临时件不能留");
        // 覆盖已有文件
        write_swap(&path, b"{\"pid\":2}").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"{\"pid\":2}");
        assert_eq!(entries(&dir), vec![".runtime".to_string()]);
        // 失败路径与 `write_atomic` 同口径：不建父目录、不留半截
        assert!(write_swap(&dir.join("missing/sub/x"), b"hi").is_err());
        assert!(entries(&dir).iter().all(|n| n == ".runtime"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 一个会话 = 一个目录：各个落点全在它下面（`Storage` 是**唯一**的路径来源，没有 `SessionDirs`）。
    #[test]
    fn session_paths_live_under_one_directory() {
        let storage = Storage::at("/tmp/pie-root");
        let dir = storage.session_dir("chat-1");
        assert_eq!(dir, PathBuf::from("/tmp/pie-root/sessions/chat-1"));
        assert_eq!(storage.session_log("chat-1"), dir.join("session.jsonl"));
        assert_eq!(storage.session_context("chat-1"), dir.join("context"));
        assert_eq!(storage.session_windows("chat-1"), dir.join("windows"));
    }
}
