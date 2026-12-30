//! 单轮执行。Turn 管理循环与事件顺序，每步使用已提交的只读快照。
use std::ops::ControlFlow::{self, Break, Continue};
use std::sync::Arc;
use std::time::Instant;

use serde_json::{Value, json};

use crate::cancel::{CANCEL_TEXT, Cancel};
use crate::config::{self, FollowUpMode};
use crate::context::{Context, ERROR_TURN_PREFIX};
use crate::event::{Event, EventBus, Topic, TurnStatus};
use crate::llm::{
    Attachment, ChunkEvent, Content, ContentPart, InputAttachment, LlmClient, LlmError, LlmResult,
    Message, RequestOptions, ToolCall, Usage,
};
use crate::sync::LockExt;
use crate::tools::{self, Ctx, Registry, Status, ToolOutput};
use futures_util::stream::{self, StreamExt};
use std::path::Path;

pub(crate) const ATTACHMENTS_NOTE: &str = "（以下是上一条工具结果里的附件）";

/// 一轮从用户输入、已有消息或上次未完成的提问开始。
pub enum TurnInput {
    User(String, Vec<InputFile>),
    /// 只能从 FollowUp 取出，保留原始 ID 和入队通知的顺序。
    Queued(PendingInput),
    /// 历史末尾可以有尚未执行的工具调用。
    Messages(Vec<Message>),
    /// 沿用已有提问，避免重复写入。
    Retry,
}

impl From<&str> for TurnInput {
    fn from(text: &str) -> Self {
        Self::User(text.to_owned(), Vec::new())
    }
}
impl From<String> for TurnInput {
    fn from(text: String) -> Self {
        Self::User(text, Vec::new())
    }
}
impl From<Vec<Message>> for TurnInput {
    fn from(messages: Vec<Message>) -> Self {
        Self::Messages(messages)
    }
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
    pub(crate) id: String,
    pub(crate) text: String,
    mode: FollowUpMode,
    announced: tokio::sync::oneshot::Receiver<()>,
    pub(crate) files: Vec<InputFile>,
}

impl FollowUp {
    pub(crate) fn new(bus: EventBus) -> Self {
        Self {
            state: Default::default(),
            bus,
        }
    }

    pub(crate) fn active(&self) -> bool {
        self.state.lock_ok().turn.is_some()
    }

    pub(crate) fn start(&self, id: &str) {
        self.state.lock_ok().turn = Some(id.to_owned());
    }

    // 检查和关闭入口必须在同一次加锁内完成，不能丢失恰好在最后一句到达的引导。
    fn close_if_idle(&self) -> bool {
        let mut state = self.state.lock_ok();
        if state
            .pending
            .front()
            .is_some_and(|i| i.mode == FollowUpMode::Steer)
        {
            return false;
        }
        state.turn = None;
        true
    }

    fn next_steer(&self, answered: bool) -> Option<PendingInput> {
        let mut state = self.state.lock_ok();
        if state
            .pending
            .front()
            .is_some_and(|i| i.mode == FollowUpMode::Steer)
        {
            return state.pending.pop_front();
        }
        if answered {
            state.turn = None;
        }
        None
    }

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

