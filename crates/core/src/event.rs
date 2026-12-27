//! 事件词汇表：**harness 说出去的话**（也是「要跨到 Python 的东西」的唯一事实来源）。
//!
//! 这里放两样东西：**事件词汇表**（层无关的纯数据）与**事件出口**（[`EventBus`]）。
//!
//! 词汇表 —— 从 `session` / `llm` / `context` 三处搬来的三类事件：
//!   - [`TurnEvent`]    语义：回合 → 消费者（TUI / CLI / 绑定）
//!   - [`ChunkEvent`]  传输增量：模型层内部（`stream()` 的增量，被翻成 `TurnEvent`）
//!   - [`CompactEvent`] 压缩记账（内存/事件视图；落盘已合并进 `compaction` entry）
//!
//! **故意不在这里的东西**：
//!   - `tui::UiEvent` —— 它引用 `LlmError` / `Balance` / `Snapshot` / `Status` / `files::Index`，
//!     搬进来会把 TUI 依赖拖进核心、破坏 `tui` feature 隔离；
//!   - `llm::Retry` —— 它是控制动词（重试怎么走），不是「发生了什么」；
//!   - `ui::Notice` —— 叙事帧（进度块 / 流式输出），是**进程内**的
//!     前端出口，不走事件总线。
//!
//! 各原模块用 `pub use crate::event::…` 再导出，所以调用点（`pie::session::TurnEvent`、
//! `crate::llm::ChunkEvent` …）路径不变。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock, Weak};

use crate::llm::Message;
use crate::sync::{ReadExt, WriteExt};
use crate::tools::Status;
use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------- 语义（回合 → 消费者）

/// 回合过程中推给调用方的事件（TUI / CLI / 绑定 / 扩展宿主边跑边消费）。
///
/// **一份线上词汇表**：`#[serde(tag = "type", rename_all = "snake_case")]` 让变体名逐字变成
/// 线上名（`ContentDelta` → `content_delta`）—— 所以**没有** per-variant rename，
/// `Event::name()` 与 serde 的 `type` 自然一致（契约测试钉住）。
/// 订阅时用的那个名字就是 `type` 的值。`arguments` 是**原始 JSON 字符串**，由消费者自己解析摘要。
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TurnEvent {
    /// 正文增量
    ContentDelta { text: String },
    /// 思考增量
    ReasoningDelta { text: String },
    /// 即将执行某个工具
    ///
    /// `id` = 模型给的 `tool_calls[].id`：同一批里**同名工具**（两个 `bash`）靠它区分。
    /// 界面按它把“流式输出 / 结果”配回**那一次**调用；空串 = 没有 id（扩展自己造的）
    /// —— 消费方退回按名字配（旧口径）。
    ToolCall {
        id: String,
        name: String,
        arguments: String,
    },
    /// 工具执行完毕（按真实完成顺序推；`content` 是**原样**文本，不再截断——
    /// 少显示是展示层的事，见 `Session::tool_call`）
    ToolResult {
        /// 同上：配回那次调用（同名并行时只靠它）。
        id: String,
        name: String,
        /// 工具的输出正文（**原样**，不截断）——线上键名就是 `text`（与绑定那套 dict 一致）。
        text: String,
        arguments: String,
        /// 这次调用的**结局**（界面据此画 ✓/✗/⏹/⏱；正文里不再带 `[exit=…]` 之类的头）。
        status: Status,
    },
    /// 一条**完整的消息**组装好了（刚写进历史的那条）。
    ///
    /// 与增量事件的分工：正文边涨边看用 `content_delta`，**成品**看这里 —— `message` 的形状就是
    /// 会话文件里那条（`role` / `content` / `tool_calls` / `reasoning_content` …，含本地字段）。
    /// 一次回合里**每条写进历史的消息都推一次**（user / assistant / tool 结果 / 取消与失败的收尾
    /// 回执），所以消费者光靠它就能按序重建这段对话，不必自己拼增量。
    Message { message: Message },
    /// 最终答复。
    ///
    /// **只在非流式（`aturn(stream = Some(false))`）时推**：流式下正文已经通过 `ContentDelta` 增量
    /// 推过了，再推一次消费者会重复显示。
    Answer { text: String },
}

impl TurnEvent {
    /// 线上名（= `type` 的值）。
    pub fn name(&self) -> &'static str {
        match self {
            TurnEvent::ContentDelta { .. } => "content_delta",
            TurnEvent::ReasoningDelta { .. } => "reasoning_delta",
            TurnEvent::ToolCall { .. } => "tool_call",
            TurnEvent::ToolResult { .. } => "tool_result",
            TurnEvent::Message { .. } => "message",
            TurnEvent::Answer { .. } => "answer",
        }
    }
}

// ---------------------------------------------------------------- 传输增量（模型层内）

/// 流式增量。`done` 不在这里——最终结果由 `stream()` 直接返回。
///
/// ⚠ 变体名一律带 `Delta`：这里的每一条都是**片段**，不是成品。
/// 尤其是 `ToolCallDelta.arguments` 是「**本次收到的片段**」（要拼接），
/// 而 [`TurnEvent::ToolCall`] 的 `arguments` 是**完整 JSON 串**（直接能 `from_str`）——
/// 两个同名反义的字段曾经是个坑，靠名字分开。
#[derive(Clone, Debug)]
pub enum ChunkEvent {
    ReasoningDelta(String),
    ContentDelta(String),
    ToolCallDelta {
        index: usize,
        id: String,
        name: String,
        arguments: String,
    },
}

// ---------------------------------------------------------------- 压缩（记账，随会话落盘）

