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
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::Duration;

// ================================================================ 一、结构化消息

/// 一行的样式档：0 plain / 1 dim / 2 accent / 3 warn / 4 error。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabLine {
    pub text: String,
    pub style: u8,
}

/// 一个可选项（`select` 的一行、`confirm` 的两个按钮）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AskOption {
    /// 回给调用方的标识（不是下标：调用方不用跟数组对齐，将来做模糊过滤也不会错位）。
    pub value: String,
    /// 给人看的短标签。
    pub label: String,
    /// 灰色说明（可省）。
    pub description: Option<String>,
}

/// 用户的回答。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AskAnswer {
    /// 选了 / 确认了 / 输入了。`confirm` 用 `"true"` / `"false"`。
    Value(String),
    /// 按了 `Esc`、界面没了、或者这个前端根本没有 UI。理由在 `String` 里。
    Cancelled(String),
}

/// 一次「问用户」的**内容**（纯数据，可以 clone 可以比较）。
///
/// 不掺任何 wasm 概念：将来 RPC 前端拿到的也是这一份。回执通道在 [`UiMsg::Ask`] 那侧。
pub struct Ask {
    /// 谁在问（扩展名）：显示在标题上，让用户知道是哪个东西在弹窗。
    pub owner: String,
    /// 顶上一句话（accent 色）。
    pub prompt: String,
    /// 灰色详情（`confirm` 的 `message`、`input` 的 `placeholder`）。
    pub detail: Option<String>,
    /// 选项；**空 = 文本输入**（`input`）。
    pub options: Vec<AskOption>,
    /// `true` = 输入时回显成 `*`（**只影响显示**，值照常交给调用方）。
    pub secret: bool,
}

/// 扩展发过来的一条 UI 消息。`key` 一律是 [`key`] 拼出来的 `"<扩展名>:<自己的 id>"`。
///
/// 没有 `Clone` / `PartialEq`：`Ask` 里握着一条 `Sender`，那是**一次性的**。
pub enum UiMsg {
    /// 打开（或更新 label）一个 tab。
    TabOpen { key: String, label: String },
    /// 整份替换一个 tab 的内容。
    TabPush { key: String, lines: Vec<TabLine> },
    /// 切到那个 tab（可选；不调就等用户自己 `/tab`）。
    TabFocus { key: String },
    /// 关掉那个 tab。
    TabClose { key: String },
    /// 状态栏的具名段：空 `text` = 摘掉那一段（见 [`status`]）。
    Status { key: String, text: String },
    /// 问用户一个问题：前端显示出来后，用户答完，答案从 `reply` 回给 [`ask`]。
    Ask { ask: Ask, reply: Sender<AskAnswer> },
}

/// 组合键：`owner`（扩展名）加命名空间，两个扩展用同一个 `id` 也不会互相盖。
/// 扩展 tab 的 key：**`<owner>/<id>`**（与 agent id 同形 —— 两者都是用 `/` 走的路径，
/// 只是首段是“扩展名”还是“会话名”）。`/tab` 解析时先试 agent，再试扩展 tab。
pub fn key(owner: &str, id: &str) -> String {
    format!("{owner}/{id}")
}

type Sink = Box<dyn Fn(UiMsg) -> bool + Send>;

fn slot() -> &'static Mutex<Option<Sink>> {
    static SLOT: OnceLock<Mutex<Option<Sink>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

fn slot_lock() -> MutexGuard<'static, Option<Sink>> {
    slot().lock().unwrap_or_else(|e| e.into_inner())
}

/// 安装出口（TUI 主循环持有）；`Guard` drop 时卸载。
pub fn install(sink: impl Fn(UiMsg) -> bool + Send + 'static) -> Guard {
    *slot_lock() = Some(Box::new(sink));
    Guard
}

/// 卸载出口的凭据（drop 即卸载）。
pub struct Guard;

impl Drop for Guard {
    fn drop(&mut self) {
        *slot_lock() = None;
    }
}

/// 发一条消息。返回 `false` = 没人接（一次性模式 / 界面已经退出）。
///
/// tab 这类 chrome 没人接就丢掉（不往 stderr 刷）；`ask` 要拿它当 `Err` 的依据。
pub fn send(msg: UiMsg) -> bool {
    slot_lock().as_ref().is_some_and(|sink| sink(msg))
}

