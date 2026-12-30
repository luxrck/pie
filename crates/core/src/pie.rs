//! Pie 连接模型、工具和事件总线。Session 保存历史，Turn 驱动单轮执行。
use crate::llm::ContentPart;
use crate::session::{STAGING_DIR, Session, first_line, path_name_hint, timestamp};
use std::ops::ControlFlow::{Break, Continue};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::json;

use crate::cancel::{CANCEL_TEXT, Cancel};
use crate::config::{self, Config};
use crate::entry::EntryData;
use crate::llm::{Content, LlmClient, LlmError, Message, RequestOptions};
use crate::op::Op;
use crate::state::State;
use crate::sync::LockExt;
use crate::tools::{self, Ctx, Registry, Status, ToolHandle};

use crate::event::{Event, EventBus, Subscription, Topic, TurnStatus};

use crate::context;

use crate::turn::{FollowUp, Turn, TurnInput, TurnOutput, cancelled_calls, publish};

/// 仅接收写入所需的会话和只读环境，单轮执行不借用 Pie。
fn append<'a>(
    session: &'a mut Session,
    bus: &EventBus,
    ctx: &Ctx,
    message: Message,
) -> Result<&'a Message, LlmError> {
    if message.starts_turn() {
        for result in cancelled_calls(session.context()) {
            publish(
                bus,
                session.append(result).map_err(LlmError::Protocol)?,
                None,
            );
        }
        if session.title.is_none()
            && let Some(title) = crate::turn::input_title(&message)
        {
            session.title = Some(title.clone());
            let mut current = ctx.clone();
            current.session.title.clone_from(&title);
            bus.set_ctx(current);
            bus.emit(Topic::Renamed, || json!({"title":title,"auto":true}));
            session.record(EntryData::Title { title, auto: true });
        }
    }
    session.append(message).map_err(LlmError::Protocol)
}

/// 老会话的两个固定文件名（只用于 **fallback 读**；新会话的真相是 `entry::FILE`）。
const MESSAGES_FILE: &str = "messages.jsonl";

fn report_path(path: &Path) -> String {
    let text = path.to_string_lossy();
    #[cfg(windows)]
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        if let Some(share) = rest.strip_prefix(r"UNC\") {
            return format!(r"\\{share}");
        }
        if rest.as_bytes().get(1..3) == Some(b":\\") {
            return rest.to_owned();
        }
    }
    text.into_owned()
}

/// [`Pie::sync_system`] 的两档：整份重建 / 只换运行时那一节。
#[derive(Clone, Copy, PartialEq, Eq)]
enum SystemSync {
    Full,
    Runtime,
}

/// 同一端点的会话共享启动时的请求。尚未返回时先用本地默认值，不阻塞打开会话。
pub type ModelCatalog = std::sync::Arc<std::sync::OnceLock<Vec<crate::llm::ModelInfo>>>;

/// 一份独占执行的环境，对应一个会话。
#[derive(Debug)]
pub struct Pie {
    pub session: Session,
    pub(crate) defaults: crate::sdk::Defaults,
    pub(crate) upstream: Option<Cancel>,
    pub config: Config,
    pub storage: crate::Storage,
    pub llm: LlmClient,
    pub registry: Registry,
    pub state: Arc<State>,
    pub(crate) pending_ops: Arc<std::sync::Mutex<Vec<crate::Op>>>,
    pub inbox: crate::inbox::Inbox,
    pub follow_up: FollowUp,
    /// `GET /models` 的完整条目（窗口 / 输出上限 / 思考档位；**不持久化**）。
    model_infos: Option<ModelCatalog>,
    /// 当前模型的能力信息是否已解析（一次会话一次；`/model` 换模型时清掉重来）。
    model_info_resolved: bool,
    /// 通过 [`Pie::on`] 订阅，运行中可使用事先取得的 bus_handle。
    bus: EventBus,
    resumed: bool,
    /// 当前回合的取消信号。**私有**：对外只经 [`Pie::cancel`]（就地取消）与
    /// [`Pie::cancel_handle`]（回合外先留个句柄）。`turn` 开头会 `reset()`。
    cancel: Cancel,
}

impl Drop for Pie {
    fn drop(&mut self) {
        crate::inbox::unroute(&self.session.path, &self.inbox, None);
        self.bus.emit(
            Topic::Closed,
            || json!({"session_id":config::name_of(&self.session.path)}),
        );
        #[cfg(feature = "wasm")]
        self.state.detach_extensions();
    }
}

impl Pie {
    /// 新建会话：`dir` 给了就落在那儿（**原样**，不拼任何前缀）；`None` →
    /// `<数据根>/sessions/chat-<时间戳>`。
    ///
    /// `llm` / `tools` 由调用方给：
    /// 外面已经建好的客户端 /（可能被 `--tools` 裁剪过的）工具集直接收进来。
    pub fn create(
        config: &Config,
        storage: &crate::Storage,
        dir: Option<&Path>,
        llm: LlmClient,
        registry: Registry,
    ) -> Self {
        let dir = match dir {
            Some(p) => p.to_path_buf(),
            None => storage.sessions().join(format!("chat-{}", timestamp())),
        };
        Self::with_durability(dir, config, storage, llm, registry, true)
    }

