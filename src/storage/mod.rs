//! 数据存储：数据根（全局根 / 作用域根）怎么定、文件落在哪儿、怎么原子写。
//!
//! 从 `src/config.rs` 物理拆出来。**外部路径不变**：`config.rs` 把这里的符号原样 re-export，
//! `crate::config::Storage` / `crate::config::scope_dir` 这些老路径继续可用。
//!
//! 边界：这里只管「用户数据放哪儿、怎么落盘」+「项目根怎么找」；配置的解析 / 默认值在
//! [`crate::config`]，提示词分层在 [`crate::prompt`]。

use std::path::{Path, PathBuf};

use crate::config::{Config, ConfigError, hash_id, safe_ext};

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

/// 测试专用：把进程级 `PIE_HOME` 改来改去的用例共用这一把锁（跨模块串行化，
/// 否则 `context` / `llm` 两边的测试并行跑会互相覆盖环境变量）。
#[cfg(test)]
pub static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// 测试专用：改环境变量。
///
/// 2024 edition 起 `std::env::set_var` 是 `unsafe`（多线程下 `setenv` 本身不是线程安全的）——
/// 本仓改 env 的用例都持 [`ENV_LOCK`]，所以把那一层 unsafe 收在这里一处，调用点只写
/// `set_env("PIE_HOME", &dir)`。
#[cfg(test)]
pub fn set_env(key: &str, value: impl AsRef<std::ffi::OsStr>) {
    // SAFETY: 调用点都持有 `ENV_LOCK`（见上）
    unsafe { std::env::set_var(key, value) };
}

/// 测试专用：删环境变量，前置条件同 [`set_env`]。
#[cfg(test)]
pub fn unset_env(key: &str) {
    // SAFETY: 调用点都持有 `ENV_LOCK`（见 [`set_env`]）
    unsafe { std::env::remove_var(key) };
}

// ---------------------------------------------------------------- Storage

/// 数据存储：一个 root + 四个子目录 + 内容寻址落盘（[`Storage::store`]）。
///
/// **唯一职责是「用户数据放哪儿、怎么落盘」**（`config` 是底层，谁都能拿来用）。默认 root 来自
/// [`Storage::from_env`]（`PIE_HOME` → 当前目录下的 `.pie` → `~/.pie`）；测试用 [`Storage::at`]
/// 注入临时 root —— 不必再动进程级 `PIE_HOME`。
#[derive(Clone, Debug)]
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
        Self::from_env()
    }
}

/// 落盘请求：写哪个子目录、名字怎么起，都在这层定。
///
/// 三种都**内容寻址**（名字里都是 sha256 前 16 位：同内容 ⇒ 同名字 ⇒ 已存在则不动、只落一份）；
/// 区别只在目录、前缀与权限。⚠ `Window`（`/clear` 归档）本来名字带 unix 秒「每次新建」，2026-09-29
/// 起改成内容寻址——同名 ⇒ 同内容，重复归档同一段内容不会多出文件（"什么时候清的"由会话流水的
/// `ts` 记着）。
pub enum StoreType<'a> {
    /// 附件副本（图 / 文档）→ `files/`：`file-<hash><ext>`（0o600、原子写）。
    ///
    /// `ext` **由调用方给**（带点：`".png"` / `".pdf"`；不在 [`safe_ext`] 白名单里就落 `.bin`）：
    /// `store()` 只管把字节内容寻址地存一份 —— 文本与二进制在它眼里没有分叉，唯一的分叉就是扩展名。
    /// **只有它留扩展名**：那是用户数据（可能被双击 / 拖出去打开），扩展名是"格式"的唯一载体。
    Blob { data: &'a [u8], ext: &'a str },
    /// 压缩落盘文本 → `context/`：`<prefix>-<hash>`（`prefix` = 工具名 / `turn` / `session`）。
    Raw { prefix: &'a str, body: &'a str },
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

impl Storage {
    /// 从环境解析默认 root：`PIE_HOME` → 当前目录下的 `.pie`（存在即用）→ `~/.pie`。
    ///
    /// **顺手把 root 建出来**：`PIE_HOME` 指到还不存在的目录也照用（用户说“用它”就是用它，
    /// 缺了就建 —— 不然读类子命令会对着一个不存在的路径说“没有东西”）。建不了只当没建成
    /// （没有结果位可用）：真正要写盘的地方会报带路径的错。
    ///
    /// 目录**已经存在就照原样用**（哪怕里面是上一版 pie 的旧配置 / 旧会话）：不迁移、不清空，
    /// 各写入点只补缺的（`ensure_config_file` / `ensure_global_memory_file` 不覆盖已有文件）。
    pub fn from_env() -> Self {
        let global = global_dir();
        let root = scope_dir(&global, default_workspace().as_deref());
        let _ = std::fs::create_dir_all(&root);
        Self { root, global }
    }

