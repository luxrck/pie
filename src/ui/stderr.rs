//! **非 TUI 那一半渲染**：没人装 sink 时，一条叙事消息落到 stderr 上该长什么样。
//!
//! 三件事：
//! - 重定向时**一行一条**（不塞 `\r`）；tty 上同一个 `key` 的进度**就地刷新一行**；
//! - 帧去重（[`frame_is_new`]）：思考计时每 150ms 一帧、小数位常常没变，同一个字不重写；
//! - 上色（[`styled`]）：把 `✓ ✗ ⚠ ↻` 标上色 —— **只在 tty 路径**上做，写文件时一个转义符都不留。
//!
//! TUI 那半边不在这里：它由 sink 自己画（`crate::tui`），核心库只负责把 `Notice` 递过去。

use std::io::{IsTerminal, Write};
use std::sync::{Mutex, OnceLock};

use super::notice::{Kind, Notice};

/// stderr 是不是 tty —— 决定能不能“就地刷新一行”。
pub(super) fn is_tty() -> bool {
    static TTY: OnceLock<bool> = OnceLock::new();
    *TTY.get_or_init(|| std::io::stderr().is_terminal())
}

/// 当前“占着那一行”的进度：`(key, 写下去的正文)`。
///
/// 存正文是为了去重：思考计时每 150ms 推一帧，小数位常常没变 —— 同一行同一个字不用重写。
/// （`None` = 当前没有就地刷新的行；告警写时会先把它擦掉。）
fn open_line() -> &'static Mutex<Option<(String, String)>> {
    static OPEN: OnceLock<Mutex<Option<(String, String)>>> = OnceLock::new();
    OPEN.get_or_init(|| Mutex::new(None))
}

/// 这一帧要不要写：**同一行（key）同一个字**就不写。
///
/// `open` 为 `None`（还没画 / 被告警擦掉了）→ 一律写：擦掉之后即使内容没变也得重新画，
/// 否则那一行就永远消失了。
fn frame_is_new(open: &Option<(String, String)>, key: &str, text: &str) -> bool {
    match open {
        Some((k, t)) => k != key || t != text,
        None => true,
    }
}

/// 给 tty 上的那一行上色：把 `✓ ✗ ⚠ ↻` 标上色。
///
/// 只在 tty 路径上调（重定向到文件时不会塞进 ANSI 转义符）；TUI 走 sink，颜色由它自己管。
fn styled(text: &str) -> String {
    if !text.chars().any(|c| matches!(c, '✓' | '✗' | '⚠' | '↻')) {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len() + 32);
    for c in text.chars() {
        match c {
            '✓' => out.push_str("\x1b[32m✓\x1b[0m"),
            '✗' => out.push_str("\x1b[31m✗\x1b[0m"),
            '⚠' => out.push_str("\x1b[33m⚠\x1b[0m"),
            '↻' => out.push_str("\x1b[33m↻\x1b[0m"),
            _ => out.push(c),
        }
    }
    out
}

/// 把一条叙事消息写到 stderr（`emit` 的最后一步：**没有 sink** 才会走到这儿）。
pub(super) fn write(notice: &Notice) {
    // 重定向到文件/管道：一行一条，绝不塞 `\r`（那是给终端看的）
    if !is_tty() {
        if !notice.text.is_empty() {
            eprintln!("{}", notice.text);
        }
        return;
    }
    let text = styled(&notice.text);
    let mut err = std::io::stderr().lock();
    let mut open = open_line().lock().unwrap_or_else(|e| e.into_inner());
    match notice.kind {
        Kind::Progress => {
            if frame_is_new(&open, &notice.key, &text) {
                let _ = write!(err, "\r\x1b[K{text}");
                *open = Some((notice.key.clone(), text.clone()));
            }
        }
        // 收尾：把刚才那一帧换行定格（`None` 不带文字，所以「带结论收尾」= 先发一帧 `Some`）
        Kind::ProgressDone => {
            if open.as_ref().map(|(k, _)| k.as_str()) == Some(notice.key.as_str()) {
                if notice.text.is_empty() {
                    let _ = writeln!(err);
                } else {
                    let _ = writeln!(err, "\r\x1b[K{text}");
                }
                *open = None;
            }
        }
        // 流式输出在非 TUI 形态一律丢掉（`emit` 里已拦，这里只是穷尽分支）
        Kind::Stream => {}
    }
    let _ = err.flush();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// **同一行同一个字不重写**（思考计时每 150ms 一帧，小数位常常没变）；
    /// 告警把行擦掉（`open = None`）之后，同一帧也**必须**重新画。
    #[test]
    fn identical_frames_are_skipped_but_always_drawn_on_an_empty_line() {
        let a = ("chat-1".to_string(), "Thought for 1.0s".to_string());
        let open = Some(a.clone());
        assert!(
            !frame_is_new(&open, "chat-1", "Thought for 1.0s"),
            "同key同字→不写"
        );
        assert!(
            frame_is_new(&open, "chat-1", "Thought for 1.1s"),
            "字变了→写"
        );
        assert!(
            frame_is_new(&open, "chat-2", "Thought for 1.0s"),
            "换行（key）→写"
        );
        assert!(
            frame_is_new(&None, "chat-1", "Thought for 1.0s"),
            "被告警擦掉之后，同一帧也得重画（否则那行就永远没了）"
        );
    }

    /// 上色只在 tty 路径生效（这里直接测纯函数：没有 ✓✗⚠↻ 的文本一个字都不改）。
    #[test]
    fn styling_leaves_plain_text_alone_and_colours_the_marks() {
        assert_eq!(styled("普通一行"), "普通一行");
        assert_eq!(styled("✓ ok"), "\x1b[32m✓\x1b[0m ok");
        assert!(styled("✗ 坏了").contains("\x1b[31m"));
    }
}
