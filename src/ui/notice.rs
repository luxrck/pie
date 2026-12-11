//! **叙事出口**（原来叫 `crate::log`）：进度块 / 流式输出 / 重试，以及把它们递给前端的槽位。
//!
//! 只剩**前端才需要**的三档（文本通知 `warn` / 诊断 `debug` 已经交给 `tracing`，见
//! [`crate::notice`]）：
//!
//! | `Kind` | 语义 | TUI | 非 TUI |
//! | --- | --- | --- | --- |
//! | [`Kind::Progress`] | 同一个 `key` 的块就地刷新（重试次数 / 思考计时） | 一个会自我更新的块 | tty 上 `\r\x1b[K` 就地刷一行 |
//! | [`Kind::ProgressDone`] | 这串结束了（成功或放弃） | 撤掉那个块 | 把刚才那一帧换行 |
//! | [`Kind::Stream`] | 工具边跑边吐的正文 | 追加到那条工具行 | **丢掉**（写 stderr 只会刷屏） |
//!
//! 为什么不让 `tracing` 一并承担：这三档不是“一条日志”——一个是可以被**撤销**的块，
//! 一个是**增量**（同一行的续写）。文案、去重、就地刷新都是前端的事，而 `tracing` 天然是
//! “一行一条、不可撤销”。
//!
//! 分发规则（[`emit`]）：装了 sink（= TUI）就都交给它；没装才落到 [`stderr`]。

use std::sync::{Mutex, MutexGuard, OnceLock};

/// 叙事消息的类别（决定前端怎么摆）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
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
    pub kind: Kind,
    pub key: String,
    pub text: String,
    /// `Kind::Progress` 且是**退避重试**时带上（见 [`retry`]）：TUI 侧不把它放进消息流，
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
type Sink = Box<dyn Fn(Notice) -> bool + Send>;

fn slot() -> &'static Mutex<Option<Sink>> {
    static SLOT: OnceLock<Mutex<Option<Sink>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

pub(super) fn slot_lock() -> MutexGuard<'static, Option<Sink>> {
    // 锁里只有一次 channel send，不会 panic；真被毒化了也别让告警把进程带崩
    slot().lock().unwrap_or_else(|e| e.into_inner())
}

/// 安装出口（TUI 主循环持有）；[`Guard`] drop 时卸载。
pub fn install(sink: impl Fn(Notice) -> bool + Send + 'static) -> Guard {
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
    });
}

/// **一条叙事消息该去哪**（唯一的分发点）：
///
/// 1. `Stream`：只服务 TUI（没 sink 就丢掉）——它**永远**不走 stderr。
/// 2. 有 sink 就交给它；接住了（返回 `true`）就结束。
/// 3. 挂着 `suspend_progress`（有人在画进度）→ 静默，别抢人家那行。
/// 4. 剩下的一律走 [`crate::ui::stderr::write`]。
fn emit(notice: Notice) {
    if notice.kind == Kind::Stream && slot_lock().is_none() {
        return;
    }
    let handled = slot_lock()
        .as_ref()
        .map(|sink| sink(notice.clone()))
        .unwrap_or(false);
    if handled {
        return;
    }
    if crate::ui::progress_suspended() {
        return;
    }
    crate::ui::stderr::write(&notice);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    /// ⚠ 全局只有一个槽位、测试并行跑，所以「装 sink」只在这一个用例里做。
    ///
    /// 槽位是**进程级**的 → 别的用例同时 `progress` 出来的东西也会进这个 sink。所以断言只比较
    /// **本用例自己那几条**（靠 `流式请求` 识别），否则并行跑时随机红。
    #[test]
    fn installed_sink_takes_over_until_dropped() {
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink_seen = seen.clone();
        let guard = install(move |notice| {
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
        let guard = install(|_| false);
        progress("流式请求", Some("[retry] 没人接就写 stderr"));
        drop(guard);
        assert_eq!(ours(&seen.lock().unwrap()).len(), 2);
    }

    fn ours(seen: &[String]) -> Vec<&str> {
        seen.iter()
            .map(String::as_str)
            .filter(|line| line.contains("流式请求"))
            .collect()
    }
}
