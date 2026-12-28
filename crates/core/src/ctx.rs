//! 工具和事件处理器共享的会话快照、状态和宿主操作。
use crate::{state::SessionState, tools::ToolInvoker};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

/// 工具和事件处理器共享的执行上下文。
///
/// 一个类型同时服务**内置工具**与**扩展**（`docs/wasm-extension.md §3`）：不再拆成
/// `ExtensionContext` / `ExtensionToolContext` / `ExtensionCommandContext` 三层 —— wasm 边界
/// 本来就是运行时校验，编译期分层对 guest 没有约束力，反而污染所有签名。
///
/// 需要前端回执的操作在没有可用 UI 时返回错误。
///
/// 按值传（内部都是 `Arc`，`Clone` 便宜）：这样工具 future 仍是 `'static`，注册表里的函数指针不用改生命周期。
#[derive(Clone)]
pub struct Ctx {
    pub cancel: Option<crate::cancel::Cancel>,
    /// 数据目录（bash 全文落盘要用；默认从 `PIE_HOME` 解析）。
    pub storage: crate::config::Storage,
    /// 本会话的**生效配置**（`Arc` 省克隆）：`task spawn` 要把它交给子 agent（继承），
    /// 子 agent 的 frontmatter 再在上面做覆盖。`None` = 没有会话语境（单测）。
    pub config: Option<Arc<crate::config::Config>>,
    /// 会话级工具状态槽（有状态的工具用它存长活对象；调用方每轮把它 clone 进 ctx）。
    pub state: Arc<SessionState>,
    /// **这次调用的工具名**（注册名）——落盘文件名前缀（`context/<名字>-<hash>`）取它。
    /// 分发时由 `Session` 填（[`Ctx::named`]）；空串兜底成 `"tool"`。
    pub name: String,
    /// **这次调用的 id**（模型给的 `tool_calls[].id`）：流式输出 / 结果靠它配回界面那次
    /// （同一批里两个 `bash` 并行时，名字区分不开）。空串 = 没有（单测 / `ToolInvoker`）。
    pub call_id: String,
    /// **会话目录**（`<root>/sessions/<id>/`）：工具输出落盘进它下面的 `context/`，
    /// [`Ctx::transcript`] 也从它派生。分发时由 `Session` 填（[`Ctx::in_session`]）。
    ///
    /// `None` = 没有会话语境（`Ctx::default()` / `with_cancel` 之后没调 `in_session`）：
    /// 那时 [`crate::tools::ToolBody::fit`] 只能截断（并如实告诉模型全文没保存）
    /// —— 不落盘等于把不可再生的输出**丢掉**。
    pub session_dir: Option<PathBuf>,
    /// 会话的**只读投影**：工具 / 扩展读事实，**不持有 `Session`**。
    ///
    /// 为什么不直接给 `&Session`：跨 wasm 边界只能传值或 `resource` 句柄；in-tree 里 `Session`
    /// 在 `aturn` 期间被 `&mut` 独占借走，也借不出去（见 `docs/wasm-extension.md §3.3`）。
    /// 分发时由 `Session` 填（[`Ctx::with_session`]）；单测里是空的。
    pub session: SessionView,
    /// 「调别的工具」的句柄（wasm 扩展的 `host.call-tool` 走它）。
    ///
    /// 每个回合建一份（`Arc`），因为 `Registry` 的克隆要复制工具表；单次调用里各处 clone
    /// 只是 `Arc` 克隆。`None` = 这次调用没有嵌套能力（单测 / 没有会话注册表）。
    pub tools: Option<Arc<ToolInvoker>>,
    /// **嵌套深度**：0 = 模型直接发起的那次调用，`call-tool` 每嵌一层 +1。
    ///
    /// 用来拒绝「工具调自己」的无限递归（`MAX_TOOL_DEPTH`）—— 这是唯一的重入防线：
    /// guest 之间不会共享实例（每次调用一个新 `Store`），所以不存在「重入同一个 store」的问题。
    pub depth: u8,
    /// wasm 的 **epoch 记账**（内置工具用不到，`docs/wasm-extension.md §5.1.2`）。
    pub epoch: Arc<EpochControl>,
}

