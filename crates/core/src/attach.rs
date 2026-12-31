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

use crate::config;
use crate::llm::LlmClient;
use crate::tools::core::Registry;
use crate::{Pie, Session, event::Topic};

/// 执行会话的宿主。只加载数据时不登记运行信息。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Host {
    /// 独占进程，允许按 PID 取消。
    Process,
    /// 进程内运行，与其他会话共用 PID。
    Inline,
    /// Server 在安装事件监听器后发布打开事件。
    Server,
    /// 仅加载日志，锁由调用方管理。
    Detached,
}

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
        host: Host,
        config: &config::Config,
        storage: &crate::Storage,
        llm: LlmClient,
        mut registry: Registry,
    ) -> Result<Pie, String> {
        registry.configure(config)?;
        let dir = match self {
            Self::Temp => return Ok(Pie::build(config, storage, None, llm, registry)),
            Self::New => None,
            Self::Latest => match latest(config, storage) {
                Some(dir) => Some(dir),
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
            Self::Dir(dir) | Self::Fresh(dir) | Self::Resume(dir) | Self::Saved(dir) => {
                Some(dir.to_path_buf())
            }
        };
        let new = dir.is_none() || matches!(self, Self::Fresh(_));
        let required =
            matches!(self, Self::Resume(_) | Self::Saved(_) | Self::Latest) && dir.is_some();
        let dir = match dir {
            Some(dir) => dir,
            None if host == Host::Detached => {
                storage.session_dir(&format!("chat-{}", crate::session::timestamp()))
            }
            None => storage.create_session().map_err(|e| e.to_string())?,
        };
        if dir.is_file() {
            return Err(format!(
                "{} 是旧格式的会话文件，本版本不再支持（会话现在是一个目录；升级前备份或清空 sessions/）",
                dir.display()
            ));
        }
        if required && !dir.is_dir() {
            return Err(format!("会话目录不存在 {}", dir.display()));
        }
        // 在读取日志、注册收件箱之前取锁。被拒绝的打开不会干扰正在运行的会话。
        let lease = if host == Host::Detached {
            None
        } else {
            Some(Session::acquire_lease(&dir)?)
        };
        let exists = dir.join(crate::entry::FILE).exists() || dir.join("messages.jsonl").exists();
        if new && exists {
            return Err(format!("{} 已有会话，不能新建", dir.display()));
        }
        let mut pie = if required || exists {
            Pie::restore(
                &dir,
                config,
                storage,
                llm,
                registry,
                matches!(self, Self::Saved(_)),
            )?
        } else {
            Pie::build(config, storage, Some(&dir), llm, registry)
        };
        if matches!(self, Self::Dir(_) | Self::Id(_)) && pie.session.header.parent.is_some() {
            crate::notice::warn("这是工具开的子会话（-r 不会自动接它；继续用 -s <路径> 打开）");
        }
        if let Some(lease) = lease {
            lease.bind(&mut pie, host)?;
            if host != Host::Server {
                pie.bus
                    .session_opened(if exists { "resume" } else { "new" });
            }
        }
        Ok(pie)
    }
}

impl crate::session::Lease {
    /// 打开和派生共用。日志提交成功后才接收进程内消息。
    pub(crate) fn bind(self, pie: &mut Pie, host: Host) -> Result<(), String> {
        pie.stage()?;
        pie.session
            .start(self, &pie.storage, host != Host::Process)?;
        crate::inbox::route(&pie.session.path, pie.inbox.clone());
        pie.bus.emit(Topic::Saved, || serde_json::json!({}));
        Ok(())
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
