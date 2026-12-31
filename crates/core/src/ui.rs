//! **前端通道**：凡是“只有界面才看得见”的东西都在这儿。
//!
//! 一、**结构化消息**（tab / 状态段）+ 要等回执的 `ask` —— 没前端就静默丢弃 / 立刻 `Err`；
//! 二、**叙事**：进度块 / 流式输出 / 重试（[`Notice`]）—— **只交给装了 sink 的前端**，
//!     没装就**丢掉**（库不往调用方的终端上画东西：要画是前端的事，比如 CLI 自己装一个）。
//!
//! 而**一行文本的通知/诊断**（`warn` / `debug`）不在这里：那是日志，走 [`crate::notice`] → `tracing`。
//!
//! 一条纪律：**推，不是拉**。TUI 只读自己缓存的行，永不回调 guest 取内容（主循环 66ms
//! 一帧，一次慢回调就是掉帧）。扩展要刷新就再 `tab_push` 一次。
//!
//! 唯一的例外是 `ask` —— 它天生要等，见 [`ask`]。

use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use crate::sync::LockExt;

// ================================================================ 一、结构化消息

/// 扩展 tab 里一行的**样式档**（跨 wasm 边界仍是 `u8`，进来时转成这个 enum）。
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, Default, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum TabStyle {
    /// 正文（无装饰）。
    #[default]
    Plain,
    /// 次要（灰色）：输出正文、省略提示。
    Dim,
    /// 强调（accent）：“这一行是标题 / 代码”。
    Accent,
    /// 告警。
    Warn,
    /// 出错。
    Error,
}

impl TryFrom<u8> for TabStyle {
    type Error = String;

    /// 认识的档就是 0..=4；别的值**报错**（静默当 `Plain` 只会让人查半天“为什么我的样式没生效”）。
    fn try_from(style: u8) -> Result<Self, String> {
        match style {
            0 => Ok(TabStyle::Plain),
            1 => Ok(TabStyle::Dim),
            2 => Ok(TabStyle::Accent),
            3 => Ok(TabStyle::Warn),
            4 => Ok(TabStyle::Error),
            other => Err(format!("不认识的样式档 {other}（只认 0..=4）")),
        }
    }
}

/// 扩展 tab 的一行：**原样**显示（不解析 markdown）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct TabLine {
    pub text: String,
    pub style: TabStyle,
}

/// 一个可选项（`select` 的一行；`confirm` 的两个按钮是它现造的）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct Choice {
    /// 回给调用方的标识（不是下标：调用方不用跟数组对齐，将来做模糊过滤也不会错位）。
    pub value: String,
    /// 给人看的短标签。
    pub label: String,
    /// 灰色说明（可省）。
    pub description: Option<String>,
}

/// 用户的回答（回执通道那一侧的形状）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    /// 选了 / 确认了 / 输入了。`confirm` 用 `"true"` / `"false"`。
    Value(String),
    /// 按了 `Esc`、界面没了、或者这个前端根本没有 UI —— 对调用方都是“没问成”。
    Cancelled,
}

/// 一次「问用户」：**公共部分**（谁问、问什么话、灰色详情）+ [`AskKind`]。
///
/// 不掺任何 wasm 概念：将来 RPC 前端拿到的也是这一份。回执通道在 [`Msg::Ask`] 那侧。
#[derive(Clone, Debug, serde::Serialize)]
pub struct Ask {
    /// 谁在问（扩展名）：显示在标题上，让用户知道是哪个东西在弹窗。
    pub from: String,
    /// 顶上一句话（accent 色）。
    pub prompt: String,
    /// 灰色详情（`confirm` 的 `message`、`input` 的 `placeholder`）。
    pub detail: Option<String>,
    /// **问什么**。形状放在这个 enum 里，`options` 与 `secret` 就不会配出非法组合
    /// （以前 `Ask { options: vec![..], secret: true }` 是画得出来的：既像 select 又带掩码）。
    pub kind: AskKind,
}