/// 一次压缩的记录（`Session.compaction_events` 的一条，随会话落盘）。
///
/// 类型由 variant 决定，落盘写成 `kind` 标签（`#[serde(tag = "kind")]`）——不再另存冗余的
/// 一次压缩的记账（level 1/2/3）：落成 [`crate::entry::Compaction`] 的 `tool` / `folded` /
/// `tokens_before` / `path` 字段，不再有独立 entry。`hash` 由路径现算（文件名里的内容寻址 hash），
/// `summary` / `ts` 已去掉（旧日志里的这些键被 serde 忽略）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum CompactEvent {
    /// 工具级（level 1）：工具输出落盘。`tool` 是触发落盘的工具名。
    Tool {
        #[serde(default)]
        tool: String,
        #[serde(alias = "raw_path")]
        path: PathBuf,
    },
    /// 轮次级（level 2）：已完成的轮次压成摘要。
    Turn {
        #[serde(alias = "raw_path")]
        path: PathBuf,
        /// 折叠了原先多少条消息（`None` = 旧会话没记）。与 `Message.compaction` 的 `folded`
        /// 同口径：回滚 / 重压时拿它跟落盘件里的条数核对。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        folded: Option<usize>,
        /// 压之前的水位（`prompt_tokens`）。对齐 pi 的 `tokensBefore`。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tokens_before: Option<usize>,
    },
    /// 会话级（level 3）：整段历史落盘成窗口块。
    Session {
        #[serde(alias = "raw_path")]
        path: PathBuf,
        /// 同 `CompactEvent::Turn` 的 `folded`（窗口块里归档了几条）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        folded: Option<usize>,
        /// 同 `CompactEvent::Turn` 的 `tokens_before`。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tokens_before: Option<usize>,
    },
}

impl CompactEvent {
    /// 工具级事件（level 1）。
    pub fn tool(tool: &str, path: &Path) -> Self {
        Self::Tool {
            tool: tool.to_string(),
            path: path.to_path_buf(),
        }
    }

    /// 轮次级事件（level 2）；`folded` = 这次折掉的原文消息条数。
    pub fn turn(path: &Path, folded: usize) -> Self {
        Self::turn_at(path, folded, None)
    }

    /// 同上，带"压之前的水位"（`prompt_tokens`）。
    pub fn turn_at(path: &Path, folded: usize, tokens_before: Option<usize>) -> Self {
        Self::Turn {
            path: path.to_path_buf(),
            folded: Some(folded),
            tokens_before,
        }
    }

    /// 压之前的水位（`prompt_tokens`）；工具级没有这个概念。
    pub fn tokens_before(&self) -> Option<usize> {
        match self {
            Self::Turn { tokens_before, .. } | Self::Session { tokens_before, .. } => {
                *tokens_before
            }
            Self::Tool { .. } => None,
        }
    }

    /// 会话级事件（level 3）。
    pub fn session(path: &Path, folded: usize) -> Self {
        Self::session_at(path, folded, None)
    }

    /// 同上，带"压之前的水位"。
    pub fn session_at(path: &Path, folded: usize, tokens_before: Option<usize>) -> Self {
        Self::Session {
            path: path.to_path_buf(),
            folded: Some(folded),
            tokens_before,
        }
    }

    /// 这次压缩折掉了多少条原始消息（`None` = 旧会话没记）。
    pub fn folded(&self) -> Option<usize> {
        match self {
            Self::Tool { .. } => None,
            Self::Turn { folded, .. } | Self::Session { folded, .. } => *folded,
        }
    }

    /// 压缩级别（1 工具级 / 2 轮次级 / 3 会话级，与 `Message.compaction` 的变体同口径）。
    pub fn level(&self) -> u8 {
        match self {
            Self::Tool { .. } => 1,
            Self::Turn { .. } => 2,
            Self::Session { .. } => 3,
        }
    }

    /// 落盘原文的路径。
    pub fn raw_path(&self) -> &Path {
        match self {
            Self::Tool { path, .. } | Self::Turn { path, .. } | Self::Session { path, .. } => path,
        }
    }

    /// 落盘件的 hash 段（文件名里的内容寻址 hash，现算）。
    pub fn hash(&self) -> String {
        crate::config::hash_of(self.raw_path())
    }
}

// ---------------------------------------------------------------- 会话生命周期

/// 会话生命周期事件（`Session` 层）。
///
/// 与 [`TurnEvent`] 同属「说出去的话」，但描述的是**会话本身**：回合边界、压缩、窗口、模型 / 目录。
/// 自带 `#[serde(tag = "type")]` → 落成 `{"type": "turn_start", …}` 这种**扁平词表**，
/// 与绑定那套（`content_delta` / `tool_call` …）同形。
///
/// ⚠ 生产点现状：`aturn` 里发 `TurnStart` / `TurnDone` / `Compacted`；`Session::clear_window` 发
/// `Cleared`；`Session::model` 发 `ModelChanged`；`Session::set_cwd` / `adopt_process_cwd` 发
/// `CwdChanged`；`Session` 的 `Drop` 发 `Close`。**每一类都有生产点**（词表里没有死名字了）。
///
/// 曾经的 `Start { id, resume }` 2026-12-13 删了：它描述的是「一次性边界」（会话构造完那一瞬），
/// 而订阅最早发生在构造**返回之后** —— push 型事件对边界时刻天然无能为力（发了谁也接不到）。
/// 要「这个会话是谁」用查询（`session_id()` / `Snapshot`），不要用事件。
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionEvent {
    /// 一个回合开始（`aturn` 入口，早于任何请求）。
    TurnStart { input: String },
    /// 一个回合结束：`answer` 是答复（取消时是取消文案）；`error` 非空 = 请求失败。
    TurnDone {
        answer: String,
        error: Option<String>,
        elapsed_ms: u64,
    },
    /// 发生了一次压缩（[`CompactEvent`] 的投影：只带级别 / 路径 / hash，不带记账细节）。
    Compacted {
        level: u8,
        path: PathBuf,
        hash: String,
    },
    /// 历史窗口被归档（`/clear`）。
    Cleared { archived: PathBuf, count: usize },
    /// 模型切换。
    ModelChanged { previous: String, current: String },
    /// 工作目录切换。
    CwdChanged { to: PathBuf },
    /// 会话结束（`Session` 正在销毁）。
    ///
    /// 发在 `Drop` 里而不是另开一个 `close()`：会话的「结束」没有别的确定时刻 ——
    /// CLI 跑完、TUI 退出、绑定的对象被回收，都是 drop。
    Close { id: String },
}