    pub(crate) fn finish(&self, status: TurnStatus) {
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

/// 一轮独立执行，只保留请求和工具需要的依赖。宿主处理会话操作时可以释放快照。
pub(crate) struct Turn<'a> {
    pub bus: EventBus,
    pub cancel: Cancel,
    pub follow_up: FollowUp,
    pub max_steps: Option<usize>,
    pub parallel: bool,
    pub options: RequestOptions<'a>,
    pub llm: LlmClient,
    pub registry: Arc<Registry>,
    pub ctx: Ctx,
    pub inbox: crate::inbox::Inbox,
    pub id: String,
    pub steps: usize,
    pub cycles: usize,
    pub step_started: Option<Instant>,
    pub status: TurnStatus,
    pub usage: Usage,
    pub tokens: Option<i64>,
    /// 宿主处理操作或压缩时保留本步输入，恢复时不重复触发 step/started。
    pub pending: Option<Event>,
    pub retry: bool,
}

/// 单轮执行结果。用 status 区分取消、达到预算和正常回答。请求错误通过 Result 返回。
#[derive(Debug)]
pub struct TurnOutput {
    /// 收尾操作提交后的只读快照。
    pub context: Arc<Context>,
    pub answer: String,
    /// 本轮最后一次成功请求的上报值，没有请求时为空。
    pub usage: Usage,
    /// 启动的模型步骤数。恢复历史工具与同一步内的重试不另计。
    pub steps: usize,
    pub status: TurnStatus,
}

pub(crate) fn input_title(message: &Message) -> Option<String> {
    if !message.starts_turn() || message.source.is_some() {
        return None;
    }
    let text = match &message.content {
        Some(Content::Parts(parts)) => parts
            .first()
            .and_then(ContentPart::text)
            .unwrap_or_default(),
        Some(Content::Text(text)) => text,
        None => "",
    };
    crate::session::first_line(text).or_else(|| message.attachments.first().map(|a| a.name.clone()))
}

pub(crate) fn publish(bus: &EventBus, message: &Message, draft: Option<(String, usize)>) {
    if message.visible() {
        bus.emit(Topic::MessageCompleted, || {
            let (message_id, attempt) = draft.unwrap_or_else(|| (bus.id("m"), 1));
            json!({
                "message_id":message_id, "attempt":attempt, "entry_id":message.id,
                "status":"completed", "message":crate::session::visible_message(message)
            })
        });
    }
    if let Some(id) = &message.input_id
        && message.follow_up.is_some()
    {
        bus.emit(
            Topic::InputConsumed,
            || json!({"input_id":id,"mode":message.follow_up}),
        );
    }
}

pub(crate) fn cancelled_calls(context: &Context) -> Vec<Message> {
    context
        .pending_calls()
        .map(|call| {
            let mut message = Message::tool_result(&call.id, &call.function.name, CANCEL_TEXT);
            message.status = Some(Status::Cancelled);
            message
        })
        .collect()
}

impl Turn<'_> {
    pub(crate) async fn submit(&self, input: &mut TurnInput) -> Result<(), LlmError> {
        let (text, id) = match input {
            TurnInput::Queued(item) => {
                let _ = (&mut item.announced).await;
                (&mut item.text, Some(&item.id))
            }
            TurnInput::User(text, _) => (text, None),
            _ => return Ok(()),
        };
        if let Err(error) = submitted(&self.bus, text, id.map(|_| FollowUpMode::Queue)) {
            self.follow_up.finish(TurnStatus::Failed);
            if let Some(id) = id {
                self.bus
                    .emit(Topic::InputRemoved, || json!({"input_id":id,"error":error}));
            }
            return Err(LlmError::Protocol(error));
        }
        Ok(())
    }