/// 「问什么」的三档。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AskKind {
    /// 从若干选项里挑一个。
    Select { options: Vec<Choice> },
    /// 是/否：前端画成两个固定选项，值仍是 `"true"` / `"false"`。
    Confirm,
    /// 一行文本；`secret` 只影响**显示**（值照常交给调用方）。
    Input { secret: bool },
}

impl Ask {
    /// 从若干选项里挑一个。
    pub fn select(
        from: impl Into<String>,
        prompt: impl Into<String>,
        options: Vec<Choice>,
    ) -> Self {
        Self {
            from: from.into(),
            prompt: prompt.into(),
            detail: None,
            kind: AskKind::Select { options },
        }
    }

    /// 是/否。
    pub fn confirm(from: impl Into<String>, prompt: impl Into<String>) -> Self {
        Self {
            from: from.into(),
            prompt: prompt.into(),
            detail: None,
            kind: AskKind::Confirm,
        }
    }

    /// 一行文本（`secret` = 回显成 `*`）。
    pub fn input(from: impl Into<String>, prompt: impl Into<String>, secret: bool) -> Self {
        Self {
            from: from.into(),
            prompt: prompt.into(),
            detail: None,
            kind: AskKind::Input { secret },
        }
    }

    /// 灰色详情（`confirm` 的 message / `input` 的 placeholder）。
    pub fn detail(mut self, detail: Option<String>) -> Self {
        self.detail = detail;
        self
    }

    /// 是不是**文本输入**（前端据此决定画输入框还是选项列表、键怎么走）。
    pub fn is_input(&self) -> bool {
        matches!(self.kind, AskKind::Input { .. })
    }

    /// 要不要把输入回显成 `*`（只对 `Input` 有意义）。
    pub fn is_secret(&self) -> bool {
        matches!(self.kind, AskKind::Input { secret: true })
    }

    /// 这一问要显示的**选项**：`Select` 的、`Confirm` 现造的两个、`Input` 空。
    pub fn choices(&self) -> Vec<Choice> {
        match &self.kind {
            AskKind::Select { options } => options.clone(),
            AskKind::Confirm => vec![
                Choice {
                    value: "true".to_string(),
                    label: "确定".to_string(),
                    description: None,
                },
                Choice {
                    value: "false".to_string(),
                    label: "取消".to_string(),
                    description: None,
                },
            ],
            AskKind::Input { .. } => Vec::new(),
        }
    }
}

/// 发给前端的通知、tab、状态段、提问和叙事帧。
///
/// 名字就叫 `Msg` —— 模块名已经是 `ui`，再叫 `UiMsg` 只是把 “UI” 说两遍。
/// tab 的 `key` 见 [`tab_key`]，状态段的见 [`status_key`]。
/// 没有 `Clone` / `PartialEq`：`Ask` 里握着一条 `Sender`，那是**一次性的**。
pub enum Msg {
    Notify {
        text: String,
    },
    /// 对某个扩展 tab 做一件事（`key` 见 [`tab_key`]）。
    Tab {
        key: String,
        op: TabOp,
    },
    /// 状态栏的具名段：`None` = 摘掉那一段。
    Status {
        key: String,
        text: Option<String>,
    },
    /// 问用户一个问题：前端显示出来后，用户答完，答案从 `reply` 回给 [`ask`]。
    Ask {
        ask: Ask,
        reply: Sender<Answer>,
    },
    /// **叙事帧**（进度 / 流式输出 / 重试）：高频、会就地刷新或被撤销，
    /// 所以它们和上面那些“结构化消息”共用一条出口、但有自己的一套形状（见 [`Notice`]）。
    Notice(Notice),
}

/// 对扩展 tab 的**一个动作**（`key` 在 [`Msg::Tab`] 那层，不在这里重复）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TabOp {
    /// 打开（或只更新 label，内容等 [`TabOp::Push`]）。
    Open { label: String },
    /// 整份替换内容。
    Push { lines: Vec<TabLine> },
    /// 切过去（可选；不调就等用户自己 `/tab`）。
    Focus,
    /// 关掉。
    Close,
}