impl SessionEvent {
    /// 线上名（= `type` 的值）。
    pub fn name(&self) -> &'static str {
        match self {
            SessionEvent::TurnStart { .. } => "turn_start",
            SessionEvent::TurnDone { .. } => "turn_done",
            SessionEvent::Compacted { .. } => "compacted",
            SessionEvent::Cleared { .. } => "cleared",
            SessionEvent::ModelChanged { .. } => "model_changed",
            SessionEvent::CwdChanged { .. } => "cwd_changed",
            SessionEvent::Close { .. } => "close",
        }
    }
}

/// **对外观察的统一信封**：所有事件都从这一个出口出去。
///
/// `#[serde(untagged)]`：序列化时**摊平**成内层（`{"type":"tool_call",…}`）—— 与绑定那套 dict、
/// 与宿主协议同形（不会多一层 `{"type":"turn",…}`）。
/// 订阅时按 [`Event::name`] 过滤。
///
/// `large_enum_variant` 允许：最大变体是 `TurnEvent::Message`（带整条 `Message`，随字段增多超过
/// 200 字节差值）。这层是**一次性的信封**（构造即发送、不长期存取），把 `Message` 装箱只是把
/// 一次 memcpy 换成一次堆分配 + 间接寻址，反而多一道开销 —— 真正该拆的时刻是它开始长驻集合。
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum Event {
    /// 回合内的事件（模型说话、工具活动）。
    Turn(TurnEvent),
    /// 会话生命周期。
    Session(SessionEvent),
}

impl Event {
    /// 所有事件名（= 线上 `type` = 订阅用的 kind）。唯一事实来源是下面 `name()` 里那些字面量
    /// —— 这里再列一遍是给**校验**用（订阅时拼错了就告警），契约测试钉住两者一致。
    pub const NAMES: [&'static str; 13] = [
        "content_delta",
        "reasoning_delta",
        "tool_call",
        "tool_result",
        "message",
        "answer",
        "turn_start",
        "turn_done",
        "compacted",
        "cleared",
        "model_changed",
        "cwd_changed",
        "close",
    ];

    /// 事件名（= 序列化出来的 `type` = 订阅时用的那个 kind）。
    pub fn name(&self) -> &'static str {
        match self {
            Event::Turn(event) => event.name(),
            Event::Session(event) => event.name(),
        }
    }
}

/// 把「外部报上来的事件名」收敛成宿主认的那几个：**去重、保序、剔掉词表外的**（带一条告警）。
///
/// 谁用：wasm 扩展的 `subscribe()` 自报名单 —— 报了不存在的名字不该静默变成「永远收不到」。
pub fn wanted_names(reported: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for name in reported {
        if !Event::NAMES.contains(&name.as_str()) {
            crate::notice::warn(format!(
                "订阅名单里有不存在的事件名：{name}（已忽略；可用的是 Event::NAMES）"
            ));
            continue;
        }
        if !out.contains(&name) {
            out.push(name);
        }
    }
    out
}

