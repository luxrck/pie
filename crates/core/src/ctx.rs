//! 工具和事件处理器共享的会话快照、状态和宿主操作。
use crate::{state::State, tools::ToolInvoker};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

/// 工具和事件处理器共享的执行上下文。会话和配置是快照，状态与取消信号由各调用共享。
#[derive(Clone, Default)]
pub struct Ctx {
    pub session: SessionView,
    pub config: Arc<crate::config::Config>,
    /// 与当前 Pie 使用同一组项目和全局数据根。
    pub storage: crate::Storage,
    pub state: Arc<State>,
    pub(crate) ui: crate::ui::Ui,
    pub(crate) pending_ops: Arc<std::sync::Mutex<Vec<crate::Op>>>,
    pub cancel: Option<crate::cancel::Cancel>,
    /// 调用者的标识。普通会话事件使用默认值。
    pub call: CallInfo,
    /// 有嵌套调用能力时才提供工具注册表的句柄。
    pub tools: Option<Arc<ToolInvoker>>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CallInfo {
    /// 注册工具名或扩展名。
    pub name: String,
    /// 当前调用 ID，供流式输出和结果匹配。非工具调用留空。
    pub id: String,
    /// 嵌套工具调用的深度，顶层为 0。
    pub depth: u8,
}

/// 会话的**只读投影**（[`Ctx::session`]）。
///
/// 字段名与 `Session` 的公开投影一致 —— 扩展作者看到的应该就是「在 Session 上做事」的形状，
/// 只是它能跨 wasm 边界（值，不是引用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionView {
    /// 会话 id = 会话目录名（`config::name_of`）。
    pub id: String,
    /// 会话目录（临时会话也有）。
    pub path: PathBuf,
    /// 工具真正的工作目录：`config.cwd`（`Pie::open(dir)` / `attach(dir)` 设的）> 进程 cwd。
    pub cwd: PathBuf,
    /// 用户消息条数。
    pub turn_count: usize,
    /// 当前标题，未命名时为空。
    pub title: String,
}

impl Default for SessionView {
    /// 没有会话语境（单测的 `Ctx::default()`）时 `cwd` 退回**进程 cwd** —— 与加这个字段之前
    /// 的行为一致，测试里的相对路径照旧能解析。
    fn default() -> Self {
        Self {
            id: String::new(),
            path: PathBuf::new(),
            cwd: std::env::current_dir().unwrap_or_default(),
            turn_count: 0,
            title: String::new(),
        }
    }
}

impl Ctx {
    /// 独立工具没有会话目录，不能把空路径当成进程工作目录写入。
    pub fn session_dir(&self) -> Option<&Path> {
        let path = &self.session.path;
        (!path.as_os_str().is_empty()).then_some(path.as_path())
    }

    /// 为独立构造的上下文指定配置。
    pub fn with_config(mut self, config: crate::config::Config) -> Self {
        self.config = Arc::new(config);
        self
    }

    /// 为独立工具指定数据目录。
    pub fn with_storage(mut self, storage: crate::Storage) -> Self {
        self.storage = storage;
        self
    }

    /// 为独立构造的上下文指定会话快照。
    pub fn with_session(mut self, view: SessionView) -> Self {
        self.session = view;
        self
    }

    /// 带上「调别的工具」的句柄（`Session` 每回合建一份）。
    pub fn with_tools(mut self, tools: Arc<ToolInvoker>) -> Self {
        self.tools = Some(tools);
        self
    }

    /// 嵌套一层（`call-tool` 用）：深度 +1，其它照旧。
    pub fn nested(mut self) -> Self {
        self.call.depth = self.call.depth.saturating_add(1);
        self
    }

    /// 为独立构造的上下文指定目录，同时更新会话 ID。
    pub fn in_session(mut self, dir: &Path) -> Self {
        self.session.path = dir.to_path_buf();
        self.session.id = crate::config::name_of(dir);
        self
    }

    /// 带上工具名（注册名）——`Session` 分发时调，[`crate::tools::ToolBody::fit`] 拿它当落盘前缀。
    pub fn named(mut self, name: &str) -> Self {
        self.call.name = name.to_string();
        self
    }

    /// 带上**这次调用的 id**（模型给的 `tool_calls[].id`）—— 流式输出的 key 用它。
    pub fn with_call_id(mut self, id: &str) -> Self {
        self.call.id = id.to_string();
        self
    }

    /// 流式输出的 **key**：优先用 call id（同名并行也能分开），没有就退回工具名。
    pub fn stream_key(&self) -> &str {
        if self.call.id.is_empty() {
            &self.call.name
        } else {
            &self.call.id
        }
    }

    /// 本会话的**会话文件**（= 转录；`exec` 把它当 `PIE_TRANSCRIPT`）。
    ///
    /// 从 [`Ctx::session_dir`] **派生**（`<会话目录>/session.jsonl`，存在才算）：
    /// 不再单独存一个字段 —— 两份状态只会对不上。还没写过消息 / 没有会话语境 → `None`。
    pub fn transcript(&self) -> Option<PathBuf> {
        let path = self.session_dir()?.join(crate::entry::FILE);
        path.exists().then_some(path)
    }

    /// 随会话持久化的扩展状态，与进程内的临时状态槽分开。
    pub fn extension_state(&self, owner: &str) -> Option<serde_json::Value> {
        self.state.get(&format!("extension/{owner}"))
    }

    pub fn set_extension_state(&self, owner: &str, data: serde_json::Value) {
        self.state.set(&format!("extension/{owner}"), data);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn session_paths_and_calls_follow_their_own_snapshot() {
        let empty = Ctx::default();
        assert!(empty.session_dir().is_none());
        assert!(empty.submit(crate::Op::Clear).is_err());
        let parent = empty
            .in_session(Path::new("a"))
            .named("outer")
            .with_call_id("c1");
        let child = parent
            .clone()
            .nested()
            .named("inner")
            .with_call_id("c2")
            .in_session(Path::new("b"));
        assert_eq!(child.session_dir(), Some(Path::new("b")));
        assert_eq!(child.session.id, "b");
        assert_eq!(parent.session_dir(), Some(Path::new("a")));
        assert_eq!((parent.stream_key(), parent.call.depth), ("c1", 0));
        assert_eq!((child.stream_key(), child.call.depth), ("c2", 1));
        assert!(Arc::ptr_eq(&parent.config, &child.config));
        assert!(Arc::ptr_eq(&parent.state, &child.state));
    }
}
