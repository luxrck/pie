//! 配置层：从 `~/.pie/config.toml` 读取 + 组装分层 system prompt。
//!
//! 默认值、文件名、以及「从 cwd 向上找项目根」的提示词解析规则都收敛在这里。
//!
//! 迁移取舍：只保留**当前**的配置形状 + 少量仍在用的容错，不背历史键迁移链
//! （早期那版 load() 里那一大堆 max_tokens→reserved_tokens、compress_tools→compaction … 已不再维护）。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};

// ---------------------------------------------------------------- 常量
//
// ⚠ 默认值**不在这里开 `DEFAULT_*` 常量**：类型自己有 `Default`（`impl Default for Config` /
// `CompactionConfig` / …），值就写在那儿 —— 一处定义、改一处。这里只留**跨模块要用的**东西：
// `THINKING_LEVELS`（`-t` 的合法值，TUI 的 `/thinking` 候选从它派生）、`REASONING_NONE`
//（CLI 的 `-t off` 归一）、以及提示词文件名（`Storage::prompt_file` / `build_system_prompt`
// 两处共用）。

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

// ---------------------------------------------------------------- 路径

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
/// `repl` 的解释器路径与 `[python]` 段都走这里（**不是 shell，不做变量展开**）。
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

    /// Python 环境目录：`<root>/envs/`（`pie setup` 用 uv 建环境就建在这里）。
    pub fn envs(&self) -> PathBuf {
        self.root.join("envs")
    }

    /// 默认 Python 环境：`<root>/envs/base`（`repl` 与 Python 工具共用同一个）。
    pub fn base_env(&self) -> PathBuf {
        self.envs().join("base")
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

    /// 上面那个环境的解释器（Windows 是 `Scripts/python.exe`）。
    pub fn base_env_python(&self) -> PathBuf {
        let rel = if cfg!(windows) {
            "Scripts/python.exe"
        } else {
            "bin/python"
        };
        self.base_env().join(rel)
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
    /// 全是内容寻址的：同内容只落一份，已存在则不动），要 hash 段用 [`hash_of`]。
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
    // 三样都在这一层：默认配置文件、全局记忆种子、`envs/base`（`repl` 与 Python 工具共用的解释器）。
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
        std::fs::write(&path, include_str!("../prompts/memory.md"))?;
        Ok((path, true))
    }

    /// 确保默认 Python 环境 `envs/base` 可用（`pie setup` 调）：没有 uv 或建不成就**回一句告警文案**
    /// （`Err`），setup 不该因此失败。
    ///
    /// ⚠ **只有 `repl` feature 才需要它**（2026-12 起）：Python 工具那条路已随 `pyplugin` 退役，
    /// bin / wasm 工具都是自带运行时的可执行文件或组件 —— 默认构建里 Python 唯一消费者就是 `repl`。
    /// 所以没开 feature 时这一项直接跳过，一个 venv 都不建（别为一个没编进来的功能装 3 个包）。
    ///
    /// 幂等：venv 已在就不建；默认那三样（`IPython` / `httpx2` / `matplotlib`）都在就不装
    /// （用户自己的依赖自己 `uv pip install --python <环境>/bin/python …` 装进这个环境）。
    #[cfg(feature = "repl")]
    pub fn ensure_base_env(&self) -> Result<String, String> {
        // 默认依赖只这三样，缺哪样装哪样（**都是 `repl` 用的**：Python 工具那条路已随 pyplugin 退役）：
        //   IPython    —— `repl` 跑的就是它（系统 python3 通常没有）；
        //   httpx2     —— repl 里 import 就用得上（httpx 已停维护，那是它在新环境里的包名）；
        //   matplotlib —— `repl` 里画的 figure 能随结果回传、界面直接显示。
        const PACKAGES: [(&str, &str); 3] = [
            ("IPython", "ipython"),
            ("httpx2", "httpx2"),
            ("matplotlib", "matplotlib"),
        ];
        let python = self.base_env_python();
        let uv_ok = std::process::Command::new("uv")
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !uv_ok {
            return Err(format!(
                "没找到可用的 uv：装上 uv 后重跑 `pie setup`，或手写 [python] interpreter（想用的解释器路径）\n  （venv 要建在 {}）",
                self.base_env().display()
            ));
        }

        let existed = python.exists();
        if !existed {
            let out = std::process::Command::new("uv")
                .arg("venv")
                .arg(self.base_env())
                .output()
                .map_err(|e| format!("跑 `uv venv` 失败: {e}"))?;
            if !out.status.success() {
                return Err(format!(
                    "`uv venv {}` 失败: {}",
                    self.base_env().display(),
                    String::from_utf8_lossy(&out.stderr).trim()
                ));
            }
        }

        // 探一次就知道缺哪几样（`uv pip install` 对已满足的是 no-op，探不出来就全装，不亏）。
        let modules: Vec<&str> = PACKAGES.iter().map(|(module, _)| *module).collect();
        let probe = format!(
            "import importlib.util as u\nprint(' '.join(m for m in {modules:?} if u.find_spec(m) is None))"
        );
        let missing: Vec<&str> = match std::process::Command::new(&python)
            .arg("-c")
            .arg(&probe)
            .output()
        {
            Ok(out) if out.status.success() => {
                let absent = String::from_utf8_lossy(&out.stdout);
                let absent = absent.trim();
                PACKAGES
                    .iter()
                    .filter(|(module, _)| absent.split_whitespace().any(|m| m == *module))
                    .map(|(_, pip)| *pip)
                    .collect()
            }
            _ => PACKAGES.iter().map(|(_, pip)| *pip).collect(),
        };
        let label = if existed { "已存在" } else { "已创建" };
        if missing.is_empty() {
            return Ok(format!(
                "{label}（ipython / httpx2 / matplotlib 都在）  {}",
                self.base_env().display()
            ));
        }
        let out = std::process::Command::new("uv")
            .args(["pip", "install", "--python"])
            .arg(&python)
            .args(&missing)
            .output()
            .map_err(|e| format!("跑 `uv pip install` 失败: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "{label} {}，但装 {} 失败（`repl` / Python 工具要它们）：{}\n  自己补：uv pip install --python {} {}",
                self.base_env().display(),
                missing.join(" / "),
                String::from_utf8_lossy(&out.stderr).trim(),
                python.display(),
                missing.join(" ")
            ));
        }
        Ok(format!(
            "{label} + 已装 {}  {}",
            missing.join(" / "),
            self.base_env().display()
        ))
    }

    /// 没开 `repl`：Python 环境这一项**整个跳过**（见上面那条注释）。
    #[cfg(not(feature = "repl"))]
    pub fn ensure_base_env(&self) -> Result<String, String> {
        Err("这个构建没开 `repl` feature，不需要 Python 环境（要就 `cargo install --features repl`）"
            .to_string())
    }

    /// `pie setup`：把数据根（[`pie_dir`] 的搜索结果）下缺的默认件补齐 —— 默认配置文件、
    /// 全局记忆种子、`envs/base`。**非交互**（只写默认值）、已存在一律不覆盖 → 幂等；
    /// 成败逐项交给调用方打印（见 [`SetupReport`]）。
    pub fn setup(&self, explicit_config: Option<&Path>, global: bool) -> SetupReport {
        let target = self.setup_target(global);
        SetupReport {
            dirs: target.ensure_dirs(),
            config_file: target.ensure_config_file(explicit_config),
            // 全局记忆**永远**在全局根（与落点无关）：仓库里各长一份种子就再也看不到真的了
            memory: target.ensure_global_memory_file(),
            python_env: target.ensure_base_env(),
        }
    }

    /// `pie setup` 的落点：默认**作用域根**（`<ws>/.pie` → `<cwd>/.pie`(存在) → 全局根，
    /// 与配置层级同一条优先级）；`global=true`（`--global`）强制落到全局根。
    ///
    /// 落点决定 `sessions/` / `files/` / `extensions/` / `envs/` / `config.toml` 写哪儿；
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
    /// 返回 `(路径, 是否这次新建)`。`envs/` 只在这个构建真需要 Python 时才算（见 [`Self::ensure_base_env`]）。
    pub fn ensure_dirs(&self) -> Vec<(PathBuf, bool)> {
        let mut want = vec![
            self.root.clone(),
            self.sessions(),
            self.files(),
            self.extensions(),
        ];
        // 用 `cfg!` 而不是 `#[cfg]`：没有 `repl` 的构建里那句 `push` 仍存在，所以 `mut` 不算多余。
        if cfg!(feature = "repl") {
            want.push(self.envs());
        }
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
    /// `envs/base` 的一句话结果（`Err` 只告警：`repl` / Python 工具没得用，不算 setup 失败）。
    pub python_env: Result<String, String>,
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
/// 消费方：图片副本的 id（`session.rs`，与 `Session.files` / `state.repl.images` 的键同形）、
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

/// `[python]` 段：Python 相关的东西放一处 —— `interpreter` 给 `repl`（`_python` 的默认值）。
/// 以前 Python 工具宿主也共用它，插件退役后只剩 `repl` 一个消费者。
#[derive(Deserialize, Clone, Debug, Default, Serialize)]
#[serde(default)]
pub struct PythonConfig {
    /// 解释器路径/命令（缺省：各消费者自己的默认 —— `python3`，Windows `python`）。
    /// 现在只有 `repl` 用它（插件宿主已随 pyplugin 退役）。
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
        crate::log::warn("配置里的 `vision` 已移除：图片投递改看 `[files] api` / `image_fallback`");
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
    /// `[python]`：解释器（现在只有 `repl` 用它）。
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

    /// 运行时属性（不落盘）：**cwd 层** —— CLI 设成进程 cwd（`$PWD`）。
    ///
    /// 为什么单独一个字段而不是让 `workspace` 兜底成 cwd：cwd 是「我此刻站在哪」，
    /// workspace 是「项目在哪」，两者可以不同（`-w` 指向别的目录时）。更要紧的是提示词层的
    /// 优先级要说得清：**cwd 层最具体，最后拼**（与 Codex「root → cwd 逐层」一致）。
    ///
    /// ⚠ SDK **不设**它：`Pie::at(ws)` 的库语义不该被调用方的进程 cwd 影响。
    #[serde(skip)]
    pub prompt_cwd: Option<PathBuf>,

    /// 运行时属性（不落盘）：`workspace` 是**显式给的**（`-w` / `Pie::at`）。
    /// `true` 时 `/cd` 不重找项目根（用户说了算）。
    #[serde(skip)]
    pub workspace_explicit: bool,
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
            prompt_cwd: None,
            workspace_explicit: false,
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
    ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

impl Config {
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
        config.workspace_explicit = true;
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
            None => return Self::load_overlay(&Storage::from_env()),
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
        // `[python] interpreter`（没显式写就用 `envs/base`）→ `repl` 的 `_python` 默认值。
        // 用户在 `[tools.repl] _python` 里显式写了就听用户的。
        if let Some(interpreter) = self.python_interpreter() {
            out.entry("repl".to_string())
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

    /// 解释器解析顺序：显式 `[python] interpreter` → `envs/base`（**存在才算**，`pie setup` 建的）
    /// → `None`（= 各消费者自己的默认：`python3` / Windows `python`）。
    ///
    /// `repl` 的 `_python` 取它（见 [`Self::tool_defaults`]）。
    pub fn python_interpreter(&self) -> Option<String> {
        if let Some(explicit) = &self.python.interpreter {
            return Some(explicit.clone());
        }
        let base = self.storage.base_env_python();
        base.exists().then(|| base.to_string_lossy().into_owned())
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

// ---------------------------------------------------------------- system prompt
/// 提示词分层取文件：**workspace（项目根）→ cwd**，含两端、按路径去重。
///
/// - `workspace` 是 cwd 的祖先 → 中间的每一层都算（与 Codex「root → cwd 逐层」一致），
///   这样才能出现「根 / 子目录各自有 AGENTS.md」；
/// - `workspace` 与 cwd 无关（`-w /other`）→ 就两层：`[workspace, cwd]`，workspace 在前；
/// - 只有一个 → 一层；都没有 → 空（只剩全局记忆）。
///
/// 顺序即优先级：**越靠后越具体**。SYSTEM.md / MEMORY.md 取**最后一份存在的**（覆盖），
/// AGENTS.md **逐层叠加**（说明性文件，多层的都要看）。
pub fn prompt_layers(config: &Config) -> Vec<PathBuf> {
    let ws = config.workspace.as_deref();
    let cwd = config.prompt_cwd.as_deref();
    match (ws, cwd) {
        (Some(ws), Some(cwd)) if cwd.starts_with(ws) => {
            let mut chain: Vec<PathBuf> = cwd
                .ancestors()
                .take_while(|dir| dir.starts_with(ws))
                .map(Path::to_path_buf)
                .collect();
            chain.reverse(); // ws → … → cwd
            chain
        }
        (Some(ws), Some(cwd)) => {
            let mut out = Vec::new();
            if ws != cwd {
                out.push(ws.to_path_buf());
            }
            out.push(cwd.to_path_buf());
            out
        }
        (Some(ws), None) => vec![ws.to_path_buf()],
        (None, Some(cwd)) => vec![cwd.to_path_buf()],
        (None, None) => Vec::new(),
    }
}

/// 组装 system prompt：**分节**（`preamble` / `project_context` / `memory` / `addendum` /
/// `runtime`）拼成一个字符串写进 `messages[0]`；分节与渲染都在 [`SystemPrompt`]。
///
/// 这里只留"渲染成字符串"这个兼容入口（测试与旧调用点用）。
///
/// 层级见 [`prompt_layers`]：`workspace`（项目根，`-w` 或自动找）→ cwd（CLI 独有）。
/// 每类文件的取法**故意不一样**（在 [`SystemPrompt::build`] 里实现）：
///   - `SYSTEM.md`（角色）：取**最深**一份，整份替换基础提示（多份无法叠加，且换人设是大事）；
///   - `AGENTS.md`（说明）：**逐层叠加**，根在前、cwd 在后（多层的约定都要满足）；
///   - `MEMORY.md`（记忆）：取**最深**一份（事实清单叠几份会互相矛盾，且越深越具体）；
///   - 全局 `<数据根>/memory.md` 永远注入，排在最前（`Config::memory = false` 时整节都不要）。
pub fn build_system_prompt(config: &Config) -> String {
    SystemPrompt::build(config).render()
}

// ---------------------------------------------------------------- system prompt 的分节

/// 角色基提示：`SYSTEM.md`（最深一份）/ `Config::system_prompt` / 内置 `prompts/system.md`。
pub const PREAMBLE: &str = "preamble";
/// 项目规则：`AGENTS.md` 逐层叠加，每份带 `path`（`AGENTS.override.md` 优先）。
pub const PROJECT_CONTEXT: &str = "project_context";
/// 记忆：全局 `<数据根>/memory.md` + 项目 `MEMORY.md`（最深一份），每份带 `path`。
/// `Config::memory = false` 时**这一节不存在**（连这两个文件都不读）。
pub const MEMORY: &str = "memory";
/// `Config::append_system_prompt`（用户配置追加的那几段）。
pub const ADDENDUM: &str = "addendum";
/// 运行时状态（现在只有 cwd）：每个回合开头按 [`runtime_state`] 重拼。
pub const RUNTIME: &str = "runtime";

/// 一节 prompt（落盘用；`name` 就是上面的常量）。
///
/// 为什么是"数组"而不是 pi 那种 JSON object：对象要靠 `preserve_order` 才能保证渲染顺序，
/// 而顺序是**语义**（`preamble` 必须在最前）。数组把顺序写进类型，不依赖 serde 特性。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Section {
    pub name: String,
    pub text: String,
}

/// 一份 system prompt：要么是按配置分层拼出来的分节，要么是调用方给的整份文本。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SystemPrompt {
    Built(Vec<(String, String)>),
    /// `chat(messages)` 开头的 system：**整份照抄**（无 tag、无 runtime 节，一个字都不加）。
    Verbatim(String),
}

impl SystemPrompt {
    /// 按当前配置组装（建会话 / `-r` / `/clear` / `/cd` 都走这里）。
    pub fn build(config: &Config) -> Self {
        let layers = crate::config::prompt_layers(config);

        // 基础提示：显式给的 > 分层里最深一份 `SYSTEM.md` > 内置兜底（编译期嵌入 →
        // 仓库根没有 `SYSTEM.md` 时也能单文件跑；本仓根就没有那个文件）。
        let base = config
            .system_prompt
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                layers
                    .iter()
                    .rev()
                    .find_map(|dir| config.storage.system_file_at(dir))
                    .map(|f| f.text)
            })
            .unwrap_or_default();
        let base = if base.trim().is_empty() {
            include_str!("../prompts/system.md").to_string()
        } else {
            base
        };

        let mut sections: Vec<(String, String)> = vec![(PREAMBLE.to_string(), base)];

        // AGENTS.md：逐层叠加（根 → cwd），**每份都带 path** —— 模型才能说清"这条出自哪个文件"。
        let agents: Vec<PromptFile> = layers
            .iter()
            .filter_map(|dir| config.storage.agents_file_at(dir))
            .filter(|f| !f.text.trim().is_empty())
            .collect();
        if !agents.is_empty() {
            sections.push((
                PROJECT_CONTEXT.to_string(),
                agents
                    .iter()
                    .map(|f| tagged_file("project_instructions", &f.path, &f.text))
                    .collect::<Vec<_>>()
                    .join("\n\n"),
            ));
        }

        // 记忆：全局那份永远在前，项目 `MEMORY.md` 取最深一份（叠几份会互相矛盾）。
        // `Config::memory = false` → 整节跳过（连读都不读：文件可能很大，而且这就是“不要记忆”的意思）。
        let mut memories: Vec<String> = Vec::new();
        if config.memory {
            let global = config.storage.global_memory();
            if let Ok(text) = std::fs::read_to_string(&global)
                && !text.trim().is_empty()
            {
                memories.push(tagged_file("memory_file", &global, &text));
            }
            if let Some(memory) = layers
                .iter()
                .rev()
                .find_map(|dir| config.storage.project_memory_at(dir))
                .filter(|f| !f.text.trim().is_empty())
            {
                memories.push(tagged_file("memory_file", &memory.path, &memory.text));
            }
        }
        if !memories.is_empty() {
            sections.push((MEMORY.to_string(), memories.join("\n\n")));
        }

        let addendum = config
            .append_system_prompt
            .iter()
            .filter(|s| !s.trim().is_empty())
            .cloned()
            .collect::<Vec<_>>()
            .join("\n\n");
        if !addendum.is_empty() {
            sections.push((ADDENDUM.to_string(), addendum));
        }

        sections.push((RUNTIME.to_string(), runtime_state()));
        Self::Built(sections)
    }

    /// 整份照抄（`chat(messages)` 开头的 `system`）。
    pub fn verbatim(text: impl Into<String>) -> Self {
        Self::Verbatim(text.into())
    }

    /// 是不是"整份照抄"那一档 —— 是的话**不要**再去碰 `runtime` 节 / 重建。
    pub fn is_verbatim(&self) -> bool {
        matches!(self, Self::Verbatim(_))
    }

    /// 读一节（`verbatim` 时只有 `preamble` 有内容）。
    pub fn get(&self, name: &str) -> Option<&str> {
        match self {
            Self::Verbatim(text) => (name == PREAMBLE).then_some(text.as_str()),
            Self::Built(sections) => sections
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, text)| text.as_str()),
        }
    }

    /// 换一节：有就替换，没有就追加（`verbatim` 时**什么都不做**，整份照抄的语义不能被改写）。
    ///
    /// `name` 收 `Into<String>`：回放日志里的 **section patch** 时名子是 `String`（见 `Entry::System`）。
    pub fn set(&mut self, name: impl Into<String>, text: impl Into<String>) {
        let Self::Built(sections) = self else {
            return;
        };
        let name = name.into();
        let text = text.into();
        match sections.iter_mut().find(|(n, _)| n == &name) {
            Some(slot) => slot.1 = text,
            None => sections.push((name, text)),
        }
    }

    /// 分节快照（落盘 / 诊断用）。
    ///
    /// `Verbatim` → `None`：整份照抄没有"节"的概念（与 pi 的 `forceSystemPrompt` 一致 ——
    /// 它住在 `content` 里，`sections` 为空）。
    pub fn sections(&self) -> Option<Vec<Section>> {
        match self {
            Self::Verbatim(_) => None,
            Self::Built(sections) => Some(
                sections
                    .iter()
                    .map(|(name, text)| Section {
                        name: name.clone(),
                        text: text.clone(),
                    })
                    .collect(),
            ),
        }
    }

    /// 从落盘的分节还原（`Entry::System` 的重放走这条）。
    pub fn from_sections(sections: Vec<Section>) -> Self {
        Self::Built(
            sections
                .into_iter()
                .map(|s| (s.name, s.text))
                .collect::<Vec<_>>(),
        )
    }

    /// 渲染成写进 `messages[0]` 的那个字符串。
    pub fn render(&self) -> String {
        match self {
            Self::Verbatim(text) => text.clone(),
            Self::Built(sections) => sections
                .iter()
                .filter(|(_, text)| !text.trim().is_empty())
                .map(|(name, text)| {
                    if name == PREAMBLE {
                        text.trim_end().to_string()
                    } else {
                        format!("<{name}>\n{}\n</{name}>", text.trim_end())
                    }
                })
                .collect::<Vec<_>>()
                .join("\n\n"),
        }
    }
}