/// 扩展 tab 的 key：**`<owner>/<id>`**。
///
/// 为什么是 `/`：`/tab <key>` 的解析按**路径段**走（与 agent id 同一套：`chat-1/a1`），
/// 所以这里必须跟它同形；而状态栏的具名段不参与路径解析，用 [`status_key`] 的 `:`。
pub fn tab_key(owner: &str, id: &str) -> String {
    format!("{owner}/{id}")
}

/// 状态栏具名段的 key：**`<owner>:<id>`**（不参与 `/tab` 的路径解析，所以用 `:` 区分，
/// 免得一段 `<owner>/<id>` 被误认成某个 agent 的全名）。
pub fn status_key(owner: &str, id: &str) -> String {
    format!("{owner}:{id}")
}

/// 会话显式持有，克隆传到 LLM、WASM 和后台读线程。未安装时沿用 CLI/TUI 出口。
type Receiver = dyn Fn(Msg) + Send + Sync;
#[derive(Clone, Default)]
pub struct Ui {
    sink: std::sync::Arc<std::sync::RwLock<Option<std::sync::Arc<Receiver>>>>,
    pub(crate) bus: crate::event::WeakBus,
}
impl std::fmt::Debug for Ui {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Ui")
    }
}
impl Ui {
    pub(crate) fn new(bus: &crate::event::EventBus) -> Self {
        Self {
            bus: bus.weak(),
            ..Default::default()
        }
    }
    pub fn install(&self, f: impl Fn(Msg) + Send + Sync + 'static) {
        use crate::sync::WriteExt;
        let old = self.sink.write_ok().replace(Arc::new(f));
        drop(old);
    }
    pub(crate) fn send(&self, msg: Msg) -> bool {
        use crate::sync::ReadExt;
        let receiver = self.sink.read_ok().clone();
        if let Some(f) = receiver {
            f(msg);
            true
        } else {
            send(msg)
        }
    }
    pub(crate) fn stream(&self, key: &str, chunk: String) {
        if let Some(bus) = self.bus.get() {
            bus.emit(
                crate::event::Topic::ToolDelta,
                || serde_json::json!({"call_id":key,"delta":chunk}),
            );
            return;
        }
        self.send(Msg::Notice(Notice::Stream {
            key: key.into(),
            chunk,
        }));
    }
}
static SINK: Mutex<Option<Arc<Receiver>>> = Mutex::new(None);

/// 安装进程级出口。替换和卸载时都在锁外释放旧回调。
pub fn install(sink: impl Fn(Msg) + Send + Sync + 'static) -> Guard {
    let sink: Arc<Receiver> = Arc::new(sink);
    let guard = Guard(Arc::downgrade(&sink));
    let old = SINK.lock_ok().replace(sink);
    drop(old);
    guard
}

pub struct Guard(Weak<Receiver>);

impl Drop for Guard {
    fn drop(&mut self) {
        let old = SINK
            .lock_ok()
            .take_if(|current| Weak::ptr_eq(&self.0, &Arc::downgrade(current)));
        drop(old);
    }
}

/// 没有前端接收时返回 false。
pub fn send(msg: Msg) -> bool {
    let receiver = SINK.lock_ok().clone();
    if let Some(f) = receiver {
        f(msg);
        true
    } else {
        false
    }
}

/// 分片时长：`ask` 每片醒一次查取消。
///
/// **必须分片**：无界阻塞会让 wasm 的 epoch 心跳白白烧掉工具的预算（用户想久一点，
/// 回来第一下就 trap），而且取消信号也穿刺不进来。
const ASK_SLICE: Duration = Duration::from_millis(100);

