//! 会话层：多轮对话（历史 + JSONL 持久化 + 用量）**加上一回合的 agent 循环**。
//!
//! 回合循环原来在独立的 `loop.rs`（`run_turn`），已并进 `Session::aturn`：两者本来就是一件事的
//! 两半，分开只会让每次调用在两模块之间穿 7 个参数（其中 4 个还是 `self` 的字段）。
//! 一次性模式改走 `Session::ephemeral()`（不落盘、压缩事件只在内存）。
//!
//! **持久化契约**：一个会话 = **一个目录** `~/.pie/sessions/chat-<YYYYMMDD-HHMMSS>_<微秒>/`
//!
//!   - `meta.json`：usage / windows / cwd / title / 压缩流水 / `state`（工具的小状态）；
//!   - `messages.jsonl`：一行一条消息，**没有 `__meta__` 首行**；
//!   - `context/`（压缩原文）与 `windows/`（`/clear` 归档）：跟着会话走，删目录即回收；
//!   - 首次 `save` 才建目录，写入顺序 `meta → messages`（宁可重复不可丢失）；
//!   - 恢复时**丢弃文件里的 system 消息**，按当前 SYSTEM.md / AGENTS.md / MEMORY.md 重建
//!     （提示词会变，历史里那份旧 system 没有意义）；
//!   - resume 按 `messages.jsonl` 的 mtime 选最新、「同 cwd 优先」（读 `meta.json` 的 `cwd`）；
//!     子会话（`parent` 非空）不参与；未知字段 serde 直接忽略。
//!
//! 目录名用 `chat-<本地时间 YYYYMMDD-HHMMSS>_<微秒>`（`config::fmt_local_stamp`）：看得懂时间，
//! 又仍然「可排序 + 微秒级不撞车」。排序与「最新会话」一律看 `messages.jsonl` 的 mtime，
//! 名字只负责不重复（所以本地时区/DST 挪一下也不影响任何行为）。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde_json::{Value, json};

use futures_util::stream::{self, StreamExt};

use crate::action::{Actions, MethodCall};
use crate::cancel::{CANCEL_TEXT, Cancel};
use crate::config::{self, Config};
use crate::context;
use crate::llm::{
    ChunkEvent, Compaction, Content, Delivered, LlmClient, LlmError, LlmResult, Message,
    RequestOptions, ToolCall, UsageTracker,
};
use crate::state::{REPL_BLOCK_MAX_CHARS, ReplBlock, SessionState};
use crate::tools::{self, Attachment, Registry, Status, ToolCtx, ToolHandle, ToolOutput};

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

/// 一次回合的输入：新的一问，还是重试上一回合。
///
/// [`TurnInput::Retry`] **不写 user 消息**（历史里那条提问还在），只把失败留下的收尾消息
/// 清掉重发——否则重试会把同一句话再说一遍，模型看到的是“用户又催了一次”。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TurnInput<'a> {
    User(&'a str),
    Retry,
}

impl TurnInput<'_> {
    /// `turn_start` 事件里的 `input`（重试没有新的用户输入 → 空串，不编一个假的提问）。
    fn event_input(&self) -> String {
        match self {
            Self::User(text) => text.to_string(),
            Self::Retry => String::new(),
        }
    }
}

/// 内联 base64 的字节上限：内联的图会留在历史里、每轮请求重发，太大直接打爆上下文
/// （超过就只留正文那行文本描述）。
const INLINE_MAX_BYTES: usize = 8 * 1024 * 1024;

/// 会话目录里的两个固定文件名（`save` / `load` 各一处，别在别处再写字面量）。
const META_FILE: &str = "meta.json";
const MESSAGES_FILE: &str = "messages.jsonl";

