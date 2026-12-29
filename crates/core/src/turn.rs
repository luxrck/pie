//! 单轮执行。Turn 管理循环与事件顺序，Host 在步骤边界应用变更。
use std::sync::Arc;
use std::time::Instant;

use serde_json::{Value, json};

use crate::cancel::{CANCEL_TEXT, Cancel};
use crate::config::{self, FollowUpMode};
use crate::context::Context;
use crate::event::{Event, EventBus, Topic, TurnStatus};
use crate::llm::{
    ChunkEvent, Content, LlmClient, LlmError, LlmResult, Message, RequestOptions, ToolCall,
};
use crate::sync::LockExt;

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

/// 会话提供的操作。上下文只读，模型结果和成批工具结果在操作返回前提交。
pub(crate) trait Host {
    /// 空历史上的重试返回 false，跳过循环。
    async fn prepare(&mut self, input: TurnInput) -> Result<bool, LlmError>;
    fn apply(&mut self) -> &Context;
    async fn steer(&mut self, id: String, text: String, files: Vec<InputFile>) -> bool;
    fn auto_compact(&mut self) -> &Context;
    async fn request(&mut self, step: Step<'_>) -> Result<Option<LlmResult>, LlmError>;
    /// 整批结果按调用顺序提交。返回 true 表示执行中断。
    async fn run_tools(&mut self, calls: &[ToolCall], parallel: bool, origin: &str) -> bool;
    fn record_cancel(&mut self);
    fn flush(&mut self);
}

pub(crate) struct Turn<'a> {
    pub bus: EventBus,
    pub cancel: Cancel,
    pub follow_up: FollowUp,
    pub max_steps: Option<usize>,
    pub parallel: bool,
    pub options: RequestOptions<'a>,
}

impl Turn<'_> {
    pub async fn run(self, host: &mut impl Host, mut input: TurnInput) -> Result<String, LlmError> {
        let started = Instant::now();
        let bus = &self.bus;
        self.cancel.reset();
        let user = match &mut input {
            TurnInput::Queued(item) => {
                let _ = (&mut item.announced).await;
                Some((&mut item.text, Some(&item.id)))
            }
            TurnInput::User(text, _) => Some((text, None)),
            _ => None,
        };
        if let Some((text, id)) = user {
            let mode = id.as_ref().map(|_| FollowUpMode::Queue);
            if let Err(error) = submitted(bus, text, mode) {
                self.follow_up.finish(TurnStatus::Failed);
                if let Some(id) = id {
                    bus.emit(Topic::InputRemoved, || json!({"input_id":id,"error":error}));
                }
                return Err(LlmError::Protocol(error));
            }
        }

        let id = bus.id("t");
        self.follow_up.start(&id);
        bus.emit(
            Topic::TurnStarted,
            || json!({"turn_id":id,"retry":matches!(input,TurnInput::Retry)}),
        );
        let mut status = TurnStatus::Completed;
        let mut steps = 0usize;
        let mut step_started = None;
        let mut cycles = 0usize;
        let mut answer = None;

        // 所有返回路径统一经过下方收尾，包括扩展拒绝、请求失败和用户取消。
        let result = async {
            let user_input = matches!(input, TurnInput::User(..) | TurnInput::Queued(_));
            match host.prepare(input).await {
                Ok(true) => {}
                Ok(false) => return Ok(String::new()),
                Err(_) if user_input && self.cancel.is_cancelled() => {
                    // 上传附件时取消，用户消息尚未入账。
                    status = TurnStatus::Cancelled;
                    return Ok(CANCEL_TEXT.to_owned());
                }
                Err(e) => return Err(e),
            }

            while !self.cancel.is_cancelled() {
                let context = host.apply();
                if self.max_steps.is_some_and(|limit| cycles >= limit) {
                    status = TurnStatus::MaxStepsReached;
                    return Ok(context
                        .messages()
                        .iter()
                        .rev()
                        .find_map(|m| match &m.content {
                            Some(Content::Text(t))
                                if m.role == "assistant" && !t.trim().is_empty() =>
                            {
                                Some(t.clone())
                            }
                            _ => None,
                        })
                        .unwrap_or_default());
                }

                // 只有工具结果全部提交后才接收引导。排队消息由下一轮领取。
                while !self.cancel.is_cancelled() {
                    let Some(item) = self.follow_up.next_steer(answer.is_some()) else {
                        break;
                    };
                    let PendingInput {
                        id,
                        mut text,
                        mode,
                        files,
                        announced,
                    } = item;
                    let _ = announced.await;
                    if let Err(error) = submitted(bus, &mut text, Some(mode)) {
                        bus.emit(Topic::InputRemoved, || json!({"input_id":id,"error":error}));
                        continue;
                    }
                    if host.steer(id, text, files).await {
                        answer = None;
                    }
                }
                if self.cancel.is_cancelled() {
                    break;
                }
                // 回答之后收到的引导全部被撤回或拒绝，沿用已有回答。
                if let Some(text) = answer.take() {
                    return Ok(text);
                }

                // 恢复未完成的工具批次占用一次循环预算，不增加模型请求步数。
                cycles += 1;
                if let Some(calls) = host.auto_compact().pending_calls() {
                    let calls = calls.to_vec();
                    crate::notice::warn(format!(
                        "历史里有 {} 个还没执行的 tool_call：先补跑这批工具（不是新任务）",
                        calls.len()
                    ));
                    if host.run_tools(&calls, self.parallel, "recovery").await {
                        break;
                    }
                    continue;
                }

                steps += 1;
                step_started = Some(Instant::now());
                let input = bus
                    .dispatch(Topic::StepStarted, json!({"turn_id":id,"step":steps}), true)
                    .map_err(LlmError::Protocol)?;
                validate(&input)?;
                if self.cancel.is_cancelled() {
                    break;
                }
                let step = Step {
                    input,
                    options: self.options,
                    bus,
                    cancel: &self.cancel,
                };
                let Some(reply) = host.request(step).await? else {
                    break;
                };
                if reply.tool_calls.is_empty() {
                    let text = reply.content.unwrap_or_default();
                    if self.follow_up.close_if_idle() {
                        return Ok(text);
                    }
                    answer = Some(text);
                } else if host
                    .run_tools(&reply.tool_calls, self.parallel, "model")
                    .await
                {
                    break;
                }
                finish_step(bus, &id, steps, status, step_started.take());
            }
            status = TurnStatus::Cancelled;
            host.record_cancel();
            Ok(CANCEL_TEXT.to_owned())
        }
        .await;

        if result.is_err() {
            status = TurnStatus::Failed;
        }
        self.follow_up.finish(status);
        finish_step(bus, &id, steps, status, step_started);
        host.flush();
        bus.emit(Topic::TurnCompleted, || {
            json!({
                "turn_id": id,
                "status": status,
                "steps": steps,
                "error": result.as_ref().err().map(ToString::to_string),
                "elapsed_ms": started.elapsed().as_millis()
            })
        });
        result
    }
}

