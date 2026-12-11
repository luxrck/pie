//! **前端通道**：凡是“只有界面才看得见”的东西都在这儿。
//!
//! 三个子模块，分界判据是「**没有 TUI 时它还有没有意义**」：
//!
//! | 子模块 | 内容 | 非 TUI 时 |
//! | --- | --- | --- |
//! | 本文件 | **结构化消息**（tab / 状态段）+ 要等回执的 `ask` | 静默丢弃 / 立刻 `Err` |
//! | [`notice`] | **叙事**：进度块 / 流式输出 / 重试（`Kind` / `Notice` / `install`） | tty 上就地刷一行，重定向一行一条 |
//! | `quiet` / `stderr` | 后者的内部实现：挂起计数、`can_draw()`、手写 `\r\x1b[K` 渲染 | — |
//!
//! 而**一行文本的通知/诊断**（`warn` / `debug`）不在这里：那是日志，走 [`crate::notice`] → `tracing`。
//!
//! 一条纪律：**推，不是拉**。TUI 只读自己缓存的行，永不回调 guest 取内容（主循环 66ms
//! 一帧，一次慢回调就是掉帧）。扩展要刷新就再 `tab_push` 一次。
//!
//! 唯一的例外是 `ask` —— 它天生要等，见 [`ask`]。

pub mod notice;
mod quiet;
mod stderr;

pub use notice::{progress, retry, stream};
pub use quiet::{Suspend, suspend_progress};
pub(crate) use quiet::{can_draw, has_ui, progress_suspended};

use std::sync::mpsc::Sender;
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::Duration;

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

#[cfg(test)]
mod tests {
    use super::*;

    /// 出口是**进程级**的（`log` 那边同款）→ 几个用例并行会互相抢 sink。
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
}