#[derive(Debug)]
pub struct Session {
    /// 会话**目录**（`<root>/sessions/<id>/`）：`meta.json` 与 `messages.jsonl` 都住在它下面，
    /// 也是 `save` 的默认目标（**首次 save 才真正建出来**）。
    pub path: PathBuf,
    /// 配置快照（压缩水位 / 压缩参数（含保护窗口）/ 数据目录都从它取）。
    pub config: Config,
    /// 模型后端（会话自己持有）。
    pub llm: LlmClient,
    /// 工具集（`--tools` 裁剪过的注册表就从这里进来）。
    pub registry: Registry,
    /// 模型调用的**中间层**（`None` = 直连）：SDK 用它做 tape 回放 / 本地缓存。
    ///
    /// 放这儿而不是塞进 `LlmClient`：它不在 `crate::llm` 的职责里（那边只管一次真请求），
    /// 而「读回一份结果」需要 SDK 那套指纹与存储约定。
    intercept: Option<std::sync::Arc<dyn crate::llm::ChatIntercept>>,
    /// 会话级工具状态（同一 Session 的所有工具调用共享；`repl` 的 IPython 子进程就挂这儿）。
    ///
    /// 类型住 `tools`（不搬过来）：它是 [`ToolCtx`] 的一部分（工具调用的第三个参数里就带着它），
    /// 而工具不该认识 `Session` —— 反过来依赖会把分层倒过来。会话只是**持有**它，
    /// 就像 `Config` / `Cancel` / `EventBus` 也都住在各自的模块里。
    pub state: std::sync::Arc<SessionState>,
    /// 压缩事件流水（每条落盘成 `{kind, ts, path, hash, summary?}`，`kind` 就是类型标签；
    /// 旧会话里的键是 `raw_path` / `raw_hash`，靠 `CompactEvent` 的 serde alias 读回）。
    ///
    /// 以前单独 append 到 `~/.pie/context/<会话名>.manifest.jsonl`；现在**只住内存**，
    /// `save()` 时作为 `meta.json` 的 `compaction_events` 一起落盘——于是它跟消息里的 `compaction` 指针
    /// **同一趟车**，不会出现「账记了、指针没记」（`ephemeral` 会话不 `save`，自然也就不落盘）。
    pub compaction_events: Vec<context::CompactEvent>,
    /// 插件的**事件订阅**凭据（`Registry` 带进来的）——留着它们只是**保活**：
    /// `Subscription` 一 drop 就退订，随会话一起走正好。
    extensions: Vec<Subscription>,
    /// 完整历史（`messages[0]` 是当前 system prompt）。
    pub messages: Vec<Message>,
    /// 用量：token 是最近一次上报值，`calls` 累计（见 `UsageTracker`）。
    pub usage: UsageTracker,
    /// 历史窗口块（会话级压缩产出，写进 `meta.json` 的 `windows`）。
    pub windows: Vec<PathBuf>,
    /// 图片上传缓存：`hash_id`（`img-<hash>`）→ 上传件。**运行时数据、不落盘** ——
    /// 能从 `GET /files` 重建（见 [`Session::sync_files`]），丢了只是重传一次。
    pub files: HashMap<String, ImageEntry>,
    /// `files` 是否已跟服务端同步过（一次会话一次；失败也置位，别每条消息都试）。
    files_synced: bool,
    /// 会话标题 = 首个用户输入的首行（写进 `meta["title"]`）。
    pub title: Option<String>,
    /// **父会话 id**（`meta["parent"]`）：`Some` = 这是某个工具开的子会话。
    ///
    /// 与主会话**平级**（都在 `sessions/` 下）——`sessions -l` 与 `-r` 按它过滤，
    /// `pie -s <子会话>` 显式打开时清空 = **接管**（从此是正常会话）。
    pub parent: Option<String>,
    /// 用户消息条数（载入时按历史重算）。
    pub turn_count: usize,
    /// 启动时拉取的可用模型 id（`/model` 的候选；**不持久化**）。
    pub available_models: Option<Vec<String>>,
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
    /// 会话结束（与 [`SessionEvent::Start`] 对应）：广播 [`SessionEvent::Close`]，
    /// 并把**转录快照**（[`Session::transcript_path`]）带走。
    ///
    /// 快照只在本会话活着时有意义（解释器的 `history()` 读它）：留在那儿就是纯垃圾，
    /// 而临时目录不一定会被清（OHOS 的 `TMPDIR` 是 `/data/local/tmp`，永远不会自动清），
    /// 一个会话一份 → 跑几趟就一堆 `pie-transcript-*`。崩掉/被杀那几份清不掉，忍着。
    ///
    /// ⚠ 发事件的是 drop 的那条线程（TUI 主线程 / 绑定回收对象那条）—— 监听者里同样别阻塞。
    fn drop(&mut self) {
        let transcript = self.transcript_path();
        let _ = std::fs::remove_file(&transcript);
        let _ = std::fs::remove_file(transcript.with_extension("tmp")); // 上次写到一半失败留下的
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
    /// 新建会话：`id` 给了就用它（纯名字 → `~/.pie/sessions/<id>/`，带目录/绝对路径 → 原样），
    /// 否则按时间戳新建目录。
    ///
    /// `llm` / `tools` 由调用方给：
    /// 外面已经建好的客户端 /（可能被 `--tools` 裁剪过的）工具集直接收进来。
    pub fn new(config: &Config, id: Option<&str>, llm: LlmClient, registry: Registry) -> Self {
        Self::at(Self::path_for(config, id), config, llm, registry)
    }

    /// `id` 解析出来的**会话目录**：纯名字 → `<sessions>/<name>`；带目录 / 绝对路径 → 原样；
    /// `None` → `chat-<时间戳>` 新目录。
    ///
    /// [`Session::new`] 用它；CLI 的「已存在就载入」也得先算出同一个路径
    /// —— `Session` 现在带 `Drop`，不能再生一个壳再把字段拆出来复用。
    pub fn path_for(config: &Config, id: Option<&str>) -> PathBuf {
        resolve_dir(&config.storage.sessions(), id)
    }

    /// 临时会话（`pie "任务"` 用）：不落盘（别调 `save`，压缩事件也就不会落盘），其余完全一样。
    ///
    /// 既然回合循环已经并在 `Session` 上，
    /// 就用“不记账的 Session”表达同一件事。
    pub fn ephemeral(config: &Config, llm: LlmClient, registry: Registry) -> Self {
        Self::at(
            config
                .storage
                .sessions()
                .join(format!("ephemeral-{}", timestamp())),
            config,
            llm,
            registry,
        )
    }

    /// 拉取端点可用模型 id 并缓存（`/model` 的候选列表；失败不动旧缓存）。
    ///
    /// ⚠ 暂时只有单测在读它：入口是交互层（`/model`），一次性 CLI 用 `--models`。
    #[allow(dead_code)]
    pub async fn fetch_models(&mut self) -> Result<Vec<String>, LlmError> {
        let models = self.llm.list_models().await?;
        self.available_models = Some(models.clone());
        Ok(models)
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
    pub fn set_model(&mut self, name: &str) -> String {
        let previous = std::mem::replace(&mut self.config.model, name.to_string());
        self.llm.model = name.to_string();
        if previous != name {
            self.bus.send(
                Event::Session(SessionEvent::ModelChanged {
                    previous,
                    current: name.to_string(),
                }),
                None,
            );
            format!("已切到 {name}（仅本会话；默认模型见配置文件）")
        } else {
            format!("模型已是 {name}")
        }
    }

    /// 切思考深度（`/thinking <none|low|high|max>`）：同上，**只影响本会话**、不写配置文件。
    #[allow(dead_code)] // 入口是交互层的 `/thinking`
    pub fn set_reasoning_effort(&mut self, level: &str) -> String {
        self.config.reasoning_effort = level.to_string();
        self.llm
            .set_reasoning_effort(self.config.normalized_reasoning_effort());
        match self.config.normalized_reasoning_effort() {
            Some(level) => format!("思考深度 = {level}（仅本会话；默认值见配置文件）"),
            None => "思考已关闭（仅本会话；默认值见配置文件）".to_string(),
        }
    }

    /// 从会话目录恢复：`<dir>/meta.json`（元数据）+ `<dir>/messages.jsonl`（消息）。
    pub fn load(
        dir: &Path,
        config: &Config,
        llm: LlmClient,
        registry: Registry,
    ) -> Result<Self, String> {
        let mut session = Self::at(dir.to_path_buf(), config, llm, registry);
        // **先 meta**（`Session` 自举所需：usage / windows / title），再 messages —— 与 `save`
        // 的写入顺序对称。meta 读不出来 = 这个目录不是会话（或坏了），直接报错。
        let meta_path = dir.join(META_FILE);
        let meta_text = fs::read_to_string(&meta_path)
            .map_err(|e| format!("读取会话元数据失败 {}: {e}", meta_path.display()))?;
        let meta: Value = serde_json::from_str(&meta_text)
            .map_err(|e| format!("会话元数据不是合法 JSON {}: {e}", meta_path.display()))?;
        if let Some(u) = meta.get("usage") {
            session.usage = serde_json::from_value(u.clone()).unwrap_or_default();
        }
        session.title = meta
            .get("title")
            .and_then(Value::as_str)
            .map(str::to_string);
        session.parent = meta
            .get("parent")
            .and_then(Value::as_str)
            .map(str::to_string);
        session.windows = meta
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
        session.compaction_events = meta
            .get("compaction_events")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|e| serde_json::from_value(e.clone()).ok())
                    .collect()
            })
            .unwrap_or_default();
        // `state`：内置 `repl`（代码块 + 画布图索引）+ 插件工具的裸 JSON。
        // 每条**各自解析**：一条坏了只丢那一条，不连坐（`meta.json` 是整份 JSON，解析一次全有）。
        let state = meta.get("state").cloned().unwrap_or_else(|| json!({}));
        let repl = state.get("repl").cloned().unwrap_or_else(|| json!({}));
        let blocks: Vec<ReplBlock> = repl
            .get("blocks")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|b| serde_json::from_value(b.clone()).ok())
                    .collect()
            })
            .unwrap_or_default();
        let images: BTreeMap<String, Vec<String>> = repl
            .get("images")
            .and_then(Value::as_object)
            .map(|o| {
                o.iter()
                    .map(|(call, paths)| {
                        let paths = paths
                            .as_array()
                            .map(|a| {
                                a.iter()
                                    .filter_map(Value::as_str)
                                    .map(str::to_string)
                                    .collect()
                            })
                            .unwrap_or_default();
                        (call.clone(), paths)
                    })
                    .collect()
            })
            .unwrap_or_default();
        session.state.repl().load(blocks, images);
        session.state.tool_states().load(&state);

        let messages_path = dir.join(MESSAGES_FILE);
        // **按字节读、逐行容错**：一行坏就整份会话打不开（`-r` 直接报错）比丢那一行差得多。
        // 两种坏法都得忍：写了一半的残行（对端断死之前 / 手改过的文件），以及被砍在
        // 多字节字符中间的 UTF-8（`from_utf8_lossy` 会变成 U+FFFD → 那行 JSON 解析失败 → 跳过）。
        let bytes = fs::read(&messages_path)
            .map_err(|e| format!("读取会话消息失败 {}: {e}", messages_path.display()))?;
        let text = String::from_utf8_lossy(&bytes);
        let mut restored: Vec<Message> = Vec::new();
        let mut skipped: Vec<String> = Vec::new();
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
        if !skipped.is_empty() {
            // 不静默：丢了什么、丢了几行说清楚（下一次 `save` 就会把这行去掉）
            crate::log::warn(format!(
                "[warn] 会话消息有 {} 行读不出来，已跳过：{}",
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
        // 防御二：**从第一条坏消息起，把后面整段丢掉**（不逐条挑拣）。
        //
        // 坏消息 = 空 assistant（断流只剩半条回复）或 `[请求失败] …`（`push_error_turn` 的本地记账）。
        // 一条会话里出现这种消息，就意味着“从那一刻起这轮没正常结束”，而之后的 `继续` / 又一条
        // `[请求失败]` 全是那件事的残渣。逐条删会把它们拼成一条**用户没写过的**拼接消息（
        // “提问\n\n你好\n\n继续”），而回放 / 模型看到的应当只是真实发生过的东西：
        // 直接截断，尾巴停在「最后一条没得到回答的提问」——接着问就行。
        //
        // 为什么不会误伤“失败之后又聊了很多轮”的会话：`sanitize_history` 每轮发请求前都会清掉
        // 尾部的这类消息，所以新会话里的坏消息**只会出现在尾巴上**（这次载入就是修它）。
        if let Some(i) = restored
            .iter()
            .position(|m| m.is_empty_assistant() || is_error_turn(m))
        {
            let dropped = restored.len() - i;
            restored.truncate(i);
            crate::log::warn(format!(
                "[warn] 历史第 {} 条起是断流 / 请求失败的残留痕迹，已连同其后 {dropped} 条一并丢弃（尾巴停在最后一条没得到回答的提问）",
                i + 1
            ));
        }
        // 用户轮数：`synthetic` 的（注入的图片消息，role 也是 user）不算轮次
        session.turn_count = restored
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
        session.messages.extend(window_summaries);
        session.messages.extend(restored);
        Ok(session)
    }

    /// 按 `self.windows` 生成历史窗口的摘要 system 消息（`compaction.session` 关掉就不生成）。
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
        for block in &self.windows {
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

    /// 恢复最近的会话：优先**当前工作目录**下最新的，没有则全局最新。
    pub fn resume(config: &Config, llm: LlmClient, registry: Registry) -> Result<Self, String> {
        let cwd = std::env::current_dir()
            .ok()
            .map(|p| p.display().to_string());
        Self::resume_in(
            &config.storage.sessions(),
            cwd.as_deref(),
            config,
            llm,
            registry,
        )
    }

    /// `resume` 的本体（目录可注入，便于测试）。
    pub fn resume_in(
        dir: &Path,
        cwd: Option<&str>,
        config: &Config,
        llm: LlmClient,
        registry: Registry,
    ) -> Result<Self, String> {
        let path =
            latest_in(dir, cwd).ok_or_else(|| format!("{} 中没有历史会话", dir.display()))?;
        Self::load(&path, config, llm, registry)
    }

    /// 追加一条用户消息（不含模型调用）。
    pub fn push_user(&mut self, text: &str) {
        if self.title.is_none() {
            self.title = first_line(text);
        }
        self.push_message(Message::user(text));
        self.turn_count += 1;
    }

    /// 追加一条 **assistant** 消息（纯文本、无 `tool_calls`）——给嵌入方补历史用。
    ///
    /// 典型场景（synthetic 那套）：模型这一轮什么也没改，就在历史里补一条 assistant 再补一条
    /// user 提醒，然后**接着跑**下一个 `aturn`。计 `turn_count` 只数用户消息，这里不动它。
    pub fn push_assistant(&mut self, text: &str) {
        self.push_message(Message::assistant(text));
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
    fn drop_error_turns(&mut self) -> usize {
        let mut dropped = 0;
        while self.messages.last().is_some_and(is_error_turn) {
            self.messages.pop();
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
        let before = self.messages.len();
        self.messages.retain(|m| !m.is_empty_assistant());
        let mut dropped = before - self.messages.len();
        // 尾部的「请求失败」收尾消息也清掉（与 `load` 同口径）：它只是本地记账，
        // 不该当模型的话回传。用户失败后**不重试、直接发新消息**时靠这条把它带走。
        dropped += self.drop_error_turns();
        if dropped > 0 {
            crate::log::warn(format!(
                "[warn] 历史里有 {dropped} 条本地记账消息（断流残留 / 请求失败），发请求前已丢弃"
            ));
        }
        dropped
    }

    /// 把一条消息写进历史，并广播 [`TurnEvent::Message`]（**这条消息组装完了**）。
    ///
    /// 所有写入口都走这里（user / assistant / tool 结果 / 取消与失败的收尾回执）：`message` 事件
    /// 因此与 `messages` 里那条**一一对应、同序** —— 消费者拿它就能重建对话，不必自己拼增量。
    fn push_message(&mut self, message: Message) {
        let event = TurnEvent::Message {
            message: message.clone(),
        };
        self.messages.push(message);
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
    /// 装一个模型调用中间层（tape 回放 / 本地缓存）：命中就不发请求。
    ///
    /// 由 SDK 的 `Pie` 在派生 `Session` / `Agent` 时注入；核心不关心它是什么。
    pub fn intercept_with(
        mut self,
        intercept: std::sync::Arc<dyn crate::llm::ChatIntercept>,
    ) -> Self {
        self.intercept = Some(intercept);
        self
    }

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
        let ctx = ToolCtx::with_cancel(
            self.cancel.clone(),
            self.config.storage.clone(),
            self.state.clone(),
        )
        .with_transcript(self.transcript_path())
        .in_session(&self.path);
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
        /// 把刚产生的压缩事件投影成观察事件（三个压缩点共用）。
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

        // 事件出口：后面 `self.messages` 要被 `&mut` 借出去（压缩就地改写它）——先 clone 出来，
        // 整轮就不再借 `self` 了（`EventBus` 内部是 `Arc`）；取消信号同理。
        let bus = self.bus.clone();
        let cancel = self.cancel.clone();

        // 每轮开头：先收解释器代码块（压缩会把 `tool_calls` 删掉，这是最后的收集机会），
        // 再校准 system prompt 末尾那节（cwd 可能被 `/cd` 改过）——都必须先于任何请求
        self.collect_repl_blocks();
        self.refresh_runtime_state();
        // 上一个回合可能留下「半条回复」（断流 / 空回复）：**绝不能发给服务端**，见 `sanitize_history`。
        // 出错的那条已经由 `push_error_turn` 补上了，所以这里只是把残留清掉。
        self.sanitize_history();
        match input {
            TurnInput::User(text) => self.push_user(text),
            TurnInput::Retry => {
                // 重试：**不新增提问**。失败留下的 `[请求失败] …` 已经由上面的
                // `sanitize_history` 清掉了（它每轮都清尾部的本地记账消息）。
                // 剩下的唯一要考虑的事：历史里根本没提问（比如 `/reset` 之后）
                // → 不发一轮只有 system 的空请求。
                if !self.messages.iter().any(|m| m.role == "user") {
                    crate::log::warn("[warn] 重试：历史里没有用户输入，什么也没做");
                    return Ok(String::new());
                }
            }
        }
        // 转录快照（解释器的 `history()` 读它）——每轮重写，于是会话进行中也能查到历史
        self.write_transcript();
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
            let (stats, mut events) = context::maybe_compact(
                &mut self.messages,
                &self.config,
                &self.path,
                self.usage.prompt_tokens,
            );
            send_compacted(&bus, &events);
            compacted.append(&mut events);
            self.refresh_after_compaction(&stats);

            let specs = self.registry.tool_specs();
            let called = match self.model_call(&specs, &mut clock, request_options).await {
                Ok(option) => option,
                Err(e) => {
                    // file_id 失效（服务端删了 / 中途换了 key）：把历史里的图片块降级成文本占位、
                    // 记录标失效（下次同图重传），再试一次——不然整个回合 400 报废。
                    if e.is_stale_file_error() && self.downgrade_file_blocks() {
                        crate::log::warn(format!(
                            "[warn] file_id 已失效，已把历史里的图片降级为占位文本并重试：{e}"
                        ));
                        match self.model_call(&specs, &mut clock, request_options).await {
                            Ok(option) => option,
                            Err(e) => {
                                self.push_error_turn(&e);
                                return Err(e);
                            }
                        }
                    } else if e.is_context_overflow() {
                        // 水位判据失手（本次会话还没上报过 / 单条输入就撑满窗口）：
                        // **无视水位**强压一次（工具级 + 轮次级）再发——手动 `compact` 正是不看水位那条路。
                        let (stats, mut events) = context::compact(
                            &mut self.messages,
                            &self.config,
                            &self.path,
                            context::CompactMode::Auto,
                        );
                        send_compacted(&bus, &events);
                        compacted.append(&mut events);
                        if stats.tools == 0 && stats.turns == 0 {
                            // 工具级 / 轮次级都压不动了 → **不自动归档**：换窗口是用户的动作，
                            // 自动做会让模型在回合中途莫名「失忆」（当前轮的工作记忆只剩摘要）
                            crate::log::warn(
                                "[warn] 上下文超限且已无可压：可以 `/clear` 开新窗口，或调小单条工具输出上限",
                            );
                            self.push_error_turn(&e);
                            return Err(e);
                        }
                        crate::log::warn(format!(
                            "[warn] 上下文超限，已强制压缩（工具级 {} 条 / 轮次级 {} 轮）并重试一次",
                            stats.tools, stats.turns
                        ));
                        match self.model_call(&specs, &mut clock, request_options).await {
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
                cancelled = true; // 模型请求被取消：不 push 任何消息
                break;
            };

            let tool_calls = result.tool_calls.clone();
            self.usage.record(&result.usage);
            // **空回复不许进历史**：既没正文也没 tool_calls 的 assistant 回放时会被判
            // `content or tool_calls must be set`（400），一写进去就会让之后每一轮都失败。
            // 流式路径下这种情况已经被 `LlmError::Incomplete` 拦掉了（没有 `[DONE]` / `finish_reason`
            // 就该报错）；这里是第二道闸，管「非流式返回空」与各种服务器怪行为。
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
            let (stats, mut events) = context::maybe_compact(
                &mut self.messages,
                &self.config,
                &self.path,
                self.usage.prompt_tokens,
            );
            send_compacted(&bus, &events);
            compacted.append(&mut events);
            self.refresh_after_compaction(&stats);
            self.push_message(Message {
                role: "assistant".into(),
                content: result
                    .content
                    .as_deref()
                    .map(|c| Content::Text(c.to_string())),
                tool_calls: (!tool_calls.is_empty()).then(|| tool_calls.clone()),
                reasoning_content: result.reasoning_content.clone(),
                thought_ms: clock.take_ms(), // 本次「思考」时长（None = 这轮模型没给 reasoning）
                // 产生这条回复的模型 / 思考深度：**只进会话文件**（`to_api` 不带）。`/model`
                // 与 `/thinking` 是会话级的，不记的话复盘就分不清哪条是哪个模型跑的。
                model: Some(self.llm.model.clone()),
                effort: effort.clone(),
                ..Default::default()
            });

            if tool_calls.is_empty() {
                answer = result.content;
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
            let outcomes = self.tool_call(&tool_calls, use_parallel).await;
            // 全部收尾后**按原顺序**回填 ToolMessage（并发/串行都是这个顺序 → 历史扁平序列一致，
            // compaction 的 step 批次 / keep_last_steps 认定不受影响）
            let mut interrupted = false;
            for (call, outcome) in tool_calls.iter().zip(outcomes) {
                let out = match outcome {
                    Some(out) => out,
                    // 被取消：每个 tool_call_id 都要有配对的 tool 消息，否则回放这段历史时
                    // API 会拒）；结果事件已在 `tool_call` 里推过
                    None => {
                        interrupted = true;
                        ToolOutput::text(CANCEL_TEXT).cancelled()
                    }
                };
                let name = call.function.name.as_str();
                // 产出物的会话侧收尾**放在消息构造之前**：要送给模型的图按配置走 Files API
                // （`file_id`）或内联 base64，`repl` 的画布图记进 `meta["state"]["repl"].images`。
                // 什么都没投递（`vision` 关 / 超限 / 文件没了）→ 消息保持纯文本（天然降级）。
                let attachments = self.settle_output(call, &out).await;
                // 工具自带落盘（bash / repl / pyplugin 超限）→ 消息**进历史前**就带上原文指针（工具级），
                // 并同步一条压缩流水（gc 靠它保住那份落盘原文）。
                // ⚠ 只有真落了盘才设：`compact_tools` 靠 `compaction.is_some()` 跳过「已压过」的
                // 消息，没落盘却设一段元数据会让工具级压缩永远压不动（曾经就是无条件标）。
                let mut msg = Message::tool_result_with_attachments(
                    &call.id,
                    name,
                    out.to_text(),
                    &attachments,
                );
                // 结局只给界面回放用（不进 API）：工具的新 `status` 落进消息
                msg.status = Some(out.status);
                if let Some(path) = &out.body.spill {
                    compacted.push(context::CompactEvent::tool(name, path));
                    msg.compaction = Some(Compaction::tool(path));
                }
                self.push_message(msg);
            }
            if interrupted {
                cancelled = true;
                break;
            }
        }

        // 会话级压缩（level 3）产出的窗口块 → 登记进 `self.windows`
        self.windows
            .extend(compacted.iter().filter_map(|e| match e {
                context::CompactEvent::Session { path, .. } => Some(path.clone()),
                _ => None,
            }));
        self.compaction_events.append(&mut compacted);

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
        Ok(answer.unwrap_or_default())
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
        // **中间层**（tape 回放 / 本地缓存）：命中就直接当这次模型回复——不联网、也不推增量
        // （界面表现同非流式：`aturn` 会照常把正文落进历史并推 `answer` 事件）。
        let tuned = self.intercept.as_ref().map(|i| {
            let call = crate::llm::ModelCall {
                model: &self.llm.model,
                effort: match request_options {
                    RequestOptions::ChatCompletions {
                        reasoning_effort, ..
                    } => reasoning_effort
                        .and_then(crate::config::normalize_reasoning_effort)
                        .or_else(|| self.llm.reasoning_effort()),
                },
                max_tokens: match request_options {
                    RequestOptions::ChatCompletions { max_tokens, .. } => {
                        max_tokens.or(self.llm.max_tokens())
                    }
                },
                temperature: match request_options {
                    RequestOptions::ChatCompletions { temperature, .. } => temperature,
                },
                json: matches!(
                    request_options,
                    RequestOptions::ChatCompletions {
                        response_format: crate::llm::ResponseFormat::JsonObject,
                        ..
                    }
                ),
                messages: &self.messages,
            };
            (i, call)
        });
        if let Some((intercept, call)) = &tuned
            && let Some(hit) = intercept.lookup(call)
        {
            return Ok(Some(hit));
        }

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
        // 真请求成功 → 给中间层一次「写下来」的机会（缓存/录制）
        if let (Some((intercept, meta)), Ok(result)) = (&tuned, &outcome) {
            intercept.record(meta, result);
        }
        outcome.map(Some)
    }

    /// 一批工具产出物的**会话侧收尾**：要送给模型的图先上传（拿 `file_id`），`repl` 的画布图
    /// 记进 `meta["state"]["repl"].images`。返回该结果要挂进 tool 消息的 `file_id` 列表（空 = 纯文本）。
    ///
    /// **在消息进历史之前调**：图是 tool 消息 content 的一部分（`[{type:text}, {type:file}]`），
    /// 构造消息时就该备齐 —— 旧版是先 push 纯文本、回头按下标 `get_mut` 改 content，那份
    /// 「消息下标 + 二次借改 + clone 正文防丢」的簿记在这里全没有了。
    ///
    /// 为什么挂在 tool 消息而不是另推一条 user 消息：官方文档里 tool 消息的 content 就是
    /// `string | content parts`（text / image_url / file 三档，2026-10-08 逐档实测过——见
    /// docs/CHANGELOG.md 那条探测），图本来就是**工具产出**的，挂在工具结果上语义更正，
    /// 还省掉一条消息（而且 `synthetic` 那条特殊路径再也不用走）。
    ///
    /// 图的两条投递路，取决于配置：
    ///
    /// - `vision = false` → **不传图**（正文那句「已读取图片…」与头区 `image` / `mime` 仍在）；
    /// - `vision && files_api` → 先走 Files API 上传：拿到 `file_id` 就只挂 id（历史里不存图）；
    /// - `vision && !files_api`（或上传失败）→ **回退内联 base64**（`image_url` data URI）——
    ///   图会留在历史里每轮重发，所以有 `INLINE_MAX_BYTES` 上限，超了只告警不内联。
    ///
    /// 源文件被换过（大小对不上）就不送；`Canvas`（只给界面）只登记、不投递。
    async fn settle_output(&mut self, call: &ToolCall, out: &ToolOutput) -> Vec<Delivered> {
        let mut delivered = Vec::new();
        for att in &out.attachments {
            match att {
                Attachment::Model {
                    path, mime, size, ..
                } => {
                    // 源文件可能已被换过（`read` 只是登记了当时的快照）：大小对不上就不送
                    let Ok(data) = std::fs::read(path) else {
                        continue; // 文件没了 → 正文那行说明仍在，不硬塞
                    };
                    if *size > 0 && data.len() as u64 != *size {
                        continue;
                    }
                    // `vision` 是总开关：关着就只留正文那行文本
                    if !self.config.vision {
                        continue;
                    }
                    if self.config.files_api
                        && let Some(file_id) = self.ensure_image_file(&data, mime).await
                    {
                        delivered.push(Delivered::File { file_id });
                        continue;
                    }
                    // 没有 Files API（关掉或上传失败）→ 内联 base64
                    if data.len() <= INLINE_MAX_BYTES {
                        delivered.push(Delivered::Inline {
                            mime: mime.clone(),
                            data,
                        });
                    } else {
                        crate::log::warn(format!(
                            "[warn] 图片 {} 有 {} 字节，超过内联上限 {INLINE_MAX_BYTES}：只留文本描述",
                            path.display(),
                            data.len()
                        ));
                    }
                }
                // `repl` 画布图（只给界面看，模型看不到）→ `state.repl.images`：
                // `call_id → 本地路径`，`-r` 之后画布靠它把图配回那次调用。
                // 它**不上传**，所以不属于 `Session.files`（那是"要送给模型"的上传缓存）。
                Attachment::Canvas { path } => {
                    if !path.is_file() {
                        continue;
                    }
                    self.state
                        .repl()
                        .record_images(&call.id, std::slice::from_ref(path));
                }
            }
        }
        delivered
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
        let mut futures = Vec::with_capacity(calls.len());
        for (index, call) in calls.iter().enumerate() {
            // 每个 future 各拿一份（`Cancel` 内部是 `Arc`，克隆即共享）
            let cancel = cancel.clone();
            let denial = denied[index].clone();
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
                            let ctx = tools::ToolCtx::with_cancel(
                                cancel.clone(),
                                self.config.storage.clone(),
                                self.state.clone(),
                            )
                            .with_transcript(self.transcript_path())
                            .in_session(&self.path)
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
                    images: finished.canvas_images(),
                    status: finished.status,
                }),
                None,
            );
            outcomes[index] = outcome;
        }
        outcomes
    }

    /// 把历史里的 `file` 块就地换成文本占位，并把对应记录标失效（下次同图重传）。
    ///
    /// ⚠ 降级时不内联（`settle_output` 对「上传失败」会回退内联 base64，`file_id` 失效这条
    /// 则只换成文本占位：本地副本丢了，没法内联）。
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
                    "text": "图片已失效（file_id 不再可用），需要时重新 read 该文件",
                });
                changed = true;
            }
        }
        if changed {
            for id in &stale_ids {
                self.invalidate_file(id);
            }
        }
        changed
    }

    /// 保证这张图有一个可用的 `file_id`：先落本地副本 → 命中可用缓存就复用，否则上传。
    ///
    /// 未开启（`files_api = false` / `vision = false`）或上传失败 → `None`，由调用方决定是否
    /// 回退内联 base64。缓存**不落盘**（[`Session::files`] 是运行时数据），第一次用到图时先跟
    /// 服务端对一次账（[`Session::sync_files`]）。
    async fn ensure_image_file(&mut self, data: &[u8], mime: &str) -> Option<String> {
        if !(self.config.files_api && self.config.vision) {
            return None;
        }
        // 本地副本（内容寻址：同图只落一份；扩展名由 mime 归一，见 `config::image_ext`）
        let local = match self
            .config
            .storage
            .store(None, config::StoreType::Blob { data, mime })
        {
            Ok(path) => path,
            Err(e) => {
                crate::log::warn(format!("[warn] 图片本地副本写入失败: {e}"));
                return None;
            }
        };
        let image_hash = config::name_of(&local); // `img-<hash>`
        self.sync_files().await;
        if let Some(entry) = self.files.get(&image_hash)
            && entry.usable()
        {
            return Some(entry.file_id.clone());
        }
        // 上传名 = `img-<hash><ext>`：服务端能按名字**反解回本地 id** —— `sync_files` 靠这个
        // 把上过传的图重新认回来（服务端不去重，但至少不会因为缓存丢了就重复上传）。
        let filename = format!("{image_hash}{}", config::image_ext(mime));
        let uploaded = match self
            .llm
            .upload_file(
                data.to_vec(),
                &filename,
                mime,
                self.config.files_ttl_days as i64,
            )
            .await
        {
            Ok(v) => v,
            Err(e) => {
                // 上传失败由调用方决定是否回退内联（`settle_output`），这里只记一笔
                crate::log::warn(format!("[warn] 图片上传失败，将回退内联 base64: {e}"));
                return None;
            }
        };
        self.files.insert(
            image_hash,
            ImageEntry {
                file_id: uploaded.id.clone(),
                expires_at: uploaded.expires_at,
                local,
            },
        );
        Some(uploaded.id)
    }

    /// 跟服务端对一次账（**一次会话一次**，失败也置位）：`GET /files` 里叫 `img-<hash>.<ext>`
    /// 的条目就是我们的上传件 → 重建 [`Session::files`]。
    ///
    /// 这张表**不落盘**，所以它是"丢了能重建"的缓存：换机器 / 缓存被清 → 靠这次同步认回来，
    /// 不用重传。列表是账号级的（会带别的会话传的图），无害 —— 它只是一个 `hash → id` 的表。
    async fn sync_files(&mut self) {
        if self.files_synced {
            return;
        }
        self.files_synced = true;
        let files_dir = self.config.storage.files();
        let items = match self.llm.list_files().await {
            Ok(items) => items,
            Err(e) => {
                crate::log::warn(format!("[warn] 图片缓存同步失败（用本地缓存继续）: {e}"));
                return;
            }
        };
        for item in items {
            let Some(name) = item.filename.as_deref() else {
                continue;
            };
            let Some((stem, _ext)) = name.split_once('.') else {
                continue;
            };
            if !stem.starts_with("img-") {
                continue; // 不是我们传的（`pie files upload` 之类）
            }
            self.files.insert(
                stem.to_string(),
                ImageEntry {
                    file_id: item.id,
                    expires_at: item.expires_at,
                    local: files_dir.join(name),
                },
            );
        }
    }

    /// 把某个 `file_id` 标成失效（服务端删了 / 换了 key）：下次同图重新上传。
    fn invalidate_file(&mut self, file_id: &str) {
        for entry in self.files.values_mut() {
            if entry.file_id == file_id {
                entry.expires_at = Some(0); // 0 = 早就过期 → 下次同图直接重传
            }
        }
    }

    /// 整份重写会话：**先 `meta.json`、后 `messages.jsonl`**（顺序见下面的注释）。
    ///
    /// 首次 `save` 才把会话目录建出来（`Session::new` 不建：避免在 `sessions/` 里堆空目录）。
    pub fn save(&self) -> Result<(), String> {
        let dir = self.path.clone();
        fs::create_dir_all(&dir).map_err(|e| format!("创建会话目录失败 {}: {e}", dir.display()))?;
        let mut meta = json!({
            "usage": self.usage,
            "windows": self
                .windows
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>(),
            "cwd": std::env::current_dir()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
        });
        if let Some(t) = &self.title {
            meta["title"] = json!(t);
        }
        if let Some(parent) = &self.parent {
            meta["parent"] = json!(parent);
        }
        if !self.compaction_events.is_empty() {
            meta["compaction_events"] = json!(self.compaction_events);
        }
        // `state`：内置 `repl` + 插件工具的裸 JSON。空的就整个不写（没跑过 repl 的会话
        // 不该多一个键）。`Session.files` **不落盘**：它是运行时缓存，能从 `GET /files` 重建。
        let state = state_object(&self.state);
        if state.as_object().is_some_and(|o| !o.is_empty()) {
            meta["state"] = state;
        }
        // **顺序纪律：先写可退化的派生层，最后写唯一真相。**
        //
        // `/clear` 是唯一让两者同时大改的操作：meta 超前（登记了归档块、消息还没清）→ resume 会
        // 重建摘要 + 还留着完整历史 = 重复，数据都在；反过来（消息已清、归档块没登记）→ 那段历史
        // **静默丢失**。宁可重复，不可丢失 —— 别把这两行的顺序改反。
        //
        // 原子性由 `Storage::write_file`（同目录临时件 + rename）保证。
        let storage = &self.config.storage;
        let meta_path = dir.join(META_FILE);
        storage
            .write_file(&meta_path, format!("{}\n", json_line(&meta)?).as_bytes())
            .map_err(|e| format!("写入会话元数据失败 {}: {e}", meta_path.display()))?;

        let mut out = String::new();
        for m in &self.messages {
            out.push_str(&json_line(m)?);
            out.push('\n');
        }
        let messages_path = dir.join(MESSAGES_FILE);
        storage
            .write_file(&messages_path, out.as_bytes())
            .map_err(|e| format!("写入会话消息失败 {}: {e}", messages_path.display()))?;
        Ok(())
    }

    /// 恢复 / 新建后的概览（CLI 提示用）。
    pub fn summary(&self) -> String {
        format!("{} 轮历史，{} 次请求", self.turn_count, self.usage.calls)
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

    /// 手动压缩（`/compact`）：不看水位，按 `mode` 压；轮次级一路压到不能再压。
    /// **不含会话级**（整窗口归档是 `/clear` 的事）。
    pub fn compact(&mut self, mode: context::CompactMode) -> context::CompactStats {
        let (stats, events) = context::compact(&mut self.messages, &self.config, &self.path, mode);
        self.compaction_events.extend(events);
        stats
    }

    /// 完整转录：按消息顺序**展开压缩指针**——工具级还原落盘全文，轮次级 / 会话级还原原始消息序列。
    ///
    /// 给 TUI resume 回放用：会话里存的是「摘要 + 指针」，照着回放看着没头没尾；展开才是当初界面上
    /// 真正出现过的内容。落盘文件不在（被 `context gc` 收走）
    /// 就退回压缩形式本身。
    ///
    /// 不再把压缩流水里「已不在消息中」的原文追加到末尾——那些原文要么仍在消息
    /// 里（各自展开）、要么属于已归档的窗口块（走 `windows` 重建的摘要消息），另追加一遍只会让回放
    /// 顺序错乱。
    pub fn full_history(&self) -> Vec<Message> {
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

    /// 每轮开头校准 `messages[0]` 末尾的「运行时状态」节（cwd 之类）。
    ///
    /// 把最后一次出现的标题之前那段原样留下、尾部重拼 —— 幂等：cwd 没变时结果逐字相同，
    /// 服务端提示词前缀缓存照旧命中（所以不必先比较再赋值）。
    ///
    /// 为什么住 `messages[0]` 而不是历史里的一条 system：见 [`config::runtime_state`]。
    fn refresh_runtime_state(&mut self) {
        // 那节现在有两块：cwd（每轮现取）+ 解释器跑过的代码（**只列已被压缩带走的**）
        let state = config::runtime_state(&self.repl_section());
        let Some(prompt) = self.messages.first_mut() else {
            return;
        };
        let text = prompt.content_text();
        let base = match text.rfind(config::RUNTIME_STATE_HEADING) {
            Some(at) => &text[..at], // 含标题前面那两个空行（原来怎么拼就怎么留）
            None => text.as_str(),   // 旧会话 / 手改过（没节）→ 直接接在末尾
        };
        *prompt = Message::system(format!("{base}{state}"));
    }

    /// 压缩之后把刚消失的代码块补进那节（每次 `maybe_compact` 后调）。
    ///
    /// 全 0 说明什么都没压 → **一个字节都别动**（否则会白打掉前缀缓存）。
    fn refresh_after_compaction(&mut self, stats: &context::CompactStats) {
        if stats.tools > 0 || stats.turns > 0 {
            self.refresh_runtime_state();
        }
    }

    /// 每轮开头把消息里**还没记过**的 `repl` 代码块收进 `repl_blocks`。
    ///
    /// 幂等（按 call id 去重，重复扫不会重复记）。当前这轮不在压缩的受害范围里
    /// （轮次级只压「已完成」的轮，会话级只由用户手动 `/clear`）→ 下一轮再收也来得及。
    fn collect_repl_blocks(&mut self) {
        // 日志住在会话状态槽里（`state::ReplState`）：它比消息活得久，压缩把 `tool_calls` 删掉
        // 之后还得靠它把那几个 cell 摆回 system prompt。
        let log = self.state.repl();
        let seen: HashSet<String> = log.snapshot().into_iter().map(|b| b.id).collect();
        let mut fresh: Vec<ReplBlock> = Vec::new();
        for m in &self.messages {
            for call in m.tool_calls.iter().flatten() {
                if call.function.name != "repl" || seen.contains(&call.id) {
                    continue;
                }
                let Some(code) = serde_json::from_str::<Value>(&call.function.arguments)
                    .ok()
                    .and_then(|v| v.get("code").and_then(Value::as_str).map(str::to_string))
                else {
                    continue;
                };
                let mut code = code;
                if code.chars().count() > REPL_BLOCK_MAX_CHARS {
                    code = code.chars().take(REPL_BLOCK_MAX_CHARS).collect::<String>();
                    code.push_str("\n# …（本 cell 过长，完整见原文）");
                }
                fresh.push(ReplBlock {
                    id: call.id.clone(),
                    code,
                });
            }
        }
        if !fresh.is_empty() {
            log.record(fresh); // 去重 + 上限都在里面
        }
    }

    /// 那节里列什么：**日志里 id 已经不在 `messages` 里的那些** cell（= 被压缩带走的）。
    ///
    /// 于是它有两条白拿的性质：两次压缩之间消息没变 → 返回值**逐字相同**（缓存不受影响）；
    /// 刚被压走东西的那一刻才变 —— 而那正是缓存已经全废的时刻。
    fn repl_section(&self) -> String {
        // 日志住在会话状态槽里（见 `state::ReplState`）：只列**已被压缩带走**的 cell。
        let blocks = self.state.repl().snapshot();
        let live: HashSet<&str> = self
            .messages
            .iter()
            .flat_map(|m| m.tool_calls.iter().flatten())
            .map(|c| c.id.as_str())
            .collect();
        let gone: Vec<&str> = blocks
            .iter()
            .filter(|b| !live.contains(b.id.as_str()))
            .map(|b| b.code.as_str())
            .collect();
        if gone.is_empty() {
            return String::new();
        }
        // 字符预算跟窗口成比例：小窗口的模型不该被这节挤爆（大窗口够放完 24 个 cell）。
        let mut budget = (self.config.context_budget() / 32).max(2_000);
        let mut start = gone.len();
        for i in (0..gone.len()).rev() {
            let n = gone[i].chars().count();
            if budget < n && start != gone.len() {
                break; // 至少放最近一个；再多放不下了就停
            }
            budget = budget.saturating_sub(n);
            start = i;
        }
        let mut out = format!(
            "解释器里跑过的代码（列了 {} 个 cell，**只列已被压缩带走的** —— 最近跑的那几个 cell 还在上面的对话里）：\n```python\n",
            gone.len() - start
        );
        for (i, code) in gone[start..].iter().enumerate() {
            out.push_str(&format!("# cell {}\n{code}\n\n", start + i + 1));
        }
        out.push_str("```");
        if start > 0 {
            out.push_str(&format!(
                "\n（更早的 {start} 个不列出来了；逐条转录/输出用 `history()`，或看 `[轮次原文已保存: …]` 的原文）"
            ));
        }
        out
    }

    /// 转录快照的路径：**临时目录** + 会话路径的 hash。
    ///
    /// 放临时目录是为了不占数据目录（一次性子 agent 也会写它，不该在 `sessions/` 里留垃圾）；
    /// 带 hash 是为了并行会话互不打架（父 agent 的界面与它派生的子 agent 各读各的）。
    fn transcript_path(&self) -> PathBuf {
        let id = config::hash_id(self.path.to_string_lossy().as_bytes());
        std::env::temp_dir().join(format!("pie-transcript-{id}.jsonl"))
    }

    /// 把当前（**压缩态**）转录写一份快照给解释器 —— `repl` 的 `history()` 读它。
    ///
    /// 为什么不让解释器直接读会话文件：那个文件**只在退出 / `/save` 时**落盘，会话进行中
    /// 它根本还不存在（一次性会话更是永远不落盘）。每轮开头重写一次的代价只是一次内存
    /// 序列化，换来「解释器里随时拿得到完整转录」。写盘走「临时文件 + 改名」，
    /// 读到的一定是完整的一份（不撞上半截 JSON）。
    fn write_transcript(&self) {
        let path = self.transcript_path();
        let mut body = String::new();
        for m in &self.messages {
            match json_line(m) {
                Ok(line) => {
                    body.push_str(&line);
                    body.push('\n');
                }
                Err(e) => crate::log::warn(format!("[转录快照] 序列化失败: {e}")),
            }
        }
        let tmp = path.with_extension("tmp");
        let done = std::fs::write(&tmp, body.as_bytes()).and_then(|_| std::fs::rename(&tmp, &path));
        if let Err(e) = done {
            crate::log::warn(format!("[转录快照] 写入失败 {}: {e}", path.display()));
        }
    }

    /// 只留 system prompt（`/clear` 的一半：换窗口）。
    #[allow(dead_code)] // 入口是交互层的 `/clear`
    pub fn reset(&mut self) {
        self.messages.truncate(1);
        // 历史没了 → `state` 里的引用（`repl` 的代码块 / 画布图）也就成了噪声
        self.state.repl().clear();
        self.state.tool_states().clear();
    }

    /// `/clear`：把当前窗口（system 与**既有窗口摘要**除外）整块写进 `~/.pie/windows/` 落盘，开新窗口。
    ///
    /// 新窗口 = 重建的 system prompt + **所有**窗口块的「摘要 + 指针」（旧摘要原地留着，
    /// 末尾接上刚归档那一块的新摘要）：可见上下文立刻瘦下来，原文仍在 `~/.pie/windows/`
    /// 可经指针回查（`full_history` / resume 都能展开）。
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
        if let Some((path, event)) = context::compact_session(
            &mut self.messages,
            &session_config,
            &self.config.storage,
            &self.path,
        )? {
            self.compaction_events.push(event);
            self.bus.send(
                Event::Session(SessionEvent::Cleared {
                    archived: path.clone(),
                    count: before,
                }),
                None,
            );
            self.windows.push(path);
        }
        // `/clear` 的特性（兜底没有）：system prompt 顺便重建一次（记忆变化要反映进来；
        // cwd 那节每轮也会被 `refresh_runtime_state` 重拼）
        self.messages[0] = Message::system(config::build_system_prompt(
            &self.config,
            self.config.system_prompt.as_deref(),
            &self.config.append_system_prompt,
        ));
        Ok(self.windows.len())
    }

    /// `/stat` 的报告文本：
    /// 上下文占用（API 上报）/ 水位 / 输入预算 / 各角色条数 / 压缩事件 / API 用量。
    pub fn usage_report(&self) -> String {
        let limit = self.config.context_budget();
        let reserved = match self.config.reserved_tokens {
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
            config::thousands(self.config.context_window as i64)
        ));
        parts.push(format!("各角色条数：{roles_txt}"));

        let mut counts = [0i64; 3];
        let mut evicted: i64 = 0;
        let mut folded: i64 = 0;
        for e in &self.compaction_events {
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
            self.compaction_events.len(),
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
        // 取消信号与动作入口共享同一个 `Cancel`（立即档的 `cancel()` 与 TUI 的 Esc 一个语义）
        let cancel = Cancel::new();
        let mut session = Self {
            path,
            config: config.clone(),
            llm,
            registry,
            intercept: None,
            state: std::sync::Arc::new(SessionState::default()),
            compaction_events: Vec::new(),
            messages: vec![Message::system(config::build_system_prompt(
                config,
                config.system_prompt.as_deref(),
                &config.append_system_prompt,
            ))],
            usage: UsageTracker::default(),
            windows: Vec::new(),
            files: HashMap::new(),
            files_synced: false,
            title: None,
            parent: None,
            turn_count: 0,
            available_models: None,
            bus: EventBus::new(),
            actions: Actions::new(cancel.clone()),
            cancel,
            extensions: Vec::new(),
        };
        session.attach_extensions();
        session
    }

    /// 把 `Registry` 里带的插件订阅挂到本会话的事件总线上（`pyplugin::load` 装进来的）。
    ///
    /// 为什么不在 `Registry` 里就把回调挂上：宿主是**进程级**的（多个会话复用），订阅是
    /// **会话级**的 —— 只有会话建好了才知道「现在是谁」。凭据存进 [`Session::extensions`] 保活。
    fn attach_extensions(&mut self) {
        // 会话身份：宿主帧（事件与动作）都带它 —— 宿主是进程级共享的，得让它知道这是哪个会话。
        let session_id = config::name_of(&self.path);
        // 动作入口登记进进程级路由：宿主发来的方法调用靠 `session_id` 找到本会话。
        // （即便没有插件订阅也要登记：动作与订阅是两条通道。）
        self.registry
            .route_actions(&session_id, self.actions.clone());
        if self.registry.extensions().is_empty() {
            return;
        }
        let base = json!({
            "session_id": session_id,
            "session_path": self.path.display().to_string(),
            "cwd": std::env::current_dir()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
            "model": self.config.model,
        });
        let state = self.state.clone();
        for hook in self.registry.extensions().to_vec() {
            for kind in &hook.subscribe {
                let hook = hook.clone();
                let base = base.clone();
                let state = state.clone();
                // `state` 按事件分级带：`tool_call` 带**该工具**那份、delta 不带（一轮上千帧）、
                // 其余低频事件带全量 —— 见 `extension_ctx`。
                self.extensions.push(self.bus.on(kind, move |event| {
                    let ctx = extension_ctx(&base, event, &state);
                    (hook.on_event)(event, &ctx)
                }));
            }
        }
    }

    /// **apply point**：把扩展排下的动作执行掉（宿主发来的方法调用，见 [`crate::action`]）。
    ///
    /// 只有拿到 `&mut self` 的地方能调 —— 现在就 `aturn` 的「每步开头」一处（那里上一批工具已回填完，
    /// 改配置 / 压缩都不会把序列弄乱）。立即档（`cancel`）走不到这儿：它在 [`crate::action::Actions`]
    /// 里当场就办了。
    ///
    /// `pub(crate)`：`pyplugin` 的集成测试靠它把「真插件排的队」推到 apply point（那一端不许走
    /// `aturn` —— 测试里不能真发模型请求）。
    pub(crate) fn drain_actions(&mut self) {
        for MethodCall { method, args } in self.actions.take() {
            match method.as_str() {
                "set_model" => match args.get("name").and_then(Value::as_str) {
                    Some(name) => {
                        let note = self.set_model(name);
                        crate::log::warn(format!("[扩展] {note}"));
                    }
                    None => crate::log::warn("[扩展] set_model 缺 name 参数"),
                },
                "set_reasoning_effort" => match args.get("level").and_then(Value::as_str) {
                    Some(level) => {
                        let note = self.set_reasoning_effort(level);
                        crate::log::warn(format!("[扩展] {note}"));
                    }
                    None => crate::log::warn("[扩展] set_reasoning_effort 缺 level 参数"),
                },
                "compact" => {
                    let mode = match args.get("mode").and_then(Value::as_str) {
                        Some("tools") => context::CompactMode::Tools,
                        Some("turns") => context::CompactMode::Turns,
                        _ => context::CompactMode::Auto,
                    };
                    let stats = self.compact(mode);
                    crate::log::warn(format!(
                        "[扩展] 已压缩（工具级 {} / 轮次级 {}）",
                        stats.tools, stats.turns
                    ));
                }
                "clear_window" => match self.clear_window() {
                    Ok(count) => {
                        crate::log::warn(format!("[扩展] 已归档当前窗口（累计 {count} 块）"))
                    }
                    Err(e) => crate::log::warn(format!("[扩展] 归档窗口失败: {e}")),
                },
                "reset" => {
                    self.reset();
                    crate::log::warn("[扩展] 已清空历史（只留 system prompt）");
                }
                other => crate::log::warn(format!("[扩展] 未知动作: {other}")),
            }
        }
    }
}

