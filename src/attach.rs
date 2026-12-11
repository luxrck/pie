//! [`Attach`]：`Pie::open` 的第二个参数 —— **挂到哪条会话上**。
//!
//! 一个词对应 CLI 的一个形态（见 `main.rs::open_session`）：
//!
//! | SDK | CLI |
//! | --- | --- |
//! | [`Attach::New`] | 没有对应 flag（`-s <新名字>` 最接近）：**总是**新开一条落盘会话 |
//! | [`Attach::Latest`] | `-r`：同 workspace 下最近一条；没有就新开 |
//! | [`Attach::Id`] | `-s <名字>`：作用域根 → 全局根找；都没有就在作用域根新建 |
//! | [`Attach::Dir`] | `-s <路径>`：原样（存在就载入、没有就新建） |
//!
//! 两条纪律：
//! - **纯名字绝不当相对路径**（否则 cwd 里有同名目录就静默投到一个不相干的会话上 —— `hub`
//!   那次就把消息投进了 `<repo>/target/`）；
//! - 旧版“一个 `.jsonl` 文件”的会话**明确报错**，不能“新建一个同名空目录”糊过去。

use std::path::{Path, PathBuf};

use crate::config;
use crate::llm::LlmClient;
use crate::session::Session;
use crate::tools::core::Registry;

/// `Pie::open` 的第二个参数（借用形态；进 `Pie` 里会转成 [`AttachOwned`]）。
#[derive(Clone, Debug)]
pub enum Attach<'a> {
    /// **总是新开**一条（`<作用域根>/sessions/chat-<本地戳>`，不接任何历史）。
    New,
    /// 接**最近一条**（同 workspace 下按 `header.cwd` 挑最新；没有就新开）。
    Latest,
    /// 按**会话 id**：`<作用域根>/sessions/<id>` → 全局根兜底 → 都没有就新建在这儿。
    /// 只接受**纯名字**（带路径分隔符请用 [`Attach::Dir`]）。
    Id(&'a str),
    /// 按**路径**：原样（存在就载入、没有就新建）。
    Dir(&'a Path),
}

/// 借用的 [`Attach`] 转成可存进 `Pie` 的所有权版本（`Pie::open` 是懒解析的，要活过调用）。
#[derive(Clone, Debug)]
pub(crate) enum AttachOwned {
    New,
    Latest,
    Id(String),
    Dir(PathBuf),
}

impl Attach<'_> {
    pub(crate) fn owned(&self) -> AttachOwned {
        match self {
            Attach::New => AttachOwned::New,
            Attach::Latest => AttachOwned::Latest,
            Attach::Id(id) => AttachOwned::Id((*id).to_string()),
            Attach::Dir(p) => AttachOwned::Dir(p.to_path_buf()),
        }
    }
}

/// 把 [`AttachOwned`] 解析成**一条真会话**（[`Pie::resolve`](crate::Pie::resolve) 与第一次
/// `chat` 都走这里）。
///
/// `config` 必须已经按 workspace 定过 scope（`Config::load_for`），这样 `sessions/` 与
/// `hub.db` 才落在同一个根上。
pub(crate) fn resolve(
    attach: &AttachOwned,
    config: &config::Config,
    llm: LlmClient,
    registry: Registry,
) -> Result<Session, String> {
    let storage = &config.storage;
    match attach {
        AttachOwned::New => Ok(new_session(config, llm, registry)),
        AttachOwned::Latest => match latest(config) {
            Some(dir) => Session::load(&dir, config, llm, registry),
            None => {
                let ws = config
                    .workspace
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "（无 workspace）".to_string());
                crate::notice::warn(format!(
                    "{} 里没有 {ws} 之内的历史会话：开一个新会话",
                    storage.sessions().display()
                ));
                Ok(new_session(config, llm, registry))
            }
        },
        AttachOwned::Id(id) => {
            if id.trim().is_empty() {
                return Err("Attach::Id 需要非空的会话名字".to_string());
            }
            if id.contains('/') || id.contains('\\') || Path::new(id).is_absolute() {
                return Err(format!(
                    "Attach::Id 只接受纯名字（{id:?} 看起来像路径）：要按路径打开请用 Attach::Dir"
                ));
            }
            // 作用域根优先 → 全局根兜底（与 CLI 的 `-s <纯名字>` 同一套）；
            // 都没有**就在作用域根新建**（`-s` 的语义：已存在则载入，否则新建）。
            let dir =
                config::find_session_dir(storage, id).unwrap_or_else(|| storage.session_dir(id));
            open_dir(&dir, config, llm, registry)
        }
        AttachOwned::Dir(p) => open_dir(p, config, llm, registry),
    }
}

/// 新开一条落盘会话（`<作用域根>/sessions/chat-<本地戳>`）。
fn new_session(config: &config::Config, llm: LlmClient, registry: Registry) -> Session {
    let dir = config
        .storage
        .sessions()
        .join(format!("chat-{}", crate::session::timestamp()));
    Session::new(config, Some(&dir), llm, registry)
}

/// 同 workspace 下最近一条（先作用域根，再全局根；与 CLI 的 `-r` 同一套匹配）。
fn latest(config: &config::Config) -> Option<PathBuf> {
    let ws = config.workspace.as_ref()?.display().to_string();
    let mut roots = config.storage.lookup_roots().into_iter();
    let first = roots.next()?;
    if let Some(hit) = crate::cli::latest_session(&first.join("sessions"), None, Some(&ws)) {
        return Some(hit);
    }
    for other in roots {
        if let Some(hit) = crate::cli::latest_session(&other.join("sessions"), None, Some(&ws)) {
            return Some(hit);
        }
    }
    None
}

/// “按目录打开”那条捷径：旧格式文件报错、已存在则载入、没有则新建，并**接管**工具开的子会话。
fn open_dir(
    dir: &Path,
    config: &config::Config,
    llm: LlmClient,
    registry: Registry,
) -> Result<Session, String> {
    // 旧版会话是**一个 `.jsonl` 文件**：不报错的话会被当成“新建一个同名目录”，
    // 用户以为打开了旧会话、实际是空的。
    if dir.is_file() {
        return Err(format!(
            "{} 是旧格式的会话文件，本版本不再支持（会话现在是一个目录；升级前备份或清空 sessions/）",
            dir.display()
        ));
    }
    let mut session = Session::open(dir, config, llm, registry)?;
    // **接管**：显式打开的如果是工具开的子会话，就把它变回普通会话 —— 否则用户接着聊的
    // 这条永远进不了 `-r`（`latest_session` 跳过有 `parent` 的）。
    // ⚠ 真相是 **header**（不是内存里一份副本）：清掉它并置 `dirty`，下次 `save` 重写 header
    // 时才真生效（以前只清内存那份，`-r` 照样跳过 —— 看着提示了其实没接管）。
    if session.journal.header.parent.take().is_some() {
        session.mark_dirty();
        crate::notice::warn("这是工具开的子会话：已接管，从现在起按普通会话保存");
    }
    Ok(session)
}