/// 问用户一个问题，**阻塞**等回答（宿主侧唯一的「反向等」通道）。
///
/// 三种失败都收成 [`AskError`]（调用方基本只关心“没问成 + 一句人话”）：
/// 没有前端（一次性模式 / 界面已退出）、用户按了 `Esc` / 会话被取消、前端把问题丢了。
///
/// ⚠ 调用方在等之前要把「我在等用户」的旗标立起来（`Ctx::awaiting_user`）—— epoch 的
/// deadline 回调靠它判断「这段等待不该计入硬超时」。见 `src/wasm.rs`。
pub fn ask(req: Ask, cancel: Option<&crate::cancel::Cancel>) -> Result<String, AskError> {
    ask_on(&Ui::default(), req, cancel)
}

pub(crate) fn ask_on(
    ui: &Ui,
    req: Ask,
    cancel: Option<&crate::cancel::Cancel>,
) -> Result<String, AskError> {
    let (tx, rx) = std::sync::mpsc::channel::<Answer>();
    if !ui.send(Msg::Ask {
        ask: req,
        reply: tx,
    }) {
        return Err(AskError::NoUi);
    }
    loop {
        match rx.recv_timeout(ASK_SLICE) {
            Ok(Answer::Value(value)) => return Ok(value),
            Ok(Answer::Cancelled) => return Err(AskError::Cancelled),
            // 这一段没答案：查一次取消（Esc 之外唯一能穿刺进来的路）。
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if cancel.is_some_and(|c| c.is_cancelled()) {
                    return Err(AskError::Cancelled);
                }
            }
            // 前端把那条 `Ask` 丢了（App 退出 / 被挤掉）：不会再有答案了。
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                return Err(AskError::FrontendGone);
            }
        }
    }
}

/// `ask` 没问成的原因（`Display` 就是要给调用方那句人话）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AskError {
    /// 没有前端（一次性模式 / 界面已退出）。
    NoUi,
    /// 用户按了 `Esc` / 会话被取消。
    Cancelled,
    /// 前端把那条问题丢了（App 退出 / 被挤掉）。
    FrontendGone,
}

impl std::fmt::Display for AskError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            AskError::NoUi => "这个前端没有 UI",
            AskError::Cancelled => "cancelled",
            AskError::FrontendGone => "界面没了",
        })
    }
}

// ================================================================ 二、叙事（进度 / 流式 / 重试）

/// 一条**叙事**消息：高频、会就地刷新或被撤销的东西 —— 只有装了 sink 的前端看得到。
///
/// 用 enum 而不是 `{kind, key, text, retry}` 那种平铺结构，是为了**让非法状态不可表示**：
/// `text: None` 天然就是“这串结束”（不需要一个 `text` 恒空的 `ProgressDone` 变体），
/// `retry` 也只挂在进度上。
#[derive(Debug, Clone, PartialEq)]
pub enum Notice {
    /// 进度：同一个 `key` 就地刷新成一个块；`text: None` = **这串结束了**（撤块）。
    Progress {
        key: String,
        text: Option<String>,
        /// 退避重试时带上（见 [`retry`]）：TUI 不把它放进消息流，而是状态栏右下角
        /// （带倒计时）；从 `text` 里抠数字太脆，所以要结构化。
        retry: Option<Retry>,
    },
    /// **流式输出**（工具边跑边吐的正文，`chunk` 是增量）：TUI 追加到那条工具行正文里。
    Stream { key: String, chunk: String },
}

/// 一次退避重试的结构化信息（TUI 拼成 `Retry 1/5 after 2.1s`）。
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub struct Retry {
    /// 这是第几次重试（1 起）
    pub attempt: u32,
    /// 最多重试几次（`Config::max_retries`）
    pub total: u32,
    /// 这次退避要等多久（秒）—— 界面拿它当倒计时的起点
    pub delay: f64,
}

/// 一行**进度**：前端把同一 `key` 的进度**就地刷新**成同一个块。
///
/// `Some(text)` = 这一串现在到哪了；`None` = **这串结束了**（撤块）。两个语义一个函数 ——
/// 它们本来就是同一个块的开与关。
pub fn progress(key: &str, text: Option<&str>) {
    send(Msg::Notice(Notice::Progress {
        key: key.to_string(),
        text: text.map(str::to_string),
        retry: None,
    }));
}