    /// **暂存会话**（`pie "任务"` 的一次性模式用）：目录在 `<sessions>/.staging/<id>/`。
    ///
    /// 它和普通会话**没有分支差异**（压缩 / `/clear` / 工具输出落盘 / 租约 / 收件箱全部照常），
    /// 差别只有两处：
    /// - **看不见**：`sessions -l` / `-r` 不扫 `.staging`（没有晋升前就不是“历史会话”）；
    /// - **活不过进程**：自毁时（`Drop`）把目录删掉；要留就 `save()` 把它**提升**到
    ///   `<sessions>/<id>/`（`rename`，同 FS 原子）。
    pub fn staging(
        config: &Config,
        storage: &crate::Storage,
        llm: LlmClient,
        registry: Registry,
    ) -> Self {
        Self::with_durability(
            storage
                .sessions()
                .join(STAGING_DIR)
                // id **不能**带 `ephemeral-`：`header.id` 就是从路径末段取的（`path_name_hint`），
                // 提升之后 id 要和普通会话一样干净（`chat-<戳>`），否则 `-r` 会显示个怪名字。
                .join(format!("chat-{}", timestamp())),
            config,
            storage,
            llm,
            registry,
            false,
        )
    }

    /// 拉取端点可用模型 id 并缓存（`/model` 的候选列表；失败不动旧缓存）。
    pub async fn models(&mut self) -> Result<Vec<String>, LlmError> {
        let infos = self.llm.models().await?;
        self.model_catalog(std::sync::Arc::new(infos.into()));
        Ok(self.model_ids().unwrap_or_default())
    }