/// 一份带 `path` 前缀的文本：`<tag path="…">\n正文\n</tag>`。
fn tagged_file(tag: &str, path: &Path, text: &str) -> String {
    format!(
        "<{tag} path=\"{}\">\n{}\n</{tag}>",
        path.display(),
        text.trim_end()
    )
}

/// 运行时状态节的内容（**只是内容**，包不包 tag 由 [`SystemPrompt::render`] 决定）。
///
/// 只有 cwd：`read` / `edit` / `bash` 的相对路径都相对它，而它会中途变化（`/cd`），
/// 所以每个回合开头都要重拼（幂等：内容没变就逐字相同，服务端前缀缓存不失效）。
pub fn runtime_state() -> String {
    let cwd = std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "?".to_string());
    format!(
        "当前工作目录：{cwd}\n（`read` / `edit` / `bash` 的相对路径都相对它；它可能中途变化，别假设整段对话里不变。）"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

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
            .insert("task".to_string(), toml::Value::Table(toml::Table::new()));

        let table = config.to_table().expect("该能转成 TOML");
        let text = toml::to_string(&toml::Value::Table(table.clone())).expect("该能写成文本");
        let back: Config = toml::from_str(&text).expect("该能读回来");

        assert_eq!(back.model, "demo-1");
        assert!(!back.memory);
        assert_eq!(back.timeout_seconds, 600.0);
        assert_eq!(back.max_retries, 3);
        assert!(back.compaction.is_some(), "Some 该原样写出去");
        assert!(back.tools.contains_key("task"));
        // 运行时字段不进文件（否则子进程会被父的存储路径带跑）
        assert!(!text.contains("config_file"), "{text}");
        assert!(!text.contains("system_prompt"), "{text}");
    }

    /// 数据根目录：`PIE_HOME`（非空）→ `<cwd>/.pie`（存在才算）→ `<home>/.pie`。
    ///
    /// 只测「问环境」那两档：`<cwd>/.pie` 那档要改进程 cwd（会污染并行跑的用例），
    /// 而给 `pie_dir` 开注入参数是为了测试拆代码（不干）——那几行直接读代码。
    #[test]
    fn pie_dir_prefers_env_then_home() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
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
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner()); // cwd 与 env 共用一个锁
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
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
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
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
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
        let config = Config::load(None).expect("旧配置要能读");
        assert_eq!(config.model, "legacy-model");
        assert_eq!(config.storage.root, root);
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

    /// `fmt_local` 的日历换算钉住已知时刻：`TZ` 用 **POSIX 串**（`UTC0` / `CST-8`，不依赖 tzdata，
    /// 后者就是 UTC+8），并且**必须显式 `tzset()`**——glibc 的 `localtime_r` 不会自己重读 `TZ`。
    #[cfg(unix)]
    #[test]
    fn fmt_local_matches_known_instants() {
        // `libc` crate 只在 windows 那份里声明了 `tzset`（unix 那份没有）→ 自己声明
        unsafe extern "C" {
            fn tzset();
        }

        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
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

        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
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

    /// `[tui.task] render_prompt`：**默认值就是内置那份**，而且要**写进生成的配置**——
    /// 否则这个旋钮藏在代码里没人发现；写出来用户就能直接改。
    #[test]
    fn tui_task_render_prompt_defaults_to_the_builtin_and_is_written_out() {
        // 默认 = 内置那份
        let d = Config::default();
        assert_eq!(
            d.tui.task.render_prompt.as_deref(),
            Some(DEFAULT_RENDER_PROMPT)
        );

        // 生成的配置里能看得到那个值（而不是一个空表或注释）
        let text = Config::default().render();
        assert!(text.contains("[tui.task]"), "该有这一节：{text}");
        assert!(text.contains("render_prompt = "), "该有那个键：{text}");
        assert!(text.contains("固定三列"), "默认值该是内置那份：{text}");

        // 缺这个键 / 写了空串 → 仍然是内置那份（不能用旧配置把它弄没）
        let old: Config = toml::from_str("[tui]\nlean = false\n").unwrap();
        assert_eq!(
            old.tui.task.render_prompt.as_deref(),
            Some(DEFAULT_RENDER_PROMPT)
        );
        let blank: Config = toml::from_str("[tui.task]\nrender_prompt = \"\"\n").unwrap();
        assert_eq!(blank.tui.task.render_prompt.as_deref(), Some(""));

        // 真写了就解析得出来，且能原样写回
        let c: Config =
            toml::from_str("[tui.task]\nrender_prompt = \"\"\"按两行写，不要表格\"\"\"\n").unwrap();
        assert_eq!(
            c.tui.task.render_prompt.as_deref(),
            Some("按两行写，不要表格")
        );
        assert!(c.render().contains("按两行写，不要表格"), "{}", c.render());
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
    /// 后者是「`pie setup` 建了环境，`repl` 自动就用它」的那条线。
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
                .get("repl")
                .and_then(|t| t.get("_python"))
                .and_then(|v| v.as_str())
                .map(str::to_string)
        };
        assert_eq!(config.python_interpreter(), None);
        assert_eq!(repl_python(&config), None);

        // `envs/base` 存在 → 不写配置也用它（`pie setup` 建的就是它）
        let python = storage.base_env_python();
        std::fs::create_dir_all(python.parent().expect("bin/")).unwrap();
        std::fs::write(&python, "").unwrap();
        let base = python.to_string_lossy().into_owned();
        assert_eq!(config.python_interpreter(), Some(base.clone()));
        assert_eq!(
            repl_python(&config),
            Some(base),
            "repl 的 `_python` 默认要跟解释器解析同一条（一处配置、两处消费）"
        );

        // 显式配置最高优先
        config.python.interpreter = Some("~/my/python".to_string());
        assert_eq!(config.python_interpreter().as_deref(), Some("~/my/python"));
        assert_eq!(repl_python(&config), Some("~/my/python".to_string()));

        // 工具级 `_python` 仍然最高（用户显式写的那层）
        let mut table = toml::Table::new();
        table.insert("_python".to_string(), toml::Value::String("python3".into()));
        config
            .tools
            .insert("repl".to_string(), toml::Value::Table(table));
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

    /// `pie setup` 建目录 + **默认构建不碰 Python**（`repl` 关掉时连 uv 都不该找）。
    #[test]
    fn setup_creates_dirs_and_skips_python_without_repl() {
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

        // Python 环境：跟着 feature 走
        #[cfg(not(feature = "repl"))]
        {
            assert!(
                report.python_env.is_err(),
                "没开 `repl` 就不该建 venv：{:?}",
                report.python_env
            );
            assert!(
                !storage.envs().exists(),
                "连 `envs/` 都不该出现：{}",
                storage.envs().display()
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `pie setup` 的**落点**跟配置层级同一条优先级：作用域层只放覆盖层样板（全注释），
    /// 完整默认写进全局根（底座）—— 否则全局那份真配置会被默认值整份盖掉。
    #[test]
    fn setup_writes_a_comment_only_overlay_in_the_scope_and_full_defaults_in_global() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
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
        let scope_text = std::fs::read_to_string(&storage.root.join("config.toml")).unwrap();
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
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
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
        // ③ 空表不占版面；键序是「身份 → 行为 → 三张表」，不是字典序
        assert!(!text.contains("[python]"), "\n{text}");
        assert!(!text.contains("[tools]"), "\n{text}");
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

    #[test]
    fn ensure_config_file_writes_defaults_once_and_keeps_existing() {
        // 断言里要比 `env_api_key()` / `env_base_url()`：这两项会被其它用例改，得拿住锁
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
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
        let back = Config::load(Some(&path)).expect("读回默认配置");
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

    /// `Config::load(Some(p))` 的两种形态：**目录**（数据根 = 那个目录）与**文件**
    /// （数据根照环境算）；以及「显式给了却不存在」必须报错，不许静默退化成默认值。
    #[test]
    fn load_accepts_dir_or_file_and_never_silently_defaults() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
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
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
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

    /// 三份运行时提示词文件的解析只有一条路：`Storage::prompt_file_at(dir, name)`；
    /// 项目根 = 从 cwd 往上第一个含 `project_root_markers`（默认 `.git`）的目录，**不越过去**。
    #[test]
    fn prompt_files_resolve_from_project_root_then_cwd() {
        let _cwd = crate::config::cwd_guard(); // cwd 与 env 共用一个锁（见 cwd_guard 的注释）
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

    /// 提示词分层：`SYSTEM.md` / `MEMORY.md` 取**最深一份**（覆盖），`AGENTS.md` **逐层叠加**。
    #[test]
    fn prompt_layers_cover_roles_and_stack_agents() {
        let base = std::env::temp_dir().join(format!("pie-layers-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("proj");
        let sub = root.join("a/b");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(root.join("SYSTEM.md"), "根人设").unwrap();
        std::fs::write(root.join("AGENTS.md"), "根约定").unwrap();
        std::fs::write(root.join("MEMORY.md"), "根记忆").unwrap();
        std::fs::write(sub.join("AGENTS.md"), "子约定").unwrap();
        std::fs::write(sub.join("MEMORY.md"), "子记忆").unwrap();
        std::fs::write(sub.join("SYSTEM.md"), "子人设").unwrap();

        let config = Config {
            storage: Storage::at(base.join("data")),
            workspace: Some(root.clone()),
            prompt_cwd: Some(sub.clone()),
            // 记忆默认关：这个用例比的是「分层取哪份」，得显式打开。
            memory: true,
            ..Config::default()
        };
        assert_eq!(
            prompt_layers(&config),
            vec![root.clone(), root.join("a"), sub.clone()],
            "层 = 项目根 → … → cwd（含两端）"
        );
        let text = build_system_prompt(&config);
        assert!(text.starts_with("子人设"), "SYSTEM.md 取最深一份：{text}");
        assert!(!text.contains("根人设"), "浅的那份不叠加");
        assert!(
            text.contains("根约定") && text.contains("子约定"),
            "AGENTS.md 逐层叠加"
        );
        assert!(
            text.contains("子记忆") && !text.contains("根记忆"),
            "MEMORY.md 覆盖"
        );

        // 只有 cwd 一层（没有项目根）→ 只按 cwd 取，**不往上看**
        std::fs::write(base.join("MEMORY.md"), "上层记忆").unwrap();
        let config = Config {
            storage: Storage::at(base.join("data")),
            workspace: None,
            prompt_cwd: Some(root.clone()),
            ..Config::default()
        };
        assert_eq!(prompt_layers(&config), vec![root.clone()]);
        let text = build_system_prompt(&config);
        assert!(
            !text.contains("上层记忆"),
            "没有项目根就不再越界往上取：{text}"
        );

        // workspace 与 cwd 无关（`-w /other`）→ 两层，workspace 在前
        let other = base.join("other");
        std::fs::create_dir_all(&other).unwrap();
        let config = Config {
            storage: Storage::at(base.join("data")),
            workspace: Some(other.clone()),
            prompt_cwd: Some(sub.clone()),
            ..Config::default()
        };
        assert_eq!(prompt_layers(&config), vec![other, sub]);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn seeded_global_memory_lands_in_the_system_prompt() {
        let dir = std::env::temp_dir().join(format!("pie-memory-prompt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let storage = Storage::at(&dir);

        let config = Config {
            storage: storage.clone(),
            memory: true,
            ..Config::default()
        };
        // 按**路径**判有无：项目记忆里可能碰巧引用了「全局记忆」这几个字
        // （本仓 MEMORY.md 就写过）——拿那串当断言会自打脸。
        // 记忆块的头是 `<memory_file path="…">`（2026-11-30 分节化，最早是 `## 全局记忆（…）` + fence）。
        let marker = format!(
            "<memory_file path=\"{}\">",
            storage.global_memory().display()
        );
        let before = build_system_prompt(&config);
        assert!(!before.contains(&marker), "没文件就不拼这块");

        storage.ensure_global_memory();
        let after = build_system_prompt(&config);
        assert!(
            after.contains(&marker),
            "种子文件要进 system prompt：{after}"
        );
        assert!(after.contains("跨项目的持久记忆"), "连正文一起拼进去");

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

    /// `write_file` 是**覆盖**语义（会话的 `session.jsonl` 走这条）；`store` 仍是内容寻址
    /// （同名不重写）。两者共用同一个原子写实现 —— ⚠ 拿 `store` 写 `session.jsonl`，第二次保存会**静默不更新**。
    #[test]
    fn write_file_overwrites_while_store_stays_content_addressed() {
        let dir = std::env::temp_dir().join(format!("pie-write-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let storage = Storage::at(&dir);
        let path = storage.session_meta("chat-1");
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

    /// 一个会话 = 一个目录：五个落点全在它下面（`Storage` 是**唯一**的路径来源，没有 `SessionDirs`）。
    #[test]
    fn session_paths_live_under_one_directory() {
        let storage = Storage::at("/tmp/pie-root");
        let dir = storage.session_dir("chat-1");
        assert_eq!(dir, PathBuf::from("/tmp/pie-root/sessions/chat-1"));
        assert_eq!(storage.session_meta("chat-1"), dir.join("meta.json"));
        assert_eq!(
            storage.session_messages("chat-1"),
            dir.join("messages.jsonl")
        );
        assert_eq!(storage.session_context("chat-1"), dir.join("context"));
        assert_eq!(storage.session_windows("chat-1"), dir.join("windows"));
    }

    // ------------------------------------------------------------ system prompt 的分节

    mod prompt {
        use super::super::*;
        use std::path::Path;

        fn cfg(dir: &Path) -> Config {
            Config {
                storage: Storage::at(dir.join("data")),
                workspace: Some(dir.to_path_buf()),
                prompt_cwd: Some(dir.to_path_buf()),
                ..Config::default()
            }
        }

        /// `chat(messages)` 的整份覆盖：一个字都不加（没有 tag、没有 runtime）。
        #[test]
        fn verbatim_renders_as_is() {
            let mut prompt = SystemPrompt::verbatim("你是严格的评审");
            assert_eq!(prompt.render(), "你是严格的评审");
            assert!(prompt.is_verbatim());
            // 改不动（整份照抄的语义不能被 `set` 破坏）
            prompt.set(RUNTIME, "当前工作目录：/x");
            assert_eq!(prompt.render(), "你是严格的评审");
            assert_eq!(prompt.get(PREAMBLE), Some("你是严格的评审"));
            assert_eq!(prompt.get(RUNTIME), None);
        }

        /// 分节渲染：`preamble` 裸文本，其余包标签；空节整节省略。
        #[test]
        fn built_sections_render_with_tags_and_skip_empty() {
            let dir =
                std::env::temp_dir().join(format!("pie-prompt-render-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("SYSTEM.md"), "角色").unwrap();

            let prompt = SystemPrompt::build(&cfg(&dir));
            let text = prompt.render();
            assert!(
                text.starts_with("角色\n\n<runtime>"),
                "preamble 要裸：{text}"
            );
            assert!(text.contains("<runtime>\n当前工作目录："), "{text}");
            assert!(
                !text.contains("<project_context>"),
                "没 AGENTS.md 就不该有这节"
            );
            assert!(!text.contains("<memory>"), "没记忆文件就不该有这节");
            assert!(text.contains("<addendum>") == false);

            // 加一节 append → 出现在 runtime 之前（顺序 = 渲染顺序）
            let mut config = cfg(&dir);
            config.append_system_prompt = vec!["回复一律用中文".to_string()];
            let text = SystemPrompt::build(&config).render();
            let add = text.find("<addendum>").expect("有 append 就有这节");
            let run = text.find("<runtime>").expect("runtime 永远在");
            assert!(add < run, "addendum 在 runtime 之前：{text}");

            let _ = std::fs::remove_dir_all(&dir);
        }

        /// AGENTS.md 逐层叠加，**每份都带 path**；`AGENTS.override.md` 优先于 `AGENTS.md`。
        #[test]
        fn project_context_carries_paths_and_override_wins() {
            let dir =
                std::env::temp_dir().join(format!("pie-prompt-agents-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let sub = dir.join("a");
            std::fs::create_dir_all(&sub).unwrap();
            std::fs::write(dir.join("AGENTS.md"), "根约定").unwrap();
            std::fs::write(sub.join("AGENTS.md"), "子约定（被覆盖）").unwrap();
            std::fs::write(sub.join("AGENTS.override.md"), "子约定（覆盖版）").unwrap();

            let config = Config {
                storage: Storage::at(dir.join("data")),
                workspace: Some(dir.clone()),
                prompt_cwd: Some(sub.clone()),
                ..Config::default()
            };
            let text = SystemPrompt::build(&config).render();
            assert!(
                text.contains(&format!(
                    "<project_instructions path=\"{}\">\n根约定\n",
                    dir.join("AGENTS.md").display()
                )),
                "根那份带 path：{text}"
            );
            assert!(text.contains("子约定（覆盖版）"), "{text}");
            assert!(!text.contains("子约定（被覆盖）"), "override 优先：{text}");

            let _ = std::fs::remove_dir_all(&dir);
        }

        /// 记忆两份（全局 + 项目）都带 path；项目那份取最深一层（不叠）。
        #[test]
        fn memory_files_carry_paths_and_project_takes_deepest() {
            let dir =
                std::env::temp_dir().join(format!("pie-prompt-memory-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let sub = dir.join("a");
            std::fs::create_dir_all(&sub).unwrap();
            std::fs::write(dir.join("MEMORY.md"), "根记忆").unwrap();
            std::fs::write(sub.join("MEMORY.md"), "子记忆").unwrap();

            let config = Config {
                storage: Storage::at(dir.join("data")),
                workspace: Some(dir.clone()),
                prompt_cwd: Some(sub.clone()),
                memory: true,
                ..Config::default()
            };
            config.storage.ensure_global_memory();
            let text = SystemPrompt::build(&config).render();
            let global = config.storage.global_memory();
            assert!(
                text.contains(&format!("<memory_file path=\"{}\">", global.display())),
                "全局记忆要带 path：{text}"
            );
            assert!(
                text.contains("子记忆") && !text.contains("根记忆"),
                "{text}"
            );

            let _ = std::fs::remove_dir_all(&dir);
        }

        /// `Config::memory` 默认 `false` → **整节没有**（全局与项目两份都不读），其余节照旧；
        /// 显式开 `true` 才拼。
        #[test]
        fn memory_can_be_switched_off_entirely() {
            let dir = std::env::temp_dir().join(format!("pie-prompt-nomem-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("SYSTEM.md"), "角色").unwrap();
            std::fs::write(dir.join("AGENTS.md"), "根约定").unwrap();
            std::fs::write(dir.join("MEMORY.md"), "项目记忆").unwrap();

            let storage = Storage::at(dir.join("data"));
            storage.ensure_global_memory();
            let base = Config {
                storage: storage.clone(),
                workspace: Some(dir.clone()),
                ..Config::default()
            };
            assert!(!base.memory, "默认关");
            let off = SystemPrompt::build(&base);
            let names: Vec<String> = off
                .sections()
                .expect("按配置拼出来的")
                .into_iter()
                .map(|s| s.name)
                .collect();
            assert!(
                !names.iter().any(|n| n == MEMORY),
                "默认没有那一节：{names:?}"
            );
            let text = off.render();
            assert!(!text.contains("项目记忆"), "项目记忆不读：{text}");
            assert!(!text.contains("memory_file"), "全局记忆也不读：{text}");
            // 别的节照旧（这是个**只动记忆**的开关）
            assert!(text.contains("根约定"), "AGENTS.md 不受影响：{text}");
            assert!(text.starts_with("角色"), "SYSTEM.md 不受影响：{text}");

            // 打开：两份记忆都回来（各带 path）
            let on = SystemPrompt::build(&Config {
                memory: true,
                ..base.clone()
            });
            let names: Vec<String> = on
                .sections()
                .expect("按配置拼出来的")
                .into_iter()
                .map(|s| s.name)
                .collect();
            assert!(
                names.iter().any(|n| n == MEMORY),
                "打开就有记忆那一节：{names:?}"
            );
            let text = on.render();
            assert!(
                text.contains("项目记忆") && text.contains("memory_file"),
                "{text}"
            );

            let _ = std::fs::remove_dir_all(&dir);
        }

        /// `set(RUNTIME, ..)` 只换那一节，其余逐字不动（`refresh_runtime_state` 靠它）。
        #[test]
        fn setting_runtime_leaves_other_sections_untouched() {
            let dir = std::env::temp_dir().join(format!("pie-prompt-set-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("SYSTEM.md"), "角色").unwrap();

            let mut prompt = SystemPrompt::build(&cfg(&dir));
            let before = prompt.render();
            prompt.set(RUNTIME, "当前工作目录：/别处");
            let after = prompt.render();
            assert!(after.contains("/别处"));
            assert!(after.starts_with("角色\n\n<runtime>"), "{after}");
            assert_ne!(before, after);
            // 幂等：再设同一个值 → 逐字相同（服务端前缀缓存不失效）
            prompt.set(RUNTIME, "当前工作目录：/别处");
            assert_eq!(prompt.render(), after);

            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