    /// 已知 workspace 之后**重新定作用域根**（`-w` / SDK 设了 workspace 时调）。
    ///
    /// 为什么不在 `from_env` 里一次算完：workspace 是**配置算出来的**（`project_root_markers`
    /// 可配、`-w` 可显式给），而配置又要先知道存储位置 —— 鸡生蛋。所以先按默认 markers 猜一次，
    /// 拿到真 workspace 再纠正。
    pub fn resync_scope(&mut self, workspace: Option<&Path>) {
        let root = scope_dir(&self.global, workspace);
        if root != self.root {
            let _ = std::fs::create_dir_all(&root);
            self.root = root;
        }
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

    /// 一个会话的目录：`<root>/sessions/<id>/`（id 就是目录名）。
    pub fn session_dir(&self, id: &str) -> PathBuf {
        self.sessions().join(id)
    }

    /// **老会话**的元数据：`<id>/meta.json`（已退场）。新会话的用量 / 标题 / 工具状态都在
    /// `session.jsonl` 里，这个路径只为读老会话而存在。
    pub fn session_meta(&self, id: &str) -> PathBuf {
        self.session_dir(id).join("meta.json")
    }

    /// **老会话**的消息文件：`<id>/messages.jsonl`（新会话一行一条 entry 在 `session.jsonl`）。
    pub fn session_messages(&self, id: &str) -> PathBuf {
        self.session_dir(id).join("messages.jsonl")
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

    /// 配置文件：`<root>/config.toml`（`-c` / `PIE_CONFIG_FILE` 能改到别处，见
    /// [`Storage::resolve_config_file`]）。
    /// 配置文件路径：**先找到先用**（作用域根 → 全局根）；都没有 → 全局根那份（新建落点）。
    ///
    /// “先找到先用”是一条短路规则：第一个存在的 `config.toml` 就是全部，不与后面的合并。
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
            StoreType::Blob { data, ext } => {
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

    /// **覆盖写**一个文件（先写同目录临时件再 rename）：会话的 `session.jsonl` 这类**可变**
    /// 文件走这条。
    ///
    /// 与 [`Storage::store`] 的分界：那边是「名字代表内容 —— 同内容只落一份、已存在就不动」，
    /// 这边是「名字代表身份 —— 每次覆盖」。⚠ 拿 `store` 写 `session.jsonl`，第二次保存会**静默不更新**。
    pub fn write_file(&self, path: &Path, body: &[u8]) -> std::io::Result<()> {
        self.write_bytes(path, body, Some(0o600))
    }

    /// 内容寻址落盘用：**已存在则不动**（同名 ⇒ 同内容）。`mode` 只在 unix 生效（图片副本是用户数据 → 0o600）。
    fn write_atomic(&self, path: &Path, body: &[u8], mode: Option<u32>) -> std::io::Result<()> {
        if path.exists() {
            return Ok(());
        }
        self.write_bytes(path, body, mode)
    }

    /// 原子写本身：先写**同目录**临时件再 rename（读者不会看到写了一半的文件）。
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
        let tmp = dir.join(format!(
            ".{}.tmp-{}",
            path.file_name().unwrap_or_default().to_string_lossy(),
            std::process::id()
        ));
        std::fs::write(&tmp, body).map_err(|e| with_path(&tmp, e))?;
        #[cfg(unix)]
        if let Some(mode) = mode {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode));
        }
        #[cfg(not(unix))]
        let _ = mode;
        std::fs::rename(&tmp, path).map_err(|e| with_path(path, e))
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
    ///      写一份**全注释的覆盖层样板**（原因见 [`OVERLAY_TEMPLATE`]）。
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
        config.save()?;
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
        std::fs::write(&path, include_str!("../../prompts/memory.md"))?;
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
# [compaction]           # 这个仓库里允许自动压缩
# auto = true
#
# [tools.task]           # 这个仓库的 subagent 池子上限
# _max_workers = 4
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
/// 只用于**配置还没读出来之前**猜一次作用域根；真正的 workspace（含 `-w`）由 `Config` 定，
/// 之后 `Storage::resync_scope` 纠正。
fn default_workspace() -> Option<PathBuf> {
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
mod tests;