/// 一条 JSONL 行（落盘共用）：`serde_json` 序列化 + **转义行分隔类控制符**（见下）。
fn json_line<T: serde::Serialize>(value: &T) -> Result<String, String> {
    let json = serde_json::to_string(value).map_err(|e| e.to_string())?;
    Ok(escape_control_chars(json))
}

/// 把 JSON 文本里**裸的** C1 控制符（U+0080–U+009F）与 U+2028/U+2029 换成 `\uXXXX`。
///
/// `serde_json` 只转义 C0（U+0000–U+001F），C1 与两个 Unicode 行分隔符在 JSON 里合法、会原样落盘；
/// 但按「Unicode 行边界」切行的读者（`splitlines()` 那一类、部分编辑器与
/// 日志工具）会把 **U+0085 当换行** → 一条消息被劈成两半、整份 JSONL 读不出来（工具输出里出现这些
/// 字节一点不稀奇：转义序列 dump、二进制预览）。落盘前转义掉，读回来还是同一个字符。
///
/// 替换在整个 JSON 文本上做是安全的：结构部分是纯 ASCII，这些字符只可能出现在字符串字面量里。
fn escape_control_chars(json: String) -> String {
    fn needs_escape(c: char) -> bool {
        matches!(c, '\u{80}'..='\u{9f}' | '\u{2028}' | '\u{2029}')
    }
    if !json.chars().any(needs_escape) {
        return json; // 绝大多数消息没有 → 不重写
    }
    let mut out = String::with_capacity(json.len() + 8);
    for c in json.chars() {
        if needs_escape(c) {
            out.push_str(&format!("\\u{:04x}", c as u32));
        } else {
            out.push(c);
        }
    }
    out
}