fn finish_step(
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

/// 一次 step/started 的输入在重试时保持不变。请求只借用上下文，成功后交由会话提交。
pub(crate) struct Step<'a> {
    pub input: Event,
    pub options: RequestOptions<'a>,
    bus: &'a EventBus,
    cancel: &'a Cancel,
}

impl Step<'_> {
    pub async fn run(
        &self,
        context: &Context,
        llm: &LlmClient,
        tools: &[Value],
    ) -> Result<Option<(LlmResult, Draft)>, LlmError> {
        if self.cancel.is_cancelled() {
            return Ok(None);
        }
        let bus = self.bus;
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
        let history = if self.input.replace_history {
            &[][..]
        } else {
            context.messages()
        };
        let messages = history.iter().chain(&self.input.messages);
        let call = llm.complete(messages, tools, self.options, |chunk| match chunk {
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
pub(crate) struct Draft {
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
    use crate::config::SystemPrompt;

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

    struct TestHost {
        context: Context,
        inputs: FollowUp,
        log: Vec<String>,
    }

    impl Host for TestHost {
        async fn prepare(&mut self, _: TurnInput) -> Result<bool, LlmError> {
            Ok(true)
        }

        fn apply(&mut self) -> &Context {
            self.log.push("apply".into());
            &self.context
        }

        async fn steer(&mut self, _: String, text: String, _: Vec<InputFile>) -> bool {
            self.log.push(text);
            true
        }

        fn auto_compact(&mut self) -> &Context {
            &self.context
        }

        async fn request(&mut self, _: Step<'_>) -> Result<Option<LlmResult>, LlmError> {
            let first = !self.log.iter().any(|item| item == "request");
            self.log.push("request".into());
            Ok(Some(if first {
                LlmResult {
                    tool_calls: vec![ToolCall::default()],
                    ..Default::default()
                }
            } else {
                LlmResult {
                    content: Some("done".into()),
                    ..Default::default()
                }
            }))
        }

        async fn run_tools(&mut self, _: &[ToolCall], parallel: bool, origin: &str) -> bool {
            assert!(parallel);
            self.log.push(origin.into());
            self.inputs
                .submit(None, FollowUpMode::Queue, "later".into(), vec![])
                .unwrap();
            self.inputs
                .submit(None, FollowUpMode::Steer, "correct".into(), vec![])
                .unwrap();
            self.log.push("tools completed".into());
            false
        }

        fn record_cancel(&mut self) {
            self.log.push("cancelled".into());
        }

        fn flush(&mut self) {
            self.log.push("flush".into());
        }
    }

    fn setup() -> (Turn<'static>, TestHost) {
        let bus = EventBus::new();
        let inputs = FollowUp::new(bus.clone());
        let host = TestHost {
            inputs: inputs.clone(),
            context: Context::new(SystemPrompt::verbatim("test")),
            log: vec![],
        };
        let turn = Turn {
            bus,
            cancel: Cancel::default(),
            follow_up: inputs,
            max_steps: Some(3),
            parallel: true,
            options: RequestOptions::default(),
        };
        (turn, host)
    }

    #[tokio::test]
    async fn steer_waits_for_tools_and_queue_waits_for_the_next_turn() {
        let (turn, mut host) = setup();
        let (tx, rx) = std::sync::mpsc::channel();
        let _sub = turn
            .bus
            .sink("*", move |event| {
                if matches!(
                    event.topic,
                    Topic::TurnStarted
                        | Topic::StepStarted
                        | Topic::StepCompleted
                        | Topic::TurnCompleted
                ) {
                    tx.send(event.topic).unwrap();
                }
            })
            .unwrap();
        let answer = turn
            .run(&mut host, TurnInput::User("start".into(), vec![]))
            .await
            .unwrap();
        assert_eq!(answer, "done");
        assert_eq!(
            host.log,
            [
                "apply",
                "request",
                "model",
                "tools completed",
                "apply",
                "correct",
                "request",
                "flush"
            ]
        );
        assert_eq!(
            rx.try_iter().collect::<Vec<_>>(),
            [
                Topic::TurnStarted,
                Topic::StepStarted,
                Topic::StepCompleted,
                Topic::StepStarted,
                Topic::StepCompleted,
                Topic::TurnCompleted,
            ]
        );
        assert_eq!(host.inputs.next_turn(false).unwrap().text, "later");
        assert!(host.inputs.next_turn(false).is_none());
    }

    #[tokio::test]
    async fn cancellation_during_step_started_finishes_the_step_before_the_turn() {
        let (turn, mut host) = setup();
        let cancel = turn.cancel.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let _sub = turn
            .bus
            .sink("*", move |event| match event.topic {
                Topic::StepStarted => cancel.cancel(),
                Topic::StepCompleted | Topic::TurnCompleted => {
                    tx.send((event.topic, event.data["status"].clone()))
                        .unwrap();
                }
                _ => {}
            })
            .unwrap();
        let answer = turn
            .run(&mut host, TurnInput::User("task".into(), vec![]))
            .await
            .unwrap();
        assert_eq!(answer, CANCEL_TEXT);
        assert_eq!(host.log, ["apply", "cancelled", "flush"]);
        assert!(!host.inputs.active());
        assert_eq!(
            rx.try_iter().collect::<Vec<_>>(),
            [
                (Topic::StepCompleted, json!("cancelled")),
                (Topic::TurnCompleted, json!("cancelled")),
            ]
        );
    }

    #[tokio::test]
    async fn recovery_uses_the_budget_without_starting_a_model_step() {
        let (mut turn, mut host) = setup();
        turn.max_steps = Some(1);
        host.context.append(
            Message {
                tool_calls: Some(vec![ToolCall::default()]),
                ..Message::assistant("last answer")
            },
            None,
        );
        let (tx, rx) = std::sync::mpsc::channel();
        let _sub = turn
            .bus
            .sink("turn/completed", move |event| {
                tx.send(event.data.clone()).unwrap()
            })
            .unwrap();
        let answer = turn.run(&mut host, TurnInput::Retry).await.unwrap();
        assert_eq!(answer, "last answer");
        assert_eq!(
            host.log,
            ["apply", "recovery", "tools completed", "apply", "flush"]
        );
        let completed = rx.try_recv().unwrap();
        assert_eq!(completed["steps"], 0);
        assert_eq!(completed["status"], "max_steps_reached");
        assert!(host.inputs.next_turn(false).is_none());
        assert_eq!(host.inputs.next_turn(true).unwrap().text, "correct");
    }
}
