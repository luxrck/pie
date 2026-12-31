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
//! `Resume` 和 `Saved` 都要求已有日志，分别使用调用者的工作目录和日志中保存的工作目录。
//!
//! 两条纪律：
//! - **纯名字绝不当相对路径**（否则 cwd 里有同名目录就静默投到一个不相干的会话上 ——
//!   那次就把消息投进了 `<repo>/target/`）；
//! - 旧版“一个 `.jsonl` 文件”的会话**明确报错**，不能“新建一个同名空目录”糊过去。

use std::path::{Path, PathBuf};

use crate::Pie;
use crate::config;
use crate::llm::LlmClient;
use crate::tools::core::Registry;

/// 选择要新建或恢复的会话。
#[derive(Clone, Debug)]
pub enum Attach<'a> {
    /// 临时会话，首次保存才进入会话列表。
    Temp,
    /// 指定新会话目录。发现已有日志就报错。
    Fresh(&'a Path),
    /// **总是新开**一条（`<作用域根>/sessions/chat-<本地戳>`，不接任何历史）。
    New,
    /// 接**最近一条**（同 workspace 下按 `header.cwd` 挑最新；没有就新开）。
    Latest,
    /// 按**会话 id**：`<作用域根>/sessions/<id>` → 全局根兜底 → 都没有就新建在这儿。
    /// 只接受**纯名字**（带路径分隔符请用 [`Attach::Dir`]）。
    Id(&'a str),
    /// 按**路径**：原样（存在就载入、没有就新建）。
    Dir(&'a Path),
    /// 要求日志存在，使用调用者的工作目录。
    Resume(&'a Path),
    /// 多会话宿主恢复日志中记录的工作目录。
    Saved(&'a Path),
}

impl Attach<'_> {
    /// 使用宿主已有的配置、客户端和工具打开会话。
    pub fn open(
        self,
        config: &config::Config,
        storage: &crate::Storage,
        llm: LlmClient,
        registry: Registry,
    ) -> Result<Pie, String> {
        let dir = match self {
            Self::Temp => return Ok(Pie::build(config, storage, None, llm, registry)),
            Self::New => None,
            Self::Latest => match latest(config, storage) {
                Some(dir) => return Pie::restore(&dir, config, storage, llm, registry, false),
                None => {
                    let ws = config.workspace.as_deref().unwrap_or(Path::new("."));
                    crate::notice::warn(format!(
                        "{} 里没有 {} 之内的历史会话：开一个新会话",
                        storage.sessions().display(),
                        ws.display()
                    ));
                    None
                }
            },
            Self::Id(id) => {
                if id.trim().is_empty() {
                    return Err("Attach::Id 需要非空的会话名字".into());
                }
                if matches!(id, "." | "..")
                    || id.contains(['/', '\\'])
                    || Path::new(id).is_absolute()
                {
                    return Err(format!(
                        "Attach::Id 只接受纯名字（{id:?} 看起来像路径）：要按路径打开请用 Attach::Dir"
                    ));
                }
                Some(
                    config::find_session_dir(storage, id)
                        .unwrap_or_else(|| storage.session_dir(id)),
                )
            }
            Self::Dir(dir) | Self::Fresh(dir) => Some(dir.to_path_buf()),
            Self::Resume(dir) | Self::Saved(dir) => {
                return Pie::restore(
                    dir,
                    config,
                    storage,
                    llm,
                    registry,
                    matches!(self, Self::Saved(_)),
                );
            }
        };
        let Some(dir) = dir else {
            let path = storage.session_dir(&format!("chat-{}", crate::session::timestamp()));
            return Ok(Pie::build(config, storage, Some(&path), llm, registry));
        };
        if dir.is_file() {
            return Err(format!(
                "{} 是旧格式的会话文件，本版本不再支持（会话现在是一个目录；升级前备份或清空 sessions/）",
                dir.display()
            ));
        }
        if !dir.join(crate::entry::FILE).exists() && !dir.join("messages.jsonl").exists() {
            return Ok(Pie::build(config, storage, Some(&dir), llm, registry));
        }
        if matches!(self, Self::Fresh(_)) {
            return Err(format!("{} 已有会话，不能新建", dir.display()));
        }
        let pie = Pie::restore(&dir, config, storage, llm, registry, false)?;
        if pie.session.header.parent.is_some() {
            crate::notice::warn("这是工具开的子会话（-r 不会自动接它；继续用 -s <路径> 打开）");
        }
        Ok(pie)
    }
}

/// 同 workspace 下最近一条（先作用域根，再全局根；与 CLI 的 `-r` 同一套匹配）。
fn latest(config: &config::Config, storage: &crate::Storage) -> Option<PathBuf> {
    let ws = config.workspace.as_ref()?.display().to_string();
    let mut roots = storage.lookup_roots().into_iter();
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