// ---------------------------------------------------------------- 图片文件管理
//
// 本地那一侧的事都在这里（`llm.rs` 只放 Files API 协议）：内容寻址副本 + `Session.files`
// 上传缓存（**运行时**，能从 `GET /files` 重建）。目录本身住 `config::Storage`
// （`sessions()` / `files()`）——磁盘布局一处可见。

/// 一张图的上传缓存（**运行时**，不落盘）：能从 `GET /files` 重建，所以丢了只重传。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageEntry {
    /// 服务端上传件 id（历史消息里的 `file` 块引用的就是它）。
    pub file_id: String,
    /// 过期时间（unix 秒）；`None` = 服务端永久件。`Some(0)` = 已被标失效 → 下次重传。
    pub expires_at: Option<i64>,
    /// 本地副本（`files/img-<hash>.<ext>`）——`files list` 展示用；副本被手工删了也照记。
    pub local: PathBuf,
}

impl ImageEntry {
    /// 还能不能直接用：未标失效、未过期（留 1 分钟余量，别卡在过期边缘）。
    fn usable(&self) -> bool {
        match self.expires_at {
            None => true,
            Some(t) => config::now().as_secs_f64() < t as f64 - 60.0,
        }
    }
}

/// `id` 解析：None → 时间戳**目录名**；纯名字 → `<sessions>/<name>/`；带目录/绝对路径 → 原样。
fn resolve_dir(sessions: &Path, id: Option<&str>) -> PathBuf {
    match id {
        None => sessions.join(format!("chat-{}", timestamp())),
        Some(id) => {
            let p = Path::new(id);
            let is_path = p.is_absolute() || p.parent().is_some_and(|d| !d.as_os_str().is_empty());
            if is_path {
                p.to_path_buf()
            } else {
                sessions.join(p)
            }
        }
    }
}

