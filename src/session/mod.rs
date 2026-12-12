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
//!   - 首次 `save` 才建目录；**只追加**（`saved` 游标），只有 `reset` / `seed_history` 这种
//!     「无法用 entry 表达」的改动才压实重写；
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
use crate::config::{self, Config};
use crate::context;
use crate::llm::{
    ChunkEvent, Compaction, Content, Delivered, LlmClient, LlmError, LlmResult, Message, Purpose,
    RequestOptions, ToolCall, UsageTracker,
};
use crate::state::SessionState;
use crate::sync::LockExt;
use crate::tools::{self, Attachment, Ctx, Registry, Status, ToolHandle, ToolOutput};

/// 回合事件（定义已搬去 [`crate::event`]；这里再导出，`pie::session::TurnEvent` 路径不变）。
pub use crate::event::TurnEvent;
use crate::event::{Event, EventBus, SessionEvent, Subscription};

/// 模型请求失败时补进历史的那条 assistant 消息的前缀（与 `cancel::CANCEL_TEXT` 同款用途：
/// 让「回合没产出」这件事在历史里留下一条**能认出来**的 assistant 消息，而不是留个悬空提问）。
pub(crate) const ERROR_TURN_PREFIX: &str = "[请求失败] ";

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
    User(&'a str),
    /// **原样追加**一批消息（`Chat::chat(Prompt::Messages([..]))` 与"注入历史"用）。
    /// 只校验过"内部自洽"（见 `pie::validate_batch`）：尾部挂着未回应的 `tool_calls` 是合法的，
    /// agent loop 会先把那批工具跑完再继续。
    Messages(Vec<Message>),
    Retry,
}

impl TurnInput<'_> {
    /// `turn_start` 事件里的 `input`（重试没有新的用户输入 → 空串，不编一个假的提问）。
    fn event_input(&self) -> String {
        match self {
            Self::User(text) => text.to_string(),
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
pub(crate) const STAGING_DIR: &str = ".staging";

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
/// 三个字段的生命周期完全一致（`load` 一起重建、`save`/`rebuild_journal` 一起用、
/// `maybe_compact_tracked` 一起改），所以住一个结构里。
#[derive(Debug, Clone, Default)]
pub struct CompactionState {
    /// 已发生的压缩事件（每条落盘成 `custom{compaction_event}`；复盘 / 窗口登记靠它）。
    pub events: Vec<context::CompactEvent>,
    /// 历史窗口块（会话级压缩产出）：由 `custom{compaction_event}` 里的 `Session` 变体重建。
    pub windows: Vec<PathBuf>,
    /// 水位（[`Session::usage`] 的 `prompt_tokens`）**已经过时**：自上次 API 上报以后发生过压缩。
    ///
    /// 压缩是「换表示」（轮次原文落盘 + 指针/摘要），**服务端报告的那个数不会跟着变** ——
    /// 拿旧数字再判一次水位就会立刻再压一次。所以压缩 / `/clear` 之后一律**先等一次新上报**。
    watermark_stale: bool,
}

/// 落盘状态：能不能丢 / 要不要自动写 / 要不要整份重写 / 写到第几条。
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
    /// 视图被**就地改过**（`reset` / 前置历史 / 换目录）→ 下次 `save` 整份重写（压实）。
    ///
    /// 压缩**不**走这条：它落成 `compaction` 条目（投影已实现，见 `entry.rs`），日志仍然只追加。
    dirty: bool,
    /// 已经落盘的 entry 条数（只追加的游标）。
    saved: std::sync::atomic::AtomicUsize,
}

/// 附件登记：会话内副本的 `file_id` 缓存 + 文档预算流水。
///
/// **运行时数据、不落盘**：能从 `GET /files` 重建（见 [`Session::sync_files`]），丢了只是重传一次。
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
/// `push_compaction_ops` / `record` / `load` / `rebuild_journal` / `/clear` / fork …），漏一个就是
/// **读到旧历史**，而且以后新加一条写入路径还得记得回来补一行。锚点是从会话状态**现取**的
/// （[`Session::history_key`]）：只要历史真的变了，这里面至少有一项跟着变。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct HistoryKey {
    /// 日志条数：所有追加（消息 / 压缩记账 / 注入 / 标题 / 用量）都会 +1。
    entries: usize,
    /// 压缩事件数（工具级 / 轮次级 / 会话级）：**比 entries 更准** —— 压实会重排 entry
    /// （条数可能不变甚至变少），事件流水只增。
    compactions: usize,
    /// fork 前缀条数：父前缀**不进日志**（真相在父文件里），只有视图里有。
    prefix_len: usize,
    /// 视图条数：`/clear` 的 `reset()`（truncate）与 `fork_delta()` 只动视图、不动日志。
    messages: usize,
    /// 就地改视图的次数：`sanitize_history`（空 assistant 换占位）/ 附件降级 ——
    /// **内容变了但没有新 entry**，只能靠这个计数器（[`Session::view_rev`]）记。
    revisions: u64,
}

#[derive(Debug)]
pub struct Session {
    /// 会话**目录**（`<root>/sessions/<id>/`）：真相 `session.jsonl` 住在它下面，
    /// 也是 `save` 的默认目标（**首次 save 才真正建出来**）。
    ///
    /// 暂存会话（[`Session::staging`]）的路径在 `<sessions>/.staging/<id>/` ——
    /// 写法**一模一样**（压缩 / spill / 租约 / 收件箱全照常），只是 `durable == false`：
    /// `save()` 会把它 `rename` 到 `<sessions>/<id>/`（“提升”），而 `Drop` 时没提升的会被删。
    pub path: PathBuf,
    /// 落盘状态：能不能丢 / 要不要自动写 / 要不要整份重写 / 写到第几条。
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
    /// **收件箱**：别的 agent / 跨进程客户端给这个会话递的话（见 [`crate::inbox`]）。
    ///
    /// 住在 `Arc` 里 → 锁外也能投递（`push` 不需要 `&mut Session`）；每步开头由
    /// [`Session::drain_inbox`] 取走、变成带 `source` 的 user 消息。
    /// **和 `Cancel` 分工**：`stop` / Esc 走 `Cancel`（立即），递话走这里（回合边界）。
    pub inbox: crate::inbox::Inbox,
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
    model_infos: Option<Vec<crate::llm::ModelInfo>>,
    /// 当前模型的能力信息是否已解析（一次会话一次；`/model` 换模型时清掉重来）。
    model_info_resolved: bool,
    /// 事件出口（订阅 / 广播）。**私有**：对外只经 [`Session::on`] 订阅（内部 `aturn` 自己 emit）。
    bus: EventBus,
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
    /// 会话结束（与 [`SessionEvent::Start`] 对应）：广播 [`SessionEvent::Close`]。
    ///
    /// （以前还要删 `/tmp/pie-transcript-*` 的转录快照 —— 那套影子文件已经删了，
    ///  `exec` 直接读活的 `session.jsonl`。）
    ///
    /// ⚠ 发事件的是 drop 的那条线程（TUI 主线程 / 绑定回收对象那条）—— 监听者里同样别阻塞。
    fn drop(&mut self) {
        crate::inbox::unroute(&self.path);
        // **没提升的暂存会话用完就丢**：目录（连同 `context/` spill、`files/` 副本、`children/`）
        // 一起删。提升过的（`durable = true`，或本来就是普通会话）不动。
        if !self.persist.durable && self.path.exists() {
            let _ = std::fs::remove_dir_all(&self.path);
        }
        self.bus.send(
            Event::Session(SessionEvent::Close {
                id: config::name_of(&self.path),
            }),
            None,
        );
    }
}

/// 「思考」计时：实时视图里那行 `• Thought for 3.4s` 的来源。
///
/// 口径与 TUI 的 `settle_thought` **一致**：**首个 reasoning 增量**起算、**首个正文增量**停下
/// （中途插进来的工具调用不算停）。量到的毫秒数写进本回合的 assistant 消息（`thought_ms`，
/// 只进会话文件），退出再 `pie -r` 回来才还原得出这一行——`reasoning_content` 只说"思考过"，
/// 没说是多久。非流式没有增量事件 → 量不到（实时视图那边同样不显示这行）。
/// 「问一次模型」的产物：答复正文 + 这一批工具调用（`run_turn` 只用这两样）。
struct StepResult {
    answer: Option<String>,
    tool_calls: Vec<ToolCall>,
}

