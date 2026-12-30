//! Pie 连接模型、工具和事件总线。Session 保存历史，Turn 驱动单轮执行。
use crate::llm::ContentPart;
use crate::session::{STAGING_DIR, Session, first_line, path_name_hint, timestamp};
use std::ops::ControlFlow::{Break, Continue};
use std::path::Path;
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

use crate::turn::{FollowUp, Turn, TurnInput, TurnOutput};

/// 仅接收写入所需的会话和只读环境，单轮执行不借用 Pie。
fn append<'a>(
    session: &'a mut Session,
    bus: &EventBus,
    ctx: &Ctx,
    message: Message,
) -> Result<&'a Message, LlmError> {
    if message.starts_turn() {
        for result in session.context().cancelled_calls() {
            bus.message(session.append(result).map_err(LlmError::Protocol)?, None);
        }
        if session.title.is_none()
            && let Some(title) = message.title()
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

/// 切换目录时更新系统提示词的范围。
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SystemSync {
    /// 重新读取项目提示词。
    Full,
    /// 保留项目规则，在下一轮更新运行目录。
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
    /// 与当前 Turn 共享同一队列，宿主在回合外也能提交新输入。
    pub follow_up: FollowUp,
    /// `GET /models` 的完整条目（窗口 / 输出上限 / 思考档位；**不持久化**）。
    model_infos: Option<ModelCatalog>,
    /// 当前模型的能力信息是否已解析（一次会话一次；`/model` 换模型时清掉重来）。
    model_info_resolved: bool,
    pub bus: EventBus,
    resumed: bool,
    /// 在开始一轮前克隆，供其他任务取消本轮。
    pub cancel: Cancel,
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
    /// 宿主可以在请求发出时传入共享列表，等待期间仍能开始对话。
    /// 传入 None 清除失败的预取，让后续请求按需重试。
    pub fn catalog(&mut self, catalog: Option<ModelCatalog>) {
        self.model_infos = catalog;
        self.apply_model();
    }

    /// 显式窗口无需另发请求。宿主正在加载时，下一轮再应用结果。
    async fn resolve_model(&mut self) {
        if self.model_info_resolved {
            return;
        }
        if self.model_infos.is_none() {
            if self.config.context_window.is_some() {
                self.model_info_resolved = true;
                return;
            }
            let result = tokio::select! {
                _ = self.cancel.cancelled() => return,
                result = self.llm.models() => result,
            };
            match result {
                Ok(infos) => self.model_infos = Some(Arc::new(infos.into())),
                Err(e) => {
                    crate::notice::warn(format!(
                        "拉模型能力失败（窗口 / max_tokens 上限用配置里的）：{e}"
                    ));
                    self.model_info_resolved = true;
                    return;
                }
            }
        }
        self.apply_model();
    }

    /// 同时更新会话预算和客户端的输出上限。
    fn apply_model(&mut self) {
        let Some(infos) = self.model_infos.as_ref().and_then(|list| list.get()) else {
            self.model_info_resolved = false;
            return;
        };
        self.model_info_resolved = true;
        if infos.is_empty() {
            return;
        }
        let model = &self.llm.model;
        let Some(info) = infos.iter().find(|m| m.id == *model) else {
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
            .model_infos
            .as_ref()
            .and_then(|list| list.get())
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
    pub fn model(&mut self, name: &str) {
        let previous = std::mem::replace(&mut self.config.model, name.to_string());
        self.llm.model(name);
        // 换模型 → 窗口 / 输出上限 / 思考档位都可能不同，能力信息重新解析
        self.config.resolved_context_window = None;
        self.config.resolved_max_output = None;
        self.llm.max_output_limit(None);
        self.apply_model();
        if previous != name {
            self.bus.set_ctx(self.ctx());
            self.log_model();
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
            self.log_model();
        }
    }

    /// 先确定工作目录再构造提示词，避免读到服务启动目录的项目规则。
    pub(crate) fn restore(
        dir: &Path,
        config: &Config,
        storage: &crate::Storage,
        llm: LlmClient,
        registry: Registry,
        restore_cwd: bool,
    ) -> Result<Self, String> {
        if !dir.join(crate::entry::FILE).exists() && dir.join("messages.jsonl").exists() {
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
        let mut agent = Self::build(config, storage, Some(dir), llm, registry);
        agent.resumed = true;

        agent
            .session
            .restore(config, storage, &agent.state, journal, cursor, proj)?;
        agent.bus.set_ctx(agent.ctx());
        agent.sync(SystemSync::Full);
        Ok(agent)
    }

    /// 追加一条用户消息（不含模型调用）。
    pub fn push(&mut self, text: &str) {
        self.append(Message::user(text));
    }

    /// 开头的 system 消息合并为提示词，中间的 system 保持原位。
    fn prepare_input(&mut self, messages: &mut Vec<Message>) -> Result<(), LlmError> {
        self.ctx().prepare_files(messages)?;
        let count = messages.iter().take_while(|m| m.role == "system").count();
        let system = messages
            .drain(..count)
            .map(|m| m.content_text())
            .filter(|s| !s.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
        if !system.is_empty() {
            self.session
                .commit_system(crate::config::SystemPrompt::verbatim(system));
        }
        Ok(())
    }

    /// 更换工作目录。会话和存储目录不变。
    pub fn cwd(&mut self, dir: &Path, sync: SystemSync) {
        let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
        let previous = self.config.effective_cwd();
        let changed = self.config.cwd.as_deref() != Some(dir.as_path());
        self.config.cwd = Some(dir.clone());
        if sync == SystemSync::Full {
            self.sync(sync);
        }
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
    /// - `Full`：按当前配置重建分节（`-r` / `/clear` / 换提示词）；
    ///   整份照抄（`chat(messages)` 给的 system）原样保留 —— 覆盖的语义是"我给的进去、一个字不加"。
    /// - `Runtime`：只换 cwd 那一节（每回合开头校准），内容没变就什么都不做。
    fn sync(&mut self, what: SystemSync) {
        let context = self.session.context();
        let Some(sections) = context.system().and_then(|m| m.sections.as_ref()) else {
            return;
        };
        let capabilities = self
            .registry
            .capabilities(&self.config.effective_cwd(), &self.state);
        let mut prompt = match what {
            SystemSync::Full => crate::config::SystemPrompt::build(&self.config, &self.storage),
            SystemSync::Runtime => {
                let runtime = crate::config::runtime_state(&self.config.effective_cwd());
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

    /// 手动修改会话标题，同时更新日志和订阅者。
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
        self.append(msg);
    }

    /// 修补断流残留，逐条记录被移除的失败消息，避免恢复后再次出现。
    fn sanitize(&mut self) -> usize {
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

    fn append(&mut self, message: Message) {
        let ctx = self.ctx();
        match append(&mut self.session, &self.bus, &ctx, message) {
            Ok(stored) => self.bus.message(stored, None),
            Err(error) => crate::notice::warn(error.to_string()),
        }
    }

    pub fn memory(&mut self, on: bool) -> &mut Self {
        self.config.memory = on;
        self.sync(SystemSync::Full);
        self
    }

    /// Subscribe to a domain event. Keep the returned subscription alive.
    pub fn on(
        &self,
        name: &str,
        f: impl Fn(&mut Event, &Ctx) -> Result<(), String> + Send + Sync + 'static,
    ) -> Result<Subscription, String> {
        self.bus.on(name, f)
    }

    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    /// 换掉这个会话的工具集（**只影响之后的分发**：下一回合 `tool_specs` / `dispatch` 读它）。
    ///
    /// ⚠ 插件工具声明的**事件订阅**（`Registry::extensions`）是构造时挂到总线上的，这里不会重挂
    /// —— 中途换工具集只该换“能调哪些工具”，不该换事件订阅。
    pub fn tools(&mut self, tools: impl crate::IntoTools) {
        self.registry = tools.into_tools(self.config.tool_defaults());
        self.sync(SystemSync::Runtime);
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
        let registry = Arc::new(self.registry.clone());
        registry.handle(name, self.ctx().with_tools(registry.clone()))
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
            let mut turn = self.prepare(options, max_steps.or(self.defaults.max_steps), parallel);
            turn.submit(&mut input).await?;
            let started = std::time::Instant::now();
            self.follow_up.start(&turn.id);
            self.bus.emit(
                Topic::TurnStarted,
                || json!({"turn_id": turn.id, "retry":matches!(input, TurnInput::Retry)}),
            );
            self.resolve_model().await;
            self.sync(SystemSync::Runtime);
            self.sanitize();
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
                    self.prepare_input(messages)?;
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
                    self.drain().await;
                    if let Some(e) = overflow {
                        match self.summarize("overflow").await {
                            Ok(n) if n > 0 => (),
                            _ if cancel.is_cancelled() => (),
                            other => {
                                if let Err(reason) = other {
                                    crate::notice::warn(reason);
                                }
                                self.append(Message::failure(&e));
                                return Err(e);
                            }
                        }
                    } else if turn.should_compact(&self.config, self.session.usage.prompt_tokens) {
                        turn.retry = false;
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
            turn.finish();
            if turn.status == TurnStatus::Cancelled && turn.cycles > 0 {
                for message in self.session.context().cancelled_calls() {
                    self.append(message);
                }
                self.append(Message {
                    status: Some(Status::Cancelled),
                    ..Message::assistant(CANCEL_TEXT)
                });
            }
            self.drain().await;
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

    fn prepare<'a>(
        &self,
        options: RequestOptions<'a>,
        max_steps: Option<usize>,
        parallel: bool,
    ) -> Turn<'a> {
        let registry = Arc::new(self.registry.clone());
        Turn {
            bus: self.bus.clone(),
            cancel: self.cancel.clone(),
            follow_up: self.follow_up.clone(),
            max_steps,
            parallel,
            options,
            llm: self.llm.clone(),
            ctx: self.ctx().with_tools(registry.clone()),
            registry,
            inbox: self.inbox.clone(),
            id: self.bus.id("t"),
            steps: 0,
            cycles: 0,
            step_started: None,
            status: TurnStatus::Completed,
            usage: Default::default(),
            tokens: None,
            pending: None,
            retry: false,
        }
    }

    pub fn save(&mut self) -> Result<(), String> {
        if !self.session.is_durable() {
            self.promote()?;
        }
        self.session.record_state(&self.state, &self.registry);
        self.session
            .save(self.config.effective_cwd().display().to_string())?;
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
    fn log_model(&mut self) {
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
            session: self.session.view(self.config.effective_cwd()),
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
            self.sync(SystemSync::Full);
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

    /// 宿主提供客户端和工具。指定路径时新建持久会话，省略时暂存到首次 save。
    /// 打开已有会话用 [`crate::Attach::open`]。
    pub fn build(
        config: &Config,
        storage: &crate::Storage,
        dir: Option<&Path>,
        llm: LlmClient,
        registry: Registry,
    ) -> Self {
        let durable = dir.is_some();
        let path = dir.map(Path::to_owned).unwrap_or_else(|| {
            storage
                .sessions()
                .join(STAGING_DIR)
                .join(format!("chat-{}", timestamp()))
        });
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
        agent.bus.set_ctx(agent.ctx());
        crate::inbox::route(&agent.session.path, agent.inbox.clone());
        agent.extensions();
        agent
    }

    /// 每个会话一份扩展实例，订阅随会话释放。
    fn extensions(&mut self) {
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
            let base = self.ctx().with_tools(Arc::new(self.registry.clone()));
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
            if !self.state.extension_notes().is_empty() {
                self.sync(SystemSync::Runtime);
            }
        }
    }

    /// CLI 持有返回的文件锁，直到进程结束。
    pub fn lease(&mut self) -> Option<std::fs::File> {
        self.register(false)
    }

    /// 进程内会话持有自己的锁。Server 或 fork 已经取锁时直接移交。
    pub fn inline(&mut self, lease: Option<std::fs::File>) -> Result<(), String> {
        let lease = match lease {
            Some(file) => self.publish(file, true)?,
            None => self.register(true).ok_or("会话正在运行或无法保存")?,
        };
        self.session.hold_lease(lease);
        Ok(())
    }

    fn register(&mut self, inline: bool) -> Option<std::fs::File> {
        // publish 会 save。Windows 必须在打开 .running 前完成目录移动。
        #[cfg(windows)]
        if !self.session.is_durable() {
            self.promote()
                .inspect_err(|e| crate::notice::warn(e.clone()))
                .ok()?;
        }
        let result =
            Session::acquire_lease(&self.session.path).and_then(|file| self.publish(file, inline));
        let lease = result
            .inspect_err(|e| crate::notice::warn(e.clone()))
            .ok()?;
        self.bus
            .session_opened(if self.resumed { "resume" } else { "new" });
        Some(lease)
    }

    fn publish(&mut self, file: std::fs::File, inline: bool) -> Result<std::fs::File, String> {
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

    // 在工具批次之间取走整批。事件回调可以继续提交下一批，不持有队列锁。
    pub(crate) async fn drain(&mut self) {
        let pending = std::mem::take(&mut *self.pending_ops.lock_ok());
        for op in pending {
            if let Err(e) = self.apply(op).await {
                crate::notice::warn(format!("[扩展] {e}"));
            }
        }
    }

    /// 和 RPC 共用的会话修改。由调用者保证当前持有可写会话。
    pub async fn apply(&mut self, op: Op) -> Result<(), String> {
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