/// 一次**退避重试**的进度：与 [`progress`] 同一条路，但带上了结构化信息（[`Retry`]）。
pub fn retry(key: &str, info: Retry, msg: impl Into<String>) {
    send(Msg::Notice(Notice::Progress {
        key: key.to_string(),
        text: Some(msg.into()),
        retry: Some(info),
    }));
}

/// **流式输出**（`exec` 打印的东西 / `bash` 跑到一半的输出）：`key` = **call id**
///（没有就用工具名）—— 同一批里两个同名工具并行时，名字分不开它们。
pub fn stream(key: &str, chunk: impl Into<String>) {
    send(Msg::Notice(Notice::Stream {
        key: key.to_string(),
        chunk: chunk.into(),
    }));
}

/// 出口是**进程级**的 → 几个用例并行会互相抢 sink，必须串行化（不串行会随机假红，见过）。
///
/// 住文件作用域（不在 `mod tests` 里）是因为别的模块的用例也要装 sink：
/// `bash` 的流式用例就靠它跟这里的用例抢同一把锁。
#[cfg(test)]
pub(crate) fn test_serial() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 出口是**进程级**的 → 几个用例并行会互相抢 sink，串行化（不串行会随机假红，见过）。
    fn serial() -> std::sync::MutexGuard<'static, ()> {
        super::test_serial()
    }

    #[test]
    fn replacing_sink_allows_reentry_and_old_guard_drop() {
        let _serial = serial();
        let a = install(drop);
        let (tx, rx) = std::sync::mpsc::channel();
        let _b = install(move |msg| {
            if let Msg::Notice(Notice::Progress { key, .. }) = msg {
                if key == "outer" {
                    progress("inner", None);
                }
                if key == "inner" {
                    tx.send(()).unwrap();
                }
            }
        });
        drop(a);
        progress("outer", None);
        rx.try_recv().unwrap();
    }

    fn ask_req(prompt: &str) -> Ask {
        Ask::input("t", prompt, false)
    }

    /// 装了出口就收到；`Guard` 掉了就没人接（`send` 返回 `false`，不 panic）。
    #[test]
    fn install_routes_then_uninstalls() {
        let _serial = serial();
        let got = std::sync::Arc::new(Mutex::new(Vec::new()));
        let sink = got.clone();
        let guard = install(move |msg| {
            sink.lock_ok().push(msg);
        });

        let board = tab_key("ext", "board");
        assert!(send(Msg::Tab {
            key: board.clone(),
            op: TabOp::Open {
                label: "B".to_string()
            },
        }));
        assert!(send(Msg::Tab {
            key: board.clone(),
            op: TabOp::Close,
        }));
        {
            let got = got.lock().unwrap();
            assert_eq!(got.len(), 2, "两条都该到");
            assert!(matches!(
                &got[0],
                Msg::Tab { key, op: TabOp::Open { label } } if *key == board && label == "B"
            ));
        }

        drop(guard);
        assert!(
            !send(Msg::Tab {
                key: board,
                op: TabOp::Close
            }),
            "卸载之后不该再有人接"
        );
        assert_eq!(got.lock().unwrap().len(), 2);
    }

    /// 状态栏的 `None` 就是“摘掉这一段”（不再用空串当哨兵）。
    #[test]
    fn status_none_means_remove() {
        let _serial = serial();
        let got = std::sync::Arc::new(Mutex::new(Vec::new()));
        let sink = got.clone();
        let guard = install(move |msg| {
            sink.lock_ok().push(msg);
        });
        let key = status_key("ext", "todo");
        send(Msg::Status {
            key: key.clone(),
            text: Some("3/8".to_string()),
        });
        send(Msg::Status { key, text: None });
        let got = got.lock().unwrap();
        assert!(matches!(
            &got[0],
            Msg::Status { text: Some(t), .. } if t == "3/8"
        ));
        assert!(matches!(&got[1], Msg::Status { text: None, .. }));
        drop(guard);
    }

    /// 没人接的时候 `ask` **立刻** `Err(NoUi)`，不能卡住（一次性模式绝不能在等人上挂住）。
    #[test]
    fn ask_without_a_frontend_fails_fast() {
        let _serial = serial();
        let started = std::time::Instant::now();
        let err = ask(ask_req("问点什么"), None).unwrap_err();
        assert_eq!(err, AskError::NoUi);
        assert_eq!(err.to_string(), "这个前端没有 UI");
        assert!(started.elapsed() < ASK_SLICE, "不该等一片");
    }

    /// 前端答了就拿到值；`Cancelled` 变成 `Err(Cancelled)`。
    #[test]
    fn ask_returns_the_answer_or_the_reason() {
        let _serial = serial();
        let guard = install(|msg| {
            if let Msg::Ask { reply, .. } = msg {
                // 假装用户选了第二项
                let _ = reply.send(Answer::Value("b".to_string()));
            }
        });
        let req = Ask::select(
            "t",
            "选一个",
            vec![
                Choice {
                    value: "a".into(),
                    label: "甲".into(),
                    description: None,
                },
                Choice {
                    value: "b".into(),
                    label: "乙".into(),
                    description: None,
                },
            ],
        );
        assert_eq!(ask(req, None).unwrap(), "b");
        drop(guard);

        let guard = install(|msg| {
            if let Msg::Ask { reply, .. } = msg {
                let _ = reply.send(Answer::Cancelled);
            }
        });
        assert_eq!(
            ask(ask_req("选一个"), None).unwrap_err(),
            AskError::Cancelled
        );
        drop(guard);
    }

    /// 前端**丢掉**问题（不出声就退出）：`ask` 不能永远等，要 `Err(FrontendGone)`。
    #[test]
    fn ask_fails_when_the_frontend_drops_the_question() {
        let _serial = serial();
        let guard = install(drop);
        assert_eq!(
            ask(ask_req("问点什么"), None).unwrap_err(),
            AskError::FrontendGone
        );
        drop(guard);
    }

    // ---------------------------------------------------------------- 叙事（进度 / 流式 / 重试）

    /// 叙事帧与结构化消息走**同一条**出口；`progress(key, None)` 就是“这串结束”（`text: None`）。
    #[test]
    fn notices_ride_the_same_sink_and_progress_done_is_none() {
        let _serial = serial();
        let seen = std::sync::Arc::new(Mutex::new(Vec::<String>::new()));
        let sink_seen = seen.clone();
        let guard = install(move |msg| {
            if let Msg::Notice(notice) = msg {
                let line = match notice {
                    Notice::Progress { key, text, retry } => {
                        format!("progress/{key}:{text:?}/retry={}", retry.is_some())
                    }
                    Notice::Stream { key, chunk } => format!("stream/{key}:{chunk}"),
                };
                sink_seen.lock().unwrap().push(line);
            }
        });
        progress("流式请求", Some("[retry] 第 3 次"));
        progress("流式请求", None);
        retry(
            "流式请求",
            Retry {
                attempt: 1,
                total: 5,
                delay: 2.0,
            },
            "重试中",
        );
        stream("exec", "hello");
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            [
                "progress/流式请求:Some(\"[retry] 第 3 次\")/retry=false",
                "progress/流式请求:None/retry=false",
                "progress/流式请求:Some(\"重试中\")/retry=true",
                "stream/exec:hello",
            ]
        );

        // 卸载之后：没人接（帧丢掉，不 panic）
        drop(guard);
        progress("流式请求", None);
        assert_eq!(seen.lock().unwrap().len(), 4);
    }

    /// 样式档从 `u8` 进来：认识的五档照转，别的**报错**（不静默当 plain）。
    #[test]
    fn tab_style_rejects_unknown_numbers() {
        assert_eq!(TabStyle::try_from(0).unwrap(), TabStyle::Plain);
        assert_eq!(TabStyle::try_from(2).unwrap(), TabStyle::Accent);
        assert_eq!(TabStyle::try_from(4).unwrap(), TabStyle::Error);
        assert!(TabStyle::try_from(5).is_err());
    }
}