/// `<本地时间 YYYYMMDD-HHMMSS>_<微秒 6 位>`：看得懂时间、仍可字典序排、同一秒内不撞车。
fn timestamp() -> String {
    let now = config::now();
    // `fmt_local_stamp` 吃 `i64`（unix 秒，1970 前为负）；`now()` 给的 `u64` 在 5840 亿年后才溢出。
    let stamp = config::fmt_local_stamp(now.as_secs() as i64);
    format!("{stamp}_{:06}", now.subsec_micros())
}

/// 目录里最新的会话；`cwd` 匹配的优先。
///
/// ⚠ **按 `messages.jsonl` 的 mtime 排**，不能按目录 mtime：目录只在增删条目时变，
/// 改文件内容不动它 —— 那样「最近的会话」会选错。
fn latest_in(dir: &Path, cwd: Option<&str>) -> Option<PathBuf> {
    let mut dirs: Vec<(SystemTime, PathBuf)> = fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .filter(|p| meta_parent(p).is_none()) // **子会话不参与 `-r`**（否则它一跑就抢走 resume）
        .filter_map(|session| {
            let messages = session.join(MESSAGES_FILE);
            let mtime = messages.metadata().ok()?.modified().ok()?;
            Some((mtime, session))
        })
        .collect();
    dirs.sort_by_key(|f| std::cmp::Reverse(f.0)); // mtime 降序
    if let Some(cwd) = cwd
        && let Some((_, path)) = dirs
            .iter()
            .find(|(_, p)| meta_cwd(p).as_deref() == Some(cwd))
    {
        return Some(path.clone());
    }
    dirs.first().map(|(_, p)| p.clone())
}

/// 读 `<dir>/meta.json` 里的 `parent`（`None` = 主会话）。
fn meta_parent(dir: &Path) -> Option<String> {
    let text = fs::read_to_string(dir.join(META_FILE)).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    value
        .get("parent")
        .and_then(Value::as_str)
        .map(str::to_string)
}

/// 读 `<dir>/meta.json` 里的 `cwd`（旧会话 / 没写过 → None）。
fn meta_cwd(dir: &Path) -> Option<String> {
    let text = fs::read_to_string(dir.join(META_FILE)).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    value.get("cwd").and_then(Value::as_str).map(str::to_string)
}