#[derive(Default)]
struct ThoughtClock {
    started: Option<std::time::Instant>,
    ms: Option<u64>,
}

impl ThoughtClock {
    fn on(&mut self, ev: &TurnEvent) {
        match ev {
            TurnEvent::ReasoningDelta { .. } => {
                self.started.get_or_insert_with(std::time::Instant::now);
            }
            TurnEvent::ContentDelta { .. } => {
                if let Some(start) = self.started.take() {
                    self.ms = Some(start.elapsed().as_millis() as u64);
                }
            }
            _ => {}
        }
    }

    /// 取走本次量到的时长（写完那条 assistant 消息后就清空，下一个 model call 重新量）。
    fn take_ms(&mut self) -> Option<u64> {
        self.ms.take()
    }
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

    /// 标记“视图被就地改过 → 下次 `save` 整份重写”（接管子会话这类改 header 的场合用）。
    pub fn mark_dirty(&mut self) {
        self.persist.dirty = true;
    }

    /// 已经**提升**（活过进程）了吗？`false` = 还在 `.staging/` 里，`Drop` 就删。
    pub fn is_durable(&self) -> bool {
        self.persist.durable
    }

    /// 拉取端点可用模型 id 并缓存（`/model` 的候选列表；失败不动旧缓存）。
    ///
    /// ⚠ 暂时只有单测在读它：入口是交互层（`/model`），一次性 CLI 用 `--models`。
    #[allow(dead_code)]
    pub async fn models(&mut self) -> Result<Vec<String>, LlmError> {
        let infos = self.llm.fetch_models().await?;
        self.model_infos = Some(infos); // 顺手把能力信息留下（窗口 / 输出上限 / 思考档位）
        self.apply_model_info();
        Ok(self.model_ids().unwrap_or_default())
    }

    /// 可用模型 id（`/model` 的候选）：从 `model_infos` **派生**，不再单独存一份。
    pub fn model_ids(&self) -> Option<Vec<String>> {
        self.model_infos
            .as_ref()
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
        self.model_info_resolved = true;
        // **显式配了 `context_window` 就不为它多发一次请求**（省一次往返，也让测试里的
        // 假端点不用多伺候一个连接）。`auto` 才问服务端；其能力信息一旦到手（比如 TUI
        // 启动时 `/model ` 候选已经拉过）就顺手用上。
        if self.config.context_window.is_none() && self.model_infos.is_none() {
            // 走**同一条**拉取路径（`models()` 顺便 `apply_model_info`），别两份实现
            if let Err(e) = self.models().await {
                crate::notice::warn(format!(
                    "拉模型能力失败（窗口 / max_tokens 上限用配置里的）：{e}"
                ));
                return;
            }
        }
        // 有信息才应用：显式配了 `context_window` 且从没拉过 → 什么也不做（也不再告警，
        // 否则每次启动都会说“端点没列出模型”，而它是我们根本没问）
        if self.model_infos.is_some() {
            self.apply_model_info();
        }
    }

    /// 把已拉到的 `GET /models` 条目应用到当前模型（窗口 / 输出上限 / 告警）。
    ///
    /// 幂等：没有当前模型那条就什么都不做。`models()` 拉到之后也会调它（TUI 启动那条路）。
    fn apply_model_info(&mut self) {
        let model = self.llm.model.clone();
        let Some(info) = self
            .model_infos
            .as_ref()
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
            .model_infos
            .as_ref()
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
            if !out.iter().any(|seen| *seen == level) {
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
            self.bus.send(
                Event::Session(SessionEvent::ModelChanged {
                    previous,
                    current: name.to_string(),
                }),
                None,
            );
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
            self.log_llm_change();
        }
    }