    /// 首次传入输入，宿主处理操作或压缩后以 None 继续，沿用同一份临时观测。
    /// Break 返回回答。Continue 交还会话写权，其中的错误仅用于压缩后重试。
    pub async fn run(
        &mut self,
        mut context: Arc<Context>,
        input: Option<TurnInput>,
        mut on_message: impl FnMut(Message) -> Result<Arc<Context>, LlmError> + Send,
    ) -> Result<ControlFlow<String, Option<LlmError>>, LlmError> {
        let bus = &self.bus;
        // 并发工具按调用顺序插入 Context，刚写入的结果未必是最后一条。
        let mut append = |msg: Message, draft| {
            let call = msg.tool_call_id.clone();
            let next = on_message(msg)?;
            let stored = if let Some(id) = call {
                next.messages()
                    .iter()
                    .rev()
                    .take_while(|m| m.role == "tool")
                    .find(|m| m.tool_call_id.as_ref() == Some(&id))
            } else {
                next.messages().last()
            }
            .ok_or_else(|| LlmError::Protocol("消息回调未返回已提交的消息".into()))?;
            publish(bus, stored, draft);
            Ok::<_, LlmError>(next)
        };
        let mut answer = None;
        if let Some(input) = input {
            let messages = match input {
                TurnInput::User(text, files) => vec![self.ctx.input_message(&text, files)?],
                TurnInput::Queued(item) => vec![self.queued(item)?],
                TurnInput::Messages(messages) => messages,
                TurnInput::Retry => {
                    if context.pending_calls().next().is_none() {
                        context = deliver(context, &mut |m| append(m, None))?;
                    }
                    if !context.messages().iter().any(|m| m.role == "user") {
                        answer = Some(String::new());
                    }
                    vec![]
                }
            };
            for msg in messages {
                if self.ctx.session.title.is_empty()
                    && let Some(title) = input_title(&msg)
                {
                    self.ctx.session.title = title;
                }
                drop(context);
                context = append(msg, None)?;
            }
        }
        loop {
            if self.cancel.is_cancelled() {
                self.status = TurnStatus::Cancelled;
                return Ok(Break(CANCEL_TEXT.into()));
            }
            if let Some(text) = answer.take() {
                if self.follow_up.close_if_idle() {
                    return Ok(Break(text));
                }
                answer = Some(text);
            }
            let input = if let Some(input) = self.pending.take() {
                input
            } else {
                if self.max_steps.is_some_and(|limit| self.cycles >= limit) {
                    self.status = TurnStatus::MaxStepsReached;
                    let text = context
                        .messages()
                        .iter()
                        .rev()
                        .take_while(|m| !m.starts_turn())
                        .find_map(|m| match &m.content {
                            Some(Content::Text(t))
                                if m.role == "assistant" && !t.trim().is_empty() =>
                            {
                                Some(t.clone())
                            }
                            _ => None,
                        })
                        .unwrap_or_default();
                    return Ok(Break(text));
                }
                self.cycles += 1;
                let pending: Vec<_> = context.pending_calls().cloned().collect();
                if !pending.is_empty() {
                    crate::notice::warn("恢复历史中未完成的工具调用".to_owned());
                    context = self
                        .tools(&pending, "recovery", context, &mut |m| append(m, None))
                        .await?;
                    continue;
                }
                if answer.is_none() {
                    for msg in self.inbox.receive(&self.ctx.session.path) {
                        drop(context);
                        context = append(msg, None)?;
                    }
                }
                while !self.cancel.is_cancelled() {
                    let Some(mut item) = self.follow_up.next_steer(answer.is_some()) else {
                        break;
                    };
                    let _ = (&mut item.announced).await;
                    if let Err(error) = submitted(bus, &mut item.text, Some(item.mode)) {
                        bus.emit(
                            Topic::InputRemoved,
                            || json!({"input_id":item.id,"error":error}),
                        );
                        continue;
                    }
                    if self.cancel.is_cancelled() {
                        bus.emit(
                            Topic::InputRemoved,
                            || json!({"input_id":item.id,"error":"已停止"}),
                        );
                        break;
                    }
                    if let Ok(msg) = self.queued(item) {
                        drop(context);
                        context = append(msg, None)?;
                        answer = None;
                    }
                }
                if self.cancel.is_cancelled() {
                    continue;
                }
                if let Some(text) = answer {
                    return Ok(Break(text));
                }
                self.steps += 1;
                self.step_started = Some(Instant::now());
                let input = bus
                    .dispatch(
                        Topic::StepStarted,
                        json!({"turn_id":self.id,"step":self.steps}),
                        true,
                    )
                    .map_err(LlmError::Protocol)?;
                validate(&input)?;
                self.retry = !input.replace_history
                    && self.ctx.config.compaction.as_ref().is_some_and(|c| c.auto);
                if self.cancel.is_cancelled() {
                    continue;
                }
                if self.should_compact(&self.ctx.config, self.tokens)
                    || !self.ctx.pending_ops.lock_ok().is_empty()
                {
                    self.pending = Some(input);
                    return Ok(Continue(None));
                }
                input
            };
            match self.request(&context, &input).await {
                Err(e) if self.retry && e.is_context_overflow() => {
                    self.retry = false;
                    self.pending = Some(input);
                    return Ok(Continue(Some(e)));
                }
                Err(e) => {
                    drop(context);
                    append(failed_reply(&e), None)?;
                    return Err(e);
                }
                Ok(None) => self.cancel.cancel(),
                Ok(Some((reply, draft))) => {
                    self.usage = reply.usage;
                    self.tokens = reply.usage.prompt_tokens;
                    bus.emit(
                        Topic::UsageUpdated,
                        || json!({"usage":reply.usage.snapshot(),"context_tokens":self.tokens}),
                    );
                    let RequestOptions::ChatCompletions {
                        model,
                        reasoning_effort,
                        ..
                    } = self.options;
                    let effort = match reasoning_effort {
                        Some(level) => config::normalize_reasoning_effort(level),
                        None => self.ctx.config.normalized_reasoning_effort(),
                    };
                    let message = Message {
                        role: "assistant".into(),
                        content: reply.content.clone().map(Content::Text),
                        tool_calls: (!reply.tool_calls.is_empty())
                            .then(|| reply.tool_calls.clone()),
                        reasoning_content: reply.reasoning_content,
                        thought_ms: draft.thought_ms,
                        model: Some(model.unwrap_or(&self.llm.model).to_owned()),
                        effort: effort.map(str::to_owned),
                        usage: Some(reply.usage),
                        ..Default::default()
                    };
                    drop(context);
                    context = append(message, draft.id.map(|id| (id, draft.attempt)))?;
                    if reply.tool_calls.is_empty() {
                        answer = Some(reply.content.unwrap_or_default());
                    } else {
                        context = self
                            .tools(&reply.tool_calls, "model", context, &mut |m| {
                                append(m, None)
                            })
                            .await?;
                    }
                }
            }
            if self.cancel.is_cancelled() {
                self.status = TurnStatus::Cancelled;
            }
            finish_step(
                bus,
                &self.id,
                self.steps,
                self.status,
                self.step_started.take(),
            );
        }
    }

