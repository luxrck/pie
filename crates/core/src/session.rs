//! 会话层：多轮对话（历史 + JSONL 持久化 + 用量）**加上一回合的 agent 循环**。
//!
//! 回合循环原来在独立的 `loop.rs`（`run_turn`），已并进 `Session::aturn`：两者本来就是一件事的
//! 两半，分开只会让每次调用在两模块之间穿 7 个参数（其中 4 个还是 `self` 的字段）。
//! 一次性模式走 `Session::staging()`：目录在 `<sessions>/.staging/<id>/`，写法跟普通会话一样，
//! 只是默认不每事件落盘（`autosave = false`），且没有 `save()` 提升就活不过本进程。
//!
//! **持久化契约**：一个会话 = **一个目录** `~/.pie/sessions/chat-<YYYYMMDD-HHMMSS>_<微秒>/`
//!
//!   - `session.jsonl`：**唯一真相** —— 首行 `header`（format / id / timestamp / cwd / parent / fork / brief）
//!     + 6 类 `entry`（`message` / `title` / `llm_change` / `cwd_change` / `compaction` / `custom`）；
//!   - `context/`（压缩原文）与 `windows/`（`/clear` 归档）：跟着会话走，删目录即回收；
//!   - 首次 `save` 才建目录；**只追加**（`saved` 游标），永不重写（压实路径已删）；
//!   - 恢复时**丢弃文件里的 system 消息**，按当前 SYSTEM.md / AGENTS.md / MEMORY.md 重建
//!     （提示词会变，历史里那份旧 system 没有意义）；
//!   - resume 的阶梯：**同 cwd → 同 workspace（项目根，含子目录）→ 没找到（新建）**，
//!     每级都按 `session.jsonl` 的 mtime 取最新；不拿别的项目 / 别的目录的会话凑数（跨处用 `-s`）；
//!     子会话（`parent` 非空）不参与；未知字段 serde 直接忽略；
//!   - **老会话**（`meta.json` + `messages.jsonl`）只当 **fallback** 读（不在新会话里再写）。
//!
//! 目录名用 `chat-<本地时间 YYYYMMDD-HHMMSS>_<微秒>`（`config::fmt_local_stamp`）：看得懂时间，
//! 又仍然「可排序 + 微秒级不撞车」。排序与「最新会话」一律看 `messages.jsonl` 的 mtime，
//! 名字只负责不重复（所以本地时区/DST 挪一下也不影响任何行为）。

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use futures_util::stream::{self, StreamExt};

use crate::action::{Actions, MethodCall};
use crate::cancel::{CANCEL_TEXT, Cancel};
use crate::config::{self, Config, FollowUpMode};
use crate::context;
use crate::llm::{
    ChunkEvent, Compaction, Content, Delivered, InputAttachment, LlmClient, LlmError, LlmResult,
    Message, Purpose, RequestOptions, ToolCall, UsageTracker,
};
use crate::state::SessionState;
use crate::sync::LockExt;
use crate::tools::{self, Attachment, Ctx, Registry, Status, ToolHandle, ToolOutput};

/// 回合事件（定义已搬去 [`crate::event`]；这里再导出，`pie::session::TurnEvent` 路径不变）。
pub use crate::event::TurnEvent;
use crate::event::{Event, EventBus, SessionEvent, Subscription};

/// 模型请求失败时补进历史的那条 assistant 消息的前缀（与 `cancel::CANCEL_TEXT` 同款用途：
/// 让「回合没产出」这件事在历史里留下一条**能认出来**的 assistant 消息，而不是留个悬空提问）。
pub const ERROR_TURN_PREFIX: &str = "[请求失败] ";

/// 这条消息是「请求失败」的收尾消息（[`Session::push_error_turn`] 写的）吗？
///
/// 它只是一条**本地记账**（让 user 不悬空），不是模型说过的话；所以重试前要清掉，
/// 不然模型把上一句回答当成一段报错文本。
fn is_error_turn(m: &Message) -> bool {
    matches!(&m.content, Some(Content::Text(t)) if t.starts_with(ERROR_TURN_PREFIX))
}

/// 断流残留（`content` 空、也没有 `tool_calls` 的 assistant）就地换成这句。
///
/// 为什么是「换」不是「删」：删掉会让后面的消息直接接到前面那条 user 上（拼成“用户连问两句”
/// —— 一条用户没写过的消息），也会让 `ids` 与 `messages` 错位（压缩记账要用）。留着占位既保住
/// 上下文、又不会撞 400（`content or tool_calls must be set`）。
pub(crate) const INTERRUPTED_REPLY: &str = "[上一次回复不完整：内容缺失]";

/// 上面那句的 assistant 形态（`synthetic`：不是模型真说过的话 → 不计轮次、不当轮次边界）。
fn placeholder_assistant() -> Message {
    let mut m = Message::assistant(INTERRUPTED_REPLY);
    m.synthetic = true;
    m
}

/// 一次回合的输入：新的一问，还是重试上一回合。
///
/// [`TurnInput::Retry`] **不写 user 消息**（历史里那条提问还在），只把失败留下的收尾消息
/// 清掉重发——否则重试会把同一句话再说一遍，模型看到的是“用户又催了一次”。
#[derive(Clone, Debug)]
enum TurnInput<'a> {
    User(&'a str, Vec<InputFile>, Option<String>),
    /// **原样追加**一批消息（`Chat::chat(Prompt::Messages([..]))` 与"注入历史"用）。
    /// 只校验过"内部自洽"（见 `pie::validate_batch`）：尾部挂着未回应的 `tool_calls` 是合法的，
    /// agent loop 会先把那批工具跑完再继续。
    Messages(Vec<Message>),
    Retry,
}

#[derive(Clone, Debug)]
pub struct InputFile {
    pub name: String,
    // None denotes a workspace reference. Only the model's read tool opens it.
    pub data: Option<Vec<u8>>,
}

/// 一个会话只有一个消费者。宿主在回合持有 Session 锁时仍可投递或撤回。
#[derive(Clone, Debug)]
pub struct FollowUp {
    state: std::sync::Arc<std::sync::Mutex<FollowUpState>>,
    bus: EventBus,
}

#[derive(Default, Debug)]
struct FollowUpState {
    turn: Option<String>,
    paused: bool,
    pending: std::collections::VecDeque<PendingInput>,
}

#[derive(Debug)]
pub struct PendingInput {
    id: String,
    text: String,
    mode: FollowUpMode,
    announced: tokio::sync::oneshot::Receiver<()>,
    files: Vec<InputFile>,
}

impl FollowUp {
    pub fn submit(
        &self,
        turn: Option<&str>,
        mode: FollowUpMode,
        text: String,
        files: Vec<InputFile>,
    ) -> Result<String, String> {
        if text.trim().is_empty() && files.is_empty() {
            return Err("缺少输入或附件".into());
        }
        // 消费者可能与投递并发。回调不能持队列锁，消费前等 queued 广播完毕。
        let (announced, ready) = tokio::sync::oneshot::channel();
        let id = format!("{}-{}", config::now().as_nanos(), self.bus.id("i"));
        let names: Vec<_> = files.iter().map(|f| f.name.clone()).collect();
        let data = json!({"input_id":id,"mode":mode,"text":text,"files":names});
        {
            let mut state = self.state.lock_ok();
            if state.turn.is_none() || turn.is_some() && state.turn.as_deref() != turn {
                return Err(if turn.is_some() {
                    "过期的 turn_id"
                } else {
                    "回合已结束，消息未发送"
                }
                .into());
            }
            if state.pending.len() >= 64 {
                return Err("待处理消息过多".into());
            }
            let bytes = state
                .pending
                .iter()
                .flat_map(|i| &i.files)
                .chain(&files)
                .filter_map(|f| f.data.as_ref())
                .map(Vec::len)
                .sum::<usize>();
            if bytes > 32 * 1024 * 1024 {
                return Err("待处理附件合计超过 32 MiB".into());
            }
            let at = if mode == FollowUpMode::Steer {
                state.pending.iter().take_while(|i| i.mode == mode).count()
            } else {
                state.pending.len()
            };
            state.pending.insert(
                at,
                PendingInput {
                    id: id.clone(),
                    mode,
                    text,
                    files,
                    announced: ready,
                },
            );
        }
        self.bus.emit(Topic::InputQueued, || data);
        let _ = announced.send(());
        Ok(id)
    }

    pub fn remove(&self, id: &str) -> Result<(), String> {
        let mut state = self.state.lock_ok();
        let at = state
            .pending
            .iter()
            .position(|i| i.id == id)
            .ok_or("消息已开始处理")?;
        state.pending.remove(at);
        if state.pending.is_empty() {
            state.paused = false;
        }
        drop(state);
        self.bus
            .emit(Topic::InputRemoved, || json!({"input_id":id}));
        Ok(())
    }

    pub fn pending(&self) -> Vec<(String, FollowUpMode, String)> {
        self.state
            .lock_ok()
            .pending
            .iter()
            .map(|i| (i.id.clone(), i.mode, i.text.clone()))
            .collect()
    }

    /// 一次只领取一个新回合。异常结束时，须由用户主动恢复。
    pub fn next_turn(&self, resume: bool) -> Option<PendingInput> {
        let mut state = self.state.lock_ok();
        if state.turn.is_some() || (!resume && state.paused) {
            return None;
        }
        let item = state.pending.pop_front()?;
        state.paused = false;
        Some(item)
    }

    fn finish(&self, status: TurnStatus) {
        let mut state = self.state.lock_ok();
        state.turn = None;
        if status != TurnStatus::Completed && !state.pending.is_empty() {
            state.paused = true;
        }
        // 被停止的回合不会再有下一步。未读引导保留，恢复时作为新提问。
        for item in &mut state.pending {
            item.mode = FollowUpMode::Queue;
        }
    }
}

impl TurnInput<'_> {
    /// `turn_start` 事件里的 `input`（重试没有新的用户输入 → 空串，不编一个假的提问）。
    fn event_input(&self) -> String {
        match self {
            Self::User(text, ..) => text.to_string(),
            Self::Messages(msgs) => msgs
                .iter()
                .rev()
                .find(|m| m.role == "user")
                .map(Message::content_text)
                .unwrap_or_default(),
            Self::Retry => String::new(),
        }
    }
}

/// 内联 base64 的字节上限：内联的图会留在历史里、每轮请求重发，太大直接打爆上下文
/// （超过就只留正文那行文本描述）。
const INLINE_MAX_BYTES: usize = 8 * 1024 * 1024;

/// 附件消息（`synthetic` user）的说明文字：`read` 的正文已经说过读到了什么，这里只交代来历。
const ATTACHMENTS_NOTE: &str = "（以下是上一条工具结果里的附件）";

/// 服务端硬限制：**每个请求最多 20 个文档块**（2026-11-29 实测：21 个返回
/// `Too many documents: max 20 file parts per request`，且**重复引用同一个 `file_id` 也计数**；
/// 图片不计数）。历史只增不减 → 超过了每轮都 400，所以要在本地把最老的降级掉。
const MAX_DOCUMENT_PARTS: usize = 20;

/// 老会话的两个固定文件名（只用于 **fallback 读**；新会话的真相是 `entry::FILE`）。
const META_FILE: &str = "meta.json";
const MESSAGES_FILE: &str = "messages.jsonl";

/// 暂存会话的目录名（`<sessions>/.staging/<id>/`）：`sessions -l` / `-r` 不扫它，
/// `save()` 把里面的目录 `rename` 到 `<sessions>/<id>/` 就算“提升”。
pub const STAGING_DIR: &str = ".staging";

/// system prompt 的两份状态：当前那份 + **上次写进日志的形状**（增量 diff 的基线）。
#[derive(Debug, Clone)]
struct SystemState {
    /// 当前那份（`chat(messages)` 给了 `system` 时就是那份覆盖，`is_verbatim()` 为真）。
    prompt: crate::config::SystemPrompt,
    /// `system_state()` 的形状（`(verbatim, 分节)`）：`note_system` 拿它算增量；
    /// `None` = 还没写过基线（建会话时来自 system 消息）。
    logged: Option<(bool, Vec<(String, String)>)>,
}

/// [`Session::sync_system`] 的两档：整份重建 / 只换运行时那一节。
#[derive(Clone, Copy, PartialEq, Eq)]
enum SystemSync {
    Full,
    Runtime,
}

/// 压缩相关的一切：事件流水 + 窗口块 + 水位是否过时。
///
/// 这些字段的生命周期一致（`load` 一起重建、`save` 一起用、
/// `maybe_compact_tracked` 一起改），所以住一个结构里。
#[derive(Debug, Clone, Default)]
pub struct CompactionState {
    /// 已发生的压缩事件（每条落盘成 `custom{compaction_event}`；复盘 / 窗口登记靠它）。
    pub events: Vec<context::CompactEvent>,
    /// 历史窗口块（会话级压缩产出）：由 `custom{compaction_event}` 里的 `Session` 变体重建。
    pub windows: Vec<PathBuf>,
    /// 缺失的窗口从日志恢复，只存在内存里。读取会话时不写回文件。
    recovered: HashMap<PathBuf, Vec<Message>>,
    /// 水位（[`Session::usage`] 的 `prompt_tokens`）**已经过时**：自上次 API 上报以后发生过压缩。
    ///
    /// 压缩是「换表示」（轮次原文落盘 + 指针/摘要），**服务端报告的那个数不会跟着变** ——
    /// 拿旧数字再判一次水位就会立刻再压一次。所以压缩 / `/clear` 之后一律**先等一次新上报**。
    watermark_stale: bool,
}

/// 落盘状态：能不能丢 / 要不要自动写 / 写到第几条。
#[derive(Debug)]
struct Persist {
    /// 已经**提升**了吗（`false` = 还在 `.staging/` 里，活不过本进程）。
    ///
    /// 为什么不是 `path: Option<PathBuf>`：`path` 还当会话名/回显用（要一直有值）；
    /// 而“要不要活过进程”是另一件事 —— 只影响 `save()`（提升）与 `Drop`（删目录）。
    durable: bool,
    /// 每来一条消息就追加进 `session.jsonl`？（普通会话 `true`；**暂存会话 `false`** ——
    /// 它攒着，直到 `save()` 提升时一次写清。写盘就只在 [`Session::flush_append`] 一处判。）
    autosave: bool,
    /// 只有整批同步成功才推进这两个游标。None 表示必须排他创建日志。
    saved: usize,
    cursor: Option<crate::entry::Cursor>,
    id_offset: usize,
}

/// 附件登记：会话内副本的 `file_id` 缓存 + 文档预算流水。
///
/// **运行时数据、不落盘**：能从 `GET /files` 重建（见 `Session::sync_files`），丢了只是重传一次。
#[derive(Debug, Clone, Default)]
pub struct Attachments {
    /// `<本地副本主干>#<purpose>`（`file-<hash>#user_data`）→ 上传件。
    pub files: HashMap<String, FileEntry>,
    /// `files` 是否已跟服务端同步过（一次会话一次；失败也置位，别每条消息都试）。
    synced: bool,
}

/// [`Session::history`] 缓存的**失效锚点**：这五样任何一样变了，就说明「展开的输入」变了。
///
/// 为什么不用「在每个写入点上清缓存」：写入路径有十几个（`push_message` / `inject` /
/// `push_compaction_ops` / `record` / `load` / `/clear` / fork …），漏一个就是
/// **读到旧历史**，而且以后新加一条写入路径还得记得回来补一行。锚点是从会话状态**现取**的
/// （[`Session::history_key`]）：只要历史真的变了，这里面至少有一项跟着变。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct HistoryKey {
    /// 日志条数：所有追加（消息 / 压缩记账 / 注入 / 标题 / 用量）都会 +1。
    entries: usize,
    /// 压缩事件数（工具级 / 轮次级 / 会话级）：**比 entries 更准**（入口也算）。    /// （条数可能不变甚至变少），事件流水只增。
    compactions: usize,
    /// fork 前缀条数：父前缀**不进日志**（真相在父文件里），只有视图里有。
    prefix_len: usize,
    /// 视图条数：`/clear` 的替换与 `fork_delta()` 只动视图、不动日志。
    messages: usize,
    /// 就地改视图的次数：`sanitize_history`（空 assistant 换占位）/ 附件降级 ——
    /// **内容变了但没有新 entry**，只能靠这个计数器（[`Session::view_rev`]）记。
    revisions: u64,
}

/// 同一端点的会话共享启动时的请求。尚未返回时先用本地默认值，不阻塞打开会话。
pub type ModelCatalog = std::sync::Arc<std::sync::OnceLock<Vec<crate::llm::ModelInfo>>>;

#[derive(Debug)]
pub struct Session {
    /// 会话**目录**（`<root>/sessions/<id>/`）：真相 `session.jsonl` 住在它下面，
    /// 也是 `save` 的默认目标（**首次 save 才真正建出来**）。
    ///
    /// 暂存会话（[`Session::staging`]）的路径在 `<sessions>/.staging/<id>/` ——
    /// 写法**一模一样**（压缩 / spill / 租约 / 收件箱全照常），只是 `durable == false`：
    /// `save()` 会把它 `rename` 到 `<sessions>/<id>/`（“提升”），而 `Drop` 时没提升的会被删。
    pub path: PathBuf,
    /// 落盘状态：生命周期、自动保存与日志游标。
    persist: Persist,
    /// 配置快照（压缩水位 / 压缩参数（含保护窗口）/ 数据目录都从它取）。
    pub config: Config,
    /// 模型后端（会话自己持有）。
    pub llm: LlmClient,
    /// 工具集（`--tools` 裁剪过的注册表就从这里进来）。
    pub registry: Registry,
    /// 会话级工具状态（同一 Session 的所有工具调用共享；`exec` 的 IPython 子进程就挂这儿）。
    ///
    /// 类型住 `tools`（不搬过来）：它是 [`Ctx`] 的一部分（工具调用的第三个参数里就带着它），
    /// 而工具不该认识 `Session` —— 反过来依赖会把分层倒过来。会话只是**持有**它，
    /// 就像 `Config` / `Cancel` / `EventBus` 也都住在各自的模块里。
    pub state: std::sync::Arc<SessionState>,
    /// `.running` 的租约（**进程内子会话**才持）：活到 `Session` 被 drop —— 那是
    /// “这个子 agent 还在跑”的唯一证据（`/task`、`/tab`、`/info` 都靠它判活）。
    ///
    /// 为什么由 `Session` 自己拿：`Pie::fork`/`Batch` 建出来的子会话没有独立进程，
    /// 没人替它宣告；放在这里就**跟着句柄的生命周期**走（drop 即释放）。
    lease: Option<std::fs::File>,
    /// **收件箱**：别的 agent / 跨进程客户端给这个会话递的话（见 `crate::inbox`）。
    ///
    /// 住在 `Arc` 里 → 锁外也能投递（`push` 不需要 `&mut Session`）；每步开头由
    /// `Session::drain_inbox` 取走、变成带 `source` 的 user 消息。
    /// **和 `Cancel` 分工**：`stop` / Esc 走 `Cancel`（立即），递话走这里（回合边界）。
    pub inbox: crate::inbox::Inbox,
    pub follow_up: FollowUp,
    /// 压缩的一切：事件流水 + 窗口块 + 水位是否过时（见 [`CompactionState`]）。
    pub compaction: CompactionState,
    /// [`Session::history_arc`] 的缓存：`(锚点, 展开好的转录)`。命中也拿 `&self` 能读 → 放锁里。
    ///
    /// 值本身是 `Arc<[Message]>`：命中时只克隆**一个指针**，不克隆整卷消息（那才是高频调用的
    /// 大头）。`history()` 为了保持 `Vec<Message>` 的公开签名仍然 `to_vec()` 一次。
    history_cache: std::sync::Mutex<Option<(HistoryKey, std::sync::Arc<[Message]>)>>,
    /// 视图**就地**改过几次（`sanitize_history` / 附件降级）：这两处内容变了却没有新 entry，
    /// 靠它让 [`Session::history_key`] 看得见（见 [`HistoryKey::revisions`]）。
    view_rev: u64,
    /// 完整历史（`messages[0]` 是当前 system prompt）——**当前视图**（投影后的）。
    ///
    /// 真相是 [`Session::journal`]（append-only 的 entry 流）；`messages` 是它投影出来的视图。
    /// 压缩不改历史，而是落一条 `compaction` 条目（下次投影时生效）→ "视图第几条" 对
    /// "日志哪条 entry" 的翻译表见 `Session::ids`（`pub(crate)`）。
    pub messages: Vec<Message>,
    /// 整份 system prompt（`chat(messages)` 的覆盖 + 落日志的基线）——见 [`SystemState`]。
    system: SystemState,
    /// 会话的真相层：header + append-only entries（`session.jsonl`）。
    pub journal: crate::entry::Journal,
    /// 已经写进日志的 `custom` 状态（`custom_type → data`）：用来判"这条状态变了没"，
    /// 避免每轮都把同一份插件状态重写一遍。
    custom_written: HashMap<String, serde_json::Value>,
    /// 与 `messages` **一一对应**的 entry id（`None` = 压缩摘要条）。
    ///
    /// 压缩要写成 `compaction{range/target}` 落进日志，就得把"视图里的第几条"翻译成
    /// "日志里的哪条 entry" —— 这个平行数组就是翻译表（`Projection::ids` 产出、压缩时维护）。
    pub(crate) ids: Vec<Option<String>>,
    /// 视图开头有多少条是**父会话的前缀**（fork-delta）：这些不进本会话的 entry 流
    /// （父的 `session.jsonl` 已经是它们的真相，header.fork 指向那个点）。
    prefix_len: usize,
    /// 用量：token 是最近一次上报值，`calls` 累计（见 `UsageTracker`）。
    pub usage: UsageTracker,
    /// 附件登记（`file_id` 缓存 + 文档预算流水）——见 [`Attachments`]。
    pub attachments: Attachments,
    /// 会话标题 = 首个用户输入的首行（落成 `title` 条目）。
    pub title: Option<String>,
    /// 用户消息条数（载入时按历史重算）。
    pub turn_count: usize,
    /// `GET /models` 的完整条目（窗口 / 输出上限 / 思考档位；**不持久化**）。
    model_infos: Option<ModelCatalog>,
    /// 当前模型的能力信息是否已解析（一次会话一次；`/model` 换模型时清掉重来）。
    model_info_resolved: bool,
    /// 事件出口（订阅 / 广播）。**私有**：对外只经 [`Session::on`] 订阅（内部 `aturn` 自己 emit）。
    bus: EventBus,
    draft: Option<(String, usize)>,
    resumed: bool,
    /// 当前回合的取消信号。**私有**：对外只经 [`Session::cancel`]（就地取消）与
    /// [`Session::cancel_handle`]（回合外先留个句柄）。`aturn` 开头会 `reset()`。
    cancel: Cancel,
    /// 扩展「改实例」的动作入口（宿主帧落到这里；见 [`crate::action`]）。
    ///
    /// 宿主发帧的时刻不受我们控制（一批工具并发跑时 `Session` 只有 `&self`），所以立即档当场办、
    /// 排队档攒着，等回合循环手里有 `&mut self` 的那一刻执行（[`Session::drain_actions`]）。
    actions: Actions,
}

impl Drop for Session {
    /// 会话结束（与已经删掉的 `Start` 对应）：广播 [`SessionEvent::Close`]。
    ///
    /// （以前还要删 `/tmp/pie-transcript-*` 的转录快照 —— 那套影子文件已经删了，
    ///  `exec` 直接读活的 `session.jsonl`。）
    ///
    /// ⚠ 发事件的是 drop 的那条线程（TUI 主线程 / 绑定回收对象那条）—— 监听者里同样别阻塞。
    fn drop(&mut self) {
        crate::inbox::unroute(&self.path, &self.inbox, None);
        // **没提升的暂存会话用完就丢**：目录（连同 `context/` spill、`files/` 副本、`children/`）
        // 一起删。提升过的（`durable = true`，或本来就是普通会话）不动。
        if !self.persist.durable && self.path.exists() {
            let _ = std::fs::remove_dir_all(&self.path);
        }
        self.bus.emit(
            Topic::Closed,
            || json!({"session_id":config::name_of(&self.path)}),
        );
        self.bus.send(Event::Session(SessionEvent::Close {
            id: config::name_of(&self.path),
        }));
        #[cfg(feature = "wasm")]
        self.state.detach_extensions();
    }
}

/// 「问一次模型」的产物：答复正文 + 这一批工具调用（`run_turn` 只用这两样）。
struct StepResult {
    answer: Option<String>,
    tool_calls: Vec<ToolCall>,
}

use crate::event::{Fact, Hook, Topic, TurnStatus};

struct Progress {
    id: String,
    steps: usize,
    status: TurnStatus,
    step: Option<std::time::Instant>,
}
impl Progress {
    fn finish_step(&mut self, bus: &EventBus) {
        if let Some(start) = self.step.take() {
            bus.emit(Topic::StepCompleted,||json!({"turn_id":self.id,"step":self.steps,"status":self.status,"elapsed_ms":start.elapsed().as_millis()}));
        }
    }
}

#[derive(Default)]
struct Draft {
    id: Option<String>,
    thought: Option<std::time::Instant>,
    // 首段思考从首个 reasoning 增量算到首个正文增量，纯工具调用在请求结束时结算。
    // 和草稿共用生命周期，重试时丢弃，避免把退避时间或上一步的工具执行时间算进去。
    thought_ms: Option<u64>,
    attempt: usize,
}
impl Draft {
    fn end_thought(&mut self, bus: &EventBus) {
        if let Some(start) = self.thought.take() {
            let elapsed_ms = start.elapsed().as_millis() as u64;
            self.thought_ms.get_or_insert(elapsed_ms);
            bus.emit(
                Topic::ReasoningCompleted,
                || json!({"message_id":self.id,"attempt":self.attempt,"elapsed_ms":elapsed_ms}),
            );
        }
    }
    fn discard(&mut self, bus: &EventBus, status: &str) {
        self.end_thought(bus);
        self.thought_ms = None;
        if let Some(id) = self.id.take() {
            bus.emit(
                Topic::MessageCompleted,
                || json!({"message_id":id,"attempt":self.attempt,"status":status,"message":null}),
            );
        }
    }
    fn start(&mut self, bus: &EventBus) -> String {
        let attempt = self.attempt;
        self.id
            .get_or_insert_with(|| {
                let id = bus.id("m");
                bus.emit(
                    Topic::MessageStarted,
                    || json!({"message_id":id,"attempt":attempt,"role":"assistant"}),
                );
                id
            })
            .clone()
    }
    fn delta(&mut self, bus: &EventBus, reasoning: bool, text: &str) {
        let attempt = self.attempt;
        let id = self.start(bus);
        if reasoning {
            if self.thought.is_none() {
                self.thought = Some(std::time::Instant::now());
                bus.emit(
                    Topic::ReasoningStarted,
                    || json!({"message_id":id,"attempt":attempt}),
                );
            }
        } else {
            self.end_thought(bus);
        }
        bus.emit(
            if reasoning {
                Topic::ReasoningDelta
            } else {
                Topic::MessageDelta
            },
            || json!({"message_id":id,"attempt":attempt,"delta":text}),
        );
    }
}

/// UI 只取可展示字段，不转发 system、隐藏注入和附件的原始数据。
pub fn visible_message(m: &Message) -> Option<Value> {
    if m.hidden || m.synthetic || m.role == "system" {
        return None;
    }
    let text = match &m.content {
        Some(Content::Parts(parts)) if !m.attachments.is_empty() => parts
            .first()
            .and_then(|p| p["text"].as_str())
            .unwrap_or_default()
            .to_string(),
        _ => m.content_text(),
    };
    let text = if m.role == "tool" {
        let body = crate::header::strip_headers(&text);
        // 只抑制内置 read 的图片说明，插件的正文和错误仍原样保留。
        if m.tool_name.as_deref() == Some("read")
            && body == tools::core::read::IMAGE_NOTE
            && m.attachments
                .iter()
                .any(|a| a.mime.starts_with("image/") && !a.id.is_empty())
        {
            ""
        } else {
            body
        }
    } else {
        &text
    };
    // 摘要仅用于展示，模型请求和持久化的 ToolCall 保留原始参数。
    let mut calls = json!(m.tool_calls);
    if let Some(items) = calls.as_array_mut() {
        for call in items {
            if let Some(args) = call["function"]["arguments"].as_str() {
                call["summary"] = json!(crate::tools::tool_summary(args));
            }
        }
    }
    Some(json!({
        "role":m.role,"text":text,"reasoning":m.reasoning_content,"attachments":m.attachments,
        "call_id":m.tool_call_id,"tool_calls":calls,"status":m.effective_status(),"model":m.model,
        "thought_ms":m.thought_ms,"source":m.source,"follow_up":m.follow_up,"input_id":m.input_id,
    }))
}

impl Session {
    /// 新建会话：`dir` 给了就落在那儿（**原样**，不拼任何前缀）；`None` →
    /// `<数据根>/sessions/chat-<时间戳>`。
    ///
    /// `llm` / `tools` 由调用方给：
    /// 外面已经建好的客户端 /（可能被 `--tools` 裁剪过的）工具集直接收进来。
    pub fn new(config: &Config, dir: Option<&Path>, llm: LlmClient, registry: Registry) -> Self {
        let dir = match dir {
            Some(p) => p.to_path_buf(),
            None => config
                .storage
                .sessions()
                .join(format!("chat-{}", timestamp())),
        };
        Self::at(dir, config, llm, registry)
    }

    /// **暂存会话**（`pie "任务"` 的一次性模式用）：目录在 `<sessions>/.staging/<id>/`。
    ///
    /// 它和普通会话**没有分支差异**（压缩 / `/clear` / 工具输出落盘 / 租约 / 收件箱全部照常），
    /// 差别只有两处：
    /// - **看不见**：`sessions -l` / `-r` 不扫 `.staging`（没有晋升前就不是“历史会话”）；
    /// - **活不过进程**：自毁时（`Drop`）把目录删掉；要留就 `save()` 把它**提升**到
    ///   `<sessions>/<id>/`（`rename`，同 FS 原子）。
    pub fn staging(config: &Config, llm: LlmClient, registry: Registry) -> Self {
        Self::with_durability(
            config
                .storage
                .sessions()
                .join(STAGING_DIR)
                // id **不能**带 `ephemeral-`：`header.id` 就是从路径末段取的（`path_name_hint`），
                // 提升之后 id 要和普通会话一样干净（`chat-<戳>`），否则 `-r` 会显示个怪名字。
                .join(format!("chat-{}", timestamp())),
            config,
            llm,
            registry,
            false,
        )
    }

    /// 已提升（活过进程）了吗？`false` = 还在 `.staging/` 里，`Drop` 就删。
    pub fn is_durable(&self) -> bool {
        self.persist.durable
    }

    /// 拉取端点可用模型 id 并缓存（`/model` 的候选列表；失败不动旧缓存）。
    ///
    /// ⚠ 暂时只有单测在读它：入口是交互层（`/model`），一次性 CLI 用 `--models`。
    #[allow(dead_code)]
    pub async fn models(&mut self) -> Result<Vec<String>, LlmError> {
        let infos = self.llm.fetch_models().await?;
        self.set_model_catalog(std::sync::Arc::new(infos.into()));
        Ok(self.model_ids().unwrap_or_default())
    }

    pub fn set_model_catalog(&mut self, catalog: ModelCatalog) {
        self.model_info_resolved = catalog.get().is_some();
        self.model_infos = Some(catalog);
        if self.model_info_resolved {
            self.apply_model_info();
        }
    }

    fn model_entries(&self) -> Option<&[crate::llm::ModelInfo]> {
        self.model_infos.as_ref()?.get().map(Vec::as_slice)
    }

    /// 可用模型 id（`/model` 的候选）：从 `model_infos` **派生**，不再单独存一份。
    pub fn model_ids(&self) -> Option<Vec<String>> {
        self.model_entries()
            .map(|infos| infos.iter().map(|m| m.id.clone()).collect())
    }

    /// 解析**当前模型**的能力信息：窗口、单次输出上限、思考档位。
    ///
    /// 一次会话只试一次（失败也置位，别每轮都白打一次 `/models`）；`/model` 换模型时清掉重来。
    /// 拿不到就**保持配置值 / 内置默认**，只告警一次 —— 老端点、中转站、离线都不能因此失败。
    async fn resolve_model_info(&mut self) {
        if self.model_info_resolved {
            return;
        }
        // **显式配了 `context_window` 就不为它多发一次请求**（省一次往返，也让测试里的
        // 假端点不用多伺候一个连接）。`auto` 才问服务端；其能力信息一旦到手（比如 TUI
        // 启动时 `/model ` 候选已经拉过）就顺手用上。
        if self.config.context_window.is_none() && self.model_infos.is_none() {
            // 走**同一条**拉取路径（`models()` 顺便 `apply_model_info`），别两份实现
            let cancel = self.cancel.clone();
            let result = tokio::select! {
                _ = cancel.cancelled() => return, // 没查完，下次回合仍可再查
                result = self.models() => result,
            };
            if let Err(e) = result {
                crate::notice::warn(format!(
                    "拉模型能力失败（窗口 / max_tokens 上限用配置里的）：{e}"
                ));
            }
        } else if self.model_infos.is_some() {
            if self.model_entries().is_none() {
                // 启动时的请求仍在进行，下一轮再应用结果。
                return;
            }
            self.apply_model_info();
        }
        self.model_info_resolved = true;
    }

    /// 把已拉到的 `GET /models` 条目应用到当前模型（窗口 / 输出上限 / 告警）。
    ///
    /// 幂等：没有当前模型那条就什么都不做。`models()` 拉到之后也会调它（TUI 启动那条路）。
    fn apply_model_info(&mut self) {
        let model = self.llm.model.clone();
        let Some(info) = self
            .model_entries()
            .and_then(|infos| infos.iter().find(|m| m.id == model))
            .cloned()
        else {
            crate::notice::warn(format!(
                "端点没列出模型 {model}：窗口 / max_tokens 上限用配置里的"
            ));
            return;
        };
        self.config.resolved_context_window = info.context_window;
        self.config.resolved_max_output = info.max_output_tokens;
        // 上限交给客户端去**夹**（配置值本身不动：那是用户写的东西，只在告警里说清楚）
        self.llm
            .set_max_output_limit(info.max_output_tokens.map(|n| n as u64));
        if let (Some(reserved), Some(limit)) = (self.config.reserved_tokens, info.max_output_tokens)
            && reserved > limit
        {
            crate::notice::warn(format!(
                "reserved_tokens {reserved} 超过服务端上限 {limit}：按 {limit} 用\
                 （它同时是每请求的 max_tokens 与输入预算的预留）"
            ));
        }
    }

    /// 当前模型支持的思考档位（`/thinking` 的候选）：`none` + 服务端 `supported_levels`。
    ///
    /// 没解析到（老端点 / 离线 / 还没跑过回合）→ 退回本地的四档
    /// （[`crate::config::reasoning_levels`]）。`none` 永远在里面：那是**关闭思考**（发
    /// `thinking: {type: disabled}`），不属于服务端的 effort 档位。
    pub fn thinking_levels(&self) -> Vec<String> {
        let supported = self
            .model_entries()
            .and_then(|infos| infos.iter().find(|m| m.id == self.llm.model))
            .and_then(|m| m.effort.as_ref())
            .map(|e| e.supported_levels.clone())
            .unwrap_or_default();
        if supported.is_empty() {
            return crate::config::reasoning_levels()
                .map(str::to_string)
                .collect();
        }
        let mut out = vec![crate::config::REASONING_NONE.to_string()];
        for level in supported {
            if !out.contains(&level) {
                out.push(level);
            }
        }
        out
    }

    /// 切模型（`/model <id>`）：**只改本会话**（内存 + 客户端实例），**不写配置文件**。
    ///
    /// 为什么不写回：`/model` 是**会话级**动作（"这次想用另一个模型试试"），一旦顺手改了
    /// `config.toml`，之后每一个新会话（包括别的项目里的）默认模型都跟着变了 —— 当场看不出来，
    /// 事后极难查。改默认值请用 `pie setup` / 手改配置。
    ///
    /// 切换本身会落到历史的每条 assistant 消息上（`Message.model`）——复盘时才分得清
    /// "这条是哪个模型跑的"；只靠配置里的"当前值"是答不了的。
    ///
    /// ⚠ 暂时只有单测在读它：入口是交互层的 `/model` 命令。
    #[allow(dead_code)]
    pub fn model(&mut self, name: &str) {
        let previous = std::mem::replace(&mut self.config.model, name.to_string());
        self.llm.model = name.to_string();
        // 换模型 → 窗口 / 输出上限 / 思考档位都可能不同，能力信息重新解析
        self.model_info_resolved = false;
        self.config.resolved_context_window = None;
        self.config.resolved_max_output = None;
        self.llm.set_max_output_limit(None);
        if previous != name {
            self.log_llm_change();
            self.bus.emit(
                Topic::ModelChanged,
                || json!({"previous":previous,"current":name}),
            );
            self.bus.send(Event::Session(SessionEvent::ModelChanged {
                previous,
                current: name.to_string(),
            }));
        }
    }

    /// 切思考深度（`/thinking <none|low|high|max>`）：同上，**只影响本会话**、不写配置文件。
    #[allow(dead_code)] // 入口是交互层的 `/thinking`
    pub fn reasoning_effort(&mut self, level: &str) {
        let previous = self
            .config
            .normalized_reasoning_effort()
            .map(str::to_string);
        self.config.reasoning_effort = level.to_string();
        let now = self
            .config
            .normalized_reasoning_effort()
            .map(str::to_string);
        self.llm.set_reasoning_effort(now.as_deref());
        if previous != now {
            self.bus.emit(
                Topic::ThinkingChanged,
                || json!({"previous":previous,"current":now}),
            );
            self.log_llm_change();
        }
    }

    /// **打开一个会话目录**：已经有会话就 [`Session::load`]，没有就 [`Session::new`]（空会话）。
    ///
    /// 这是“不关心第一次还是第 N 次”的入口；要断言状态就用 `load`（必须在）/ `new`
    /// （必须空）。裸 `new` 到首次写入时才会检查冲突，
    /// 所以“按目录打开”一律走这条。
    pub fn open(
        dir: &Path,
        config: &Config,
        llm: LlmClient,
        registry: Registry,
    ) -> Result<Self, String> {
        if dir.join(crate::entry::FILE).exists() || dir.join(MESSAGES_FILE).exists() {
            Self::load(dir, config, llm, registry)
        } else {
            Ok(Self::new(config, Some(dir), llm, registry))
        }
    }

    /// 老会话的 `meta.json` 兜底（**真相层只有 `session.jsonl`**，这个文件已退场）。
    ///
    /// 有就读、没就跳过；日志里的值（`custom` / header）后面会盖过它 —— 这里只是"日志里没有时"的起点。
    fn load_legacy_meta(&mut self, dir: &Path) {
        let meta: Value = fs::read_to_string(dir.join(META_FILE))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_else(|| json!({}));
        if let Some(u) = meta.get("usage") {
            self.usage = serde_json::from_value(u.clone()).unwrap_or_default();
        }
        self.title = meta
            .get("title")
            .and_then(Value::as_str)
            .map(str::to_string);
        self.compaction.windows = meta
            .get("windows")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(PathBuf::from)
                    .collect()
            })
            .unwrap_or_default();
        // 压缩事件流水（与消息里的 `compaction` 指针同车落盘）
        // 逐条解析：单条坏（手改过？）只丢那条，不让整份流水变空
        self.compaction.events = meta
            .get("compaction_events")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|e| serde_json::from_value(e.clone()).ok())
                    .collect()
            })
            .unwrap_or_default();
    }

    /// 把 `header.fork` 指的那段**父会话前缀**物化进 `messages`（fork-delta）。
    ///
    /// 父的原文不进本会话文件（`header.fork` 只是指针），所以每次载入都要去父文件投影一次。
    /// 失败给的是**可操作**的错（"改用 Inherit::Brief"），因为 fork 点被父的压缩/压实毁掉是常态。
    fn materialize_fork(&mut self, dir: &Path) -> Result<(), String> {
        let Some(fork) = &self.journal.header.fork else {
            return Ok(());
        };
        // 子会话第一次 /clear 已将前缀一起收进窗口，不能再插一遍。
        if self.journal.entries.iter().any(|e| {
            matches!(e,
                crate::entry::Entry::Compaction { compaction, .. }
                    if compaction.kind == crate::entry::CompactionKind::Session
                        && compaction.range.is_some()
                        && compaction.path.is_some()
            )
        }) {
            return Ok(());
        }
        let prefix = Self::fork_prefix(dir, fork, 0)?;
        self.prefix_len = prefix.len();
        self.messages.splice(1..1, prefix);
        Ok(())
    }

    /// 把「这个 fork 点之前的全部历史」物化出来。**递归**：父自己可能也是 fork 出来的
    /// （孙会话），它的前缀住在祖父文件里 —— 只读父文件拿到的只有父自己那几句。
    fn fork_prefix(
        dir: &Path,
        fork: &crate::entry::Fork,
        depth: usize,
    ) -> Result<Vec<Message>, String> {
        // 深度上限：防手改出环（A → B → A）把栈打穿
        if depth >= 16 {
            return Err(format!(
                "fork 链太深（第 {depth} 层还指向 {}），可能成环了",
                fork.session
            ));
        }
        let parent_dir = dir.join(&fork.path);
        let parent_log = crate::entry::read(&parent_dir.join(crate::entry::FILE)).map_err(|e| {
            format!(
                "父会话读不出来（fork 点 {} 在 {}）：{e}",
                fork.entry,
                parent_dir.display()
            )
        })?;
        let mut prefix = match &parent_log.header.fork {
            Some(up) => Self::fork_prefix(&parent_dir, up, depth + 1)?,
            None => Vec::new(),
        };
        let history = crate::entry::fork_history(&parent_log, &fork.entry).map_err(|e| {
            format!("无法恢复父会话的 fork 点 {}：{e}\n  → 改用 Inherit::Brief（蒸馏经验），或重开一段对话", fork.entry)
        })?;
        prefix.extend(Self::fork_messages(&history));
        Ok(prefix)
    }

    /// 从会话目录恢复：主路是 `session.jsonl`（header + entry 投影），老会话回退
    /// `meta.json` + `messages.jsonl`。
    pub fn load(
        dir: &Path,
        config: &Config,
        llm: LlmClient,
        registry: Registry,
    ) -> Result<Self, String> {
        let mut session = Self::at(dir.to_path_buf(), config, llm, registry);
        session.resumed = true;
        session.load_legacy_meta(dir);
        // 消息来源：**v3 走 entry 流**（`session.jsonl`）；老会话（`messages.jsonl`）兜底读，
        // 下一次 `save` 就会把真相层重建成 entry 流。
        let log_path = dir.join(crate::entry::FILE);
        let mut restored: Vec<Message> = Vec::new();
        let mut restored_ids: Vec<Option<String>> = Vec::new();
        let mut skipped: Vec<String> = Vec::new();
        if log_path.exists() {
            let (journal, cursor) = crate::entry::read_snapshot(&log_path)?;
            let proj = crate::entry::project(&journal, None)?;
            session.persist.saved = journal.entries.len();
            session.persist.id_offset = journal.id_offset();
            session.persist.cursor = Some(cursor);
            if proj.title.is_some() {
                session.title = proj.title;
            }
            session.journal = journal;
            // 水位在 `-r` 回来之后还算不算数：日志里“压缩”出现在**最后一次用量上报之后**
            // → 那个上报数是压缩前量的，拿它判水位会一 resume 就再压一次。
            let (mut last_usage, mut last_compact) = (None, None);
            for (i, e) in session.journal.entries.iter().enumerate() {
                match e {
                    crate::entry::Entry::Usage { .. } => last_usage = Some(i),
                    crate::entry::Entry::Compaction { .. } => last_compact = Some(i),
                    _ => {}
                }
            }
            session.compaction.watermark_stale = matches!(
                (last_compact, last_usage),
                (Some(c), Some(u)) if c > u
            );
            // system prompt 一律按当前配置重建（历史里那份会过时，见 `save` 的注释）
            let mut msgs = Vec::with_capacity(proj.messages.len());
            let prompt_id = session.journal.entries.first().map(|e| e.id());
            for (m, id) in proj.messages.into_iter().zip(proj.ids) {
                if m.role == "system" && id.as_deref() == prompt_id {
                    continue; // 只重建开头的提示词，中途插入的 system 属于对话
                }
                msgs.push(m);
                restored_ids.push(id);
            }
            restored = msgs;
            // fork-delta：父前缀住在**父会话文件**里 → 按 header.fork 物化到那个点
            session.materialize_fork(dir)?;
        } else {
            let messages_path = dir.join(MESSAGES_FILE);
            // **按字节读、逐行容错**：一行坏就整份会话打不开（`-r` 直接报错）比丢那一行差得多。
            // 两种坏法都得忍：写了一半的残行（对端断死之前 / 手改过的文件），以及被砍在
            // 多字节字符中间的 UTF-8（`from_utf8_lossy` 会变成 U+FFFD → 那行 JSON 解析失败 → 跳过）。
            let bytes = fs::read(&messages_path)
                .map_err(|e| format!("读取会话消息失败 {}: {e}", messages_path.display()))?;
            let text = String::from_utf8_lossy(&bytes);
            for (n, line) in text.lines().enumerate() {
                if line.trim().is_empty() {
                    continue;
                }
                let Ok(value) = serde_json::from_str::<Value>(line) else {
                    skipped.push(format!("第 {} 行不是合法 JSON", n + 1));
                    continue;
                };
                // 旧 system（提示词 / 窗口摘要）丢掉：按当前提示词重建
                if value.get("role").and_then(Value::as_str) == Some("system") {
                    continue;
                }
                match serde_json::from_value::<Message>(value) {
                    Ok(msg) => restored.push(msg),
                    Err(e) => skipped.push(format!("第 {} 行不是合法消息: {e}", n + 1)),
                }
            }
        }
        if !skipped.is_empty() {
            // 不静默：丢了什么、丢了几行说清楚（下一次 `save` 就会把这行去掉）
            crate::notice::warn(format!(
                "会话消息有 {} 行读不出来，已跳过：{}",
                skipped.len(),
                skipped.join(" / ")
            ));
        }
        // 防御一：带 tool_calls 却没有 reasoning_content 的 assistant 消息补空串
        // （thinking 模式回放这种历史会被 DeepSeek 判 400）
        for m in &mut restored {
            if m.tool_calls.is_some() && m.reasoning_content.is_none() {
                m.reasoning_content = Some(String::new());
            }
        }
        // 防御二：坏消息**一律就地修，不剪尾巴**。
        //
        // 坏消息两种：空 assistant（断流只剩半条回复）与 `[请求失败] …`（`push_error_turn` 的本地记账）。
        // 日志是 append-only 的：剪掉（pop）的消息下次载入又会投影回来，而一旦后面又追加了新消息，
        // 它就变成「中间」的、被这里当中间处理 → 视图不一致。所以统一：空 assistant 换占位
        // （否则每轮都撞 400），`[请求失败]` 原样留着（标 `synthetic`、有正文，合法）。
        let mut patched = 0usize;
        let mut first_patched = 0usize;
        let mut failed_kept = 0usize;
        for (i, m) in restored.iter_mut().enumerate() {
            if m.is_empty_assistant() {
                if patched == 0 {
                    first_patched = i;
                }
                patched += 1;
                *m = placeholder_assistant();
            } else if is_error_turn(m) {
                // 本地记账：标成 synthetic（不计轮次），内容照旧 —— 它记录了那次为什么失败
                // 只数**这次才标上**的：否则每次 `-r` 都会把同一条再报一遍
                if !m.synthetic {
                    failed_kept += 1;
                }
                m.synthetic = true;
            }
        }
        if patched > 0 {
            crate::notice::warn(format!(
                "历史第 {} 条是断流残留（空回复），已就地换成占位说明；后面的 {} 条对话保留",
                first_patched + 1,
                restored.len() - first_patched - 1
            ));
        }
        if failed_kept > 0 {
            // **诊断级**（`crate::notice::debug`）：这是宿主的内部记账，用户不能据此做任何事。
            // 那次失败本身在消息流里是一条红色的 `✗`（`Cell::Error`，回放时还原），
            // 所以这句只对改核心的人有用。
            crate::notice::debug(format!(
                "历史里有 {failed_kept} 条「请求失败」记账（不是模型说的话），已标注保留；后面的对话不受影响"
            ));
        }
        // 视图之外的状态（`system` / `usage` / 压缩流水 / 工具状态）先重放：**必须在下面
        // 「按 `windows` 重建窗口摘要」之前** —— 那份列表就是从 `compaction_event` 条目补出来的，
        // 晚于它重建就是空跑（v3 会话从此只剩 `project()` 投影那一份摘要）。
        session.replay_custom();
        // 用户轮数：`synthetic` 的（注入的图片消息，role 也是 user）不算轮次；
        // fork 前缀里的也算（它同样是这段对话的"问过几句"）
        session.turn_count = restored.iter().filter(|m| m.starts_turn()).count()
            + session.messages[1..1 + session.prefix_len]
                .iter()
                .filter(|m| m.starts_turn())
                .count();
        if session.title.is_none() {
            // 旧文件没有 title：从首个用户消息补（不立刻写回，下次 save 就带上了）
            session.title = restored
                .iter()
                .find(|m| m.starts_turn() && !m.hidden)
                .and_then(|m| match &m.content {
                    Some(Content::Text(t)) => first_line(t),
                    _ => None,
                });
        }
        // 文件里的旧 system（提示词 / 窗口摘要）都已丢掉 → 按 `windows` 列表**重建**窗口摘要：
        // 摘要文本随 `head/tail` 配置与提示词变化，重建比留着旧的更准。
        let window_summaries = session.window_summary_messages()?;
        // 去重：账本里那条折叠（`compaction{kind:session}`）被 `project()` 投影成一条 assistant
        // 摘要，而下面又按 `windows` 重建一份 system 摘要 —— 同一块出现两遍（实测：一块窗口的
        // 头一条就是这份重复体，而且它会被下一次 `/clear` 当成普通消息归档进新块）。
        // 重建那份才是唯一来源（跟着 `head/tail` 配置走）；`windows` 一份都没有
        // （`[compaction.session]` 关掉 / 块被删）时才留着投影那份，否则就什么都没了。
        if !window_summaries.is_empty() {
            let mut i = 0;
            while i < restored.len() {
                if Self::is_fold_summary(&restored[i]) {
                    restored.remove(i);
                    if i < restored_ids.len() {
                        restored_ids.remove(i);
                    }
                } else {
                    i += 1;
                }
            }
        }
        // 旧格式首次保存或自动追加时，整段历史必须与新消息一起提交。
        // 这里只建内存账本，不能逐条 record 触发自动落盘，留下只迁了一半的会话。
        if session.persist.cursor.is_none() {
            use crate::entry::{Base, Entry};
            // 旧格式没有逐条时间。首次恢复时保留原消息文件的时间，避免迁移把旧会话排到今天。
            let legacy_time = fs::metadata(dir.join(MESSAGES_FILE))
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(crate::entry::local_timestamp);
            if let Some(time) = &legacy_time {
                session.journal.header.timestamp.clone_from(time);
            }
            if let Some(title) = &session.title {
                session.journal.push(Entry::Title {
                    base: Base::new("", None),
                    title: title.clone(),
                    auto: true,
                })?;
            }
            for event in &session.compaction.events {
                session.journal.push(Entry::Compaction {
                    base: Base::new("", None),
                    compaction: crate::entry::Compaction::from_event(event),
                })?;
            }
            for path in &session.compaction.windows {
                if !session
                    .compaction
                    .events
                    .iter()
                    .any(|ev| ev.raw_path() == path)
                {
                    session.journal.push(Entry::Compaction {
                        base: Base::new("", None),
                        compaction: crate::entry::Compaction::from_event(
                            &context::CompactEvent::Session {
                                path: path.clone(),
                                folded: None,
                                tokens_before: None,
                            },
                        ),
                    })?;
                }
            }
            session.flush_usage();
            for message in &restored {
                session.journal.push_with_offset(
                    Entry::Message {
                        base: Base::new("", None),
                        message: message.clone(),
                    },
                    0,
                )?;
                if let Some(time) = &legacy_time
                    && let Some(Entry::Message { base, .. }) = session.journal.entries.last_mut()
                {
                    base.timestamp.clone_from(time);
                }
                restored_ids.push(session.journal.leaf().map(str::to_owned));
            }
        }
        let window_count = window_summaries.len();
        session.messages.extend(window_summaries);
        session.messages.extend(restored);
        // 视图的 entry id 表（压缩记账要用）：system + 父前缀 + 窗口摘要（None）+ 自己的
        let mut ids: Vec<Option<String>> = Vec::with_capacity(session.messages.len());
        ids.push(session.journal.entries.first().map(|e| e.id().to_string()));
        // 父级 id 只在父日志内有效，不能成为本会话压缩操作的端点。
        ids.extend(std::iter::repeat_n(None, session.prefix_len));
        ids.extend(std::iter::repeat_n(None, window_count));
        ids.extend(restored_ids);
        debug_assert_eq!(ids.len(), session.messages.len());
        session.ids = ids;
        // 工具 / 扩展状态：从 `custom` 条目重放（exec 追加聚合、`tool:*` 覆盖）
        // 重放出来的是"日志里那份"（`system` patch 折叠的结果）→ 它就是基线：
        // 下面按配置重建时，两者的差别会被记成一条新 patch（对齐 pi：转录记它有的，配置是期望值，
        // 差别追加成 patch）。
        session.system.logged = Some(system_state(&session.system.prompt));
        session.sync_system(SystemSync::Full);
        Ok(session)
    }

    /// 账本里的折叠（`compaction{kind:session}`）被投影成的那条消息 —— 正文就是窗口摘要本身
    /// （`project()` 给的是 `assistant` + `synthetic`，前缀标记与 [`context::window_summary_text`] 共一个）。
    ///
    /// 载入时要认得它：`window_summary_messages()` 会按 `compaction.windows` **重建**同一份摘要，
    /// 投影那份留着就是同一段历史出现两遍，而且它会被下一次 `/clear` 当成普通消息归档进新块。
    fn is_fold_summary(m: &Message) -> bool {
        m.synthetic && context::is_window_summary_text(&m.content_text())
    }

    /// 依次重建窗口摘要。读不到归档时保留日志恢复的原文，供 history 展开。
    fn window_summary_messages(&mut self) -> Result<Vec<Message>, String> {
        // 不看 `compaction` 总开关：`/clear` 归档出的窗口块就是要说的历史，启动时一律按
        // 当前配置的 head/tail（没配 `[compaction.session]` 就用默认 3/5）重算摘要。
        let session_config = self
            .config
            .compaction
            .as_ref()
            .and_then(|c| c.session.clone())
            .unwrap_or_default();
        let mut out = Vec::new();
        for (i, block) in self.compaction.windows.iter().enumerate() {
            let mut dicts = context::load_window_dicts(block);
            let recovered = dicts.is_empty();
            if recovered {
                let messages = match self.compaction.recovered.entry(block.clone()) {
                    std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                    std::collections::hash_map::Entry::Vacant(e) => {
                        let Some(mut messages) =
                            crate::entry::window_history(&self.journal, block)?
                        else {
                            continue; // 只有路径、没有范围的旧记录无法恢复。
                        };
                        // 第一次 /clear 也收进了不占本地 entry 的父前缀。
                        if i == 0
                            && let Some(fork) = &self.journal.header.fork
                        {
                            messages.splice(0..0, Self::fork_prefix(&self.path, fork, 0)?);
                        }
                        crate::notice::warn(format!(
                            "窗口归档 {} 无法读取，已从会话日志恢复",
                            block.display()
                        ));
                        e.insert(messages)
                    }
                };
                dicts = messages
                    .iter()
                    .map(serde_json::to_value)
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| e.to_string())?;
            }
            let body = context::summarize_turns(&dicts, session_config.head, session_config.tail);
            let text = if recovered {
                context::recovered_window_summary(&body)
            } else {
                context::window_summary_text(block, &body)
            };
            let mut msg = Message::system(text);
            msg.compaction = Some(Compaction::session(block.as_path(), None));
            out.push(msg);
        }
        Ok(out)
    }

    /// 追加一条用户消息（不含模型调用）。
    pub fn push_user(&mut self, text: &str) {
        self.take_title(text);
        self.push_message(Message::user(text));
        self.turn_count += 1;
    }

    /// 追加一批消息（策略步 / 注入历史）：**user 消息**才会动标题与轮数（`synthetic` 不算）。
    ///
    /// 开头的 `system` 消息**不是**又一条历史消息，而是**换掉 system prompt 本身**
    /// （见 [`Session::set_system_override`]）—— 它就是「改提示词」的唯一入口：
    /// `p.chat(Prompt::system_user("你是评审", "看这段"))` 发出去就是那两条消息。
    /// 多条按 `\n\n` 合成一条 system；中段（非开头）的 `system` 仍按普通消息入历史。
    fn push_messages(&mut self, messages: Vec<Message>) {
        let mut rest = messages.into_iter().peekable();
        let mut system: Vec<String> = Vec::new();
        while rest.peek().is_some_and(|m| m.role == "system") {
            let text = rest.next().map(|m| m.content_text()).unwrap_or_default();
            if !text.trim().is_empty() {
                system.push(text);
            }
        }
        if !system.is_empty() {
            self.set_system_override(system.join("\n\n"));
        }
        for m in rest {
            if m.starts_turn() {
                self.take_title(&m.content_text());
                self.turn_count += 1;
            }
            self.push_message(m);
        }
    }

    /// 换掉**整份** system prompt：照抄，给什么就是什么（不拼任何层）。
    ///
    /// 落成 `custom{system}`（last-wins）→ `-r` / `/clear` / 压实后都还在（不然用户注入的角色
    /// 提示会在恢复会话时静默消失）。值没变就不写，避免每轮一条 entry。
    fn set_system_override(&mut self, text: String) {
        if self.system.prompt.get(crate::config::PREAMBLE) == Some(text.as_str()) {
            return;
        }
        self.system.prompt = crate::config::SystemPrompt::verbatim(text);
        self.commit_system();
    }

    /// 换**这条会话的工作目录**：`cwd` 换掉、提示词重拼（`messages[0]` 里那几层跟着变）。
    ///
    /// `workspace` **一个字都不动** —— 它是**会话的家**（`session.path` 在哪、`<ws>/.pie/sessions/`、
    /// `Attach::Latest` 的匹配范围），attach 那一刻就定了，物理上搬不走：
    /// 改它只会让「会话在 ws1、行为按 ws2」这种分裂写得出。跨项目请 `Pie::open(repo2)` 另开一条。
    ///
    /// 所以这里只做两件事：`config.cwd = dir`（工具目录 + 提示词最深一层）+ 重拼提示词。
    /// 整份提示词被 `chat(messages)` / `system_override` 换过 → 一个字都不动。
    ///
    /// 目录**真变了**就广播 [`SessionEvent::CwdChanged`]（与 `/cd` 那条 [`Session::adopt_process_cwd`]
    /// 同一个事件）：发在重拼之后，监听者看到的是新目录，不是半截状态。
    ///
    /// ⚠ 只影响**接下来**的请求；已经发出去的历史不会被改写（压缩 / 缓存都还按原样）。
    pub fn set_cwd(&mut self, dir: &Path) {
        let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
        let previous = self.effective_cwd();
        let changed = self.config.cwd.as_deref() != Some(dir.as_path());
        self.config.cwd = Some(dir.clone());
        if !self.system.prompt.is_verbatim() {
            self.sync_system(SystemSync::Full);
        }
        if changed {
            if previous != dir {
                self.bus.emit(
                    Topic::CwdChanged,
                    || json!({"previous":previous,"current":dir}),
                );
            }
            self.bus
                .send(Event::Session(SessionEvent::CwdChanged { to: dir }));
        }
    }

    /// TUI 的 `/cd`：真 `chdir` 之后把新目录交给会话，**只换 cwd，不重拼提示词**。
    ///
    /// 与 [`Session::set_cwd`] 的区别就是“要不要重拼”：`/cd` 的语义是**换个干活的地方**，
    /// 而 `SYSTEM.md` / `AGENTS.md` / `MEMORY.md` 那几层是**开会话时那套**（“项目”没变）——
    /// 切到一个目录就默默换人设，比“规则陈旧一点”难查得多。要新的一套就重开一个 `pie`。
    ///
    /// 数据根**不动**（会话目录 / 作用域根 / task 账本都在 attach 时定了）：切目录只是换个
    /// 干活的地方，把历史 / 黑板一起搬走会让人找不到刚才那些 task。
    ///
    /// 提示词里唯一会跟着变的是 `runtime` 那一节（每个回合开头按 cwd 重拼，见
    /// `sync_system(SystemSync::Runtime)`）—— 它本来就说的是“现在在哪”。
    ///
    /// 这里读的必须是**进程 cwd**（刚 chdir 过，它就是新目录；会话级 cwd 还是旧的）。
    /// `current_dir()` 失败（目录被删）时退回 `"."`：与 [`Config::effective_cwd`] 同一个兜底口径 ——
    /// 空 `PathBuf` 会被当成“没给目录”，`"."` 至少还是“当前目录”。
    pub fn adopt_process_cwd(&mut self) {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        self.adopt_cwd(&cwd);
    }

    /// `adopt_process_cwd` 的落地体（进程 cwd 只是它的一个来源）：只换 cwd、不重拼提示词，
    /// 真变了就广播 `CwdChanged`。
    ///
    /// 拆出来只为一件事：让测试能不透 `std::env::set_current_dir`（那是**进程全局**状态，
    /// 会跟其他并行用例抢 cwd）。
    fn adopt_cwd(&mut self, dir: &Path) {
        let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
        let previous = self.effective_cwd();
        let changed = self.config.cwd.as_deref() != Some(dir.as_path());
        self.config.cwd = Some(dir.clone());
        if changed {
            if previous != dir {
                self.bus.emit(
                    Topic::CwdChanged,
                    || json!({"previous":previous,"current":dir}),
                );
            }
            self.bus
                .send(Event::Session(SessionEvent::CwdChanged { to: dir }));
        }
    }

    /// 提示词**变了**就记一条**增量**（只含变了的节），语义对齐 pi 的
    /// `diffSystemPromptSections`：`Entry::System` 是 patch，回放时按 `name` 折叠。
    ///
    /// 基线是"日志里那份"（`system_logged`：建会话时来自 system 消息，之后每次写 patch 更新）。
    /// 规则：模式变了（进 / 出整份照抄）→ 整条；`verbatim` 只有一节 → 整条；其余 → 只写变了的节。
    fn note_system(&mut self) {
        let current = system_state(&self.system.prompt);
        if self.system.logged.as_ref() == Some(&current) {
            return;
        }
        let (verbatim, sections) = &current;
        let delta: Vec<crate::config::Section> = match &self.system.logged {
            Some((logged_verbatim, logged)) if *logged_verbatim == *verbatim && !*verbatim => {
                sections
                    .iter()
                    .filter(|(name, text)| !logged.iter().any(|(n, t)| n == name && t == text))
                    .map(|(name, text)| crate::config::Section {
                        name: name.clone(),
                        text: text.clone(),
                    })
                    .collect()
            }
            _ => sections
                .iter()
                .map(|(name, text)| crate::config::Section {
                    name: name.clone(),
                    text: text.clone(),
                })
                .collect(),
        };
        if delta.is_empty() {
            return;
        }
        self.record(crate::entry::Entry::System {
            base: crate::entry::Base::new("", None),
            verbatim: *verbatim,
            sections: delta,
            text: None,
        });
        self.system.logged = Some(current);
    }

    /// 同步 `messages[0]`：**整份重建**（`Full`）或**只换运行时那一节**（`Runtime`）。
    ///
    /// 两个入口共用一条收尾（[`Session::commit_system`]）：
    /// - `Full`：按当前配置重建分节（`-r` / `/clear` / `/cd` / 换提示词）；
    ///   整份照抄（`chat(messages)` 给的 system）原样保留 —— 覆盖的语义是"我给的进去、一个字不加"。
    /// - `Runtime`：只换 cwd 那一节（每回合开头校准），内容没变就什么都不做。
    fn sync_system(&mut self, what: SystemSync) {
        match what {
            // 整份：`chat(messages)` 给过覆盖（verbatim）就**原样提交**它，否则按配置重建
            SystemSync::Full => {
                if !self.system.prompt.is_verbatim() {
                    self.system.prompt = crate::config::SystemPrompt::build(&self.config);
                }
                self.commit_system();
            }
            // 只换运行时那一节：覆盖模式下**一个字都不加**
            SystemSync::Runtime => {
                if self.system.prompt.is_verbatim() {
                    return;
                }
                let text = crate::config::runtime_state(&self.effective_cwd());
                if self.system.prompt.get(crate::config::RUNTIME) == Some(text.as_str()) {
                    return;
                }
                self.system.prompt.set(crate::config::RUNTIME, text);
                self.commit_system();
            }
        }
    }

    /// **把当前 system prompt 落到两处**：`messages[0]`（发出去的那条）+ 日志里的增量 patch。
    ///
    /// 两步必须成对：只写 message 不写 patch → `-r` 之后提示词回到旧基线；只写 patch 不写
    /// message → 这一回合发出去的还是旧的。
    fn commit_system(&mut self) {
        // ① `messages[0]`：`content` = 渲染后的文本（发出去的就是它），
        //    `sections` = 分节（只进会话文件，对齐 pi 的 `SystemMessage.sections`）。
        let message = Message::system_with_sections(
            self.system.prompt.render(),
            self.system.prompt.sections(),
        );
        match self.messages.first_mut() {
            Some(first) => *first = message,
            None => self.messages.push(message),
        }
        // ② 日志：只记变了的节（`note_system`）
        self.note_system();
    }

    /// 还没有标题时，用这句话的第一行命名（自动命名也留痕，`-r` 的列表里名字才不会漂）。
    pub fn rename(&mut self, title: &str) -> Result<(), String> {
        let title = first_line(title).ok_or("标题不能为空")?;
        if self.title.as_ref() == Some(&title) {
            return Ok(());
        }
        self.title = Some(title.clone());
        self.record(crate::entry::Entry::Title {
            base: crate::entry::Base::new("", None),
            title: title.clone(),
            auto: false,
        });
        self.bus
            .emit(Topic::Renamed, || json!({"title":title,"auto":false}));
        Ok(())
    }

    fn take_title(&mut self, text: &str) {
        if self.title.is_some() {
            return;
        }
        self.title = first_line(text);
        if let Some(t) = self.title.clone() {
            self.bus
                .emit(Topic::Renamed, || json!({"title":t,"auto":true}));
            self.record(crate::entry::Entry::Title {
                base: crate::entry::Base::new("", None),
                title: t,
                auto: true,
            });
        }
    }

    /// 创建和重载 fork 都只继承用户与助手的文本。
    fn fork_messages(history: &[Message]) -> Vec<Message> {
        let mut seeded: Vec<Message> = Vec::new();
        for m in history {
            if m.compaction.is_some() || m.role == "system" {
                continue;
            }
            if m.tool_calls.is_some() || m.tool_call_id.is_some() {
                continue;
            }
            let text = m.content_text();
            if text.trim().is_empty() {
                continue;
            }
            let mut inherited = match m.role.as_str() {
                "assistant" => Message::assistant(text),
                "user" => Message::user(text),
                _ => continue,
            };
            inherited.synthetic = m.synthetic;
            inherited.follow_up = m.follow_up;
            inherited.hidden = m.hidden;
            inherited.source = m.source.clone();
            seeded.push(inherited);
        }
        seeded
    }

    /// 把父的**前缀**装进来（`Pie::fork` 的内部实现，**不对外**）。
    ///
    /// - `fork = Some((点, 父 id))`：fork-delta —— 只记"我从父的哪个 entry 长出来"，父历史留在父文件里；
    /// - `fork = None`：内联复制（父没有落盘文件可指）—— 前缀写成自己的 `message` entries（纯追加）。
    ///
    /// 只收 `user` / `assistant` 的**文本**：`system` 是会话自己的（不能有两条），
    /// 工具消息丢掉（前缀里没有配对的 `tool_calls`，原样回传会被服务端 400）。
    /// 插在现有 system 之后、其余消息之前；`turn_count` 按 user 条数累加。
    pub fn fork_delta(
        &mut self,
        history: &[Message],
        fork: Option<(crate::entry::Fork, Option<String>)>,
    ) {
        let seeded = Self::fork_messages(history);
        if seeded.is_empty() && fork.is_none() {
            return;
        }
        self.turn_count += seeded.iter().filter(|m| m.starts_turn()).count();
        match fork {
            Some((point, parent)) => {
                // fork-delta：前缀的真相在父文件里（`header.fork` 指过去）→ 本会话不写 entries，
                // 视图里的 `ids` 是 `None`（每次 load 按 header.fork 物化）。
                let n = seeded.len();
                let at = usize::from(self.messages.first().is_some_and(|m| m.role == "system"));
                self.messages.splice(at..at, seeded);
                self.ids.splice(at..at, std::iter::repeat_n(None, n));
                self.prefix_len = n;
                self.journal.header.fork = Some(point);
                self.journal.header.parent = parent.map(|session| crate::entry::Parent { session });
            }
            None => {
                // 内联复制：没有父文件可指 → **直接写成自己的 `message` entries**（纯追加，
                // 不再靠压实重写）。子会话是新建的，视图里目前只有 system prompt，
                // 所以一条条 record 落进日志的顺序就是视图顺序。
                debug_assert!(self.messages.len() == 1, "内联 fork 只应发生在新会话上");
                for m in seeded {
                    let id = self.record(crate::entry::Entry::Message {
                        base: crate::entry::Base::new("", None),
                        message: m.clone(),
                    });
                    self.messages.push(m);
                    self.ids.push(id);
                }
            }
        }
    }

    /// **注入一条上下文消息**（对齐 pi 的 `custom_message`）：模型看得到，用户没说过。
    ///
    /// - 投影成一条 **user** 消息，但 `synthetic = true`：**不计轮数、不当标题**；
    /// - `source = custom:<custom_type>`：`-r` 复盘能看出"这不是人说的"；
    /// - `display = false` → 界面不画（`Message::hidden`），但请求里照样带着。
    ///
    /// 谁用：插件 / 嵌入方要把"外部事实"（测试结果、外部事件、别的 agent 的结论）塞给模型。
    /// ⚠ 只能落在**回合边界**（不要在工具执行中间插——那会打断 `tool_calls` 的配对）。
    pub fn inject(&mut self, custom_type: &str, text: &str, display: bool) {
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        let id = self.record(crate::entry::Entry::CustomMessage {
            base: crate::entry::Base::new("", None),
            custom_type: custom_type.to_string(),
            content: text.to_string(),
            display,
        });
        let mut msg = Message::user(text);
        msg.synthetic = true;
        msg.hidden = !display;
        msg.source = Some(crate::inbox::Source {
            session: format!("custom:{custom_type}"),
            name: None,
        });
        // ⚠ 真相层已经写过 `CustomMessage` 了 → 这里**别再写一条 `Message`**，
        // 否则 `-r` 时 `project()` 会把同一条注入投影成两遍。
        self.push_injected(msg, id);
    }

    /// 模型请求失败（外部因素：网络 / 服务端错 / 协议错）→ 往历史里补一条 assistant 消息
    /// （内容 = 错误信息）。
    ///
    /// 不补的话 `push_user` 那条 user 就成了**没有回答的悬空提问**：历史里出现连续两条 user、
    /// resume 回放也莫名其妙（实测这种历史 API 收，但语义上是脏的）。与取消同款——
    /// 取消补 `CANCEL_TEXT`，失败补 `[请求失败] <错误>`；调用方仍然拿到 `Err`（界面照旧报错），
    /// 只是历史里这对 user/assistant 始终成对。
    fn push_error_turn(&mut self, err: &LlmError) {
        self.push_message(Message::assistant(format!("{ERROR_TURN_PREFIX}{err}")));
    }

    /// 清掉历史**尾部**的失败收尾消息（[`Session::push_error_turn`] 写的 `[请求失败] …`）。
    ///
    /// 重试前必须清（见 [`TurnInput::Retry`]）：那条消息是**本地记账**，不是模型说过的话。
    /// 连续失败几次就有几条，一起清。返回清掉的条数。
    ///
    /// **摘掉的同时往真相层记一条 `drop`**（`CompactionKind::Drop` = 这条不进上下文）：日志是
    /// append-only 的，不记这一笔的话，下次载入会把这条记账又投影回历史里 —— 这正是
    /// 「一次断流就吞掉之后几十条对话」那个 bug 的源头（`load` 以前见到它就截断到尾巴）。
    /// `ids` 一起 pop：压缩记账是按 `messages` 下标对 `ids` 的，错位就会压错消息。
    fn drop_error_turns(&mut self) -> usize {
        let mut dropped = 0;
        while self.messages.last().is_some_and(is_error_turn) {
            self.messages.pop();
            let id = self.ids.pop().flatten();
            if let Some(id) = id {
                self.push_compaction_ops(vec![crate::entry::Compaction {
                    kind: crate::entry::CompactionKind::Drop,
                    target: Some(id),
                    range: None,
                    text: None,
                    path: None,
                    tool: None,
                    folded: None,
                    tokens_before: None,
                    legacy_details: None,
                }]);
            }
            dropped += 1;
        }
        dropped
    }

    /// 发请求前的历史自洽检查：丢掉「半条回复」（见 [`Message::is_empty_assistant`]）。
    ///
    /// 这种消息只可能来自断流 / 服务端空回复。它留在历史里 → 之后**每一轮**请求都被判
    /// 400（`content or tool_calls must be set`），而 `push_error_turn` 只会往后追加、
    /// 永远不会清掉它 —— 会话就废了。每轮开头（含首轮）都清一次：已经被污染的老会话，
    /// 下一次提问就自己好了。返回丢掉的条数。
    fn sanitize_history(&mut self) -> usize {
        // 空 assistant：**换成占位**而不是删（删了 `ids` 就错位，而且后面那条消息会直接接到
        // 前面那条 user 上 —— 拼出一条用户没写过的消息）。占位有正文，不会再撞 400。
        let mut patched = 0;
        for m in &mut self.messages {
            if m.is_empty_assistant() {
                *m = placeholder_assistant();
                patched += 1;
            }
        }
        // 换占位是**就地改视图**、不产生 entry → 手动让 `history` 的缓存锚点看见
        if patched > 0 {
            self.view_rev += 1;
        }
        // 尾部的「请求失败」收尾消息清掉（与 `load` 同口径）：它只是本地记账，
        // 不该当模型的话回传。用户失败后**不重试、直接发新消息**时靠这条把它带走。
        let dropped = self.drop_error_turns();
        if patched + dropped > 0 {
            self.bus.emit(
                Topic::HistoryChanged,
                || json!({"reason":"sanitize","dropped":dropped,"patched":patched}),
            );
            crate::notice::debug(format!(
                "历史里有 {} 条本地记账消息（断流残留 {patched} / 请求失败 {dropped}），发请求前已处理",
                patched + dropped
            ));
        }
        patched + dropped
    }

    /// 把一条消息写进历史，并广播 [`TurnEvent::Message`]（**这条消息组装完了**）。
    ///
    /// 所有写入口都走这里（user / assistant / tool 结果 / 取消与失败的收尾回执）：`message` 事件
    /// 因此与 `messages` 里那条**一一对应、同序** —— 消费者拿它就能重建对话，不必自己拼增量。
    fn push_message(&mut self, message: Message) {
        // 真相层：一条消息 = 一条 entry（压缩以外的路径**只追加**）
        let id = self.record(crate::entry::Entry::Message {
            base: crate::entry::Base::new("", None),
            message: message.clone(),
        });
        self.push_view(message, id);
    }

    /// [`Session::inject`] 专用：真相层**已经**写过 `Entry::CustomMessage` 了。
    ///
    /// 那条 `CustomMessage` 是这条消息的**唯一**真相（`project()` 会把它投影回一条 `synthetic`
    /// user 消息），所以这里**不再**写 `Entry::Message`，只补内存视图 + 广播事件 ——
    /// 要是两条都写，`-r` 之后 `project()` 会把同一条注入投影成**两遍**（踩过）。
    fn push_injected(&mut self, message: Message, id: Option<String>) {
        self.push_view(message, id);
    }

    /// 把一条消息挂进视图 + 广播事件（真相层由调用方负责）。
    fn push_view(&mut self, message: Message, id: Option<String>) {
        let event = TurnEvent::Message {
            message: message.clone(),
        };
        let draft = if message.role == "assistant" {
            self.draft.take()
        } else {
            None
        };
        self.messages.push(message);
        self.ids.push(id);
        let message = self.messages.last().unwrap();
        let id = self.ids.last().unwrap();
        if !message.hidden && !message.synthetic && message.role != "system" {
            self.bus.emit(Topic::MessageCompleted,||{
                let (message_id,attempt)=draft.unwrap_or_else(||(self.bus.id("m"),1));
                json!({"message_id":message_id,"attempt":attempt,"entry_id":id,"status":"completed","message":visible_message(message)})
            });
        }
        if let Some(id) = &message.input_id
            && message.follow_up.is_some()
        {
            self.bus.emit(
                Topic::InputConsumed,
                || json!({"input_id":id,"mode":message.follow_up}),
            );
        }
        self.bus.send(Event::Turn(event));
    }

    /// 订阅只读事件。支持精确路径、域通配和 *。凭据 drop 时退订。
    pub fn observe(
        &self,
        name: &str,
        f: impl Fn(&Fact) + Send + Sync + 'static,
    ) -> Result<Subscription, String> {
        self.bus.observe(name, f)
    }
    pub fn hook(
        &self,
        name: &str,
        f: impl Fn(&mut Hook<'_>) -> Result<(), String> + Send + Sync + 'static,
    ) -> Result<Subscription, String> {
        self.bus.hook(name, f)
    }
    pub fn install_ui(&self, f: impl Fn(crate::ui::Msg) + Send + Sync + 'static) {
        self.state.ui.install(f)
    }

    /// 订阅本会话的事件（`name`：`"*"` = 全部，其余 = 只要这一类，见 [`Event::name`]）。
    /// 返回的凭据 **drop 即退订**。
    ///
    /// 回调拿的是 **`&mut Event`**：「动作前」的事件（现在只有 `tool_call`）可以在里面**改写**
    /// （`name` / `arguments`，白名单见 [`crate::event::apply_rewrite`]），按注册顺序链式生效。
    /// 返回 `Ok(())` = 通过、`Err(理由)` = **否决**（只对动作前的事件有含义）。
    ///
    /// ⚠ 监听者跑在**发事件的那条线程**上，`aturn` 期间 Session 还正被 `&mut` 借用 ——
    /// 所以监听者里别阻塞、更别碰同一个 `Session`（要异步就自己往 channel 里丢）。
    pub fn on(
        &self,
        name: &str,
        listener: impl Fn(&mut Event) -> Result<(), String> + Send + Sync + 'static,
    ) -> Subscription {
        self.bus.on(name, listener)
    }

    /// 请求取消当前回合（`Esc` 就是它）。
    ///
    /// ⚠ 回合跑到一半时 `Session` 正被 `&mut` 借走（TUI / 绑定的锁都握在跑回合的那个任务里）
    /// —— 外部**拿不到 `&Session`** 来调这个。要回合外取消，先取一份
    /// [`Session::cancel_handle`]，见那里的例子。`aturn` 开头会 `reset()`，所以上一回合的取消
    /// 不会污染下一回合。
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    /// 有上报的请求累计值。旧历史缺上报时不推算、不填零。
    pub fn reported_total(&self) -> Option<i64> {
        let mut totals = self.journal.entries.iter().filter_map(|entry| match entry {
            crate::entry::Entry::Message { message, .. } => message.usage.as_ref()?.total_tokens,
            _ => None,
        });
        let first = totals.next()?;
        Some(totals.fold(first, i64::saturating_add))
    }

    /// 换掉这个会话的工具集（**只影响之后的分发**：下一回合 `tool_specs` / `dispatch` 读它）。
    ///
    /// ⚠ 插件工具声明的**事件订阅**（`Registry::extensions`）是构造时挂到总线上的，这里不会重挂
    /// —— 中途换工具集只该换“能调哪些工具”，不该换事件订阅。
    pub fn tools(&mut self, tools: Registry) {
        self.registry = tools;
    }

    /// 拿一个**取消句柄**（`Cancel` 的克隆，内部共享同一个信号）——**在回合开始之前**取。
    ///
    /// 为什么需要这个接口：回合跑着时 `Session` 正被 `&mut` 借走，外部拿不到 `&Session` 去调
    /// [`Session::cancel`]。所以调用方（TUI 的 `Esc` / 绑定的 `stop()`）都在构造时留一份：
    ///
    /// ```ignore
    /// let cancel = session.cancel_handle();   // 回合前留好
    /// // …另一个任务里 session.aturn(..) 正在跑…
    /// cancel.cancel();                        // 想停就停
    /// ```
    pub fn cancel_handle(&self) -> Cancel {
        self.cancel.clone()
    }

    /// 拿一个**事件出口句柄**（`EventBus` 的克隆，内部是 `Arc`）——同样给「拿不到 `&Session`」的场合：
    /// 回合跑着时锁被那个任务握着，订阅方（比如 Python 绑定）在构造时先留一份，之后就能随时 `on(..)`。
    /// 大多数 Rust 调用方直接用 [`Session::on`]。
    pub fn bus_handle(&self) -> EventBus {
        self.bus.clone()
    }

    /// 按注册名取一个工具的**句柄**（[`crate::tools::ToolHandle`]）：拿到它就能再把那个工具调一次。
    ///
    /// 给扩展（以及内置策略）用：想在某个工具外面包一层（先看/改参数、再看/改结果），就得能
    /// 调回原来的实现。句柄自带本会话的取消信号 / 数据目录 / 会话级状态 / 转录快照，
    /// 所以 [`crate::tools::ToolHandle::call`] 除了参数不要别的上下文。
    ///
    /// ⚠ **回合进行中拿不到**：那时 `Session` 正被跑回合的任务 `&mut` 借走（绑定那句
    /// 「session 正忙」就是它）。所以扩展要「调回原工具」只有两条路：回合开始前就把句柄取好留着，
    /// 或者走决策点的回话（`ReplaceCall`）让循环自己调。名字不在注册表里 → `None`。
    pub fn tool(&self, name: &str) -> Option<ToolHandle> {
        let ctx = Ctx::with_cancel(
            self.cancel.clone(),
            self.config.storage.clone(),
            self.state.clone(),
        )
        .with_config(self.config.clone())
        .in_session(&self.path)
        .with_session(self.view())
        .with_actions(self.actions.clone())
        .with_tools(std::sync::Arc::new(crate::tools::ToolInvoker::new(
            self.registry.clone(),
        )));
        self.registry.handle(name, ctx)
    }

    /// 跑一个完整回合：追加用户消息 → 反复「问模型 → 执行工具」→ 返回最终答复。
    /// **不落盘会话**（由调用方 `save`）；压缩事件攒在 `compaction_events`，随 `save` 一起落盘。
    ///
    /// 回合语义：工具失败文本化后照常回传、达到 `max_steps` 就把
    /// 最后一段 assistant 文本当答复（不额外追加消息）、`tool` 结果与 `tool_call_id` 严格配对。
    ///
    /// 按次（不在配置里）的执行旋钮：
    ///   - `max_steps`：单回合最多问几次模型；`None` = 不限。
    ///   - `stream`：`None` = 默认（客户端都实现了 `stream()` → 流式）；`Some(false)` 强制一次性
    ///     `complete()`（事件里不再有增量，只推一次 `Answer`）。
    ///   - `parallel_tools`：同一批 `tool_calls` 是否**并发**执行；`None` = 跟随 `config.parallel_tools()`
    ///     （默认 true）。工具共享可变状态时必须 `Some(false)`（改为按模型返回顺序串行）。
    ///   - `request_options`：本回合模型请求的**按次覆盖**（见 [`RequestOptions`]）——思考深度
    ///     （`None` = 用客户端自身的 / 配置值；空串 / `none` = 关闭思考）与 `response_format`
    ///     （`Text` 默认 = 不发该字段；`JsonObject` = 要求合法 JSON，⚠ 还得自己在 prompt 里交代）。
    ///     **只影响本回合的请求**：不改配置、不写回文件。
    ///
    /// **取消不是形参**：信号住在 [`Session::cancel`]，`aturn` 开头 `reset()` 一次。触发时：
    ///   - 模型请求中的取消 → 直接收尾（不追加 assistant 消息）；
    ///   - 工具执行中的取消 → shell 会杀掉整个进程组，**未执行的 `tool_calls` 补 `CANCEL_TEXT` 的
    ///     tool 消息**（保证每个 `tool_call_id` 都有配对结果、API 序列合法）；
    ///   - 两种收尾都往历史里写一条 `CANCEL_TEXT` 的 assistant 消息，并把它作为本轮答复返回。
    pub async fn aturn(
        &mut self,
        input: &str,
        max_steps: Option<usize>,
        parallel_tools: Option<bool>,
        request_options: RequestOptions<'_>,
    ) -> Result<String, LlmError> {
        self.run_turn(
            TurnInput::User(input, Vec::new(), None),
            max_steps,
            parallel_tools,
            request_options,
        )
        .await
    }

    pub async fn turn_with_files(
        &mut self,
        text: &str,
        files: Vec<InputFile>,
        steps: Option<usize>,
        options: RequestOptions<'_>,
    ) -> Result<String, LlmError> {
        self.run_turn(TurnInput::User(text, files, None), steps, None, options)
            .await
    }

    pub async fn run_queued(
        &mut self,
        item: PendingInput,
        steps: Option<usize>,
        options: RequestOptions<'_>,
    ) -> Result<String, LlmError> {
        let _ = item.announced.await;
        self.run_turn(
            TurnInput::User(&item.text, item.files, Some(item.id)),
            steps,
            None,
            options,
        )
        .await
    }

    /// 仅在用户消息真正写入历史时确认消费。附件错误不会留下空的 user。
    async fn accept_user(
        &mut self,
        text: &str,
        files: Vec<InputFile>,
        id: Option<String>,
        mode: Option<FollowUpMode>,
    ) -> Result<(), LlmError> {
        let cancel = self.cancel.clone();
        let result = tokio::select! {
            biased;
            _=cancel.cancelled()=> Err(LlmError::Protocol("已停止".into())),
            result=self.input_message(text, files)=>result,
        };
        let mut msg = result.inspect_err(|err| {
            if let Some(id) = &id {
                self.bus.emit(
                    Topic::InputRemoved,
                    || json!({"input_id":id,"error":err.to_string()}),
                );
            }
        })?;
        msg.follow_up = mode;
        msg.input_id = id;
        if msg.starts_turn() {
            self.take_title(if text.trim().is_empty() && !msg.attachments.is_empty() {
                &msg.attachments[0].name
            } else {
                text
            });
            self.turn_count += 1;
        }
        self.push_message(msg);
        Ok(())
    }

    // Unlike tool output, a user-selected attachment must never be silently dropped.
    async fn input_message(
        &mut self,
        text: &str,
        files: Vec<InputFile>,
    ) -> Result<Message, LlmError> {
        if files.is_empty() {
            return Ok(Message::user(text));
        }
        let mut parts = vec![json!({"type":"text","text":text})];
        let mut metadata = Vec::new();
        for InputFile { name, data } in files {
            let Some(data) = data else {
                let path = self.effective_cwd().join(&name);
                if !path.is_file()
                    || !path.canonicalize().is_ok_and(|p| {
                        self.effective_cwd()
                            .canonicalize()
                            .is_ok_and(|cwd| p.starts_with(cwd))
                    })
                {
                    return Err(LlmError::Protocol(format!("工作区文件已失效：{name}")));
                }
                let reference = format!("工作区文件（需要时使用 read 读取）：{name:?}");
                parts.push(json!({"type":"text","text":reference}));
                metadata.push(crate::llm::InputAttachment {
                    id: String::new(),
                    name,
                    mime: "workspace".into(),
                    size: 0,
                });
                continue;
            };
            let ext = Path::new(&name)
                .extension()
                .and_then(|s| s.to_str())
                .map(|s| format!(".{}", s.to_lowercase()))
                .unwrap_or_default();
            let mut mime = config::mime_of_ext(&ext).unwrap_or("text/plain");
            let size = data.len();
            let hash = config::hash_id(&data);
            let fail = |why: &str| LlmError::Protocol(format!("{name}：{why}"));
            let (suffix, delivered) = if config::is_image_ext(&ext) {
                let reader = image::ImageReader::new(std::io::Cursor::new(&data))
                    .with_guessed_format()
                    .map_err(|_| fail("图片格式无效"))?;
                if reader.format().map(|f| f.to_mime_type()) != Some(mime)
                    || reader.into_dimensions().is_err()
                {
                    return Err(fail("图片损坏或格式与扩展名不符"));
                }
                let suffix = config::image_ext(mime);
                let upload = if self.config.files.api {
                    self.ensure_image_file(&data, mime).await
                } else {
                    None
                };
                let part = if let Some(file_id) = upload {
                    Delivered::Uploaded { file_id }
                } else if self.config.files.image_fallback && size <= INLINE_MAX_BYTES {
                    self.store_copy(&data, suffix)
                        .ok_or_else(|| fail("保存图片失败"))?;
                    Delivered::Inline {
                        mime: mime.into(),
                        data,
                    }
                } else {
                    return Err(fail(
                        "图片上传失败或未启用，内联图片需开启 files.image_fallback 且不超过 8 MiB",
                    ));
                };
                (suffix, Some(part))
            } else if let Some(kind) = config::doc_kind(&ext) {
                if !self.config.files.api || self.config.files.purpose == config::DocPurpose::Off {
                    return Err(fail("文档需要启用 [files] api 和文档解析"));
                }
                let purpose = if kind == config::DocKind::Data {
                    Purpose::UserData
                } else {
                    Purpose::from_doc(self.config.files.purpose)
                        .ok_or_else(|| fail("未启用文档解析"))?
                };
                let file_id = self
                    .ensure_file(&data, mime, &ext, purpose)
                    .await
                    .ok_or_else(|| fail("文档上传失败"))?;
                (
                    config::safe_ext(&ext),
                    Some(Delivered::Uploaded { file_id }),
                )
            } else {
                if size > 256 * 1024 {
                    return Err(fail("文本附件上限 256 KiB，项目内的大文件请使用工作区引用"));
                }
                let body = std::str::from_utf8(&data)
                    .ok()
                    .filter(|t| !t.contains('\0'))
                    .ok_or_else(|| fail("不支持此文件类型"))?;
                mime = "text/plain";
                parts.push(json!({"type":"text","text":format!("文件 {name:?} 的内容：\n{body}")}));
                (".txt", None)
            };
            if let Some(part) = delivered {
                parts.extend(Message::attachment_parts(&[part]));
            }
            metadata.push(crate::llm::InputAttachment {
                id: format!("file-{hash}{suffix}"),
                name,
                mime: mime.into(),
                size,
            });
        }
        Ok(Message {
            role: "user".into(),
            content: Some(Content::Parts(parts)),
            attachments: metadata,
            ..Default::default()
        })
    }

    /// 追加一批消息后跑一个回合（SDK 的 `Chat` 用它投递策略步算出来的输入）。
    ///
    /// 与 [`Session::aturn`] 的区别只有"输入从哪来"：那边是一条 user 文本，这边是一批现成消息。
    pub async fn aturn_messages(
        &mut self,
        messages: Vec<Message>,
        max_steps: Option<usize>,
        parallel_tools: Option<bool>,
        request_options: RequestOptions<'_>,
    ) -> Result<String, LlmError> {
        self.run_turn(
            TurnInput::Messages(messages),
            max_steps,
            parallel_tools,
            request_options,
        )
        .await
    }

    /// **重试上一回合**（上一轮以 [`LlmError`] 收场时用）：把失败留下的收尾消息清掉，
    /// 拿同一份历史再问一次——**不新增 user 消息**（历史里那条提问还在）。
    ///
    /// 为什么不是「再发一句『继续』」：那会让模型看到“用户又催了一次”，
    /// 而且重试几次就攒几句废话；真正的意图只是“再试一次刚才那次失败”。
    ///
    /// 历史里没有用户输入（比如 `/reset` 之后）→ 什么也不做，返回 `Ok("")`。
    pub async fn retry(
        &mut self,
        max_steps: Option<usize>,
        parallel_tools: Option<bool>,
        request_options: RequestOptions<'_>,
    ) -> Result<String, LlmError> {
        self.run_turn(TurnInput::Retry, max_steps, parallel_tools, request_options)
            .await
    }

    /// [`Session::aturn`] / [`Session::retry`] 的公共壳：回合的 `TurnStart` / `TurnDone` 在这里
    /// 统一发（**覆盖所有退出路径**：正常结束、取消、请求失败）——主体在 `aturn_inner`，
    /// 否则那几处 `return Err(..)` 会漏掉 `TurnDone`。
    async fn run_turn(
        &mut self,
        input: TurnInput<'_>,
        max_steps: Option<usize>,
        parallel_tools: Option<bool>,
        request_options: RequestOptions<'_>,
    ) -> Result<String, LlmError> {
        let started = std::time::Instant::now();
        // turn/before 也能等待用户，不能继承上一轮的取消标志。
        self.cancel.reset();
        let mut text;
        let input = match input {
            TurnInput::User(t, files, id) => {
                text = t.to_owned();
                let mode = id.as_ref().map(|_| FollowUpMode::Queue);
                if let Err(error) = self
                    .bus
                    .check(Hook::Input {
                        input: &mut text,
                        mode,
                    })
                    .and_then(|_| self.bus.check(Hook::Turn { input: &mut text }))
                {
                    self.follow_up.finish(TurnStatus::Failed);
                    if let Some(id) = id {
                        self.bus
                            .emit(Topic::InputRemoved, || json!({"input_id":id,"error":error}));
                    }
                    return Err(LlmError::Protocol(error));
                }
                TurnInput::User(&text, files, id)
            }
            other => other,
        };
        let mut progress = Progress {
            id: self.bus.id("t"),
            steps: 0,
            status: TurnStatus::Completed,
            step: None,
        };
        self.follow_up.state.lock_ok().turn = Some(progress.id.clone());
        self.bus.emit(
            Topic::TurnStarted,
            || json!({"turn_id":progress.id,"retry":matches!(input,TurnInput::Retry)}),
        );
        // 当前模型的能力信息（窗口 / 输出上限 / 思考档位）：一次会话解析一次，
        // 放在 TurnStart 之前 —— 压缩水位与 `max_tokens` 都要用它。
        self.resolve_model_info().await;
        // 先把出口 clone 出来（`EventBus` 内部是 `Arc`）：之后就不必再借 `self`。
        let bus = self.bus.clone();
        bus.send(Event::Session(SessionEvent::TurnStart {
            input: input.event_input(),
        }));
        let result = self
            .aturn_inner(
                input,
                max_steps,
                parallel_tools,
                request_options,
                &mut progress,
            )
            .await;
        if result.is_err() {
            progress.status = TurnStatus::Failed
        }
        self.follow_up.finish(progress.status);
        progress.finish_step(&self.bus);
        // 回合收尾：把本轮新增的工具状态（exec 代码块 / 画布图 / 插件 state）写进日志。
        // 成功失败都做 —— 工具跑过就有状态，不能因为这一轮报错就丢。
        self.flush_custom_state();
        let (answer, error) = match &result {
            Ok(answer) => (answer.clone(), None),
            Err(e) => (String::new(), Some(e.to_string())),
        };
        bus.send(Event::Session(SessionEvent::TurnDone {
            answer,
            error: error.clone(),
            elapsed_ms: started.elapsed().as_millis() as u64,
        }));
        bus.emit(Topic::TurnCompleted, || {
            json!({
                "turn_id":progress.id,"status":progress.status,"steps":progress.steps,
                "error":error,"elapsed_ms":started.elapsed().as_millis()
            })
        });
        result
    }

    /// 回合主体（原 `aturn`）：`TurnStart` / `TurnDone` 已由 [`Session::run_turn`] 统一包住。
    #[allow(clippy::too_many_arguments)]
    async fn aturn_inner(
        &mut self,
        input: TurnInput<'_>,
        max_steps: Option<usize>,
        parallel_tools: Option<bool>,
        request_options: RequestOptions<'_>,
        progress: &mut Progress,
    ) -> Result<String, LlmError> {
        // 事件出口：后面 `self.messages` 要被 `&mut` 借出去（压缩就地改写它）——先 clone 出来，
        // 整轮就不再借 `self` 了（`EventBus` 内部是 `Arc`）；取消信号同理。
        let bus = self.bus.clone();
        let cancel = self.cancel.clone();

        // 每轮开头：先收解释器代码块（压缩会把 `tool_calls` 删掉，这是最后的收集机会），
        // 再校准 system prompt 末尾那节（cwd 可能被 `/cd` 改过）——都必须先于任何请求
        self.sync_system(SystemSync::Runtime);
        // 上一个回合可能留下「半条回复」（断流 / 空回复）：**绝不能发给服务端**，见 `sanitize_history`。
        // 出错的那条已经由 `push_error_turn` 补上了，所以这里只是把残留清掉。
        self.sanitize_history();
        match input {
            TurnInput::User(text, files, id) => {
                let mode = id.as_ref().map(|_| FollowUpMode::Queue);
                if let Err(e) = self.accept_user(text, files, id, mode).await {
                    if cancel.is_cancelled() {
                        progress.status = TurnStatus::Cancelled;
                        return Ok(CANCEL_TEXT.to_owned());
                    }
                    return Err(e);
                }
            }
            TurnInput::Messages(msgs) => self.push_messages(msgs),
            TurnInput::Retry => {
                // 重试：**不新增提问**。失败留下的 `[请求失败] …` 已经由上面的
                // `sanitize_history` 清掉了（它每轮都清尾部的本地记账消息）。
                // 剩下的唯一要考虑的事：历史里根本没提问（比如 `/reset` 之后）
                // → 不发一轮只有 system 的空请求。
                if !self.messages.iter().any(|m| m.role == "user") {
                    crate::notice::debug("重试：历史里没有用户输入，什么也没做");
                    return Ok(String::new());
                }
            }
        }

        // 配置值拷出来（不长期借 `self.config`：后面还要 `&mut self` 做注入/降级）
        // 流式与否是**请求的属性**（`RequestOptions::stream()`：`None` = 客户端默认，即流式）——
        // 这里只问它一次，用来决定「非流式时要不要补一条 `Answer` 事件」。
        let use_stream = request_options.stream();
        // `parallel_tools: None` = 跟随配置（`[tools] parallel`）
        let use_parallel = parallel_tools.unwrap_or_else(|| self.config.parallel_tools());
        // 本回合的思考深度：**只用于给 assistant 消息留痕**（真正决定请求体的是 `request_options`
        // + 客户端自身）。按次覆盖优先，其次配置；`None` = 这次没开思考。
        let effort: Option<String> = match &request_options {
            RequestOptions::ChatCompletions {
                reasoning_effort, ..
            } => match reasoning_effort {
                Some(level) => crate::config::normalize_reasoning_effort(level).map(str::to_string),
                None => self
                    .config
                    .normalized_reasoning_effort()
                    .map(str::to_string),
            },
        };
        let mut steps = 0usize;
        let mut answer: Option<String> = None;
        let mut done = false;
        let mut cancelled = false;
        loop {
            progress.finish_step(&bus);
            // 取消检查点（每步开头；请求/工具内部的 race 另算）
            if cancel.is_cancelled() {
                cancelled = true;
                break;
            }
            // **apply point**：执行扩展排下的动作（宿主发来的方法调用，见 [`crate::action`]）。
            // 选在「每步开头」：上一批工具已回填完，历史里没有悬挂的 `tool_call`，
            // 此刻改配置 / 压缩都不会把发给 API 的序列弄乱。
            self.drain_actions();
            // **递话**（另一个 agent / 外部客户端）：与 `drain_actions` 同一个 apply point ——
            // 上一批工具已回填完，此刻插一条 user 不会把 tool_calls / tool 的配对弄乱。
            self.drain_inbox();
            if let Some(max) = max_steps
                && steps >= max
            {
                progress.status = TurnStatus::MaxStepsReached;
                // 达到步数上限：不再问模型，把历史里最后一段非空 assistant 文本当最终答复
                answer = self.messages.iter().rev().find_map(|m| match &m.content {
                    Some(Content::Text(t)) if m.role == "assistant" && !t.trim().is_empty() => {
                        Some(t.clone())
                    }
                    _ => None,
                });
                if !use_stream {
                    bus.send(Event::Turn(TurnEvent::Answer {
                        text: answer.clone().unwrap_or_default(),
                    }));
                }
                done = true;
                break;
            }
            // 只在整批工具结果到齐后插入用户消息。排队项只由下一回合领取。
            while !cancel.is_cancelled() {
                let item = {
                    let mut state = self.follow_up.state.lock_ok();
                    if !state
                        .pending
                        .front()
                        .is_some_and(|i| i.mode == FollowUpMode::Steer)
                    {
                        // 最后一条引导被撤回或拒绝时，沿用已有答复，不再空跑一轮。
                        if done {
                            state.turn = None;
                        }
                        break;
                    }
                    state.pending.pop_front().unwrap()
                };
                let PendingInput {
                    id,
                    mut text,
                    mode,
                    files,
                    announced,
                } = item;
                let _ = announced.await;
                if let Err(error) = bus.check(Hook::Input {
                    input: &mut text,
                    mode: Some(mode),
                }) {
                    bus.emit(Topic::InputRemoved, || json!({"input_id":id,"error":error}));
                    continue;
                }
                // 文件或校验失败只退回这一条，不能终止正在执行的任务。
                if self
                    .accept_user(&text, files, Some(id), Some(mode))
                    .await
                    .is_ok()
                {
                    done = false;
                }
            }
            if cancel.is_cancelled() {
                cancelled = true;
                break;
            }
            if done {
                break;
            }
            steps += 1;

            // 请求前：拿上一次 API 上报的水位判一次（本次会话还没发过请求 → 不压）
            let (_stats, events) = self.maybe_compact_tracked();
            send_compacted(&bus, &events, "automatic");

            // 历史尾巴挂着**悬空的 tool_calls**（`-r` 断在工具执行中途 / 调用方注入的历史）
            // → 先把这批工具跑完再问模型。不补的话下一个请求必 400（实测：
            // `insufficient tool messages following…`）。
            // ⚠ 这**真的会执行工具**（`bash` 会真跑），所以先打一条 warn 说明来历。
            if let Some(calls) = self.pending_tool_calls() {
                crate::notice::warn(format!(
                    "历史里有 {} 个还没执行的 tool_call：先补跑这批工具（不是新任务）",
                    calls.len()
                ));
                if self.run_tool_batch(&calls, use_parallel, "recovery").await {
                    cancelled = true;
                    break;
                }
                continue; // 回到顶部重新判水位 / 步数
            }

            progress.steps += 1;
            progress.step = Some(std::time::Instant::now());
            bus.emit(
                Topic::StepStarted,
                || json!({"turn_id":progress.id,"step":progress.steps}),
            );
            // 问一次模型（含三类“可自愈”错误的补救 + 记账 + 落历史）——见 `model_step`
            let step = match self.model_step(request_options, &bus, &effort).await {
                Ok(Some(step)) => step,
                Ok(None) => {
                    cancelled = true; // 模型请求被取消：不 push 任何消息
                    break;
                }
                Err(e) => return Err(e),
            };
            if step.tool_calls.is_empty() {
                answer = step.answer;
                if !use_stream {
                    // 非流式：正文从没被推过 → 用 answer 事件交出去（流式下已增量推过）
                    bus.send(Event::Turn(TurnEvent::Answer {
                        text: answer.clone().unwrap_or_default(),
                    }));
                }
                done = true;
                // 最后一次检查和关闭投递入口必须原子完成，纯文本回答也能接住引导。
                let mut state = self.follow_up.state.lock_ok();
                if state
                    .pending
                    .front()
                    .is_some_and(|i| i.mode == FollowUpMode::Steer)
                {
                    continue;
                }
                state.turn = None;
                break;
            }

            // —— 一批工具调用：并发（默认）或按模型返回顺序串行
            if self
                .run_tool_batch(&step.tool_calls, use_parallel, "model")
                .await
            {
                cancelled = true;
                break;
            }
        }

        if cancelled {
            progress.status = TurnStatus::Cancelled;
            // 历史里留一条终止消息，并把它当本轮答复
            self.push_message(Message::assistant(CANCEL_TEXT));
            if !use_stream {
                bus.send(Event::Turn(TurnEvent::Answer {
                    text: CANCEL_TEXT.to_string(),
                }));
            }
            return Ok(CANCEL_TEXT.to_string());
        }
        debug_assert!(done, "回合既没正常结束也没取消");
        // **回合收尾再 drain 一次**：插件常在"最后一批工具"里 `inject` / `send` 动作，
        // 而那两个是**排队档**（下一步生效）。不在收尾 drain 的话，模型恰好这一轮就答完 → 意图
        // 攒着没落地，随会话丢弃。放在这里仍然安全：此刻没有在飞的 `tool_calls`，插一条 user
        // 不会破坏配对（与循环顶部那个 apply point 同一个判据）。
        self.drain_actions();
        Ok(answer.unwrap_or_default())
    }

    /// 「问一次模型」这一步：请求 → （三类可自愈错误的补救重试）→ 记账 → 把 assistant 消息落进历史。
    ///
    /// `Ok(None)` = 请求期间被取消（不 push 任何消息，收尾由 `run_turn` 统一做）。
    /// `Err` = 已经 `push_error_turn`（历史里那条 user 不悬空），调用方直接向上抛。
    ///
    /// 三类自愈：① `file_id` 失效 → 降级历史里的附件块再试；② 文档块超每请求上限 → 降级最老的再试；
    /// ③ 上下文超限 → 无视水位强压一次再试（都只试一次，失败就抛）。
    async fn model_step(
        &mut self,
        request_options: RequestOptions<'_>,
        bus: &EventBus,
        effort: &Option<String>,
    ) -> Result<Option<StepResult>, LlmError> {
        let specs = self.registry.tool_specs();
        let called = match self.model_call(&specs, request_options).await {
            Ok(option) => option,
            Err(e) => {
                // file_id 失效（服务端删了 / 中途换了 key）：把历史里的图片块降级成文本占位、
                // 记录标失效（下次同图重传），再试一次——不然整个回合 400 报废。
                if e.is_stale_file_error() && self.downgrade_file_blocks() {
                    crate::notice::warn(format!(
                        "file_id 已失效，已把历史里的图片降级为占位文本并重试：{e}"
                    ));
                    match self.model_call(&specs, request_options).await {
                        Ok(option) => option,
                        Err(e) => {
                            self.push_error_turn(&e);
                            return Err(e);
                        }
                    }
                } else if e.is_file_limit_error() && self.enforce_document_budget(true) {
                    // 认不出哪些 id 是文档（老会话 / 同步没跑到）→ 兜底：把所有 file 块都算上，
                    // 降级最老的几个再试一次。总比整轮 400 强。
                    crate::notice::warn(format!(
                        "请求里的文档块超过每请求上限，已降级最老的几个并重试：{e}"
                    ));
                    match self.model_call(&specs, request_options).await {
                        Ok(option) => option,
                        Err(e) => {
                            self.push_error_turn(&e);
                            return Err(e);
                        }
                    }
                } else if e.is_context_overflow()
                    && self.config.compaction.as_ref().is_some_and(|c| c.auto)
                {
                    // 水位判据失手（本次会话还没上报过 / 单条输入就撑满窗口）：
                    // 无视水位强压一次（工具级 + 轮次级）再发——手动 `compact` 正是不看水位那条路。
                    let (stats, events) = self.compact_inner(context::CompactMode::Auto);
                    send_compacted(bus, &events, "overflow");
                    if stats.tools == 0 && stats.turns == 0 {
                        // 工具级 / 轮次级都压不动了 → 不自动归档：换窗口是用户的动作，
                        // 自动做会让模型在回合中途莫名「失忆」
                        crate::notice::warn(
                            "上下文超限且已无可压：可以 `/clear` 开新窗口，或调小单条工具输出上限",
                        );
                        self.push_error_turn(&e);
                        return Err(e);
                    }
                    crate::notice::warn(format!(
                        "上下文超限，已强制压缩（工具级 {} 条 / 轮次级 {} 轮）并重试一次",
                        stats.tools, stats.turns
                    ));
                    match self.model_call(&specs, request_options).await {
                        Ok(option) => option,
                        Err(e) => {
                            self.push_error_turn(&e);
                            return Err(e);
                        }
                    }
                } else {
                    // 放弃前把错误写进历史（否则这条 user 就没人应答了，见 `push_error_turn`）
                    self.push_error_turn(&e);
                    return Err(e);
                }
            }
        };
        let Some((result, thought_ms)) = called else {
            return Ok(None);
        };

        let tool_calls = result.tool_calls.clone();
        self.usage.record(&result.usage);
        bus.emit(Topic::UsageUpdated, || {
            let current = result.usage.total_tokens;
            let total = match (self.reported_total(), current) {
                (Some(a), Some(b)) => Some(a.saturating_add(b)),
                (previous, new) => previous.or(new),
            };
            json!({"usage":result.usage,"calls":self.usage.calls,"reported_total_tokens":total})
        });
        // 新的一次真上报到了 → 水位重新可信（之前的压缩 / `/clear` 已经体现在这个数上）
        self.compaction.watermark_stale = false;
        // 空回复（既没正文也没 `tool_calls`）在这里已经不存在了：`LlmClient` 的成功出口就把它
        // 判成 `Incomplete` 并走过了退避重试（见 `llm::empty_reply`）—— 所以拿到的回复一定能写进历史。
        // 请求后：provider 上报的 `prompt_tokens` 是最准的水位（上下文只增不减），拿它再判一次
        let (_stats, events) = self.maybe_compact_tracked();
        send_compacted(bus, &events, "automatic");
        self.push_message(Message {
            role: "assistant".into(),
            content: result
                .content
                .as_deref()
                .map(|c| Content::Text(c.to_string())),
            tool_calls: (!tool_calls.is_empty()).then(|| tool_calls.clone()),
            reasoning_content: result.reasoning_content.clone(),
            thought_ms,
            // 产生这条回复的模型 / 思考深度：**只进会话文件**（`to_api` 不带）。
            model: Some(self.llm.model.clone()),
            effort: effort.clone(),
            // 这次调用自己上报的用量（只进会话文件）：按轮 / 按模型归因靠它
            usage: Some(result.usage.clone()),
            ..Default::default()
        });
        Ok(Some(StepResult {
            answer: result.content,
            tool_calls,
        }))
    }

    /// 一次模型调用（流式 / 非流式两条路）；`Ok(None)` = 请求期间被取消（不 push 任何消息，
    /// 收尾由 `aturn` 统一做）。增量经本会话的 [`EventBus`] 推。
    async fn model_call(
        &mut self,
        specs: &[Value],
        request_options: RequestOptions<'_>,
    ) -> Result<Option<(LlmResult, Option<u64>)>, LlmError> {
        // 取消信号住在 `self`：先 clone 出来（`Arc`），后面就不必再借 `self`。
        let cancel = self.cancel.clone();
        if cancel.is_cancelled() {
            return Ok(None);
        }
        let bus = self.bus.clone();
        // 流式与否交给 `complete` 自己定（它看 `request_options`）——这里只管把增量翻成事件；
        // 非流式时这个闭包压根不会被调用。
        use crate::sync::LockExt;
        let draft = std::sync::Arc::new(std::sync::Mutex::new(Draft {
            attempt: 1,
            ..Default::default()
        }));
        let retry = draft.clone();
        let weak = bus.weak();
        let _guard = bus
            .observe("retry/scheduled", move |_| {
                if let Some(bus) = weak.get() {
                    let mut d = retry.lock_ok();
                    d.discard(&bus, "failed");
                    d.attempt += 1;
                }
            })
            .expect("retry topic");
        let call = self.llm.complete(
            &self.messages,
            specs,
            request_options,
            |chunk| match chunk {
                ChunkEvent::ContentDelta(d) => {
                    draft.lock_ok().delta(&bus, false, &d);
                    let ev = TurnEvent::ContentDelta { text: d };
                    bus.send(ev.into());
                }
                ChunkEvent::ReasoningDelta(d) => {
                    draft.lock_ok().delta(&bus, true, &d);
                    let ev = TurnEvent::ReasoningDelta { text: d };
                    bus.send(ev.into());
                }
                ChunkEvent::ToolCallDelta { .. } => {
                    draft.lock_ok().start(&bus);
                }
            },
        );
        let outcome = tokio::select! {
            result = call => result.map(Some),
            _ = cancel.cancelled() => Ok(None),
        };
        let mut d = draft.lock_ok();
        d.end_thought(&bus);
        if matches!(&outcome, Ok(Some(_))) {
            self.draft = d.id.take().map(|id| (id, d.attempt));
        } else {
            d.discard(
                &bus,
                if outcome.is_err() {
                    "failed"
                } else {
                    "cancelled"
                },
            );
        }
        outcome.map(|result| result.map(|reply| (reply, d.thought_ms)))
    }

    /// 执行**一批** `tool_calls` 并把结果回填进历史（模型要的、或历史里悬空的，都走这条）。
    ///
    /// 返回 `true` = 这批里有被取消的调用（调用方据此收尾）。
    ///
    /// 抽出来的理由：除了"模型刚返回的那批"，`aturn` 开头还要处理**历史里悬空的**那批
    /// （`-r` 断在工具执行中途 / `Chat::chat(Prompt::Messages([.. assistant(tool_calls)]))` 注入的）——
    /// 不补执行的话，下一个请求必 400（实测：`insufficient tool messages following…`）。
    async fn run_tool_batch(
        &mut self,
        tool_calls: &[ToolCall],
        use_parallel: bool,
        origin: &str,
    ) -> bool {
        let outcomes = self.dispatch_calls(tool_calls, use_parallel, origin).await;
        // 全部收尾后**按原顺序**回填 ToolMessage（并发/串行都是这个顺序 → 历史扁平序列一致，
        // compaction 的 step 批次 / keep_last_steps 认定不受影响）
        let mut interrupted = false;
        // 这一批要投给模型的附件（图 / 文档）：**不挂 tool 消息**，批次结束后统一投一条
        // `synthetic` user 消息 —— tool 消息里的 `file` 块服务端只当图片，文档会 400。
        let mut delivered: Vec<Delivered> = Vec::new();
        for (call, outcome) in tool_calls.iter().zip(outcomes) {
            let mut out = match outcome {
                Some(out) => out,
                // 被取消：每个 tool_call_id 都要有配对的 tool 消息，否则回放这段历史时
                // API 会拒；结果事件已在 `tool_call` 里推过
                None => {
                    interrupted = true;
                    ToolOutput::text(CANCEL_TEXT).cancelled()
                }
            };
            let name = call.function.name.as_str();
            // 产出物的会话侧收尾**放在消息构造之前**：要送给模型的图 / 文档按配置走 Files API
            // （`file_id`）或内联 base64。
            // 什么都没投递（上传失败 / 超限 / 文件没了）→ 这一批就没有附件消息（天然降级）。
            // ⚠ `&mut`：头区里的 `attachments` 是宿主消费的键，要在 `to_text()` 之前摘掉。
            let (attachments, parts) = self.settle_output(call, &mut out).await;
            delivered.extend(parts);
            // 工具状态：头区里的 `state` 是**宿主消费键**（`docs/tool-contract.md §8`）——
            // 收进会话槽（下次调用原样递回），并且不让模型在正文里看到它。
            // 以前只有 wasm 工具会写这个键，而没有任何人取 → 「state 往返」其实从没生效过。
            for value in crate::header::take(&mut out.headers, "state") {
                self.state.tool_states().commit(name, value);
            }
            // 工具自带落盘（bash / exec 超限）→ 消息**进历史前**就带上原文指针（工具级），
            // 并同步一条压缩流水（gc 靠它保住那份落盘原文）。
            // ⚠ 只有真落了盘才设：`compact_tools` 靠 `compaction.is_some()` 跳过「已压过」的
            // 消息，没落盘却设一段元数据会让工具级压缩永远压不动（曾经就是无条件标）。
            let mut msg = Message::tool_result(&call.id, name, out.to_text());
            // 结局只给界面回放用（不进 API）：工具的新 `status` 落进消息
            msg.status = Some(out.status);
            msg.attachments = attachments;
            let spill = out.body.spill.clone();
            if let Some(path) = &spill {
                self.compaction
                    .events
                    .push(context::CompactEvent::tool(name, path));
                msg.compaction = Some(Compaction::tool(path));
            }
            self.push_message(msg);
            // 工具自带落盘（消息里已带指针）→ 也写一条账本形态的 `compaction` entry
            // （`target`/`text` 无需：消息正文就是最终内容；只要账本信息供 `/stat` / 重开时重建事件）
            if let Some(path) = spill {
                self.push_compaction_ops(vec![crate::entry::Compaction {
                    kind: crate::entry::CompactionKind::Tool,
                    target: None,
                    range: None,
                    text: None,
                    path: Some(path),
                    tool: Some(name.to_string()),
                    folded: None,
                    tokens_before: None,
                    legacy_details: None,
                }]);
            }
        }
        if !delivered.is_empty() {
            // 图与文档**同一条路**：紧随 tool 消息之后的一条 synthetic user 消息。
            // `synthetic` → 不计轮次、不是压缩的轮次边界、TUI 也不画成用户输入。
            self.push_message(Message::user_with_attachments(ATTACHMENTS_NOTE, &delivered));
            // 服务端每个请求最多 20 个文档块（重复引用同一 id 也算）→ 就地降级最老的，保持可发。
            self.enforce_document_budget(false);
        }
        interrupted
    }

    /// 历史尾巴上挂着的、还没被回应的那批 `tool_calls`（`None` = 没有）。
    ///
    /// 来源：`-r` 断在"模型要了工具、工具还没跑完"的中间态；或调用方注入的一段历史。
    fn pending_tool_calls(&self) -> Option<Vec<ToolCall>> {
        let last = self.messages.last()?;
        if last.role != "assistant" {
            return None;
        }
        let calls = last.tool_calls.as_ref()?;
        (!calls.is_empty()).then(|| calls.clone())
    }

    /// 一批工具产出物的**会话侧收尾**：要送给模型的图 / 文档先上传（拿 `file_id`）。返回该批要投递的
    /// 附件（空 = 这一批没有附件消息）。
    ///
    /// **在消息进历史之前调**：附件由 `Message::user_with_attachments` 一次成型。
    ///
    /// ⚠ 附件不挂 tool 消息：2026-11-29 实测，tool 消息里的 `file` 块服务端**一律当图片** ——
    /// 文档会被回「uploaded for OCR and cannot be used as images」/「unsupported image」。
    /// 所以图文与文档**同一条路**：紧随 tool 消息的一条 `synthetic` user 消息（`synthetic` → 不计轮次、
    /// 不是压缩的轮次边界、TUI 不画成用户输入）。
    ///
    /// **副本与投递是两件事**（[`Session::store_copy`]）：图 / 文档每次都先在会话里落一份
    /// （`<会话>/files/`，删会话即回收），**跟传不传无关**。
    ///
    /// 投递（能不能让模型看到）取决于配置：
    ///
    /// - `files.api` → 先走 Files API 上传：拿到 `file_id` 就只挂 id（历史里不存图）；
    /// - 否则（或上传失败）→ **只有 `image_fallback` 开着才回退内联 base64**（`image_url` data URI）——
    ///   图会留在历史里每轮重发，所以有 `INLINE_MAX_BYTES` 上限，超了只告警不内联；
    /// - 两条都走不通 → 这次不送图（正文那句「已读取图片…」与头区 `image` / `mime` 仍在）。
    ///
    /// 文档只有上传一条路（协议不认内联文档）。源文件被换过（大小对不上）就不送；
    /// `Preview`（只给界面）只登记、不投递。
    ///
    /// **头区的 `attachments` 也由这一组函数解析**（插件交附件的唯一通道）：`*.sh` / `*.py` 只会输出
    /// 文本，拿不到 [`Attachment`] 这个类型 —— 所以它们在头区里写路径（路径 / 路径数组 /
    /// `{"path", "purpose"}`），由 [`Session::take_declared_attachments`] 摘出来变成与内置工具同样的
    /// 附件，走同一条投递路。它是**宿主消费的键**：读出来就从头区删掉，模型看不到（与 `state` 同款）。
    ///
    /// 展示元数据跟随各自的 tool 消息。模型附件仍在整批工具回填后合并投递。
    async fn settle_output(
        &mut self,
        call: &ToolCall,
        out: &mut ToolOutput,
    ) -> (Vec<InputAttachment>, Vec<Delivered>) {
        let declared = self.take_declared_attachments(call, out);
        let mut previews = Vec::new();
        let mut delivered = Vec::new();
        let cancel = self.cancel.clone();
        for att in out.attachments.iter().chain(&declared) {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                preview = self.deliver_attachment(att, &mut delivered) => {
                    if let Some(preview) = preview { previews.push(preview); }
                }
            }
        }
        (previews, delivered)
    }

    /// 头区 `attachments` 键 → 附件列表（**插件交附件的唯一通道**）。
    ///
    /// 与内置工具共用投递逻辑。文件缺失和未知格式会跳过，关闭投递的文档只展示文件信息。
    /// 它是**宿主消费的键**：`header::take` 读出来就从头区删掉，模型看不到（与 `state` 同款）。
    fn take_declared_attachments(&self, call: &ToolCall, out: &mut ToolOutput) -> Vec<Attachment> {
        let name = call.function.name.as_str();
        let mut declared: Vec<Attachment> = Vec::new();
        for value in crate::header::take(&mut out.headers, "attachments") {
            let items: Vec<&Value> = match &value {
                Value::Array(items) => items.iter().collect(),
                single => vec![single],
            };
            for item in items {
                declared.extend(self.declared_attachment(name, item));
            }
        }
        declared
    }

    /// 头区 `attachments` 的**单个条目** → 附件（`None` = 认不出或文件不在，已告警）。
    ///
    /// 条目形状：字符串 = 路径；对象 = `{"path": …, "purpose": …}`（purpose 只给文档用）。
    fn declared_attachment(&self, name: &str, item: &Value) -> Option<Attachment> {
        let (raw, purpose) = match item {
            Value::String(path) => (path.as_str(), None),
            Value::Object(map) => match map.get("path").and_then(Value::as_str) {
                Some(path) => (path, map.get("purpose").and_then(Value::as_str)),
                None => {
                    crate::notice::debug(format!("{name}: attachments 条目没有 path，跳过"));
                    return None;
                }
            },
            _ => {
                crate::notice::debug(format!(
                    "{name}: attachments 条目既不是路径也不是对象，跳过"
                ));
                return None;
            }
        };
        self.classify_declared(name, raw, purpose)
    }

    /// 头区条目里的路径**当场核一遍**再定种类：**不在了 / 不是文件 / 扩展名不认识 → `None`**
    /// （只告警，不算工具错误 —— 插件写错路径不该把整批产出卡住）。
    fn classify_declared(
        &self,
        name: &str,
        raw: &str,
        purpose: Option<&str>,
    ) -> Option<Attachment> {
        let path = Path::new(raw);
        // 与 read 一样保留原始路径，校验和投递都相对会话 cwd。
        let ext = path
            .extension()
            .map(|e| format!(".{}", e.to_string_lossy().to_ascii_lowercase()))
            .unwrap_or_default();
        let Ok(meta) = std::fs::metadata(self.effective_cwd().join(path)) else {
            crate::notice::debug(format!(
                "{name}: attachments 里的 {} 不在了，跳过",
                path.display()
            ));
            return None;
        };
        if !meta.is_file() {
            crate::notice::debug(format!(
                "{name}: attachments 里的 {} 不是文件，跳过",
                path.display()
            ));
            return None;
        }
        let Some(mime) = config::mime_of_ext(&ext) else {
            crate::notice::debug(format!(
                "{name}: attachments 里的 {} 不是认识的图片 / 文档扩展名，跳过",
                path.display()
            ));
            return None;
        };
        match config::doc_kind(&ext) {
            Some(kind) => self.declared_doc(name, path, mime, meta.len(), kind, purpose),
            None if mime.starts_with("image/") => {
                // 尺寸不嗅探（插件没必要为一张图再算一遭）：`dim` 只用于给模型的说明文字
                Some(Attachment::Image {
                    path: path.to_path_buf(),
                    mime: mime.to_string(),
                    size: meta.len(),
                    dim: None,
                })
            }
            None => {
                crate::notice::debug(format!(
                    "{name}: attachments 里的 {} 不是图片也不是文档，跳过",
                    path.display()
                ));
                None
            }
        }
    }

    /// 头区声明的**文档**条目 → 附件：解析档听 `[files] purpose`（`off` 是**花钱开关**，
    /// 插件不能靠头区绕过去）；表格 / 电子书固定 `user_data`（与 `read` 同一套判断）。
    fn declared_doc(
        &self,
        name: &str,
        path: &Path,
        mime: &str,
        size: u64,
        kind: config::DocKind,
        purpose: Option<&str>,
    ) -> Option<Attachment> {
        let configured = match purpose {
            None => self.config.files.purpose,
            Some("off") => config::DocPurpose::Off,
            Some("text_recognition") => config::DocPurpose::Text,
            Some("rich_layout_recognition") => config::DocPurpose::Rich,
            Some(other) => {
                crate::notice::debug(format!(
                    "{name}: attachments 里的 purpose={other} 不认识\
                     （认 off / text_recognition / rich_layout_recognition），跳过"
                ));
                return None;
            }
        };
        let purpose = if self.config.files.purpose == config::DocPurpose::Off
            || configured == config::DocPurpose::Off
        {
            None
        } else if kind == config::DocKind::Data {
            Some(Purpose::UserData)
        } else {
            Purpose::from_doc(configured)
        };
        let Some(purpose) = purpose else {
            crate::notice::warn(format!(
                "{name}: `[files] purpose = off`，{} 不投递",
                path.display()
            ));
            return Some(Attachment::document_card(path, mime, size));
        };
        Some(Attachment::File {
            path: path.to_path_buf(),
            mime: mime.to_string(),
            size,
            purpose,
        })
    }

    /// UI 预览与模型投递共用这次读到的字节。源文件移动、重写后仍可回放当时的副本。
    async fn deliver_attachment(
        &mut self,
        att: &Attachment,
        delivered: &mut Vec<Delivered>,
    ) -> Option<InputAttachment> {
        let (path, mime, size, purpose) = match att {
            Attachment::Preview(preview) => return Some(preview.clone()),
            Attachment::Image {
                path, mime, size, ..
            } => (path, mime, *size, None),
            Attachment::File {
                path,
                mime,
                size,
                purpose,
            } => {
                if self.config.files.purpose == config::DocPurpose::Off {
                    return None;
                }
                (path, mime, *size, Some(*purpose))
            }
        };
        let data = std::fs::read(self.effective_cwd().join(path)).ok()?;
        if size > 0 && data.len() as u64 != size {
            return None;
        }
        let ext = if purpose.is_none() {
            config::image_ext(mime)
        } else {
            config::safe_ext(&format!(
                ".{}",
                path.extension().unwrap_or_default().to_string_lossy()
            ))
        };
        let local = self.store_copy(&data, ext);
        let preview = local.as_ref().map(|p| InputAttachment {
            id: p
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            name: path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            mime: mime.clone(),
            size: data.len(),
        });
        if let Some(local) = local
            && let Some(file_id) = self
                .upload_copy(
                    &local,
                    &data,
                    mime,
                    ext,
                    purpose.unwrap_or(Purpose::UserData),
                )
                .await
        {
            delivered.push(Delivered::Uploaded { file_id });
        } else if purpose.is_none() && self.config.files.image_fallback {
            if data.len() <= INLINE_MAX_BYTES {
                delivered.push(Delivered::Inline {
                    mime: mime.clone(),
                    data,
                });
            } else {
                crate::notice::warn(format!(
                    "图片 {} 有 {} 字节，超过内联上限 {INLINE_MAX_BYTES}：只留文本描述",
                    path.display(),
                    data.len()
                ));
            }
        }
        preview
    }

    /// 执行**一批** `tool_call`（`model_call` 的姊妹：那边问模型，这边跑工具）。
    ///
    /// `parallel` = 同一批是否并发：
    ///   - `true`：它们同时开跑，谁先跑完谁先出结果（工具共享可变状态时**不能**用）；
    ///   - `false`：按模型返回顺序一个个来（`buffer_unordered(1)` = 严格串行）。
    ///
    /// 两条路的**事件形状一致**：先把整批 `tool_call` 发出去（并发时事件只能先统一发；串行
    /// 也保持同序，嵌入方不用分情况处理），再按「谁先跑完谁先发」推 `tool_result`——被取消的
    /// 那条推 `CANCEL_TEXT`。
    ///
    /// 返回与 `calls` **等长同序**的文本（`None` = 该调用被取消）——回填消息时
    /// 才能保证历史扁平序列与串行一致（compaction 的 step 批次 / `keep_last_steps` 都看它），
    /// 由调用方统一补 `CANCEL_TEXT`。
    ///
    /// 工具输出的文本**原样**交出去（不在这里截断）：要少显示是展示层（TUI / CLI）的事，
    /// 要少回传给模型是工具自己配容量上限（`shell` / `read`）的事。
    ///
    /// 参数非法 JSON **不执行工具**、只把原文回给模型；单个工具失败文本化后照常返回，
    /// 不拖累同批其他工具。
    #[cfg(test)]
    async fn tool_call(&self, calls: &[ToolCall], parallel: bool) -> Vec<Option<ToolOutput>> {
        self.dispatch_calls(calls, parallel, "model").await
    }

    async fn dispatch_calls(
        &self,
        calls: &[ToolCall],
        parallel: bool,
        origin: &str,
    ) -> Vec<Option<ToolOutput>> {
        // 出口与取消信号先 clone 出来：都是 `Arc`，能进 future（旧版按次传 `&mut dyn FnMut`
        // 进不去，所以事件只能在「完成的当下」由外面推）。
        let bus = self.bus.clone();
        let cancel = self.cancel.clone();
        // **推事件 + 收表态**：`ask` 这一下就同时是「把 `tool_call` 告诉订阅者」与「问他们要不要拦」
        // （同步、按注册顺序；没人订阅就是空集，零开销）。
        //
        // 被否决的**不执行**，但仍然要有一条配对的 tool 消息（否则下一轮请求 400）——
        // 下面按原顺序回填时落成 `[策略拒绝] …`。
        let mut denied: Vec<Option<String>> = Vec::with_capacity(calls.len());
        // **改写 + 否决**（同一次 ask）：监听者拿 `&mut Event`，后注册的看到前面改过的值。
        // 执行用的是**改后**的 `name` / `arguments` —— 扩展换工具、改参数都在这里生效。
        // （`id` 不在白名单里：它得和 `tool_calls[].id` 对得上，否则历史就不合法了。）
        let mut effective: Vec<(String, String)> = Vec::with_capacity(calls.len());
        for call in calls {
            bus.emit(Topic::ToolRequested,||json!({"origin":origin,"call_id":call.id,"name":call.function.name,"arguments":call.function.arguments}));
            let mut event = Event::Turn(TurnEvent::ToolCall {
                id: call.id.clone(),
                name: call.function.name.clone(),
                arguments: call.function.arguments.clone(),
            });
            let reasons = bus.ask(&mut event);
            denied.push((!reasons.is_empty()).then(|| reasons.join("；")));
            match event {
                Event::Turn(TurnEvent::ToolCall {
                    name, arguments, ..
                }) => {
                    // **审记**（不落盘，`PIE_LOG` 开了才看得到）：谁把什么改成了什么。
                    // 改写本身是「扩展在模型与执行之间插手」，事后排查绕不过这行。
                    if *name != call.function.name || *arguments != call.function.arguments {
                        crate::notice::debug(format!(
                            "扩展改写了工具调用 {}：{} {} → {} {}",
                            call.id, call.function.name, call.function.arguments, name, arguments
                        ));
                    }
                    effective.push((name, arguments));
                }
                _ => unreachable!("ask 不会换掉事件的种类"),
            }
        }
        // 事件在下面这个循环里「完成的当下」推（顺序 = 真实完成顺序）。
        //
        // ⚠ future 必须在 `for` 里造（而不是 `map(|(i, call)| async move {…})`）：
        // 闭包参数的生命周期会变成 HRTB，撞上 rustc 的已知限制（#100013，报在调用方
        // `tokio::spawn` 上一头雾水）。`for` 循环里的绑定没有这层问题。
        let registry = &self.registry;
        // 会话投影与动作入口：**一回合算一次**（`view()` 会调一次 `current_dir()`，且回合内不会变）。
        let view = self.view();
        let actions = self.actions.clone();
        // 「调别的工具」的句柄：每回合建一次（克隆工具表），各处 clone 只是 `Arc` 克隆。
        let tools = std::sync::Arc::new(crate::tools::ToolInvoker::new(self.registry.clone()));
        let mut futures = Vec::with_capacity(calls.len());
        for (index, call) in calls.iter().enumerate() {
            // 每个 future 各拿一份（`Cancel` 内部是 `Arc`，克隆即共享）
            let cancel = cancel.clone();
            let bus = bus.clone();
            let denial = denied[index].clone();
            let view = view.clone();
            let actions = actions.clone();
            let tools = tools.clone();
            // **执行用的是改后的名字/参数**（扩展可能在 `ask` 里换工具、改参数）
            let (name, arguments) = effective[index].clone();
            let call_id = call.id.clone();
            futures.push(async move {
                let outcome = if let Some(reason) = denial {
                    // 策略否决（`docs/extension.md`：只有「动作前」的事件有这档）
                    Some(
                        ToolOutput::text(format!("[策略拒绝] {reason}"))
                            .with_status(Status::Failed),
                    )
                } else if cancel.is_cancelled() {
                    None // 还没轮到就取消了
                } else {
                    match serde_json::from_str::<Value>(&arguments) {
                        // 比 serde 的英文报错有用：把原文回给模型（上限 500 字）
                        Err(_) => Some(ToolOutput::failure(format!(
                            "[参数解析失败] 模型返回了非法 JSON: {}",
                            arguments.chars().take(500).collect::<String>()
                        ))),
                        Ok(args) if !args.is_object() => Some(ToolOutput::failure("[参数解析失败] 工具参数需要 JSON 对象")),
                        Ok(mut args) => {
                            registry.inject_defaults(&name, &mut args);
                            let known = registry.get(&name).is_some();
                            if known {
                                bus.emit(Topic::ToolStarted, || {
                                    let mut public = args.clone();
                                    if let Some(obj) = public.as_object_mut() {
                                        obj.retain(|k,_| !k.starts_with('_'));
                                    }
                                    json!({"origin":origin,"name":name,"call_id":call_id,"arguments":public})
                                });
                            }
                            // 取消信号与数据目录随 ctx 进工具层（shell 会在等待时 race 它、
                            // 也可能要把 stdout 落盘）；**单个工具失败不拖累其他工具**——
                            // 任何异常都文本化后回传模型，让它自己修。
                            let ctx = tools::Ctx::with_cancel(
                                cancel.clone(),
                                self.config.storage.clone(),
                                self.state.clone(),
                            )
                            .with_config(self.config.clone())
                            .in_session(&self.path)
                            .with_session(view)
                            .with_actions(actions)
                            .with_tools(tools)
                            // 工具名 → `ToolBody::fit` 的落盘前缀（`ctx.name`）；
                            // call id → 流式输出的 key（同名并行时靠它区分哪一行）
                            .named(&name)
                            .with_call_id(&call_id);
                            let mut out = match registry.dispatch_prepared(&name, args, ctx).await {
                                Ok(out) => out,
                                Err(e) => ToolOutput::failure(format!("[工具错误] {e}")),
                            };
                            if known {
                                let _ = bus.check(Hook::Output {
                                    call_id: &call_id, name: &name, text: &mut out.body.content,
                                });
                            }
                            // shell 被杀 → 工具自己把状态标成 `Cancelled`（不再比哨兵文本）
                            (out.status != Status::Cancelled).then_some(out)
                        }
                    }
                };
                (index, outcome)
            });
        }
        // 并发度 = 整批（并发）或 1（串行）；`buffer_unordered` 只决定「同时 poll 几个」，
        // 所以串行时后面的 future 根本不会被 poll —— 与手写一个个 await 等价。
        let limit = if parallel { calls.len().max(1) } else { 1 };
        let mut stream = stream::iter(futures).buffer_unordered(limit);

        let mut outcomes: Vec<Option<ToolOutput>> = vec![None; calls.len()];
        while let Some((index, outcome)) = stream.next().await {
            // 文本**原样**推给嵌入方（不在这里截断）：要少显示是展示层的事（TUI 按行截、
            // CLI 只取首行），要少回传给模型是工具自己配容量上限的事。
            let finished = outcome
                .clone()
                .unwrap_or_else(|| ToolOutput::text(CANCEL_TEXT).cancelled());
            bus.emit(Topic::ToolCompleted,||{
                let status=if denied[index].is_some(){"denied"}else{finished.status.label()};
                json!({"call_id":calls[index].id,"origin":origin,"name":effective[index].0,"status":status,"text":finished.body.content})
            });
            bus.send(Event::Turn(TurnEvent::ToolResult {
                id: calls[index].id.clone(),
                // **实际执行**的名字/参数（可能被扩展改过）—— 界面看到的才是真跑的
                name: effective[index].0.clone(),
                text: finished.to_text().clone(),
                arguments: effective[index].1.clone(),
                status: finished.status,
            }));
            outcomes[index] = outcome;
        }
        outcomes
    }

    /// 把历史里的 `file` 块就地换成文本占位，并把对应记录标失效（下次同内容重传）。
    ///
    /// ⚠ 降级时**不内联**：`file_id` 失效这条只换成文本占位 —— 本地副本可能也丢了，内联不了；
    /// 文档更是没有内联这条路（它丢了是**整份内容没了**，图还能重读源文件）。
    fn downgrade_file_blocks(&mut self) -> bool {
        let mut changed = false;
        let mut stale_ids: Vec<String> = Vec::new();
        for msg in &mut self.messages {
            let Some(Content::Parts(parts)) = &mut msg.content else {
                continue;
            };
            for part in parts.iter_mut() {
                if part.get("type").and_then(Value::as_str) != Some("file") {
                    continue;
                }
                if let Some(id) = part.get("file_id").and_then(Value::as_str) {
                    stale_ids.push(id.to_string());
                }
                *part = json!({
                    "type": "text",
                    "text": "附件已失效（file_id 不再可用），需要时重新 read 该文件",
                });
                changed = true;
            }
        }
        if changed {
            // 把 `file` 块就地换成文本占位也是**就地改视图**（无新 entry）→ 锚点跟着变
            self.view_rev += 1;
            self.bus
                .emit(Topic::HistoryChanged, || json!({"reason":"attachment"}));
            for id in &stale_ids {
                self.invalidate_file(id);
            }
        }
        changed
    }

    /// 每个请求最多 [`MAX_DOCUMENT_PARTS`] 个文档块（服务端硬限制）→ 把**最老**的降级成占位文本。
    ///
    /// 为什么在本地做：历史只增不减，超过 20 之后**每一轮**都会被 400 顶回来；而工具级压缩明确
    /// 跳过 `Content::Parts`（那是有意的），所以没人替它减负。降到占位文本 = 优雅降级（模型知道
    /// 那个附件被省略了，需要时重新 `read`），返回 `true` 表示真改了（调用方据此决定要不要重试）。
    ///
    /// `all_parts = true` 是**服务端已经报过 400** 的兜底：认不出哪些 `file_id` 是文档时，
    /// 把所有 `file` 块都当文档算（宁可多降级几个图，也别整轮失败）。
    fn enforce_document_budget(&mut self, all_parts: bool) -> bool {
        let docs: std::collections::HashSet<&str> = self
            .attachments
            .files
            .values()
            .filter(|e| e.kind == FileKind::Doc)
            .map(|e| e.file_id.as_str())
            .collect();
        let mut slots: Vec<(usize, usize)> = Vec::new();
        for (mi, msg) in self.messages.iter().enumerate() {
            let Some(Content::Parts(parts)) = &msg.content else {
                continue;
            };
            for (pi, part) in parts.iter().enumerate() {
                if part.get("type").and_then(Value::as_str) != Some("file") {
                    continue;
                }
                let Some(id) = part.get("file_id").and_then(Value::as_str) else {
                    continue;
                };
                if all_parts || docs.contains(id) {
                    slots.push((mi, pi));
                }
            }
        }
        let excess = slots.len().saturating_sub(MAX_DOCUMENT_PARTS);
        if excess == 0 {
            return false;
        }
        let mut changed = 0usize;
        for (mi, pi) in slots.into_iter().take(excess) {
            if let Some(Content::Parts(parts)) = &mut self.messages[mi].content {
                parts[pi] = json!({
                    "type": "text",
                    "text": format!("（较早的附件已省略：每个请求最多带 {MAX_DOCUMENT_PARTS} 个文档，需要时重新 read）"),
                });
                changed += 1;
            }
        }
        if changed > 0 {
            // 就地降级（无新 entry）→ 让 `history` 的缓存锚点看见
            self.view_rev += 1;
            self.bus
                .emit(Topic::HistoryChanged, || json!({"reason":"attachment"}));
            crate::notice::warn(format!(
                "文档块超过每请求上限 {MAX_DOCUMENT_PARTS}：已把最老的 {changed} 个降级成文本"
            ));
        }
        changed > 0
    }

    /// 落一份附件副本（内容寻址）→ 落盘路径；写不进去只告警、返回 `None`。
    ///
    /// **与上传无关**：`files.api` 管的是「传不传给服务端」，副本是会话里的原件，两者不绑定。
    /// 作用域跟会话走（`<会话>/files/`，删会话即回收）；**没有会话语境**（插件 / 测试的裸 `Ctx`）
    /// 才回落到全局池 `files/`（与 `exec` 图副本 / TUI 剪贴板同一条兜底）。
    fn store_copy(&self, data: &[u8], ext: &str) -> Option<PathBuf> {
        let scope = Some(self.path.as_path());
        match self
            .config
            .storage
            .store(scope, config::StoreType::Blob { data, ext })
        {
            Ok(path) => Some(path),
            Err(e) => {
                crate::notice::warn(format!("附件本地副本写入失败: {e}"));
                None
            }
        }
    }

    /// 保证这份附件（图 / 文档）有一个可用的 `file_id`：先落本地副本 → 命中可用缓存就复用，否则上传。
    ///
    /// 缓存键 = `<本地副本主干>#<purpose>`：同一份 pdf 用 `text_recognition` 传过、`[files] purpose`
    /// 改成 rich 之后**不能**复用旧 id —— 那份解析结果里没有图。
    ///
    /// **副本与上传是两件事**：副本（[`Session::store_copy`]）无论如何都落（那是会话里的原件）；
    /// `files.api = false` 只是不上传 —— 副本已落，返回 `None` 由调用方决定要不要回退内联。
    /// 缓存**不落盘**（[`Session::attachments`] 是运行时数据），第一次用到附件时先跟服务端对一次账。
    async fn ensure_file(
        &mut self,
        data: &[u8],
        mime: &str,
        ext: &str,
        purpose: Purpose,
    ) -> Option<String> {
        // 本地副本（内容寻址：同内容只落一份；扩展名由调用方给，见 `config::safe_ext`）
        let local = self.store_copy(data, ext)?;
        self.upload_copy(&local, data, mime, ext, purpose).await
    }

    async fn upload_copy(
        &mut self,
        local: &Path,
        data: &[u8],
        mime: &str,
        ext: &str,
        purpose: Purpose,
    ) -> Option<String> {
        if !self.config.files.api {
            return None; // 副本已经在会话里了，只是不传
        }
        let name = config::name_of(local); // `file-<hash>`
        let key = format!("{name}#{}", purpose.as_str());
        self.sync_files().await;
        if let Some(entry) = self.attachments.files.get(&key)
            && entry.usable()
        {
            return Some(entry.file_id.clone());
        }
        // 上传名就用本地副本的文件名（**不带** purpose）：`sync_files` 靠服务端回的 `purpose`
        // 把缓存键那一截补回来（服务端不去重，但至少不会因为缓存丢了就重复上传）。
        let filename = local
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| format!("{name}.bin"));
        // 有效期跟文件类走：图片重传不花钱（`image_ttl_days`），文档重传要重新按页计费（`ttl_days`）
        let ttl = if config::is_image_ext(ext) {
            self.config.files.image_ttl()
        } else {
            self.config.files.ttl_days
        };
        let uploaded = match self
            .llm
            .upload_file(data.to_vec(), &filename, mime, purpose, ttl as i64)
            .await
        {
            Ok(v) => v,
            Err(e) => {
                // 上传失败由调用方决定要不要回退内联（`settle_output`），这里只记一笔
                crate::notice::warn(format!("附件上传失败: {e}"));
                return None;
            }
        };
        // 是不是文档由**扩展名**认（`purpose` 只决定服务端怎么解析：图片也走 UserData）
        let kind = FileKind::of_ext(ext);
        self.attachments.files.insert(
            key,
            FileEntry {
                file_id: uploaded.id.clone(),
                expires_at: uploaded.expires_at,
                kind,
            },
        );
        Some(uploaded.id)
    }

    /// 图片那条：内部就是 `ensure_file(.., Purpose::UserData)`。
    async fn ensure_image_file(&mut self, data: &[u8], mime: &str) -> Option<String> {
        let ext = config::image_ext(mime);
        self.ensure_file(data, mime, ext, Purpose::UserData).await
    }

    /// 跟服务端对一次账（**一次会话一次**，失败也置位）：`GET /files` 里名字是 `file-<hash>…`
    /// （老件 `img-<hash>…`）的条目就是我们的上传件 → 重建 [`Session::attachments`]。
    ///
    /// 这张表**不落盘**，所以它是"丢了能重建"的缓存：换机器 / 缓存被清 → 靠这次同步认回来，
    /// 不用重传。列表是账号级的（会带别的会话 / 别的工具传的件），无害 —— 它只是一个
    /// `本地 id → file_id` 的表。
    ///
    /// ⚠ 两个前缀都要认，而且是**永久**的：服务端老件的名字是 `img-…`，改不了。
    async fn sync_files(&mut self) {
        if self.attachments.synced {
            return;
        }
        let result = self.llm.list_files(None).await;
        self.attachments.synced = true;
        let items = match result {
            Ok(items) => items,
            Err(e) => {
                crate::notice::warn(format!("附件缓存同步失败（用本地缓存继续）: {e}"));
                return;
            }
        };
        for item in items {
            let Some(name) = item.filename.as_deref().map(str::to_owned) else {
                continue;
            };
            let Some((stem, _ext)) = name.split_once('.') else {
                continue;
            };
            // 缓存键归一成 `file-<hash>`（老件是 `img-<hash>`；服务端改名不了，所以两个前缀长期都认）
            let id = match stem.strip_prefix("img-") {
                Some(rest) => format!("file-{rest}"),
                None => match stem.strip_prefix("file-") {
                    Some(rest) => format!("file-{rest}"),
                    None => continue, // 不是我们传的（`pie files upload` 之类）
                },
            };
            // 文档（PDF / Office / 表格 / 电子书）按扩展名认回来（预算计算要用）
            let kind = FileKind::of_ext(&format!(".{}", _ext.to_ascii_lowercase()));
            // 缓存键带 purpose（与 `ensure_file` 一致）。缺字段的老件/图片当 `user_data`。
            let purpose = item.purpose.as_deref().unwrap_or("user_data");
            let entry = FileEntry {
                file_id: item.id,
                expires_at: item.expires_at,
                kind,
            };
            if entry.usable() && !entry.file_id.is_empty() {
                self.attachments
                    .files
                    .insert(format!("{id}#{purpose}"), entry);
            }
        }
    }

    /// 把某个 `file_id` 标成失效（服务端删了 / 换了 key）：下次同图重新上传。
    fn invalidate_file(&mut self, file_id: &str) {
        for entry in self.attachments.files.values_mut() {
            if entry.file_id == file_id {
                entry.expires_at = Some(0); // 0 = 早就过期 → 下次同图直接重传
            }
        }
    }

    /// 把会话写回目录：**只追加** `session.jsonl`（首次 `create`，之后 append）。
    ///
    /// - 普通会话：目录已经在 `<sessions>/<id>/` 了，这里只补写；
    /// - **暂存会话**（[`Session::staging`]）：先**提升** —— 把 `<sessions>/.staging/<id>/`
    ///   `rename` 成 `<sessions>/<id>/`（同 FS 原子、零拷贝），之后再照常写。
    ///   这是“临时→保留”的唯一开关：调过一次就不再自毁。
    ///
    /// 首次 `save` 才把会话目录建出来（`Session::new` 不建：避免在 `sessions/` 里堆空目录）。
    pub fn save(&mut self) -> Result<(), String> {
        if !self.persist.durable {
            self.promote()?;
        }
        // 手改状态（或没走完整回合）也要落：只在真变了时才会多写条目
        self.flush_custom_state();
        // 会话 cwd 变了就补一条 `cwd_change`。口径是**会话的** cwd（`effective_cwd`：
        // `config.cwd` > 进程 cwd）：SDK 的 `Pie::open(dir)` 不 chdir，写进程 cwd 会把
        // “这条会话在 dir 里干活”记成别处，`-r` 之后就对不上了。
        let cwd = self.effective_cwd().display().to_string();
        let last = self
            .journal
            .entries
            .iter()
            .rev()
            .find_map(|e| match e {
                crate::entry::Entry::CwdChange { cwd, .. } => Some(cwd.clone()),
                _ => None,
            })
            .unwrap_or_else(|| self.journal.header.cwd.clone());
        if cwd != last {
            self.record(crate::entry::Entry::CwdChange {
                base: crate::entry::Base::new("", None),
                cwd,
            });
        }
        self.commit_entries()?;
        self.bus.emit(Topic::Saved, || json!({}));
        Ok(())
    }

    /// **提升**：`<sessions>/.staging/<id>/` → `<sessions>/<id>/`。
    ///
    /// - 目录已经写过（压缩原文或附件）→ `rename`，同 FS 零拷贝；
    /// - 还没写过 → 只改 `path`，后面的 `create_dir_all` 会建在最终位置；
    /// - 目标已存在 → **报错**，不覆盖别人的会话（名字即身份）。
    ///
    /// 提升之后 `durable = true`：`Drop` 不再删目录，`-r` / `sessions -l` 也看得见它了。
    fn promote(&mut self) -> Result<(), String> {
        let id = self
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let target = self.config.storage.sessions().join(&id);
        if target.exists() {
            return Err(format!(
                "{} 已经有会话了，不能把暂存会话提升过去；换个 session id 或先移走它",
                target.display()
            ));
        }
        let from = self.path.clone();
        let renamed = self.path.exists();
        if renamed {
            if let Some(parent) = target.parent()
                && let Err(e) = std::fs::create_dir_all(parent)
            {
                return Err(format!("创建会话目录失败 {}: {e}", parent.display()));
            }
            std::fs::rename(&self.path, &target).map_err(|e| {
                format!(
                    "提升会话失败（{} → {}）：{e}",
                    from.display(),
                    target.display()
                )
            })?;
        }
        crate::inbox::unroute(&from, &self.inbox, Some(&target));
        self.path = target;
        self.persist.durable = true;
        self.persist.autosave = true;
        if renamed {
            // 目录换了地方 → 账本 / 视图里记的**旧绝对路径**（压缩原文、窗口块）全部作废：
            // `/clear` 归档的窗口块指向 `.staging/…`（rename 后不存在了）→ 窗口摘要重建不出来，
            // `history()` 也展不开。趁着刚搬完赶紧改过来。
            self.rebase_paths(&from);
        }
        Ok(())
    }

    /// 会话目录搬家后：把账本 / 视图里的旧绝对路径换到当前目录下（只换带旧前缀的）。
    fn rebase_paths(&mut self, from: &Path) {
        let to = self.path.clone();
        let fix = |p: &Path| -> PathBuf {
            match p.strip_prefix(from) {
                Ok(rest) => to.join(rest),
                Err(_) => p.to_path_buf(),
            }
        };

        for w in &mut self.compaction.windows {
            *w = fix(w);
        }
        for e in &mut self.compaction.events {
            match e {
                crate::event::CompactEvent::Tool { path, .. }
                | crate::event::CompactEvent::Turn { path, .. }
                | crate::event::CompactEvent::Session { path, .. } => *path = fix(path),
            }
        }
        // 暂存阶段没有写过日志，第一次提交前更新结构化路径和给模型看的头区。
        // 只改由压缩器生成的路径，不替换用户正文中恰好相同的字符串。
        for m in &mut self.messages {
            Self::rebase_message(m, &fix);
        }
        for e in &mut self.journal.entries {
            if let crate::entry::Entry::Compaction { compaction, .. } = e
                && let Some(p) = &mut compaction.path
            {
                let new = fix(p);
                if let Some(text) = &mut compaction.text {
                    context::rebase_summary(text, p, &new);
                }
                *p = new;
            }
        }
        self.view_rev += 1;
    }

    fn rebase_message(m: &mut Message, fix: &impl Fn(&Path) -> PathBuf) {
        let Some(compaction) = &mut m.compaction else {
            return;
        };
        let path = match compaction {
            Compaction::Tool { path }
            | Compaction::Turn {
                path: Some(path), ..
            }
            | Compaction::Session { path, .. } => path,
            Compaction::Turn { path: None, .. } => return,
        };
        let new = fix(Path::new(path));
        if let Some(Content::Text(text)) = &mut m.content {
            context::rebase_summary(text, Path::new(path), &new);
        }
        *path = new.display().to_string();
    }

    /// 往真相层追加一条（id / parent_id 由 `Log::push` 自动续上）。
    fn record(&mut self, entry: crate::entry::Entry) -> Option<String> {
        // 只有**消息**才触发“立即落盘”：用户输入 / 模型回复 / 工具结果。
        // 记账类 entry（`usage` / `custom` 状态 / `llm_change` / `cwd_change` / 压缩记录）
        // 走原来的时机（`save`）—— 它们不是“事件”，让每次载入/记账都去碰文件只是噪声。
        // **system prompt 不算“事件”**：它是 header 的一部分，构造时就会推一条。
        // 让它触发落盘的话，文件会在 `fork_delta` 写 `header.parent/fork` **之前**就建出来
        // （header 缺 parent），`load` 也会因为看见 v3 文件而绕开老会话的 `messages.jsonl`。
        // 第一条真正的消息会把 header + system 一起写下去（`flush_append` 从 `saved` 追加）。
        let is_message = entry.is_context_message()
            && !matches!(&entry, crate::entry::Entry::Message { message, .. } if message.role == "system");
        let id = match self.journal.push_with_offset(entry, self.persist.id_offset) {
            Ok(()) => self.journal.entries.last().map(|e| e.id().to_string()),
            Err(e) => {
                crate::notice::warn(format!("entry 未写入（{e}）"));
                return None;
            }
        };
        // **每有一条消息（用户输入 / 模型回复 / 工具结果）就把它落到 `session.jsonl`。**
        // 以前只在退出 / `/save` 时写：会话进行中文件根本不存在（`-r` 读不到、崩了全丢），
        // 所以才有了「转录快照」那套影子文件。现在文件本身是**活的**。
        if is_message {
            self.flush_append();
        }
        id
    }

    /// 父会话可能还有未落盘的 /clear 或状态记录。只有提交成功的 id 才能交给子会话。
    pub(crate) fn fork_point(&mut self) -> Result<Option<crate::entry::Fork>, String> {
        if !self.persist.durable {
            return Ok(None);
        }
        self.commit_entries()?;
        Ok(self.journal.leaf().map(|entry| crate::entry::Fork {
            session: self.journal.header.id.clone(),
            path: "../..".into(),
            entry: entry.to_owned(),
        }))
    }

    /// 手动保存和消息自动落盘共用同一份游标和写锁。
    fn commit_entries(&mut self) -> Result<(), String> {
        let cursor = crate::entry::commit(
            &self.path.join(crate::entry::FILE),
            self.persist.cursor,
            &self.journal.header,
            &self.journal.entries[self.persist.saved..],
        )?;
        self.persist.cursor = Some(cursor);
        self.persist.saved = self.journal.entries.len();
        Ok(())
    }

    fn flush_append(&mut self) {
        if self.persist.autosave
            && let Err(e) = self.commit_entries()
        {
            crate::notice::warn(format!("会话落盘失败: {e}"));
        }
    }

    /// 记一条 `llm_change`（模型 + 思考深度的**当前值**）。
    fn log_llm_change(&mut self) {
        self.record(crate::entry::Entry::LlmChange {
            base: crate::entry::Base::new("", None),
            model: self.config.model.clone(),
            effort: self
                .config
                .normalized_reasoning_effort()
                .map(str::to_string),
        });
    }

    /// 恢复 / 新建后的概览（CLI 提示用）。
    pub fn summary(&self) -> String {
        format!("{} 轮历史，{} 次请求", self.turn_count, self.usage.calls)
    }

    /// 当前这份 system prompt **渲染后**的文本（= 发出去的 `messages[0]`）。
    ///
    /// 对齐 pi 的 `session.systemPrompt`：想确认"模型到底看到了什么"就看它，不用去翻历史。
    pub fn system_prompt(&self) -> String {
        self.system.prompt.render()
    }

    /// 当前 system prompt 的**分节**（名字 → 正文，顺序即渲染顺序）。
    ///
    /// 整份照抄（`chat(messages)` 给的 system）时只有 `preamble` 一节。
    pub fn system_sections(&self) -> Vec<(String, String)> {
        let names = [
            crate::config::PREAMBLE,
            crate::config::PROJECT_CONTEXT,
            crate::config::MEMORY,
            crate::config::ADDENDUM,
            crate::config::RUNTIME,
        ];
        names
            .iter()
            .filter_map(|name| {
                self.system
                    .prompt
                    .get(name)
                    .filter(|text| !text.trim().is_empty())
                    .map(|text| (name.to_string(), text.to_string()))
            })
            .collect()
    }

    /// 历史末尾是不是「一轮还没跑完」——`-r` 之后据此决定空输入回车能不能接着跑。
    ///
    /// 只看**最后一条**：`user`（问了没答，例如上一轮请求失败 / 进程被杀）算；
    /// 以 `assistant` 收尾（含取消的终止消息）不算——那一轮已经结束了。
    ///
    /// 为什么**不**把 `tool` 收尾也算进来：那可能是「一批工具只跑了一半」的残局，
    /// 直接续跑会被 API 判 `tool_calls` 配对不上（那是另一类伤，不该被回车一把送出去）。
    ///
    /// 也**不该在 `-r` 时自动发请求**：载入会话是“把现场摆回来”，花不花钱由用户按回车决定。
    pub fn has_pending_turn(&self) -> bool {
        self.messages
            .last()
            .is_some_and(|m| m.role == "user" && !m.synthetic)
    }

    /// 跑一次自动压缩（`maybe_compact`）并把产出的 `compaction` 条目写进日志。
    ///
    /// 压缩=entry 之后，**不再需要整份重写**：日志里多一条"这段被摘要替代"的记录即可，
    /// 而原文（`context/` / `windows/`）与历史 entry 都还在 —— 于是 fork 点也不会因为压缩而失效。
    fn maybe_compact_tracked(&mut self) -> (context::CompactStats, Vec<context::CompactEvent>) {
        let mut tracked = context::Tracked {
            ids: &mut self.ids,
            ops: Vec::new(),
        };
        // 水位已经过时（刚压过 / 刚 `/clear`）→ 当“没有上报”处理：先等一次新上报再判。
        let reported = if self.compaction.watermark_stale {
            None
        } else {
            self.usage.prompt_tokens
        };
        let (stats, events, ops) = context::maybe_compact_tracked(
            &mut self.messages,
            &mut Some(&mut tracked),
            &self.config,
            &self.path,
            reported,
        );
        if stats.tools > 0 || stats.turns > 0 {
            // 真压了东西 → 窗口变了，旧水位作废
            self.compaction.watermark_stale = true;
        }
        self.compaction.events.extend(events.clone());
        self.push_compaction_ops(ops);
        (stats, events)
    }

    /// 同上，但走手动 `compact(mode)`（不看水位）。
    fn compact_inner(
        &mut self,
        mode: context::CompactMode,
    ) -> (context::CompactStats, Vec<context::CompactEvent>) {
        let mut tracked = context::Tracked {
            ids: &mut self.ids,
            ops: Vec::new(),
        };
        let (stats, events, ops) = context::compact_tracked(
            &mut self.messages,
            &mut Some(&mut tracked),
            &self.config,
            &self.path,
            mode,
            self.usage.prompt_tokens.map(|t| t.max(0) as usize),
        );
        if stats.tools > 0 || stats.turns > 0 {
            // 手动 `/compact` 之后水位也是旧的：不然下一句就会因水位超软阈值再压一次
            self.compaction.watermark_stale = true;
        }
        self.compaction.events.extend(events.clone());
        self.push_compaction_ops(ops);
        (stats, events)
    }

    /// 把压缩条目逐条追加进日志（`parent_id` 自动续）。
    fn push_compaction_ops(&mut self, ops: Vec<crate::entry::Compaction>) {
        // 重开时靠 usage 和 compaction 的先后判断水位是否过时。
        if !ops.is_empty() && self.compaction.watermark_stale {
            self.flush_usage();
        }
        for compaction in ops {
            self.record(crate::entry::Entry::Compaction {
                base: crate::entry::Base::new("", None),
                compaction,
            });
        }
    }

    /// 手动压缩（`/compact`）：不看水位，按 `mode` 压；轮次级一路压到不能再压。
    /// **不含会话级**（整窗口归档是 `/clear` 的事）。
    pub fn compact(&mut self, mode: context::CompactMode) -> context::CompactStats {
        let (stats, events) = self.compact_inner(mode);
        send_compacted(&self.bus, &events, "manual");
        stats
    }

    /// 完整转录：按消息顺序**展开压缩指针**——工具级还原落盘全文，轮次级 / 会话级还原原始消息序列。
    ///
    /// 给 TUI resume 回放用：会话里存的是「摘要 + 指针」，照着回放看着没头没尾；展开才是当初界面上
    /// 真正出现过的内容。落盘文件不在（被删了 / 换了数据根）就退回压缩形式本身。
    ///
    /// 不再把压缩流水里「已不在消息中」的原文追加到末尾——那些原文要么仍在消息
    /// 里（各自展开）、要么属于已归档的窗口块（走 `windows` 重建的摘要消息），另追加一遍只会让回放
    /// 顺序错乱。
    ///
    /// **这是要 `Vec` 的那一版**（公开签名不变）：它必然 `to_vec()` 一次，所以嵌入方的高频调用
    /// 走 [`Session::history_arc`]（缓存命中时只克隆一个 `Arc`）。
    pub fn history(&self) -> Vec<Message> {
        self.history_arc().to_vec()
    }

    /// 同 [`Session::history`]，但返回 `Arc<[Message]>`：**缓存命中时不再读盘**（`load_window_dicts`）、
    /// **不再克隆整卷消息**。
    ///
    /// 缓存的失效靠 `HistoryKey`（下面的私有结构）—— 它从会话状态**现取**（日志条数 / 压缩事件数 / fork 前缀 /
    /// 视图条数 / 就地改视图的次数），不在十几个写入点上各插一行「清缓存」：写没写新 entry、
    /// 视图变没变，都能从状态本身看出来，以后新加写入路径也漏不了。
    pub fn history_arc(&self) -> std::sync::Arc<[Message]> {
        let key = self.history_key();
        {
            let cache = self.lock_history_cache();
            if let Some((cached, expanded)) = cache.as_ref()
                && *cached == key
            {
                return expanded.clone();
            }
        }
        // 没命中：慢慢展开（读指针文件 + 克隆整卷），算完写回
        let expanded: std::sync::Arc<[Message]> = self.expand_history().into();
        *self.lock_history_cache() = Some((key, expanded.clone()));
        expanded
    }

    /// [`Session::history_arc`] 的缓存锚点：见 [`HistoryKey`]。
    fn history_key(&self) -> HistoryKey {
        HistoryKey {
            entries: self.journal.entries.len(),
            compactions: self.compaction.events.len(),
            prefix_len: self.prefix_len,
            messages: self.messages.len(),
            revisions: self.view_rev,
        }
    }

    /// 缓存本体（毒锁不当错误：缓存脏了顶多重算一次）。
    fn lock_history_cache(
        &self,
    ) -> std::sync::MutexGuard<'_, Option<(HistoryKey, std::sync::Arc<[Message]>)>> {
        self.history_cache.lock_ok()
    }

    /// 真正干活的那版（`history_arc` 唯一的慢路径）。
    fn expand_history(&self) -> Vec<Message> {
        let mut out: Vec<Message> = Vec::new();
        self.expand_into(&self.messages, &mut out, 0);
        out
    }

    // 窗口可包含轮次摘要，轮次又可包含工具预览。最多向下展开这两层。
    fn expand_into(&self, messages: &[Message], out: &mut Vec<Message>, depth: usize) {
        for m in messages {
            if let Some(Compaction::Session { path, .. }) = &m.compaction
                && let Some(recovered) = self.compaction.recovered.get(Path::new(path))
            {
                out.extend_from_slice(recovered);
                continue;
            }
            let raw = m
                .compaction
                .as_ref()
                .and_then(Compaction::path)
                .map(PathBuf::from)
                .filter(|p| p.exists());
            match (m.compaction.as_ref(), raw) {
                // 轮次级 / 会话级：落盘的是整段原文（JSON 数组或 JSONL）
                (Some(Compaction::Turn { .. } | Compaction::Session { .. }), Some(path)) => {
                    let mut raws: Vec<Message> = context::load_window_dicts(&path)
                        .into_iter()
                        .filter_map(|v| serde_json::from_value::<Message>(v).ok())
                        .collect();
                    // turn 块从真实提问的下一条开始，首条可以是合成的 user 消息。
                    if depth >= 2 || raws.is_empty() {
                        out.push(m.clone());
                        continue;
                    }
                    // 归档按内容寻址，不改写文件本身。嵌套指针在展开时迁移。
                    if self.persist.durable
                        && let Some(name) = self.path.file_name()
                    {
                        let from = self.config.storage.sessions().join(STAGING_DIR).join(name);
                        for raw in &mut raws {
                            Self::rebase_message(raw, &|p| {
                                p.strip_prefix(&from)
                                    .map(|rel| self.path.join(rel))
                                    .unwrap_or_else(|_| p.to_owned())
                            });
                        }
                    }
                    self.expand_into(&raws, out, depth + 1);
                }
                // 工具级：落盘的是被截断的那份输出全文（纯文本，不是消息）。
                //
                // 头区（`header! { … }` 块 / 旧的 `[exit=N]`）不在落盘件里，从压缩后的消息里补回来——否则回放的
                // bash 行看不到退出码，会被当成成功（回放里失败的命令显示 〼 且不带正文）。
                (Some(Compaction::Tool { .. }), Some(path)) if m.role == "tool" => {
                    let pointer = m.content_text();
                    // 头区（`header! { … }` 块）不在落盘件里，从压缩后的消息里补回来；
                    // 旧会话是 `[exit=N]` / 指针行那种文本头 → 按空行切，保持老行为。
                    let (headers, _) = crate::header::split_header_body(&pointer);
                    let head_text = if headers.is_empty() {
                        pointer
                            .split_once("\n\n")
                            .map_or(pointer.clone(), |(head, _)| head.to_string())
                    } else {
                        crate::header::render(&headers)
                    };
                    let full = std::fs::read_to_string(&path).unwrap_or_else(|_| pointer.clone());
                    let text = if head_text.is_empty() || full.starts_with(&head_text) {
                        full
                    } else {
                        format!("{head_text}\n\n{full}")
                    };
                    out.push(Message {
                        status: m.status,
                        legacy_failed: m.legacy_failed,
                        ..Message::tool_result(
                            m.tool_call_id.clone().unwrap_or_default(),
                            m.tool_name.clone().unwrap_or_default(),
                            text,
                        )
                    });
                }
                _ => out.push(m.clone()),
            }
        }
    }

    // `messages[0]` 的两件维护工作：这里的「运行时状态」与下面的 `/clear` 重建。

    /// 从日志里重放「视图之外的状态」（`load` 用）：`system` / `usage` / `compaction_event`
    /// （各自 last-wins 或累积）与 `custom{tool:<owner>}`（工具 / 插件状态）。
    ///
    /// 先扫一遍把要的东西取出来、再应用：`entries` 是借来的，边扫边改 `self` 借不过。
    fn replay_custom(&mut self) {
        let mut system: Option<crate::config::SystemPrompt> = None;
        let mut usage: Option<UsageTracker> = None;
        let mut tools: Vec<(String, Value)> = Vec::new();
        for entry in &self.journal.entries {
            match entry {
                crate::entry::Entry::System {
                    verbatim,
                    sections,
                    text,
                    ..
                } => {
                    if *verbatim || sections.is_empty() {
                        // 整份照抄（老格式只有 `text` 时也走这条）：替换掉之前的一切
                        let one = text.clone().unwrap_or_else(|| {
                            sections
                                .iter()
                                .find(|s| s.name == crate::config::PREAMBLE)
                                .map(|s| s.text.clone())
                                .unwrap_or_default()
                        });
                        system = Some(crate::config::SystemPrompt::verbatim(one));
                    } else {
                        // 分节 patch：**按 name 折叠**到"配置基线"那份上（对齐 pi 的重放语义）。
                        // 之前的整份照抄会被后续 patch 顶掉（此时回到了配置基线）。
                        let mut base = match system.take() {
                            Some(prompt) if !prompt.is_verbatim() => prompt,
                            _ => crate::config::SystemPrompt::build(&self.config),
                        };
                        for sec in sections {
                            base.set(sec.name.clone(), sec.text.clone());
                        }
                        system = Some(base);
                    }
                }
                crate::entry::Entry::Usage { usage: u, .. } => usage = Some(u.clone()),
                crate::entry::Entry::Compaction { compaction, .. } => {
                    if let Some(ev) = compaction.event() {
                        if matches!(ev, crate::event::CompactEvent::Session { .. }) {
                            let path = ev.raw_path().to_path_buf();
                            // 相同内容复用同一个文件，每次 /clear 仍是独立的历史事件。
                            if compaction.range.is_some() {
                                self.compaction.windows.push(path);
                                self.compaction.events.push(ev);
                                continue;
                            }
                            if !self.compaction.windows.contains(&path) {
                                self.compaction.windows.push(path);
                            }
                        }
                        // 同一落盘件只留一条（旧日志里 compaction + compaction_event 各一份，
                        // 归一后会变两条；后者的 folded 更全 → 有就补上）
                        if let Some(old) = self
                            .compaction
                            .events
                            .iter_mut()
                            .find(|e| e.raw_path() == ev.raw_path())
                        {
                            if old.folded().is_none() && ev.folded().is_some() {
                                *old = ev;
                            }
                        } else {
                            self.compaction.events.push(ev);
                        }
                    }
                }
                crate::entry::Entry::Custom {
                    custom_type, data, ..
                } => tools.push((custom_type.clone(), data.clone())),
                _ => {}
            }
        }
        if let Some(prompt) = system {
            self.system.prompt = prompt;
            self.system.logged = Some(system_state(&self.system.prompt));
        }
        if let Some(usage) = usage {
            self.custom_written
                .insert("usage".into(), serde_json::to_value(&usage).unwrap());
            self.usage = usage;
        }
        for (custom_type, data) in tools {
            self.replay_tool_state(&custom_type, &data);
        }
    }

    /// 一个 `custom{tool:<owner>}`：**覆盖**（后来者胜）。插件/工具的形状自己定。
    fn replay_tool_state(&mut self, custom_type: &str, data: &Value) {
        let Some(owner) = custom_type.strip_prefix("tool:") else {
            return;
        };
        // 新形状：`{"tools": {<工具名>: state}, "hooks": <插件状态>}`（两个键可以只有其一）；
        // 老数据（`data` 直接就是工具状态）→ 整份当 owner 的
        let tools = data.get("tools").and_then(Value::as_object);
        let hooks = data.get("hooks");
        if tools.is_none() && hooks.is_none() {
            self.state.tool_states().commit(owner, data.clone());
        }
        if let Some(tools) = tools {
            for (tool, value) in tools {
                self.state.tool_states().commit(tool, value.clone());
            }
        }
        if let Some(hooks) = hooks {
            self.set_hook_state(owner, hooks.clone());
        }
        self.custom_written
            .insert(format!("tool:{owner}"), data.clone());
    }

    /// 把工具 / 插件状态按**归属**分组：一个插件脚本注册多个工具时共用一份 entry。
    ///
    /// `data` 形状自描述：`{"tools": {"<工具名>": <该工具的状态>, …}, "hooks": <插件状态>}`
    /// —— 载入时不依赖 registry 就能拆回各工具；`hooks` 只有写过 `set_hook_state` 的插件才有。
    /// 没有 owner 的内置工具（如 `exec`）→ owner = 工具自己的名字。
    fn grouped_tool_states(&self) -> Vec<(String, serde_json::Value)> {
        let owners = self.registry.owners();
        let mut grouped: std::collections::BTreeMap<String, serde_json::Map<String, Value>> =
            std::collections::BTreeMap::new();
        for (tool, value) in self.state.tool_states().snapshot() {
            let owner = owners.get(&tool).cloned().unwrap_or_else(|| tool.clone());
            grouped.entry(owner).or_default().insert(tool, value);
        }
        // 插件级状态（`set_hook_state` 写的）：同一个归属就跟它的工具共用一条 entry
        for (owner, data) in self.state.tool_states().hooks_snapshot() {
            let entry = grouped.entry(owner).or_default();
            entry.insert("hooks".to_string(), data);
        }
        grouped
            .into_iter()
            .map(|(owner, mut data)| {
                // `"hooks"` 是**保留键**（只有插件状态用它）：工具状态统一包在 `"tools"` 里，
                // 所以工具叫什么都不可能与它撞
                let hooks = data.remove("hooks");
                let mut out = serde_json::Map::new();
                if !data.is_empty() {
                    out.insert("tools".to_string(), Value::Object(data));
                }
                if let Some(hooks) = hooks {
                    out.insert("hooks".to_string(), hooks);
                }
                (owner, Value::Object(out))
            })
            .collect()
    }

    /// 往真相层追加一条 `custom`（工具 / 扩展的状态）。
    fn push_custom(&mut self, custom_type: &str, data: serde_json::Value) {
        self.record(crate::entry::Entry::Custom {
            base: crate::entry::Base::new("", None),
            custom_type: custom_type.to_string(),
            data,
        });
    }

    /// 把**新增**的状态写进日志：工具状态（`custom{tool:<名字>}`）/ 用量 / 压缩流水。
    ///
    /// 判"新增"用内存快照 `custom_written`：工具每次 commit 都是整份覆盖，所以只有**值变了**
    /// 才写一条 —— 否则每轮都写，日志随调用次数线性膨胀而信息量为零。
    fn flush_custom_state(&mut self) {
        // ① 工具状态（`tool:<owner>`，覆盖语义）
        let mut tools: Vec<(String, serde_json::Value)> = Vec::new();
        for (owner, data) in self.grouped_tool_states() {
            let key = format!("tool:{owner}");
            if self.custom_written.get(&key) != Some(&data) {
                tools.push((key, data));
            }
        }
        // 应用（先收集再写：`grouped_tool_states` 借过 `self`）
        for (key, data) in tools {
            let owner = key.trim_start_matches("tool:").to_string();
            self.push_custom(&format!("tool:{owner}"), data.clone());
            self.custom_written.insert(key, data);
        }
        self.flush_usage();
    }

    fn flush_usage(&mut self) {
        if let Ok(usage) = serde_json::to_value(&self.usage)
            && self.custom_written.get("usage") != Some(&usage)
            && usage.as_object().is_some_and(|obj| !obj.is_empty())
        {
            self.record(crate::entry::Entry::Usage {
                base: crate::entry::Base::new("", None),
                usage: self.usage.clone(),
            });
            self.custom_written.insert("usage".to_string(), usage);
        }
    }

    /// 会话的**只读投影**（ [`Ctx::session`] ）—— 工具 / 扩展读事实用。
    ///
    /// 不返回 `&Session`：跨 wasm 边界传不了引用，in-tree 里回合中也借不出去
    /// （见 `docs/wasm-extension.md §3.3`）。cwd 取 `config.cwd`（SDK 设的工具目录），
    /// 缺省才是进程 cwd。
    fn view(&self) -> crate::tools::SessionView {
        crate::tools::SessionView {
            id: config::name_of(&self.path),
            path: self.path.clone(),
            cwd: self.effective_cwd(),
            model: self.config.model.clone(),
            effort: self.config.reasoning_effort.clone(),
            turn_count: self.turn_count,
            title: self.title.clone().unwrap_or_default(),
        }
    }

    /// 工具真正的**工作目录**：`config.cwd`（`Pie::open(dir)` / `attach(dir)` 设的）> 进程 cwd。
    ///
    /// 一个地方算，工具全读 `SessionView::cwd` —— 别再各自 `std::env::current_dir()`，
    /// 否则“会话级 cwd”会一半生效一半不生效。
    pub fn effective_cwd(&self) -> PathBuf {
        self.config.effective_cwd()
    }

    /// 写一份**插件级**状态（键 = 插件名；落盘成 `custom{tool:<插件名>}` 的 `data.hooks`）。
    ///
    /// 插件侧走的是动作通道（`actions.submit("set_hook_state", {"owner":…, "data":…})`，
    /// 立即档），它写的就是这一格；这里是同一件事的 Rust 入口（绑定 / 测试 / 以后的内置钩子用）。
    ///
    /// 语义与工具状态一样是**整份覆盖**（合并由插件自己定）：要增量就自己读回来改再写。
    /// **不校验形状** —— 那是插件自己的账。也不当场落盘：`save` 时与已写过的比一下，
    /// 変了才追一条 `custom`（和工具状态同一个口径）。
    pub fn set_hook_state(&self, owner: &str, data: Value) {
        self.state.tool_states().commit_hook(owner, data);
    }

    /// `/clear`：把当前窗口（system 与**既有窗口摘要**除外）整块写进会话目录的 `windows/`，开新窗口。
    ///
    /// 新窗口 = 重建的 system prompt + **所有**窗口块的「摘要 + 指针」（旧摘要原地留着，
    /// 末尾接上刚归档那一块的新摘要）：可见上下文立刻瘦下来，原文仍在 `<会话目录>/windows/`
    /// 可经指针回查（`history` / resume 都能展开）。
    ///
    /// 这就是**第三级（会话级）压缩**，只是**只由用户手动触发**（自动压缩只做工具级 / 轮次级）：
    /// 换窗口会让当前轮的工作记忆只剩摘要，自动做会让模型莫名「失忆」。
    ///
    /// 返回归档后手上的窗口块**总数**（调用方拿去提示）；落盘失败则原样返回、**不动窗口**
    ///（宁可不清，也不能把历史弄丢）。
    pub fn clear_window(&mut self) -> std::io::Result<usize> {
        // `[compaction.session]` 没配就用默认值（head/tail 只影响摘要保留几轮）
        let session_config = self
            .config
            .compaction
            .as_ref()
            .and_then(|c| c.session.clone())
            .unwrap_or_default();
        // 归档前的消息条数（`count` 就是它：本次有多少条被压进了窗口块）
        let before = self.messages.len();
        let mut tracked = context::Tracked {
            ids: &mut self.ids,
            ops: Vec::new(),
        };
        let archived = context::compact_session_tracked(
            &mut self.messages,
            &mut Some(&mut tracked),
            &session_config,
            &self.config.storage,
            &self.path,
            self.usage.prompt_tokens.map(|t| t.max(0) as usize),
        )?;
        let ops = std::mem::take(&mut tracked.ops);
        if let Some((path, event)) = archived {
            // `/clear` 把整个窗口归档成一页摘要 → 实上下文大降，旧水位作废
            self.compaction.watermark_stale = true;
            self.compaction.events.push(event);
            self.bus.emit(Topic::Cleared, || json!({"count":before}));
            self.bus.send(Event::Session(SessionEvent::Cleared {
                archived: path.clone(),
                count: before,
            }));
            self.compaction.windows.push(path);
            self.prefix_len = 0;
        }
        self.push_compaction_ops(ops);
        // `/clear` 的特性（兜底没有）：system prompt 顺便重建一次（记忆变化要反映进来；
        // cwd 那节每轮也会被 `refresh_runtime_state` 重拼）
        self.sync_system(SystemSync::Full);
        Ok(self.compaction.windows.len())
    }

    /// API 上报的上下文占用（tokens）——**压缩 / `/clear` 之后那份已过时** → 返回 `None`
    /// （等下一次 API 上报；状态栏据此把环降成空，不要拿旧值当现状）。
    pub fn context_tokens(&self) -> Option<i64> {
        if self.compaction.watermark_stale {
            None
        } else {
            self.usage.prompt_tokens
        }
    }

    /// `/stat` 的报告文本：
    /// 上下文占用（API 上报）/ 水位 / 输入预算 / 各角色条数 / 压缩事件 / API 用量。
    pub fn usage_report(&self) -> String {
        let limit = self.config.context_budget();
        // 显示**生效值**（被服务端上限夹过的那个）：与 `context_budget()` 同一口径
        let reserved = match self.config.effective_reserved_tokens() {
            Some(n) => config::thousands(n as i64),
            None => "服务端默认".to_string(),
        };
        // 各角色**条数**（不是 token：不做估算，token 只有服务端上报那一个来源）
        let mut roles: std::collections::BTreeMap<String, i64> = std::collections::BTreeMap::new();
        for m in &self.messages {
            *roles.entry(m.role.clone()).or_default() += 1;
        }
        let roles_txt = roles
            .iter()
            .map(|(k, v)| format!("{k} {v}"))
            .collect::<Vec<_>>()
            .join(" | ");

        let mut parts: Vec<String> = Vec::new();
        if self.path.exists() {
            parts.push(format!("会话文件：{}", self.path.display()));
        }
        // 工具 / 提示词真正用的目录（`config.cwd` > 进程 cwd）：状态栏只显示 basename，
        // 要全路径就看这里。
        parts.push(format!("工作目录：{}", self.effective_cwd().display()));
        match (self.context_tokens(), self.usage.prompt_tokens) {
            (Some(reported), _) => {
                let pct = if limit > 0 {
                    reported as f64 * 100.0 / limit as f64
                } else {
                    0.0
                };
                parts.push(format!(
                    "当前上下文占用（API 上报）：{} / {} tokens ({pct:.1}%)",
                    config::thousands(reported),
                    config::thousands(limit as i64)
                ));
            }
            (None, Some(stale)) => parts.push(format!(
                "当前上下文占用：压缩/切窗口后待下一次 API 上报（上次上报的 {} tokens 已过时）",
                config::thousands(stale)
            )),
            (None, None) => {
                parts.push("当前上下文占用：尚无 API 上报（本次会话还没发过请求）".to_string())
            }
        }
        parts.push(format!(
            "软阈值 {} ({:.0}%)",
            config::thousands(self.config.soft_limit() as i64),
            self.config.soft_ratio() * 100.0
        ));
        parts.push(format!(
            "输入预算 {} = 上下文窗口 {} − 输出预留 {reserved}",
            config::thousands(limit as i64),
            config::thousands(self.config.effective_context_window() as i64)
        ));
        parts.push(format!("各角色条数：{roles_txt}"));

        let mut counts = [0i64; 3];
        let mut evicted: i64 = 0;
        let mut folded: i64 = 0;
        for e in &self.compaction.events {
            match e.level() {
                1 => counts[0] += 1,
                2 => counts[1] += 1,
                3 => counts[2] += 1,
                _ => {}
            }
            if let Ok(meta) = std::fs::metadata(e.raw_path()) {
                evicted += meta.len() as i64;
            }
            // 轮次 / 会话级才折叠消息（工具级只换正文）。老会话没记 → 不计入，也不编一个 0
            folded += e.folded().unwrap_or(0) as i64;
        }
        parts.push(format!(
            "上下文压缩：{} / {} / {} (工具级 / 轮次级 / 会话级)",
            counts[0], counts[1], counts[2]
        ));
        parts.push(format!(
            "本会话已压缩 {} 次 (当前为压缩视图)，折叠原文 {} 条，落盘原文 {} 字节 (可经指针恢复)",
            self.compaction.events.len(),
            config::thousands(folded),
            config::thousands(evicted)
        ));
        parts.push(format!(
            "API 用量：\n{}",
            serde_json::to_string_pretty(&self.usage).unwrap_or_default()
        ));
        parts.join("\n")
    }

    fn at(path: PathBuf, config: &Config, llm: LlmClient, registry: Registry) -> Self {
        Self::with_durability(path, config, llm, registry, true)
    }

    /// 构造本体：`durable`（要不要活过进程）与 `autosave`（每事件落盘）一开局就定死：
    /// 普通会话两个都是 `true`，**暂存会话**（`Session::staging`）都是 `false`。
    fn with_durability(
        path: PathBuf,
        config: &Config,
        llm: LlmClient,
        registry: Registry,
        durable: bool,
    ) -> Self {
        // 取消信号与动作入口共享同一个 `Cancel`（立即档的 `cancel()` 与 TUI 的 Esc 一个语义）
        let cancel = Cancel::new();
        // 会话状态与动作入口共享同一个 `Arc`（`set_hook_state` 是立即档，要能当场写）
        let bus = EventBus::new();
        let mut llm = llm;
        llm.ui = crate::ui::Port::new(&bus);
        let state = std::sync::Arc::new(SessionState::with_ui(llm.ui.clone()));
        state.get_or_init(|| tools::task::Tasks {
            bus: bus.weak(),
            ..Default::default()
        });
        let name_hint = path_name_hint(&path);
        let system = crate::config::SystemPrompt::build(config);
        let mut session = Self {
            path,
            persist: Persist {
                durable,
                autosave: durable,
                saved: 0,
                cursor: None,
                id_offset: 0,
            },
            config: config.clone(),
            llm,
            registry,
            state: state.clone(),
            lease: None,
            follow_up: FollowUp {
                state: Default::default(),
                bus: bus.clone(),
            },
            inbox: {
                let mut inbox = crate::inbox::Inbox::default();
                inbox.bus = bus.weak();
                inbox
            },
            compaction: CompactionState {
                events: Vec::new(),
                ..Default::default()
            },
            history_cache: std::sync::Mutex::new(None),
            view_rev: 0,
            messages: vec![Message::system_with_sections(
                system.render(),
                system.sections(),
            )],
            system: SystemState {
                prompt: system.clone(),
                logged: Some(system_state(&system)),
            },
            journal: crate::entry::Journal {
                // header 记的是**会话的** cwd（`config.cwd` > 进程 cwd）：`-r` / `Attach::Latest`
                // 靠它找“同一条会话”。写进程 cwd 的话，SDK 的 `Pie::open(dir)` 开了会话
                // 却把家记在别处。
                header: crate::entry::Header::new(
                    name_hint,
                    config.effective_cwd().display().to_string(),
                ),
                entries: Vec::new(),
            },
            prefix_len: 0,
            ids: Vec::new(),
            custom_written: HashMap::new(),
            usage: UsageTracker::default(),
            attachments: Attachments {
                files: HashMap::new(),
                synced: false,
            },
            title: None,
            turn_count: 0,
            model_infos: None,
            model_info_resolved: false,
            bus,
            draft: None,
            resumed: false,
            actions: Actions::new(cancel.clone(), &state),
            cancel,
        };
        // 视图第 0 条（system prompt）也要有对应的 entry，否则 `save` 的"只追加"判断永远不成立
        let first = session.messages[0].clone();
        let id = session.record(crate::entry::Entry::Message {
            base: crate::entry::Base::new("", None),
            message: first,
        });
        session.ids.push(id);
        session.attach_routes();
        session
    }

    /// 挂上会话级的**进程内路由**：目前只有收件箱（父/子/兄弟 agent 靠会话目录找到我）。
    ///
    /// 以前的「插件事件订阅」那半边（`pyplugin::load` → `Registry::extensions` → `Session.extensions`）
    /// 随着 pyplugin 退役一并删了；wasm 扩展的订阅会走新链路（`docs/wasm-extension.md §4`）。
    fn attach_routes(&mut self) {
        crate::inbox::route(&self.path, self.inbox.clone());
        self.attach_wasm_extensions();
    }

    /// 装载 `<root>/extensions/*.wasm`：**每个会话一份常驻实例**，并把 `tool_call` 挂上总线。
    ///
    /// 为什么按会话实例化（而不是进程级共享）：状态天然隔离、`Ctx` 里就有本会话的
    /// `actions` / `state`，不需要 `session_id` 路由表（`docs/wasm-extension.md §4.3`）。
    /// 实例与订阅凭据一起存在 `SessionState` 的槽里 —— 它们必须和会话同生共死。
    fn attach_wasm_extensions(&self) {
        #[cfg(feature = "wasm")]
        {
            // 目录是**混装**的（工具 / 扩展 / 干脆不是 artifact）：只看导出了 `events` 的
            // 那几个 —— 导出 `run` 的是工具，归 `main` 装进注册表（`crate::extensions`）。
            // 分层：作用域根（`<ws>/.pie`）优先，全局根（`~/.pie`）兜底，**同名只看前者**。
            let mut files: Vec<std::path::PathBuf> = Vec::new();
            let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
            for dir in self.config.storage.extension_dirs() {
                for a in crate::extensions::scan(&dir)
                    .into_iter()
                    .filter(|a| a.events)
                {
                    let name = a
                        .path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    if seen.insert(name) {
                        files.push(a.path);
                    }
                }
            }
            if files.is_empty() {
                return;
            }
            let bus = &self.bus;
            let base = Ctx::with_cancel(
                self.cancel.clone(),
                self.config.storage.clone(),
                self.state.clone(),
            )
            .with_config(self.config.clone())
            .with_session(self.view())
            .with_actions(self.actions.clone())
            .with_tools(std::sync::Arc::new(crate::tools::ToolInvoker::new(
                self.registry.clone(),
            )));

            let _ = self.state.get_or_init(|| {
                let mut instances = Vec::new();
                let mut subs = Vec::new();
                for file in &files {
                    let loaded = match crate::wasm::LoadedExtension::load(file, base.clone()) {
                        Ok(loaded) => std::sync::Arc::new(loaded),
                        Err(e) => {
                            // 坏了就跳过**这一个**扩展（不拖累会话）
                            crate::notice::warn(format!("[wasm] 扩展被跳过：{e}"));
                            continue;
                        }
                    };
                    // **观察 + 改写 + 否决**：名单由 guest 自报（`subscribe()`）—— 只挂它报过的，
                    // 名单外的名字一个字节都不会跳进 wasm（两个增量事件尤其贵）。
                    // 改写与否决在同一个回调里：`on_event` 拿 `&mut Event`，宿主把改后的值
                    // 拿去执行（`apply_rewrite` 的白名单：`tool_call` 的 `name` / `arguments`）。
                    for kind in loaded.subscribe() {
                        let for_ev = std::sync::Arc::clone(&loaded);
                        if kind.contains('/') {
                            if Topic::valid(&kind) {
                                subs.push(
                                    bus.observe(&kind, move |f| {
                                        for_ev.on_fact(f.topic.name(), &mut f.data.clone(), false);
                                    })
                                    .expect("已校验事件名"),
                                );
                            } else {
                                subs.push(
                                    bus.hook(&kind, move |h| {
                                        let mut data = serde_json::to_value(&*h).expect("hook");
                                        if let Some(reason) =
                                            for_ev.on_fact(h.name(), &mut data, true)
                                        {
                                            return Err(reason);
                                        }
                                        h.apply(&data);
                                        Ok(())
                                    })
                                    .expect("已校验 Hook"),
                                );
                            }
                            continue;
                        }
                        subs.push(bus.on(&kind, move |event| match for_ev.on_event(event) {
                            Some(reason) => Err(reason),
                            None => Ok(()),
                        }));
                    }
                    instances.push(loaded);
                }
                crate::wasm::WasmExtensions { instances, subs }
            });
        }
    }

    /// 宣告"这个**会话**正在跑"：写一条 `custom{runtime}`（pid / started），并**持有**
    /// `<会话目录>/.running` 的独占锁。
    ///
    /// 返回的 `File` 必须活到进程结束（drop 即释放锁）。那个锁是"还有进程活着"的
    /// **唯一可靠证据**：内核保证进程以任何方式退出（含 `SIGKILL`）都会释放它，
    /// 所以 `task` 用它判活（pid 会被系统复用，不可信）。
    ///
    /// 顺带它也是一把**会话锁**：拿不到锁说明另一个进程正在跑同一个会话 —— 那时
    /// **不写** runtime entry（两条互相矛盾的 pid 记录比没有更糟），只留一条告警。
    pub fn announce_running(&mut self) -> Option<std::fs::File> {
        self.announce(false)
    }

    /// **进程内子会话**的宣告（`Pie::fork` / `Batch` / `Pie::attach` 出来的那些）：
    /// 与 [`Self::announce_running`] 同一条记录，但多一个 `"inline": true` 标记。
    ///
    /// 为什么要那个标记：这些子会话的 `pid` 是**宿主进程**的 pid —— `/cancel` 若照旧
    /// `killpg(pid)` 会把整个宿主打死。`signal()` 认到 `inline` 就拒绝，并指路“去停它的父”。
    ///
    /// 租约存在 `self.lease` 里：`Session` 活着 = 这个子 agent 活着（drop 即释放）。
    pub fn announce_inline(&mut self) -> bool {
        let lease = self.announce(true);
        let ok = lease.is_some();
        if let Some(file) = lease {
            self.lease = Some(file);
        }
        ok
    }

    fn announce(&mut self, inline: bool) -> Option<std::fs::File> {
        let result =
            Self::acquire_lease(&self.path).and_then(|file| self.publish_runtime(file, inline));
        let lease = result
            .inspect_err(|e| crate::notice::warn(e.clone()))
            .ok()?;
        self.bus
            .session_opened(if self.resumed { "resume" } else { "new" });
        Some(lease)
    }

    // SDK 子会话必须在注册路由、写 brief 或追加消息之前取得租约。
    pub fn acquire_lease(dir: &Path) -> Result<std::fs::File, String> {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("建不了会话目录 {}: {e}", dir.display()))?;
        let path = dir.join(".running");
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(|e| format!("建不了 {}: {e}", path.display()))?;
        file.try_lock()
            .map_err(|e| format!("无法独占会话 {}: {e}", dir.display()))?;
        Ok(file)
    }

    pub fn announce_child(&mut self, lease: std::fs::File) -> Result<(), String> {
        self.lease = Some(self.publish_runtime(lease, true)?);
        Ok(())
    }

    fn publish_runtime(
        &mut self,
        file: std::fs::File,
        inline: bool,
    ) -> Result<std::fs::File, String> {
        // 持有租约后先确认本会话的写入游标仍有效。
        self.save()?;
        let mut data = serde_json::json!({
            "pid": std::process::id(),
            "started": crate::config::now().as_millis() as u64,
        });
        // **进程内子会话**：标上 `inline`（pid 是宿主的，`/cancel` 不许照它 killpg），
        // 并把 `parent` 补成**逻辑全名**（`chat-1/a1`）—— 树是按它拼 `full` 的。
        // 路径形状必须是 `<父>/children/<名字>`；不在 `children/` 下的（用户自己 attach 的
        // 目录）就不猜父，让树把它挂在根上。
        if inline && let Some(obj) = data.as_object_mut() {
            obj.insert("inline".to_string(), serde_json::Value::Bool(true));
            if !obj.contains_key("parent")
                && let Some(parent_dir) = self
                    .path
                    .parent()
                    .filter(|p| p.file_name().is_some_and(|n| n == "children"))
                    .and_then(|p| p.parent())
            {
                let sessions = &self.config.storage.sessions();
                obj.insert(
                    "parent".to_string(),
                    serde_json::Value::String(crate::tools::task::logical_id(sessions, parent_dir)),
                );
            }
        }
        // `task spawn` 通过环境变量把"谁派的、用什么工具、什么模式"传下来 —— 让**子进程自己**
        // 把这些写进账本（父不写子目录，单一真相）。
        for (key, env) in [
            ("prompt", "PIE_TASK_PROMPT"),
            ("tools", "PIE_TASK_TOOLS"),
            ("mode", "PIE_TASK_MODE"),
            // 谁派的（逻辑全名）：层级 ID 靠它重建
            ("parent", "PIE_TASK_PARENT"),
            // 角色类型：`/send` 给已结束的 agent 递话时会把它重新启动，
            // 重启必须恢复**同一个角色**（tools / 配置覆盖都在定义里）
            ("agent", "PIE_TASK_AGENT"),
        ] {
            if let Ok(v) = std::env::var(env)
                && !v.is_empty()
                && let Some(obj) = data.as_object_mut()
            {
                obj.insert(key.to_string(), serde_json::Value::String(v));
            }
        }
        let snapshot = data.to_string();
        self.record(crate::entry::Entry::Custom {
            base: crate::entry::Base::new("", None),
            custom_type: "runtime".to_string(),
            data,
        });
        // `custom` 是记账类 entry，`record` 不会为它立即落盘 —— 手动存一次，
        // 否则「刚起来就被杀」时父侧连 pid 都读不到。
        self.save()?;
        // 顺手留一份**当前快照**（[`crate::tree::RUNTIME_MARKER`]）：扫子会话的人（TUI 每秒 /
        // `/task` 面板 / 补全）读它就能拿到最新一条，不必把整个 `session.jsonl` 读一遍。
        // 它只是缓存 —— 真相仍是日志里那条 `custom{runtime}`，写失败不影响上面那个；
        // 所以走 `write_swap`（只原子、不 fsync）：SDK 批量 fork 几千个子会话时
        // `write_atomic` 那笔 `sync_all` 要好几秒。
        if let Err(e) = crate::storage::write_swap(
            &self.path.join(crate::tree::RUNTIME_MARKER),
            snapshot.as_bytes(),
        ) {
            crate::notice::warn(format!("runtime 快照落盘失败: {e}"));
        }
        Ok(file)
    }

    /// 把收件箱里的消息取出来、变成历史里的 user 消息（每步开头调用）。
    ///
    /// - **不合并**：一条 inbox 消息 = 一条 user 消息（带 `source`），复盘才看得出谁说的；
    /// - **不计轮数、不取标题**：这些话是 agent 之间说的，`turns` 只该数用户本人问了几句
    ///   （否则一个团队互发十条消息，`-r` 列表里的"N 轮"就失真了）。
    fn drain_inbox(&mut self) {
        for msg in self.inbox.drain() {
            for mut m in msg.messages {
                // 逐条标来源：`-r` 复盘才看得出"这句是 agent-1 说的"
                m.source = Some(msg.from.clone());
                self.push_message(m);
            }
        }
        self.drain_inbox_file();
    }

    /// **跨进程递话**：读 `<会话目录>/inbox.jsonl` 的新增行（偏移记在 `inbox.pos`）。
    ///
    /// 与内存收件箱**同一套语义**（每步开头生效、变成带 `source` 的 user 消息、只认 `user`），
    /// 区别只有投递方在别的进程里（`mail` 工具，或任何能往这个文件追加一行的程序）。
    ///
    /// 只消费**以 `\n` 结尾**的完整行：写方 `O_APPEND` 的单次写入是原子的，但读方可能正好
    /// 赶在一次写的中途（跨进程没有锁）—— 半行留着下次再读。
    fn drain_inbox_file(&mut self) {
        for m in self.pull_inbox_file() {
            self.push_message(m);
        }
    }

    /// 读 `inbox.jsonl` 的增量并**返回**消息（不推进历史）——
    /// `drain_inbox` 与常驻模式的 [`Session::next_inbox`] 共用这一份解析。
    fn pull_inbox_file(&mut self) -> Vec<Message> {
        let mut out: Vec<Message> = Vec::new();
        if !self.path.is_dir() {
            return out; // 目录还没建：跨进程那条路不适用
        }
        let inbox = self.path.join("inbox.jsonl");
        // 防御：一次最多读 1 MiB，别让一个坏文件吃光内存。
        const MAX_BYTES: u64 = 1024 * 1024;
        let Ok(mut f) = std::fs::File::open(&inbox) else {
            return out; // 没人给你发过东西
        };
        let len = f.metadata().map(|m| m.len()).unwrap_or(0);
        let pos_file = self.path.join("inbox.pos");
        let pos: u64 = std::fs::read_to_string(&pos_file)
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0);
        // 文件被换过（截断 / 重写）→ 从头来；否则**从 pos 直接 seek**，只读尾巴
        // （这条每步开头都跑，别每次把整个收件箱读进内存）。
        let start = if pos > len { 0 } else { pos };
        if std::io::Seek::seek(&mut f, std::io::SeekFrom::Start(start)).is_err() {
            return out;
        }
        let mut tail = Vec::new();
        use std::io::Read as _;
        if (&mut f).take(MAX_BYTES).read_to_end(&mut tail).is_err() {
            return out;
        }
        let Some(end) = tail.iter().rposition(|b| *b == b'\n') else {
            return out; // 一行完整的都没有
        };
        let complete = &tail[..=end];
        for seg in complete.split_inclusive(|b| *b == b'\n') {
            let line = seg.strip_suffix(b"\n").unwrap_or(seg);
            if line.is_empty() {
                continue;
            }
            let Ok(text) = std::str::from_utf8(line) else {
                crate::notice::warn("[inbox] 跳过一行不是 UTF-8 的投递");
                continue;
            };
            let Ok(v) = serde_json::from_str::<serde_json::Value>(text) else {
                crate::notice::warn("[inbox] 跳过一行不是 JSON 的投递");
                continue;
            };
            let Some(text) = v.get("text").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let from = v
                .get("from")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("external");
            let id = self.bus.id("i");
            for topic in [Topic::InboxReceived, Topic::InboxConsumed] {
                self.bus
                    .emit(topic, || json!({"id":id,"source":"file","from":from}));
            }
            let mut m = Message::user(text.to_string());
            m.input_id = v["input_id"].as_str().map(str::to_owned);
            m.source = Some(crate::inbox::Source {
                session: from.to_string(),
                name: None,
            });
            out.push(m);
        }
        // 消息已经进了历史（或交给调用方）才推进 pos：写失败宁可下次重复消费，也不能丢。
        let consumed = start + complete.len() as u64;
        if let Err(e) = std::fs::write(&pos_file, consumed.to_string()) {
            crate::notice::warn(format!(
                "[inbox] 记不住消费位置 {}: {e}",
                pos_file.display()
            ));
        }
        out
    }

    /// **常驻模式**用：等下一批投递（内存队列 + `inbox.jsonl`），最多等 `timeout`。
    ///
    /// 返回拼好的文本（多条用空行连）；超时 / 取消 → `None`。**不**推进历史
    /// （调用方把它当成新一轮的输入交给 `aturn`）。
    pub async fn next_inbox(&mut self, timeout: std::time::Duration) -> Option<String> {
        let started = tokio::time::Instant::now();
        loop {
            let mut msgs: Vec<Message> = Vec::new();
            for msg in self.inbox.drain() {
                for mut m in msg.messages {
                    m.source = Some(msg.from.clone());
                    msgs.push(m);
                }
            }
            msgs.extend(self.pull_inbox_file());
            if !msgs.is_empty() {
                return Some(
                    msgs.iter()
                        .map(|m| m.content_text())
                        .collect::<Vec<_>>()
                        .join("\n\n"),
                );
            }
            let left = timeout.saturating_sub(started.elapsed());
            if self.cancel.is_cancelled() || left.is_zero() {
                return None;
            }
            tokio::time::sleep(left.min(std::time::Duration::from_millis(50))).await;
        }
    }

    /// 拿一份收件箱句柄（`Arc` 的克隆）：**投递方**用它，不需要 `&mut Session`。
    pub fn inbox_handle(&self) -> crate::inbox::Inbox {
        self.inbox.clone()
    }

    /// **apply point**：把扩展排下的动作执行掉（见 `crate::action`）。
    ///
    /// 只有拿到 `&mut self` 的地方能调 —— 现在就 `aturn` 的「每步开头」一处（那里上一批工具已回填完，
    /// 改配置 / 压缩都不会把序列弄乱）。立即档（`cancel`）走不到这儿：它在 `crate::action::Actions`
    /// 里当场就办了。
    ///
    /// `pub(crate)`：集成测试需要把排队的动作推到 apply point（那一端不许走 `aturn`
    /// —— 测试里不能真发模型请求）。
    pub(crate) fn drain_actions(&mut self) {
        for MethodCall { method, args } in self.actions.take() {
            match method.as_str() {
                "set_model" => match args.get("name").and_then(Value::as_str) {
                    Some(name) => {
                        self.model(name);
                        let note = format!("已切到 {name}（仅本会话）");
                        crate::notice::warn(format!("[扩展] {note}"));
                    }
                    None => crate::notice::warn("[扩展] set_model 缺 name 参数"),
                },
                "set_reasoning_effort" => match args.get("level").and_then(Value::as_str) {
                    Some(level) => {
                        self.reasoning_effort(level);
                        let note = match self.config.normalized_reasoning_effort() {
                            Some(l) => format!("思考深度 = {l}（仅本会话）"),
                            None => "思考已关闭（仅本会话）".to_string(),
                        };
                        crate::notice::warn(format!("[扩展] {note}"));
                    }
                    None => crate::notice::warn("[扩展] set_reasoning_effort 缺 level 参数"),
                },
                "compact" => {
                    let mode = match args.get("mode").and_then(Value::as_str) {
                        Some("tools") => context::CompactMode::Tools,
                        Some("turns") => context::CompactMode::Turns,
                        _ => context::CompactMode::Auto,
                    };
                    let stats = self.compact(mode);
                    crate::notice::warn(format!(
                        "[扩展] 已压缩（工具级 {} / 轮次级 {}）",
                        stats.tools, stats.turns
                    ));
                }
                "clear_window" => match self.clear_window() {
                    Ok(count) => {
                        crate::notice::warn(format!("[扩展] 已归档当前窗口（累计 {count} 块）"))
                    }
                    Err(e) => crate::notice::warn(format!("[扩展] 归档窗口失败: {e}")),
                },
                // 插件把外部事实塞给模型：投影成 `synthetic` user 消息（不计轮次、不当标题）
                "inject" => {
                    let custom_type = args.get("type").and_then(Value::as_str).unwrap_or("plugin");
                    let text = args.get("text").and_then(Value::as_str).unwrap_or_default();
                    if text.trim().is_empty() {
                        crate::notice::warn("[扩展] inject 缺 text 参数");
                    } else {
                        let display = args.get("display").and_then(Value::as_bool).unwrap_or(true);
                        self.inject(custom_type, text, display);
                        crate::notice::warn(format!(
                            "[扩展] 已注入一条上下文（{custom_type}，{} 字符）",
                            text.chars().count()
                        ));
                    }
                }
                // 插件替当前 agent 给同一棵树里的另一条会话递话（`Pie::send` 的会话级落点）
                "send" => match (
                    args.get("to").and_then(Value::as_str),
                    args.get("text").and_then(Value::as_str),
                ) {
                    (Some(to), Some(text)) if !text.trim().is_empty() => {
                        let me = config::name_of(&self.path);
                        // 与 `Pie::send` / `task send` **同一份寻址与投递**（扩展只看得到自己的目录，
                        // 所以没有“全局会话目录”那一档）
                        match crate::inbox::send(&self.path, to, &me, &[Message::user(text)], None)
                        {
                            Ok(_) => crate::notice::warn(format!(
                                "[扩展] 已给 {to} 递话（{} 字符）",
                                text.chars().count()
                            )),
                            Err(crate::inbox::InboxError::SelfSend) => {
                                crate::notice::warn("[扩展] send 不能发给自己")
                            }
                            Err(e) => crate::notice::warn(format!("[扩展] 递话失败: {e}")),
                        }
                    }
                    _ => crate::notice::warn("[扩展] send 需要 to + text"),
                },
                other => crate::notice::warn(format!("[扩展] 未知动作: {other}")),
            }
        }
    }
}

/// 把压缩事件推给订阅者（TUI 的进度提示靠它）。
fn send_compacted(bus: &EventBus, events: &[context::CompactEvent], trigger: &str) {
    for e in events {
        bus.emit(Topic::Compacted,||json!({"level":e.level(),"folded":e.folded(),"tokens_before":e.tokens_before(),"trigger":trigger}));
        bus.send(Event::Session(SessionEvent::Compacted {
            level: e.level(),
            path: e.raw_path().to_path_buf(),
            hash: e.hash(),
        }));
    }
}

// ---------------------------------------------------------------- 图片文件管理
//
// 本地那一侧的事都在这里（`llm.rs` 只放 Files API 协议）：内容寻址副本 + `Session.files`
// 上传缓存（**运行时**，能从 `GET /files` 重建）。目录本身住 `config::Storage`
// （`sessions()` / `files()`）——磁盘布局一处可见。

/// 一份附件（图 / 文档）的上传缓存（**运行时**，不落盘）：能从 `GET /files` 重建，
/// 所以丢了只重传。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEntry {
    /// 服务端上传件 id（历史消息里的 `file` 块引用的就是它）。
    pub file_id: String,
    /// 过期时间（unix 秒）；`None` = 服务端永久件。`Some(0)` = 已被标失效 → 下次重传。
    pub expires_at: Option<i64>,
    /// 图还是文档（文档有“每请求最多 20 个块”的预算，见 `Session::enforce_document_budget`）。
    pub kind: FileKind,
}

/// 附件种类：只有文档要算预算。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    Image,
    Doc,
}

impl FileKind {
    /// 按文件扩展名认：认识的是文档（pdf / office / 表格 / 电子书），其余当图。
    fn of_ext(ext: &str) -> Self {
        if crate::config::doc_kind(ext).is_some() {
            FileKind::Doc
        } else {
            FileKind::Image
        }
    }
}

impl FileEntry {
    /// 还能不能直接用：未标失效、未过期（留 1 分钟余量，别卡在过期边缘）。
    fn usable(&self) -> bool {
        match self.expires_at {
            None => true,
            Some(t) => config::now().as_secs_f64() < t as f64 - 60.0,
        }
    }
}

/// 当前配置拼出来的 system prompt（载入时用它替换历史里那份旧 prompt）。
/// 一份 `SystemPrompt` → `(verbatim, 分节)`：日志基线 / patch 比较用的统一形状。
///
/// 整份照抄（`chat(messages)` 给的 system）也归一成"一个 `preamble` 节 + verbatim 标记"，
/// 这样重放只有一条路。
fn system_state(prompt: &crate::config::SystemPrompt) -> (bool, Vec<(String, String)>) {
    match prompt.sections() {
        Some(sections) => (
            false,
            sections
                .into_iter()
                .map(|s| (s.name, s.text))
                .collect::<Vec<_>>(),
        ),
        None => (
            true,
            vec![(
                crate::config::PREAMBLE.to_string(),
                prompt
                    .get(crate::config::PREAMBLE)
                    .unwrap_or_default()
                    .to_string(),
            )],
        ),
    }
}

/// 会话 id 的兜底来源：目录名（`chat-20261120-…` 或用户给的 id）。
fn path_name_hint(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// `<本地时间 YYYYMMDD-HHMMSS>_<微秒 6 位>`：看得懂时间、仍可字典序排、同一秒内不撞车。
pub fn timestamp() -> String {
    let now = config::now();
    // `fmt_local_stamp` 吃 `i64`（unix 秒，1970 前为负）；`now()` 给的 `u64` 在 5840 亿年后才溢出。
    let stamp = config::fmt_local_stamp(now.as_secs() as i64);
    format!("{stamp}_{:06}", now.subsec_micros())
}

fn first_line(text: &str) -> Option<String> {
    let line = text.trim().lines().next().unwrap_or("").trim();
    (!line.is_empty()).then(|| line.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::{FunctionCall, Usage};
    use crate::sync::LockExt;
    use std::sync::{Arc, Mutex};

    #[test]
    fn thought_duration_belongs_to_the_first_segment_of_one_attempt() {
        let bus = EventBus::new();
        let mut draft = Draft::default();
        draft.delta(&bus, true, "第一段");
        draft.delta(&bus, false, "正文");
        let first = draft.thought_ms.unwrap();
        draft.delta(&bus, true, "第二段");
        draft.thought =
            Some(std::time::Instant::now() - std::time::Duration::from_millis(first + 100));
        draft.end_thought(&bus);
        assert_eq!(draft.thought_ms, Some(first));
        assert!(draft.thought.is_none());

        draft.discard(&bus, "failed");
        draft.delta(&bus, true, "重试前中断");
        draft.discard(&bus, "failed");
        draft.delta(&bus, false, "直接回复");
        assert_eq!(draft.thought_ms, None);

        let mut tool = Draft::default();
        tool.delta(&bus, true, "直接调用工具");
        tool.end_thought(&bus);
        assert!(tool.thought_ms.is_some());
    }

    /// 测试用数据目录：跟随进程级 `PIE_HOME`（`pie_dir_tmp` + `env_lock` 那套）。
    fn storage() -> config::Storage {
        config::Storage::default()
    }

    /// 落一张图片副本 → 路径（`StoreType::Blob` 的薄包装，只为测试读起来短）。
    fn blob(data: &[u8], ext: &str) -> PathBuf {
        storage()
            .store(None, config::StoreType::Blob { data, ext })
            .unwrap()
    }

    /// 落一段压缩原文 → 路径（`StoreType::Raw` 的薄包装，仅供测试）：进固定的测试会话目录。
    fn raw(body: &str, prefix: &str) -> PathBuf {
        storage()
            .store(
                Some(&storage().session_dir("test-session")),
                config::StoreType::Raw { prefix, body },
            )
            .unwrap()
    }

    /// 改进程级 `PIE_HOME` 的用例共用 `config::ENV_LOCK`（跟 `context` 的测试串行化）。
    fn env_lock() -> std::sync::MutexGuard<'static, ()> {
        crate::config::ENV_LOCK.lock_ok()
    }

    fn pie_dir_tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pie-img-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        crate::config::set_env("PIE_HOME", &dir);
        dir
    }

    fn tmp(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("pie-session-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        p
    }

    /// 手写一个会话目录（`meta.json` + `messages.jsonl`）——测 `load` 用。
    fn write_session(dir: &Path, meta: Value, messages: &[Value]) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("meta.json"), serde_json::to_string(&meta).unwrap()).unwrap();
        let mut body = String::new();
        for m in messages {
            body.push_str(&serde_json::to_string(m).unwrap());
            body.push('\n');
        }
        std::fs::write(dir.join("messages.jsonl"), body).unwrap();
    }

    fn usage(prompt: i64) -> Usage {
        Usage {
            prompt_tokens: Some(prompt),
            completion_tokens: Some(2),
            total_tokens: Some(prompt + 2),
            ..Default::default()
        }
    }

    pub(super) fn llm() -> LlmClient {
        LlmClient::new(&Config::default()).expect("client")
    }

    pub(super) fn registry() -> Registry {
        Registry::new(Default::default())
    }

    /// 跑一批工具的会话（**暂存**会话：不碰真实的 `~/.pie`，用完自毁）。
    fn session() -> Session {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "pie-staging-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let config = Config {
            storage: config::Storage::at(root),
            ..Config::default()
        };
        Session::staging(&config, llm(), registry())
    }

    /// **暂存会话跟普通会话只有两处不同**：目录在 `.staging/` 下、活不过进程（`save()` 才提升）。
    /// 其余一律照常 —— 这里钉的就是“能写”：压缩、`/clear`、租约都工作。
    #[test]
    fn staging_session_writes_like_a_normal_one_and_promotes_on_save() {
        let mut s = session();
        assert!(!s.is_durable(), "暂存会话还没提升");
        let staging_path = s.path.clone();
        assert!(
            staging_path
                .components()
                .any(|c| c.as_os_str() == STAGING_DIR),
            "目录该在 `.staging/` 下：{}",
            staging_path.display()
        );
        assert!(
            config::name_of(&staging_path).starts_with("chat-"),
            "id 不能带 `ephemeral-`（提升后 id = 目录名）：{}",
            staging_path.display()
        );

        // ① 压缩不再被拒（旧行为是 `ephemeral_skip()`：不管配置怎样都直接跳）
        //    （这里 `Config::default()` 没配 `[compaction]`，所以 legit 的 skip 理由会是“未配置” ——
        //      要钉的是“**不再因为暂存会话**被跳过”）
        let stats = s.compact(crate::context::CompactMode::Tools);
        let why = stats.skipped.clone().unwrap_or_default();
        assert!(
            !why.contains("暂存") && !why.contains("ephemeral"),
            "{stats:?}"
        );

        // ② 租约能写（`task` 判活靠它；旧行为直接 `None`）
        let lease = s.announce_running().expect("暂存会话也该能持租约");
        drop(lease);

        // ③ `save()` = **提升**：目录搬到 `<sessions>/<id>/`，id 不变
        let id = config::name_of(&staging_path);
        s.save().expect("暂存会话能提升");
        assert!(s.is_durable(), "提升之后就是普通会话");
        assert_eq!(config::name_of(&s.path), id, "id 不跟着变");
        assert!(!staging_path.exists(), "旧位置该没了");
        assert!(
            s.path.join(crate::entry::FILE).exists(),
            "真相文件落在新位置"
        );
        assert!(
            s.path.components().all(|c| c.as_os_str() != STAGING_DIR),
            "不在 `.staging/` 下了：{}",
            s.path.display()
        );

        // 提升后再存一次也不炸（目标已存在就是它自己）
        s.save().expect("幂等");
        let _ = std::fs::remove_dir_all(&s.path);
    }

    // ---------------------------------------------------------------- 收件箱

    /// 收件箱的消息在 apply point 变成历史里的 user 消息，并带上**来源**。
    #[test]
    fn inbox_messages_land_as_user_messages_with_source() {
        let mut s = session();
        let before = s.messages.len();
        s.inbox
            .push(
                crate::inbox::Source {
                    session: "parent".into(),
                    name: Some("agent-1".into()),
                },
                vec![Message::user("把那三个测试也补上")],
            )
            .expect("投递");
        assert_eq!(s.inbox.len(), 1);

        s.drain_inbox();

        assert_eq!(s.inbox.len(), 0, "取走后收件箱空了");
        assert_eq!(s.messages.len(), before + 1);
        let last = s.messages.last().expect("有一条");
        assert_eq!(last.role, "user");
        assert_eq!(last.content_text(), "把那三个测试也补上");
        assert!(
            matches!(&last.source, Some(crate::inbox::Source { name, .. }) if name.as_deref() == Some("agent-1")),
            "来源落进消息：{:?}",
            last.source
        );
        // agent 之间的话**不算用户轮次**（否则 turns 会被刷成天文数字）
        assert_eq!(s.turn_count, 0, "agent 消息不计轮次");
        assert!(s.title.is_none(), "标题也不该从 agent 的话里取");
    }

    /// `announce_running`：写 `custom{runtime}`（pid 落盘）+ 持有 `.running` 的独占锁；
    /// drop 掉租约锁就释放（`task` 判活靠的正是这个"锁在不在"）。
    #[test]
    fn announce_running_records_pid_and_holds_the_lease() {
        let _g = crate::config::ENV_LOCK.lock_ok();
        let dir = tmp("runtime");
        std::fs::create_dir_all(&dir).unwrap();
        let mut s = Session::at(dir.join("s"), &Config::default(), llm(), registry());
        let lease = s.announce_running().expect("该拿到租约");

        let raw = std::fs::read_to_string(s.path.join(crate::entry::FILE)).unwrap();
        assert!(
            raw.contains("\"custom_type\":\"runtime\""),
            "runtime entry 该落盘：{raw}"
        );
        assert!(
            raw.contains(&std::process::id().to_string()),
            "pid 该落盘：{raw}"
        );

        let probe = std::fs::OpenOptions::new()
            .read(true)
            .open(s.path.join(".running"))
            .unwrap();
        assert!(
            probe.try_lock_shared().is_err(),
            "有进程持锁时，判活该说“还活着”"
        );
        drop(lease);
        assert!(probe.try_lock_shared().is_ok(), "租约 drop 后锁该释放");

        // 顺手写的**当前快照**（`.runtime`）：扫子会话的人读它，不必把日志读一遍
        let snap = std::fs::read_to_string(s.path.join(crate::tree::RUNTIME_MARKER))
            .expect("announce 该写 `.runtime` 快照");
        assert!(
            snap.contains(&std::process::id().to_string()),
            "快照里该有 pid：{snap}"
        );
        let rt = crate::tree::runtime(&s.path).expect("快照该读得出来");
        assert_eq!(rt.pid, std::process::id());
    }

    /// `task spawn` 通过环境变量把 prompt / tools / mode 传下来，账本要照收
    /// （父不写子目录：子进程自己写自己的账本）。
    #[test]
    fn announce_running_records_task_metadata_from_env() {
        let _g = crate::config::ENV_LOCK.lock_ok();
        let dir = tmp("runtime-env");
        std::fs::create_dir_all(&dir).unwrap();
        let mut s = Session::at(dir.join("s"), &Config::default(), llm(), registry());
        crate::config::set_env("PIE_TASK_PROMPT", "整理今天的论文");
        crate::config::set_env("PIE_TASK_TOOLS", "core,mail");
        crate::config::set_env("PIE_TASK_MODE", "resident");
        let _lease = s.announce_running().expect("该拿到租约");
        crate::config::unset_env("PIE_TASK_PROMPT");
        crate::config::unset_env("PIE_TASK_TOOLS");
        crate::config::unset_env("PIE_TASK_MODE");

        let raw = std::fs::read_to_string(s.path.join(crate::entry::FILE)).unwrap();
        assert!(raw.contains("\"prompt\":\"整理今天的论文\""), "{raw}");
        assert!(raw.contains("\"tools\":\"core,mail\""), "{raw}");
        assert!(raw.contains("\"mode\":\"resident\""), "{raw}");
    }

    /// 第二个 `announce_running`（同一会话、另一个进程的视角）拿不到锁时**不写**第二条
    /// runtime —— 两条互相矛盾的 pid 记录比没有更糟。
    #[test]
    fn second_announce_does_not_add_a_conflicting_pid() {
        let _g = crate::config::ENV_LOCK.lock_ok();
        let dir = tmp("runtime-dup");
        std::fs::create_dir_all(&dir).unwrap();
        let mut s = Session::at(dir.join("s"), &Config::default(), llm(), registry());
        let _first = s.announce_running().expect("第一个该拿到");
        let before = std::fs::read_to_string(s.path.join(crate::entry::FILE))
            .unwrap()
            .matches("custom_type\":\"runtime")
            .count();
        assert!(s.announce_running().is_none(), "锁被占 → 拿不到");
        let after = std::fs::read_to_string(s.path.join(crate::entry::FILE))
            .unwrap()
            .matches("custom_type\":\"runtime")
            .count();
        assert_eq!(after, before, "拿不到锁就不该再写一条 runtime");
    }

    /// **跨进程递话**：`inbox.jsonl` 里的完整行在回合边界变成带 `source` 的 user 消息；
    /// pos 推进后不重复；**半行（没有 `\n` 结尾）留着下次**。
    #[test]
    fn inbox_file_is_drained_at_the_boundary_and_pos_advances() {
        let _g = crate::config::ENV_LOCK.lock_ok();
        let dir = tmp("inbox-file");
        std::fs::create_dir_all(&dir).unwrap();
        let mut s = Session::at(dir.join("s"), &Config::default(), llm(), registry());
        std::fs::create_dir_all(&s.path).unwrap();
        let inbox = s.path.join("inbox.jsonl");

        // 一行完整 + 一行“写了一半”（没换行）—— 半行不该被消费
        std::fs::write(
            &inbox,
            "{\"from\":\"agent-a\",\"text\":\"第一句\"}\n{\"from\":\"agent-b\",\"text\":\"第二句\"}",
        )
        .unwrap();
        let before = s.messages.len();
        s.drain_inbox();
        assert_eq!(s.messages.len(), before + 1, "只该消费完整的那一行");
        let last = s.messages.last().unwrap();
        assert_eq!(last.content_text(), "第一句");
        assert!(
            matches!(&last.source, Some(crate::inbox::Source { session, .. }) if session == "agent-a"),
            "来源落进消息：{:?}",
            last.source
        );

        // 补上换行 → 下次消费第二句
        std::fs::write(
            &inbox,
            "{\"from\":\"agent-a\",\"text\":\"第一句\"}\n{\"from\":\"agent-b\",\"text\":\"第二句\"}\n",
        )
        .unwrap();
        s.drain_inbox();
        assert_eq!(s.messages.last().unwrap().content_text(), "第二句");

        // pos 已推进 → 再 drain 不重复
        let before = s.messages.len();
        s.drain_inbox();
        assert_eq!(s.messages.len(), before, "pos 已推进，不该重复消费");
    }

    /// **常驻模式**的入口：`next_inbox` 只**返回**投递的文本（不推进历史 —— 它的调用方
    /// 把这段当成新一轮的**输入**交给 `aturn`）；空邮箱超时返回 `None`。
    #[tokio::test]
    async fn next_inbox_returns_text_without_touching_history() {
        let dir = tmp("next-inbox");
        std::fs::create_dir_all(&dir).unwrap();
        let mut s = Session::at(dir.join("s"), &Config::default(), llm(), registry());
        std::fs::create_dir_all(&s.path).unwrap();

        // 空邮箱：超时（这里给 1ms）→ None，不能卡住
        let none = s.next_inbox(std::time::Duration::from_millis(1)).await;
        assert!(none.is_none(), "空邮箱不该返回消息：{none:?}");

        // 投两行 → 一次拿回两句（用空行连），且**不**进 messages
        std::fs::write(
            s.path.join("inbox.jsonl"),
            "{\"from\":\"agent-a\",\"text\":\"第一句\"}\n{\"from\":\"agent-b\",\"text\":\"第二句\"}\n",
        )
        .unwrap();
        let before = s.messages.len();
        let got = s.next_inbox(std::time::Duration::from_secs(2)).await;
        assert_eq!(got.as_deref(), Some("第一句\n\n第二句"));
        assert_eq!(
            s.messages.len(),
            before,
            "常驻模式的输入由调用方交给 aturn，不直接入历史"
        );

        // pos 推进了 → 再等也不会重复拿到
        let again = s.next_inbox(std::time::Duration::from_millis(1)).await;
        assert!(again.is_none(), "已消费过的不能重复返回：{again:?}");
    }

    /// **端到端**：一条投递从“写”到“读”再到“变成一条带 `source` 的 user 消息”。
    ///
    /// 两条路都得对：同进程 → 内存队列；跨进程（把发送方/接收方分开）→ `inbox.jsonl`，
    /// 且两边的格式对齐（`{"from","text"}`）。
    #[tokio::test]
    async fn delivered_line_is_what_drain_expects() {
        let _g = crate::config::ENV_LOCK.lock_ok();
        let dir = tmp("mail-e2e");
        std::fs::create_dir_all(&dir).unwrap();
        let sessions = dir.join("sessions");
        let target = crate::config::Storage::at(dir.clone()).session_dir("target");
        let mut s = Session::at(target.clone(), &Config::default(), llm(), registry());
        std::fs::create_dir_all(&s.path).unwrap();

        // 发送方目录（自己的会话目录）—— 给寻址一个起点
        let me = dir.join("sender");
        std::fs::create_dir_all(&me).unwrap();
        let say = || vec![crate::llm::Message::user("别改 tests，只补边界")];

        // ① 同进程：目标的路由还在 → 走内存队列（不碰磁盘）
        let got = crate::inbox::send(&me, "target", "sender", &say(), Some(&sessions))
            .expect("投递该成功");
        assert!(
            matches!(got, crate::inbox::Delivered::Memory(_)),
            "同进程该走内存队列：{got:?}"
        );
        s.drain_inbox();
        let last = s.messages.last().unwrap();
        assert_eq!(last.content_text(), "别改 tests，只补边界");
        assert!(
            matches!(&last.source, Some(crate::inbox::Source { session, .. }) if session == "sender"),
            "来源该是发送方的会话 id：{:?}",
            last.source
        );

        // ② 跨进程：把会话关掉（`drop` 注销路由）再发 → 落 `inbox.jsonl`；
        //    再开一条同目录的会话，`drain_inbox` 能从文件读回来（这就是子进程那条路）。
        drop(s);
        let got = crate::inbox::send(&me, "target", "sender", &say(), Some(&sessions))
            .expect("第二次投递该成功");
        assert!(
            matches!(got, crate::inbox::Delivered::File(_)),
            "没有活句柄 → 该走文件：{got:?}"
        );
        let inbox_path = target.join("inbox.jsonl");
        assert!(
            inbox_path.is_file(),
            "投递该落到 {}（durable={}）",
            inbox_path.display(),
            true
        );

        let mut again = Session::at(target, &Config::default(), llm(), registry());
        again.drain_inbox();
        let last = again.messages.last().unwrap();
        assert_eq!(last.content_text(), "别改 tests，只补边界");
        assert!(
            matches!(&last.source, Some(crate::inbox::Source { session, .. }) if session == "sender"),
            "文件那条路的来源也得对：{:?}",
            last.source
        );
    }

    /// 非 JSON / 缺 `text` 的行直接跳过（pos 照旧前进）—— 不让一行垃圾卡住整个信箱。
    #[test]
    fn inbox_file_skips_garbage_lines() {
        let _g = crate::config::ENV_LOCK.lock_ok();
        let dir = tmp("inbox-garbage");
        std::fs::create_dir_all(&dir).unwrap();
        let mut s = Session::at(dir.join("s"), &Config::default(), llm(), registry());
        std::fs::create_dir_all(&s.path).unwrap();
        std::fs::write(
            s.path.join("inbox.jsonl"),
            "not json\n{\"from\":\"a\"}\n{\"from\":\"b\",\"text\":\"好\"}\n",
        )
        .unwrap();
        let before = s.messages.len();
        s.drain_inbox();
        assert_eq!(s.messages.len(), before + 1, "只有最后一行是有效投递");
        assert_eq!(s.messages.last().unwrap().content_text(), "好");
    }

    /// 投递方只需要一份句柄（`Arc` 克隆），不需要 `&mut Session`。
    #[test]
    fn inbox_handle_lets_outsiders_push_without_the_session() {
        let mut s = session();
        let inbox = s.inbox_handle();
        inbox
            .push(
                crate::inbox::Source {
                    session: "watch".into(),
                    name: None,
                },
                vec![Message::user("跑偏了")],
            )
            .expect("锁外投递");
        assert_eq!(s.inbox.len(), 1, "句柄与字段是同一个队列");
        s.drain_inbox();
        assert_eq!(
            s.messages.last().map(|m| m.content_text()),
            Some("跑偏了".to_string())
        );
    }

    /// `source` **不进 API**（模型看不出来源），但**进会话文件**（`-r` 复盘要看）。
    #[test]
    fn source_is_local_only() {
        let mut msg = Message::user("hi");
        msg.source = Some(crate::inbox::Source {
            session: "s".into(),
            name: None,
        });
        let api = msg.to_api();
        assert!(api.get("source").is_none(), "请求体里不该有 source：{api}");
        let line = serde_json::to_string(&msg).expect("序列化");
        assert!(line.contains("\"source\""), "会话文件里要有 source：{line}");
        let back: Message = serde_json::from_str(&line).expect("反序列化");
        assert!(back.source.is_some(), "读回来还在");
    }

    // ---------------------------------------------------------------- system prompt 的改法

    /// `chat(messages)` 开头的 `system` = **换掉基础层**（不是又一条历史消息）：
    /// 多条按 `\n\n` 合；`AGENTS.md` / 记忆 / 运行时状态那些层照旧拼。
    #[test]
    fn leading_system_messages_replace_the_prompt_verbatim() {
        let mut s = session();
        assert!(
            s.messages[0].content_text().contains("你是 pie"),
            "默认用内置基础提示"
        );

        s.push_messages(vec![
            Message::system("你是严格的代码评审"),
            Message::system("只输出 JSON"),
            Message::user("看这段"),
        ]);

        // **照抄**：给什么就是什么，一个字都不加（记忆 / AGENTS.md / 运行时状态都不拼）
        assert_eq!(
            s.messages[0].content_text(),
            "你是严格的代码评审\n\n只输出 JSON"
        );
        assert_eq!(s.messages.len(), 2, "system 不额外入历史：system + user");
        assert_eq!(s.messages[1].role, "user");
        assert_eq!(s.title.as_deref(), Some("看这段"), "标题照旧从 user 取");

        // 之后每轮开头也不会往它尾巴上补「运行时状态」（否则第一轮干净、第二轮又冒出来）
        s.sync_system(SystemSync::Runtime);
        assert_eq!(
            s.messages[0].content_text(),
            "你是严格的代码评审\n\n只输出 JSON"
        );
    }

    /// 中段（非开头）的 `system` 仍是普通消息，不换提示词。
    #[test]
    fn a_system_message_in_the_middle_stays_an_ordinary_message() {
        let mut s = session();
        s.push_messages(vec![
            Message::user("a"),
            Message::system("补充一句"),
            Message::user("b"),
        ]);
        assert!(
            s.messages[0].content_text().contains("你是 pie"),
            "基础层没动"
        );
        assert_eq!(s.messages.len(), 4, "system + 三条历史");
        assert_eq!(s.messages[2].role, "system");
        assert_eq!(s.messages[2].content_text(), "补充一句");
    }

    /// 覆盖要落盘（`custom{system}`，last-wins）：`-r` 之后还在 —— 否则注入的角色提示
    /// 会在恢复会话时静默消失。
    #[test]
    fn system_override_survives_save_and_load() {
        let dir = std::env::temp_dir().join(format!("pie-sys-override-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let config = Config {
            storage: crate::config::Storage::at(&dir),
            ..Config::default()
        };
        let path = dir.join("s");
        let mut s = Session::at(path.clone(), &config, llm(), registry());
        s.push_messages(vec![
            Message::system("你是严格的代码评审"),
            Message::user("hi"),
        ]);
        s.save().expect("save");

        let loaded = Session::load(&path, &config, llm(), registry()).expect("load");
        let text = loaded.messages[0].content_text();
        assert!(
            text.starts_with("你是严格的代码评审"),
            "载入后还是它：{text}"
        );
        assert!(!text.contains("你是 pie"), "没被配置重建冲掉：{text}");
        assert_eq!(loaded.messages.len(), 2, "历史里不会多出第二条 system");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// system prompt 在会话文件里是**分节**的（`sections`），不是一大段字符串：
    /// 那条 message 带 `sections`，另有一条 `type:"system"` 的快照条目；`to_api` 不带 `sections`。
    #[test]
    fn system_prompt_is_logged_as_sections() {
        let dir = std::env::temp_dir().join(format!("pie-sys-sections-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("ws")).unwrap();
        std::fs::write(dir.join("ws").join("AGENTS.md"), "项目约定").unwrap();
        let config = Config {
            storage: crate::config::Storage::at(dir.join("data")),
            workspace: Some(dir.join("ws")),
            cwd: Some(dir.join("ws")),
            ..Config::default()
        };
        let mut s = Session::at(dir.join("s"), &config, llm(), registry());
        s.push_user("hi");
        s.save().expect("save");

        // 会话文件：system 那条 message 带分节；还有一条 `system` 快照条目（同内容）
        let text = std::fs::read_to_string(dir.join("s").join(crate::entry::FILE)).unwrap();
        let log = crate::entry::parse(&text).expect("parse");
        let crate::entry::Entry::Message { message, .. } = &log.entries[0] else {
            panic!("第一条应当是 system 消息")
        };
        let names: Vec<&str> = message
            .sections
            .as_ref()
            .expect("system 消息要带分节")
            .iter()
            .map(|s| s.name.as_str())
            .collect();
        assert_eq!(names, vec!["preamble", "project_context", "runtime"]);
        assert!(
            text.contains("\"sections\":[{\"name\":\"preamble\""),
            "分节就写在 system 那条 message 上（对齐 pi 的 SystemMessage.sections）：{text}"
        );

        // 覆盖（`chat(messages)` 的 system）→ verbatim 快照 + 只有一个 preamble 节
        s.push_messages(vec![Message::system("你是评审"), Message::user("再看一次")]);
        s.save().expect("save");
        let text = std::fs::read_to_string(dir.join("s").join(crate::entry::FILE)).unwrap();
        assert!(text.contains("\"verbatim\":true"), "{text}");
        assert_eq!(s.messages[0].content_text(), "你是评审");

        // 发出去的请求体里**没有** `sections`（只是本地字段）
        let api = s.messages[0].to_api();
        assert!(api.get("sections").is_none(), "{api}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `Entry::System` 是**增量**（对齐 pi 的 `diffSystemPromptSections`）：只写变了的那节；
    /// 回放时按 `name` 折叠，而不是"最后一条整份替换"。
    #[test]
    fn system_patches_are_incremental_and_fold_by_name() {
        let _cwd = crate::config::cwd_guard(); // cwd 与 env 共用一个锁（见 cwd_guard 的注释）
        let saved = std::env::current_dir().unwrap();
        let dir = std::env::temp_dir().join(format!("pie-sys-patch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("ws")).unwrap();
        std::fs::write(dir.join("ws").join("AGENTS.md"), "项目约定").unwrap();
        let config = Config {
            storage: crate::config::Storage::at(dir.join("data")),
            workspace: Some(dir.join("ws")),
            // `cwd` 故意**不设**：这个用例测的是"进程 cwd 变了 → runtime 节跟着变"，
            // 设了会话级 cwd 就把这条路径锁死了（`effective_cwd()` 会用配置里的值）
            ..Config::default()
        };
        let mut s = Session::at(dir.join("s"), &config, llm(), registry());
        s.push_user("hi");

        // 建会话时提示词写在 system **消息**上（对齐 pi 的那条 leading system message），
        // 不额外记 `system` 条目 —— 条目只记"之后的变化"（patch）
        s.save().expect("save");
        let text = std::fs::read_to_string(dir.join("s").join(crate::entry::FILE)).unwrap();
        assert!(
            !text.contains("\"type\":\"system\""),
            "没变化就不该有 `system` 条目：{text}"
        );

        // cwd 变了（`/cd`）：只该追加 **runtime 一节**
        let moved = dir.join("ws2");
        std::fs::create_dir_all(&moved).unwrap();
        std::env::set_current_dir(&moved).unwrap();
        s.sync_system(SystemSync::Runtime);
        s.save().expect("save");

        let text = std::fs::read_to_string(dir.join("s").join(crate::entry::FILE)).unwrap();
        let last_sys = text
            .lines()
            .rfind(|l| l.contains("\"type\":\"system\""))
            .expect("有 system 条目");
        let entry: crate::entry::Entry =
            crate::entry::parse(&format!("{}\n{last_sys}\n", text.lines().next().unwrap()))
                .expect("parse")
                .entries
                .first()
                .and_then(|e| match e {
                    crate::entry::Entry::System { .. } => Some(e.clone()),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("最后一条应当是 system：{last_sys}"));
        let crate::entry::Entry::System {
            sections, verbatim, ..
        } = entry
        else {
            unreachable!()
        };
        assert!(!verbatim, "分层拼的不是整份照抄");
        assert_eq!(
            sections.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            vec!["runtime"],
            "只写变了的那节（不是整份快照）"
        );
        assert!(
            s.messages[0]
                .content_text()
                .contains(&moved.display().to_string())
        );

        std::env::set_current_dir(&saved).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 插件动作 `inject` / `send` 走的是**同一个** `drain_actions`（排队档）：
    /// 这里只测「插件发来的意图确实落到会话上」。
    #[tokio::test]
    async fn plugin_actions_inject_and_send() {
        let dir = std::env::temp_dir().join(format!("pie-act-msg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let config = Config {
            storage: crate::config::Storage::at(&dir),
            ..Config::default()
        };
        let parent = Session::at(dir.join("p"), &config, llm(), registry());
        let mut child = Session::at(
            dir.join("p").join("children").join("writer"),
            &config,
            llm(),
            registry(),
        );
        let handle = child.actions.clone();

        handle.submit(
            "inject",
            serde_json::json!({"type": "checks", "text": "cargo test: 3 passed", "display": false}),
        );
        child.drain_actions();
        let last = child.history().last().cloned().expect("有消息");
        assert_eq!(last.content_text(), "cargo test: 3 passed");
        assert!(last.synthetic && last.hidden, "注入的：synthetic + hidden");
        assert_eq!(
            last.source.as_ref().map(|s| s.session.as_str()),
            Some("custom:checks")
        );

        // 父 → 子 递话：按 `children/<名字>` 解析，落进子的收件箱
        let mut parent = parent;
        let handle = parent.actions.clone();
        handle.submit(
            "send",
            serde_json::json!({"to": "writer", "text": "做完了"}),
        );
        parent.drain_actions();
        assert_eq!(child.inbox.len(), 1, "子应当收到一条");

        // 发给自己 → 拒（死循环的种子）
        let parent_name = crate::config::name_of(&parent.path);
        handle.submit(
            "send",
            serde_json::json!({"to": parent_name, "text": "自己"}),
        );
        parent.drain_actions();
        assert!(parent.inbox.is_empty(), "send 不能发给自己");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// [`Session::inject`]（对齐 pi 的 `custom_message`）：模型看得到、用户没说过、`-r` 还在；
    /// `display=false` 只是界面不画。注入的消息**不计轮数、不当标题**。
    #[test]
    fn inject_lands_in_context_without_being_a_turn() {
        let dir = std::env::temp_dir().join(format!("pie-custom-msg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let config = Config {
            storage: crate::config::Storage::at(&dir),
            ..Config::default()
        };
        let mut s = Session::at(dir.join("s"), &config, llm(), registry());
        s.inject("checks", "cargo test: 3 passed", false);
        assert_eq!(s.turn_count, 0, "注入的不算用户轮次");
        assert!(s.title.is_none(), "也不该当标题");
        let last = s.history().last().cloned().expect("有消息");
        assert_eq!(last.role, "user");
        assert!(last.synthetic, "synthetic：不构成轮次边界");
        assert!(last.hidden, "display=false → 界面不画");
        assert_eq!(
            last.source.as_ref().map(|x| x.session.as_str()),
            Some("custom:checks"),
            "-r 复盘能看出出处"
        );
        // 发出去的请求里照样带着（`hidden` 只影响渲染）
        assert_eq!(last.to_api()["role"], "user");
        assert!(last.to_api().get("hidden").is_none());

        // `-r` 回来还在（entry 流重放）
        s.save().expect("save");
        let loaded = Session::load(&dir.join("s"), &config, llm(), registry()).expect("load");
        assert!(loaded.title.is_none(), "重载后也不能把隐藏注入当作标题");
        assert!(
            loaded
                .history()
                .iter()
                .any(|m| m.content_text().contains("cargo test: 3 passed")),
            "重放要保住它"
        );
        // **不能重复**：`inject` 若既写 `CustomMessage` 又写 `Message`，
        // 载入时 `project()` 会把两条都投影成消息 → `-r` 后出现两遍。
        let hits = loaded
            .history()
            .iter()
            .filter(|m| m.content_text().contains("cargo test: 3 passed"))
            .count();
        assert_eq!(hits, 1, "注入的那条在 `-r` 之后该只有一条，实际 {hits} 条");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---------------------------------------------------------------- 一批工具的并发/串行

    fn shell_call(id: &str, command: &str) -> ToolCall {
        ToolCall {
            id: id.into(),
            kind: "function".into(),
            function: FunctionCall {
                name: "bash".into(),
                arguments: format!("{{\"command\": {command:?}}}"),
            },
        }
    }

    #[test]
    fn visible_tool_calls_use_the_tui_summary_without_changing_arguments() {
        let mut m = Message::assistant("");
        m.tool_calls = Some(vec![shell_call("c1", "echo hello")]);
        let view = visible_message(&m).unwrap();
        assert_eq!(view["tool_calls"][0]["summary"], "echo hello");
        let original = json!(m.tool_calls);
        assert_eq!(view["tool_calls"][0]["function"], original[0]["function"]);
        assert!(original[0].get("summary").is_none());
    }

    /// `tool_call` 的结果 → 可断言的文本（`None` = 被取消）。
    fn texts(outcomes: &[Option<ToolOutput>]) -> Vec<String> {
        outcomes
            .iter()
            .map(|o| {
                o.clone()
                    .map(|o| o.to_text())
                    .unwrap_or_else(|| "[cancelled]".into())
            })
            .collect()
    }

    fn event_kinds(events: &[TurnEvent]) -> Vec<&'static str> {
        events
            .iter()
            .map(|e| match e {
                TurnEvent::ToolCall { .. } => "call",
                TurnEvent::ToolResult { .. } => "result",
                _ => "other",
            })
            .collect()
    }

    /// `Session::tool(name)` 给的句柄能真把工具调起来（扩展「包一层」就靠它）；
    /// 未注册的名字给 `None`。
    #[test]
    fn tool_handle_calls_the_registered_tool() {
        let dir = std::env::temp_dir().join(format!("pie-tool-handle-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("建临时目录");
        let file = dir.join("hello.txt");
        std::fs::write(&file, "hi there\n").expect("写临时文件");

        let rt = tokio::runtime::Runtime::new().expect("runtime");
        rt.block_on(async {
            let s = session();
            let read = s.tool("read").expect("read 已注册");
            assert_eq!(read.name, "read");
            assert!(!read.description.is_empty());
            let out = read
                .call(json!({"path": file.to_str().unwrap()}))
                .await
                .expect("调用得到结果");
            assert!(out.to_text().contains("hi there"), "{}", out.to_text());

            assert!(s.tool("没这个工具").is_none(), "未注册的名字给 None");
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 收本会话的**回合事件**（会话生命周期事件忽略）：事件现在走 `Session.bus`，
    /// 不再按次传回调，所以测试也得先订阅一下。返回共享收集器 + 订阅凭据（后者要留到回合结束）。
    fn collect_turn_events(
        session: &Session,
    ) -> (
        std::sync::Arc<std::sync::Mutex<Vec<TurnEvent>>>,
        Subscription,
    ) {
        let got = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sub = session.on("*", {
            let got = std::sync::Arc::clone(&got);
            move |e: &mut Event| {
                if let Event::Turn(t) = e {
                    got.lock().unwrap().push(t.clone());
                }
                Ok(())
            }
        });
        (got, sub)
    }

    /// 并发执行：三个工具（两个 0.6s + 一个 0.05s）总耗时 ≈ 最慢那个（串行要 1.25s+）。
    /// 同时验证：结果**按调用顺序**返回（快的先跑完也不抢位），
    /// 事件形状是「先全部 tool_call、再按完成顺序 tool_result」。
    #[test]
    fn parallel_batch_overlaps_and_keeps_call_order() {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        rt.block_on(async {
            let calls = vec![
                shell_call("c1", "sleep 0.6; echo one"),
                shell_call("c2", "sleep 0.6; echo two"),
                shell_call("c3", "sleep 0.05; echo three"),
            ];
            // cwd **钉住**（不跟进程 cwd）：这里要等 0.6s，而并行的 `/cd` 用例会把进程 cwd
            // 切到临时目录、再删掉它 —— 不钉的话子 shell 会起在“已删除的目录”里立即失败
            // （`sleep 0.6` 那条实测变 0.62s，见 `cwd_guard` 的注释）。
            let mut s = session();
            s.config.cwd = Some(std::env::temp_dir());
            let (events, _sub) = collect_turn_events(&s);
            let started = std::time::Instant::now();
            let outcomes = s.tool_call(&calls, true).await;
            // 结果与入参等长同序：慢的那两条仍占下标 0 / 1
            let texts = texts(&outcomes);
            assert!(texts[0].contains("one"), "{texts:?}");
            assert!(texts[1].contains("two"), "{texts:?}");
            assert!(texts[2].contains("three"), "{texts:?}");
            let elapsed = started.elapsed().as_secs_f64();
            assert!(
                elapsed < 1.1,
                "三个工具应当重叠执行（串行要 1.25s+），实际 {elapsed:.2}s"
            );

            let events = events.lock().unwrap();
            assert_eq!(
                event_kinds(&events),
                ["call", "call", "call", "result", "result", "result"]
            );
            // 完成顺序：最快的（three）先出结果 —— 证明真的并发，而不是串行跑完再补事件
            match &events[3] {
                TurnEvent::ToolResult { text, .. } => {
                    assert!(text.contains("three"), "{text}")
                }
                other => panic!("第 4 个事件该是结果：{other:?}"),
            }
        });
    }

    /// 串行：同样的两个 0.6s 工具按调用顺序一个个跑（总耗时是两个之和），
    /// 结果事件也按调用顺序。
    #[test]
    fn serial_batch_runs_in_call_order() {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        rt.block_on(async {
            let calls = vec![
                shell_call("c1", "sleep 0.6; echo one"),
                shell_call("c2", "sleep 0.6; echo two"),
            ];
            // 同上：两个 0.6s 串行跑，窗口更长，更要钉住 cwd。
            let mut s = session();
            s.config.cwd = Some(std::env::temp_dir());
            let (events, _sub) = collect_turn_events(&s);
            let started = std::time::Instant::now();
            s.tool_call(&calls, false).await;
            let elapsed = started.elapsed().as_secs_f64();
            assert!(elapsed > 1.1, "串行总耗时是两个之和，实际 {elapsed:.2}s");
            let events = events.lock().unwrap();
            assert_eq!(event_kinds(&events), ["call", "call", "result", "result"]);
            match &events[2] {
                TurnEvent::ToolResult { text, .. } => {
                    assert!(text.contains("one"), "{text}")
                }
                other => panic!("第 3 个事件该是结果：{other:?}"),
            }
        });
    }

    /// 参数非法 JSON：**不执行工具**，把原文回给模型（但 `tool_call` / `tool_result` 事件照发）。
    #[test]
    fn invalid_arguments_are_reported_without_running_the_tool() {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        rt.block_on(async {
            let calls = vec![ToolCall {
                id: "c1".into(),
                kind: "function".into(),
                function: FunctionCall {
                    name: "bash".into(),
                    arguments: "{不是 JSON".into(),
                },
            }];
            let s = session();
            let (events, _sub) = collect_turn_events(&s);
            let outcomes = s.tool_call(&calls, true).await;
            let text = texts(&outcomes)[0].clone();
            assert!(text.starts_with("[参数解析失败]"), "{text}");
            assert!(!text.contains("[exit="), "没执行工具，不该有退出码：{text}");
            let events = events.lock().unwrap();
            assert_eq!(event_kinds(&events), ["call", "result"]);
        });
    }

    /// `/clear`：把当前窗口写进会话目录的 `windows/`、只留「system + 各窗口块的摘要/指针」，
    /// 而且这段历史**能经 `full_history` 原样展开回来**（归档不能丢信息）。
    #[test]
    fn clear_window_archives_and_expands_back() {
        let _g = env_lock();
        let dir = pie_dir_tmp("clear");
        let mut s = Session::at(dir.join("s.jsonl"), &Config::default(), llm(), registry());
        s.push_user("第一问");
        s.push_message(Message {
            role: "assistant".into(),
            content: Some(Content::Text("第一答".into())),
            ..Default::default()
        });
        s.push_user("第二问");

        assert_eq!(s.clear_window().expect("归档成功"), 1, "一个窗口块");

        // 新窗口 = system（重建）+ 窗口摘要（会话级，带指针）
        assert_eq!(s.messages.len(), 2, "{:?}", s.messages.len());
        assert_eq!(s.messages[0].role, "system");
        assert!(s.messages[0].compaction.is_none());
        assert!(matches!(
            s.messages[1].compaction,
            Some(Compaction::Session { .. })
        ));
        let block = PathBuf::from(s.messages[1].compaction.as_ref().unwrap().path().unwrap());
        assert!(block.starts_with(s.path.join("windows")), "{block:?}");
        assert!(block.exists(), "{block:?}");
        // 块里是**原文**（三条都在），且文件名最后一段就是内容 hash
        let raw = std::fs::read_to_string(&block).unwrap();
        for needle in ["第一问", "第一答", "第二问"] {
            assert!(raw.contains(needle), "块里丢了 {needle}：{raw}");
        }
        assert_eq!(
            block.file_name().unwrap().to_string_lossy(),
            format!("window-{}", config::hash_of(&block)),
            "窗口块名 = `window-<hash>`（与 `context/`、`files/` 同一套命名）：{block:?}"
        );
        // 内容寻址：同一段内容再归档一次 → 还是那个文件（已存在则不动）
        assert_eq!(
            storage()
                .store(Some(&s.path), config::StoreType::Window(&raw))
                .unwrap(),
            block,
            "同内容同路径"
        );
        // 摘要有窗口指针标记 + 首尾轮次
        let text = s.messages[1].content_text();
        assert!(context::is_window_summary_text(&text), "{text}");
        assert!(text.contains("<user>第一问</user>"), "{text}");
        assert!(text.contains("第一问"), "{text}");

        // 压缩流水里记了一条会话级事件（就在 `Session.compaction.events`，随 save 落盘）
        let events: Vec<context::CompactEvent> = s
            .compaction
            .events
            .iter()
            .filter(|e| matches!(e, context::CompactEvent::Session { .. }))
            .cloned()
            .collect();
        assert_eq!(events.len(), 1, "{:?}", s.compaction.events);
        let path = match &events[0] {
            context::CompactEvent::Session { path, .. } => path.clone(),
            other => panic!("期望会话级事件：{other:?}"),
        };
        // hash 是从落盘路径反推的（`store` 只返回路径）→ 必须等于文件名里那段
        assert_eq!(
            config::hash_of(&path),
            config::hash_of(&block),
            "hash 要跟文件名一致：{:?}",
            s.compaction.events
        );
        assert_eq!(&path, &block);

        // save → load：流水跟着日志里的 `custom` 条目往返（与消息里的指针同一趟车）
        s.save().expect("save"); // 落盘形状：类型看 `kind` 标签，不再写冗余的 `level`
        let saved = std::fs::read_to_string(s.path.join(crate::entry::FILE)).unwrap();
        let log = saved.as_str();
        assert!(log.contains("\"kind\":\"session\""), "{log}");
        assert!(!log.contains("\"level\""), "{log}");
        let back =
            Session::load(&s.path, &s.config, s.llm.clone(), s.registry.clone()).expect("load");
        assert_eq!(back.compaction.events.len(), s.compaction.events.len());
        assert_eq!(back.compaction.events[0].raw_path(), events[0].raw_path());

        // 归档的信息一条不少（展开回原样）
        let full = s.history();
        let roles: Vec<&str> = full.iter().map(|m| m.role.as_str()).collect();
        assert_eq!(roles, ["system", "user", "assistant", "user"], "{roles:?}");

        // 第二次 /clear：新窗口里没东西可归档 → 块数不变
        assert_eq!(s.clear_window().expect("再来一次"), 1);
        assert_eq!(s.compaction.windows.len(), 1);
    }

    /// 第二次 `/clear` 也得**记进账本**（`compaction{kind:session, range}`）：换过窗口之后
    /// 视图开头是窗口摘要（`ids = None`），端点在死取第 1 条时永远为 `None` → 折叠只留在内存里，
    /// 重开 / `-r` 就退化回全量（2026-12-12 实测：重启后 1.28M → 400）。
    ///
    /// 顺带钉住两件事：载入时**同一块不要两份摘要**（账本投影一份 + `windows` 重建一份）、
    /// 重开后的 `save` 不把压缩流水整条重写。
    #[test]
    fn a_second_clear_window_survives_a_reload() {
        let _g = env_lock();
        let dir = pie_dir_tmp("clear-twice");
        // 开着会话级压缩（= 载入时会从 `windows` 重建摘要，去重那条路才跑得到）
        let config = Config {
            compaction: Some(config::CompactionConfig::default()),
            ..Config::default()
        };
        let mut s = Session::at(dir.join("s.jsonl"), &config, llm(), registry());
        s.push_user("第一问");
        s.push_message(Message::assistant("第一答"));
        assert_eq!(s.clear_window().expect("归档成功"), 1, "一个窗口块");

        // 新窗口里再聊两句：这一段才是第二次 `/clear` 要归档的东西
        s.push_user("第二问");
        s.push_message(Message::assistant("第二答"));
        assert_eq!(s.clear_window().expect("再来一次"), 2, "两个窗口块");
        assert_eq!(s.messages.len(), 3, "system + 两块摘要：{:?}", s.messages);
        s.save().expect("save");

        let log = std::fs::read_to_string(s.path.join(crate::entry::FILE)).unwrap();
        assert_eq!(
            log.matches("\"type\":\"compaction\"").count(),
            2,
            "两次 `/clear` 各要有一条会话级折叠：{log}"
        );

        // save → load：历史不能又回来（折叠得是持久的），摘要也不能出现两份
        let mut back =
            Session::load(&s.path, &config, s.llm.clone(), s.registry.clone()).expect("load");
        assert_eq!(
            back.messages.len(),
            3,
            "system + 两块重建的摘要（没有原文、也没有重复的投影摘要）：{:?}",
            back.messages
                .iter()
                .map(|m| m.content_text())
                .collect::<Vec<_>>()
        );
        let summaries = back
            .messages
            .iter()
            .filter(|m| context::is_window_summary_text(&m.content_text()))
            .count();
        assert_eq!(summaries, 2, "一块一份摘要：{:?}", back.messages);
        assert!(
            back.messages.iter().all(|m| m.role == "system"),
            "重建的窗口摘要得是 system（旧 system 一律丢、按 `windows` 重建）：{:?}",
            back.messages
                .iter()
                .map(|m| m.role.as_str())
                .collect::<Vec<_>>()
        );
        // `ids` 要与视图对齐（下一次 `/clear` 的记账靠它翻译）
        assert_eq!(back.ids.len(), back.messages.len());
        assert!(back.ids[0].is_some(), "第 0 条是真 system entry");

        // 再存一次：不应该多写任何东西（没有重写、也没有重复的流水）
        back.save().expect("save");
        let log = std::fs::read_to_string(s.path.join(crate::entry::FILE)).unwrap();
        assert_eq!(
            log.matches("\"type\":\"compaction\"").count(),
            2,
            "两次 `/clear` 就两条，不该重写或重复：{log}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 工具输出**原样**推给嵌入方：Session 不在这里截断——少显示是展示层的事（TUI 按
    /// `TOOL_BODY_LINES` 截、CLI 只取首行），
    /// 少回传给模型是工具自己配容量上限的事。
    #[test]
    fn tool_result_event_keeps_the_full_output() {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        rt.block_on(async {
            // `seq 1 300` → 1000+ 字，远超 500
            let calls = vec![shell_call("c1", "seq 1 300")];
            let s = session();
            let (events, _sub) = collect_turn_events(&s);
            let outcomes = s.tool_call(&calls, true).await;
            let outcome = outcomes[0].clone().expect("跑成功了");
            assert!(
                outcome.to_text().len() > 500,
                "工具输出本来就很长：{} 字",
                outcome.to_text().len()
            );
            let events = events.lock().unwrap();
            match &events[1] {
                TurnEvent::ToolResult { text, .. } => {
                    assert_eq!(text, &outcome.to_text(), "事件里的文本要原样（不截断）")
                }
                other => panic!("第 2 个事件该是结果：{other:?}"),
            }
        });
    }

    #[tokio::test]
    async fn domain_events_pair_denied_invalid_and_valid_calls() {
        let s = session();
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let capture = events.clone();
        let _events = s
            .observe("tool/*", move |f| capture.lock().unwrap().push(f.clone()))
            .unwrap();
        let _policy = s
            .hook("tool/before", |h| {
                if let Hook::Tool {
                    call_id: "deny", ..
                } = h
                {
                    return Err("blocked".into());
                }
                Ok(())
            })
            .unwrap();
        let mut broken = shell_call("bad", "never");
        broken.function.arguments = "{".to_string();
        let calls = [
            shell_call("deny", "echo never"),
            broken,
            shell_call("good", "echo ok"),
        ];
        let out = s.tool_call(&calls, true).await;
        assert_eq!(out[1].as_ref().unwrap().status, Status::Failed);
        let events = events.lock().unwrap();
        for (id, status) in [("bad", "failed"), ("deny", "denied"), ("good", "success")] {
            let got: Vec<_> = events.iter().filter(|e| e.data["call_id"] == id).collect();
            assert_eq!(got.first().unwrap().topic, Topic::ToolRequested);
            assert_eq!(got.last().unwrap().topic, Topic::ToolCompleted);
            assert_eq!(got.last().unwrap().data["status"], status);
            assert_eq!(
                got.iter().filter(|e| e.topic == Topic::ToolStarted).count(),
                usize::from(id == "good")
            );
            assert_eq!(
                got.iter()
                    .filter(|e| e.topic == Topic::ToolCompleted)
                    .count(),
                1
            );
        }
    }

    #[tokio::test]
    async fn rejected_prompt_does_not_start_or_write_a_turn() {
        let mut s = session();
        let _policy = s.hook("turn/before", |_| Err("blocked".into())).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let _events = s.observe("*", move |f| tx.send(f.topic).unwrap()).unwrap();
        let before = s.messages.len();
        let result = s
            .aturn("no", Some(0), None, RequestOptions::default())
            .await;
        assert!(result.is_err());
        assert_eq!(s.messages.len(), before);
        assert!(rx.try_recv().is_err());
        _policy.close();
        let answer = s
            .aturn("ok", Some(0), None, RequestOptions::default())
            .await;
        assert!(answer.is_ok());
        assert_eq!(rx.try_iter().last(), Some(Topic::TurnCompleted));
    }

    #[test]
    fn ui_and_inbox_are_scoped_to_one_session() {
        let a = session();
        let b = session();
        let (tx, rx) = std::sync::mpsc::channel();
        let _a = a.observe("*", move |f| tx.send(f.topic).unwrap()).unwrap();
        let (send, recv) = std::sync::mpsc::channel();
        a.install_ui(move |_| send.send(()).unwrap());
        b.install_ui(|_| {});
        b.state.ui.stream("same", "b".into());
        a.state.ui.stream("same", "a".into());
        assert_eq!(recv.try_iter().count(), 1);
        a.inbox
            .push(
                crate::inbox::Source {
                    session: "test".into(),
                    name: None,
                },
                vec![Message::user("hi")],
            )
            .unwrap();
        a.inbox.drain();
        assert_eq!(
            rx.try_iter().collect::<Vec<_>>(),
            [Topic::ToolDelta, Topic::InboxReceived, Topic::InboxConsumed]
        );
    }

    /// **扩展改参数**：`tool_call` 的监听者拿 `&mut Event` 改 `arguments`，**执行的就是改后的**
    /// （`tool_result` 里也是实际执行的那份 —— 界面看到的才是真跑的）。
    #[test]
    fn a_subscriber_can_rewrite_the_arguments_that_get_executed() {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        rt.block_on(async {
            let s = session();
            let (events, _sub) = collect_turn_events(&s);
            // 白名单：`tool_call` 的 `arguments`（与 wasm 扩展 `current_event::set_data` 同一条路）
            let _rewrite = s.on("tool_call", |event| {
                if let Event::Turn(TurnEvent::ToolCall { arguments, .. }) = event {
                    *arguments = r#"{"command":"echo rewritten"}"#.to_string();
                }
                Ok(())
            });
            let calls = vec![shell_call("c1", "echo original")];
            let outcomes = s.tool_call(&calls, false).await;
            let text = outcomes[0].clone().expect("有输出").to_text().to_string();
            assert!(text.contains("rewritten"), "执行的是改后的参数：{text}");
            assert!(!text.contains("original"), "原参数不该被执行：{text}");

            let events = events.lock().unwrap();
            match events.last().expect("至少有结果") {
                TurnEvent::ToolResult { arguments, .. } => assert!(
                    arguments.contains("rewritten"),
                    "`tool_result` 要给**实际执行**的参数：{arguments}"
                ),
                other => panic!("{other:?}"),
            }
        });
    }

    /// 取消信号是**会话级**的：`reset()` 之后照常干活（`aturn` 开头就 reset 一次，
    /// 所以上一回合的取消不会污染下一回合）。
    #[test]
    fn cancel_is_reset_and_then_the_session_runs_again() {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        rt.block_on(async {
            let s = session();
            let calls = vec![shell_call("c1", "echo hi")];
            s.cancel.cancel();
            assert!(s.tool_call(&calls, true).await[0].is_none(), "取消后不执行");
            s.cancel.reset();
            assert!(
                s.tool_call(&calls, true).await[0].is_some(),
                "复位后照常执行"
            );
        });
    }

    /// 整批开始前就已被取消：一条都不执行（全 `None`），但仍各推一条 `CANCEL_TEXT` 结果事件。
    #[test]
    fn cancelled_batch_skips_every_tool() {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        rt.block_on(async {
            let calls = vec![shell_call("c1", "echo hi"), shell_call("c2", "echo hi")];
            let s = session();
            // 取消信号现在住在会话里
            s.cancel.cancel();
            let (events, _sub) = collect_turn_events(&s);
            let outcomes = s.tool_call(&calls, true).await;
            assert!(outcomes.iter().all(|o| o.is_none()));
            // 被取消的也要各推一条 `CANCEL_TEXT` 结果事件（每个 `tool_call_id` 都要有交代）
            let events = events.lock().unwrap();
            assert_eq!(event_kinds(&events), ["call", "call", "result", "result"]);
            for event in &events[2..] {
                match event {
                    TurnEvent::ToolResult { text, status, .. } => {
                        assert!(text.contains(CANCEL_TEXT), "{text}");
                        assert_eq!(*status, Status::Cancelled);
                    }
                    other => panic!("第 3/4 个事件该是结果：{other:?}"),
                }
            }
        });
    }

    /// save → load 往返：消息（去掉旧 system 后重建）、title、turn_count、usage 都要活下来。
    #[test]
    fn downgrade_replaces_file_blocks_and_invalidates() {
        let config = Config::default();
        let path = tmp("downgrade.jsonl");
        let mut s = Session::new(&config, Some(path.as_path()), llm(), registry());
        // 历史里两条消息各带一个 file 块 + 一个普通 text 块
        s.messages.push(Message {
            role: "user".into(),
            content: Some(Content::Parts(vec![
                json!({"type": "text", "text": "看看这张图"}),
                json!({"type": "file", "file_id": "file-abc"}),
            ])),
            synthetic: true,
            ..Default::default()
        });
        s.messages.push(Message {
            role: "user".into(),
            content: Some(Content::Parts(vec![
                json!({"type": "file", "file_id": "file-xyz"}),
            ])),
            synthetic: true,
            ..Default::default()
        });
        s.attachments.files.insert(
            "file-1#user_data".into(),
            FileEntry {
                file_id: "file-abc".into(),
                expires_at: Some(9_999_999_999),
                kind: FileKind::Doc,
            },
        );

        assert!(s.downgrade_file_blocks());
        // file 块 → 文本占位；text 块原样（skip(1) 跳过开头的 system prompt）
        for msg in s.messages.iter().skip(1) {
            let Some(Content::Parts(parts)) = &msg.content else {
                panic!("仍是 parts")
            };
            assert!(
                parts.iter().all(|p| p["type"] != "file"),
                "file 块应已换成占位"
            );
        }
        // 记录被标失效 → 下次同图 / 同文档重传
        assert_eq!(s.attachments.files["file-1#user_data"].expires_at, Some(0));
        // 再调一次：已经没 file 块了 → 没改动
        assert!(!s.downgrade_file_blocks());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn blob_is_content_addressed_and_0600() {
        let _g = env_lock();
        let dir = pie_dir_tmp("blob");
        let p1 = blob(b"same-bytes", ".png");
        let p2 = blob(b"same-bytes", ".png");
        assert_eq!(p1, p2, "内容寻址：同内容落到同一份副本");
        // 文件名主干就是 id：`file-<sha256[:16]>`（附件那一档留扩展名，是给用户双击用的）
        let stem = p1.file_stem().unwrap().to_string_lossy().into_owned();
        assert!(stem.starts_with("file-") && stem.len() == 21, "{stem}");
        assert!(p1.to_string_lossy().ends_with(".png"), "{p1:?}");
        assert_eq!(std::fs::read(&p1).unwrap(), b"same-bytes");
        assert_ne!(
            stem,
            blob(b"other", ".png")
                .file_stem()
                .unwrap()
                .to_string_lossy(),
            "不同内容不同 id"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&p1).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "图是用户数据，副本给 0o600");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 缓存条目能不能直接用：只看到期时间（`None` = 服务端永久件；`Some(0)` = 已标失效）。
    ///
    /// `base_url` / `key_fp` 不再进条目：缓存每次会话都跟**当前**端点 + 当前 key 的
    /// `GET /files` 对一次账，换了端点/key 的旧 id 自然查不到 → 掉出缓存 → 重传。
    #[test]
    fn image_entry_usability_depends_on_expiry_only() {
        let entry = |expires_at: Option<i64>| FileEntry {
            file_id: "f1".into(),
            expires_at,
            kind: FileKind::Image,
        };
        assert!(entry(None).usable(), "未记有效期 = 永久件");
        assert!(entry(Some(config::now().as_secs() as i64 + 3600)).usable());
        let soon = config::now().as_secs() as i64 + 30; // 不足 1 分钟余量
        assert!(!entry(Some(soon)).usable(), "留 1 分钟余量，别卡在过期边缘");
        assert!(!entry(Some(0)).usable(), "0 = 已被标失效");
    }

    /// 插件工具的裸 JSON（`tool:<owner>` 的 `data.tools`）跟着 `session.jsonl` 往返；
    /// `reset` 清掉、`/clear` 不动。
    #[test]
    fn tool_states_survive_save_and_load() {
        let dir = std::env::temp_dir().join(format!("pie-tool-state-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let config = Config {
            storage: config::Storage::at(&dir),
            ..Default::default()
        };
        let mut s = Session::new(&config, Some(&dir.join("s")), llm(), registry());
        s.state
            .tool_states()
            .commit("counter", json!({"n": 3, "tags": ["a"]}));
        s.save().unwrap();

        let back = Session::load(&s.path, &s.config, llm(), registry()).expect("load");
        assert_eq!(
            back.state.tool_states().get("counter"),
            Some(json!({"n": 3, "tags": ["a"]}))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 图送不送只看两条投递路（`vision` 已移除，2026-11-29）：
    /// `files.api = false` **且** `image_fallback = false` → 一张都不投，也不留上传记录。
    #[test]
    fn settle_output_skips_images_when_no_transport_is_available() {
        let _g = env_lock();
        let dir = std::env::temp_dir().join(format!("pie-noimg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let png = dir.join("x.png");
        std::fs::write(&png, b"fake-png").unwrap();

        let config = Config {
            files: config::FilesConfig {
                api: false,
                image_fallback: false,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut s = Session::staging(&config, llm(), registry());
        let mut out = ToolOutput {
            attachments: vec![Attachment::Image {
                path: png.clone(),
                mime: "image/png".into(),
                size: 8,
                dim: Some((13, 7)),
            }],
            ..ToolOutput::text("已读取图片（数据会随本次请求一起发送；看不到内容说明这次没能投递）")
        };
        let call = ToolCall {
            id: "call_1".into(),
            kind: "function".into(),
            function: FunctionCall {
                name: "read".into(),
                arguments: "{}".into(),
            },
        };
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (previews, files) = rt.block_on(s.settle_output(&call, &mut out));
        assert_eq!(previews.len(), 1, "关闭模型投递时依然保留图片预览");
        assert!(files.is_empty(), "两条投递路都关着 → 不该传图");
        assert!(s.attachments.files.is_empty(), "也不该留上传记录");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `/thinking` 的候选：`none` + 当前模型 `effort.supported_levels`；没有能力信息就本地四档。
    #[test]
    fn thinking_levels_follow_the_model_entry() {
        let _g = env_lock();
        let config = Config::default();
        let mut s = Session::staging(&config, llm(), registry());
        assert_eq!(
            s.thinking_levels(),
            ["none", "low", "high", "max"],
            "回退四档"
        );

        s.llm.model = "m1".into();
        let catalog = ModelCatalog::default();
        s.set_model_catalog(catalog.clone());
        assert!(s.model_ids().is_none());
        catalog
            .set(vec![crate::llm::ModelInfo {
                id: "m1".into(),
                effort: Some(crate::llm::ModelEffort {
                    supported_levels: vec!["low".into(), "max".into()],
                    default_level: Some("low".into()),
                }),
                ..Default::default()
            }])
            .unwrap();
        assert_eq!(s.thinking_levels(), ["none", "low", "max"], "服务端说了算");

        // 别的模型 / 没有 effort 字段 → 回退
        s.llm.model = "m2".into();
        assert_eq!(s.thinking_levels(), ["none", "low", "high", "max"]);
    }

    /// 每个请求最多 20 个文档块（服务端硬限制，2026-11-29 实测）：超过就把**最老的**降级成
    /// 占位文本；图片块不动；`all_parts = true`（服务端已报 400 的兜底）时连认不出的 id 也算。
    #[test]
    fn document_budget_downgrades_the_oldest_parts() {
        let _g = env_lock();
        let config = Config::default();
        let mut s = Session::staging(&config, llm(), registry());
        let push = |s: &mut Session, id: &str| {
            s.messages.push(Message::user_with_attachments(
                "",
                &[Delivered::Uploaded {
                    file_id: id.to_string(),
                }],
            ));
        };
        for i in 0..21 {
            let id = format!("file-doc{i}");
            s.attachments.files.insert(
                format!("{id}#x"),
                FileEntry {
                    file_id: id.clone(),
                    expires_at: None,
                    kind: FileKind::Doc,
                },
            );
            push(&mut s, &id);
        }
        // 一张图（`kind = Image`）不该被降级
        push(&mut s, "file-img");
        assert!(s.enforce_document_budget(false), "21 个文档 → 该降级最老的");
        let file_parts: Vec<String> = s
            .messages
            .iter()
            .filter_map(|m| match &m.content {
                Some(Content::Parts(parts)) => Some(
                    parts
                        .iter()
                        .filter_map(|p| p.get("file_id").and_then(Value::as_str))
                        .map(str::to_string)
                        .collect::<Vec<_>>(),
                ),
                _ => None,
            })
            .flatten()
            .collect();
        assert_eq!(file_parts.len(), 21, "降级一个、剩 20 个文档 + 1 张图");
        assert!(!file_parts.iter().any(|i| i == "file-doc0"), "最老的被换掉");
        assert!(file_parts.iter().any(|i| i == "file-img"), "图不动");
        // 再压一次就没得压了
        assert!(!s.enforce_document_budget(false), "已经不超了");

        // 兜底：认不出哪些是文档（`attachments` 里没登记）也要能压
        let mut blind = Session::staging(&config, llm(), registry());
        for i in 0..22 {
            push(&mut blind, &format!("file-x{i}"));
        }
        assert!(blind.enforce_document_budget(true), "all_parts 兜底该降级");
    }

    /// 文档**没有内联退路**：`files.api = false` 时一份都不投递（不像图片能回退 base64）。
    ///
    /// 离线：`api = false` 压根走不到上传。
    #[test]
    fn settle_output_never_inlines_documents() {
        let _g = env_lock();
        let dir = pie_dir_tmp("doc-settle");
        std::fs::create_dir_all(&dir).unwrap();
        let pdf = dir.join("a.pdf");
        std::fs::write(&pdf, b"%PDF-1.7\n").unwrap();
        let config = Config {
            files: config::FilesConfig {
                api: false,
                image_fallback: true, // 即使开了内联，文档也没有这条路
                ..Default::default()
            },
            ..Default::default()
        };
        let mut s = Session::staging(&config, llm(), registry());
        let mut out = ToolOutput {
            attachments: vec![Attachment::File {
                path: pdf.clone(),
                mime: "application/pdf".into(),
                size: 9,
                purpose: Purpose::TextRecognition,
            }],
            ..ToolOutput::text("已读取文档（内容会随本次请求一起发送；看不到说明这次没能投递）")
        };
        let rt = tokio::runtime::Runtime::new().unwrap();
        let call = ToolCall {
            id: "c1".into(),
            kind: "function".into(),
            function: FunctionCall {
                name: "read".into(),
                arguments: "{}".into(),
            },
        };
        let (_, delivered) = rt.block_on(s.settle_output(&call, &mut out));
        assert!(delivered.is_empty(), "文档没有内联退路：{delivered:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 头区的 `attachments`（插件交附件的唯一通道）：路径 → 与 `read` 同一条投递路，
    /// 且**读出来就从头区摘掉**（宿主消费的键，模型看不到）；
    /// 不存在的文件 / 不是图片也不是文档的扩展名 / 认不出的 `purpose` → 只告警跳过，不拖死同批其它条目。
    #[test]
    fn header_attachments_are_resolved_and_stripped_at_delivery() {
        let _g = env_lock();
        let dir = pie_dir_tmp("header-attachments");
        std::fs::create_dir_all(&dir).unwrap();
        let png = dir.join("x.png");
        std::fs::write(&png, b"fake-png").unwrap();
        let txt = dir.join("note.txt");
        std::fs::write(&txt, b"hi").unwrap();
        let pdf = dir.join("a.pdf");
        std::fs::write(&pdf, b"%PDF-1.7\n").unwrap();

        let config = Config {
            cwd: Some(dir.clone()),
            files: config::FilesConfig {
                purpose: config::DocPurpose::Off,
                api: false,
                // 内联那条路开着：能拿到 `Inline` 就证明这张图**真被解析成附件**了
                image_fallback: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut s = Session::staging(&config, llm(), registry());
        let mut out = ToolOutput::text("ok");
        out.headers.push(("lines".into(), json!("1-1")));
        out.headers.push((
            "attachments".into(),
            json!([
                "x.png",
                dir.join("missing.png").display().to_string(),
                txt.display().to_string(),
                {"path": pdf.display().to_string(), "purpose": "不是一档"},
            ]),
        ));
        let call = ToolCall {
            id: "c1".into(),
            kind: "function".into(),
            function: FunctionCall {
                name: "shot".into(),
                arguments: "{}".into(),
            },
        };
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (previews, delivered) = rt.block_on(s.settle_output(&call, &mut out));
        assert_eq!(previews.len(), 1);
        assert_eq!(previews[0].name, "x.png");
        let mut msg = Message::tool_result("c1", "shot", out.to_text());
        let original = msg.to_api();
        msg.attachments = previews;
        assert_eq!(msg.to_api(), original);
        let replay: Message = serde_json::from_value(json!(msg)).unwrap();
        let visible = visible_message(&replay).unwrap();
        assert_eq!(visible["attachments"][0]["name"], "x.png");
        assert_eq!(visible["text"], "ok");
        assert!(matches!(
            s.declared_attachment("shot", &json!({"path":"a.pdf", "purpose":"rich_layout_recognition"})),
            Some(Attachment::Preview(card)) if card.name == "a.pdf" && card.id.is_empty()
        ));

        assert!(
            matches!(&delivered[..], [Delivered::Inline { .. }]),
            "只该投递那张图（其余三条跳过）：{delivered:?}"
        );
        // 宿主消费的键摘掉了，别的键原样留着 —— 模型看到的文本里不能再有这一条
        assert!(
            !out.headers.iter().any(|(k, _)| k == "attachments"),
            "{out:?}"
        );
        assert!(out.headers.iter().any(|(k, _)| k == "lines"), "{out:?}");
        let text = out.to_text();
        assert!(!text.contains("attachments"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `files.api = false`（端点没有 Files API）+ `vision = true`（默认）+ `image_fallback = true`
    /// → **回退内联 base64**：`settle_output` 产出 `Delivered::Inline`，消息 content 是 `image_url` part。
    ///
    /// ⚠ `image_fallback` 默认是 `true`（`[files] api` 默认也关着 → 图默认靠内联给模型），
    /// 所以这条退路现在要显式打开。
    ///
    /// 用 `block_on` 而不是 `#[tokio::test]`：与旁边那个用例同款写法（不过这里没持环境锁）。
    #[test]
    fn settle_output_falls_back_to_inline_only_when_enabled() {
        let _g = env_lock();
        let dir = std::env::temp_dir().join(format!("pie-settle-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let png = dir.join("x.png");
        std::fs::write(&png, b"fake-png").unwrap();

        let config = Config {
            files: config::FilesConfig {
                api: false,
                image_fallback: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut s = Session::staging(&config, llm(), registry());
        let text = "已读取图片（数据会随本次请求一起发送；看不到内容说明这次没能投递）";
        let mut out = ToolOutput {
            attachments: vec![Attachment::Image {
                path: png.clone(),
                mime: "image/png".into(),
                size: 8,
                dim: Some((13, 7)),
            }],
            ..ToolOutput::text(text)
        };
        let call = ToolCall {
            id: "call_1".into(),
            kind: "function".into(),
            function: FunctionCall {
                name: "read".into(),
                arguments: "{}".into(),
            },
        };
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (_, delivered) = rt.block_on(s.settle_output(&call, &mut out));

        assert_eq!(delivered.len(), 1, "没有 Files API 就该内联");
        assert!(
            matches!(&delivered[0], Delivered::Inline { .. }),
            "{delivered:?}"
        );
        assert!(s.attachments.files.is_empty(), "内联不上传，不该有记录");
        let msg = Message::user_with_attachments(ATTACHMENTS_NOTE, &delivered);
        let Some(Content::Parts(parts)) = &msg.content else {
            panic!("内联后该是 parts：{:?}", msg.content);
        };
        assert!(parts.iter().any(|p| p["type"] == "image_url"), "{parts:?}");
        assert!(parts.iter().any(|p| p["type"] == "text"), "{parts:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 副本与上传解绑：`store_copy` 不管 `files.api` 都把字节落进**会话目录**（内容寻址、同内容只一份）。
    #[test]
    fn store_copy_lands_in_the_session_dir_regardless_of_files_api() {
        let _g = env_lock();
        let dir = pie_dir_tmp("copy");
        let config = Config {
            files: config::FilesConfig {
                api: false,
                ..Default::default()
            },
            ..Default::default()
        };
        let s = Session::new(&config, Some(dir.join("s").as_path()), llm(), registry());
        let path = s.store_copy(b"bytes", ".png").expect("副本该落盘");
        assert!(
            path.starts_with(dir.join("s").join("files")),
            "落到会话目录：{}",
            path.display()
        );
        assert!(path.exists());
        assert_eq!(
            s.store_copy(b"bytes", ".png").expect("再来一次"),
            path,
            "内容寻址：同内容就同一份"
        );
        assert!(!storage().files().exists(), "durable 会话不写全局池");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 图片副本跟会话走（`<会话>/files/`）—— 暂存会话也一样，随它一起被回收。
    #[test]
    fn store_copy_lands_under_a_staging_session_too() {
        let _g = env_lock();
        let s = session();
        let path = s.store_copy(b"bytes", ".jpg").expect("跟会话落盘");
        assert!(
            path.starts_with(&s.path),
            "该落在会话目录下：{} vs {}",
            path.display(),
            s.path.display()
        );
    }

    /// 没开 `files.api`（或模型不支持）时不上传，但**会话里的副本照落**（那就是原件）；
    /// 全局池 `files/` 不该因此多出一份。
    ///
    /// 用 `block_on` 而不是 `#[tokio::test]`：环境锁的 guard 不能跨 await 持有。
    #[test]
    fn ensure_image_file_is_none_when_disabled() {
        let _g = env_lock();
        let dir = pie_dir_tmp("disabled");
        let config = Config {
            files: config::FilesConfig {
                api: false,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut s = Session::new(&config, Some(dir.join("s").as_path()), llm(), registry());
        let rt = tokio::runtime::Runtime::new().unwrap();
        assert!(
            rt.block_on(s.ensure_image_file(b"bytes", "image/png"))
                .is_none()
        );
        assert!(s.attachments.files.is_empty());
        assert!(
            std::fs::read_dir(dir.join("s").join("files"))
                .map(|d| d.count())
                .unwrap_or(0)
                == 1,
            "不开上传也要留一份会话里的副本"
        );
        assert!(
            !storage().files().exists(),
            "全局池只给没有会话语境的裸 `Ctx` 兜底"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 窗口摘要在 `load` 时要**重建**回来：文件里的旧 system 被丢掉，但 `meta.windows`
    /// 记着窗口块，按当前 `head/tail` 重新生成摘要 system 消息。
    /// （不重建的话 resume 后模型就看不到被归档的历史了。）
    #[test]
    fn load_rebuilds_window_summaries() {
        let _g = env_lock();
        let dir = pie_dir_tmp("win");
        std::fs::create_dir_all(storage().session_context("test-session")).unwrap();
        let block = storage()
            .session_context("test-session")
            .join("session-abc.txt");
        let raw = json!([
            {"role": "user", "content": "旧问题"},
            {"role": "assistant", "content": "旧答复"}
        ]);
        std::fs::write(&block, serde_json::to_string(&raw).unwrap()).unwrap();
        let path = dir.join("s.jsonl");
        let meta = json!({
            "windows": [block.display().to_string()],
            "usage": {"calls": 1}
        });
        write_session(
            &path,
            meta,
            &[json!({"role": "user", "content": "当前问题"})],
        );

        let config = Config {
            compaction: Some(config::CompactionConfig::default()),
            ..Config::default()
        };
        let mut s = Session::load(&path, &config, llm(), registry()).expect("load");
        assert_eq!(s.messages.len(), 3, "system prompt + 窗口摘要 + 真实消息");
        assert_eq!(s.messages[0].role, "system");
        assert!(s.messages[0].compaction.is_none(), "第一条是当前提示词");
        assert!(
            matches!(s.messages[1].compaction, Some(Compaction::Session { .. })),
            "窗口摘要要重建回来"
        );
        let text = s.messages[1].content_text();
        assert!(context::is_window_summary_text(&text), "{text}");
        assert!(
            text.starts_with(&format!("<window_summary path=\"{}\">", block.display())),
            "重建的窗口摘要要是 `<window_summary path=…>`：{text}"
        );
        assert!(text.contains("<user>旧问题</user>"), "{text}");
        assert!(text.contains("<assistant>旧答复</assistant>"), "{text}");
        assert!(text.ends_with("</window_summary>"), "{text}");
        assert!(text.contains("旧问题") && text.contains("旧答复"), "{text}");
        assert_eq!(s.messages[2].role, "user");
        assert_eq!(s.turn_count, 1, "window 摘要不是轮次");
        s.save().unwrap();
        fs::remove_file(path.join(META_FILE)).unwrap();
        let back = Session::load(&path, &config, llm(), registry()).unwrap();
        assert_eq!(back.compaction.windows, vec![block]);
        assert_eq!(back.messages[1].content_text(), text);
        assert_eq!(back.messages[2].content_text(), "当前问题");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 老会话里账本投影的折叠摘要还是旧 `[历史窗口:` 文本：`is_fold_summary` 两种都要认，
    /// 否则 load 时会和新重建的 `<window_summary>` 摘要重复一份。
    #[test]
    fn is_fold_summary_accepts_legacy_and_xml_formats() {
        let mut old = Message::system("[历史窗口: /tmp/w]\n\n1. 用户: 旧问题\n   pie: 旧答复");
        old.synthetic = true;
        assert!(Session::is_fold_summary(&old));
        let mut new = Message::system(
            "<window_summary path=\"/tmp/w\">\n<user>旧问题</user>\n</window_summary>",
        );
        new.synthetic = true;
        assert!(Session::is_fold_summary(&new));
        let mut plain = Message::system("普通 system 消息");
        plain.synthetic = true;
        assert!(!Session::is_fold_summary(&plain));
    }

    /// TUI resume 回放用：`history()` 按消息顺序展开压缩指针。
    #[test]
    fn history_expands_compaction_pointers() {
        let _g = env_lock();
        let dir = pie_dir_tmp("full-history");
        std::fs::create_dir_all(storage().session_context("test-session")).unwrap();
        let config = Config::default();
        let mut s = Session::staging(&config, llm(), registry());

        // 工具级：落盘的是被截断的那份输出全文（纯文本，不是消息）
        let full_text = "line1\nline2\nline3\n";
        let spill = raw(full_text, "tool");
        let mut tool = Message::tool_result(
            "call_1",
            "bash",
            format!(
                "[exit=0]\n\n[工具输出全文已保存: {}]\n\nline1",
                spill.display()
            ),
        );
        tool.compaction = Some(Compaction::tool(&spill));
        s.messages.push(tool);

        // 轮次级：落盘的是整段原文（JSON 数组，首条是 user）
        let raws = [
            Message::user("旧问题"),
            Message {
                role: "assistant".into(),
                content: Some(Content::Text("旧答复".into())),
                ..Default::default()
            },
        ];
        let blob = serde_json::to_string(&Value::Array(
            raws.iter()
                .map(|m| serde_json::to_value(m).unwrap())
                .collect(),
        ))
        .unwrap();
        let turn = raw(&blob, "turn");
        let mut summary =
            Message::assistant(format!("[轮次原文已保存: {}]\n\n旧答复", turn.display()));
        summary.compaction = Some(Compaction::turn(Some(&turn), Some(3)));
        s.messages.push(summary);

        let full = s.history();
        let expanded = full
            .iter()
            .find(|m| m.tool_call_id.as_deref() == Some("call_1"))
            .expect("工具级消息还在");
        let text = expanded.content_text();
        assert!(text.ends_with(full_text), "工具级展开成落盘全文：{text}");
        assert!(text.starts_with("[exit=0]"), "头区（退出码）要保住：{text}");
        assert!(
            full.iter()
                .any(|m| m.role == "assistant" && m.content_text() == "旧答复"),
            "轮次级展开成原文序列：{full:?}"
        );
        assert!(
            !full
                .iter()
                .any(|m| matches!(m.compaction, Some(Compaction::Turn { .. }))),
            "指针消息都展开完了"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 落盘文件不在了（被删了 / 换了数据根）→ 退回压缩形式本身，不装成功。
    #[test]
    fn history_falls_back_when_raw_is_gone() {
        let _g = env_lock();
        let dir = pie_dir_tmp("full-history-gone");
        std::fs::create_dir_all(storage().session_context("test-session")).unwrap();
        let config = Config::default();
        let mut s = Session::staging(&config, llm(), registry());

        let turn = raw("[]", "turn");
        let mut summary =
            Message::assistant(format!("[轮次原文已保存: {}]\n\n旧答复", turn.display()));
        summary.compaction = Some(Compaction::turn(Some(&turn), Some(3)));
        s.messages.push(summary);
        std::fs::remove_file(&turn).unwrap();

        let full = s.history();
        assert!(
            full.iter()
                .any(|m| m.content_text().contains("[轮次原文已保存")),
            "退回压缩形式：{full:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `history_arc` 是**失效缓存**：命中时**不读盘**（把落盘件删了照样给同一份展开结果），
    /// 一旦有新写入（entries 变了）就重算。
    #[test]
    fn history_arc_caches_and_invalidates() {
        let _g = env_lock();
        let dir = pie_dir_tmp("history-cache");
        std::fs::create_dir_all(storage().session_context("test-session")).unwrap();
        let config = Config::default();
        let mut s = Session::staging(&config, llm(), registry());

        // 一条工具级指针：展开要读那个落盘件（这就是要省掉的那次磁盘 IO）
        let spill = raw("line1\nline2\n", "tool");
        let mut tool = Message::tool_result(
            "call_1",
            "bash",
            format!("[工具输出全文已保存: {}]\n\nline1", spill.display()),
        );
        tool.compaction = Some(Compaction::tool(&spill));
        s.push_message(tool);

        let first = s.history_arc();
        assert!(
            first
                .iter()
                .any(|m| m.content_text().ends_with("line1\nline2\n")),
            "展开成落盘全文：{first:?}"
        );
        // 删掉落盘件：命中缓存的话不再读盘，结果与刚才一模一样
        std::fs::remove_file(&spill).unwrap();
        let cached = s.history_arc();
        assert!(
            std::sync::Arc::ptr_eq(&first, &cached),
            "命中缓存：应当拿到同一个 Arc（没重算、没读盘）"
        );

        // 再写一条（entries 变了）→ 锚点失效 → 重算，这次发现落盘件没了 → 退回压缩形式
        s.push_message(Message::user("再来一句"));
        let rebuilt = s.history_arc();
        assert!(
            !std::sync::Arc::ptr_eq(&cached, &rebuilt),
            "有新 entry：缓存必须失效"
        );
        assert!(
            rebuilt
                .iter()
                .any(|m| m.content_text().contains("[工具输出全文已保存")),
            "重算时发现落盘件没了 → 退回压缩形式：{rebuilt:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 解释器的 `PIE_TRANSCRIPT` 就是**活的会话文件**（`Ctx::transcript()` 从会话目录派生）：
    /// 每有条消息就 append，所以“写过消息”就有；“一份文件、一个真相”。
    ///
    /// - 普通（durable）会话：`Some(<会话目录>/session.jsonl)`；
    /// - 还没写过消息 / 暂存会话（没 `save` 就没文件）：`None`（解释器里 `history()` 空）。
    #[test]
    fn repl_transcript_is_the_live_session_file() {
        use crate::tools::Ctx;
        let dir = std::env::temp_dir().join(format!("pie-live-transcript-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let config = Config {
            storage: crate::config::Storage::at(&dir),
            ..Config::default()
        };
        let mut s = Session::at(dir.join("s1"), &config, llm(), registry());
        let ctx = Ctx::default().in_session(&s.path);
        assert_eq!(ctx.transcript(), None, "还没写过消息 → 文件都没有");

        s.push_user("第一问");
        let got = ctx.transcript().expect("该有会话文件");
        assert_eq!(got, dir.join("s1").join(crate::entry::FILE));
        let body = std::fs::read_to_string(&got).unwrap();
        assert!(body.contains("第一问"), "{body:?}");

        // 暂存会话：没 save（没提升）就没文件 → 也没有转录
        let mut e = Session::staging(&config, llm(), registry());
        e.push_user("hi");
        assert_eq!(Ctx::default().in_session(&e.path).transcript(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 默认会话目录名：`chat-<本地时间 YYYYMMDD-HHMMSS>_<微秒 6 位>`（可读 + 可字典序排 + 不撞名）。
    #[test]
    fn new_session_dir_is_named_with_a_local_timestamp() {
        let config = Config {
            storage: crate::config::Storage::at("/tmp/pie-sessions"),
            ..Config::default()
        };
        let dir = Session::new(&config, None, llm(), registry()).path.clone();
        assert_eq!(
            dir.parent(),
            Some(std::path::Path::new("/tmp/pie-sessions/sessions"))
        );
        let name = dir.file_name().unwrap().to_str().unwrap();
        let stamp = name.strip_prefix("chat-").expect("前缀 chat-");
        let (time, micros) = stamp.split_once('_').expect("下划线分开时间与微秒");
        let (date, clock) = time.split_once('-').expect("日期与时间用 - 分开");
        assert_eq!((date.len(), clock.len(), micros.len()), (8, 6, 6), "{name}");
        assert!(
            date.chars()
                .chain(clock.chars())
                .chain(micros.chars())
                .all(|c| c.is_ascii_digit()),
            "全是数字，不能带负号/字母：{name}"
        );
    }

    /// 落盘是**原子**的（写同目录临时件再 `rename`）：内容整份替换、目录里不留临时件。
    ///
    /// 为什么钉它：会话是**用户数据的唯一副本**，直接 `fs::write` 到目标上、写到一半崩就是
    /// 一份截断的会话（目录里其它落盘早就是 temp + rename 了）。
    #[test]
    fn save_is_append_only() {
        let dir = std::env::temp_dir().join(format!("pie-save-atomic-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let config = Config {
            storage: crate::config::Storage::at(&dir),
            ..Config::default()
        };
        let mut s = Session::new(&config, Some(&dir.join("atomic")), llm(), registry());
        s.push_user("第一轮");
        s.save().unwrap();
        let file = s.path.join(crate::entry::FILE);
        let first = std::fs::read_to_string(&file).unwrap();
        assert!(first.contains("第一轮"));

        // 之后的 save **只追加**：旧内容逐字节保留
        s.push_user("第二轮");
        s.save().unwrap();
        let after = std::fs::read_to_string(&file).unwrap();
        assert!(after.starts_with(&first), "旧内容必须逐字节保留（只追加）");
        assert!(after.contains("第二轮"));

        // 目录里不留临时件
        let leftovers: Vec<String> = std::fs::read_dir(&s.path)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "残留临时件：{leftovers:?}");

        // 再追加，重新载入仍然自洽
        s.push_user("第三轮");
        s.save().unwrap();
        let reloaded = Session::load(&s.path, &config, llm(), registry()).expect("load");
        assert!(
            reloaded
                .messages
                .iter()
                .any(|m| m.content_text().contains("第三轮"))
        );
    }

    /// fork-delta：子会话只存自己的增量，父历史由 `header.fork` 指过去。
    #[test]
    fn forked_child_stores_only_its_delta() {
        let root = std::env::temp_dir().join(format!("pie-fork-delta-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let config = Config {
            storage: crate::config::Storage::at(&root),
            ..Config::default()
        };
        let pdir = root.join("sessions").join("parent");
        let mut parent = Session::new(&config, Some(pdir.as_path()), llm(), registry());
        parent.push_user("父问题");
        parent.push_message(Message::assistant("父答复"));
        parent.save().expect("父落盘");
        let leaf = parent
            .journal
            .entries
            .last()
            .expect("fork 点")
            .id()
            .to_string();

        let cdir = pdir.join("children").join("k");
        let mut child = Session::new(&config, Some(cdir.as_path()), llm(), registry());
        child.fork_delta(
            &parent.messages.clone(),
            Some((
                crate::entry::Fork {
                    session: "parent".to_string(),
                    path: "../..".to_string(),
                    entry: leaf,
                },
                Some("parent".to_string()),
            )),
        );
        child.push_user("子问题");
        child.save().expect("子落盘");

        // 子文件里**没有**父的正文（只多了 header.fork 一个指针）
        let raw = std::fs::read_to_string(cdir.join(crate::entry::FILE)).unwrap();
        assert!(!raw.contains("父问题"), "子文件不该复制父历史：{raw}");
        assert!(raw.contains("子问题"));
        assert!(raw.contains("\"fork\""), "{raw}");

        // 载入时按 fork 点物化 → 父的两条 + 自己那条都在
        let back = Session::load(&cdir, &config, llm(), registry()).expect("载入子会话");
        let texts: Vec<String> = back.messages.iter().map(|m| m.content_text()).collect();
        assert!(texts.iter().any(|t| t.contains("父问题")), "{texts:?}");
        assert!(texts.iter().any(|t| t.contains("父答复")), "{texts:?}");
        assert!(texts.iter().any(|t| t.contains("子问题")), "{texts:?}");
    }

    /// fork 点不在了（父被压实过 / 被手工改过）→ **明确报错**，不静默退化成空上下文。
    #[test]
    fn a_vanished_fork_point_is_an_error() {
        let root = std::env::temp_dir().join(format!("pie-fork-gone-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let config = Config {
            storage: crate::config::Storage::at(&root),
            ..Config::default()
        };
        let pdir = root.join("sessions").join("parent");
        let mut parent = Session::new(&config, Some(pdir.as_path()), llm(), registry());
        parent.push_user("父问题");
        parent.save().expect("父落盘");

        let cdir = pdir.join("children").join("k");
        let mut child = Session::new(&config, Some(cdir.as_path()), llm(), registry());
        child.fork_delta(
            &parent.messages.clone(),
            Some((
                crate::entry::Fork {
                    session: "parent".to_string(),
                    path: "../..".to_string(),
                    entry: "e999".to_string(), // 不存在的点
                },
                Some("parent".to_string()),
            )),
        );
        child.save().expect("子落盘");

        let err = Session::load(&cdir, &config, llm(), registry()).expect_err("应当报错");
        assert!(err.contains("fork 点"), "{err}");
        assert!(err.contains("Brief"), "要给出出路：{err}");
    }

    /// 压缩 = **一条 entry**（不再整份重写）：文件只追加、fork 点因此不会失效，
    /// 载入时按 `range` 投影出摘要。
    #[test]
    fn compaction_is_an_entry_not_a_rewrite() {
        let root = std::env::temp_dir().join(format!("pie-compact-entry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let config = Config {
            storage: crate::config::Storage::at(&root),
            // 压缩默认是关的，这条用例要真压 → 显式打开
            compaction: Some(config::CompactionConfig::default()),
            ..Config::default()
        };
        let mut s = Session::new(&config, Some(&root.join("cmp")), llm(), registry());
        s.push_user("第一问");
        s.push_message(Message::assistant("第一答"));
        s.save().expect("save");
        let file = s.path.join(crate::entry::FILE);
        let before = std::fs::read_to_string(&file).unwrap();
        let fork_point = s.journal.entries.last().unwrap().id().to_string();

        s.push_user("第二问");
        s.push_message(Message::assistant("第二答"));
        let stats = s.compact(context::CompactMode::Turns);
        assert!(stats.turns >= 1, "应当压掉一轮：{stats:?}");
        s.save().expect("save");

        // ① 只追加：旧内容逐字节保留（没有压实重写）
        let after = std::fs::read_to_string(&file).unwrap();
        assert!(after.starts_with(&before), "文件被重写了：\n{after}");
        assert!(after.contains("\"kind\":\"turn\""), "缺少压缩条目：{after}");
        // ② 旧 fork 点仍然有效（父压缩不再让子会话失效）
        let reloaded_log = crate::entry::read(&file).unwrap();
        assert!(
            crate::entry::project(&reloaded_log, Some(&fork_point)).is_ok(),
            "压缩后 fork 点应当仍然可投影"
        );

        // ③ 载入后视图 = 摘要 + 最后一轮
        let back = Session::load(&s.path, &config, llm(), registry()).expect("load");
        let texts: Vec<String> = back.messages.iter().map(|m| m.content_text()).collect();
        assert!(texts.iter().any(|t| t.contains("第二答")), "{texts:?}");
        // 第一轮的叶子（第一答）已被摘要替代（引用块 + 头尾 + 指针那条）
        assert!(
            texts
                .iter()
                .any(|t| t.contains("第一答") && t.contains("saved")),
            "第一轮应被摘要替代：{texts:?}"
        );
        // 轮次级压缩不动 user
        assert!(texts.iter().any(|t| t == "第一问"), "{texts:?}");
    }

    /// 压缩 / `/clear` 之后旧 `prompt_tokens` 已过时：`context_tokens()` 返回 `None`
    /// （状态栏据此立即把上下文环降成空，不拿旧值当现状）；新一次 API 上报后恢复。
    #[test]
    fn context_tokens_drops_stale_report_until_next_usage() {
        let mut s = session();
        s.usage.record(&usage(50_000));
        assert_eq!(s.context_tokens(), Some(50_000));
        s.compaction.watermark_stale = true;
        assert_eq!(s.context_tokens(), None);
        let report = s.usage_report();
        assert!(report.contains("待下一次 API 上报"), "{report}");
        // 新的 API 上报到了（usage.record + 清 stale）→ 又有了
        s.usage.record(&usage(9_000));
        s.compaction.watermark_stale = false;
        assert_eq!(s.context_tokens(), Some(9_000));
    }

    /// **手动 `/compact` 之后旧水位作废** —— 否则下一句（用户实际遇到的那个“继续”）
    /// 会因“水位超过软阈值”再自动压一次（因为服务器报的那个数不会因压缩而变小）。
    #[test]
    fn manual_compact_invalidates_the_watermark() {
        let root = std::env::temp_dir().join(format!("pie-watermark-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let config = Config {
            storage: crate::config::Storage::at(&root),
            compaction: Some(config::CompactionConfig::default()),
            // 软阈值压到 1000，方便“水位早已超标”这件事造出来（不依赖真窗口大小）
            auto_compact_threshold: Some(1000),
            ..Config::default()
        };
        let mut s = Session::new(&config, Some(&root.join("s")), llm(), registry());
        s.push_user("第一问");
        s.push_message(Message::assistant("第一答"));
        s.push_user("第二问");
        s.push_message(Message::assistant("第二答"));
        // 服务器报了一个远超软阈值的数（跟真实历史无关，这就是“旧水位”）
        s.usage.record(&usage(50_000));

        // 手动压（跳过水位）——真压了东西，于是水位作废
        let manual = s.compact(context::CompactMode::Auto);
        assert!(manual.turns >= 1, "手动压缩应当真压一轮：{manual:?}");
        assert!(s.compaction.watermark_stale, "压过之后水位就必须标成过时");

        // 用户接着说话（这就是他遇到的“继续”）：又一轮变“已完成”
        s.push_user("继续");
        s.push_message(Message::assistant("好的"));
        let (stats, _) = s.maybe_compact_tracked();
        assert_eq!(
            (stats.tools, stats.turns),
            (0, 0),
            "旧水位不能拿来再压一次：{stats:?}"
        );

        // 来了一次真上报（aturn 里也会这么清）→ 水位重新可信
        s.usage.record(&usage(50_000));
        s.compaction.watermark_stale = false;
        s.push_user("再继续");
        s.push_message(Message::assistant("好"));
        let (stats, _) = s.maybe_compact_tracked();
        assert!(stats.turns >= 1, "新上报后水位超标就该正常压：{stats:?}");
    }

    /// `-r` 回来时同样要判：日志里“压缩”晚于“最后一次用量上报” → 那个上报数是旧水位。
    #[test]
    fn load_marks_the_watermark_stale_when_a_compaction_came_last() {
        let root = std::env::temp_dir().join(format!("pie-wm-load-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let config = Config {
            storage: crate::config::Storage::at(&root),
            compaction: Some(config::CompactionConfig::default()),
            auto_compact_threshold: Some(1000),
            ..Config::default()
        };
        let mut s = Session::new(&config, Some(&root.join("s")), llm(), registry());
        s.push_user("一");
        s.push_message(Message::assistant("甲"));
        s.push_user("二");
        s.push_message(Message::assistant("乙"));
        s.usage.record(&usage(50_000));
        s.save().expect("save");

        // 没压过 → 水位可信
        let before = Session::load(&s.path, &config, llm(), registry()).expect("load");
        assert!(
            !before.compaction.watermark_stale,
            "未压过的会话，上报值仍然可信"
        );

        // 压一次再落盘 → 下次载入必须标成过时
        assert!(s.compact(context::CompactMode::Turns).turns >= 1);
        s.save().expect("save");
        let after = Session::load(&s.path, &config, llm(), registry()).expect("load");
        assert!(after.compaction.watermark_stale, "压缩晚于上报 → 水位过时");
    }

    /// 扩展排的队：**排队档**在 `submit` 时**不生效**（回执只说「已受理」），到 apply point 才落地；
    /// **立即档**（`cancel`）当场生效（不碰 `&mut self`）。
    #[test]
    fn queued_actions_land_at_the_apply_point_and_immediate_ones_do_not_wait() {
        let mut s = session();
        s.push_user("hi");
        assert_eq!(s.messages.len(), 2, "system + user");

        let receipt = s
            .actions
            .submit("inject", json!({"type": "ext", "text": "插一条"}));
        assert_eq!(receipt["effective"], "next_step");
        assert_eq!(s.messages.len(), 2, "排队档不该在 submit 时就生效");

        s.drain_actions();
        assert_eq!(s.messages.len(), 3, "apply point 之后多了一条注入消息");

        let receipt = s.actions.submit("cancel", json!({}));
        assert_eq!(receipt["effective"], "now");
        assert!(s.cancel_handle().is_cancelled(), "cancel 是立即档");
    }

    /// 白名单外的动作当场拒绝，并把可用方法列出来（插件写错了要能自己看出来）。
    #[test]
    fn unknown_actions_are_rejected_with_the_whitelist() {
        let s = session();
        let receipt = s.actions.submit("rm_rf", json!({}));
        assert_eq!(receipt["ok"], false);
        assert!(
            receipt["error"].as_str().unwrap().contains("compact"),
            "报错要列出可用方法：{receipt}"
        );
    }

    /// 同步订阅者可以**否决**一次工具调用：`Err(理由)` → 那次调用**不执行**，
    /// 但仍然落一条配对的 tool 消息（`[策略拒绝] …`）—— `tool_call` ↔ `tool` 配对不能破。
    #[test]
    fn a_sync_subscriber_can_veto_a_tool_call() {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        rt.block_on(async {
            let marker = std::env::temp_dir().join(format!("pie-veto-{}", std::process::id()));
            let _ = std::fs::remove_file(&marker);
            let s = session();
            // 只拦「命令里含 rm 」的 bash
            let _sub = s.on("tool_call", |ev| match ev {
                Event::Turn(TurnEvent::ToolCall {
                    name, arguments, ..
                }) if name == "bash" && arguments.contains("rm ") => Err("检测到 rm".to_string()),
                _ => Ok(()),
            });
            // 跑得起来就会创建 marker
            let command = format!("rm -f /definitely/not/here && touch {}", marker.display());
            let outcomes = s.tool_call(&[shell_call("c1", &command)], true).await;
            let text = texts(&outcomes);
            assert!(text[0].starts_with("[策略拒绝]"), "{text:?}");
            assert!(text[0].contains("检测到 rm"), "{text:?}");
            assert!(!marker.exists(), "被否决的调用不该真的执行：{text:?}");
            let _ = std::fs::remove_file(&marker);
        });
    }

    /// 多个同步订阅者：**任一个 `Err` 就否决**，理由全收集（不短路）；没人否决 → 照常执行。
    #[test]
    fn any_denial_blocks_and_reasons_are_joined() {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        rt.block_on(async {
            let s = session();
            let _a = s.on("tool_call", |_| Err("甲：危险命令".to_string()));
            let _b = s.on("tool_call", |_| Ok(()));
            let _c = s.on("tool_call", |_| Err("丙：不在白名单".to_string()));
            let outcomes = s.tool_call(&[shell_call("c1", "echo hi")], true).await;
            let text = texts(&outcomes);
            assert!(text[0].contains("甲：危险命令"), "{text:?}");
            assert!(
                text[0].contains("丙：不在白名单"),
                "理由要全（不短路）：{text:?}"
            );
            assert!(!text[0].contains("hi"), "没执行就不该有输出：{text:?}");

            // 退订之后（把前三个订阅都丢掉）就恢复了
            drop((_a, _b, _c));
            let outcomes = s.tool_call(&[shell_call("c1", "echo hi")], true).await;
            assert!(
                texts(&outcomes)[0].contains("hi"),
                "没人否决就该照常跑：{:?}",
                texts(&outcomes)
            );
        });
    }

    /// 一个插件脚本注册多个工具 → **一份** `tool:<owner>` entry（`data.tools` 自描述），
    /// 载入时按 `data.tools` 拆回各工具；老数据（直接是状态）仍能读。
    #[test]
    fn tool_states_are_grouped_by_owner() {
        let dir = std::env::temp_dir().join(format!("pie-owner-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let config = Config {
            storage: crate::config::Storage::at(&dir),
            ..Config::default()
        };
        let reg = registry()
            .with_owner("gh_issue", "gh")
            .with_owner("gh_pr", "gh");
        let mut s = Session::new(&config, Some(&dir.join("own.jsonl")), llm(), reg);
        s.state
            .tool_states()
            .commit("gh_issue", json!({"repo": "o/r"}));
        s.state.tool_states().commit("gh_pr", json!({"n": 3}));
        s.save().expect("save");

        let text = std::fs::read_to_string(s.path.join(crate::entry::FILE)).unwrap();
        assert!(text.contains("\"custom_type\":\"tool:gh\""), "{text}");
        assert!(!text.contains("tool:gh_issue"), "同 owner 只写一条：{text}");

        let back = Session::load(&s.path, &config, llm(), registry()).expect("load");
        let states = back.state.tool_states();
        assert_eq!(states.get("gh_issue"), Some(json!({"repo": "o/r"})));
        assert_eq!(states.get("gh_pr"), Some(json!({"n": 3})));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 插件级状态（动作 `set_hook_state` / `Session::set_hook_state` 写的那格）：
    /// 纯钩子插件没有工具也能在会话里存东西；与同归属的工具共用一条 entry（`data.hooks`），
    /// 落盘往返、`reset` 清掉。
    #[test]
    fn hook_state_shares_the_owner_entry_and_round_trips() {
        let dir = std::env::temp_dir().join(format!("pie-hook-state-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let config = Config {
            storage: crate::config::Storage::at(&dir),
            ..Config::default()
        };
        // `gh` 既是插件的名字（钩子写状态），又是它那个工具的归属
        let reg = registry().with_owner("gh_issue", "gh");
        let mut s = Session::new(&config, Some(&dir.join("hook.jsonl")), llm(), reg);
        s.set_hook_state("gh", json!({"cursor": "e42"}));
        s.set_hook_state("tagbot", json!({"turns": 2}));
        s.state
            .tool_states()
            .commit("gh_issue", json!({"repo": "o/r"}));
        s.save().expect("save");

        let text = std::fs::read_to_string(s.path.join(crate::entry::FILE)).unwrap();
        assert!(text.contains("\"custom_type\":\"tool:gh\""), "{text}");
        assert!(
            text.contains("\"custom_type\":\"tool:tagbot\""),
            "纯钩子插件也有 entry：{text}"
        );
        assert!(!text.contains("tool:gh_issue"), "同 owner 只写一条：{text}");

        let mut back = Session::load(&s.path, &config, llm(), registry()).expect("load");
        assert_eq!(
            back.state.tool_states().hook("gh"),
            Some(json!({"cursor": "e42"}))
        );
        assert_eq!(
            back.state.tool_states().hook("tagbot"),
            Some(json!({"turns": 2}))
        );
        // 同一个 owner 的工具状态与插件状态都在（两格不互踩）
        assert_eq!(
            back.state.tool_states().get("gh_issue"),
            Some(json!({"repo": "o/r"}))
        );
        // 再 `save` 一次：状态没变就不该重写（与工具状态同一个口径）
        back.save().expect("save again");
        let after = std::fs::read_to_string(s.path.join(crate::entry::FILE)).unwrap();
        assert_eq!(
            after.matches("\"custom_type\":\"tool:tagbot\"").count(),
            1,
            "没变就不重写：{after}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 事件帧里的 `ctx["state"]` / `ctx["hooks"]` 按事件分级带。

    /// 事件没在 `Session::NAMES` 里？—— 无关键；这里钉的是：观察者返回 `Ok(())` 不影响任何东西，
    /// 而 `ask` 在任何事件上都能收理由（只有 `tool_call` 拿它去做事）。
    #[test]
    fn ask_collects_reasons_for_any_event_but_only_tool_call_acts() {
        let s = session();
        let _sub = s.on("turn_done", |_| Err("不喜欢的答复".to_string()));
        let mut ev = Event::Session(crate::event::SessionEvent::TurnDone {
            answer: "x".into(),
            error: None,
            elapsed_ms: 1,
        });
        let reasons = s.bus_handle().ask(&mut ev);
        assert_eq!(reasons, ["不喜欢的答复"]);
        let mut answer = Event::Turn(TurnEvent::Answer { text: "x".into() });
        assert!(s.bus_handle().ask(&mut answer).is_empty());
    }

    /// 「运行时状态」节活在 `messages[0]` 末尾：每轮重拼、**幂等**（cwd 没变就逐字相同 →
    /// 提示词前缀缓存不失效），cwd 变了只换尾部那节。
    ///
    /// 它不进历史 → 轮次级压缩碰不到它：这正是「把状态变更插成一条 system 消息」那个做法
    /// 的老病（span 就是「两个 user 之间的一切」）的解药。
    #[test]
    fn runtime_state_is_refreshed_in_place_on_the_system_prompt() {
        let _cwd = crate::config::cwd_guard(); // cwd 与 env 共用一个锁（见 cwd_guard 的注释）
        let saved = std::env::current_dir().unwrap();
        let dir = std::env::temp_dir().join(format!("pie-rs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let config = Config {
            storage: crate::config::Storage::at(&dir),
            // 这条用例要真压一次（默认是关的）→ 显式打开
            compaction: Some(config::CompactionConfig::default()),
            ..Config::default()
        };
        let mut s = Session::staging(&config, llm(), registry());

        let before = s.messages[0].content_text();
        let heading = format!("<{}>", crate::config::RUNTIME);
        // 判据是「那节在**末尾**」，而且重拼不会凭空多出几节（别数绝对次数：正文里可能提到）。
        assert!(
            before.ends_with(&format!(
                "{heading}\n{}\n</{}>",
                crate::config::runtime_state(&std::env::current_dir().unwrap_or_default()),
                crate::config::RUNTIME
            )),
            "建会话时那节就该在末尾：{before}"
        );
        let sections = before.matches(&heading).count();
        let base = before[..before.rfind(&heading).unwrap()].to_string();

        // 幂等：故意连搅两次，逐字相同（不堆出第二节）
        s.sync_system(SystemSync::Runtime);
        s.sync_system(SystemSync::Runtime);
        assert_eq!(s.messages[0].content_text(), before, "cwd 没变就该逐字相同");

        // 轮到新 cwd：下一轮反映进去，而且**只有尾部那节变**（前面那段原样 → 缓存前缀照旧）
        let moved = std::env::temp_dir().join(format!("pie-rs-moved-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&moved);
        std::fs::create_dir_all(&moved).unwrap();
        let moved = moved.canonicalize().unwrap();
        std::env::set_current_dir(&moved).unwrap();
        s.sync_system(SystemSync::Runtime);
        let after = s.messages[0].content_text();
        assert!(after.starts_with(&base), "标题前面的那段不该变：{after}");
        assert_eq!(
            after.matches(&heading).count(),
            sections,
            "重拼不该多出几节：{after}"
        );
        assert!(
            after.contains(&moved.display().to_string()),
            "新 cwd 要写进去：{after}"
        );

        // 轮次级压缩压的是「两个 user 之间」→ system prompt 那节不受影响
        s.messages.push(Message::user("q1"));
        s.messages.push(Message::assistant("a1"));
        s.messages.push(Message::user("q2"));
        s.messages.push(Message::assistant("a2"));
        let (stats, _) = context::maybe_compact(&mut s.messages, &config, &s.path, Some(9_999_999));
        assert!(stats.turns > 0, "这一轮该被压掉");
        assert!(
            s.messages[0]
                .content_text()
                .contains(&moved.display().to_string()),
            "压缩后 cwd 还在：{}",
            s.messages[0].content_text()
        );

        std::env::set_current_dir(&saved).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&moved);
    }

    /// `/model`、`/thinking`：**只改本会话**（内存 + 客户端实例），**不写配置文件** ——
    /// 会话级动作不该把"这次想换个模型"变成"以后所有会话的默认值"。
    #[test]
    fn set_model_and_thinking_are_session_scoped() {
        let _g = env_lock();
        let dir = pie_dir_tmp("setmodel");
        let path = dir.join("config.toml");
        let config = Config {
            config_file: Some(path.clone()),
            ..Default::default()
        };
        let mut s = Session::new(
            &config,
            Some(dir.join("s.jsonl").as_path()),
            llm(),
            registry(),
        );
        let model_before = s.config.model.clone();
        s.model("deepseek-v4-pro");
        assert_eq!(s.config.model, "deepseek-v4-pro");
        assert_eq!(s.llm.model, "deepseek-v4-pro", "客户端实例要同步");
        s.reasoning_effort("none");
        assert_eq!(s.config.reasoning_effort, "none");
        // **配置文件没被动过**：重的会话不该污染全项目 / 以后所有新会话的默认值
        assert!(
            !path.exists(),
            "`/model` / `/thinking` 不该写配置文件：{}",
            path.display()
        );
        assert_ne!(model_before, s.config.model);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `/stat` 报告：有会话文件行、有千分位、带用量 JSON。
    #[test]
    fn usage_report_mentions_budget_and_usage() {
        let _g = env_lock();
        let dir = pie_dir_tmp("stat");
        let path = dir.join("s.jsonl");
        let config = Config {
            context_window: Some(100_000),
            reserved_tokens: Some(4_000),
            ..Default::default()
        };
        let mut s = Session::new(&config, Some(path.as_path()), llm(), registry());
        s.push_user("hi");
        s.usage.record(&Usage {
            prompt_tokens: Some(1_234),
            ..Default::default()
        });
        let report = s.usage_report();
        assert!(report.contains("1,234"), "千分位：{report}");
        assert!(report.contains("输入预算"), "{report}");
        assert!(report.contains("上下文压缩：0 / 0 / 0"), "{report}");
        assert!(report.contains("API 用量"), "{report}");
        assert!(
            report.contains("工作目录："),
            "状态栏只给 basename，全路径得看这里：{report}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn round_trips_through_jsonl() {
        let config = Config::default();
        let path = tmp("rt.jsonl");
        let mut s = Session::new(&config, Some(path.as_path()), llm(), registry());
        assert_eq!(s.path, path);
        s.push_user("第一轮：读一下 Cargo.toml");
        // 走 `push_message`：真代码只这么加消息 —— 直接往 `messages`
        // 里塞会和 entry 流分叉，而「每事件落盘」之后 `save` 不再无条件从视图重建。
        s.push_message(Message::assistant("好的"));
        s.usage.record(&usage(10));
        s.save().expect("save");

        let back = Session::load(&path, &config, llm(), registry()).expect("load");
        assert_eq!(back.turn_count, 1);
        assert_eq!(back.title.as_deref(), Some("第一轮：读一下 Cargo.toml"));
        assert_eq!(back.usage.calls, 1);
        assert_eq!(back.usage.prompt_tokens, Some(10));
        assert_eq!(back.messages.len(), 3); // 重建的 system + user + assistant
        assert_eq!(back.messages[0].role, "system");
        assert_eq!(back.messages[1].role, "user");
        assert_eq!(back.messages[2].role, "assistant");
        let _ = std::fs::remove_file(&path);
    }

    /// 压缩事件的读回：旧键名（`raw_path` / `raw_hash` / 冗余 `level`）与新键名（`path` / `hash`）
    /// 都能读（前者靠 `#[serde(alias)]`）；类型看 `kind`，坏的那条（未知 `kind`）只丢它自己。
    #[test]
    fn legacy_and_current_event_keys_both_load() {
        let config = Config::default();
        let dir = tmp("legacy-events");
        let old_path = PathBuf::from("/tmp/pie-legacy/context/bash-0123456789abcdef");
        let new_path = PathBuf::from("/tmp/pie-legacy/context/bash-fedcba9876543210");
        let meta = json!({
            "compaction_events": [
                {"ts": 1, "level": 1, "kind": "tool", "tool": "bash",
                 "raw_path": old_path.display().to_string(), "raw_hash": "0123456789abcdef"},
                {"ts": 2, "level": 3, "kind": "session",
                 "raw_path": "/tmp/pie-legacy/context/session-ff", "raw_hash": "ff", "summary": "旧摘要"},
                {"ts": 3, "kind": "tool", "tool": "bash",
                 "path": new_path.display().to_string(), "hash": "fedcba9876543210"},
                {"ts": 4, "kind": "some-future-kind"},
            ]
        });
        write_session(&dir, meta, &[]);

        let s = Session::load(&dir, &config, llm(), registry()).expect("load");
        assert_eq!(
            s.compaction.events.len(),
            3,
            "未知 kind 只丢那条：{:?}",
            s.compaction.events
        );
        assert_eq!(s.compaction.events[0].level(), 1);
        assert_eq!(
            s.compaction.events[0].raw_path(),
            old_path.as_path(),
            "旧键 raw_path"
        );
        match &s.compaction.events[1] {
            context::CompactEvent::Session { path, .. } => {
                assert_eq!(
                    path.as_path(),
                    std::path::Path::new("/tmp/pie-legacy/context/session-ff")
                );
            }
            other => panic!("期望会话级事件：{other:?}"),
        }
        assert_eq!(
            s.compaction.events[2].raw_path(),
            new_path.as_path(),
            "新键 path"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 落盘把 C1 控制符 / U+2028 转义掉：否则按「Unicode 行边界」切行的读者（`splitlines()`）
    /// 会把 U+0085 当换行 → 一条消息被劈成两半、整份 JSONL 读不出来。
    #[test]
    fn save_escapes_control_chars_that_break_line_readers() {
        let config = Config::default();
        let dir = tmp("c1");
        let mut s = Session::at(dir.clone(), &config, llm(), registry());
        let payload = "a\u{85}b\u{2028}c\u{9f}d";
        s.push_message(Message::tool_result("call_1", "bash", payload));
        s.save().expect("save");

        let escape_check = |text: &str| {
            for c in text.chars() {
                assert!(
                    !matches!(c, '\u{80}'..='\u{9f}' | '\u{2028}' | '\u{2029}'),
                    "还有没转义的字符: U+{:04X}",
                    c as u32
                );
            }
        };
        // meta.json 已经退场（会话真相全在 `session.jsonl`）→ 只查日志的转义
        let text = std::fs::read_to_string(dir.join(crate::entry::FILE)).expect("read");
        escape_check(&text);
        assert!(text.contains(r"\u0085"), "{text}");
        // 剩下的换行只有真正的行分隔 → 就是「splitlines 类读者也切不开」
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines.len() >= 3, "header + system + tool：{lines:?}");
        for line in &lines {
            serde_json::from_str::<Value>(line).expect("每行都是合法 JSON");
        }
        // 转义对语义透明：读回来还是原来的字符
        let back = Session::load(&dir, &config, llm(), registry()).expect("load");
        let Some(Content::Text(back_text)) = back.messages.last().unwrap().content.as_ref() else {
            panic!("最后一条该是 tool 文本消息");
        };
        assert_eq!(back_text, payload);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 模型请求失败（外部因素）→ 历史里补一条带错误信息的 assistant 消息，**不留悬空提问**。
    #[test]
    fn failed_model_call_leaves_an_error_assistant_message() {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        rt.block_on(async {
            // 故意给个 reqwest 解析不了的地址：请求立刻失败、不联网、不重试
            let config = Config {
                base_url: "不是地址".into(),
                max_retries: 0,
                ..Config::default()
            };
            let mut s = Session::staging(
                &config,
                LlmClient::new(&config).expect("client"),
                registry(),
            );
            let err = s
                .aturn(
                    "看一下这个 bug",
                    None,
                    None,
                    RequestOptions::default().with_stream(Some(false)),
                )
                .await
                .expect_err("请求必定失败");
            let last = s.messages.last().expect("有消息");
            assert_eq!(last.role, "assistant", "失败后历史末尾该是一条 assistant");
            let Some(Content::Text(text)) = last.content.as_ref() else {
                panic!("错误回合该是纯文本 assistant");
            };
            assert!(text.starts_with(ERROR_TURN_PREFIX), "{text}");
            assert!(text.contains(&err.to_string()), "{text} / {err}");
            // user 后面跟着 assistant，不再是连续两条 user
            let roles: Vec<&str> = s.messages.iter().map(|m| m.role.as_str()).collect();
            assert_eq!(roles, vec!["system", "user", "assistant"], "{roles:?}");
        });
    }

    /// 重试：**不新增 user 消息**，且把上一次的 `[请求失败] …` 清掉再发 ——
    /// 否则"继续/重试"会在历史里攒下一堆重复提问 + 一堆报错文本。
    #[test]
    fn retry_reuses_the_same_user_message_and_drops_the_error_turn() {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        rt.block_on(async {
            let config = Config {
                base_url: "不是地址".into(),
                max_retries: 0,
                ..Config::default()
            };
            let mut s = Session::staging(
                &config,
                LlmClient::new(&config).expect("client"),
                registry(),
            );
            let options = || RequestOptions::default().with_stream(Some(false));
            s.aturn("看一下这个 bug", None, None, options())
                .await
                .expect_err("请求必定失败");
            let after_turn: Vec<String> = s
                .messages
                .iter()
                .map(|m| m.content_text().chars().take(8).collect())
                .collect();

            // 连续重试两次（都失败）：提问只该有一条、报错只该有一条（旧的先被清掉）
            for _ in 0..2 {
                s.retry(None, None, options())
                    .await
                    .expect_err("重试也会失败（地址是坏的）");
                let roles: Vec<&str> = s.messages.iter().map(|m| m.role.as_str()).collect();
                assert_eq!(roles, vec!["system", "user", "assistant"], "{roles:?}");
                assert!(
                    s.messages[1].content_text().contains("看一下这个 bug"),
                    "重试后留下的还是原来那句提问"
                );
            }
            // 历史长度没有因为重试而增长（除了那条错误收尾始终只有一条）
            assert_eq!(
                after_turn.len(),
                s.messages.len(),
                "重试不该往历史里添消息：{after_turn:?}"
            );
            // 轮数也不该被重试抬高（它不是新的一问）
            assert_eq!(s.turn_count, 1);
            // 出错的那条还在末尾（界面会把它画成 ✗），且它就是最近一次的错误
            assert!(is_error_turn(s.messages.last().expect("有消息")));
        });
    }

    /// 历史里没有用户输入（比如 `/reset` 之后）→ 重试什么都不做，
    /// 不能发一轮只有 system 的空请求。
    #[test]
    fn retry_without_history_is_a_no_op() {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        rt.block_on(async {
            let config = Config::default();
            let mut s = Session::staging(&config, llm(), registry());
            let before = s.messages.len();
            let answer = s
                .retry(None, None, RequestOptions::default())
                .await
                .expect("空历史重试不算错");
            assert!(answer.is_empty());
            assert_eq!(s.messages.len(), before, "什么消息都不该多出来");
        });
    }

    /// `has_pending_turn`：载入的会话末尾悬着一轮没跑完（`-r` 之后空输入回车就是「继续」）。
    ///
    /// 只看最后一条：`user`（问了没答）算；`assistant` 收尾（含取消的终止消息）不算；
    /// `tool` 收尾**不算**（可能是“一批工具只跑了一半”，续跑会被 API 判配对错）。
    #[test]
    fn has_pending_turn_tracks_a_dangling_question() {
        let config = Config::default();
        let mut s = Session::staging(&config, llm(), registry());
        assert!(!s.has_pending_turn(), "新会话（只有 system）没有可接的");
        s.push_user("在看吗？");
        assert!(s.has_pending_turn(), "问了没人答 → 可以接");
        s.push_message(Message::assistant("在"));
        assert!(!s.has_pending_turn(), "答过了就不该再“继续”");
        // 工具结果收尾不当作可继续（可能是半批，续跑会 400）
        s.push_message(Message::tool_result("call_1", "bash", "out"));
        assert!(!s.has_pending_turn(), "tool 收尾不算可继续");
        // 取消的终止消息也不等
        s.push_user("再来");
        s.push_message(Message::assistant(crate::cancel::CANCEL_TEXT));
        assert!(!s.has_pending_turn());
    }

    /// `aturn` 的入口 / 出口各推一条会话生命周期事件：`TurnStart`（带原始输入）+ `TurnDone`
    /// （带答复 / 错误 / 耗时）——**请求失败也要发**，否则订阅方永远等不到「回合结束」。
    #[test]
    fn aturn_brackets_every_turn_with_start_and_done() {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        rt.block_on(async {
            // 同上：解析不了的地址 → 立刻失败，不联网
            let config = Config {
                base_url: "不是地址".into(),
                max_retries: 0,
                ..Config::default()
            };
            let mut s = Session::staging(
                &config,
                LlmClient::new(&config).expect("client"),
                registry(),
            );
            // 会话生命周期事件也在这里收（这轮要断言的就是它们），所以不用 `collect_turn_events`
            let events: std::sync::Arc<std::sync::Mutex<Vec<Event>>> =
                std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let _sub = s.on("*", {
                let events = std::sync::Arc::clone(&events);
                move |e: &mut Event| {
                    events.lock().unwrap().push(e.clone());
                    Ok(())
                }
            });
            let _ = s
                .aturn(
                    "看一下这个 bug",
                    None,
                    None,
                    RequestOptions::default().with_stream(Some(false)),
                )
                .await
                .expect_err("请求必定失败");

            let events = events.lock().unwrap();
            match events.first() {
                Some(Event::Session(SessionEvent::TurnStart { input })) => {
                    assert_eq!(input, "看一下这个 bug")
                }
                other => panic!("第一条该是 TurnStart：{other:?}"),
            }
            match events.last() {
                Some(Event::Session(SessionEvent::TurnDone { answer, error, .. })) => {
                    assert_eq!(answer, "");
                    assert!(error.is_some(), "失败也要带上原因");
                }
                other => panic!("最后一条该是 TurnDone：{other:?}"),
            }
        });
    }

    /// `message` 事件 = 刚写进历史的那条消息：一轮请求失败也照样各推一次（user → 失败回执），
    /// 与 `messages` 逐条对得上（`system` 不在本回合的写入里）。
    #[test]
    fn message_events_mirror_the_written_history() {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        rt.block_on(async {
            let config = Config {
                base_url: "不是地址".into(),
                max_retries: 0,
                ..Config::default()
            };
            let mut s = Session::staging(
                &config,
                LlmClient::new(&config).expect("client"),
                registry(),
            );
            let seen: std::sync::Arc<std::sync::Mutex<Vec<Message>>> = Default::default();
            let _sub = s.on("*", {
                let seen = std::sync::Arc::clone(&seen);
                move |e: &mut Event| {
                    if let Event::Turn(TurnEvent::Message { message }) = e {
                        seen.lock().unwrap().push(message.clone());
                    }
                    Ok(())
                }
            });
            let _ = s
                .aturn(
                    "看一下这个 bug",
                    None,
                    None,
                    RequestOptions::default().with_stream(Some(false)),
                )
                .await
                .expect_err("请求必定失败");

            let pairs = |ms: &[Message]| -> Vec<(String, String)> {
                ms.iter()
                    .map(|m| (m.role.clone(), m.content_text()))
                    .collect()
            };
            let seen = seen.lock().unwrap();
            assert_eq!(
                pairs(&seen),
                pairs(&s.messages[1..]),
                "事件要与历史逐条对应"
            );
            assert_eq!(seen.len(), 2, "user + 失败回执：{seen:?}");
            assert_eq!(seen[0].role, "user");
            assert!(seen[1].content_text().starts_with(ERROR_TURN_PREFIX));
        });
    }

    /// 会话销毁时推一条 `Close`（与 `Start` 对应）。
    #[test]
    fn dropping_a_session_broadcasts_close() {
        let s = session();
        let id = config::name_of(&s.path);
        let got: std::sync::Arc<std::sync::Mutex<Vec<String>>> = Default::default();
        let _sub = s.on("close", {
            let got = std::sync::Arc::clone(&got);
            move |e: &mut Event| {
                if let Event::Session(SessionEvent::Close { id }) = e {
                    got.lock().unwrap().push(id.clone());
                }
                Ok(())
            }
        });
        // 得在订阅凭据还活着的时候显式 drop（它比会话后声明，不显式 drop 就先退订了）
        drop(s);
        assert_eq!(got.lock().unwrap().as_slice(), [id.as_str()]);
    }

    /// 用量是「最近一次上报值 + calls 累计」（不求和）。
    #[test]
    fn usage_tracker_overwrites_tokens_but_counts_calls() {
        let mut t = UsageTracker::default();
        t.record(&usage(10));
        t.record(&usage(30));
        assert_eq!(t.prompt_tokens, Some(30));
        assert_eq!(t.calls, 2);
        let json = serde_json::to_string(&t).unwrap();
        assert!(json.contains(r#""calls":2"#), "{json}");
        assert!(json.contains(r#""prompt_tokens":30"#), "{json}");
    }

    #[test]
    fn legacy_history_survives_first_save_and_autosave() {
        let config = Config::default();
        for autosave in [false, true] {
            let dir = tmp(&format!("legacy-migration-{autosave}"));
            write_session(
                &dir,
                json!({"title":"旧标题", "usage":{"calls":3}}),
                &[
                    json!({"role":"user","content":"旧问题"}),
                    json!({"role":"assistant","content":"旧回复"}),
                ],
            );
            let open = || Session::load(&dir, &config, llm(), registry()).unwrap();
            let mut s = open();
            assert!(!dir.join(crate::entry::FILE).exists());
            if autosave {
                s.push_user("新问题");
            } else {
                s.save().unwrap();
            }
            drop(s);
            fs::remove_file(dir.join(META_FILE)).unwrap();
            let mut back = open();
            assert_eq!(back.turn_count, 1 + usize::from(autosave));
            assert_eq!(back.messages[1].content_text(), "旧问题");
            assert_eq!(back.messages[2].content_text(), "旧回复");
            assert_eq!(back.title.as_deref(), Some("旧标题"));
            assert_eq!(back.usage.calls, 3);
            back.save().unwrap();
            assert_eq!(open().messages.len(), back.messages.len());
            fs::remove_dir_all(dir).unwrap();
        }
    }

    /// **向后兼容**：旧版写下的会话（含未知字段 / 旧 system / null token）必须能读。
    #[test]
    fn load_drops_stale_system_and_fills_reasoning() {
        let config = Config::default();
        let dir = tmp("hand-written");
        let meta = json!({
            "usage": {"prompt_tokens": 123, "completion_tokens": null, "total_tokens": null,
                      "prompt_cache_hit_tokens": null, "prompt_cache_miss_tokens": null,
                      "reasoning_tokens": null, "calls": 3},
            "windows": [],
            "cwd": "/tmp",
            "title": "旧会话"
        });
        let messages: Vec<Value> = serde_json::from_str(
            r#"[
            {"role":"system","content":"SENTINEL-OLD-SYSTEM","compaction":{"kind":"session","path":"/x"}},
            {"role":"user","content":"你好","synthetic":false},
            {"role":"assistant","content":"在的","tool_calls":[{"id":"call_1","type":"function","function":{"name":"bash","arguments":"{\"command\":\"pwd\"}"}}]},
            {"role":"tool","content":"header! { \"status\": \"failed\" }\n\n/tmp","tool_call_id":"call_1"}
            ]"#,
        )
        .unwrap();
        write_session(&dir, meta, &messages);

        let s = Session::load(&dir, &config, llm(), registry()).expect("load");
        assert_eq!(s.title.as_deref(), Some("旧会话"));
        assert_eq!(s.usage.calls, 3);
        assert_eq!(s.usage.prompt_tokens, Some(123));
        assert_eq!(s.turn_count, 1);
        assert_eq!(s.messages.len(), 4); // 重建的 system + user + assistant + tool
        assert!(
            !matches!(&s.messages[0].content, Some(Content::Text(t)) if t.contains("SENTINEL-OLD-SYSTEM")),
            "旧 system 应被丢弃，换成当前提示词"
        );
        // 带 tool_calls 但缺 reasoning_content → 补空串（否则 thinking 模式回放报 400）
        assert_eq!(s.messages[2].reasoning_content.as_deref(), Some(""));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 断流留下的「半条回复」（只有 `reasoning_content`、没正文也没 `tool_calls`）：回放时服务端
    /// 会判 400，**整个会话从此每一轮都失败** —— 载入时就地换成占位，而不是把后面一起丢掉。
    ///
    /// （2026-11-23 的回归：以前是「从第一条坏消息起截断到尾巴」，于是一次断流就把之后真实聊过的
    /// 几十条一起抹掉。数据是 append-only 的，坏消息**会**出现在历史中间，不能连坐。）
    #[test]
    fn load_patches_a_damaged_message_instead_of_truncating() {
        let config = Config::default();
        let dir = tmp("empty-assistant");
        let meta = json!({"usage": {"calls": 1}, "windows": [], "cwd": "/tmp"});
        let messages: Vec<Value> = serde_json::from_str(
            r#"[
            {"role":"user","content":"你好"},
            {"role":"assistant","reasoning_content":"The"},
            {"role":"user","content":"继续"},
            {"role":"assistant","content":"好"}
            ]"#,
        )
        .unwrap();
        write_session(&dir, meta, &messages);

        let s = Session::load(&dir, &config, llm(), registry()).expect("load");
        assert!(
            !s.messages.iter().any(|m| m.is_empty_assistant()),
            "空 assistant 不该留在历史里：{:?}",
            s.messages
        );
        // 坏消息**就地换成占位**，后面的对话全部保留
        assert_eq!(s.messages.len(), 5, "system + 4 条：{:?}", s.messages);
        assert_eq!(s.messages[2].content_text(), INTERRUPTED_REPLY);
        assert!(s.messages[2].synthetic, "占位不是模型说的话 → 不计轮次");
        assert_eq!(s.messages[3].content_text(), "继续");
        assert_eq!(s.messages[4].content_text(), "好");
        assert_eq!(s.turn_count, 2, "「你好」「继续」两问都还在");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **只在尾巴上**剪「请求失败」记账；中间的保留（标注成 synthetic），后面的对话一条不丢。
    ///
    /// 尾巴那几条（`继续` → `[请求失败]` → …）是那件事的残渣，剪掉；但历史中间那条
    /// `[请求失败]` 之后**用户真的又聊过**，不能连坐（2026-11-23 那个 bug 就是连坐了 68 条）。
    /// 相邻的 user 也**不合并**（那会拼出一条用户没写过的消息）。
    #[test]
    fn load_trims_only_the_tail_and_keeps_mid_history_failures() {
        let config = Config::default();
        let dir = tmp("error-tail");
        let meta = json!({"usage": {"calls": 3}, "windows": [], "cwd": "/tmp"});
        let messages: Vec<Value> = serde_json::from_str(
            r#"[
            {"role":"user","content":"前一轮的提问"},
            {"role":"assistant","content":"前一轮的答复"},
            {"role":"user","content":"回到本项目，channel 能写进配置吗？"},
            {"role":"user","content":"你好"},
            {"role":"assistant","content":"[请求失败] HTTP 400: boom"},
            {"role":"user","content":"继续"},
            {"role":"assistant","content":"[请求失败] HTTP 400: boom"}
            ]"#,
        )
        .unwrap();
        write_session(&dir, meta, &messages);

        let s = Session::load(&dir, &config, llm(), registry()).expect("load");
        // 尾巴上的 `[请求失败]` **不再剪**（append-only：剪了下一次载入又会回来）：
        // 统一标 synthetic 保留；下次发请求前 `sanitize_history` 再清。
        assert!(
            s.messages.last().is_some_and(is_error_turn),
            "尾巴上的失败记账也要留着（标 synthetic）：{:?}",
            s.messages
        );
        assert!(s.messages.last().unwrap().synthetic);
        let roles: Vec<&str> = s.messages.iter().map(|m| m.role.as_str()).collect();
        assert_eq!(
            roles,
            vec![
                "system",
                "user",
                "assistant",
                "user",
                "user",
                "assistant",
                "user",
                "assistant",
            ],
            "中间的记账与之后的对话都留着：{roles:?}"
        );
        // 中间那条：内容是「为什么失败」，但它是本地记账 → synthetic（不计轮次）
        assert!(is_error_turn(&s.messages[5]));
        assert!(s.messages[5].synthetic);
        // 用户真问过的句子一句不少、不合并
        assert_eq!(
            s.messages[3].content_text(),
            "回到本项目，channel 能写进配置吗？"
        );
        assert_eq!(s.messages[4].content_text(), "你好");
        assert_eq!(s.messages[6].content_text(), "继续");
        assert_eq!(
            s.turn_count, 4,
            "四问都还在（前一轮 / 回到本项目 / 你好 / 继续）"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 发请求前的自洽检查：运行中（或手改过以后）历史里就是有这种消息，每轮开头修一次。
    ///
    /// 现在是**就地换成占位**（不再 `retain` 掉）：删掉会让 `ids` 与 `messages` 错位，
    /// 也会让后面那条消息接到前面那条 user 上（拼出一条用户没写过的消息）。
    #[test]
    fn sanitize_history_patches_empty_assistant_before_a_request() {
        let config = Config::default();
        let mut s = Session::staging(&config, llm(), registry());
        s.push_user("你好");
        s.push_message(crate::llm::Message {
            role: "assistant".into(),
            reasoning_content: Some("The".into()),
            ..Default::default()
        });
        assert_eq!(s.sanitize_history(), 1);
        assert!(s.messages.iter().all(|m| !m.is_empty_assistant()));
        assert_eq!(
            s.messages.last().map(|m| m.content_text()),
            Some(INTERRUPTED_REPLY.into())
        );
        assert_eq!(s.ids.len(), s.messages.len(), "ids 与 messages 不能错位");
        // 幂等：干净的历再清就是 0
        assert_eq!(s.sanitize_history(), 0);
        // 有正文或有 tool_calls 的 assistant 一律不动
        s.push_message(crate::llm::Message::assistant("好"));
        assert_eq!(s.sanitize_history(), 0);
        assert_eq!(
            s.messages.last().map(|m| m.content_text()),
            Some("好".into())
        );
    }

    /// 尾巴上的「请求失败」被摘掉时，真相层要记一条 `drop` —— 否则下次载入又把它投影回来，
    /// 而载入侧当年正是见到它就截断到尾巴（一次断流吞掉之后几十条对话）。
    #[test]
    fn dropping_an_error_turn_records_a_drop_entry() {
        let config = Config::default();
        let dir = tmp("drop-entry");
        let mut s = Session::at(dir.clone(), &config, llm(), registry());
        s.push_user("你好");
        s.push_error_turn(&crate::llm::LlmError::Api {
            status: 400,
            body: "boom".into(),
            retry_after: None,
        });
        assert!(s.messages.last().is_some_and(is_error_turn));
        assert_eq!(s.sanitize_history(), 1, "尾巴上的记账摘掉了");
        s.save().expect("save");

        // 重新载入：那条记账不该再出现在历史里（`drop` 记录生效）
        let back = Session::load(&dir, &config, llm(), registry()).expect("load");
        assert!(
            !back.messages.iter().any(is_error_turn),
            "drop 记录没生效：{:?}",
            back.messages
        );
        assert_eq!(
            back.messages.last().map(|m| m.content_text()),
            Some("你好".into())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 暂时会话：**消息只进内存**（`autosave = false`）：`save()` 提升时才一次写清。
    #[test]
    fn a_staging_session_keeps_messages_in_memory_until_saved() {
        let mut s = session();
        assert!(!s.is_durable());
        s.push_user("你好");
        assert!(!s.path.exists(), "暂存会话不该建目录：{}", s.path.display());
        s.save().expect("提升时一次写清");
        assert!(s.path.join(crate::entry::FILE).exists());
        let _ = std::fs::remove_dir_all(&s.path);
    }

    /// 一行坏就整份会话打不开（`-r` 报错）比丢那一行差得多：残行 / 非法 UTF-8 都要忍。
    #[test]
    fn load_skips_unreadable_lines_instead_of_failing() {
        let config = Config::default();
        let dir = tmp("half-written");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("meta.json"), json!({"windows": []}).to_string()).unwrap();
        // 1) 正常行  2) 写了一半的残行  3) 被砍在多字节字符中间的 UTF-8  4) 正常行
        let mut body: Vec<u8> = Vec::new();
        body.extend_from_slice(b"{\"role\":\"user\",\"content\":\"hi\"}\n");
        body.extend_from_slice(b"{\"role\":\"assistant\",\"content\":\"\xe5\xa5\n");
        body.extend_from_slice(b"{\"role\":\"user\",\"content\":\"\xe4\xbd");
        body.push(b'\n');
        body.extend_from_slice(b"{\"role\":\"assistant\",\"content\":\"ok\"}\n");
        std::fs::write(dir.join("messages.jsonl"), body).unwrap();

        let s =
            Session::load(&dir, &config, llm(), registry()).expect("残行不该让整份会话读不出来");
        let kept: Vec<String> = s
            .messages
            .iter()
            .filter(|m| m.role == "user" || m.role == "assistant")
            .map(|m| m.content_text())
            .collect();
        assert_eq!(kept, ["hi", "ok"], "好的行要留下：{kept:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `set_cwd` 广播 `cwd_changed`：**发在 cwd 生效之后**，`to` 是 canonical 后的新目录；
    /// 目录没变则不发（`set_cwd` 同一个地方不该刷出事件）。
    #[test]
    fn set_cwd_broadcasts_the_new_directory_once() {
        let mut s = session();
        let got: Arc<Mutex<Vec<PathBuf>>> = Arc::new(Mutex::new(Vec::new()));
        let _sub = s.on("cwd_changed", {
            let got = Arc::clone(&got);
            move |e| {
                if let Event::Session(SessionEvent::CwdChanged { to }) = e {
                    got.lock().unwrap().push(to.clone());
                }
                Ok(())
            }
        });
        let dir = tmp("cwd-event");
        std::fs::create_dir_all(&dir).unwrap();

        s.set_cwd(&dir);
        let canonical = dir.canonicalize().unwrap();
        assert_eq!(
            got.lock().unwrap().as_slice(),
            std::slice::from_ref(&canonical)
        );
        assert_eq!(
            s.effective_cwd(),
            canonical,
            "事件发在 cwd 生效之后（监听者读到的已经是新值）"
        );

        s.set_cwd(&dir);
        assert_eq!(got.lock().unwrap().len(), 1, "没变就不该再发");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TUI 的 `/cd`（`adopt_cwd`）走**同一个事件**：`/cd` 不重拼提示词，但“换了目录”得说出去。
    ///
    /// ⚠ 测的是 `adopt_cwd`（不碰进程 cwd）：`adopt_process_cwd` 只多一行 `current_dir()`，
    /// 而 `std::env::set_current_dir` 是**进程全局**的 —— 会让并行跑的其它用例随机变红。
    #[test]
    fn adopt_cwd_broadcasts_the_new_directory() {
        let mut s = session();
        let got: Arc<Mutex<Vec<PathBuf>>> = Arc::new(Mutex::new(Vec::new()));
        let _sub = s.on("cwd_changed", {
            let got = Arc::clone(&got);
            move |e| {
                if let Event::Session(SessionEvent::CwdChanged { to }) = e {
                    got.lock().unwrap().push(to.clone());
                }
                Ok(())
            }
        });
        let dir = tmp("cd-event");
        std::fs::create_dir_all(&dir).unwrap();

        s.adopt_cwd(&dir);
        assert_eq!(
            got.lock().unwrap().as_slice(),
            [dir.canonicalize().unwrap()]
        );
        assert_eq!(s.effective_cwd(), dir.canonicalize().unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// resume 的阶梯：**同 cwd → 同 workspace（项目根，含子目录）→ 没找到（新建）**。
    #[test]
    fn resume_ladder_cwd_then_workspace_then_none() {
        let config = Config::default();
        let dir = std::env::temp_dir().join(format!("pie-sessdir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, cwd: &str| {
            let session = dir.join(name);
            let meta = json!({"usage": {"calls": 1}, "windows": [], "cwd": cwd, "title": name});
            write_session(&session, meta, &[json!({"role": "user", "content": "hi"})]);
            session
        };
        let a = write("a", "/w/proj/src"); // 同 cwd（旧）
        std::thread::sleep(std::time::Duration::from_millis(20));
        write("b", "/elsewhere"); // 别的目录
        std::thread::sleep(std::time::Duration::from_millis(20));
        write("c", "/w/proj/docs"); // 同项目、别的子目录
        std::thread::sleep(std::time::Duration::from_millis(20));
        let d = write("d", "/w/proj"); // 项目根本身（最新）
        std::thread::sleep(std::time::Duration::from_millis(20));
        write("f", "/w/proj3"); // ⚠ 名字像，但**不是** `/w/proj` 的子目录
        std::thread::sleep(std::time::Duration::from_millis(20));
        // 更新的**子会话**（有 `parent`）不参与 `-r`：否则工具每跑一次就把用户上次的对话挤掉
        write_session(
            &dir.join("child"),
            json!({"usage": {"calls": 1}, "windows": [], "cwd": "/w/proj/src", "parent": "a"}),
            &[json!({"role": "user", "content": "子任务"})],
        );

        // 一级：cwd 完全相等（哪怕它更旧、哪怕同项目里有更新的）
        let picked =
            crate::cli::latest_session(&dir, Some("/w/proj/src"), Some("/w/proj")).unwrap();
        assert_eq!(picked, a, "同 cwd 优先，子会话也不算");
        let s = Session::load(&picked, &config, llm(), registry()).unwrap();
        assert_eq!(s.title.as_deref(), Some("a"));

        // 二级：cwd 没有 → 同一个 workspace 里最新的（跨子目录，`/w/proj3` 与 `elsewhere` 不算）
        assert_eq!(
            crate::cli::latest_session(&dir, Some("/w/proj/src/deep"), Some("/w/proj")).unwrap(),
            d,
            "项目里别的子目录聊过 → 接项目里最新那条"
        );
        // 边界按**路径分量**算：`/w/proj3` 不是 `/w/proj` 的子目录（换个只有它的数据根来看）
        let other = std::env::temp_dir().join(format!("pie-sessdir2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&other);
        std::fs::create_dir_all(&other).unwrap();
        write_session(
            &other.join("x"),
            json!({"usage": {"calls": 1}, "windows": [], "cwd": "/w/proj3"}),
            &[json!({"role": "user", "content": "hi"})],
        );
        assert!(
            crate::cli::latest_session(&other, Some("/w/proj/src"), Some("/w/proj")).is_none(),
            "`/w/proj3` 不该被当 `/w/proj` 的子目录"
        );
        let _ = std::fs::remove_dir_all(&other);
        // 三级：都不匹配 → None（调用方新建），不再拿「全局最新」凑数
        assert!(
            crate::cli::latest_session(&dir, Some("/nope"), Some("/nope")).is_none(),
            "项目外 + 目录外的旧会话不是「上次」"
        );
        // 没有 workspace（cwd 解析不出来那种）→ 只剩一级
        assert!(crate::cli::latest_session(&dir, None, None).is_none());

        // 同 cwd 有多个 → 取 mtime 最新的那个
        std::thread::sleep(std::time::Duration::from_millis(20));
        let newer = write("g", "/w/proj/src");
        assert_eq!(
            crate::cli::latest_session(&dir, Some("/w/proj/src"), Some("/w/proj")).unwrap(),
            newer,
            "同 cwd 取最新"
        );

        // 空目录 → 没有历史会话
        let empty = std::env::temp_dir().join(format!("pie-sessempty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&empty);
        std::fs::create_dir_all(&empty).unwrap();
        assert!(
            crate::cli::latest_session(&empty, Some("/w/proj"), Some("/w/proj")).is_none(),
            "空目录 → 没有历史会话（调用方报错）"
        );
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&empty);
    }
}

#[cfg(test)]
mod audit_replay {
    use super::*;
    use crate::{Attach, Brief, Inherit, Name, Pie};
    use std::io::Write;

    struct Case(Config);
    impl Case {
        fn new(name: &str) -> Self {
            let root = std::env::temp_dir().join(format!(
                "pie-audit-{}-{}-{name}",
                std::process::id(),
                timestamp()
            ));
            fs::create_dir(&root).unwrap();
            Self(Config {
                storage: config::Storage::at(root),
                compaction: Some(config::CompactionConfig::default()),
                ..Default::default()
            })
        }
        fn sdk(&self, id: &str) -> Pie {
            Pie::from_config(self.0.clone())
                .unwrap()
                .attach(
                    &self.0.storage.root,
                    Attach::Dir(&self.0.storage.root.join(id)),
                )
                .unwrap()
        }
        fn open(&self, path: &Path) -> Session {
            Session::load(
                path,
                &self.0,
                LlmClient::new(&self.0).unwrap(),
                Registry::new(Default::default()),
            )
            .unwrap()
        }
        fn make(&self, name: &str) -> Session {
            Session::new(
                &self.0,
                Some(&self.0.storage.root.join(name)),
                LlmClient::new(&self.0).unwrap(),
                Registry::new(Default::default()),
            )
        }
        fn roundtrip(&self, mut session: Session) {
            let path = session.path.clone();
            session.save().unwrap();
            let before = hist(&session);
            drop(session);
            assert_eq!(before, hist(&self.open(&path)));
        }
    }
    impl Drop for Case {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0.storage.root);
        }
    }
    #[tokio::test]
    async fn auto_compaction_records_each_event_once() {
        let mut c = Case::new("auto-event");
        c.0.base_url = crate::llm::tests::fake_sse_endpoint(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"choices\":[{\"message\":{\"content\":\"ok\"}}],\"usage\":{\"prompt_tokens\":5000}}",
        );
        c.0.auto_compact_threshold = Some(1000);
        c.0.max_retries = 0;
        let mut s = c.make("s");
        s.model_info_resolved = true;
        s.push_user("one");
        s.push_message(Message::assistant("first"));
        s.aturn(
            "two",
            None,
            None,
            RequestOptions::default().with_stream(Some(false)),
        )
        .await
        .unwrap();
        assert_eq!(s.compaction.events.len(), 1);
        assert_eq!(s.context_tokens(), None);
        s.save().unwrap();
        let mut back = c.open(&s.path);
        assert_eq!(back.context_tokens(), None);
        back.save().unwrap();
        assert_eq!(c.open(&s.path).context_tokens(), None);
    }

    #[tokio::test]
    async fn auto_compaction_disabled_respects_overflow() {
        let mut c = Case::new("auto-off");
        c.0.base_url = crate::llm::tests::fake_sse_endpoint(
            "HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\ncontext_length_exceeded",
        );
        c.0.compaction.as_mut().unwrap().auto = false;
        c.0.max_retries = 0;
        let mut s = c.make("s");
        s.model_info_resolved = true;
        s.push_user("one");
        s.push_message(Message::assistant("first"));
        let err = s
            .aturn(
                "two",
                None,
                None,
                RequestOptions::default().with_stream(Some(false)),
            )
            .await
            .unwrap_err();
        assert!(s.compaction.events.is_empty());
        assert!(err.to_string().contains("context_length_exceeded"));
        assert_eq!(s.compact(context::CompactMode::Turns).turns, 1);
    }

    fn hist(s: &Session) -> Vec<String> {
        s.history()
            .iter()
            .skip(1)
            .map(Message::content_text)
            .collect()
    }
    #[test]
    fn fork_from_empty_parent_reopens_without_parent_log() {
        let c = Case::new("empty-parent");
        let parent = c.sdk("parent");
        let child = parent.fork(Inherit::Forked, Name::Id("fresh")).unwrap();
        let dir = child.session_dir().unwrap();
        drop(child);
        assert!(
            !parent
                .session_dir()
                .unwrap()
                .join(crate::entry::FILE)
                .exists()
        );
        assert!(hist(&c.open(&dir)).is_empty());
    }

    #[test]
    fn fork_pins_unsaved_clear_and_preserves_hidden_injection() {
        let c = Case::new("pin-fork");
        let parent = c.sdk("parent");
        parent.inject("test", "hidden", false).unwrap();
        parent.clear().unwrap();
        let child = parent.fork(Inherit::Forked, Name::Id("child")).unwrap();
        let check = |m: &Message| {
            assert_eq!(m.content_text(), "hidden");
            assert!(m.hidden && m.synthetic);
            assert_eq!(m.source.as_ref().unwrap().session, "custom:test");
        };
        check(&child.history()[1]);
        let dir = child.session_dir().unwrap();
        drop(child);
        drop(parent);
        // 不显式 save，重开后续写的消息不能复用 fork 点。
        c.sdk("parent").inject("test", "later", true).unwrap();
        let child = c.open(&dir);
        assert_eq!(child.turn_count, 0);
        assert_eq!(hist(&child), ["hidden"]);
        check(&child.history()[1]);
    }

    #[test]
    fn stale_parent_cannot_publish_a_fork() {
        let c = Case::new("stale-parent");
        let parent = c.sdk("parent");
        parent.inject("test", "first", true).unwrap();
        c.sdk("parent").inject("test", "second", true).unwrap();
        assert!(parent.fork(Inherit::Forked, Name::Id("stale")).is_err());
        assert!(
            !parent
                .session_dir()
                .unwrap()
                .join("children/stale")
                .exists()
        );
    }

    #[test]
    fn leased_child_is_rejected_before_writing_brief_or_registering() {
        let c = Case::new("leased-child");
        let parent = c.sdk("parent");
        let dir = parent.session_dir().unwrap().join("children/worker");
        let lease = Session::acquire_lease(&dir).unwrap();
        let brief = Brief::new("notes");
        assert!(
            parent
                .fork(Inherit::Brief(&brief), Name::Id("worker"))
                .is_err()
        );
        assert!(!dir.join("brief").exists());
        assert!(!dir.join(crate::entry::FILE).exists());
        assert!(crate::inbox::lookup(&dir).is_none());
        drop(lease);
        let child = parent
            .fork(Inherit::Brief(&brief), Name::Id("worker"))
            .unwrap();
        assert!(Session::acquire_lease(&dir).is_err());
        drop(child);
        assert!(Session::acquire_lease(&dir).is_ok());
    }

    #[tokio::test]
    async fn promoted_parent_receives_messages_in_memory() {
        let c = Case::new("route");
        let base = Pie::from_config(c.0.clone()).unwrap();
        let parent = base.fork(Inherit::None, Name::Auto).unwrap();
        let old =
            c.0.storage
                .sessions()
                .join(STAGING_DIR)
                .join(parent.session_id().unwrap());
        assert!(crate::inbox::lookup(&old).is_some());
        parent.save().unwrap();
        let dir = parent.session_dir().unwrap();
        assert!(crate::inbox::lookup(&old).is_none());
        let child = parent.fork(Inherit::None, Name::Id("worker")).unwrap();
        assert_ne!(child.send("lead", "ping").await.unwrap(), 0);
        assert!(!dir.join("inbox.jsonl").exists());
        let msg = parent
            .recv(std::time::Duration::from_secs(1))
            .await
            .unwrap();
        assert_eq!(msg.messages[0].content_text(), "ping");
        drop(parent);
        assert!(crate::inbox::lookup(&dir).is_none());
    }

    #[test]
    fn identical_windows_replay_once_per_clear() {
        let c = Case::new("identical");
        let mut s = c.make("main");
        for _ in 0..2 {
            s.push_user("same");
            s.clear_window().unwrap();
        }
        s.save().unwrap();
        assert_eq!(s.compaction.windows[0], s.compaction.windows[1]);
        let back = c.open(&s.path);
        assert_eq!(back.compaction.events.len(), 2);
        assert_eq!(hist(&back), ["same", "same"]);
    }

    #[test]
    fn corrupt_shared_archive_recovers_the_entire_fork_window_twice() {
        let c = Case::new("shared-prefix");
        let mut parent = c.make("parent");
        parent.push_user("parent");
        let mut s = make_fork(&c, &parent);
        s.clear_window().unwrap();
        s.push_user("parent");
        s.push_user("child-q");
        s.clear_window().unwrap();
        s.save().unwrap();
        let block = &s.compaction.windows[0];
        assert_eq!(block, &s.compaction.windows[1]);
        fs::write(block, "[").unwrap();
        let back = c.open(&s.path);
        assert_eq!(hist(&back), ["parent", "child-q", "parent", "child-q"]);
        assert_eq!(fs::read_to_string(block).unwrap(), "[");
    }

    #[test]
    fn missing_windows_recover_in_order_including_fork_prefix() {
        let c = Case::new("missing");
        let mut parent = c.make("parent");
        parent.push_user("parent");
        let mut s = make_fork(&c, &parent);
        for q in ["second", "third", "live"] {
            s.clear_window().unwrap();
            s.push_user(q);
        }
        s.save().unwrap();
        let expected = hist(&s);
        for i in [0, 2] {
            fs::remove_file(&s.compaction.windows[i]).unwrap();
        }
        let mut back = c.open(&s.path);
        assert_eq!(hist(&back), expected);
        assert_eq!(back.ids.len(), back.messages.len());
        assert!(!s.compaction.windows[0].exists());
        assert!(back.messages[1].content_text().contains("parent"));
        back.clear_window().unwrap();
        back.save().unwrap();
        assert_eq!(hist(&c.open(&back.path)), expected);
    }

    #[test]
    fn turn_expansion_keeps_first_synthetic_user() {
        let c = Case::new("synthetic");
        let mut s = c.make("main");
        s.push_user("question");
        s.inject("test", "injected", false);
        s.push_message(Message::assistant("reply"));
        s.push_user("next");
        let expected = hist(&s);
        assert_eq!(s.compact(context::CompactMode::Turns).turns, 1);
        assert_eq!(hist(&s), expected);
        s.clear_window().unwrap();
        s.save().unwrap();
        let back = c.open(&s.path);
        assert_eq!(hist(&back), expected);
        assert!(back.history()[2].synthetic && back.history()[2].hidden);
    }

    #[test]
    fn staging_archive_survives_promotion() {
        let c = Case::new("promotion");
        let mut s = Session::staging(
            &c.0,
            LlmClient::new(&c.0).unwrap(),
            Registry::new(Default::default()),
        );
        s.push_user("before clear");
        s.clear_window().unwrap();
        let before = hist(&s);
        s.save().unwrap();
        let d = s.path.clone();
        drop(s);
        assert_eq!(before, hist(&c.open(&d)));
    }
    #[test]
    fn sparse_entry_ids_survive_new_messages() {
        let c = Case::new("sparse");
        let s = c.make("main");
        let path = s.path.join(crate::entry::FILE);
        crate::entry::create(&path, &s.journal.header).unwrap();
        crate::entry::append(
            &path,
            &crate::entry::Entry::Message {
                base: crate::entry::Base::new("e2", None),
                message: Message::user("one"),
            },
        )
        .unwrap();
        let mut back = c.open(&s.path);
        assert_eq!(back.journal.next_id(), "e3");
        back.push_user("two");
        back.push_message(Message::assistant("answer"));
        c.roundtrip(back);
    }

    #[test]
    fn mid_history_system_message_survives_reload() {
        let c = Case::new("mid-system");
        let mut s = c.make("main");
        s.push_messages(vec![
            Message::user("question"),
            Message::system("note"),
            Message::assistant("answer"),
        ]);
        c.roundtrip(s);
    }

    #[test]
    fn partial_tail_survives_next_append() {
        let c = Case::new("partial");
        let mut s = c.make("main");
        s.push_user("ok");
        s.save().unwrap();
        let d = s.path.clone();
        drop(s);
        fs::OpenOptions::new()
            .append(true)
            .open(d.join(crate::entry::FILE))
            .unwrap()
            .write_all(br#"{"type":"mess"#)
            .unwrap();
        let mut s = c.open(&d);
        s.push_user("after crash");
        c.roundtrip(s);
    }
    #[test]
    fn stale_writer_cannot_hide_saved_messages() {
        let c = Case::new("writers");
        let mut a = c.make("main");
        a.push_user("start");
        a.save().unwrap();
        let d = a.path.clone();
        let guard = a.announce_running().unwrap();
        let mut b = c.open(&d);
        assert!(b.announce_running().is_none());
        a.push_user("writer A");
        a.save().unwrap();
        b.push_user("writer B");
        let _ = b.save();
        drop(a);
        drop(b);
        drop(guard);
        let back = hist(&c.open(&d));
        assert!(back.iter().any(|m| m == "writer A"), "{back:?}");
    }
    #[test]
    fn compacted_turn_keeps_tool_history() {
        let c = Case::new("compact");
        let mut s = c.make("main");
        s.push_user("Q1");
        s.push_message(Message {
            role: "assistant".into(),
            reasoning_content: Some(String::new()),
            tool_calls: Some(vec![crate::llm::ToolCall {
                id: "t1".into(),
                kind: "function".into(),
                function: crate::llm::FunctionCall {
                    name: "read".into(),
                    arguments: r#"{"path":"x"}"#.into(),
                },
            }]),
            ..Default::default()
        });
        s.push_message(Message::tool_result("t1", "read", "result"));
        s.push_message(Message::assistant("answer"));
        s.push_user("Q2");
        assert_eq!(s.compact(context::CompactMode::Turns).turns, 1);
        c.roundtrip(s);
    }
    #[test]
    fn nested_fork_restores_grandparent() {
        let c = Case::new("nested");
        let mut p = c.make("parent");
        p.push_user("parent-q");
        p.push_message(Message::assistant("parent-a"));
        p.save().unwrap();
        let fork = |s: &Session, dir: &str| {
            let mut child = c.make(dir);
            let name = config::name_of(&s.path);
            child.fork_delta(
                &s.history(),
                Some((
                    crate::entry::Fork {
                        session: name.clone(),
                        path: "../..".into(),
                        entry: s.journal.leaf().unwrap().into(),
                    },
                    Some(name),
                )),
            );
            child
        };
        let mut ch = fork(&p, "parent/children/a");
        ch.push_user("child-q");
        ch.save().unwrap();
        let mut gr = fork(&ch, "parent/children/a/children/b");
        gr.push_user("grandchild-q");
        c.roundtrip(gr);
    }
    #[test]
    fn recheck_two_open_before_first_write() {
        let c = Case::new("new");
        let path = c.0.storage.root.join("shared");
        let open = || {
            Session::open(
                &path,
                &c.0,
                LlmClient::new(&c.0).unwrap(),
                Registry::new(Default::default()),
            )
            .unwrap()
        };
        let mut a = open();
        let mut b = open();
        a.push_user("A");
        a.save().unwrap();
        b.push_user("B");
        let result = b.save();
        assert!(result.is_err(), "第二个写入者必须重新加载");
        let after = hist(&c.open(&path));
        assert!(
            after.iter().any(|m| m == "A"),
            "after={after:?}, second save={result:?}"
        );
    }
    fn tail_check(tag: &str, tail: &[u8]) {
        let c = Case::new(tag);
        let mut s = c.make("main");
        s.push_user("ok");
        s.save().unwrap();
        let d = s.path.clone();
        drop(s);
        let path = d.join(crate::entry::FILE);
        let mut f = fs::OpenOptions::new().append(true).open(&path).unwrap();
        if tail.is_empty() {
            f.set_len(f.metadata().unwrap().len() - 1).unwrap();
        } else {
            f.write_all(tail).unwrap();
        }
        drop(f);
        let mut s = c.open(&d);
        s.push_user("new");
        c.roundtrip(s);
    }
    #[test]
    fn recheck_no_newline() {
        tail_check("no-eol", b"");
    }
    #[test]
    fn recheck_partial_utf8() {
        tail_check("utf8", b"{\"content\":\"\xe4\xb8");
    }
    #[test]
    fn recheck_nested_tail() {
        tail_check(
            "nested-eof",
            br#"{"type":"message","message":{"role":"user","content":"end"}"#,
        );
    }
    fn add_step(s: &mut Session, id: &str, body: &str) {
        s.push_message(Message {
            role: "assistant".into(),
            reasoning_content: Some(String::new()),
            tool_calls: Some(vec![crate::llm::ToolCall {
                id: id.into(),
                kind: "function".into(),
                function: crate::llm::FunctionCall {
                    name: "read".into(),
                    arguments: r#"{"path":"x"}"#.into(),
                },
            }]),
            ..Default::default()
        });
        s.push_message(Message::tool_result(id, "read", body));
    }
    #[test]
    fn recheck_tool_only() {
        let mut c = Case::new("tool");
        c.0.compaction.as_mut().unwrap().tool = Some(config::ToolCompaction {
            head: 1,
            tail: 1,
            keep_last_steps: 1,
        });
        let mut s = c.make("main");
        s.push_user("Q");
        add_step(&mut s, "t1", "abc\nsecret middle\nxyz");
        add_step(&mut s, "t2", "done");
        s.push_message(Message::assistant("A"));
        assert_eq!(s.compact(context::CompactMode::Tools).tools, 1);
        c.roundtrip(s);
    }
    #[test]
    fn recheck_staging_model_text() {
        let c = Case::new("promote");
        let mut s = Session::staging(
            &c.0,
            LlmClient::new(&c.0).unwrap(),
            Registry::new(Default::default()),
        );
        s.push_user("Q");
        s.push_message(Message::assistant("reply"));
        s.push_user("Q2");
        assert_eq!(s.compact(context::CompactMode::Turns).turns, 1);
        s.save().unwrap();
        let back = c.open(&s.path);
        let msg = &back.messages[2];
        let path = msg.compaction.as_ref().unwrap().path().unwrap();
        assert!(Path::new(path).exists());
        assert!(
            msg.content_text().contains(path),
            "text={:?}, expected path={path}",
            msg.content_text()
        );
    }
    fn make_fork(c: &Case, p: &Session) -> Session {
        let mut ch = c.make("parent/children/a");
        ch.fork_delta(
            &p.history(),
            Some((
                crate::entry::Fork {
                    session: "parent".into(),
                    path: "../..".into(),
                    entry: p.journal.leaf().unwrap().into(),
                },
                Some("parent".into()),
            )),
        );
        ch.push_user("child-q");
        ch
    }
    #[test]
    fn recheck_fork_tool() {
        let c = Case::new("fork-tool");
        let mut p = c.make("parent");
        p.push_user("parent-q");
        add_step(&mut p, "t1", "parent-tool");
        p.push_message(Message::assistant("parent-a"));
        p.save().unwrap();
        c.roundtrip(make_fork(&c, &p));
    }
    #[test]
    fn recheck_fork_archived() {
        let c = Case::new("fork-archive");
        let mut p = c.make("parent");
        p.push_user("parent-q");
        p.push_message(Message::assistant("parent-a"));
        p.clear_window().unwrap();
        p.save().unwrap();
        c.roundtrip(make_fork(&c, &p));
    }
    #[test]
    fn recheck_reader_does_not_truncate_live_writer() {
        let c = Case::new("live-writer");
        let mut s = c.make("main");
        s.push_user("ok");
        let _lease = s.announce_running().unwrap();
        let path = s.path.join(crate::entry::FILE);
        let mut f = fs::OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(br#"{"type":"mess"#).unwrap();
        let before = fs::read(&path).unwrap();
        let _ = crate::entry::read(&path);
        assert_eq!(fs::metadata(&path).unwrap().len(), before.len() as u64);
    }

    #[test]
    fn simultaneous_saves_have_exactly_one_winner() {
        let c = Case::new("race");
        let mut first = c.make("main");
        first.push_user("start");
        first.save().unwrap();
        let path = first.path.clone();
        let barrier = std::sync::Barrier::new(2);
        let (a, b) = (c.open(&path), c.open(&path));
        let write = |mut s: Session, text: &str| {
            // 先在两个独立快照上生成同一编号，再同时提交。
            s.persist.autosave = false;
            s.push_user(text);
            barrier.wait();
            s.save().is_ok()
        };
        let (a, b) = std::thread::scope(|scope| {
            let left = scope.spawn(|| write(a, "A"));
            let right = scope.spawn(|| write(b, "B"));
            (left.join().unwrap(), right.join().unwrap())
        });
        assert_ne!(a, b);
        assert_eq!(hist(&c.open(&path)), ["start", if a { "A" } else { "B" }]);
    }

    #[test]
    fn promoted_nested_history_remains_expandable() {
        let mut c = Case::new("nested-archive");
        c.0.compaction.as_mut().unwrap().tool = Some(config::ToolCompaction {
            head: 1,
            tail: 1,
            keep_last_steps: 1,
        });
        let mut s = Session::staging(
            &c.0,
            LlmClient::new(&c.0).unwrap(),
            Registry::new(Default::default()),
        );
        s.push_user("Q1");
        add_step(&mut s, "t1", "first\noriginal\nlast");
        add_step(&mut s, "t2", "second");
        s.push_message(Message::assistant("A1"));
        s.push_user("Q2");
        let stats = s.compact(context::CompactMode::Auto);
        assert_eq!((stats.tools, stats.turns), (1, 1));
        s.clear_window().unwrap();
        s.save().unwrap();
        let back = c.open(&s.path);
        let history = hist(&back).join("\n");
        assert!(history.contains("original"), "{history}");
        assert!(!history.contains(".staging"), "{history}");
        assert!(!back.messages[1].content_text().contains(".staging"));
    }

    #[test]
    fn fork_point_is_stable_across_parent_and_child_clear() {
        let c = Case::new("fork-clear");
        let mut parent = c.make("parent");
        parent.push_user("before");
        parent.save().unwrap();
        let mut child = make_fork(&c, &parent);
        child.save().unwrap();
        parent.push_user("after");
        parent.clear_window().unwrap();
        parent.save().unwrap();
        let mut child = c.open(&child.path);
        assert_eq!(hist(&child), ["before", "child-q"]);
        child.clear_window().unwrap();
        c.roundtrip(child);
    }
}