/// `meta["state"]` 那个 object（落盘与事件帧共用）：内置 `repl` + 插件工具的裸 JSON。
fn state_object(state: &SessionState) -> Value {
    let mut out = serde_json::Map::new();
    let blocks = state.repl().snapshot();
    let images = state.repl().images();
    if !blocks.is_empty() || !images.is_empty() {
        let mut repl = serde_json::Map::new();
        if !blocks.is_empty() {
            repl.insert("blocks".into(), json!(blocks));
        }
        if !images.is_empty() {
            repl.insert("images".into(), json!(images));
        }
        out.insert("repl".into(), Value::Object(repl));
    }
    for (tool, value) in state.tool_states().snapshot() {
        out.insert(tool, value);
    }
    Value::Object(out)
}

/// 事件帧里的 `ctx`：在静态事实之上按事件**分级**带 `state`。
///
/// - `tool_call` → 带**这次要调的那个工具**的 state（插件最常见的用法：调用前查一眼自己记的东西）；
/// - `content_delta` / `reasoning_delta` → **不带**（一轮上千帧，每帧塞一份是纯浪费）；
/// - 其余低频事件（`turn_start` / `turn_done` / `message` / `compacted` / …）→ 带全量。
fn extension_ctx(base: &Value, event: &Event, state: &SessionState) -> Value {
    let mut ctx = base.clone();
    match event {
        Event::Turn(TurnEvent::ToolCall { name, .. }) => {
            ctx["state"] = state.tool_states().get(name).unwrap_or_else(|| json!({}));
        }
        Event::Turn(TurnEvent::ContentDelta { .. })
        | Event::Turn(TurnEvent::ReasoningDelta { .. }) => {}
        _ => ctx["state"] = state_object(state),
    }
    ctx
}