    pub fn model_catalog(&mut self, catalog: ModelCatalog) {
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
            .max_output_limit(info.max_output_tokens.map(|n| n as u64));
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
    pub fn reasoning_efforts(&self) -> Vec<String> {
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
    pub fn model(&mut self, name: &str) {
        let previous = std::mem::replace(&mut self.config.model, name.to_string());
        self.llm.model(name);
        // 换模型 → 窗口 / 输出上限 / 思考档位都可能不同，能力信息重新解析
        self.model_info_resolved = false;
        self.config.resolved_context_window = None;
        self.config.resolved_max_output = None;
        self.llm.max_output_limit(None);
        if self.model_entries().is_some() {
            self.apply_model_info();
            self.model_info_resolved = true;
        }
        if previous != name {
            self.bus.set_ctx(self.ctx());
            self.log_llm_change();
            self.bus.emit(
                Topic::ModelChanged,
                || json!({"previous":previous,"current":name}),
            );
        }
    }

    /// 切思考深度（`/thinking <none|low|high|max>`）：同上，**只影响本会话**、不写配置文件。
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
        self.llm.reasoning_effort(now.as_deref());
        if previous != now {
            self.bus.set_ctx(self.ctx());
            self.bus.emit(
                Topic::ThinkingChanged,
                || json!({"previous":previous,"current":now}),
            );
            self.log_llm_change();
        }
    }

    /// 打开指定目录。已有日志走 [`Pie::load`]，空目录走 [`Pie::create`]。
    pub fn open_dir(
        dir: &Path,
        config: &Config,
        storage: &crate::Storage,
        llm: LlmClient,
        registry: Registry,
    ) -> Result<Self, String> {
        if dir.join(crate::entry::FILE).exists() || dir.join(MESSAGES_FILE).exists() {
            Self::load(dir, config, storage, llm, registry)
        } else {
            Ok(Self::create(config, storage, Some(dir), llm, registry))
        }
    }

    /// 从 V4 日志恢复压缩后的模型上下文。
    pub fn load(
        dir: &Path,
        config: &Config,
        storage: &crate::Storage,
        llm: LlmClient,
        registry: Registry,
    ) -> Result<Self, String> {
        Self::load_inner(dir, config, storage, llm, registry, false)
    }

    /// 多会话服务端按日志恢复工作目录。CLI 和 SDK 仍使用调用者指定的目录。
    pub fn load_with_saved_cwd(
        dir: &Path,
        config: &Config,
        storage: &crate::Storage,
        llm: LlmClient,
        registry: Registry,
    ) -> Result<Self, String> {
        Self::load_inner(dir, config, storage, llm, registry, true)
    }

    fn load_inner(
        dir: &Path,
        config: &Config,
        storage: &crate::Storage,
        llm: LlmClient,
        registry: Registry,
        restore_cwd: bool,
    ) -> Result<Self, String> {
        if !dir.join(crate::entry::FILE).exists() && dir.join(MESSAGES_FILE).exists() {
            return Err("不支持旧版 messages.jsonl，需要 v4 session.jsonl".into());
        }
        let (journal, cursor) = crate::entry::read_snapshot(&dir.join(crate::entry::FILE))?;
        let proj = crate::entry::project(&journal.0, &journal.1, None)?;
        // 在构造提示词之前选定目录，避免加载启动目录的项目指令。
        let mut restored_config;
        let config = if restore_cwd
            && let Some(cwd) = proj.cwd.as_deref().map(Path::new)
            && cwd.is_absolute()
            && cwd.is_dir()
        {
            restored_config = config.clone();
            restored_config.cwd = Some(cwd.to_owned());
            &restored_config
        } else {
            config
        };
        let mut agent = Self::create(config, storage, Some(dir), llm, registry);
        agent.resumed = true;

        agent
            .session
            .restore(config, storage, &agent.state, journal, cursor, proj)?;
        agent.bus.set_ctx(agent.ctx());
        agent.sync_system(SystemSync::Full);
        Ok(agent)
    }

    /// 追加一条用户消息（不含模型调用）。
    pub fn push_user(&mut self, text: &str) {
        self.push_message(Message::user(text));
    }

    /// 开头的 system 消息合并为提示词，中间的 system 保持原位。
    fn prepare_messages(&mut self, messages: &mut Vec<Message>) -> Result<(), LlmError> {
        self.ctx().prepare_files(messages)?;
        let count = messages.iter().take_while(|m| m.role == "system").count();
        let system = messages
            .drain(..count)
            .map(|m| m.content_text())
            .filter(|s| !s.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
        if !system.is_empty() {
            self.override_system(system);
        }
        Ok(())
    }

    fn override_system(&mut self, text: String) {
        self.session
            .commit_system(crate::config::SystemPrompt::verbatim(text));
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
    /// 目录**真变了**就广播 [`Topic::CwdChanged`]（与 `/cd` 那条 [`Pie::adopt_process_cwd`]
    /// 同一个事件）：发在重拼之后，监听者看到的是新目录，不是半截状态。
    ///
    /// ⚠ 只影响**接下来**的请求；已经发出去的历史不会被改写（压缩 / 缓存都还按原样）。
    pub fn cwd(&mut self, dir: &Path) {
        let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
        let previous = self.effective_cwd();
        let changed = self.config.cwd.as_deref() != Some(dir.as_path());
        self.config.cwd = Some(dir.clone());
        self.sync_system(SystemSync::Full);
        if changed && previous != dir {
            self.bus.set_ctx(self.ctx());
            self.bus.emit(
                Topic::CwdChanged,
                || json!({"previous":previous,"current":dir}),
            );
        }
    }

    /// TUI 的 `/cd`：真 `chdir` 之后把新目录交给会话，**只换 cwd，不重拼提示词**。
    ///
    /// 与 [`Pie::cwd`] 的区别就是“要不要重拼”：`/cd` 的语义是**换个干活的地方**，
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
        if changed && previous != dir {
            self.bus.set_ctx(self.ctx());
            self.bus.emit(
                Topic::CwdChanged,
                || json!({"previous":previous,"current":dir}),
            );
        }
    }

    /// 同步 `messages[0]`：**整份重建**（`Full`）或**只换运行时那一节**（`Runtime`）。
    ///
    /// 两个入口共用 `Session::commit_system` 收尾。
    /// - `Full`：按当前配置重建分节（`-r` / `/clear` / `/cd` / 换提示词）；
    ///   整份照抄（`chat(messages)` 给的 system）原样保留 —— 覆盖的语义是"我给的进去、一个字不加"。
    /// - `Runtime`：只换 cwd 那一节（每回合开头校准），内容没变就什么都不做。
    fn sync_system(&mut self, what: SystemSync) {
        let context = self.session.context();
        let Some(sections) = context.system().and_then(|m| m.sections.as_ref()) else {
            return;
        };
        let capabilities = self
            .registry
            .capabilities(&self.effective_cwd(), &self.state);
        let mut prompt = match what {
            SystemSync::Full => crate::config::SystemPrompt::build(&self.config, &self.storage),
            SystemSync::Runtime => {
                let runtime = crate::config::runtime_state(&self.effective_cwd());
                let section = |name: &str| {
                    sections
                        .iter()
                        .find(|s| s.name == name)
                        .map(|s| s.text.as_str())
                };
                if section(crate::prompt::CAPABILITIES).unwrap_or_default() == capabilities
                    && section(crate::config::RUNTIME) == Some(runtime.as_str())
                {
                    return;
                }
                let mut prompt = crate::config::SystemPrompt::from_sections(sections.clone());
                prompt.set(crate::config::RUNTIME, runtime);
                prompt
            }
        };
        prompt.set(crate::prompt::CAPABILITIES, capabilities);
        self.session.commit_system(prompt);
    }

    /// 还没有标题时，用这句话的第一行命名（自动命名也留痕，`-r` 的列表里名字才不会漂）。
    pub fn rename(&mut self, title: &str) -> Result<(), String> {
        let title = first_line(title).ok_or("标题不能为空")?;
        if self.session.title.as_ref() == Some(&title) {
            return Ok(());
        }
        self.session.title = Some(title.clone());
        self.session.record(EntryData::Title {
            title: title.clone(),
            auto: false,
        });
        self.bus.set_ctx(self.ctx());
        self.bus
            .emit(Topic::Renamed, || json!({"title":title,"auto":false}));
        Ok(())
    }

    /// 在新会话中继承父会话的对话文本。持久化的父会话可通过 fork 点恢复前缀。
    pub fn inherit(
        &mut self,
        history: &[Message],
        fork: Option<(crate::entry::Fork, Option<String>)>,
    ) {
        // 有本地附件的前缀在派生时物化，子会话不再依赖父日志或其 files/。
        let has_files = history.iter().any(|msg| {
            matches!(&msg.content, Some(Content::Parts(parts))
                if parts.iter().any(|p| matches!(p, ContentPart::Attachment(_))))
        });
        if has_files {
            let mut local = history.to_vec();
            for message in &mut local {
                let Some(Content::Parts(parts)) = &mut message.content else {
                    continue;
                };
                for part in parts {
                    let ContentPart::Attachment(file) = part else {
                        continue;
                    };
                    // Copy even when uploads are disabled. A fork keeps the original purpose.
                    if let Err(err) = self.ctx().store_file(file) {
                        crate::notice::warn(err.to_string());
                        let id = file.preview().id;
                        message.attachments.retain(|a| a.id != id);
                        *part = ContentPart::Text(format!("[附件缺失：{}]", file.name));
                    }
                }
            }
            self.session.inherit(&local, None);
        } else {
            self.session.inherit(history, fork);
        }
        self.bus.set_ctx(self.ctx());
    }

    /// **注入一条上下文消息**（落盘为 `message/context`）：模型看得到，用户没说过。
    ///
    /// - 投影成一条 **user** 消息，但 `synthetic = true`：**不计轮数、不当标题**；
    /// - `source = context:<source>`：`-r` 复盘能看出"这不是人说的"；
    /// - `display = false` → 界面不画（`Message::hidden`），但请求里照样带着。
    ///
    /// 谁用：插件 / 嵌入方要把"外部事实"（测试结果、外部事件、别的 agent 的结论）塞给模型。
    /// ⚠ 只能落在**回合边界**（不要在工具执行中间插——那会打断 `tool_calls` 的配对）。
    pub fn inject(&mut self, custom_type: &str, text: &str, display: bool) {
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        let data = EntryData::Context {
            source: custom_type.into(),
            text: text.into(),
            display,
        };
        let msg = data.message().expect("context 本身是消息");
        self.push_message(msg);
    }

    /// 修补断流残留，逐条记录被移除的失败消息，避免恢复后再次出现。
    fn sanitize_history(&mut self) -> usize {
        let (patched, dropped) = self.session.sanitize();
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

    fn push_message(&mut self, message: Message) {
        let ctx = self.ctx();
        match append(&mut self.session, &self.bus, &ctx, message) {
            Ok(stored) => publish(&self.bus, stored, None),
            Err(error) => crate::notice::warn(error.to_string()),
        }
    }

    pub(crate) fn refresh_prompt(&mut self) {
        self.sync_system(SystemSync::Full);
    }

    pub fn on_ui(&self, f: impl Fn(crate::ui::Msg) + Send + Sync + 'static) {
        self.llm.ui().install(f)
    }

    /// Subscribe to a domain event. Keep the returned subscription alive.
    pub fn on(
        &self,
        name: &str,
        f: impl Fn(&mut Event, &Ctx) -> Result<(), String> + Send + Sync + 'static,
    ) -> Result<Subscription, String> {
        self.bus.on(name, f)
    }

    /// 请求取消当前回合（`Esc` 就是它）。
    ///
    /// ⚠ 回合跑到一半时 `Pie` 正被 `&mut` 借走（TUI / 绑定的锁都握在跑回合的那个任务里）
    /// —— 外部**拿不到 `&Pie`** 来调这个。要回合外取消，先取一份
    /// [`Pie::cancel_handle`]，见那里的例子。`turn` 开头会 `reset()`，所以上一回合的取消
    /// 不会污染下一回合。
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    /// 换掉这个会话的工具集（**只影响之后的分发**：下一回合 `tool_specs` / `dispatch` 读它）。
    ///
    /// ⚠ 插件工具声明的**事件订阅**（`Registry::extensions`）是构造时挂到总线上的，这里不会重挂
    /// —— 中途换工具集只该换“能调哪些工具”，不该换事件订阅。
    pub fn tools(&mut self, tools: impl crate::IntoTools) {
        self.registry = tools.into_tools(self.config.tool_defaults());
        self.sync_system(SystemSync::Runtime);
    }

    /// 拿一个**取消句柄**（`Cancel` 的克隆，内部共享同一个信号）——**在回合开始之前**取。
    ///
    /// 为什么需要这个接口：回合跑着时 `Pie` 正被 `&mut` 借走，外部拿不到 `&Pie` 去调
    /// [`Pie::cancel`]。所以调用方（TUI 的 `Esc` / 绑定的 `stop()`）都在构造时留一份：
    ///
    /// ```ignore
    /// let cancel = session.cancel_handle();   // 回合前留好
    /// // …另一个任务里 session.turn(..) 正在跑…
    /// cancel.cancel();                        // 想停就停
    /// ```
    pub fn cancel_handle(&self) -> Cancel {
        self.cancel.clone()
    }

    /// 拿一个**事件出口句柄**（`EventBus` 的克隆，内部是 `Arc`）——同样给「拿不到 `&Pie`」的场合：
    /// 回合跑着时锁被那个任务握着，订阅方（比如 Python 绑定）在构造时先留一份，之后就能随时 `on(..)`。
    /// 大多数 Rust 调用方直接用 [`Pie::on`]。
    pub fn bus_handle(&self) -> EventBus {
        self.bus.clone()
    }

    /// 按注册名取一个工具的**句柄**（[`crate::tools::ToolHandle`]）：拿到它就能再把那个工具调一次。
    ///
    /// 给扩展（以及内置策略）用：想在某个工具外面包一层（先看/改参数、再看/改结果），就得能
    /// 调回原来的实现。句柄自带本会话的取消信号 / 数据目录 / 会话级状态 / 转录快照，
    /// 所以 [`crate::tools::ToolHandle::call`] 除了参数不要别的上下文。
    ///
    /// ⚠ **回合进行中拿不到**：那时 `Pie` 正被跑回合的任务 `&mut` 借走（绑定那句
    /// 「session 正忙」就是它）。所以扩展要「调回原工具」只有两条路：回合开始前就把句柄取好留着，
    /// 或者走决策点的回话（`ReplaceCall`）让循环自己调。名字不在注册表里 → `None`。
    pub fn tool(&self, name: &str) -> Option<ToolHandle> {
        let ctx = self.tool_ctx();
        self.registry.handle(name, ctx)
    }

    /// 一轮可从文本、附件、结构化消息或已有提问开始。
    /// max_steps 限制模型和恢复步骤的总数。parallel_tools 为空时使用当前配置。
    /// 通过 session.context() 保留快照，使用 session.history() 读取完整历史。
    pub async fn turn(
        &mut self,
        input: impl Into<TurnInput>,
        max_steps: Option<usize>,
        parallel_tools: Option<bool>,
        options: RequestOptions<'_>,
    ) -> Result<TurnOutput, LlmError> {
        // Pie.config can change between turns, even when the HTTP client is reused.
        self.llm.files.config.clone_from(&self.config.files);
        self.bus.set_ctx(self.ctx());
        let mut options = options;
        let RequestOptions::ChatCompletions {
            temperature,
            max_tokens,
            stream,
            ..
        } = &mut options;
        *temperature = temperature.or(self.defaults.temperature);
        *max_tokens = max_tokens.or(self.defaults.max_tokens);
        *stream = stream.or(self.defaults.stream);
        let upstream = self.upstream.clone();
        let cancel = self.cancel.clone();
        let parallel = parallel_tools
            .or(self.defaults.parallel_tools)
            .unwrap_or_else(|| self.config.parallel_tools());
        let mut input = input.into();
        cancel.reset();
        let run = async {
            let mut turn = self.make_turn(options, max_steps.or(self.defaults.max_steps), parallel);
            turn.submit(&mut input).await?;
            let started = std::time::Instant::now();
            self.follow_up.start(&turn.id);
            self.bus.emit(
                Topic::TurnStarted,
                || json!({"turn_id": turn.id, "retry":matches!(input, TurnInput::Retry)}),
            );
            self.resolve_model_info().await;
            self.sync_system(SystemSync::Runtime);
            self.sanitize_history();
            let result = async {
                if cancel.is_cancelled() {
                    if let TurnInput::Queued(item) = &input {
                        self.bus.emit(
                            Topic::InputRemoved,
                            || json!({"input_id":item.id,"error":"已停止"}),
                        );
                    }
                    turn.status = TurnStatus::Cancelled;
                    return Ok(CANCEL_TEXT.to_owned());
                }
                if let TurnInput::Messages(messages) = &mut input {
                    self.prepare_messages(messages)?;
                }
                // 上次保存失败时先重试，确保显式续跑不会越过未确认的工具记录。
                if matches!(input, TurnInput::Retry) {
                    self.session.flush().map_err(LlmError::Protocol)?;
                }
                let mut input = Some(input);
                loop {
                    let ctx = self.ctx();
                    turn.ctx.config = ctx.config.clone();
                    turn.ctx.session.clone_from(&ctx.session);
                    turn.llm = self.llm.clone();
                    turn.tokens = self.session.usage.prompt_tokens;
                    let session = &mut self.session;
                    let bus = &self.bus;
                    let registry = &self.registry;
                    let answer = turn
                        .run(session.context().clone(), input.take(), |message| {
                            if message.role == "tool" {
                                session.record_state(&ctx.state, registry);
                            }
                            append(session, bus, &ctx, message)?;
                            Ok(session.context().clone())
                        })
                        .await?;
                    let overflow = match answer {
                        Break(text) => return Ok(text),
                        Continue(error) => error,
                    };
                    self.drain_ops().await;
                    if let Some(e) = overflow {
                        match self.summarize("overflow").await {
                            Ok(n) if n > 0 => (),
                            _ if cancel.is_cancelled() => (),
                            other => {
                                if let Err(reason) = other {
                                    crate::notice::warn(reason);
                                }
                                self.push_message(crate::turn::failed_reply(&e));
                                return Err(e);
                            }
                        }
                    } else if let Some(request) = turn.request.as_mut()
                        && request.due(&self.config, self.session.usage.prompt_tokens)
                    {
                        request.retry = false;
                        if let Err(e) = self.summarize("automatic").await {
                            crate::notice::warn(e);
                        }
                    }
                    self.session.flush().map_err(LlmError::Protocol)?;
                }
            }
            .await;
            if result.is_err() {
                turn.status = TurnStatus::Failed;
            }
            crate::turn::finish_step(
                &self.bus,
                &turn.id,
                turn.steps,
                turn.status,
                turn.step_started.take(),
            );
            if turn.status == TurnStatus::Cancelled && turn.cycles > 0 {
                for message in cancelled_calls(self.session.context()) {
                    self.push_message(message);
                }
                self.push_message(Message {
                    status: Some(Status::Cancelled),
                    ..Message::assistant(CANCEL_TEXT)
                });
            }
            self.drain_ops().await;
            self.session.record_state(&self.state, &self.registry);
            let saved = self.session.flush().map_err(LlmError::Protocol);
            let result = result.and_then(|answer| saved.map(|_| answer));
            if result.is_err() {
                turn.status = TurnStatus::Failed;
            }
            self.follow_up.finish(turn.status);
            self.bus.emit(Topic::TurnCompleted, || {
                json!({
                    "turn_id":turn.id,"status":turn.status,"steps":turn.steps,
                    "error":result.as_ref().err().map(ToString::to_string),
                    "elapsed_ms":started.elapsed().as_millis()
                })
            });
            result.map(|answer| TurnOutput {
                context: self.session.context().clone(),
                answer,
                status: turn.status,
                usage: turn.usage,
                steps: turn.steps,
            })
        };
        tokio::pin!(run);
        match upstream {
            Some(parent) => tokio::select! {
                biased;
                _=parent.cancelled()=>{cancel.cancel();run.await}
                out=&mut run=>out
            },
            None => run.await,
        }
    }

    fn make_turn<'a>(
        &self,
        options: RequestOptions<'a>,
        max_steps: Option<usize>,
        parallel: bool,
    ) -> Turn<'a> {
        Turn {
            bus: self.bus.clone(),
            cancel: self.cancel.clone(),
            follow_up: self.follow_up.clone(),
            max_steps,
            parallel,
            options,
            llm: self.llm.clone(),
            registry: self.registry.clone(),
            ctx: self.tool_ctx(),
            inbox: self.inbox.clone(),
            id: self.bus.id("t"),
            steps: 0,
            cycles: 0,
            step_started: None,
            status: TurnStatus::Completed,
            usage: Default::default(),
            tokens: None,
            request: None,
        }
    }

    pub fn save(&mut self) -> Result<(), String> {
        if !self.session.is_durable() {
            self.promote()?;
        }
        self.session.record_state(&self.state, &self.registry);
        self.session
            .save(self.effective_cwd().display().to_string())?;
        self.bus.emit(Topic::Saved, || json!({}));
        Ok(())
    }

    fn promote(&mut self) -> Result<(), String> {
        let from = self.session.path.clone();
        let target = self.storage.sessions().join(path_name_hint(&from));
        self.session.promote(target)?;
        crate::inbox::unroute(&from, &self.inbox, Some(&self.session.path));
        self.bus.set_ctx(self.ctx());
        Ok(())
    }

    /// 记一条 `session/model`（模型 + 思考深度的**当前值**）。
    fn log_llm_change(&mut self) {
        self.session.record(EntryData::Model {
            model: self.config.model.clone(),
            effort: self
                .config
                .normalized_reasoning_effort()
                .map(str::to_string),
        });
    }

    /// 用当前模型生成交接摘要，返回折叠的消息数。新窗口归档由 `clear` 独立处理。
    pub async fn compact(&mut self) -> Result<usize, String> {
        self.cancel.reset();
        self.summarize("manual").await
    }

    async fn summarize(&mut self, trigger: &str) -> Result<usize, String> {
        let context = self.session.context();
        let Some(range) =
            context.compact_range(self.config.keep_last_turns(), self.follow_up.active())
        else {
            return Ok(0);
        };
        let folded = range.len();
        let span = &context.messages()[range.clone()];
        if let [message] = span
            && message
                .compaction
                .as_ref()
                .is_some_and(|c| c.kind == context::CompactionKind::Summary)
        {
            return Ok(0);
        }

        // 独立的纯文本请求，不发推理链、附件字节、工具定义或运行时提示词。
        let window = self.config.effective_context_window();
        let max_tokens = self
            .config
            .effective_reserved_tokens()
            .unwrap_or(4096)
            .min(window / 4)
            .clamp(1, 4096);
        let transcript = context::summary_input(span, window.saturating_sub(max_tokens))?;
        let prompt = vec![
            Message::system(include_str!("../../../prompts/compact.md")),
            Message::user(transcript),
        ];
        let reply = self
            .llm(
                prompt,
                crate::sdk::LlmOptions {
                    max_tokens: Some(max_tokens as i64),
                    ..Default::default()
                },
            )
            .await
            .map_err(|e| format!("生成摘要失败：{e}"))?;
        if self.is_cancelled() {
            return Err("已取消摘要".into());
        }
        let body = reply.content.trim();
        if body.is_empty() || !reply.tool_calls.is_empty() {
            return Err("模型没有返回有效的文本摘要".into());
        }

        self.fold(range, Some((body, reply.usage)), trigger)
            .await
            .map_err(|e| format!("保存摘要失败：{e}"))?;
        Ok(folded)
    }

    /// 会话的**只读投影**（ [`Ctx::session`] ）—— 工具 / 扩展读事实用。
    ///
    /// 不返回 `&Pie`：跨 wasm 边界传不了引用，in-tree 里回合中也借不出去
    /// （见 `docs/wasm-extension.md §3.3`）。cwd 取 `config.cwd`（SDK 设的工具目录），
    /// 缺省才是进程 cwd。
    pub fn ctx(&self) -> Ctx {
        Ctx {
            session: self.session.view(self.effective_cwd()),
            ui: self.llm.ui().clone(),
            pending_ops: self.pending_ops.clone(),
            config: std::sync::Arc::new(self.config.clone()),
            storage: self.storage.clone(),
            state: self.state.clone(),
            cancel: Some(self.cancel.clone()),
            call: Default::default(),
            tools: None,
        }
    }

    fn tool_ctx(&self) -> Ctx {
        self.ctx()
            .with_tools(std::sync::Arc::new(crate::tools::ToolInvoker::new(
                self.registry.clone(),
            )))
    }

    /// 工具真正的**工作目录**：`config.cwd`（`Pie::open(dir)` / `attach(dir)` 设的）> 进程 cwd。
    ///
    /// 一个地方算，工具全读 `SessionView::cwd` —— 别再各自 `std::env::current_dir()`，
    /// 否则“会话级 cwd”会一半生效一半不生效。
    pub fn effective_cwd(&self) -> PathBuf {
        self.config.effective_cwd()
    }

    pub async fn clear(&mut self) -> std::io::Result<usize> {
        self.cancel.reset();
        self.clear_window().await
    }

    async fn clear_window(&mut self) -> std::io::Result<usize> {
        if let Some(range) = self
            .session
            .context()
            .compact_range(self.config.keep_last_turns(), self.follow_up.active())
        {
            self.fold(range, None, "manual").await?;
        }
        Ok(self.session.windows().count())
    }

    async fn fold(
        &mut self,
        range: std::ops::Range<usize>,
        summary: Option<(&str, crate::llm::Usage)>,
        trigger: &str,
    ) -> std::io::Result<()> {
        let (mut data, message) = self
            .session
            .archive(range.clone(), &self.storage, summary)?;
        if summary.is_none() {
            self.sync_system(SystemSync::Full);
        }
        // 自动摘要后紧接着会有普通请求。手动操作则用替换后的消息测量一次。
        let folded = range.len();
        let tokens_before = data.tokens_before;
        if trigger == "manual" {
            let current = self.session.context().messages();
            let messages: Vec<_> = current[..range.start]
                .iter()
                .chain([&message])
                .chain(&current[range.end..])
                .collect();
            let tools = self.registry.tool_specs();
            data.context_usage = tokio::select! {
                biased;
                _ = self.cancel.cancelled() => None,
                result = self.llm.measure(&messages, &tools) => result.inspect_err(|e|
                    crate::notice::warn(format!("上下文已压缩，测量用量失败：{e}"))
                ).ok(),
            };
        }
        let entry = if summary.is_some() {
            EntryData::SummaryCompaction(data)
        } else {
            EntryData::SessionCompaction(data)
        };
        self.session.fold(range, entry, message)?;
        if summary.is_some() {
            self.bus.emit(Topic::Compacted, || json!({"kind":"summary","folded":folded,"tokens_before":tokens_before,"trigger":trigger}));
        } else {
            self.bus.emit(Topic::Cleared, || json!({"count":folded}));
        }
        self.bus.emit(Topic::UsageUpdated, || json!({"usage":self.session.usage.snapshot(),"context_tokens":self.session.usage.prompt_tokens}));
        Ok(())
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
        for m in self.session.context().messages() {
            *roles.entry(m.role.clone()).or_default() += 1;
        }
        let roles_txt = roles
            .iter()
            .map(|(k, v)| format!("{k} {v}"))
            .collect::<Vec<_>>()
            .join(" | ");

        let mut parts: Vec<String> = Vec::new();
        let journal = self.session.path.join(crate::entry::FILE);
        if journal.is_file() {
            parts.push(format!("会话文件：{}", report_path(&journal)));
        }
        // 工具 / 提示词真正用的目录（`config.cwd` > 进程 cwd）：状态栏只显示 basename，
        // 要全路径就看这里。
        parts.push(format!("工作目录：{}", report_path(&self.effective_cwd())));
        match self.session.usage.prompt_tokens {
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
            None => parts.push("当前上下文占用：尚无 API 上报".to_string()),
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

        let records = self.session.compactions();
        let windows = self.session.windows().count();
        let folded = records.iter().map(|c| c.folded as i64).sum::<i64>();
        let bytes = records
            .iter()
            .filter_map(|c| std::fs::metadata(&c.path).ok())
            .map(|meta| meta.len() as i64)
            .sum::<i64>();
        parts.push(format!(
            "上下文压缩：语义摘要 {} 次，归档 {windows} 次，折叠原文 {} 条，落盘原文 {} 字节",
            records.len() - windows,
            config::thousands(folded),
            config::thousands(bytes)
        ));
        parts.push(format!(
            "API 用量：\n{}",
            serde_json::to_string_pretty(&self.session.usage.snapshot()).unwrap_or_default()
        ));
        parts.join("\n")
    }

    fn with_durability(
        path: PathBuf,
        config: &Config,
        storage: &crate::Storage,
        llm: LlmClient,
        registry: Registry,
        durable: bool,
    ) -> Self {
        // 取消信号与动作入口共享同一个 `Cancel`（立即档的 `cancel()` 与 TUI 的 Esc 一个语义）
        let cancel = Cancel::new();
        // 会话状态与动作入口共享同一个 `Arc`（`set_extension_state` 是立即档，要能当场写）
        let bus = EventBus::new();
        let mut llm = llm;
        llm.bind_ui(crate::ui::Ui::new(&bus));
        let state = std::sync::Arc::new(State::default());
        state.get_or_init(|| tools::task::Tasks {
            bus: bus.weak(),
            ..Default::default()
        });
        let mut system = crate::config::SystemPrompt::build(config, storage);
        system.set(
            crate::prompt::CAPABILITIES,
            registry.capabilities(&config.effective_cwd(), &state),
        );
        let mut agent = Self {
            session: Session::new(path, config, system, durable),
            defaults: Default::default(),
            upstream: None,
            config: config.clone(),
            storage: storage.clone(),
            llm,
            registry,
            state,
            pending_ops: Default::default(),
            follow_up: FollowUp::new(bus.clone()),
            inbox: {
                let mut inbox = crate::inbox::Inbox::default();
                inbox.bus = bus.weak();
                inbox
            },

            model_infos: None,
            model_info_resolved: false,
            bus,
            resumed: false,
            cancel,
        };
        agent.attach_routes();
        #[cfg(feature = "wasm")]
        if !agent.state.extension_notes().is_empty() {
            agent.sync_system(SystemSync::Runtime);
        }
        agent
    }

    /// 初始化事件上下文、收件箱和扩展订阅。
    fn attach_routes(&mut self) {
        self.bus.set_ctx(self.ctx());
        crate::inbox::route(&self.session.path, self.inbox.clone());
        self.attach_wasm_extensions();
    }

    /// 每个会话一份扩展实例，订阅随会话释放。
    fn attach_wasm_extensions(&self) {
        #[cfg(feature = "wasm")]
        {
            // 目录是**混装**的（工具 / 扩展 / 干脆不是 artifact）：只看导出了 `events` 的
            // 那几个 —— 导出 `run` 的是工具，归 `main` 装进注册表（`crate::extensions`）。
            // 分层：作用域根（`<ws>/.pie`）优先，全局根（`~/.pie`）兜底，**同名只看前者**。
            let mut files: Vec<std::path::PathBuf> = Vec::new();
            let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
            for dir in self.storage.extension_dirs() {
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
            let base = self.tool_ctx();
            let _ = self.state.get_or_init(|| {
                let mut instances = Vec::new();
                let mut subs = Vec::new();
                for file in &files {
                    let owner = file
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("extension");
                    let loaded =
                        match crate::wasm::LoadedExtension::load(file, base.clone().named(owner)) {
                            Ok(loaded) => std::sync::Arc::new(loaded),
                            Err(e) => {
                                // 坏了就跳过**这一个**扩展（不拖累会话）
                                crate::notice::warn(format!("[wasm] 扩展被跳过：{e}"));
                                continue;
                            }
                        };
                    // **观察 + 改写 + 否决**：名单由 guest 自报（`subscribe()`）—— 只挂它报过的，

                    for kind in loaded.subscribe() {
                        let for_ev = std::sync::Arc::clone(&loaded);
                        if Topic::valid(&kind) {
                            subs.push(
                                bus.on(&kind, move |event, ctx| {
                                    let mut data = event.to_value();
                                    if let Some(reason) =
                                        for_ev.on_event(event.name(), &mut data, ctx)
                                    {
                                        return Err(reason);
                                    }
                                    event.apply(data)
                                })
                                .expect("已校验事件名"),
                            );
                        }
                    }
                    instances.push(loaded);
                }
                crate::wasm::WasmExtensions { instances, subs }
            });
        }
    }

    /// 宣告"这个**会话**正在跑"：写一条 `session/state (runtime)`（pid / started），并**持有**
    /// `<会话目录>/.running` 的独占锁。
    ///
    /// 返回的 `File` 必须活到进程结束（drop 即释放锁）。那个锁是"还有进程活着"的
    /// **唯一可靠证据**：内核保证进程以任何方式退出（含 `SIGKILL`）都会释放它，
    /// 所以 `task` 用它判活（pid 会被系统复用，不可信）。
    ///
    /// 顺带它也是一把**会话锁**：拿不到锁说明另一个进程正在跑同一个会话 —— 那时
    /// **不写** runtime entry（两条互相矛盾的 pid 记录比没有更糟），只留一条告警。
    pub fn announce_running(&mut self) -> Option<std::fs::File> {
        self.register(false)
    }

    /// **进程内子会话**的宣告（`Pie::fork` / `Batch` / `Pie::attach` 出来的那些）：
    /// 与 [`Self::announce_running`] 同一条记录，但多一个 `"inline": true` 标记。
    ///
    /// 为什么要那个标记：这些子会话的 `pid` 是**宿主进程**的 pid —— `/cancel` 若照旧
    /// `killpg(pid)` 会把整个宿主打死。`signal()` 认到 `inline` 就拒绝，并指路“去停它的父”。
    ///
    /// 子会话持有租约，随会话释放。
    pub fn announce_inline(&mut self) -> bool {
        let Some(file) = self.register(true) else {
            return false;
        };
        self.session.hold_lease(file);
        true
    }

    fn register(&mut self, inline: bool) -> Option<std::fs::File> {
        // publish_runtime 会 save。Windows 必须在打开 .running 前完成目录移动。
        #[cfg(windows)]
        if !self.session.is_durable() {
            self.promote()
                .inspect_err(|e| crate::notice::warn(e.clone()))
                .ok()?;
        }
        let result = Session::acquire_lease(&self.session.path)
            .and_then(|file| self.publish_runtime(file, inline));
        let lease = result
            .inspect_err(|e| crate::notice::warn(e.clone()))
            .ok()?;
        self.bus
            .session_opened(if self.resumed { "resume" } else { "new" });
        Some(lease)
    }

    pub fn announce_child(&mut self, lease: std::fs::File) -> Result<(), String> {
        let lease = self.publish_runtime(lease, true)?;
        self.session.hold_lease(lease);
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
                    .session
                    .path
                    .parent()
                    .filter(|p| p.file_name().is_some_and(|n| n == "children"))
                    .and_then(|p| p.parent())
            {
                let sessions = &self.storage.sessions();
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
        self.session.record(EntryData::State {
            owner: "runtime".into(),
            data,
        });
        self.save()?;
        // 顺手留一份**当前快照**（[`crate::tree::RUNTIME_MARKER`]）：扫子会话的人（TUI 每秒 /
        // `/task` 面板 / 补全）读它就能拿到最新一条，不必把整个 `session.jsonl` 读一遍。
        // 它只是缓存 —— 真相仍是日志里那条 `session/state (runtime)`，写失败不影响上面那个；
        // 所以走 `write_swap`（只原子、不 fsync）：SDK 批量 fork 几千个子会话时
        // `write_atomic` 那笔 `sync_all` 要好几秒。
        if let Err(e) = crate::storage::write_swap(
            &self.session.path.join(crate::tree::RUNTIME_MARKER),
            snapshot.as_bytes(),
        ) {
            crate::notice::warn(format!("runtime 快照落盘失败: {e}"));
        }
        Ok(file)
    }

    /// **常驻模式**用：等下一批投递（内存队列 + `inbox.jsonl`），最多等 `timeout`。
    ///
    /// 返回拼好的文本（多条用空行连）；超时 / 取消 → `None`。**不**推进历史
    /// （调用方把它当成新一轮的输入交给 `turn`）。
    pub async fn next_inbox(&mut self, timeout: std::time::Duration) -> Option<String> {
        let started = tokio::time::Instant::now();
        loop {
            let mut msgs: Vec<_> = self.inbox.messages().collect();
            msgs.extend(self.inbox.read_file(&self.session.path));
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

    /// 拿一份收件箱句柄（`Arc` 的克隆）：**投递方**用它，不需要 `&mut Pie`。
    pub fn inbox_handle(&self) -> crate::inbox::Inbox {
        self.inbox.clone()
    }

    // 在工具批次之间取走整批。事件回调可以继续提交下一批，不持有队列锁。
    pub(crate) async fn drain_ops(&mut self) {
        let pending = std::mem::take(&mut *self.pending_ops.lock_ok());
        for op in pending {
            if let Err(e) = self.apply_op(op).await {
                crate::notice::warn(format!("[扩展] {e}"));
            }
        }
    }

    /// 和 RPC 共用的会话修改。由调用者保证当前持有可写会话。
    pub async fn apply_op(&mut self, op: Op) -> Result<(), String> {
        op.validate()?;
        match op {
            Op::SetModel { model } => self.model(&model),
            Op::SetThinking { thinking } => {
                if thinking != "none" && !self.reasoning_efforts().contains(&thinking) {
                    return Err("不支持该思考档位".into());
                }
                self.reasoning_effort(&thinking);
            }
            Op::Compact => {
                self.summarize("manual").await?;
            }
            Op::Clear => self
                .clear_window()
                .await
                .map(|_| ())
                .map_err(|e| e.to_string())?,
            Op::Inject {
                source,
                text,
                display,
            } => self.inject(&source, &text, display),
            Op::Send { target, input } => {
                let me = config::name_of(&self.session.path);
                crate::inbox::send(
                    &self.session.path,
                    &target,
                    &me,
                    &[Message::user(input)],
                    None,
                )
                .map_err(|e| e.to_string())?;
            }
            _ => return Err("立即操作请通过 Ctx::submit 提交".into()),
        }
        Ok(())
    }
}
#[cfg(test)]
#[path = "../../../tests/core/pie_tests.rs"]
mod tests;