/// 状态栏的**具名段**：`Some(text)` = 设置 / 覆盖，`None` = 摘掉。
///
/// `key` 由调用方加命名空间（wasm 扩展用 `<扩展名>:<自己的 key>`），这样两个扩展用同一个
/// `key` 也不会互相盖。没装 TUI 出口时**静默丢弃**（一次性模式没有状态栏）。
pub fn status(key: &str, text: Option<String>) {
    send(UiMsg::Status {
        key: key.to_string(),
        text: text.unwrap_or_default(),
    });
}

/// 分片时长：`ask` 每片醒一次查取消。
///
/// **必须分片**：无界阻塞会让 wasm 的 epoch 心跳白白烧掉工具的预算（用户想久一点，
/// 回来第一下就 trap），而且取消信号也穿刺不进来。
const ASK_SLICE: Duration = Duration::from_millis(100);

/// 问用户一个问题，**阻塞**等回答（宿主侧唯一的「反向等」通道）。
///
/// 返回 `Ok(value)`；`Err(理由)` 有三种：没有前端（一次性模式 / 界面已退出）、用户按了
/// `Esc`、会话被取消。三者对所有调用方都是「没问成」，区分只对日志有用。
///
/// ⚠ 调用方在等之前要把「我在等用户」的旗标立起来（`Ctx::awaiting_user`）—— epoch 的
/// deadline 回调靠它判断「这段等待不该计入硬超时」。见 `src/wasm.rs`。
pub fn ask(req: Ask, cancel: Option<&crate::cancel::Cancel>) -> Result<String, String> {
    let (tx, rx) = std::sync::mpsc::channel::<AskAnswer>();
    if !send(UiMsg::Ask {
        ask: req,
        reply: tx,
    }) {
        return Err(NO_UI.to_string());
    }
    loop {
        match rx.recv_timeout(ASK_SLICE) {
            Ok(AskAnswer::Value(value)) => return Ok(value),
            Ok(AskAnswer::Cancelled(reason)) => return Err(reason),
            // 这一段没答案：查一次取消（Esc 之外唯一能穿刺进来的路）。
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if cancel.is_some_and(|c| c.is_cancelled()) {
                    return Err(CANCELLED.to_string());
                }
            }
            // 前端把那条 `Ask` 丢了（App 退出 / 被挤掉）：不会再有答案了。
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                return Err("界面没了".to_string());
            }
        }
    }
}

/// 没有 TUI 时的理由（`-p` / `--mode json` / 单测）。
pub const NO_UI: &str = "这个前端没有 UI";
/// 用户 / 会话取消。
pub const CANCELLED: &str = "cancelled";

// ================================================================ 二、叙事（进度 / 流式 / 重试）

/// 叙事消息的类别（决定前端怎么摆）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeKind {
    /// 进度：同一个块就地刷新（重试次数…）
    Progress,
    /// 这串进度结束了（成功或放弃）：把那个块撤掉
    ProgressDone,
    /// **流式输出**（工具边跑边吐的文）：TUI 把它追加到那条工具行正文里；
    /// 非 TUI 形态**丢掉**（那是给眼睛看的，写 stderr 会刷屏）。
    Stream,
}

/// 一条叙事消息：`key` 只在 `Progress*` 上有意义。
#[derive(Debug, Clone, PartialEq)]
pub struct Notice {
    pub kind: NoticeKind,
    pub key: String,
    pub text: String,
    /// `NoticeKind::Progress` 且是**退避重试**时带上（见 [`retry`]）：TUI 侧不把它放进消息流，
    /// 而是显示在状态栏右下角（带倒计时）；从 `text` 里抠数字太脆，所以要结构化。
    pub retry: Option<Retry>,
}

/// 一次退避重试的结构化信息（TUI 拼成 `Retry 1/5 after 2.1s`）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Retry {
    /// 这是第几次重试（1 起）
    pub attempt: u32,
    /// 最多重试几次（`Config::max_retries`）
    pub total: u32,
    /// 这次退避要等多久（秒）—— 界面拿它当倒计时的起点
    pub delay: f64,
}

/// sink 返回 `false` = 没接住（界面已经退出）→ 退回 stderr。
type NoticeSink = Box<dyn Fn(Notice) -> bool + Send>;

fn notice_slot() -> &'static Mutex<Option<NoticeSink>> {
    static SLOT: OnceLock<Mutex<Option<NoticeSink>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

fn notice_lock() -> MutexGuard<'static, Option<NoticeSink>> {
    // 锁里只有一次 channel send，不会 panic；真被毒化了也别让告警把进程带崩
    notice_slot().lock().unwrap_or_else(|e| e.into_inner())
}