    fn queued(&self, item: PendingInput) -> Result<Message, LlmError> {
        let mut msg = self
            .ctx
            .input_message(&item.text, item.files)
            .inspect_err(|err| {
                self.bus.emit(
                    Topic::InputRemoved,
                    || json!({"input_id":item.id,"error":err.to_string()}),
                );
            })?;
        msg.follow_up = Some(item.mode);
        msg.input_id = Some(item.id);
        Ok(msg)
    }
}

pub(crate) fn failed_reply(err: &LlmError) -> Message {
    Message {
        status: Some(Status::Failed),
        ..Message::assistant(format!("{ERROR_TURN_PREFIX}{err}"))
    }
}
impl Ctx {
    pub(crate) fn prepare_files(&self, msgs: &mut [Message]) -> Result<(), LlmError> {
        if let Some(m) = msgs
            .iter()
            .find(|m| !matches!(m.role.as_str(), "system" | "user" | "assistant" | "tool"))
        {
            return Err(LlmError::Protocol(format!("不支持的消息角色 {}", m.role)));
        }

        for msg in msgs {
            if let Some(Content::Parts(parts)) = &mut msg.content {
                let mut previews = Vec::new();
                for part in parts {
                    if let ContentPart::Attachment(file) = part {
                        if msg.role != "user" {
                            return Err(LlmError::Protocol("本地附件只允许放在 user 消息".into()));
                        }
                        file.purpose = file.effective_purpose(&self.config.files);
                        if file.document() && (!self.config.files.api || file.purpose.is_none()) {
                            return Err(LlmError::Protocol(format!(
                                "{}：文档需要启用 [files] api 和文档解析",
                                file.name
                            )));
                        }
                        self.store_file(file)?;
                        previews.push(file.preview());
                    }
                }
                if !previews.is_empty() {
                    msg.attachments = previews;
                }
            }
        }
        Ok(())
    }

