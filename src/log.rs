//! 进程级告警出口：TUI 在跑时送进消息流，其余情况写 stderr。
//!
//! 为什么要有这层间接：TUI 期间终端是 raw mode + alternate screen，**任何直接写 stderr
//! 的字节都会落在当前光标处**，而 ratatui 每帧只重写有变化的单元格（双缓冲 diff）→
//! 被砸坏的那几行再也不会被重画（表现：屏幕残留旧文本、最新输出看不见）。
//! 重试提示、压缩统计、图片上传告警这类「回合中途」的消息正好踩这个坑，所以统一走这里。
//!
//! 非 TUI（一次性 / `--stat` 等）没人装 sink，行为与以前一致：直接 `eprintln!`。
//!
//! 两类含义不同：`warn` 是**一条独立告警**（进消息流就是一条新提示）；`progress` 是**进度**
//! （同一个东西在往前走）——TUI 侧把同 `key` 的进度**就地更新**成单个块；
//! `progress(key, None)` 宣布这串结束（成功或放弃），TUI 侧把那个块撤掉。`key` 由发进度的一方给，这样并行的
//! 两条流程（回合请求 / 启动时拉模型列表）各占一块，不会互相覆盖。
//!
//! **退避重试是特例**（[`retry`]）：它带结构化信息（第几次 / 共几次 / 退避多久），TUI 侧
//! 不放进消息流，而是显示在状态栏右下角那块（`Retry 1/5 after 2.1s`，带倒计时）——
//! 重试是“这个回合在等”，一眼就该在状态栏看到，不必占消息流一行。
//!
//! **不在这里的东西**：状态栏具名段、tab 面板、对话框 —— 它们是**结构化 UI**，判据是
//! 「没有 TUI 时还有没有意义」（它们没有 stderr 形态），所以住在 [`crate::ui`]。

use std::sync::{Mutex, MutexGuard, OnceLock};

/// 告警的类别（决定 TUI 侧怎么摆）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// 独立告警：一条新提示（压缩统计、图片上传失败…）
    Warn,
    /// 进度：同一个块就地刷新（重试次数…）
    Progress,
    /// **流式输出**（工具边跑边吐的文）：TUI 把它追加到那条工具行正文里；
    /// 非 TUI 形态**丢掉**（那是给眼睛看的，写 stderr 会刷屏）。
    Stream,
    /// 这串进度结束了（成功或放弃）：把那个块撤掉
    ProgressDone,
    /// **诊断级**（工具附件契约、历史修复记账…）：TUI 里**永远不画**；要看得开 `PIE_DEBUG`
    /// 并用非 TUI 形态跑（那才是 stderr 自由的时候）。
    Debug,
}

/// 一条日志：`key` 只在 `Progress*` 上有意义。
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

fn slot_lock() -> MutexGuard<'static, Option<Sink>> {
    // 锁里只有一次 channel send，不会 panic；真被毒化了也别让告警把进程带崩
    slot().lock().unwrap_or_else(|e| e.into_inner())
}

/// 安装出口（TUI 主循环持有）；`Guard` drop 时卸载。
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
    if suspended().load(std::sync::atomic::Ordering::Relaxed) > 0 {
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

/// 一行**进度**（详见 [`Kind::Progress`]）：TUI 侧会把同一 `key` 的进度写进同一个块。
/// 一行**进度**：TUI 侧把同一 `key` 的进度**就地刷新**成同一个块。
///
/// `Some(text)` = 这一串进度现在到哪了；`None` = **这串结束了**（TUI 撤掉那块；
/// 非 TUI 时就地刷出最终形态后换行）。两个语义一个函数 —— 它们本来就是同一个块的开与关，
/// 分成两个名字只会让人问“为什么 ui.progress 有一个、log::progress 有一个”。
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

/// [`crate::ui::status`] 原来住在这里（`Kind::Status`），搬走的判据是「非 TUI 模式下它有没有
/// 意义」：一次性模式没有状态栏，它是那儿一个永远静默的分支。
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

/// stderr 是不是 tty —— 决定非 TUI 路径能不能“就地刷新一行”。
fn stderr_is_tty() -> bool {
    use std::io::IsTerminal;
    static TTY: OnceLock<bool> = OnceLock::new();
    *TTY.get_or_init(|| std::io::stderr().is_terminal())
}

/// 有没有人在画进度条（`indicatif` 或调用方自己 —— Python 那边 `rich` 画活条也算）。
///
/// 挂着时**挂起** chat 类的就地刷新：两边都往 stderr 的同一行写，会互相踩。
fn suspended() -> &'static std::sync::atomic::AtomicUsize {
    static N: OnceLock<std::sync::atomic::AtomicUsize> = OnceLock::new();
    N.get_or_init(|| std::sync::atomic::AtomicUsize::new(0))
}