/// 安装**叙事**出口（TUI 主循环持有）；[`NoticeGuard`] drop 时卸载。
pub fn install_notice(sink: impl Fn(Notice) -> bool + Send + 'static) -> NoticeGuard {
    *notice_lock() = Some(Box::new(sink));
    NoticeGuard
}

/// 叙事出口的卸载凭据（drop 即卸载）。
pub struct NoticeGuard;

impl Drop for NoticeGuard {
    fn drop(&mut self) {
        *notice_lock() = None;
    }
}

/// 一行**进度**：TUI 侧把同一 `key` 的进度**就地刷新**成同一个块。
///
/// `Some(text)` = 这一串进度现在到哪了；`None` = **这串结束了**（TUI 撤掉那块；
/// 非 TUI 时把刚才那一帧换行收尾）。两个语义一个函数 —— 它们本来就是同一个块的开与关。
pub fn progress(key: &str, text: Option<&str>) {
    let (kind, text) = match text {
        Some(text) => (NoticeKind::Progress, text.to_string()),
        None => (NoticeKind::ProgressDone, String::new()),
    };
    emit_notice(Notice {
        kind,
        key: key.to_string(),
        text,
        retry: None,
    })
}

/// 一次**退避重试**的进度：与 [`progress`] 同一个出口，但带上了结构化信息（[`Retry`]）。
///
/// TUI 侧据此把它摆到状态栏右下角（转圈那块：`Retry 1/5 after 2.1s`），**不再进消息流**
/// —— 一行一行的 `[retry] …` 既刷屏又把消息流挤开。非 TUI（没装 sink）时与 [`progress`]
/// 一模一样：就地把这行刷在 stderr 上。
pub fn retry(key: &str, info: Retry, msg: impl Into<String>) {
    emit_notice(Notice {
        kind: NoticeKind::Progress,
        key: key.to_string(),
        text: msg.into(),
        retry: Some(info),
    })
}

/// **流式输出**（`exec` 打印的东西 / `bash` 跑到一半的输出）：`key` = 哪个工具（现在就
/// 是工具名）：TUI 把它**追加到那条正在跑的工具行正文**里。非 TUI 形态一律丢掉。
pub fn stream(key: &str, chunk: impl Into<String>) {
    emit_notice(Notice {
        kind: NoticeKind::Stream,
        key: key.to_string(),
        text: chunk.into(),
        retry: None,
    });
}