    pub(crate) fn input_message(
        &self,
        text: &str,
        files: Vec<InputFile>,
    ) -> Result<Message, LlmError> {
        if files.is_empty() {
            return Ok(Message::user(text));
        }
        let mut parts = vec![ContentPart::Text(text.into())];
        let mut metadata = Vec::new();
        for InputFile { name, data } in files {
            let Some(data) = data else {
                let cwd = self.config.effective_cwd();
                let path = cwd.join(&name);
                if !Path::new(&name)
                    .components()
                    .all(|c| matches!(c, std::path::Component::Normal(_)))
                    || !path.is_file()
                    || !path
                        .canonicalize()
                        .is_ok_and(|p| cwd.canonicalize().is_ok_and(|root| p.starts_with(root)))
                {
                    return Err(LlmError::Protocol(format!("工作区文件已失效：{name}")));
                }
                parts.push(ContentPart::Text(format!(
                    "工作区文件（需要时使用 read 读取）：{name:?}"
                )));
                metadata.push(InputAttachment {
                    id: String::new(),
                    name,
                    mime: "workspace".into(),
                    size: 0,
                });
                continue;
            };
            if name.is_empty() || name.contains(['/', '\\']) {
                return Err(LlmError::Protocol("非法附件名".into()));
            }
            let ext = Attachment::extension(Path::new(&name));
            let mime = config::mime_of_ext(&ext).unwrap_or("text/plain");
            let mut file = Attachment::new(Path::new(&name), mime, data.len() as u64, None);
            let fail = |why: &str| LlmError::Protocol(format!("{name}：{why}"));
            if mime.starts_with("image/") {
                let reader = image::ImageReader::new(std::io::Cursor::new(&data))
                    .with_guessed_format()
                    .map_err(|_| fail("图片格式无效"))?;
                if reader.format().map(|f| f.to_mime_type()) != Some(mime)
                    || reader.into_dimensions().is_err()
                {
                    return Err(fail("图片损坏或格式与扩展名不符"));
                }
                if !self.config.files.api
                    && (!self.config.files.image_fallback
                        || data.len() > crate::llm::INLINE_MAX_BYTES)
                {
                    return Err(fail("图片需要启用上传或内联且不超过 8 MiB"));
                }
            } else if file.document() {
                if !self.config.files.api || self.config.files.purpose == config::DocPurpose::Off {
                    return Err(fail("文档需要启用 [files] api 和文档解析"));
                }
            } else {
                crate::llm::validate_text(&data).map_err(|e| fail(&e.to_string()))?;
            }
            file.purpose = file.effective_purpose(&self.config.files);
            file.path = self
                .storage
                .store(
                    Some(&self.session.path),
                    crate::StoreType::Blob {
                        data: &data,
                        ext: file.suffix(),
                    },
                )
                .map_err(|e| fail(&e.to_string()))?;
            metadata.push(file.preview());
            parts.push(ContentPart::Attachment(file));
        }
        Ok(Message {
            attachments: metadata,
            ..Message::user(parts)
        })
    }

    pub(crate) fn store_file(&self, file: &mut Attachment) -> Result<(), LlmError> {
        if file.name.is_empty() || file.name.contains(['/', '\\']) {
            return Err(LlmError::Protocol("非法附件名".into()));
        }
        file.path = self
            .storage
            .store(Some(&self.session.path), crate::StoreType::Attachment(file))
            .map_err(|e| LlmError::Protocol(format!("无法保存附件 {}: {e}", file.name)))?;
        Ok(())
    }

    pub(crate) fn settle_output(
        &self,
        call: &ToolCall,
        out: &mut ToolOutput,
    ) -> (Vec<InputAttachment>, Vec<Attachment>) {
        out.take_attachments(&self.config, &call.function.name);
        let mut previews = std::mem::take(&mut out.previews);
        let mut delivered = Vec::new();
        for mut file in std::mem::take(&mut out.attachments) {
            if file.document()
                && (!self.config.files.api || self.config.files.purpose == config::DocPurpose::Off)
            {
                previews.push(InputAttachment::document_card(
                    &file.path, &file.mime, file.size,
                ));
                continue;
            }
            file.purpose = file.effective_purpose(&self.config.files);
            if let Err(e) = self.store_file(&mut file) {
                crate::notice::warn(e.to_string());
                continue;
            }
            previews.push(file.preview());
            if self.config.files.api
                || (file.mime.starts_with("image/")
                    && self.config.files.image_fallback
                    && file.size <= crate::llm::INLINE_MAX_BYTES as u64)
                || (!file.document() && !file.mime.starts_with("image/"))
            {
                delivered.push(file);
            }
        }
        (previews, delivered)
    }
}