/// 「这段等待不算超时」的记账（唯一读者是 wasm 的 epoch deadline 回调）。
///
/// 为什么需要它：epoch 心跳（10ms 一格）**不管 wasm 在不在跑都在加**，而 `ask` 会让 guest
/// 停在 host 调用里等用户 —— 用户想几分钟是正常的事。不豁免的话，他一答完 wasm 恢复执行，
/// 第一个 epoch 检查就撞上已经过期的 deadline，那次工作白做。
///
/// 三个字段合起来解决「等完之后怎么续上」这个坑：
/// - 等待期间 wasm 没在跑 → 回调**不会**被调用 → 光靠 `awaiting` 救不了已过期的 deadline；
/// - 所以等完还要把 `rearm` 立起来，让**下一次**检查给一整份新预算（而不是立刻 trap）。
#[derive(Default)]
pub struct EpochControl {
    /// guest 现在正卡在 `ask` 里等用户。
    pub awaiting: std::sync::atomic::AtomicBool,
    /// 刚等完：下一次 deadline 检查该给一份**完整**预算。
    pub rearm: std::sync::atomic::AtomicBool,
    /// 这份预算是多少格（`arm()` 写，回调读）。
    pub budget: std::sync::atomic::AtomicU64,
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
    /// 当前模型 id。
    pub model: String,
    /// 当前思考档位（`off` / `low` / …）。
    pub effort: String,
    /// 用户消息条数。
    pub turn_count: usize,
    /// 标题 = 首个用户输入的首行；还没有就是空串。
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
            model: String::new(),
            effort: String::new(),
            turn_count: 0,
            title: String::new(),
        }
    }
}

impl Default for Ctx {
    fn default() -> Self {
        Self {
            cancel: None,
            storage: crate::config::Storage::default(),
            config: None,
            state: Arc::new(SessionState::default()),
            name: String::new(),
            call_id: String::new(),
            session_dir: None,
            session: SessionView::default(),
            tools: None,
            depth: 0,
            epoch: Arc::new(EpochControl::default()),
        }
    }
}

impl Ctx {
    pub fn with_cancel(
        cancel: crate::cancel::Cancel,
        storage: crate::config::Storage,
        state: Arc<SessionState>,
    ) -> Self {
        Self {
            cancel: Some(cancel),
            storage,
            config: None,
            state,
            name: String::new(),
            call_id: String::new(),
            session_dir: None,
            session: SessionView::default(),
            tools: None,
            depth: 0,
            epoch: Arc::new(EpochControl::default()),
        }
    }

    /// 带上**生效配置**（`Session` 分发时调）：子 agent 靠它继承父的配置。
    pub fn with_config(mut self, config: crate::config::Config) -> Self {
        self.config = Some(Arc::new(config));
        self
    }

    /// 带上会话投影（`Session` 分发时调）。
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
        self.depth = self.depth.saturating_add(1);
        self
    }

    /// 带上会话目录（`Session` 分发时调）：`Raw` 落盘进 `<dir>/context/`。
    ///
    /// 只有一个形态（`&Path`）：`Session` 的目录不是 `Option`，所以“没有会话语境”由
    /// `Ctx::default()` / `with_cancel` 的初值表达，不需要第二个 builder。
    pub fn in_session(mut self, dir: &Path) -> Self {
        self.session_dir = Some(dir.to_path_buf());
        self
    }

    /// 带上工具名（注册名）——`Session` 分发时调，[`crate::tools::ToolBody::fit`] 拿它当落盘前缀。
    pub fn named(mut self, name: &str) -> Self {
        self.name = name.to_string();
        self
    }

    /// 带上**这次调用的 id**（模型给的 `tool_calls[].id`）—— 流式输出的 key 用它。
    pub fn with_call_id(mut self, id: &str) -> Self {
        self.call_id = id.to_string();
        self
    }

    /// 流式输出的 **key**：优先用 call id（同名并行也能分开），没有就退回工具名。
    pub fn stream_key(&self) -> &str {
        if self.call_id.is_empty() {
            &self.name
        } else {
            &self.call_id
        }
    }

    /// 本会话的**会话文件**（= 转录；`exec` 把它当 `PIE_TRANSCRIPT`）。
    ///
    /// 从 [`Ctx::session_dir`] **派生**（`<会话目录>/session.jsonl`，存在才算）：
    /// 不再单独存一个字段 —— 两份状态只会对不上。还没写过消息 / 没有会话语境 → `None`。
    pub fn transcript(&self) -> Option<PathBuf> {
        let path = self.session_dir.as_ref()?.join(crate::entry::FILE);
        path.exists().then_some(path)
    }
}

impl Ctx {
    /// Persisted with the session, separate from transient typed slots.
    pub fn extension_state(&self, owner: &str) -> Option<serde_json::Value> {
        self.state.tool_states().extension(owner)
    }
    pub fn set_extension_state(&self, owner: &str, data: serde_json::Value) {
        self.state.tool_states().commit_extension(owner, data);
    }
}