/// **一条叙事消息该去哪**（唯一的分发点）：**只有装了 sink 的前端会看到**。
///
/// 没装 sink（一次性被调用方当库用 / Python SDK）→ **直接丢掉**：库不替调用方决定
/// “在终端上画一行”——那是前端的事（CLI 在 `main.rs` 里自己装一个 sink 画进度，
/// TUI 在自己的事件循环里画，Python 用户用 `rich` 自己画）。
fn emit_notice(notice: Notice) {
    let handled = notice_lock()
        .as_ref()
        .map(|sink| sink(notice))
        .unwrap_or(false);
    let _ = handled; // 拒收（界面已退出）也一样：没人画就不画
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 出口是**进程级**的（叙事那半同款）→ 几个用例并行会互相抢 sink。
    /// 不串行化的话 `ask_without_a_frontend_fails_fast` 会撞上别人装的 sink（假红，见过）。
    fn serial() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: Mutex<()> = Mutex::new(());
        LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 装了出口就收到；`Guard` 掉了就回到静默丢弃（不 panic，`send` 返回 `false`）。
    #[test]
    fn install_routes_then_uninstalls() {
        let _serial = serial();
        let got = std::sync::Arc::new(Mutex::new(Vec::new()));
        let sink = got.clone();
        let guard = install(move |msg| {
            sink.lock().unwrap_or_else(|e| e.into_inner()).push(msg);
            true
        });

        assert!(send(UiMsg::TabOpen {
            key: key("ext", "board"),
            label: "B".to_string(),
        }));
        assert!(send(UiMsg::TabClose {
            key: key("ext", "board"),
        }));
        {
            let got = got.lock().unwrap();
            assert_eq!(got.len(), 2, "两条都该到");
            assert!(matches!(
                &got[0],
                UiMsg::TabOpen { key, label } if *key == self::key("ext", "board") && label == "B"
            ));
        }

        drop(guard);
        assert!(
            !send(UiMsg::TabClose {
                key: key("ext", "board"),
            }),
            "卸载之后不该再有人接"
        );
        assert_eq!(got.lock().unwrap().len(), 2);
    }

    /// 没人接的时候 `ask` **立刻** `Err`，不能卡住（一次性模式绝不能在等人上挂住）。
    #[test]
    fn ask_without_a_frontend_fails_fast() {
        let _serial = serial();
        let req = Ask {
            owner: "t".into(),
            prompt: "问点什么".into(),
            detail: None,
            options: Vec::new(),
            secret: false,
        };
        let started = std::time::Instant::now();
        let err = ask(req, None).unwrap_err();
        assert_eq!(err, NO_UI);
        assert!(started.elapsed() < ASK_SLICE, "不该等一片");
    }

    /// 前端答了就拿到值；`Cancelled` 变成 `Err`。
    #[test]
    fn ask_returns_the_answer_or_the_reason() {
        let _serial = serial();
        let guard = install(|msg| {
            if let UiMsg::Ask { reply, .. } = msg {
                // 假装用户选了第二项
                let _ = reply.send(AskAnswer::Value("b".to_string()));
            }
            true
        });
        let req = Ask {
            owner: "t".into(),
            prompt: "选一个".into(),
            detail: None,
            options: vec![
                AskOption {
                    value: "a".into(),
                    label: "甲".into(),
                    description: None,
                },
                AskOption {
                    value: "b".into(),
                    label: "乙".into(),
                    description: None,
                },
            ],
            secret: false,
        };
        assert_eq!(ask(req, None).unwrap(), "b");
        drop(guard);

        let guard = install(|msg| {
            if let UiMsg::Ask { reply, .. } = msg {
                let _ = reply.send(AskAnswer::Cancelled(CANCELLED.to_string()));
            }
            true
        });
        let req = Ask {
            owner: "t".into(),
            prompt: "选一个".into(),
            detail: None,
            options: Vec::new(),
            secret: false,
        };
        assert_eq!(ask(req, None).unwrap_err(), CANCELLED);
        drop(guard);
    }

    /// 前端**丢掉**问题（不出声就退出）：`ask` 不能永远等，要 `Err`。
    #[test]
    fn ask_fails_when_the_frontend_drops_the_question() {
        let _serial = serial();
        let guard = install(|msg| {
            drop(msg);
            true
        });
        let req = Ask {
            owner: "t".into(),
            prompt: "问点什么".into(),
            detail: None,
            options: Vec::new(),
            secret: false,
        };
        assert_eq!(ask(req, None).unwrap_err(), "界面没了");
        drop(guard);
    }

    // ---------------------------------------------------------------- 叙事（进度 / 流式 / 重试）

    /// ⚠ 全局只有一个叙事槽位、测试并行跑，所以「装 sink」只在这一个用例里做。
    ///
    /// 槽位是**进程级**的 → 别的用例同时 `progress` 出来的东西也会进这个 sink，所以断言只比较
    /// **本用例自己那几条**（靠 `流式请求` 识别）。
    #[test]
    fn installed_sink_takes_over_until_dropped() {
        let _serial = serial();
        fn ours(seen: &[String]) -> Vec<&str> {
            seen.iter()
                .map(String::as_str)
                .filter(|line| line.contains("流式请求"))
                .collect()
        }
        let seen = std::sync::Arc::new(Mutex::new(Vec::<String>::new()));
        let sink_seen = seen.clone();
        let guard = install_notice(move |notice| {
            sink_seen
                .lock()
                .unwrap()
                .push(format!("{:?}/{}:{}", notice.kind, notice.key, notice.text));
            true
        });
        progress("流式请求", Some("[retry] 第 3 次"));
        progress("流式请求", None);
        assert_eq!(
            ours(&seen.lock().unwrap()),
            [
                "Progress/流式请求:[retry] 第 3 次",
                "ProgressDone/流式请求:",
            ]
        );

        // 卸载后退回 stderr（这里只确认不再进 sink；那条会出现在测试捕获的 stderr 里）
        drop(guard);
        progress("流式请求", None);
        assert_eq!(ours(&seen.lock().unwrap()).len(), 2);

        // 拒收（界面已退出）也退回 stderr
        let guard = install_notice(|_| false);
        progress("流式请求", Some("[retry] 没人接就写 stderr"));
        drop(guard);
        assert_eq!(ours(&seen.lock().unwrap()).len(), 2);
    }
}