    /// **打开一个会话目录**：已经有会话就 [`Session::load`]，没有就 [`Session::new`]（空会话）。
    ///
    /// 这是“不关心第一次还是第 N 次”的入口；要断言状态就用 `load`（必须在）/ `new`
    /// （必须空）。注意裸 `new` **不查撞车**（同目录再 new 会把两条 header 追进同一个文件），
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
    fn materialize_fork(
        &mut self,
        dir: &Path,
        prefix_ids: &mut Vec<Option<String>>,
    ) -> Result<(), String> {
        let Some(fork) = self.journal.header.fork.clone() else {
            return Ok(());
        };
        let parent_dir = dir.join(&fork.path);
        let parent_log = crate::entry::read(&parent_dir.join(crate::entry::FILE)).map_err(|e| {
            format!(
                "父会话读不出来（fork 点 {} 在 {}）：{e}",
                fork.entry,
                parent_dir.display()
            )
        })?;
        let parent_proj =
            crate::entry::project(&parent_log, Some(&fork.entry)).map_err(|e| {
                format!(
                    "fork 点 {} 已不在父会话里（父可能被压缩/压实过）：{e} \n  → 改用 Inherit::Brief（蒸馏经验），或重开一段对话",
                    fork.entry
                )
            })?;
        let mut prefix: Vec<Message> = Vec::new();
        for (m, id) in parent_proj.messages.into_iter().zip(parent_proj.ids) {
            if m.role == "system" {
                continue;
            }
            prefix.push(m);
            prefix_ids.push(id);
        }
        self.prefix_len = prefix.len();
        self.messages.splice(1..1, prefix);
        Ok(())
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
        session.load_legacy_meta(dir);
        // 消息来源：**v3 走 entry 流**（`session.jsonl`）；老会话（`messages.jsonl`）兜底读，
        // 下一次 `save` 就会把真相层重建成 entry 流。
        let log_path = dir.join(crate::entry::FILE);
        let mut restored: Vec<Message> = Vec::new();
        let mut restored_ids: Vec<Option<String>> = Vec::new();
        let mut prefix_ids: Vec<Option<String>> = Vec::new();
        let mut skipped: Vec<String> = Vec::new();
        if log_path.exists() {
            let journal = crate::entry::read(&log_path)?;
            let proj = crate::entry::project(&journal, None)?;
            session
                .persist
                .saved
                .store(journal.entries.len(), std::sync::atomic::Ordering::Relaxed);
            if session.title.is_none() {
                session.title = proj.title.clone();
            }
            session.journal = journal;
            // 水位在 `-r` 回来之后还算不算数：日志里“压缩”出现在**最后一次用量上报之后**
            // → 那个上报数是压缩前量的，拿它判水位会一 resume 就再压一次。
            let (mut last_usage, mut last_compact) = (None, None);
            for (i, e) in session.journal.entries.iter().enumerate() {
                match e {
                    crate::entry::Entry::Usage { .. } => last_usage = Some(i),
                    crate::entry::Entry::Compaction { .. }
                    | crate::entry::Entry::CompactionEvent { .. } => last_compact = Some(i),
                    _ => {}
                }
            }
            session.compaction.watermark_stale = matches!(
                (last_compact, last_usage),
                (Some(c), Some(u)) if c > u
            );
            // system prompt 一律按当前配置重建（历史里那份会过时，见 `save` 的注释）
            let mut msgs = Vec::with_capacity(proj.messages.len());
            for (m, id) in proj.messages.into_iter().zip(proj.ids) {
                if m.role == "system" {
                    continue; // system 按当前配置重建，不沿用旧的
                }
                msgs.push(m);
                restored_ids.push(id);
            }
            restored = msgs;
            // fork-delta：父前缀住在**父会话文件**里 → 按 header.fork 物化到那个点
            session.materialize_fork(dir, &mut prefix_ids)?;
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
        // 防御二：**只剪尾巴**；中间的坏消息就地修，绝不连坐。
        //
        // 坏消息两种：空 assistant（断流只剩半条回复）与 `[请求失败] …`（`push_error_turn` 的本地记账）。
        //
        // 尾巴上的：它们就是「这一轮没跑完」的残渣，剪掉（与 `drop_error_turns` 同口径）。
        while restored
            .last()
            .is_some_and(|m| m.is_empty_assistant() || is_error_turn(m))
        {
            restored.pop();
            restored_ids.pop();
        }
        // 中间的：**不能截断**。老版本这里是「从第一条坏消息起截断到尾巴」，依据是
        // “坏消息只会出现在尾巴上” —— 而那条不变式只对**内存里的视图**成立：`sanitize_history`
        // 会摘掉尾部的记账消息，可真相层是 append-only 的，那条 entry 永远在文件里，下次载入
        // 又被投影回来。于是**一次断流/一次失败，就把之后真实聊过的几十条全丢了**
        // （2026-11-23 实测：第 718 条一个 `[请求失败]`，其后的对话被一起抹掉）。
        // 现在：空 assistant 换成占位（否则每轮都撞 400），`[请求失败]` 原样留着（有正文，合法）。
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
        // 用户轮数：`synthetic` 的（注入的图片消息，role 也是 user）不算轮次；
        // fork 前缀里的也算（它同样是这段对话的"问过几句"）
        session.turn_count = restored
            .iter()
            .filter(|m| m.role == "user" && !m.synthetic)
            .count()
            + session.messages[1..1 + session.prefix_len]
                .iter()
                .filter(|m| m.role == "user" && !m.synthetic)
                .count();
        if session.title.is_none() {
            // 旧文件没有 title：从首个用户消息补（不立刻写回，下次 save 就带上了）
            session.title =
                restored
                    .iter()
                    .find(|m| m.role == "user")
                    .and_then(|m| match &m.content {
                        Some(Content::Text(t)) => first_line(t),
                        _ => None,
                    });
        }
        // 文件里的旧 system（提示词 / 窗口摘要）都已丢掉 → 按 `windows` 列表**重建**窗口摘要：
        // 摘要文本随 `head/tail` 配置与提示词变化，重建比留着旧的更准。
        let window_summaries = session.window_summary_messages();
        let window_count = window_summaries.len();
        session.messages.extend(window_summaries);
        session.messages.extend(restored);
        // 视图的 entry id 表（压缩记账要用）：system + 父前缀 + 窗口摘要（None）+ 自己的
        let mut ids: Vec<Option<String>> = Vec::with_capacity(session.messages.len());
        ids.push(session.journal.entries.first().map(|e| e.id().to_string()));
        ids.extend(prefix_ids);
        ids.extend(std::iter::repeat_n(None, window_count));
        ids.extend(restored_ids);
        ids.resize(session.messages.len(), None); // 老格式（v1）没有 id → 补 None
        session.ids = ids;
        // 工具 / 扩展状态：从 `custom` 条目重放（exec 追加聚合、`tool:*` 覆盖）
        session.replay_custom();
        // 重放出来的是"日志里那份"（`system` patch 折叠的结果）→ 它就是基线：
        // 下面按配置重建时，两者的差别会被记成一条新 patch（对齐 pi：转录记它有的，配置是期望值，
        // 差别追加成 patch）。
        session.system.logged = Some(system_state(&session.system.prompt));
        session.sync_system(SystemSync::Full);
        Ok(session)
    }

    /// 按 `self.compaction.windows` 生成历史窗口的摘要 system 消息（`compaction.session` 关掉就不生成）。
    fn window_summary_messages(&self) -> Vec<Message> {
        let Some(session_config) = self
            .config
            .compaction
            .as_ref()
            .and_then(|c| c.session.as_ref())
        else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for block in &self.compaction.windows {
            if !block.exists() {
                continue; // 窗口块没了（被 gc 清掉？）→ 不硬塞死链
            }
            let mut msg = Message::system(context::build_window_summary(
                block,
                session_config.head,
                session_config.tail,
            ));
            // 重建窗口摘要时条数已不可知（块里的归档件才是真相）→ `folded: None`
            msg.compaction = Some(Compaction::session(block.as_path(), None));
            out.push(msg);
        }
        out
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
            if m.role == "user" && !m.synthetic {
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
    /// ⚠ 只影响**接下来**的请求；已经发出去的历史不会被改写（压缩 / 缓存都还按原样）。
    pub fn set_cwd(&mut self, dir: &Path) {
        let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
        self.config.cwd = Some(dir);
        if !self.system.prompt.is_verbatim() {
            self.sync_system(SystemSync::Full);
        }
    }

    /// TUI 的 `/cd`：真 `chdir` 之后把新目录交给 [`Session::set_cwd`]。
    ///
    /// 数据根**不动**（会话目录、黑板都留在 attach 时那个作用域根）：切目录只是换个干活的地方，
    /// 把历史 / 黑板一起搬走会让人找不到刚才那些 task。
    ///
    /// 这里读的必须是**进程 cwd**（刚 chdir 过，它就是新目录；会话级 cwd 还是旧的）。
    /// `current_dir()` 失败（目录被删）时退回 `"."`：与 [`Config::effective_cwd`] 同一个兜底口径 ——
    /// 空 `PathBuf` 交给 `set_cwd` 会变成“没给目录”，`"."` 至少还是“当前目录”。
    pub fn resync_after_cd(&mut self) {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        self.set_cwd(&cwd);
    }

    /// 当前 system prompt 的**整份**落盘快照（只在 `rebuild_journal` 压实重建时用：
    /// 压实后旧的 patch 都没了，需要一条全量当新基线）。
    fn system_entry(&self) -> Option<crate::entry::Entry> {
        let (verbatim, sections) = system_state(&self.system.prompt);
        Some(crate::entry::Entry::System {
            base: crate::entry::Base::new("", None),
            verbatim,
            sections: sections
                .into_iter()
                .map(|(name, text)| crate::config::Section { name, text })
                .collect(),
            text: None,
        })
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
    fn take_title(&mut self, text: &str) {
        if self.title.is_some() {
            return;
        }
        self.title = first_line(text);
        if let Some(t) = self.title.clone() {
            self.record(crate::entry::Entry::Title {
                base: crate::entry::Base::new("", None),
                title: t,
                auto: true,
            });
        }
    }

    /// 把父的**前缀**装进来（`Pie::fork` 的内部实现，**不对外**）。
    ///
    /// - `fork = Some((点, 父 id))`：fork-delta —— 只记"我从父的哪个 entry 长出来"，父历史留在父文件里；
    /// - `fork = None`：退化内联复制（父没有落盘文件可指）—— 前缀无法用 entry 表达，`dirty` 置真 → 下次 save 压实。
    ///
    /// 只收 `user` / `assistant` 的**文本**：`system` 是会话自己的（不能有两条），
    /// 工具消息丢掉（前缀里没有配对的 `tool_calls`，原样回传会被服务端 400）。
    /// 插在现有 system 之后、其余消息之前；`turn_count` 按 user 条数累加。
    pub(crate) fn fork_delta(
        &mut self,
        history: &[Message],
        fork: Option<(crate::entry::Fork, Option<String>)>,
    ) {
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
            seeded.push(if m.role == "assistant" {
                Message::assistant(text)
            } else {
                Message::user(text)
            });
        }
        if seeded.is_empty() && fork.is_none() {
            return;
        }
        self.turn_count += seeded.iter().filter(|m| m.role == "user").count();
        let at = usize::from(self.messages.first().is_some_and(|m| m.role == "system"));
        let n = seeded.len();
        self.messages.splice(at..at, seeded);
        self.ids.splice(at..at, std::iter::repeat_n(None, n));
        match fork {
            Some((point, parent)) => {
                self.prefix_len = n;
                self.journal.header.fork = Some(point);
                self.journal.header.parent = parent.map(|session| crate::entry::Parent { session });
                self.persist.dirty = false; // 前缀不落盘，自己的 entry 流里没有待写的东西
            }
            // 内联复制的历史没有对应 entry（它是"压进来的一段"）→ 压实后才有
            None => self.persist.dirty = true,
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
        self.record(crate::entry::Entry::CustomMessage {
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
        self.push_injected(msg);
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
                    details: None,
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
    fn push_injected(&mut self, message: Message) {
        self.push_view(message, None);
    }

    /// 把一条消息挂进视图 + 广播事件（真相层由调用方负责）。
    fn push_view(&mut self, message: Message, id: Option<String>) {
        let event = TurnEvent::Message {
            message: message.clone(),
        };
        self.messages.push(message);
        self.ids.push(id);
        self.bus.send(Event::Turn(event), None);
    }

    /// 订阅本会话的事件（`name`：`"*"` = 全部，其余 = 只要这一类，见 [`Event::name`]）。
    /// 返回的凭据 **drop 即退订**。
    ///
    /// 回调返回 `Ok(())` = 通过、`Err(理由)` = **否决**；后者只对「动作前」的事件有含义
    /// （现在只有 `tool_call`，见 [`Event`] 与 `Session::tool_call`）——纯观察者写 `Ok(())` 就行。
    ///
    /// ⚠ 监听者跑在**发事件的那条线程**上，`aturn` 期间 Session 还正被 `&mut` 借用 ——
    /// 所以监听者里别阻塞、更别碰同一个 `Session`（要异步就自己往 channel 里丢）。
    pub fn on(
        &self,
        name: &str,
        listener: impl Fn(&Event) -> Result<(), String> + Send + Sync + 'static,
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
        .with_transcript(self.transcript_for_tools())
        .in_session_opt(Some(self.path.as_path()))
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
    ///   - `parallel_tools`：同一批 `tool_calls` 是否**并发**执行；`None` = 跟随 `config.parallel_tools`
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
            TurnInput::User(input),
            max_steps,
            parallel_tools,
            request_options,
        )
        .await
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
        // 当前模型的能力信息（窗口 / 输出上限 / 思考档位）：一次会话解析一次，
        // 放在 TurnStart 之前 —— 压缩水位与 `max_tokens` 都要用它。
        self.resolve_model_info().await;
        // 取消信号是**会话级**的（不是形参）：新回合从「未取消」开始。
        self.cancel.reset();
        // 先把出口 clone 出来（`EventBus` 内部是 `Arc`）：之后就不必再借 `self`。
        let bus = self.bus.clone();
        bus.send(
            Event::Session(SessionEvent::TurnStart {
                input: input.event_input(),
            }),
            None,
        );
        let result = self
            .aturn_inner(input, max_steps, parallel_tools, request_options)
            .await;
        // 回合收尾：把本轮新增的工具状态（exec 代码块 / 画布图 / 插件 state）写进日志。
        // 成功失败都做 —— 工具跑过就有状态，不能因为这一轮报错就丢。
        self.flush_custom_state();
        let (answer, error) = match &result {
            Ok(answer) => (answer.clone(), None),
            Err(e) => (String::new(), Some(e.to_string())),
        };
        bus.send(
            Event::Session(SessionEvent::TurnDone {
                answer,
                error,
                elapsed_ms: started.elapsed().as_millis() as u64,
            }),
            None,
        );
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
            TurnInput::User(text) => self.push_user(text),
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
        // 压缩事件先攒在本地（`self.messages` 这会儿正被借出去跑回合）→ 回合末并进字段
        let mut compacted: Vec<context::CompactEvent> = Vec::new();

        // 配置值拷出来（不长期借 `self.config`：后面还要 `&mut self` 做注入/降级）
        // 流式与否是**请求的属性**（`RequestOptions::stream()`：`None` = 客户端默认，即流式）——
        // 这里只问它一次，用来决定「非流式时要不要补一条 `Answer` 事件」。
        let use_stream = request_options.stream();
        // `parallel_tools: None` = 跟随配置
        let use_parallel = parallel_tools.unwrap_or(self.config.parallel_tools);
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
        // 「思考」计时：见 [`ThoughtClock`]（量到的毫秒数会写进本回合的 assistant 消息）
        let mut clock = ThoughtClock::default();
        let mut cancelled = false;
        loop {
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
                // 达到步数上限：不再问模型，把历史里最后一段非空 assistant 文本当最终答复
                answer = self.messages.iter().rev().find_map(|m| match &m.content {
                    Some(Content::Text(t)) if m.role == "assistant" && !t.trim().is_empty() => {
                        Some(t.clone())
                    }
                    _ => None,
                });
                if !use_stream {
                    bus.send(
                        Event::Turn(TurnEvent::Answer {
                            text: answer.clone().unwrap_or_default(),
                        }),
                        None,
                    );
                }
                done = true;
                break;
            }
            steps += 1;

            // 请求前：拿上一次 API 上报的水位判一次（本次会话还没发过请求 → 不压）
            let (_stats, mut events) = self.maybe_compact_tracked();
            send_compacted(&bus, &events);
            compacted.append(&mut events);

            // 历史尾巴挂着**悬空的 tool_calls**（`-r` 断在工具执行中途 / 调用方注入的历史）
            // → 先把这批工具跑完再问模型。不补的话下一个请求必 400（实测：
            // `insufficient tool messages following…`）。
            // ⚠ 这**真的会执行工具**（`bash` 会真跑），所以先打一条 warn 说明来历。
            if let Some(calls) = self.pending_tool_calls() {
                crate::notice::warn(format!(
                    "历史里有 {} 个还没执行的 tool_call：先补跑这批工具（不是新任务）",
                    calls.len()
                ));
                if self
                    .run_tool_batch(&calls, use_parallel, &mut compacted)
                    .await
                {
                    cancelled = true;
                    break;
                }
                continue; // 回到顶部重新判水位 / 步数
            }

            // 问一次模型（含三类“可自愈”错误的补救 + 记账 + 落历史）——见 `model_step`
            let step = match self
                .model_step(&mut clock, request_options, &bus, &mut compacted, &effort)
                .await
            {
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
                    bus.send(
                        Event::Turn(TurnEvent::Answer {
                            text: answer.clone().unwrap_or_default(),
                        }),
                        None,
                    );
                }
                done = true;
                break;
            }

            // —— 一批工具调用：并发（默认）或按模型返回顺序串行
            if self
                .run_tool_batch(&step.tool_calls, use_parallel, &mut compacted)
                .await
            {
                cancelled = true;
                break;
            }
        }

        // 会话级压缩（level 3）产出的窗口块 → 登记进 `self.compaction.windows`
        self.compaction
            .windows
            .extend(compacted.iter().filter_map(|e| match e {
                context::CompactEvent::Session { path, .. } => Some(path.clone()),
                _ => None,
            }));
        self.compaction.events.append(&mut compacted);

        if cancelled {
            // 历史里留一条终止消息，并把它当本轮答复
            self.push_message(Message::assistant(CANCEL_TEXT));
            if !use_stream {
                bus.send(
                    Event::Turn(TurnEvent::Answer {
                        text: CANCEL_TEXT.to_string(),
                    }),
                    None,
                );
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
        clock: &mut ThoughtClock,
        request_options: RequestOptions<'_>,
        bus: &EventBus,
        compacted: &mut Vec<context::CompactEvent>,
        effort: &Option<String>,
    ) -> Result<Option<StepResult>, LlmError> {
        let specs = self.registry.tool_specs();
        let called = match self.model_call(&specs, clock, request_options).await {
            Ok(option) => option,
            Err(e) => {
                // file_id 失效（服务端删了 / 中途换了 key）：把历史里的图片块降级成文本占位、
                // 记录标失效（下次同图重传），再试一次——不然整个回合 400 报废。
                if e.is_stale_file_error() && self.downgrade_file_blocks() {
                    crate::notice::warn(format!(
                        "file_id 已失效，已把历史里的图片降级为占位文本并重试：{e}"
                    ));
                    match self.model_call(&specs, clock, request_options).await {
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
                    match self.model_call(&specs, clock, request_options).await {
                        Ok(option) => option,
                        Err(e) => {
                            self.push_error_turn(&e);
                            return Err(e);
                        }
                    }
                } else if e.is_context_overflow() {
                    // 水位判据失手（本次会话还没上报过 / 单条输入就撑满窗口）：
                    // 无视水位强压一次（工具级 + 轮次级）再发——手动 `compact` 正是不看水位那条路。
                    let (stats, events) = self.compact_inner(context::CompactMode::Auto);
                    send_compacted(bus, &events);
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
                    match self.model_call(&specs, clock, request_options).await {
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
        let Some(result) = called else {
            return Ok(None);
        };

        let tool_calls = result.tool_calls.clone();
        self.usage.record(&result.usage);
        // 新的一次真上报到了 → 水位重新可信（之前的压缩 / `/clear` 已经体现在这个数上）
        self.compaction.watermark_stale = false;
        // **空回复不许进历史**：既没正文也没 tool_calls 的 assistant 回放时会被判
        // `content or tool_calls must be set`（400），一写进去就会让之后每一轮都失败。
        if result
            .content
            .as_deref()
            .is_none_or(|c| c.trim().is_empty())
            && tool_calls.is_empty()
        {
            let e = LlmError::Incomplete {
                what: format!(
                    "服务端返回了空回复（没有正文也没有工具调用，思考 {} 字）",
                    result
                        .reasoning_content
                        .as_deref()
                        .map(|r| r.chars().count())
                        .unwrap_or(0)
                ),
            };
            self.push_error_turn(&e); // 留一条合法 assistant，user 不悬空
            return Err(e);
        }
        // 请求后：provider 上报的 `prompt_tokens` 是最准的水位（上下文只增不减），拿它再判一次
        let (_stats, mut events) = self.maybe_compact_tracked();
        send_compacted(bus, &events);
        compacted.append(&mut events);
        self.push_message(Message {
            role: "assistant".into(),
            content: result
                .content
                .as_deref()
                .map(|c| Content::Text(c.to_string())),
            tool_calls: (!tool_calls.is_empty()).then(|| tool_calls.clone()),
            reasoning_content: result.reasoning_content.clone(),
            thought_ms: clock.take_ms(), // 本次「思考」时长（None = 这轮模型没给 reasoning）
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
        &self,
        specs: &[Value],
        clock: &mut ThoughtClock,
        request_options: RequestOptions<'_>,
    ) -> Result<Option<LlmResult>, LlmError> {
        // 取消信号住在 `self`：先 clone 出来（`Arc`），后面就不必再借 `self`。
        let cancel = self.cancel.clone();
        if cancel.is_cancelled() {
            return Ok(None);
        }
        let bus = self.bus.clone();
        // 流式与否交给 `complete` 自己定（它看 `request_options`）——这里只管把增量翻成事件；
        // 非流式时这个闭包压根不会被调用。
        let call = self.llm.complete(
            &self.messages,
            specs,
            request_options,
            |chunk| match chunk {
                // 先喂计时器（它是 `thought_ms` 的唯一来源），再交给调用方
                ChunkEvent::ContentDelta(d) => {
                    let ev = TurnEvent::ContentDelta { text: d };
                    clock.on(&ev);
                    bus.send(ev.into(), None);
                }
                ChunkEvent::ReasoningDelta(d) => {
                    let ev = TurnEvent::ReasoningDelta { text: d };
                    clock.on(&ev);
                    bus.send(ev.into(), None);
                }
                ChunkEvent::ToolCallDelta { .. } => {}
            },
        );
        let outcome = tokio::select! {
            result = call => result,
            _ = cancel.cancelled() => return Ok(None),
        };
        outcome.map(Some)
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
        compacted: &mut Vec<context::CompactEvent>,
    ) -> bool {
        let outcomes = self.tool_call(tool_calls, use_parallel).await;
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
            let attachments = self.settle_output(call, &mut out).await;
            delivered.extend(attachments);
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
            if let Some(path) = &out.body.spill {
                compacted.push(context::CompactEvent::tool(name, path));
                msg.compaction = Some(Compaction::tool(path));
            }
            self.push_message(msg);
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
    /// `Canvas`（只给界面）只登记、不投递。
    ///
    /// **头区的 `attachments` 也由这一组函数解析**（插件交附件的唯一通道）：`*.sh` / `*.py` 只会输出
    /// 文本，拿不到 [`Attachment`] 这个类型 —— 所以它们在头区里写路径（路径 / 路径数组 /
    /// `{"path", "purpose"}`），由 [`Session::take_declared_attachments`] 摘出来变成与内置工具同样的
    /// 附件，走同一条投递路。它是**宿主消费的键**：读出来就从头区删掉，模型看不到（与 `state` 同款）。
    ///
    /// 拆开是为了读得下：头区解析（`take_declared_attachments` / `declared_attachment` /
    /// `classify_declared` / `declared_doc`）、每一条的投递（`deliver_attachment` /
    /// `deliver_image` / `deliver_file`）。
    async fn settle_output(&mut self, call: &ToolCall, out: &mut ToolOutput) -> Vec<Delivered> {
        // 三块：① 头区声明的路径先变成附件；② 与工具自己造的附件汇成一批；③ 逐个投递。
        let declared = self.take_declared_attachments(call, out);
        let mut delivered = Vec::new();
        for att in out.attachments.iter().chain(&declared) {
            self.deliver_attachment(att, &mut delivered).await;
        }
        delivered
    }

    /// 头区 `attachments` 键 → 附件列表（**插件交附件的唯一通道**）。
    ///
    /// 与 `read` / `exec` 直接造的那些汇成一批（同一个投递循环）。认不出的扩展名 / 文件不在 /
    /// `[files] purpose = off` 的文档 → **只告警跳过**，不是工具错误。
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

    /// 头区 `attachments` 的**单个条目** → 附件（`None` = 认不出 / 文件不在 / 被开关关掉，已告警）。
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
        let ext = path
            .extension()
            .map(|e| format!(".{}", e.to_string_lossy().to_ascii_lowercase()))
            .unwrap_or_default();
        let Ok(meta) = std::fs::metadata(path) else {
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
            Some(kind) => self.declared_doc(name, path, &mime, meta.len(), kind, purpose),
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
        let purpose = if configured == config::DocPurpose::Off {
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
            return None;
        };
        Some(Attachment::File {
            path: path.to_path_buf(),
            mime: mime.to_string(),
            size,
            purpose,
        })
    }

    /// 一条附件怎么**投递**（能不能让模型看到）：图有「上传 / 内联」两条路，文档只有上传。
    async fn deliver_attachment(&mut self, att: &Attachment, delivered: &mut Vec<Delivered>) {
        match att {
            Attachment::Image {
                path, mime, size, ..
            } => self.deliver_image(path, mime, *size, delivered).await,
            // 文档（PDF / Office / 表格 / 电子书）：**只有上传这一条路** —— 协议不认内联的文档，
            // 所以拿不到 `file_id` 就这次不送（`read` 正文那句「看不到说明这次没能投递」兜住）。
            Attachment::File {
                path,
                mime,
                size,
                purpose,
            } => {
                self.deliver_file(path, mime, *size, *purpose, delivered)
                    .await
            }
        }
    }

    /// 一张图：先上传（副本无论传不传都会落）；拿不到 `file_id` 才看 `image_fallback` 要不要内联。
    async fn deliver_image(
        &mut self,
        path: &Path,
        mime: &str,
        size: u64,
        delivered: &mut Vec<Delivered>,
    ) {
        // 源文件可能已被换过（`read` 只是登记了当时的快照）：大小对不上就不送
        let Ok(data) = std::fs::read(path) else {
            return; // 文件没了 → 正文那行说明仍在，不硬塞
        };
        if size > 0 && data.len() as u64 != size {
            return;
        }
        // 副本一定会落（`ensure_file` 里先 store 再判断要不要传）；拿不到 id = 没传
        if let Some(file_id) = self.ensure_image_file(&data, mime).await {
            delivered.push(Delivered::Uploaded { file_id });
            return;
        }
        // 上传这条路走不通（没配 / 关了 / 传失败）：**只有 `image_fallback` 开着才回退内联**。
        // 默认不回退 —— base64 会永久留在历史里每轮重发，这正是 `image_fallback = false`
        // 想避的事；read 正文那句「看不到说明这次没能投递」把语义兜住。
        if !self.config.files.image_fallback {
            return;
        }
        if data.len() <= INLINE_MAX_BYTES {
            delivered.push(Delivered::Inline {
                mime: mime.to_string(),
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

    /// 一份文档：**只有上传这一条路**（协议不认内联的文档），拿不到 `file_id` 就这次不送。
    async fn deliver_file(
        &mut self,
        path: &Path,
        mime: &str,
        size: u64,
        purpose: Purpose,
        delivered: &mut Vec<Delivered>,
    ) {
        // 源文件可能已被换过（`read` 只是登记了当时的快照）：大小对不上就不送
        let Ok(data) = std::fs::read(path) else {
            return;
        };
        if size > 0 && data.len() as u64 != size {
            return;
        }
        let ext = path
            .extension()
            .map(|e| format!(".{}", e.to_string_lossy().to_ascii_lowercase()))
            .unwrap_or_default();
        if let Some(file_id) = self.ensure_file(&data, mime, &ext, purpose).await {
            delivered.push(Delivered::Uploaded { file_id });
        }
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
    async fn tool_call(&self, calls: &[ToolCall], parallel: bool) -> Vec<Option<ToolOutput>> {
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
        for call in calls {
            let event = Event::Turn(TurnEvent::ToolCall {
                name: call.function.name.clone(),
                arguments: call.function.arguments.clone(),
            });
            let reasons = bus.ask(&event);
            denied.push((!reasons.is_empty()).then(|| reasons.join("；")));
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
            let denial = denied[index].clone();
            let view = view.clone();
            let actions = actions.clone();
            let tools = tools.clone();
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
                    match serde_json::from_str::<Value>(&call.function.arguments) {
                        // 比 serde 的英文报错有用：把原文回给模型（上限 500 字）
                        Err(_) => Some(ToolOutput::text(format!(
                            "[参数解析失败] 模型返回了非法 JSON: {}",
                            call.function
                                .arguments
                                .chars()
                                .take(500)
                                .collect::<String>()
                        ))),
                        Ok(args) => {
                            // 取消信号与数据目录随 ctx 进工具层（shell 会在等待时 race 它、
                            // 也可能要把 stdout 落盘）；**单个工具失败不拖累其他工具**——
                            // 任何异常都文本化后回传模型，让它自己修。
                            let ctx = tools::Ctx::with_cancel(
                                cancel.clone(),
                                self.config.storage.clone(),
                                self.state.clone(),
                            )
                            .with_config(self.config.clone())
                            .with_transcript(self.transcript_for_tools())
                            .in_session_opt(Some(self.path.as_path()))
                            .with_session(view)
                            .with_actions(actions)
                            .with_tools(tools)
                            // 工具名 → `ToolBody::fit` 的落盘前缀（`ctx.name`）
                            .named(&call.function.name);
                            let out = match registry.dispatch(&call.function.name, &args, ctx).await
                            {
                                Ok(out) => out,
                                Err(e) => ToolOutput::failure(format!("[工具错误] {e}")),
                            };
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
            bus.send(
                Event::Turn(TurnEvent::ToolResult {
                    name: calls[index].function.name.clone(),
                    text: finished.to_text().clone(),
                    arguments: calls[index].function.arguments.clone(),
                    status: finished.status,
                }),
                None,
            );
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
        if !self.config.files.api {
            return None; // 副本已经在会话里了，只是不传
        }
        let name = config::name_of(&local); // `file-<hash>`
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
        let kind = FileKind::of_ext(&ext);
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
        self.attachments.synced = true;
        let items = match self.llm.list_files(None).await {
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
            self.attachments.files.insert(
                format!("{id}#{purpose}"),
                FileEntry {
                    file_id: item.id,
                    expires_at: item.expires_at,
                    kind,
                },
            );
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

    /// 把会话写回目录：**只追加** `session.jsonl`（脏了才压实重写）。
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
        let dir = self.path.clone();
        fs::create_dir_all(&dir).map_err(|e| format!("创建会话目录失败 {}: {e}", dir.display()))?;
        // **meta.json 已退场**：会话的全部真相（消息 / 标题 / 模型选择 / cwd / 压缩流水 /
        // 工具状态 / 用量 / 窗口块）都在 `session.jsonl` 里 —— 目录里不再有第二份可变元数据。
        // 老会话留下的 meta.json 不去动它（`load` 只当 fallback 读）。

        // 手改状态（或没走完整回合）也要落：只在真变了时才会多写条目
        self.flush_custom_state();
        // ---- 真相层：`session.jsonl` ----
        //
        // 两条路径：
        //   - **没脏**（没就地改过视图）→ 只追加 `saved..`，旧内容逐字节不动；
        //   - **脏了**（压缩 / `/clear` / `/reset` / 前置历史）→ 重建后整份重写（压实）。
        //
        // 压实不丢数据：被压掉的原文在 `context/` / `windows/`（压缩流水记着指针）。
        let log_path = dir.join(crate::entry::FILE);
        let saved = self
            .persist
            .saved
            .load(std::sync::atomic::Ordering::Relaxed);
        // 会话 cwd 变了就补一条 `cwd_change`。口径是**会话的** cwd（`effective_cwd`：
        // `config.cwd` > 进程 cwd）：SDK 的 `Pie::open(dir)` 不 chdir，写进程 cwd 会把
        // “这条会话在 dir 里干活”记成别处，`-r` 之后就对不上了。
        // （原来的 `!cwd.is_empty()` 兜底已不需要：`effective_cwd()` 的兜底是 `"."`，不会是空串。）
        if !self.persist.dirty {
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
        }
        if !self.persist.dirty && saved <= self.journal.entries.len() && log_path.exists() {
            for entry in self.journal.entries.iter().skip(saved) {
                crate::entry::append(&log_path, entry)?;
            }
            self.persist.saved.store(
                self.journal.entries.len(),
                std::sync::atomic::Ordering::Relaxed,
            );
        } else {
            let log = self.rebuild_journal();
            crate::entry::rewrite(&log_path, &log)?;
            self.persist
                .saved
                .store(log.entries.len(), std::sync::atomic::Ordering::Relaxed);
            // 压实后内存里的真相层也要换新编号，否则下一次"只追加"会续错 parent_id；
            // `ids` 也必须跟着重排（压缩记账靠它把"视图第几条"翻成 entry id）
            let mut ids: Vec<Option<String>> = Vec::with_capacity(self.messages.len());
            let mut it = log
                .entries
                .iter()
                .filter(|e| e.is_context_message())
                .map(|e| e.id().to_string());
            for i in 0..self.messages.len() {
                if i > 0 && i <= self.prefix_len {
                    ids.push(None); // 父前缀不落盘 → 没有自己的 entry
                } else {
                    ids.push(it.next());
                }
            }
            self.ids = ids;
            self.journal = log;
            // 编号换了 → "已经写过哪些状态"的账也要按新日志重算（`replay_custom` 幂等：
            // 它既填 `custom_written`，也把状态按日志重放一遍，值相同）
            self.custom_written.clear();
            self.replay_custom();
            self.persist.dirty = false;
        }
        Ok(())
    }

    /// **提升**：`<sessions>/.staging/<id>/` → `<sessions>/<id>/`。
    ///
    /// - 目录已经写过（`flush_append` 建过）→ `rename`，同 FS 零拷贝；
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
        if self.path.exists() {
            if let Some(parent) = target.parent()
                && let Err(e) = std::fs::create_dir_all(parent)
            {
                return Err(format!("创建会话目录失败 {}: {e}", parent.display()));
            }
            std::fs::rename(&self.path, &target).map_err(|e| {
                format!(
                    "提升会话失败（{} → {}）：{e}",
                    self.path.display(),
                    target.display()
                )
            })?;
        }
        self.path = target;
        self.persist.durable = true;
        Ok(())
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
        let id = match self.journal.push(entry) {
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

    /// 把还没落盘的 entry 追加进 `session.jsonl`（失败只警告，不炸回合）。
    ///
    /// - 第一次写：先建目录 + 写 header（`entry::create`），之后一律追加；
    /// - `dirty`（压缩 / `/clear` / `/reset` 就地改过视图）→ 交给 [`Session::save`] 整份压实，
    ///   这里不动手（否则会追加到一份即将被重写的文件上）。
    fn flush_append(&mut self) {
        if self.persist.dirty || !self.persist.autosave {
            return;
        }
        let saved = self
            .persist
            .saved
            .load(std::sync::atomic::Ordering::Relaxed);
        if saved >= self.journal.entries.len() {
            return;
        }
        let path = self.path.join(crate::entry::FILE);
        if !path.exists() {
            if let Err(e) = std::fs::create_dir_all(&self.path) {
                crate::notice::warn(format!("会话目录建不出来 {}: {e}", self.path.display()));
                return;
            }
            if let Err(e) = crate::entry::create(&path, &self.journal.header) {
                crate::notice::warn(format!("会话文件建不出来 {}: {e}", path.display()));
                return;
            }
        }
        for entry in self.journal.entries.iter().skip(saved) {
            if let Err(e) = crate::entry::append(&path, entry) {
                crate::notice::warn(format!("会话落盘失败 {}: {e}", path.display()));
                return; // 记着 `saved` 没动，下次事件再试
            }
            self.persist
                .saved
                .store(saved + 1, std::sync::atomic::Ordering::Relaxed);
        }
        self.persist.saved.store(
            self.journal.entries.len(),
            std::sync::atomic::Ordering::Relaxed,
        );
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

    /// 从**当前视图**重建整份 log（只在"就地改动过"之后用：压缩 / `/clear` / `/reset`）。
    ///
    /// 重建会把 entry 重新编号 —— 所以它是**压实**：旧 entry（以及它们承载的历史）不再保留，
    /// 被压掉的原文本来就在 `context/` / `windows/` 里。
    fn rebuild_journal(&self) -> crate::entry::Journal {
        let mut log = crate::entry::Journal {
            header: self.journal.header.clone(),
            entries: Vec::new(),
        };
        for (i, m) in self.messages.iter().enumerate() {
            // 父前缀不重复落盘：它的真相在父会话文件里（`header.fork` 指向那个点）
            if i > 0 && i <= self.prefix_len {
                continue;
            }
            let _ = log.push(crate::entry::Entry::Message {
                base: crate::entry::Base::new("", None),
                message: m.clone(),
            });
        }
        // 视图之外的状态：标题、当前模型/深度、当前 cwd（与 header 不同才写）
        if let Some(t) = &self.title {
            let _ = log.push(crate::entry::Entry::Title {
                base: crate::entry::Base::new("", None),
                title: t.clone(),
                auto: self
                    .journal
                    .entries
                    .iter()
                    .any(|e| matches!(e, crate::entry::Entry::Title { auto: true, .. })),
            });
        }
        let _ = log.push(crate::entry::Entry::LlmChange {
            base: crate::entry::Base::new("", None),
            model: self.config.model.clone(),
            effort: self
                .config
                .normalized_reasoning_effort()
                .map(str::to_string),
        });
        let cwd = self.effective_cwd().display().to_string();
        if cwd != log.header.cwd {
            let _ = log.push(crate::entry::Entry::CwdChange {
                base: crate::entry::Base::new("", None),
                cwd,
            });
        }
        // 工具状态（压实后重建时必须一起写，否则会随压实消失）：按**归属**分组，`tool:<owner>` 一份。
        for (owner, data) in self.grouped_tool_states() {
            let _ = log.push(crate::entry::Entry::Custom {
                base: crate::entry::Base::new("", None),
                custom_type: format!("tool:{owner}"),
                data,
            });
        }
        // 运行时记录（`custom{runtime}`）：不是"视图"的一部分，但**必须活过压实** ——
        // `task` 判活之后要找 pid，丢了就 cancel 不了。
        if let Some(rt) = self.journal.entries.iter().rev().find(|e| {
            matches!(
                e,
                crate::entry::Entry::Custom { custom_type, .. } if custom_type == "runtime"
            )
        }) {
            let _ = log.push(rt.clone());
        }
        // 累计用量与压缩流水（也是日志里的 `custom` 条目）—— 压实后必须一起重建，
        // 否则 `usage` 回到 0、`/clear` 的窗口块从列表里消失。
        // system prompt 的快照跟着压实一起重建（否则压实后 `-r` 就看不到它了）：
        // 压实抹掉了旧 patch，所以这里写**整份**，并把它当新基线。
        if let Some(entry) = self.system_entry() {
            let _ = log.push(entry);
        }
        let _ = log.push(crate::entry::Entry::Usage {
            base: crate::entry::Base::new("", None),
            usage: self.usage.clone(),
        });
        for event in self.compaction.events.iter() {
            let _ = log.push(crate::entry::Entry::CompactionEvent {
                base: crate::entry::Base::new("", None),
                event: event.clone(),
            });
        }
        log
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
        for e in &events {
            self.bus.send(
                Event::Session(SessionEvent::Compacted {
                    level: e.level(),
                    path: e.raw_path().to_path_buf(),
                    hash: e.hash().to_string(),
                }),
                None,
            );
        }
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
        for m in &self.messages {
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
                    if matches!(m.compaction, Some(Compaction::Turn { .. }))
                        && raws.first().is_some_and(|r| r.role == "user")
                    {
                        raws.remove(0); // 轮次级：user 留在外层，落盘的是它后面的过程
                    }
                    out.extend(raws);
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
        out
    }

    // `messages[0]` 的两件维护工作：这里的「运行时状态」与下面的 `/clear` 重建。

    /// 从日志里重放「视图之外的状态」（`load` 用）：`system` / `usage` / `compaction_event`
    /// （各自 last-wins 或累积）与 `custom{tool:<owner>}`（工具 / 插件状态）。
    ///
    /// 先扫一遍把要的东西取出来、再应用：`entries` 是借来的，边扫边改 `self` 借不过。
    fn replay_custom(&mut self) {
        let mut system: Option<crate::config::SystemPrompt> = None;
        let mut usage: Option<UsageTracker> = None;
        let mut events: Vec<crate::event::CompactEvent> = Vec::new();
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
                crate::entry::Entry::CompactionEvent { event, .. } => events.push(event.clone()),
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
            self.usage = usage;
        }
        for event in events {
            if matches!(event, crate::event::CompactEvent::Session { .. }) {
                let path = event.raw_path().to_path_buf();
                if !self.compaction.windows.contains(&path) {
                    self.compaction.windows.push(path);
                }
            }
            if !self.compaction.events.contains(&event) {
                self.compaction.events.push(event);
            }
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
        // ② 累计用量（**覆盖**语义：token = 最近一次上报、calls 累加）→ 变了才写一条
        let usage = serde_json::to_value(&self.usage).ok().filter(|usage| {
            let empty = serde_json::Map::new();
            self.custom_written
                .get("usage")
                .and_then(Value::as_object)
                .unwrap_or(&empty)
                != usage.as_object().unwrap_or(&empty)
        });
        // ③ 压缩流水：追加**新的**那些（与 `windows` 同源，载入时按事件重建）
        let written = self
            .custom_written
            .get("compaction_events")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        let events: Vec<(usize, crate::event::CompactEvent)> = self
            .compaction
            .events
            .iter()
            .enumerate()
            .skip(written)
            .map(|(i, e)| (i, e.clone()))
            .collect();

        // 应用（先收集再写：`grouped_tool_states` 借过 `self`）
        for (key, data) in tools {
            let owner = key.trim_start_matches("tool:").to_string();
            self.push_custom(&format!("tool:{owner}"), data.clone());
            self.custom_written.insert(key, data);
        }
        if let Some(usage) = usage {
            self.record(crate::entry::Entry::Usage {
                base: crate::entry::Base::new("", None),
                usage: self.usage.clone(),
            });
            self.custom_written.insert("usage".to_string(), usage);
        }
        for (i, event) in events {
            if let Ok(data) = serde_json::to_value(&event) {
                self.record(crate::entry::Entry::CompactionEvent {
                    base: crate::entry::Base::new("", None),
                    event,
                });
                self.custom_written
                    .insert(format!("compaction_event:{i}"), data);
            }
        }
        // 游标：已经写到第几条压缩事件（下轮只补新的）
        self.custom_written.insert(
            "compaction_events".to_string(),
            json!(self.compaction.events.len()),
        );
    }

    /// 转录快照的路径：**临时目录** + 会话路径的 hash。
    ///
    /// 放临时目录是为了不占数据目录（一次性子 agent 也会写它，不该在 `sessions/` 里留垃圾）；
    /// 交给工具（`exec` 的 `PIE_TRANSCRIPT`）的路径 = **活的会话文件**。
    ///
    /// 2026-11-24 起 `session.jsonl` 每事件落盘，它本身就是"当前转录"：一份文件、一个真相。
    /// 原来那套 `/tmp/pie-transcript-<hash>.jsonl` 影子文件（每轮全量重写、`Drop` 时删）
    /// 已经删掉 —— 它存在只是因为当年会话文件要退出才写。
    ///
    /// 两种会话没有它：**临时会话**（压根不落盘）与**还没写过消息的会话**（文件还没建），
    /// 那时解释器里的 `history()` 读到空列表。**fork 子会话**给的是它自己的增量文件
    /// （父前缀在父文件里、`header.fork` 指过去，`history()` 不会替你拼回去）。
    fn transcript_for_tools(&self) -> Option<PathBuf> {
        let live = self.path.join(crate::entry::FILE);
        live.exists().then_some(live)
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
    /// 一个地方算，工具全读 [`SessionView::cwd`] —— 别再各自 `std::env::current_dir()`，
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

    /// 只留 system prompt（`/clear` 的一半：换窗口）。
    #[allow(dead_code)] // 入口是交互层的 `/clear`
    pub fn reset(&mut self) {
        self.persist.dirty = true;
        self.messages.truncate(1);
        // 历史没了 → 工具状态里指向历史的东西（画布图、插件游标…）也就成了噪声
        self.state.tool_states().clear();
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
            self.bus.send(
                Event::Session(SessionEvent::Cleared {
                    archived: path.clone(),
                    count: before,
                }),
                None,
            );
            self.compaction.windows.push(path);
        }
        self.push_compaction_ops(ops);
        // `/clear` 的特性（兜底没有）：system prompt 顺便重建一次（记忆变化要反映进来；
        // cwd 那节每轮也会被 `refresh_runtime_state` 重拼）
        self.sync_system(SystemSync::Full);
        Ok(self.compaction.windows.len())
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
        match self.usage.prompt_tokens {
            Some(reported) => {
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
            None => parts.push("当前上下文占用：尚无 API 上报（本次会话还没发过请求）".to_string()),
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
        let state = std::sync::Arc::new(SessionState::default());
        let name_hint = path_name_hint(&path);
        let system = crate::config::SystemPrompt::build(config);
        let mut session = Self {
            path,
            persist: Persist {
                durable,
                autosave: durable,
                dirty: false,
                saved: std::sync::atomic::AtomicUsize::new(0),
            },
            config: config.clone(),
            llm,
            registry,
            state: state.clone(),
            lease: None,
            inbox: crate::inbox::Inbox::default(),
            compaction: CompactionState {
                events: Vec::new(),
                windows: Vec::new(),
                watermark_stale: false,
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
            bus: EventBus::new(),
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
            let view = self.view();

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
                    let for_cb = std::sync::Arc::clone(&loaded);
                    let view = view.clone();
                    // 同步回调：返回 `Err(理由)` = 否决（`aturn` 会把它写成 `[策略拒绝] …`）。
                    subs.push(bus.on("tool_call", move |event| {
                        let Event::Turn(TurnEvent::ToolCall { name, arguments }) = event else {
                            return Ok(());
                        };
                        // 事件里没有调用 id（v1），用 `name` 兜底 —— 扩展只需要「哪次调用」。
                        match for_cb.on_tool_call(&view, "", name, arguments) {
                            Some(reason) => Err(reason),
                            None => Ok(()),
                        }
                    }));
                    instances.push(loaded);
                }
                crate::wasm::WasmExtensions { instances, subs }
            });
        }
    }

    /// **apply point**：把扩展排下的动作执行掉（见 [`crate::action`]）。
    ///
    /// 只有拿到 `&mut self` 的地方能调 —— 现在就 `aturn` 的「每步开头」一处（那里上一批工具已回填完，
    /// 改配置 / 压缩都不会把序列弄乱）。立即档（`cancel`）走不到这儿：它在 [`crate::action::Actions`]
    /// 里当场就办了。
    ///
    /// `pub(crate)`：集成测试需要把排队的动作推到 apply point（那一端不许走 `aturn`
    /// —— 测试里不能真发模型请求）。
    /// 把收件箱里的消息取出来、变成历史里的 user 消息（每步开头调用）。
    ///
    /// - **不合并**：一条 inbox 消息 = 一条 user 消息（带 `source`），复盘才看得出谁说的；
    /// - **不计轮数、不取标题**：这些话是 agent 之间说的，`turns` 只该数用户本人问了几句
    ///   （否则一个团队互发十条消息，`-r` 列表里的"N 轮"就失真了）。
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
        // 新会话这时目录还没建（`open_session` 只构造、不落盘）——这里顺手建出来。
        if let Err(e) = std::fs::create_dir_all(&self.path) {
            crate::notice::warn(format!("建不了会话目录 {}: {e}", self.path.display()));
            return None;
        }
        let path = self.path.join(".running");
        let file = match std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .open(&path)
        {
            Ok(f) => f,
            Err(e) => {
                crate::notice::warn(format!("建不了 {}: {e}", path.display()));
                return None;
            }
        };
        if let Err(e) = file.try_lock() {
            crate::notice::warn(format!(
                "会话 {} 已有另一个进程在跑（{e}）：这次不写 runtime 记录",
                self.path.display()
            ));
            return None;
        }
        // ⚠ 顺序重要：**先把会话骨架落盘**。第一次 `save` 走「重建」分支，而重建只认
        // `messages` / 工具状态 / 用量那些 —— `custom{runtime}` 不在它的视野里，反过来写就会被丢。
        if let Err(e) = self.save() {
            crate::notice::warn(format!("会话落盘失败（runtime 记录跳过）: {e}"));
            return None;
        }
        let mut data = serde_json::json!({
            "pid": std::process::id(),
            "started": crate::config::now().as_millis() as u64,
        });
        // **进程内子会话**：标上 `inline`（pid 是宿主的，`/cancel` 不许照它 killpg），
        // 并把 `parent` 补成**逻辑全名**（`chat-1/a1`）—— 树是按它拼 `full` 的。
        // 路径形状必须是 `<父>/children/<名字>`；不在 `children/` 下的（用户自己 attach 的
        // 目录）就不猜父，让树把它挂在根上。
        if inline {
            if let Some(obj) = data.as_object_mut() {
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
                        serde_json::Value::String(crate::tools::hub::task::logical_id(
                            sessions, parent_dir,
                        )),
                    );
                }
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
        self.record(crate::entry::Entry::Custom {
            base: crate::entry::Base::new("", None),
            custom_type: "runtime".to_string(),
            data,
        });
        // `custom` 是记账类 entry，`record` 不会为它立即落盘 —— 手动存一次，
        // 否则「刚起来就被杀」时父侧连 pid 都读不到。
        if let Err(e) = self.save() {
            crate::notice::warn(format!("runtime 记录落盘失败: {e}"));
        }
        Some(file)
    }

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
            let mut m = Message::user(text.to_string());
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
        let deadline = std::time::Instant::now() + timeout;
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
            if self.cancel.is_cancelled() || std::time::Instant::now() >= deadline {
                return None;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    /// 拿一份收件箱句柄（`Arc` 的克隆）：**投递方**用它，不需要 `&mut Session`。
    pub fn inbox_handle(&self) -> crate::inbox::Inbox {
        self.inbox.clone()
    }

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
                "reset" => {
                    self.reset();
                    crate::notice::warn("[扩展] 已清空历史（只留 system prompt）");
                }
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
fn send_compacted(bus: &EventBus, events: &[context::CompactEvent]) {
    for e in events {
        bus.send(
            Event::Session(SessionEvent::Compacted {
                level: e.level(),
                path: e.raw_path().to_path_buf(),
                hash: e.hash().to_string(),
            }),
            None,
        );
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
    /// 图还是文档（文档有“每请求最多 20 个块”的预算，见 [`Session::enforce_document_budget`]）。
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
pub(crate) fn timestamp() -> String {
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
mod tests;
