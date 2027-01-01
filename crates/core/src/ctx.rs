//! 工具和事件处理器共享的会话快照、状态和宿主操作。
#[cfg(target_family = "wasm")]
pub use crate::guest::Ctx;
#[cfg(not(target_family = "wasm"))]
use crate::{state::StateMap, tools::Registry};
use std::path::{Path, PathBuf};
#[cfg(not(target_family = "wasm"))]
use std::sync::Arc;

#[cfg(not(target_family = "wasm"))]
/// 工具和事件处理器共享的执行上下文。会话和配置是快照，状态与取消信号由各调用共享。
#[derive(Clone, Default)]
pub struct Ctx {
    pub session: SessionView,
    pub(crate) config: Arc<crate::config::Config>,
    /// 与当前 Pie 使用同一组项目和全局数据根。
    pub storage: crate::Storage,
    pub state: StateMap,
    pub(crate) ui: crate::ui::Ui,
    pub(crate) pending_ops: std::sync::Weak<std::sync::Mutex<Vec<crate::op::Request>>>,
    pub cancel: Option<crate::cancel::Cancel>,
    /// 调用者的标识。普通会话事件使用默认值。
    pub call: CallInfo,
    pub(crate) stack: Vec<String>,
    pub(crate) closed: Option<crate::cancel::Cancel>,
    pub(crate) driver: Option<std::sync::Weak<tokio::sync::Mutex<crate::Pie>>>,
    /// 有嵌套调用能力时才提供工具注册表的句柄。
    pub(crate) tools: Option<Arc<Registry>>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
#[cfg_attr(target_family = "wasm", derive(serde::Deserialize))]
pub struct CallInfo {
    /// 注册工具名或扩展名。
    pub name: String,
    /// 当前调用 ID，供流式输出和结果匹配。非工具调用留空。
    pub id: String,
    /// 嵌套工具调用的深度，顶层为 0。
    pub depth: u8,
    /// model、recovery、sdk 或 extension。直接调用注册表时为空。
    #[cfg(not(target_family = "wasm"))]
    pub origin: &'static str,
    #[cfg(target_family = "wasm")]
    pub origin: String,
}

/// 会话的**只读投影**（[`Ctx::session`]）。
///
/// 字段名与 `Session` 的公开投影一致 —— 扩展作者看到的应该就是「在 Session 上做事」的形状，
/// 只是它能跨 wasm 边界（值，不是引用）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SessionView {
    /// 会话 id = 会话目录名（`config::name_of`）。
    pub id: String,
    /// 会话目录（临时会话也有）。
    pub path: PathBuf,
    /// 工具真正的工作目录：`config.cwd`（`Pie::open(dir)` / `attach(dir)` 设的）> 进程 cwd。
    pub cwd: PathBuf,
    /// 当前标题，未命名时为空。
    pub title: String,
    pub model: String,
    pub reasoning_effort: String,
}

impl Default for SessionView {
    /// 没有会话语境（单测的 `Ctx::default()`）时 `cwd` 退回**进程 cwd** —— 与加这个字段之前
    /// 的行为一致，测试里的相对路径照旧能解析。
    fn default() -> Self {
        Self {
            id: String::new(),
            path: PathBuf::new(),
            cwd: std::env::current_dir().unwrap_or_default(),
            title: String::new(),
            model: String::new(),
            reasoning_effort: String::new(),
        }
    }
}

#[cfg(not(target_family = "wasm"))]
impl Ctx {
    /// Host-assigned identity, independent of the public operation alias.
    pub fn owner(&self) -> &str {
        &self.state.owner
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.as_ref().is_some_and(|c| c.is_cancelled())
    }

    pub async fn cancelled(&self) {
        match &self.cancel {
            Some(c) => c.cancelled().await,
            None => std::future::pending().await,
        }
    }

    /// 原生解释器工具只读取解释器选择，不公开完整配置。
    pub fn python(&self) -> Option<String> {
        self.config.python_interpreter()
    }

    /// 嵌套一层（`call-tool` 用）：深度 +1，其它照旧。
    pub(crate) fn nested(mut self) -> Self {
        self.call.depth = self.call.depth.saturating_add(1);
        self
    }

    /// 为独立构造的上下文指定目录，同时更新会话 ID。
    #[cfg(all(test, not(target_family = "wasm")))]
    pub(crate) fn in_session(mut self, dir: &Path) -> Self {
        self.session.path = dir.to_path_buf();
        self.session.id = crate::config::name_of(dir);
        self
    }
}

impl CallInfo {
    /// 流式输出的 **key**：优先用 call id（同名并行也能分开），没有就退回工具名。
    pub fn stream_key(&self) -> &str {
        if self.id.is_empty() {
            &self.name
        } else {
            &self.id
        }
    }
}

impl SessionView {
    /// 独立工具没有会话目录，不能把空路径当成进程工作目录写入。
    pub fn dir(&self) -> Option<&Path> {
        let path = &self.path;
        (!path.as_os_str().is_empty()).then_some(path.as_path())
    }

    /// 本会话的**会话文件**（= 转录；`exec` 把它当 `PIE_TRANSCRIPT`）。
    ///
    /// 从 [`SessionView::dir`] **派生**（`<会话目录>/session.jsonl`，存在才算）：
    /// 不再单独存一个字段 —— 两份状态只会对不上。还没写过消息 / 没有会话语境 → `None`。
    #[cfg(not(target_family = "wasm"))]
    pub fn transcript(&self) -> Option<PathBuf> {
        let path = self.dir()?.join(crate::entry::FILE);
        path.exists().then_some(path)
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
mod tests {
    use super::*;
    #[test]
    fn session_paths_and_calls_follow_their_own_snapshot() {
        let empty = Ctx::default();
        assert!(empty.session.dir().is_none());
        assert!(
            empty
                .submit("context/clear", serde_json::json!({}))
                .is_err()
        );
        let mut parent = empty.in_session(Path::new("a"));
        parent.call.name = "outer".into();
        parent.call.id = "c1".into();
        let mut child = parent.clone().nested().in_session(Path::new("b"));
        child.call.name = "inner".into();
        child.call.id = "c2".into();
        assert_eq!(child.session.dir(), Some(Path::new("b")));
        assert_eq!(child.session.id, "b");
        assert_eq!(parent.session.dir(), Some(Path::new("a")));
        assert_eq!((parent.call.stream_key(), parent.call.depth), ("c1", 0));
        assert_eq!((child.call.stream_key(), child.call.depth), ("c2", 1));
        assert!(Arc::ptr_eq(&parent.config, &child.config));
        assert!(Arc::ptr_eq(&parent.state.inner, &child.state.inner));
    }
}