impl Turn<'_> {
    /// 先按顺序征询策略，再按实际完成顺序发布事件、逐条提交结果。
    pub(crate) async fn tools(
        &self,
        calls: &[ToolCall],
        origin: &'static str,
        mut context: Arc<Context>,
        on_message: &mut (impl FnMut(Message) -> Result<Arc<Context>, LlmError> + Send),
    ) -> Result<Arc<Context>, LlmError> {
        let bus = &self.bus;
        let mut jobs = Vec::with_capacity(calls.len());
        for call in calls {
            let request = bus.dispatch(
                Topic::ToolRequested,
                json!({
                    "origin":origin, "call_id":call.id,
                    "name":call.function.name, "arguments":call.function.arguments
                }),
                true,
            );
            // 先收齐整批的 requested，再开始轮询任务。每项都保留原来的调用 ID。
            let (name, args) = match request {
                Ok(mut event) => {
                    match (event.data["name"].take(), event.data["arguments"].take()) {
                        (Value::String(name), Value::String(args)) => (name, Ok(args)),
                        _ => unreachable!("tool/requested 已校验参数"),
                    }
                }
                Err(reason) => (call.function.name.clone(), Err(reason)),
            };
            jobs.push(async move {
                let denied = args.is_err();
                let mut executed = false;
                let mut out = match args {
                    Err(reason) => ToolOutput::failure(format!("[策略拒绝] {reason}")),
                    Ok(_) if self.cancel.is_cancelled() => {
                        ToolOutput::text(CANCEL_TEXT).cancelled()
                    }
                    Ok(args) => match serde_json::from_str::<Value>(&args) {
                        Err(_) => ToolOutput::failure(format!(
                            "[参数解析失败] 模型返回了非法 JSON: {}",
                            args.chars().take(500).collect::<String>()
                        )),
                        Ok(v) if !v.is_object() => {
                            ToolOutput::failure("[参数解析失败] 工具参数需要 JSON 对象")
                        }
                        Ok(args) => {
                            let mut ctx = self.ctx.clone().with_call_id(&call.id);
                            ctx.call.origin = origin;
                            let result = self.registry.dispatch(&name, &args, ctx).await;
                            // 未注册的工具没有执行，结果事件只读。
                            executed = result.is_ok() || self.registry.get(&name).is_some();
                            result
                                .unwrap_or_else(|e| ToolOutput::failure(format!("[工具错误] {e}")))
                        }
                    },
                };
                if out.status == Status::Cancelled {
                    out = ToolOutput::text(CANCEL_TEXT).cancelled();
                }
                if bus.interested(Topic::ToolCompleted) {
                    let writable = executed && out.status != Status::Cancelled;
                    let status = if denied { "denied" } else { out.status.label() };
                    let data = json!({
                        "call_id": call.id, "origin": origin, "name": name,
                        "status": status, "text": out.body.content,
                    });
                    if let Ok(mut result) = bus.dispatch(Topic::ToolCompleted, data, writable)
                        && writable
                        && let Value::String(text) = result.data["text"].take()
                    {
                        out.body.content = text;
                    }
                }
                (call, out)
            });
        }

        let limit = if self.parallel { jobs.len().max(1) } else { 1 };
        let mut results = stream::iter(jobs).buffer_unordered(limit);
        let mut interrupted = false;
        while let Some((call, out)) = results.next().await {
            // 取消后仍然为每个调用提交配对的结果。
            interrupted |= out.status == Status::Cancelled;
            drop(context);
            context = on_message(out.message(call, &self.ctx))?;
        }
        if interrupted {
            self.cancel.cancel();
        }
        deliver(context, on_message)
    }
}

impl ToolOutput {
    fn message(mut self, call: &ToolCall, ctx: &Ctx) -> Message {
        // 附件和状态由宿主消费，在序列化正文之前取出。
        let name = &call.function.name;
        let (attachments, parts) = ctx.settle_output(call, &mut self);
        for value in tools::header::take(&mut self.headers, "state") {
            ctx.state.set(name, value);
        }
        let mut msg = Message::tool_result(&call.id, name, self.to_text());
        msg.status = Some(self.status);
        msg.attachments = attachments;
        if !parts.is_empty() {
            msg.tool_files = Some(Content::Parts(
                parts.into_iter().map(ContentPart::Attachment).collect(),
            ));
        }
        msg.spill = self.body.spill;
        msg
    }
}

// 成批投递工具附件。恢复时也从已提交的结果重建，避免遗漏先完成的调用。
fn deliver(
    context: Arc<Context>,
    on_message: &mut impl FnMut(Message) -> Result<Arc<Context>, LlmError>,
) -> Result<Arc<Context>, LlmError> {
    let messages = context.messages();
    let start = messages
        .iter()
        .rposition(|m| m.role != "tool")
        .map_or(0, |i| i + 1);
    let mut files = Vec::new();
    for msg in &messages[start..] {
        if let Some(Content::Parts(parts)) = &msg.tool_files {
            for part in parts {
                if let ContentPart::Attachment(file) = part {
                    files.push(file.clone());
                }
            }
        }
    }
    if files.is_empty() {
        return Ok(context);
    }
    drop(context);
    on_message(Message::user_with_attachments(ATTACHMENTS_NOTE, &files))
}