/// 把扩展交回的 JSON **写回**事件：**只放行白名单里的字段**（其余改动静默忽略）。
///
/// 白名单很小，而且是唯一的「可改面」：
///   - `tool_call` 的 `name` / `arguments` —— 换工具、改参数（`arguments` 给字符串或对象都行，
///     对象会被序列化回文本——它就是模型当初给的那个 JSON）；
///   - **其余事件一律只读**：`id` 改了配不回那次调用，`message.role` 改了历史就散了，
///     `turn_done` 本来就不在动作前。
///
/// 返回**是否真的改了**（调用方据此写审计：谁改的、改成了什么）。
pub fn apply_rewrite(event: &mut Event, data: &serde_json::Value) -> bool {
    match event {
        Event::Turn(TurnEvent::ToolCall {
            name, arguments, ..
        }) => {
            let mut changed = false;
            if let Some(n) = data.get("name").and_then(serde_json::Value::as_str)
                && !n.is_empty()
                && n != name
            {
                *name = n.to_string();
                changed = true;
            }
            if let Some(a) = data.get("arguments") {
                let text = match a {
                    serde_json::Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                if text != *arguments {
                    *arguments = text;
                    changed = true;
                }
            }
            changed
        }
        _ => false,
    }
}

/// 事件的**线上形状**——唯一出口。
///
/// serde 给规范形状（`#[serde(tag = "type", rename_all = "snake_case")]`），这里只补一处
/// Python 侧顺手的：`tool_call` / `tool_result` 的 `arguments` 给**解析后的对象**
/// （`tool_call` 另附 `arguments_raw` 原文）。**绑定的 dict 与宿主协议的事件帧都吃它** ——
/// 两个 Python 面因此逐字同形（插件里写的 `ev["arguments"]["command"]` 在绑定里也一样）。
pub fn to_wire(event: &Event) -> Result<serde_json::Value, serde_json::Error> {
    let mut value = serde_json::to_value(event)?;
    if let Some(map) = value.as_object_mut() {
        let kind = map
            .get("type")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_string();
        let parsed = kind == "tool_call" || kind == "tool_result";
        if parsed
            && let Some(raw) = map
                .get("arguments")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        {
            map.insert("arguments".into(), arguments_value(&raw));
            if kind == "tool_call" {
                map.insert("arguments_raw".into(), serde_json::Value::String(raw));
            }
        }
    }
    Ok(value)
}

/// 工具参数是模型给的 JSON 字符串：能解析就用解析结果，否则退回 `{"raw": …}`（前 200 字）。
fn arguments_value(raw: &str) -> serde_json::Value {
    serde_json::from_str(raw).unwrap_or_else(|_| {
        let mut map = serde_json::Map::new();
        map.insert(
            "raw".to_string(),
            serde_json::Value::String(raw.chars().take(200).collect()),
        );
        serde_json::Value::Object(map)
    })
}

impl From<TurnEvent> for Event {
    fn from(e: TurnEvent) -> Self {
        Self::Turn(e)
    }
}

impl From<SessionEvent> for Event {
    fn from(e: SessionEvent) -> Self {
        Self::Session(e)
    }
}

// ---------------------------------------------------------------- 事件出口（发射器）

/// 事件出口：**发射器 + 订阅**。`Session` 全程持有它，任何位置（含 `aturn` 之外）都能 `send`。
///
/// **一律同步**：就在发事件那条线程上、按注册顺序逐个调完监听者才返回 —— 所以：
///   - 要异步 / 跨线程的消费者，**自己在监听者里往 channel 一丢**（TUI 与绑定就是这么干的）；
///   - 没有「后台派发」这个选项（无界队列 + 派发线程那套 2026-12-13 删了）：它把「拖慢回合」
///     换成「队列无界涨」，而消费者一行 channel 就能自救 —— 详见 `docs/CHANGELOG.md`；
///   - 同一线程上注册顺序 = 调用顺序（`send` 返回时所有监听者都已跑完，这条也是 `close` 能收到的前提）；
///   - ⚠ 监听者**不该阻塞**（它跑在回合的那条线程上，阻塞会把回合拖慢）；
///   - ⚠ 监听者**不该碰同一个 `Session`**（`aturn` 正持有 `&mut Session`，重入要么借用冲突要么死锁）。
///
/// `Clone` 很便宜（内部一个 `Arc`）——`Session` 内部就靠它避开借用冲突：发之前先 `self.bus.clone()`。
#[derive(Clone, Default)]
pub struct EventBus {
    inner: Arc<BusInner>,
}

/// 一个监听者：`(id, 事件名过滤, 回调)`——id 供退订；过滤 `None` = 全部；
/// 回调按**注册顺序**被调用（见 [`EventBus::send`]）。
///
/// 回调拿的是 **`&mut Event`**：「动作前」的事件（现在只有 `tool_call`）可以在里面**改写**
/// （改参数 / 换工具，白名单见 [`apply_rewrite`]），后面注册的监听者看到的是**改过的**值——
/// 与 pi 的「就地 mutate」同一个语义（只是 pie 跨边界时转成 JSON 再写回去）。
///
/// 回调返回 `Result<(), String>`：`Ok(())` = 通过；`Err(理由)` = **否决**——
/// 只对「动作前」的事件有含义，见 [`EventBus::ask`]。
type Listener = (
    u64,
    Option<String>,
    Arc<dyn Fn(&mut Event) -> Result<(), String> + Send + Sync>,
);

#[derive(Default)]
struct BusInner {
    observers: CallbackList<Observer>,
    hooks: CallbackList<Check>,
    next_id: AtomicU64,
    /// 监听者表（派发时先快照再调，见 [`EventBus::dispatch`]）。
    listeners: RwLock<Vec<Listener>>,
}

impl std::fmt::Debug for EventBus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EventBus")
            .field("listeners", &self.listener_count())
            .finish()
    }
}

/// 一次订阅的凭据：**drop 掉即退订**。
///
/// `owns = false` 的是[`Subscription::keep_alive`] 造出来的“非拥有句柄”：drop 它不退订
/// （真正拥有者活在别处，比如 `Pie::on` 把 owning 那份存在内部）。
pub struct Subscription {
    bus: Weak<BusInner>,
    id: u64,
    owns: bool,
}

impl std::fmt::Debug for Subscription {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Subscription")
            .field("id", &self.id)
            .field("owns", &self.owns)
            .finish()
    }
}

impl Subscription {
    /// 再要一个**不会在 drop 时退订**的句柄（用于“调用方可能把凭据丢了”的场景）。
    ///
    /// 真实的解绑靠 owning 那份 drop，或显式 [`Subscription::close`]。
    pub fn keep_alive(&self) -> Self {
        Self {
            bus: self.bus.clone(),
            id: self.id,
            owns: false,
        }
    }

    /// 显式退订（与 owning 句柄 drop 等价；可重复调用）。
    pub fn close(&self) {
        let Some(bus) = self.bus.upgrade() else {
            return;
        };
        // 监听者可能持有同一总线的其他订阅，在锁外析构，避免递归获取写锁。
        let removed = {
            let mut listeners = bus.listeners.write_ok();
            listeners
                .iter()
                .position(|(id, _, _)| *id == self.id)
                .map(|i| listeners.remove(i))
        };
        if removed.is_none() {
            fn remove<F: ?Sized>(list: &CallbackList<F>, id: u64) {
                let removed = {
                    let mut listeners = list.write_ok();
                    listeners
                        .iter()
                        .position(|l| l.0 == id)
                        .map(|i| listeners.remove(i))
                };
                drop(removed);
            }
            remove(&bus.observers, self.id);
            remove(&bus.hooks, self.id);
        }
        drop(removed);
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        if !self.owns {
            return; // 非拥有句柄：退订由 owning 那份负责
        }
        self.close();
    }
}

impl EventBus {
    pub fn new() -> Self {
        Self::default()
    }

