//! 进程级**告警/叙事出口**：TUI 在跑时送进消息流，其余情况写 stderr。
//!
//! 为什么要有这层间接：TUI 期间终端是 raw mode + alternate screen，**任何直接写 stderr
//! 的字节都会落在当前光标处**，而 ratatui 每帧只重写有变化的单元格（双缓冲 diff）→
//! 被砸坏的那几行再也不会被重画（表现：屏幕残留旧文本、最新输出看不见）。
//! 重试提示、压缩统计、图片上传告警这类「回合中途」的消息正好踩这个坑，所以统一走这里。
//!
//! 非 TUI（一次性 / `--stat` / Python SDK）没人装 sink，行为是直接写 stderr。
//!
//! ## 四个文件的分工
//!
//! | 文件 | 是什么 |
//! | --- | --- |
//! | `mod.rs`（本文件） | **入口**：`warn` / `line` / `debug` / `progress` / `retry` / `stream` |
//! | [`bus`] | 词汇与出口：`Kind` / `Notice` / `Retry` / `install` / `emit`（分发） |
//! | [`quiet`] | 进程级挂起：`suspend_progress()` / `progress_suspended()` / `can_draw()` |
//! | [`stderr`] | 非 TUI 那一半**渲染**：`\r\x1b[K` 就地刷新 / 帧去重 / 上色 |
//!
//! 判据一句话：**给了 sink（TUI）就只往消息流投**，没有 sink 才落到终端；
//! 「要不要逐帧刷」只看 [`can_draw`]，别在别处再判断一次 tty。
//!
//! ## 语义（两类，别混）
//!
//! - `warn` / `line`：**一条独立告警**（进消息流就是一条新提示）；
//! - `progress(key, Some(..))`：**进度**——TUI 把同 `key` 的进度**就地刷新**成单个块；
//!   `progress(key, None)` 宣布这串结束（成功或放弃），TUI 把那个块撤掉。`key` 由发进度的一方给，
//!   这样并行的两条流程（回合请求 / 启动时拉模型列表）各占一块，不会互相覆盖。
//!
//! **退避重试是特例**（[`retry`]）：它带结构化信息（第几次 / 共几次 / 退避多久），TUI 侧
//! 不放进消息流，而是显示在状态栏右下角那块（`Retry 1/5 after 2.1s`，带倒计时）。
//!
//! **不在这里的东西**：状态栏具名段、tab 面板、对话框 —— 它们是**结构化 UI**，判据是
//! 「没有 TUI 时还有没有意义」（它们没有 stderr 形态），所以住在 [`crate::ui`]。

mod bus;
mod quiet;
mod stderr;

pub use bus::{Guard, Kind, Notice, Retry, install};
pub use quiet::{Suspend, suspend_progress};
pub(crate) use quiet::{can_draw, has_ui, progress_suspended};

use bus::emit;

/// 一行告警：装了出口就交给它，否则写 stderr。
pub fn warn(msg: impl Into<String>) {
    emit(Notice {
        kind: Kind::Warn,
        key: String::new(),
        text: msg.into(),
        retry: None,
    })
}

/// 打印一整行（不进 TUI 的块、也不占 chat 那行）。
///
/// 用在“一轮之外”的会话流水（`[chat] ✓ 3 轮 · 26 steps`）。
/// **扇出期间（`suspend_progress`）静默**：孩子的流水不该刷屏，而它不是告警，
/// 所以不能像 `warn` 那样穿透挂起。
pub(crate) fn line(text: impl Into<String>) {
    if progress_suspended() {
        return;
    }
    emit(Notice {
        kind: Kind::Warn,
        key: String::new(),
        text: text.into(),
        retry: None,
    })
}

/// 一行**诊断**（详见 [`Kind::Debug`]）：TUI 里不画，`PIE_DEBUG` 且非 TUI 时才打 stderr。
///
/// 判据是「用户能不能据此做点什么」：工具交的附件扩展名不对、历史里修了几条记账 —— 这些只有
/// 写工具/改核心的人要看；真影响用户的（上传失败、上下文超限）仍走 [`warn`]。
pub fn debug(msg: impl Into<String>) {
    emit(Notice {
        kind: Kind::Debug,
        key: String::new(),
        text: msg.into(),
        retry: None,
    })
}

/// 一行**进度**：TUI 侧把同一 `key` 的进度**就地刷新**成同一个块。
///
/// `Some(text)` = 这一串进度现在到哪了；`None` = **这串结束了**（TUI 撤掉那块；
/// 非 TUI 时把刚才那一帧换行收尾）。两个语义一个函数 —— 它们本来就是同一个块的开与关。
pub fn progress(key: &str, text: Option<&str>) {
    let (kind, text) = match text {
        Some(text) => (Kind::Progress, text.to_string()),
        None => (Kind::ProgressDone, String::new()),
    };
    emit(Notice {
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
    emit(Notice {
        kind: Kind::Progress,
        key: key.to_string(),
        text: msg.into(),
        retry: Some(info),
    })
}

/// **流式输出**（`exec` 打印的东西 / `bash` 跑到一半的输出）：`key` = 哪个工具（现在就
/// 是工具名）：TUI 把它**追加到那条正在跑的工具行正文**里。非 TUI 形态一律丢掉。
pub fn stream(key: &str, chunk: impl Into<String>) {
    emit(Notice {
        kind: Kind::Stream,
        key: key.to_string(),
        text: chunk.into(),
        retry: None,
    })
}