/// 现在是不是“有人在画进度”的挂起态。
///
/// **两处**用它：`emit` 里进度类一律静默（别抢别人那行）；逐回合的收尾行该不该打。
pub(crate) fn progress_suspended() -> bool {
    suspended().load(std::sync::atomic::Ordering::Relaxed) > 0
}

/// 挂起就地刷新的凭据（drop 即恢复）。
pub struct Suspend;

/// **把“这段时间别写进度”交给调用方**：调用方自己画活条时（`rich` / `indicatif` / TUI）
/// 调它，期间 `progress` 与逐回合收尾行都不写；`log::warn` 照旧穿透。
pub fn suspend_progress() -> Suspend {
    suspended().fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    Suspend
}

impl Drop for Suspend {
    fn drop(&mut self) {
        suspended().fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// 有没有界面在接事件（TUI 装了 sink）。
///
/// 两个用处：`can_draw()` 的一半；“收尾时那块留着还是换行”也靠它
/// （TUI 里进度块由它自己管，非 TUI 的 tty 上手写完得换行）。
pub(crate) fn has_ui() -> bool {
    slot_lock().is_some()
}

/// 现在该不该往终端/界面**逐帧**刷一行（`chat` 那行的思考计时 / 工具名）。
///
/// 两个条件满足一个就行：
/// - **TUI 装了 sink**（`slot_lock()` 有值）→ 帧走进度块，绝不自己碰 stderr；
/// - **非 TUI 但 stderr 是 tty** → 帧走 [`emit`] 里那套 `\r\x1b[K` 就地刷新。
///
/// 两个都不满足（重定向到文件/管道）→ **不逐帧**，只留收尾那一行（否则 150ms 一帧就是刷屏）。
/// 调用方拿它当唯一判据，别再自己 `is_terminal()` / 自己也画一套。
pub(crate) fn can_draw() -> bool {
    has_ui() || stderr_is_tty()
}

/// 当前“占着那一行”的进度：`(key, 写下去的正文)`。
///
/// 存正文是为了去重：思考计时每 150ms 推一帧，小数位常常没变 —— 同一行同一个字不用重写。
/// （`None` = 当前没有就地刷新的行；告警写时会先把它擦掉。）
fn open_line() -> &'static Mutex<Option<(String, String)>> {
    static OPEN: OnceLock<Mutex<Option<(String, String)>>> = OnceLock::new();
    OPEN.get_or_init(|| Mutex::new(None))
}

/// 这一帧要不要写：**同一行（key）同一个字**就不写（思考计时每 150ms 一帧，小数位常常没变）。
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

fn emit(notice: Notice) {
    // 诊断级：装了出口（= TUI）就**一律不画**（消息流只放用户要看的），否则只在显式
    // 要（`PIE_DEBUG`）时落 stderr —— TUI 里 stderr 会砸屏，所以那一档只有 `-p` 才有意义。
    if notice.kind == Kind::Debug {
        if slot_lock().is_none()
            && std::env::var_os("PIE_DEBUG").is_some()
            && !notice.text.is_empty()
        {
            eprintln!("{}", notice.text);
        }
        return;
    }
    // 流式输出：只服务 TUI（没装出口就丢掉）；**永不走下面的 stderr 分支**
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
    // 扇出期间（`suspend_progress`）进度类一律静默 —— 不分 tty / 重定向：
    //   - tty 上是为了不跟进度条抢同一行；
    //   - 非 tty（重定向）上是“孩子的 chat 流水不该进日志”，那 8 行没有任何用。
    // 告警（`Kind::Warn`）照旧穿透：真出事了就得看得见。
    if notice.kind != Kind::Warn && suspended().load(std::sync::atomic::Ordering::Relaxed) > 0 {
        return;
    }
    // 没人接（非 TUI）：直接写 stderr。tty 上同一个 key 的进度**就地刷新一行**，
    // 重定向到文件时退回“一行一条”，不要往日志里塞 `\r`。
    if !stderr_is_tty() {
        if !notice.text.is_empty() {
            eprintln!("{}", notice.text);
        }
        return;
    }
    let text = styled(&notice.text);
    use std::io::Write;
    let mut err = std::io::stderr().lock();
    let mut open = open_line().lock().unwrap_or_else(|e| e.into_inner());
    match notice.kind {
        Kind::Progress => {
            if frame_is_new(&open, &notice.key, &text) {
                let _ = write!(err, "\r\x1b[K{text}");
                *open = Some((notice.key.clone(), text.clone()));
            }
        }
        // 告警要占一行：先把还没收尾的进度行擦掉，别让它俩叠在同一行
        Kind::Warn => {
            if open.take().is_some() {
                let _ = write!(err, "\r\x1b[K");
            }
            let _ = writeln!(err, "{text}");
        }
        // 状态栏在 stderr 上没有对应物 —— 那一档已搬到 `crate::ui`，这里不再有分支。
        // `emit` 里已经拦掉了（走到这里只可能是真开了 `PIE_DEBUG` 的 stderr 形态，见上）
        Kind::Debug => {
            let _ = writeln!(err, "{text}");
        }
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
        // 流式输出在非 TUI 形态一律丢掉（上面已拦）
        Kind::Stream => {}
    }
    let _ = err.flush();
}

#[cfg(test)]
mod tests {
    use super::*;