    /// 注册一个监听者（可以有多个，按**注册顺序**收到事件）。返回的凭据 drop 即退订。
    /// 注册一个监听者（按**注册顺序**收到事件）。返回的凭据 drop 即退订。
    ///
    /// `name`：`"*"` = 全部；其余 = 只要这一类（值就是 [`Event::name`] / 线上 `type`）。
    /// 拼错了（不在 [`Event::NAMES`] 里）会告警——那一类永远不会有事件，多半是手误。
    ///
    /// `listener` 拿的是 **`&mut Event`**：算「动作前」的事件（`tool_call`）可以在里面**改写**
    /// （`name` / `arguments`，白名单见 [`apply_rewrite`]），后面注册的看到的是改过的；
    /// 返回 `Ok(())` 通过 / `Err(理由)` 否决。纯观察者写 `Ok(())` 就行。
    pub fn on(
        &self,
        name: &str,
        listener: impl Fn(&mut Event) -> Result<(), String> + Send + Sync + 'static,
    ) -> Subscription {
        let filter = if name == "*" {
            None
        } else {
            if !Event::NAMES.contains(&name) {
                crate::notice::warn(format!("事件名拼错了？订阅了一个不存在的事件：{name}"));
            }
            Some(name.to_string())
        };
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let mut listeners = self.inner.listeners.write_ok();
        listeners.push((id, filter, Arc::new(listener)));
        Subscription {
            bus: Arc::downgrade(&self.inner),
            id,
            owns: true,
        }
    }

    /// 扇出给所有监听者（**不等回话**）。要回话用 [`EventBus::ask`]。
    ///
    /// **同步**：就在发事件这条线程上、按注册顺序逐个调完才返回（观察者慢就拖住这条线程——
    /// 不想要这种影响？自己在监听者里往 channel 一丢）。按名字过滤 `None` 的监听者也都调。
    pub fn send(&self, event: Event) {
        let mut event = event;
        let denials = self.dispatch(&mut event);
        if !denials.is_empty() {
            // `send` 这条路是「陈述句」（回合边界、正文增量…），没有「动作前」的语义 ——
            // 监听者在这儿返回的理由没人能用，说一声，别让人以为拦住了什么。
            crate::notice::warn(format!(
                "{} 事件上有订阅者给了否决理由，但这类事件没有「动作前」语义，已忽略：{}",
                event.name(),
                denials.join("；")
            ));
        }
    }

    /// 派发**并收集回话**：返回所有否决理由（空 = 通过），按**注册顺序**。
    ///
    /// 只有「动作前」的事件该走这条（现在只有 `tool_call`）—— 调用方拿理由去决定做不做，
    /// 并且**用事件里改写后的值去执行**（监听者拿的是 `&mut Event`）。
    /// 也不短路：理由要全（见 `docs/extension.md`）。
    pub fn ask(&self, event: &mut Event) -> Vec<String> {
        self.dispatch(event)
    }

    /// 派发并收集回话。返回所有否决理由。
    ///
    /// 先**快照**监听者表再调用：监听者在自己里面 `on` / drop 订阅时不会和这里抢锁
    /// （同线程持读锁再取写锁就是死锁）。
    fn dispatch(&self, event: &mut Event) -> Vec<String> {
        let name = event.name();
        let listeners: Vec<_> = self
            .inner
            .listeners
            .read_ok()
            .iter()
            .filter(|(_, filter, _)| filter.as_deref().is_none_or(|want| want == name))
            .map(|(_, _, listener)| Arc::clone(listener))
            .collect();
        let mut denials = Vec::new();
        for listener in listeners {
            let before =
                matches!(event, Event::Turn(TurnEvent::ToolCall { .. })).then(|| event.clone());
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| listener(event))) {
                Ok(Ok(())) => {}
                Ok(Err(reason)) => denials.push(reason),
                Err(_) => {
                    if let Some(original) = before {
                        *event = original;
                    }
                    crate::notice::warn(format!("{name} 事件监听者 panic，已跳过"));
                }
            }
        }
        denials
    }

    /// 当前监听者数量（测试 / 诊断）。
    pub fn listener_count(&self) -> usize {
        self.inner.listeners.read_ok().len()
    }
}

// ---------------------------------------------------------------- 按域订阅的只读事件