fn first_line(text: &str) -> Option<String> {
    let line = text.trim().lines().next().unwrap_or("").trim();
    (!line.is_empty()).then(|| line.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::{FunctionCall, Usage};
    use crate::state::REPL_BLOCKS_MAX;

    /// 测试用数据目录：跟随进程级 `PIE_HOME`（`pie_dir_tmp` + `env_lock` 那套）。
    fn storage() -> config::Storage {
        config::Storage::default()
    }

    /// 落一张图片副本 → 路径（`StoreType::Blob` 的薄包装，只为测试读起来短）。
    fn blob(data: &[u8], mime: &str) -> PathBuf {
        storage()
            .store(None, config::StoreType::Blob { data, mime })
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
        crate::config::ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner())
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

    fn llm() -> LlmClient {
        LlmClient::new(&Config::default()).expect("client")
    }

    fn registry() -> Registry {
        Registry::new(Default::default())
    }

    /// 跑一批工具的会话（不落盘、不碰 `~/.pie`）：`tool_call` 只需要一个 `&Session`。
    fn session() -> Session {
        Session::ephemeral(&Config::default(), llm(), registry())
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
            move |e: &Event| {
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
            let s = session();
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
            let s = session();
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

    /// `/clear`：把当前窗口写进 `~/.pie/windows/`、只留「system + 各窗口块的摘要/指针」，
    /// 而且这段历史**能经 `full_history` 原样展开回来**（归档不能丢信息）。
    #[test]
    fn clear_window_archives_and_expands_back() {
        let _g = env_lock();
        let dir = pie_dir_tmp("clear");
        let mut s = Session::at(dir.join("s.jsonl"), &Config::default(), llm(), registry());
        s.push_user("第一问");
        s.messages.push(Message {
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
        assert!(text.contains("[历史窗口:"), "{text}");
        assert!(text.contains("第一问"), "{text}");

        // 压缩流水里记了一条会话级事件（就在 `Session.compaction_events`，随 save 落盘）
        let events: Vec<&context::CompactEvent> = s
            .compaction_events
            .iter()
            .filter(|e| matches!(e, context::CompactEvent::Session { .. }))
            .collect();
        assert_eq!(events.len(), 1, "{:?}", s.compaction_events);
        let (hash, path) = match events[0] {
            context::CompactEvent::Session { hash, path, .. } => (hash, path),
            other => panic!("期望会话级事件：{other:?}"),
        };
        // `raw_hash` 是从落盘路径反推的（`store` 只返回路径）→ 必须等于文件名里那段
        assert_eq!(
            hash,
            &config::hash_of(&block),
            "raw_hash 要跟文件名一致：{:?}",
            s.compaction_events
        );
        assert_eq!(path, &block);

        // save → load：流水跟着 `meta.json` 一起往返（与消息里的指针同一趟车）
        s.save().expect("save");
        // 落盘形状：类型看 `kind` 标签，不再写冗余的 `level`
        let saved = std::fs::read_to_string(s.path.join("meta.json")).unwrap();
        let meta = saved.as_str();
        assert!(meta.contains("\"kind\":\"session\""), "{meta}");
        assert!(!meta.contains("\"level\""), "{meta}");
        let back =
            Session::load(&s.path, &s.config, s.llm.clone(), s.registry.clone()).expect("load");
        assert_eq!(back.compaction_events.len(), s.compaction_events.len());
        assert_eq!(back.compaction_events[0].raw_path(), events[0].raw_path());

        // 归档的信息一条不少（展开回原样）
        let full = s.full_history();
        let roles: Vec<&str> = full.iter().map(|m| m.role.as_str()).collect();
        assert_eq!(roles, ["system", "user", "assistant", "user"], "{roles:?}");

        // 第二次 /clear：新窗口里没东西可归档 → 块数不变
        assert_eq!(s.clear_window().expect("再来一次"), 1);
        assert_eq!(s.windows.len(), 1);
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
        let mut s = Session::new(&config, Some(path.to_str().unwrap()), llm(), registry());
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
        s.files.insert(
            "img-1".into(),
            ImageEntry {
                file_id: "file-abc".into(),
                expires_at: Some(9_999_999_999),
                local: PathBuf::new(),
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
        // 记录被标失效 → 下次同图重传
        assert_eq!(s.files["img-1"].expires_at, Some(0));
        // 再调一次：已经没 file 块了 → 没改动
        assert!(!s.downgrade_file_blocks());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn blob_is_content_addressed_and_0600() {
        let _g = env_lock();
        let dir = pie_dir_tmp("blob");
        let p1 = blob(b"same-bytes", "image/png");
        let p2 = blob(b"same-bytes", "image/png");
        assert_eq!(p1, p2, "内容寻址：同内容落到同一份副本");
        // 文件名主干就是 id：`img-<sha256[:16]>`（图片那一档留扩展名，是给用户双击用的）
        let stem = p1.file_stem().unwrap().to_string_lossy().into_owned();
        assert!(stem.starts_with("img-") && stem.len() == 20, "{stem}");
        assert!(p1.to_string_lossy().ends_with(".png"), "{p1:?}");
        assert_eq!(std::fs::read(&p1).unwrap(), b"same-bytes");
        assert_ne!(
            stem,
            blob(b"other", "image/png")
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
        let entry = |expires_at: Option<i64>| ImageEntry {
            file_id: "f1".into(),
            expires_at,
            local: PathBuf::new(),
        };
        assert!(entry(None).usable(), "未记有效期 = 永久件");
        assert!(entry(Some(config::now().as_secs() as i64 + 3600)).usable());
        let soon = config::now().as_secs() as i64 + 30; // 不足 1 分钟余量
        assert!(!entry(Some(soon)).usable(), "留 1 分钟余量，别卡在过期边缘");
        assert!(!entry(Some(0)).usable(), "0 = 已被标失效");
    }

    /// 插件工具的裸 JSON（`state.<工具名>`）跟着 `meta.json` 往返；`reset` 清掉、`/clear` 不动。
    #[test]
    fn tool_states_survive_save_and_load() {
        let dir = std::env::temp_dir().join(format!("pie-tool-state-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let config = Config {
            storage: config::Storage::at(&dir),
            ..Default::default()
        };
        let s = Session::new(&config, Some("s"), llm(), registry());
        s.state
            .tool_states()
            .commit("counter", json!({"n": 3, "tags": ["a"]}));
        s.save().unwrap();

        let back = Session::load(&s.path, &s.config, llm(), registry()).expect("load");
        assert_eq!(
            back.state.tool_states().get("counter"),
            Some(json!({"n": 3, "tags": ["a"]}))
        );

        // `reset` 清（历史没了，这些引用就是噪声）
        let mut back = back;
        back.reset();
        assert_eq!(back.state.tool_states().get("counter"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `repl` 出的画布图登记在 `state.repl.images`（`call_id → 本地路径`）：
    /// `-r` 之后画布靠它把图配回那次调用；**不上传**，所以不进 `Session.files`。
    #[test]
    fn repl_canvas_images_land_in_state() {
        let dir = std::env::temp_dir().join(format!("pie-repl-img-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let config = Config {
            storage: config::Storage::at(&dir),
            ..Default::default()
        };
        let mut s = Session::new(&config, Some("s"), llm(), registry());
        let image = config
            .storage
            .store(
                None,
                config::StoreType::Blob {
                    data: b"png-bytes",
                    mime: "image/png",
                },
            )
            .unwrap();
        let call = |id: &str| ToolCall {
            id: id.into(),
            kind: "function".into(),
            function: FunctionCall {
                name: "repl".into(),
                arguments: "{}".into(),
            },
        };
        let out = || {
            let mut o = ToolOutput::text("");
            o.attachments = vec![Attachment::Canvas {
                path: image.clone(),
            }];
            o
        };
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(s.settle_output(&call("c1"), &out()));

        let images = s.state.repl().images();
        assert_eq!(
            images["c1"],
            vec![image.display().to_string()],
            "记下那图是哪次调用产的"
        );
        assert!(s.files.is_empty(), "画布图不上传，不进上传缓存");

        // 同一次调用重复产出 → 不重复记；另一次调用再产出 → 各自的桶
        rt.block_on(s.settle_output(&call("c1"), &out()));
        rt.block_on(s.settle_output(&call("c2"), &out()));
        let images = s.state.repl().images();
        assert_eq!(images["c1"], vec![image.display().to_string()], "不重复");
        assert_eq!(images["c2"], vec![image.display().to_string()]);

        // 落盘 → 读回：画布索引跟着 `meta.state.repl` 走
        s.save().unwrap();
        let back = Session::load(&s.path, &s.config, llm(), registry()).expect("load");
        assert_eq!(back.state.repl().images(), images);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn settle_output_skips_images_when_vision_is_off() {
        let _g = env_lock();
        let dir = std::env::temp_dir().join(format!("pie-vision-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let png = dir.join("x.png");
        std::fs::write(&png, b"fake-png").unwrap();

        let config = Config {
            files_api: true,
            vision: false,
            ..Default::default()
        };
        let mut s = Session::ephemeral(&config, llm(), registry());
        let out = ToolOutput {
            attachments: vec![Attachment::Model {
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
        let files = rt.block_on(s.settle_output(&call, &out));
        assert!(files.is_empty(), "vision 关着就不该传图");
        assert!(s.files.is_empty(), "也不该留上传记录");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `files_api = false`（端点没有 Files API）+ `vision = true`（默认）→ **回退内联 base64**：
    /// `settle_output` 产出 `Delivered::Inline`，消息 content 是 `image_url` part。
    ///
    /// 用 `block_on` 而不是 `#[tokio::test]`：与旁边那个用例同款写法（不过这里没持环境锁）。
    #[test]
    fn settle_output_falls_back_to_inline_without_files_api() {
        let _g = env_lock();
        let dir = std::env::temp_dir().join(format!("pie-settle-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let png = dir.join("x.png");
        std::fs::write(&png, b"fake-png").unwrap();

        let config = Config {
            files_api: false,
            ..Default::default() // vision = true
        };
        let mut s = Session::ephemeral(&config, llm(), registry());
        let text = "已读取图片（数据会随本次请求一起发送；看不到内容说明这次没能投递）";
        let out = ToolOutput {
            attachments: vec![Attachment::Model {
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
        let delivered = rt.block_on(s.settle_output(&call, &out));

        assert_eq!(delivered.len(), 1, "没有 Files API 就该内联");
        assert!(
            matches!(&delivered[0], Delivered::Inline { .. }),
            "{delivered:?}"
        );
        assert!(s.files.is_empty(), "内联不上传，不该有记录");
        let msg =
            Message::tool_result_with_attachments(&call.id, "read", out.to_text(), &delivered);
        let Some(Content::Parts(parts)) = &msg.content else {
            panic!("内联后该是 parts：{:?}", msg.content);
        };
        assert!(parts.iter().any(|p| p["type"] == "image_url"), "{parts:?}");
        assert!(parts.iter().any(|p| p["type"] == "text"), "{parts:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 没开 `files_api`（或模型不支持）时不注入、也不落副本（更不碰网络）。
    ///
    /// 用 `block_on` 而不是 `#[tokio::test]`：环境锁的 guard 不能跨 await 持有。
    #[test]
    fn ensure_image_file_is_none_when_disabled() {
        let _g = env_lock();
        let dir = pie_dir_tmp("disabled");
        let config = Config {
            files_api: false,
            ..Default::default()
        };
        let mut s = Session::new(
            &config,
            Some(dir.join("s").to_str().unwrap()),
            llm(),
            registry(),
        );
        let rt = tokio::runtime::Runtime::new().unwrap();
        assert!(
            rt.block_on(s.ensure_image_file(b"bytes", "image/png"))
                .is_none()
        );
        assert!(s.files.is_empty());
        assert!(
            !storage().files().exists(),
            "不开这个功能就没必要多存一份副本"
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

        let s = Session::load(&path, &Config::default(), llm(), registry()).expect("load");
        assert_eq!(s.messages.len(), 3, "system prompt + 窗口摘要 + 真实消息");
        assert_eq!(s.messages[0].role, "system");
        assert!(s.messages[0].compaction.is_none(), "第一条是当前提示词");
        assert!(
            matches!(s.messages[1].compaction, Some(Compaction::Session { .. })),
            "窗口摘要要重建回来"
        );
        let text = s.messages[1].content_text();
        assert!(text.starts_with(context::WINDOW_SUMMARY_MARKER), "{text}");
        assert!(text.contains("旧问题") && text.contains("旧答复"), "{text}");
        assert_eq!(s.messages[2].role, "user");
        assert_eq!(s.turn_count, 1, "window 摘要不是轮次");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TUI resume 回放用：`full_history()` 按消息顺序展开压缩指针。
    #[test]
    fn full_history_expands_compaction_pointers() {
        let _g = env_lock();
        let dir = pie_dir_tmp("full-history");
        std::fs::create_dir_all(storage().session_context("test-session")).unwrap();
        let config = Config::default();
        let mut s = Session::ephemeral(&config, llm(), registry());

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

        let full = s.full_history();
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

    /// 落盘文件不在了（被 `context gc` 收走）→ 退回压缩形式本身，不装成功。
    #[test]
    fn full_history_falls_back_when_raw_is_gone() {
        let _g = env_lock();
        let dir = pie_dir_tmp("full-history-gone");
        std::fs::create_dir_all(storage().session_context("test-session")).unwrap();
        let config = Config::default();
        let mut s = Session::ephemeral(&config, llm(), registry());

        let turn = raw("[]", "turn");
        let mut summary =
            Message::assistant(format!("[轮次原文已保存: {}]\n\n旧答复", turn.display()));
        summary.compaction = Some(Compaction::turn(Some(&turn), Some(3)));
        s.messages.push(summary);
        std::fs::remove_file(&turn).unwrap();

        let full = s.full_history();
        assert!(
            full.iter()
                .any(|m| m.content_text().contains("[轮次原文已保存")),
            "退回压缩形式：{full:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 转录快照：每轮**重写**（不是追加），解释器的 `history()` 读它。
    ///
    /// 为什么不能让它读会话文件：那个文件只在退出 / `/save` 时落盘，会话进行中根本不存在。
    #[test]
    fn transcript_snapshot_is_rewritten_for_each_turn() {
        let mut s = Session::new(&Config::default(), Some("s.jsonl"), llm(), registry());
        s.push_user("第一问");
        s.write_transcript();
        let snap = s.transcript_path();
        let body = std::fs::read_to_string(&snap).unwrap();
        assert!(body.contains("第一问"), "{body:?}");
        assert_eq!(body.lines().count(), 2, "system + user 各一行：{body:?}");

        s.messages.push(Message::assistant("第一答"));
        s.push_user("第二问");
        s.write_transcript();
        let body2 = std::fs::read_to_string(&snap).unwrap();
        assert_eq!(body2.lines().count(), 4, "重写而不是追加：{body2:?}");
        assert!(
            body2.contains("第二问") && body2.contains("第一答"),
            "{body2:?}"
        );
        let _ = std::fs::remove_file(&snap); // 落在临时目录，测完就收
    }

    /// 会话结束时把快照带走：临时目录里不该攒 `pie-transcript-*`
    /// （OHOS 的 `TMPDIR` 是 `/data/local/tmp`，永远不会自动清）。
    #[test]
    fn transcript_snapshot_is_removed_when_the_session_ends() {
        let dir = std::env::temp_dir().join(format!("pie-rs-transcript-{}", std::process::id()));
        let config = Config {
            storage: crate::config::Storage::at(&dir),
            ..Config::default()
        };
        let mut s = Session::new(&config, Some("s.jsonl"), llm(), registry());
        s.push_user("问一句");
        s.write_transcript();
        let snap = s.transcript_path();
        assert!(snap.exists(), "{} 没写出来", snap.display());

        drop(s);

        assert!(!snap.exists(), "{} 没被删掉", snap.display());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 解释器代码块：**收进日志独立于压缩**（压缩会把 `tool_calls` 删掉），而那节**只列
    /// 已经从对话里消失的** —— 于是两次压缩之间那节逐字不变（缓存），压走之后才补上。
    #[test]
    fn repl_blocks_are_collected_and_listed_only_after_compaction() {
        let dir = std::env::temp_dir().join(format!("pie-rs-blocks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let config = Config {
            storage: crate::config::Storage::at(&dir),
            ..Config::default()
        };
        let repl_call = |id: &str, code: &str| ToolCall {
            id: id.into(),
            kind: "function".into(),
            function: crate::llm::FunctionCall {
                name: "repl".into(),
                arguments: json!({"code": code}).to_string(),
            },
        };
        let mut s = Session::new(&config, Some("blocks.jsonl"), llm(), registry());
        s.messages.push(Message {
            role: "assistant".into(),
            tool_calls: Some(vec![
                repl_call("c1", "df = 1"),
                repl_call("c2", "df.head()"),
            ]),
            ..Default::default()
        });

        // 1) 采集：独立于压缩，只按 call id 去重（重复扫不重复记）
        s.collect_repl_blocks();
        s.collect_repl_blocks();
        let blocks = s.state.repl().snapshot();
        assert_eq!(blocks.len(), 2, "{blocks:?}");
        assert_eq!(blocks[0].code, "df = 1");

        // 2) 还在对话里 → 那节不该列它（避重复）
        s.refresh_runtime_state();
        let live = s.messages[0].content_text();
        assert!(
            !live.contains("df.head()"),
            "还在对话里就不该列进那节：{live}"
        );
        assert!(live.ends_with(&config::runtime_state("")));

        // 3) 什么都没压 → 重拼逐字相同（前缀缓存不受影响）
        s.refresh_runtime_state();
        assert_eq!(s.messages[0].content_text(), live, "没压东西就不该动那节");
        let base = live[..live.rfind(config::RUNTIME_STATE_HEADING).unwrap()].to_string();

        // 4) 模拟轮次级压缩：那两条 tool_calls 被换成一条摘要
        s.messages[1] = Message::assistant("[轮次原文已保存: …]\n\n...[中间过程省略]...\n好了");
        s.refresh_runtime_state();
        let after = s.messages[0].content_text();
        assert!(after.contains("# cell 1\ndf = 1"), "{after}");
        assert!(after.contains("# cell 2\ndf.head()"), "{after}");
        assert!(after.contains("只列已被压缩带走的"), "{after}");
        assert!(
            after.starts_with(&base),
            "标题前面那段不该变（缓存前缀照旧）：{after}"
        );

        // 5) 日志随 `meta["state"]["repl"]` 落盘 → `-r` 之后那节能重建（它是会话状态槽里的一个条目）
        s.save().unwrap();
        let mut loaded = Session::load(&s.path, &config, llm(), registry()).unwrap();
        let reloaded = loaded.state.repl().snapshot();
        assert_eq!(reloaded.len(), 2, "{reloaded:?}");
        loaded.refresh_runtime_state();
        assert!(
            loaded.messages[0].content_text().contains("df.head()"),
            "载入后那节要能重建：{}",
            loaded.messages[0].content_text()
        );
    }

    /// 默认会话目录名：`chat-<本地时间 YYYYMMDD-HHMMSS>_<微秒 6 位>`（可读 + 可字典序排 + 不撞名）。
    #[test]
    fn new_session_dir_is_named_with_a_local_timestamp() {
        let sessions = std::path::Path::new("/tmp/pie-sessions");
        let dir = resolve_dir(sessions, None);
        assert_eq!(dir.parent(), Some(sessions));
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
    fn save_replaces_the_session_file_atomically() {
        let dir = std::env::temp_dir().join(format!("pie-save-atomic-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let config = Config {
            storage: crate::config::Storage::at(&dir),
            ..Config::default()
        };
        let mut s = Session::new(&config, Some("atomic"), llm(), registry());
        s.push_user("第一轮");
        s.save().unwrap();
        let messages = s.path.join("messages.jsonl");
        assert!(
            std::fs::read_to_string(&messages)
                .unwrap()
                .contains("第一轮")
        );

        // 再存一次：**整份替换**（不是追加）——先手工往文件尾塞一行垃圾
        {
            use std::io::Write;
            let mut fh = std::fs::OpenOptions::new()
                .append(true)
                .open(&messages)
                .unwrap();
            fh.write_all("{\"role\":\"user\",\"content\":\"垃圾行\"}\n".as_bytes())
                .unwrap();
        }
        s.save().unwrap();
        let after = std::fs::read_to_string(&messages).unwrap();
        assert!(!after.contains("垃圾行"), "旧内容要整份消失：{after}");

        // 会话目录里不留临时件（`.<名字>.tmp-<pid>`）
        let leftovers: Vec<String> = std::fs::read_dir(&s.path)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "残留临时件：{leftovers:?}");
    }

    /// 扩展排的队：**排队档**在 `submit` 时**不生效**（回执只说「已受理」），到 apply point 才落地；
    /// **立即档**（`cancel`）当场生效（不碰 `&mut self`）。
    #[test]
    fn queued_actions_land_at_the_apply_point_and_immediate_ones_do_not_wait() {
        let mut s = session();
        s.push_user("hi");
        assert_eq!(s.messages.len(), 2, "system + user");

        let receipt = s.actions.submit("reset", json!({}));
        assert_eq!(receipt["effective"], "next_step");
        assert_eq!(s.messages.len(), 2, "排队档不该在 submit 时就生效");

        s.drain_actions();
        assert_eq!(s.messages.len(), 1, "apply point 之后只留 system prompt");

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
            receipt["error"].as_str().unwrap().contains("reset"),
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
                Event::Turn(TurnEvent::ToolCall { name, arguments })
                    if name == "bash" && arguments.contains("rm ") =>
                {
                    Err("检测到 rm".to_string())
                }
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

    /// 事件没在 `Session::NAMES` 里？—— 无关键；这里钉的是：观察者返回 `Ok(())` 不影响任何东西，
    /// 而 `ask` 在任何事件上都能收理由（只有 `tool_call` 拿它去做事）。
    #[test]
    fn ask_collects_reasons_for_any_event_but_only_tool_call_acts() {
        let s = session();
        let _sub = s.on("turn_done", |_| Err("不喜欢的答复".to_string()));
        let reasons = s
            .bus_handle()
            .ask(&Event::Session(crate::event::SessionEvent::TurnDone {
                answer: "x".into(),
                error: None,
                elapsed_ms: 1,
            }));
        assert_eq!(reasons, ["不喜欢的答复"]);
        assert!(
            s.bus_handle()
                .ask(&Event::Turn(TurnEvent::Answer { text: "x".into() }))
                .is_empty()
        );
    }

    /// 日志有上限：超出丢最老的（不能让它变成第二份无限长的历史）。
    #[test]
    fn repl_blocks_are_capped_and_drop_the_oldest() {
        let mut s = Session::new(&Config::default(), Some("cap.jsonl"), llm(), registry());
        for i in 0..(REPL_BLOCKS_MAX + 3) {
            s.messages.push(Message {
                role: "assistant".into(),
                tool_calls: Some(vec![ToolCall {
                    id: format!("c{i}"),
                    kind: "function".into(),
                    function: crate::llm::FunctionCall {
                        name: "repl".into(),
                        arguments: json!({"code": format!("x = {i}")}).to_string(),
                    },
                }]),
                ..Default::default()
            });
        }
        s.collect_repl_blocks();
        let blocks = s.state.repl().snapshot();
        assert_eq!(blocks.len(), REPL_BLOCKS_MAX);
        assert_eq!(blocks[0].code, "x = 3", "丢最老的三个");
        assert_eq!(blocks[REPL_BLOCKS_MAX - 1].code, "x = 26");
    }

    /// 「运行时状态」节活在 `messages[0]` 末尾：每轮重拼、**幂等**（cwd 没变就逐字相同 →
    /// 提示词前缀缓存不失效），cwd 变了只换尾部那节。
    ///
    /// 它不进历史 → 轮次级压缩碰不到它：这正是「把状态变更插成一条 system 消息」那个做法
    /// 的老病（span 就是「两个 user 之间的一切」）的解药。
    #[test]
    fn runtime_state_is_refreshed_in_place_on_the_system_prompt() {
        let _g = env_lock(); // cwd 是进程级的 → 与其它环境类用例串行
        let saved = std::env::current_dir().unwrap();
        let dir = std::env::temp_dir().join(format!("pie-rs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let config = Config {
            storage: crate::config::Storage::at(&dir),
            ..Config::default()
        };
        let mut s = Session::ephemeral(&config, llm(), registry());

        let before = s.messages[0].content_text();
        let heading = config::RUNTIME_STATE_HEADING;
        // ⚠ 别数绝对次数：提示词正文里就可能提到这个标题（`prompts/system.md` 就写了）——
        // 判据是「那一节在**末尾**」，而且重拼不会凭空多出几节。
        assert!(
            before.ends_with(&config::runtime_state("")), // 还没跑过 repl → 那节只有 cwd
            "建会话时那节就该在末尾：{before}"
        );
        let sections = before.matches(heading).count();
        let base = before[..before.rfind(heading).unwrap()].to_string();

        // 幂等：故意连搅两次，逐字相同（不堆出第二节）
        s.refresh_runtime_state();
        s.refresh_runtime_state();
        assert_eq!(s.messages[0].content_text(), before, "cwd 没变就该逐字相同");

        // 轮到新 cwd：下一轮反映进去，而且**只有尾部那节变**（前面那段原样 → 缓存前缀照旧）
        let moved = std::env::temp_dir().join(format!("pie-rs-moved-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&moved);
        std::fs::create_dir_all(&moved).unwrap();
        let moved = moved.canonicalize().unwrap();
        std::env::set_current_dir(&moved).unwrap();
        s.refresh_runtime_state();
        let after = s.messages[0].content_text();
        assert!(after.starts_with(&base), "标题前面的那段不该变：{after}");
        assert_eq!(
            after.matches(heading).count(),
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
            Some(dir.join("s.jsonl").to_str().unwrap()),
            llm(),
            registry(),
        );
        let model_before = s.config.model.clone();
        let msg = s.set_model("deepseek-v4-pro");
        assert!(msg.contains("仅本会话"), "{msg}");
        assert_eq!(s.config.model, "deepseek-v4-pro");
        assert_eq!(s.llm.model, "deepseek-v4-pro", "客户端实例要同步");
        let msg = s.set_reasoning_effort("none");
        assert!(msg.contains("仅本会话"), "{msg}");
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
            context_window: 100_000,
            reserved_tokens: Some(4_000),
            ..Default::default()
        };
        let mut s = Session::new(&config, Some(path.to_str().unwrap()), llm(), registry());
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
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn round_trips_through_jsonl() {
        let config = Config::default();
        let path = tmp("rt.jsonl");
        let mut s = Session::new(&config, Some(path.to_str().unwrap()), llm(), registry());
        assert_eq!(s.path, path);
        s.push_user("第一轮：读一下 Cargo.toml");
        s.messages.push(Message {
            role: "assistant".into(),
            content: Some(Content::Text("好的".into())),
            ..Default::default()
        });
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
            s.compaction_events.len(),
            3,
            "未知 kind 只丢那条：{:?}",
            s.compaction_events
        );
        assert_eq!(s.compaction_events[0].level(), 1);
        assert_eq!(
            s.compaction_events[0].raw_path(),
            old_path.as_path(),
            "旧键 raw_path"
        );
        match &s.compaction_events[1] {
            context::CompactEvent::Session { summary, .. } => assert_eq!(summary, "旧摘要"),
            other => panic!("期望会话级事件：{other:?}"),
        }
        assert_eq!(
            s.compaction_events[2].raw_path(),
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
        s.messages
            .push(Message::tool_result("call_1", "bash", payload));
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
        let meta_text = std::fs::read_to_string(dir.join("meta.json")).expect("read meta");
        escape_check(&meta_text);
        serde_json::from_str::<Value>(meta_text.trim()).expect("meta 是单行合法 JSON");

        let text = std::fs::read_to_string(dir.join("messages.jsonl")).expect("read");
        escape_check(&text);
        assert!(text.contains(r"\u0085"), "{text}");
        // 剩下的换行只有真正的行分隔 → 就是「splitlines 类读者也切不开」
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "{lines:?}"); // system + tool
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
            let mut s = Session::ephemeral(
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
            let mut s = Session::ephemeral(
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
            let mut s = Session::ephemeral(&config, llm(), registry());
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
        let mut s = Session::ephemeral(&config, llm(), registry());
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
            let mut s = Session::ephemeral(
                &config,
                LlmClient::new(&config).expect("client"),
                registry(),
            );
            // 会话生命周期事件也在这里收（这轮要断言的就是它们），所以不用 `collect_turn_events`
            let events: std::sync::Arc<std::sync::Mutex<Vec<Event>>> =
                std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let _sub = s.on("*", {
                let events = std::sync::Arc::clone(&events);
                move |e: &Event| {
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
            let mut s = Session::ephemeral(
                &config,
                LlmClient::new(&config).expect("client"),
                registry(),
            );
            let seen: std::sync::Arc<std::sync::Mutex<Vec<Message>>> = Default::default();
            let _sub = s.on("*", {
                let seen = std::sync::Arc::clone(&seen);
                move |e: &Event| {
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
            move |e: &Event| {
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

    /// 断流留下的「半条回复」（只有 `reasoning_content`、没正文也没 `tool_calls`）：
    /// 回放时服务端会判 400，**整个会话从此每一轮都失败** —— 载入时就丢掉。
    ///
    /// 这份夹具就是 2026-11-03 那个废掉的会话（`chat-20261101-214609_271716`）的形状：
    /// 断流吞了一条 `reasoning_content:"The"`，之后的每一条 user 都被 400 退回。
    ///
    /// 修法是**从那一条起整段丢掉**（不是删掉这一条再把后面接起来）：后面全是那件事的残渣，
    /// 拼出来的东西用户根本没有写过。尾巴停在“断流之前那条正常答复”上。
    #[test]
    fn load_truncates_from_the_first_damaged_message() {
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
            "空 assistant 不该被读回历史：{:?}",
            s.messages
        );
        // 坏消息之后的东西（`继续` / `好`）也一起丢：它们属于那次没正常结束的回合
        assert_eq!(s.messages.len(), 2, "system + user：{:?}", s.messages);
        assert_eq!(
            s.messages.last().map(|m| m.content_text()),
            Some("你好".into())
        );
        assert_eq!(s.turn_count, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 老会话尾巴上「`继续` → `[请求失败]` → `继续` → `[请求失败]`」的痕迹（`chat-20261101-214609`
    /// 那份就是）：从第一条 `[请求失败]` 起整段丢掉 —— 尾巴停在用户**真正问的那句**上，
    /// 而不是一堆「继续」。也**不合并**相邻的 user（那会拼出一条用户没写过的消息）。
    #[test]
    fn load_truncates_at_the_first_error_turn() {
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
        assert!(
            !s.messages.iter().any(is_error_turn),
            "失败收尾不是模型说的话，不该留下：{:?}",
            s.messages
        );
        let roles: Vec<&str> = s.messages.iter().map(|m| m.role.as_str()).collect();
        assert_eq!(
            roles,
            vec!["system", "user", "assistant", "user", "user"],
            "截断点在第一条 [请求失败] 之前：{roles:?}"
        );
        // 相邻的 user 保持原样（不合并、不改写用户说过的话）
        assert_eq!(
            s.messages[3].content_text(),
            "回到本项目，channel 能写进配置吗？"
        );
        assert_eq!(s.messages[4].content_text(), "你好");
        assert!(
            !s.messages
                .iter()
                .filter(|m| m.role != "system")
                .any(|m| m.content_text().contains("继续")),
            "截断之后的东西一条都不留：{:?}",
            s.messages
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 截断点之后哪怕有“看起来正常”的答复也一起丢：那是断掉那一轮的残渣，
    /// 不是这轮真正说过的话（宁可少读，不可把两段不相干的东西接起来）。
    #[test]
    fn truncation_does_not_keep_anything_after_the_damage() {
        let config = Config::default();
        let dir = tmp("truncate-tail");
        let meta = json!({"windows": []});
        let messages: Vec<Value> = serde_json::from_str(
            r#"[
            {"role":"user","content":"问题一"},
            {"role":"assistant","content":"答复一"},
            {"role":"assistant","content":"[请求失败] 500: boom"},
            {"role":"user","content":"问题二"},
            {"role":"assistant","content":"答复二"}
            ]"#,
        )
        .unwrap();
        write_session(&dir, meta, &messages);

        let s = Session::load(&dir, &config, llm(), registry()).expect("load");
        let texts: Vec<String> = s.messages.iter().map(|m| m.content_text()).collect();
        assert_eq!(s.messages.len(), 3, "system + 问题一 + 答复一：{texts:?}");
        assert!(
            !texts
                .iter()
                .any(|t| t.contains("问题二") || t.contains("答复二")),
            "{texts:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 发请求前的自洽检查：运行中（或手改过以后）历史里就是有这种消息，每轮开头清一次。
    #[test]
    fn sanitize_history_drops_empty_assistant_before_a_request() {
        let config = Config::default();
        let mut s = Session::ephemeral(&config, llm(), registry());
        s.push_user("你好");
        s.push_message(crate::llm::Message {
            role: "assistant".into(),
            reasoning_content: Some("The".into()),
            ..Default::default()
        });
        assert_eq!(s.sanitize_history(), 1);
        assert!(s.messages.iter().all(|m| !m.is_empty_assistant()));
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

    /// resume：同 cwd 优先；都不匹配时取 mtime 最新的。
    #[test]
    fn resume_prefers_same_cwd_then_latest() {
        let config = Config::default();
        let dir = std::env::temp_dir().join(format!("pie-sessdir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, cwd: &str, title: &str| {
            let session = dir.join(name);
            let meta = json!({"usage": {"calls": 1}, "windows": [], "cwd": cwd, "title": title});
            write_session(&session, meta, &[json!({"role": "user", "content": "hi"})]);
            session
        };
        let same_cwd = write("a", "/work/dir", "same-cwd");
        std::thread::sleep(std::time::Duration::from_millis(20)); // 拉开 mtime
        let other_cwd = write("b", "/elsewhere", "other-cwd");

        // cwd 匹配优先（哪怕它更旧）
        let s = Session::resume_in(&dir, Some("/work/dir"), &config, llm(), registry()).unwrap();
        assert_eq!(s.title.as_deref(), Some("same-cwd"));
        assert_eq!(s.path, same_cwd);
        // 都不匹配 → 取 mtime 最新
        let s = Session::resume_in(&dir, Some("/nope"), &config, llm(), registry()).unwrap();
        assert_eq!(s.title.as_deref(), Some("other-cwd"));

        // 更新的**子会话**（有 `parent`）不参与 `-r`：否则工具每跑一次就把用户上次的对话挤掉
        std::thread::sleep(std::time::Duration::from_millis(20));
        let child = dir.join("child");
        write_session(
            &child,
            json!({"usage": {"calls": 1}, "windows": [], "cwd": "/nope", "parent": "b"}),
            &[json!({"role": "user", "content": "子任务"})],
        );
        let s = Session::resume_in(&dir, Some("/nope"), &config, llm(), registry()).unwrap();
        assert_eq!(
            s.title.as_deref(),
            Some("other-cwd"),
            "子会话不该抢走 resume"
        );
        assert_eq!(s.path, other_cwd);
        // 空目录 → 报错不 panic
        let empty = std::env::temp_dir().join(format!("pie-sessempty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&empty);
        std::fs::create_dir_all(&empty).unwrap();
        assert!(
            Session::resume_in(&empty, None, &config, llm(), registry())
                .unwrap_err()
                .contains("没有历史会话")
        );
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&empty);
    }
}