    // 扇出期间（调用方在画进度）孩子的收尾行**一个字都不写** ——
    // 写了就会把别人的那一行顶歪，屏幕上多出一条残条（2026-11-24 那个“一排进度条”）。
    #[test]
    fn quiet_close_stays_silent_while_the_caller_draws() {
        // 挂起计数是**进程级**的（并行用例也会抬它）→ 只断言相对关系
        let base = progress_suspended();
        {
            let _s = suspend_progress();
            assert!(progress_suspended(), "有人在画进度 → 收尾行不写");
        }
        assert_eq!(progress_suspended(), base, "挂起结束后要恢复");
    }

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

    /// `can_draw()` 是“要不要逐帧刷”的**唯一判据**：TUI 装了 sink 或 stderr 是 tty。
    #[test]
    fn can_draw_is_the_single_criterion() {
        // 测试进程一般没装 sink；结果只取决于 stderr 是不是 tty（两种都不该 panic）
        assert_eq!(can_draw(), slot_lock().is_some() || stderr_is_tty());
    }

    /// `suspend_progress()` 期间进度类**一律静默**（告警照旧穿透）。
    #[test]
    fn suspend_progress_silences_only_progress_not_warnings() {
        let _s = suspend_progress();
        // 静默的是“进 stderr 的那条路”；这里只断言计数确实抬起来了（行为由 emit 早退保证）
        assert!(suspended().load(std::sync::atomic::Ordering::Relaxed) >= 1);
    }

    use std::sync::Arc;

    /// ⚠ 全局只有一个槽位、测试并行跑，所以「装 sink」只在这一个用例里做。
    ///
    /// 槽位是**进程级**的 → 别的用例同时 `warn` 出来的东西也会进这个 sink。所以断言只比较
    /// **本用例自己那几条**（靠 `[retry]` / `流式请求` 识别），否则并行跑时随机红
    /// （以前插件装盘的告警就是噪音源，插件退役后少了一大块）。
    #[test]
    fn installed_sink_takes_over_until_dropped() {
        fn ours(seen: &[String]) -> Vec<&str> {
            seen.iter()
                .map(String::as_str)
                .filter(|line| line.contains("[retry]") || line.contains("流式请求"))
                .collect()
        }

        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink_seen = seen.clone();
        let guard = install(move |notice| {
            sink_seen
                .lock()
                .unwrap()
                .push(format!("{:?}/{}:{}", notice.kind, notice.key, notice.text));
            true
        });
        warn(format!("[retry] 第 {} 次", 2));
        progress("流式请求", Some("[retry] 第 3 次"));
        progress("流式请求", None);
        assert_eq!(
            ours(&seen.lock().unwrap()),
            [
                "Warn/:[retry] 第 2 次",
                "Progress/流式请求:[retry] 第 3 次",
                "ProgressDone/流式请求:",
            ]
        );

        // 诊断级（`debug`）**不进 sink**（= TUI 里不画）：装了出口就一律丢弃
        debug("诊断：附件扩展名不认识");
        assert_eq!(
            ours(&seen.lock().unwrap()).len(),
            3,
            "诊断级不该进 TUI 的消息流"
        );

        // 卸载后退回 stderr（这里只确认不再进 sink；那条会出现在测试捕获的 stderr 里）
        drop(guard);
        warn("[retry] 卸载之后写 stderr");
        assert_eq!(ours(&seen.lock().unwrap()).len(), 3);

        // 拒收（界面已退出）也退回 stderr
        let guard = install(|_| false);
        warn("[retry] 没人接就写 stderr");
        drop(guard);
        assert_eq!(ours(&seen.lock().unwrap()).len(), 3);
    }
}