// 旧 Event::NAMES 是 SDK 和 WIT v1 的契约，不向它追加别名。
// 新接口的订阅、序列化和协议都用同一份名字。
macro_rules! topics {
    ($($variant:ident => $name:literal),+ $(,)?) => {
        #[derive(Clone,Copy,Debug,PartialEq,Eq,Serialize)]
        pub enum Topic { $(#[serde(rename=$name)] $variant),+ }
        impl Topic {
            pub const ALL: &'static [Self] = &[$(Self::$variant),+];
            pub fn name(self) -> &'static str { match self { $(Self::$variant => $name),+ } }
        }
    }
}
topics! {
    Opened => "session/opened", Closed => "session/closed", Renamed => "session/renamed",
    Pinned => "session/pinned", Unpinned => "session/unpinned",
    Deleted => "session/deleted",
    Forked => "session/forked", Saved => "session/saved",
    TurnStarted => "turn/started", TurnCompleted => "turn/completed",
    StepStarted => "step/started", StepCompleted => "step/completed",
    MessageStarted => "message/started", MessageDelta => "message/delta", MessageCompleted => "message/completed",
    ReasoningStarted => "reasoning/started", ReasoningDelta => "reasoning/delta", ReasoningCompleted => "reasoning/completed",
    ToolRequested => "tool/requested", ToolStarted => "tool/started", ToolDelta => "tool/delta", ToolCompleted => "tool/completed",
    ModelChanged => "model/changed", ThinkingChanged => "thinking/changed", CwdChanged => "cwd/changed",
    Compacted => "context/compacted", Cleared => "context/cleared", HistoryChanged => "history/changed",
    UsageUpdated => "usage/updated",
    RetryScheduled => "retry/scheduled", RetryStarted => "retry/started", RetryCompleted => "retry/completed",
    TaskQueued => "task/queued", TaskStarted => "task/started", TaskChanged => "task/changed", TaskCompleted => "task/completed",
    InputQueued => "input/queued", InputRemoved => "input/removed", InputConsumed => "input/consumed",
    InboxReceived => "inbox/received", InboxConsumed => "inbox/consumed",
}
impl Topic {
    pub fn matches(self, filter: &str) -> bool {
        filter == "*"
            || filter == self.name()
            || filter
                .strip_suffix("/*")
                .is_some_and(|d| self.name().split_once('/').unwrap().0 == d)
    }
    pub fn valid(filter: &str) -> bool {
        Self::ALL.iter().any(|t| t.matches(filter))
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Fact {
    #[serde(rename = "type")]
    pub topic: Topic,
    #[serde(flatten)]
    pub data: serde_json::Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnStatus {
    Completed,
    Cancelled,
    Failed,
    MaxStepsReached,
}

/// Hook 只交出可变字段，身份、结局等不会被写回。工具参数沿用原始 JSON 字符串。
#[derive(Debug, Serialize)]
#[serde(tag = "type")]
pub enum Hook<'a> {
    #[serde(rename = "input/before")]
    Input {
        input: &'a mut String,
        mode: Option<crate::config::FollowUpMode>,
    },
    #[serde(rename = "turn/before")]
    Turn { input: &'a mut String },
    #[serde(rename = "tool/before")]
    Tool {
        call_id: &'a str,
        name: &'a mut String,
        arguments: &'a mut String,
    },
    #[serde(rename = "tool/after")]
    Output {
        call_id: &'a str,
        name: &'a str,
        text: &'a mut String,
    },
}
impl Hook<'_> {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Input { .. } => "input/before",
            Self::Turn { .. } => "turn/before",
            Self::Tool { .. } => "tool/before",
            Self::Output { .. } => "tool/after",
        }
    }
    pub fn apply(&mut self, value: &serde_json::Value) {
        let field = |key: &str| value.get(key).and_then(|v| v.as_str());
        match self {
            Self::Input { input, .. } | Self::Turn { input } => {
                if let Some(s) = field("input") {
                    **input = s.to_owned();
                }
            }
            Self::Output { text, .. } => {
                if let Some(s) = field("text") {
                    **text = s.to_owned();
                }
            }
            Self::Tool {
                name, arguments, ..
            } => {
                if let Some(s) = field("name").filter(|s| !s.is_empty()) {
                    **name = s.to_owned();
                }
                if let Some(v) = value.get("arguments") {
                    **arguments = match v {
                        serde_json::Value::String(s) => s.clone(),
                        v => v.to_string(),
                    };
                }
            }
        }
    }
}

type Check = dyn Fn(&mut Hook<'_>) -> Result<(), String> + Send + Sync;
type Observer = dyn Fn(&Fact) + Send + Sync;
type CallbackList<F> = RwLock<Vec<(u64, String, Arc<F>)>>;

#[derive(Default, Clone, Debug)]
pub(crate) struct WeakBus(Weak<BusInner>);
impl WeakBus {
    pub(crate) fn get(&self) -> Option<EventBus> {
        self.0.upgrade().map(|inner| EventBus { inner })
    }
    pub(crate) fn emit(&self, topic: Topic, data: impl FnOnce() -> serde_json::Value) {
        if let Some(bus) = self.get() {
            bus.emit(topic, data)
        }
    }
}

impl EventBus {
    // 前端只报告它实际负责的生命周期，原始事件发送接口留在核心内部。
    #[doc(hidden)]
    pub fn session_opened(&self, mode: &str) {
        self.emit(Topic::Opened, || serde_json::json!({"mode": mode}));
    }

    #[doc(hidden)]
    pub fn session_forked(&self, child_id: &str) {
        self.emit(Topic::Forked, || serde_json::json!({"child_id": child_id}));
    }

    #[doc(hidden)]
    pub fn manual_bash_started(&self, cmd: &str) -> String {
        let id = self.id("c");
        for topic in [Topic::ToolRequested, Topic::ToolStarted] {
            self.emit(topic, || {
                serde_json::json!({
                    "origin": "manual", "call_id": id, "name": "bash", "arguments": {"cmd": cmd}
                })
            });
        }
        id
    }

    #[doc(hidden)]
    pub fn manual_bash_completed(&self, id: &str, body: &str, outcome: &str) {
        self.emit(Topic::ToolCompleted, || {
            serde_json::json!({
                "origin": "manual", "call_id": id, "name": "bash", "text": body, "status": outcome
            })
        });
    }

    pub(crate) fn weak(&self) -> WeakBus {
        WeakBus(Arc::downgrade(&self.inner))
    }
    pub(crate) fn id(&self, prefix: &str) -> String {
        static SERIAL: AtomicU64 = AtomicU64::new(1);
        format!("{prefix}{}", SERIAL.fetch_add(1, Ordering::Relaxed))
    }

    fn register<F: ?Sized>(&self, list: &CallbackList<F>, name: &str, f: Arc<F>) -> Subscription {
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        list.write_ok().push((id, name.into(), f));
        Subscription {
            bus: Arc::downgrade(&self.inner),
            id,
            owns: true,
        }
    }

    pub fn observe(
        &self,
        name: &str,
        f: impl Fn(&Fact) + Send + Sync + 'static,
    ) -> Result<Subscription, String> {
        if !Topic::valid(name) {
            return Err(format!("未知事件 {name}"));
        }
        Ok(self.register(&self.inner.observers, name, Arc::new(f)))
    }
    pub fn hook(
        &self,
        name: &str,
        f: impl Fn(&mut Hook<'_>) -> Result<(), String> + Send + Sync + 'static,
    ) -> Result<Subscription, String> {
        match name {
            // 复用旧有序链，避免两个改写阶段相互覆盖。
            "tool/before" => Ok(self.on("tool_call", move |event| {
                if let Event::Turn(TurnEvent::ToolCall {
                    id,
                    name,
                    arguments,
                }) = event
                {
                    f(&mut Hook::Tool {
                        call_id: id,
                        name,
                        arguments,
                    })?;
                }
                Ok(())
            })),
            "input/before" | "turn/before" | "tool/after" => {
                Ok(self.register(&self.inner.hooks, name, Arc::new(f)))
            }
            _ => Err(format!("未知 Hook {name}")),
        }
    }

    pub(crate) fn check(&self, mut hook: Hook<'_>) -> Result<(), String> {
        let callbacks: Vec<_> = self
            .inner
            .hooks
            .read_ok()
            .iter()
            .filter(|(_, name, _)| name == hook.name())
            .map(|(_, _, f)| f.clone())
            .collect();
        let mut reasons = Vec::new();
        for f in callbacks {
            let saved = serde_json::to_value(&hook).expect("hook");
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&mut hook))) {
                Ok(Ok(())) => {}
                Ok(Err(reason)) if matches!(hook, Hook::Input { .. } | Hook::Turn { .. }) => {
                    reasons.push(reason)
                }
                _ => {
                    hook.apply(&saved);
                    crate::notice::warn(format!("{} 回调失败，已撤销其改动", hook.name()));
                }
            }
        }
        if reasons.is_empty() {
            Ok(())
        } else {
            Err(reasons.join("；"))
        }
    }

    /// 延迟构造数据。没有订阅的进程不序列化消息和工具输出。
    pub(crate) fn emit(&self, topic: Topic, data: impl FnOnce() -> serde_json::Value) {
        let targets: Vec<_> = self
            .inner
            .observers
            .read_ok()
            .iter()
            .filter(|(_, name, _)| topic.matches(name))
            .map(|(_, _, f)| f.clone())
            .collect();
        if targets.is_empty() {
            return;
        }
        let fact = Fact {
            topic,
            data: data(),
        };
        for f in targets {
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&fact))).is_err() {
                crate::notice::warn(format!("{} 观察者 panic，已跳过", topic.name()));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::{Arc, Mutex};

    #[test]
    fn panicking_listener_cannot_leave_a_partial_rewrite() {
        let bus = EventBus::new();
        let _bad = bus.on("*", |event| {
            apply_rewrite(event, &serde_json::json!({"name":"changed"}));
            panic!("broken listener")
        });
        let _other = bus.on("*", |_| Err("denied".into()));
        let mut event = Event::Turn(TurnEvent::ToolCall {
            id: "1".into(),
            name: "read".into(),
            arguments: "{}".into(),
        });
        assert_eq!(bus.ask(&mut event), ["denied"]);
        assert!(matches!(event, Event::Turn(TurnEvent::ToolCall { name, .. }) if name == "read"));
    }

    #[test]
    fn listener_can_own_another_subscription() {
        let bus = EventBus::new();
        let child = bus.on("*", |_| Ok(()));
        let outer = bus.on("*", move |_| {
            let _ = &child;
            Ok(())
        });
        outer.close();
        assert_eq!(bus.listener_count(), 0);
    }

    /// 扇出：多个监听者都收到；`Subscription` drop 掉就退订。
    #[test]
    fn bus_fans_out_and_drops_the_subscription() {
        let bus = EventBus::new();
        let got: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let mut subs = Vec::new();
        for tag in ["a", "b"] {
            subs.push(bus.on("*", {
                let got = Arc::clone(&got);
                move |e: &mut Event| {
                    if let Event::Session(SessionEvent::TurnStart { input }) = e {
                        got.lock().unwrap().push(format!("{tag}:{input}"));
                    }
                    Ok(())
                }
            }));
        }
        assert_eq!(bus.listener_count(), 2);

        bus.send(Event::Session(SessionEvent::TurnStart {
            input: "hi".into(),
        }));
        // 按**注册顺序**收到
        assert_eq!(got.lock().unwrap().as_slice(), ["a:hi", "b:hi"]);

        drop(subs.pop()); // 退订 b
        assert_eq!(bus.listener_count(), 1);
        bus.send(Event::Session(SessionEvent::TurnStart {
            input: "again".into(),
        }));
        assert_eq!(got.lock().unwrap().len(), 3, "{:?}", got.lock().unwrap());
    }

    /// 外部报上来的名字先过词表：**剔掉不存在的、去重、保序**。
    ///
    /// 谁用：wasm 扩展的 `subscribe()` 自报名单（`LoadedExtension::subscribe`）——
    /// 报了拼错的名字不该静默变成“永远收不到”（跟 `Event::on` 的告警同一个口径）。
    #[test]
    fn reported_names_are_filtered_against_the_vocabulary() {
        let got = super::wanted_names(vec![
            "cwd_changed".to_string(),
            "nope".to_string(),
            "cwd_changed".to_string(),
            "turn_done".to_string(),
        ]);
        assert_eq!(got, ["cwd_changed", "turn_done"]);
        assert!(
            super::wanted_names(Vec::new()).is_empty(),
            "空名单 = 只要否决通道"
        );
    }

    /// 改写白名单：`tool_call` 的 `name` / `arguments` 可改，其余字段（`id`）与其余事件都只读。
    #[test]
    fn apply_rewrite_only_touches_the_whitelisted_fields() {
        let mut ev = Event::Turn(TurnEvent::ToolCall {
            id: "c1".into(),
            name: "bash".into(),
            arguments: r#"{"command":"rm -rf /"}"#.into(),
        });
        // 改参数（给对象也行：会序列化成文本）
        assert!(super::apply_rewrite(
            &mut ev,
            &json!({"arguments": {"command": "ls"}})
        ));
        let Event::Turn(TurnEvent::ToolCall {
            id,
            name,
            arguments,
        }) = &ev
        else {
            unreachable!()
        };
        assert_eq!(arguments, r#"{"command":"ls"}"#);
        assert_eq!(name, "bash");
        assert_eq!(id, "c1", "`id` 不在白名单里（它得配回那次调用）");

        // 换工具
        assert!(super::apply_rewrite(&mut ev, &json!({"name": "read"})));
        let Event::Turn(TurnEvent::ToolCall { name, .. }) = &ev else {
            unreachable!()
        };
        assert_eq!(name, "read");

        // 改了 `id` —— 忽略（返回 false 说明「没有真正生效的改动」）
        assert!(!super::apply_rewrite(&mut ev, &json!({"id": "hacked"})));

        // 其余事件一律只读
        let mut done = Event::Session(SessionEvent::TurnDone {
            answer: "x".into(),
            error: None,
            elapsed_ms: 1,
        });
        assert!(!super::apply_rewrite(&mut done, &json!({"answer": "改"})));
    }

    /// 会话事件的**线上形状**（绑定的 dict 键名就靠它 —— `#[serde(tag = "type")]` 那一套）。
    #[test]
    fn session_events_serialize_with_a_type_tag() {
        let cleared = serde_json::to_value(SessionEvent::Cleared {
            archived: PathBuf::from("/tmp/w"),
            count: 3,
        })
        .unwrap();
        assert_eq!(cleared["type"], "cleared");
        assert_eq!(cleared["count"], 3);
    }

    /// 监听者在自己里面 `on(..)` 不该死锁（`send` 先快照再调用，不持读锁去调）。
    #[test]
    fn subscribing_from_inside_a_listener_does_not_deadlock() {
        let bus = EventBus::new();
        let inside = bus.clone();
        // 新订阅得**留下来**（否则 `on` 的返回值一 drop 就退订了）
        let kept: Arc<Mutex<Vec<Subscription>>> = Arc::new(Mutex::new(Vec::new()));
        let _outer = bus.on("*", {
            let kept = Arc::clone(&kept);
            move |_| {
                kept.lock().unwrap().push(inside.on("*", |_| Ok(())));
                Ok(())
            }
        });
        bus.send(Event::Session(SessionEvent::Cleared {
            archived: PathBuf::from("/tmp/w"),
            count: 0,
        }));
        assert_eq!(bus.listener_count(), 2);
        assert_eq!(kept.lock().unwrap().len(), 1);
    }

    /// 只订一个事件名：别的名字不进来（宿主 / 绑定靠这个关掉不需要的流量）。
    #[test]
    fn subscription_filters_by_name() {
        let bus = EventBus::new();
        let got: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
        let _sub = bus.on("tool_call", {
            let got = Arc::clone(&got);
            move |e: &mut Event| {
                got.lock().unwrap().push(e.name());
                Ok(())
            }
        });
        bus.send(Event::Turn(TurnEvent::ContentDelta { text: "x".into() }));
        bus.send(Event::Turn(TurnEvent::ToolCall {
            id: "c1".into(),
            name: "read".into(),
            arguments: "{}".into(),
        }));
        assert_eq!(got.lock().unwrap().as_slice(), ["tool_call"]);
    }

    /// `keep_alive()` 给的是**非拥有**句柄：丢掉它不会退订；退订只发生在**拥有者** drop
    /// 或显式 `close()`。`Pie::on` 靠这条把监听者存在自己内部（调用方丢凭据也不静默失聪）。
    #[test]
    fn keep_alive_handle_does_not_unsubscribe_on_drop() {
        let bus = EventBus::new();
        let hits: Arc<Mutex<usize>> = Arc::new(Mutex::new(0));
        let owning = bus.on("*", {
            let hits = Arc::clone(&hits);
            move |_e: &mut Event| {
                *hits.lock().unwrap() += 1;
                Ok(())
            }
        });
        let handle = owning.keep_alive();
        drop(handle); // 非拥有句柄丢了 → 不该退订
        bus.send(Event::Turn(TurnEvent::ContentDelta { text: "x".into() }));
        assert_eq!(*hits.lock().unwrap(), 1, "非拥有句柄 drop 不该退订");

        // handle 已经丢了，这里再造一个来显式退订
        let closer = owning.keep_alive();
        closer.close();
        bus.send(Event::Turn(TurnEvent::ContentDelta { text: "y".into() }));
        assert_eq!(*hits.lock().unwrap(), 1, "close() 之后不再收到");
    }

    /// 契约：[`Event::name`] 必须与 serde 出来的 `type` **逐字一致**，且恰好覆盖 [`Event::NAMES`]。
    ///
    /// 词表只有一处定义（`name()` 里那些字面量）；这条是那张网——改名 / 加变体时忘了同步就会红。
    #[test]
    fn event_names_match_the_wire() {
        let samples = vec![
            Event::Turn(TurnEvent::ContentDelta { text: "x".into() }),
            Event::Turn(TurnEvent::ReasoningDelta { text: "x".into() }),
            Event::Turn(TurnEvent::ToolCall {
                id: "c1".into(),
                name: "read".into(),
                arguments: "{}".into(),
            }),
            Event::Turn(TurnEvent::ToolResult {
                id: "c1".into(),
                name: "read".into(),
                text: "ok".into(),
                arguments: "{}".into(),
                status: Status::Success,
            }),
            Event::Turn(TurnEvent::Message {
                message: Message::assistant("x"),
            }),
            Event::Turn(TurnEvent::Answer { text: "x".into() }),
            Event::Session(SessionEvent::TurnStart { input: "x".into() }),
            Event::Session(SessionEvent::TurnDone {
                answer: "x".into(),
                error: None,
                elapsed_ms: 1,
            }),
            Event::Session(SessionEvent::Compacted {
                level: 1,
                path: PathBuf::from("/tmp/c"),
                hash: "h".into(),
            }),
            Event::Session(SessionEvent::Cleared {
                archived: PathBuf::from("/tmp/w"),
                count: 1,
            }),
            Event::Session(SessionEvent::ModelChanged {
                previous: "a".into(),
                current: "b".into(),
            }),
            Event::Session(SessionEvent::CwdChanged {
                to: PathBuf::from("/tmp"),
            }),
            Event::Session(SessionEvent::Close { id: "s".into() }),
        ];
        let mut names: Vec<&str> = Vec::new();
        for ev in &samples {
            let wire = serde_json::to_value(ev).expect("序列化");
            assert_eq!(wire["type"], ev.name(), "{ev:?}");
            names.push(ev.name());
        }
        names.sort_unstable();
        names.dedup();
        let mut known = Event::NAMES.to_vec();
        known.sort_unstable();
        assert_eq!(names, known, "name() 与 Event::NAMES 要对得上，且一个不漏");
    }
}