pub(crate) fn finish_step(
    bus: &EventBus,
    id: &str,
    steps: usize,
    status: TurnStatus,
    started: Option<Instant>,
) {
    if let Some(start) = started {
        bus.emit(Topic::StepCompleted, || {
            json!({
                "turn_id": id,
                "step": steps,
                "status": status,
                "elapsed_ms": start.elapsed().as_millis()
            })
        });
    }
}

fn validate(input: &Event) -> Result<(), LlmError> {
    if input.replace_history {
        if input.messages.is_empty()
            || input.messages.iter().any(|m| {
                !matches!(m.role.as_str(), "system" | "user" | "assistant" | "tool")
                    || (m.content.is_none() && m.tool_calls.is_none())
            })
        {
            return Err(LlmError::Protocol(
                "step/started 替换输入需要有效的消息列表".into(),
            ));
        }
    } else if input.messages.iter().any(|m| {
        m.role != "user"
            || m.tool_calls.is_some()
            || m.tool_call_id.is_some()
            || m.content.is_none()
    }) {
        return Err(LlmError::Protocol(
            "step/started 仅可追加临时 user 消息".into(),
        ));
    }
    Ok(())
}

fn submitted(bus: &EventBus, input: &mut String, mode: Option<FollowUpMode>) -> Result<(), String> {
    let mut ev = bus.dispatch(
        Topic::InputSubmitted,
        json!({"input":input,"mode":mode}),
        true,
    )?;
    if let Value::String(text) = ev.data["input"].take() {
        *input = text;
    }
    Ok(())
}

impl Turn<'_> {
    pub(crate) fn should_compact(&self, config: &config::Config, tokens: Option<i64>) -> bool {
        self.retry && tokens.is_some_and(|n| n >= config.soft_limit() as i64)
    }

    async fn request(
        &self,
        context: &Context,
        input: &Event,
    ) -> Result<Option<(LlmResult, Draft)>, LlmError> {
        if self.cancel.is_cancelled() {
            return Ok(None);
        }
        let bus = &self.bus;
        let draft = Arc::new(std::sync::Mutex::new(Draft {
            attempt: 1,
            ..Default::default()
        }));
        let retry = draft.clone();
        let weak = bus.weak();
        let _guard = bus
            .sink("retry/scheduled", move |_| {
                if let Some(bus) = weak.get() {
                    let mut d = retry.lock_ok();
                    d.discard(&bus, "failed");
                    d.attempt += 1;
                }
            })
            .expect("retry topic");
        let history = if input.replace_history {
            &[][..]
        } else {
            context.messages()
        };
        let messages = history.iter().chain(&input.messages);
        let tools = self.registry.tool_specs();
        let call = self
            .llm
            .complete(messages, &tools, self.options, |chunk| match chunk {
                ChunkEvent::ContentDelta(d) => {
                    draft.lock_ok().delta(bus, false, &d);
                }
                ChunkEvent::ReasoningDelta(d) => {
                    draft.lock_ok().delta(bus, true, &d);
                }
                ChunkEvent::ToolCallDelta { .. } => {
                    draft.lock_ok().start(bus);
                }
            });
        let outcome = tokio::select! {
            result = call => result.map(Some),
            _ = self.cancel.cancelled() => Ok(None),
        };
        let mut draft = std::mem::take(&mut *draft.lock_ok());
        match outcome {
            Ok(Some(reply)) => {
                draft.end_thought(bus);
                Ok(Some((reply, draft)))
            }
            Ok(None) => {
                draft.discard(bus, "cancelled");
                Ok(None)
            }
            Err(error) => {
                draft.discard(bus, "failed");
                Err(error)
            }
        }
    }
}

#[derive(Default)]
struct Draft {
    pub id: Option<String>,
    thought: Option<std::time::Instant>,
    // 首段思考从首个 reasoning 增量算到首个正文增量，纯工具调用在请求结束时结算。
    // 和草稿共用生命周期，重试时丢弃，避免把退避时间或上一步的工具执行时间算进去。
    pub thought_ms: Option<u64>,
    pub attempt: usize,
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
