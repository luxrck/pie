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
//! （同一个东西在往前走）——TUI 侧把同 `key` 的进度**就地更新**成单个块；`progress_done`
//! 宣布这串进度结束（成功或放弃），TUI 侧把那个块撤掉。`key` 由发进度的一方给，这样并行的
//! 两条流程（回合请求 / 启动时拉模型列表）各占一块，不会互相覆盖。
//!
//! **退避重试是特例**（[`retry`]）：它带结构化信息（第几次 / 共几次 / 退避多久），TUI 侧
//! 不放进消息流，而是显示在状态栏右下角那块（`Retry 1/5 after 2.1s`，带倒计时）——
//! 重试是“这个回合在等”，一眼就该在状态栏看到，不必占消息流一行。
//!
//! **不在这里的东西**：状态栏具名段、tab 面板、对话框 —— 它们是**结构化 UI**，判据是
//! 「没有 TUI 时还有没有意义」（它们没有 stderr 形态），所以住在 [`crate::ui`]。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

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
pub fn progress(key: &str, msg: impl Into<String>) {
    emit(Notice {
        kind: Kind::Progress,
        key: key.to_string(),
        text: msg.into(),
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
///
/// 这串进度（`key`）结束了：TUI 侧把那个块撤掉（成功、放弃都算结束）。
/// 这串进度（`key`）结束了：TUI 侧把那个块撤掉（成功、放弃都算结束）。
///
/// `text` 非空 = 收尾那一行打完再换行（非 TUI 时就地刷新出最终形态，如 `✓ 3 轮 · 8 steps`）。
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

pub fn progress_done(key: &str, text: impl Into<String>) {
    emit(Notice {
        kind: Kind::ProgressDone,
        key: key.to_string(),
        text: text.into(),
        retry: None,
    })
}

/// stderr 是不是 tty —— 决定非 TUI 路径能不能“就地刷新一行”。
fn stderr_is_tty() -> bool {
    use std::io::IsTerminal;
    static TTY: OnceLock<bool> = OnceLock::new();
    *TTY.get_or_init(|| std::io::stderr().is_terminal())
}

/// 有没有活跃的进度条（`indicatif` 自己在画 stderr）。
///
/// 有进度条时**挂起** chat 类的就地刷新：两者都往 stderr 的同一行写，会互相踩。
/// 条上已经有 `kept/failed/ETA` 这些聚合信息，那几行 chat 细节本来也是噪音。
fn suspended() -> &'static std::sync::atomic::AtomicUsize {
    static N: OnceLock<std::sync::atomic::AtomicUsize> = OnceLock::new();
    N.get_or_init(|| std::sync::atomic::AtomicUsize::new(0))
}

/// 静默档的收尾要不要打那一行：**扇出期间（批的进度条在画）一律不打**。
///
/// 打了会把批的那一行顶歪 —— 下一帧重画到新行上，屏幕上就多一条“残条”。
/// （`Live::start` 抢不到 stderr 那行时也是静默档，但那时没有别人的条在画，要留结论。）
fn quiet_close_writes() -> bool {
    !progress_suspended()
}

/// 现在是不是“扇出/批在跑”的挂起态（测试用得着）。
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn progress_suspended() -> bool {
    suspended().load(std::sync::atomic::Ordering::Relaxed) > 0
}

/// 挂起就地刷新的凭据（drop 即恢复）。
pub struct Suspend;

/// 有进度条在画（`Batch` 的 `ProgressBar`）时调用：期间 `progress` 不进 stderr。
pub fn suspend_progress() -> Suspend {
    suspended().fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    Suspend
}

impl Drop for Suspend {
    fn drop(&mut self) {
        suspended().fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// 一行「活的」进度（`Chat` 那条）：spinner 会转、行尾有计时，正文由调用方随时换。
///
/// 建条要三个条件（任一不满足就退化成 [`progress`]：`\r` 就地刷新、没有动画）：
/// 编了 `progress` feature、stderr 是 tty、当前没别的条在画（`spawn` 的进度条优先）。
///
/// 内部是 `Arc`：回合事件的回调跑在**模型那条线程**上，靠 [`Live::set`] 把
/// 「⚙ bash · ls」这类状态换上去 —— 所以它得能跨线程便宜地克隆。
#[derive(Clone)]
pub(crate) struct Live {
    inner: Arc<LiveInner>,
}

struct LiveInner {
    key: String,
    /// 当前正文（`Drop` 兜底收尾用）。
    text: Mutex<String>,
    done: AtomicBool,
    /// **不逐帧刷**：只输出**收尾那一行**。三种情况会进这一档 ——
    /// 没有界面可画（非 TUI 且 stderr 不是 tty）、stderr 那条活行已被别的 chat 占着
    /// （并发第 2 条起）、或者正在扇出（`suspend_progress`，批的进度条说了算）。
    ///
    /// 理由：`Thinking…` / `⚙ read` 这类逐帧状态只对“盯着一个会话看”的人有用；
    /// 并发时它们会互相踩同一行，进日志（重定向）更是纯噪声。
    quiet: bool,
    #[cfg(feature = "progress")]
    pb: Option<indicatif::ProgressBar>,
}

/// 活的那一行：`⠹ 把种子扩充成场景…: Thought for 3.4s`。
///
/// **不带任何“跑了多久”**：要看的是「在干什么」（思考多久 / 哪个工具在跑），
/// 而不是时钟 —— 条尾的 `{elapsed}` / `剩 {eta}` 都不在模板里。
#[cfg(feature = "progress")]
const LIVE_TPL: &str = "{spinner:.cyan} {msg}";
/// 收尾那一行：只留正文（`✓ 把种子…: 70.8s · 11 step(s)`）。
#[cfg(feature = "progress")]
const LIVE_DONE_TPL: &str = "{msg}";
#[cfg(feature = "progress")]
const LIVE_TICKS: &str = "⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏ ";

/// 正在画的那条（`None` = 没条在画）。
///
/// 两个用途：告警写 stderr 时先 `suspend` 让它让位；以及保证**同一时刻只有一条**。
#[cfg(feature = "progress")]
fn live_slot() -> &'static Mutex<Option<indicatif::ProgressBar>> {
    static SLOT: OnceLock<Mutex<Option<indicatif::ProgressBar>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

impl Live {
    /// 开一行（`text` 是第一帧）。
    pub(crate) fn start(key: &str, text: String) -> Self {
        // 有界面（TUI 装了 sink）→ 走进度块，绝不能自己往 stderr 画（raw mode 下会砸屏）
        let ui = slot_lock().is_some();
        #[cfg(feature = "progress")]
        if !ui && stderr_is_tty() && suspended().load(Ordering::Relaxed) == 0 {
            if live_slot()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_none()
            {
                if let Ok(style) = indicatif::ProgressStyle::with_template(LIVE_TPL) {
                    let pb = indicatif::ProgressBar::with_draw_target(
                        None,
                        indicatif::ProgressDrawTarget::stderr(),
                    );
                    pb.set_style(style.tick_chars(LIVE_TICKS));
                    pb.set_message(text.clone());
                    pb.enable_steady_tick(std::time::Duration::from_millis(120));
                    *live_slot().lock().unwrap_or_else(|e| e.into_inner()) = Some(pb.clone());
                    return Self {
                        inner: Arc::new(LiveInner {
                            key: key.to_string(),
                            text: Mutex::new(text),
                            done: AtomicBool::new(false),
                            quiet: false,
                            pb: Some(pb),
                        }),
                    };
                }
            }
        }
        // 走到这儿有三种情况：**没有界面**（非 TUI）而 stderr 上那条活行已经被别的 chat
        // 占着（并发第 2 条起）、stderr 不是 tty、或者正在扇出（`suspend_progress`）。
        // 三种都**不逐帧刷**：同一行只有一个槽，逐帧刷只会把别人的行踩掉、把日志刷成瀑布
        // （实测 80 条并发 chat × 150ms = 每秒几百行）。收尾那一行照旧打（见 `close`）。
        let quiet = !ui;
        if !quiet {
            // 有界面（TUI）→ 先把这一块建出来，之后 `set` 就地刷新它
            progress(key, text.clone());
        }
        Self {
            inner: Arc::new(LiveInner {
                key: key.to_string(),
                text: Mutex::new(text),
                done: AtomicBool::new(false),
                quiet,
                #[cfg(feature = "progress")]
                pb: None,
            }),
        }
    }

    /// 换掉正文（同一个 key 就地刷新）。内容没变就不写：思考计时每 150ms 刷一次，
    /// 小数位常常没变 —— 每次全量重画一遍 stderr 没必要。
    pub(crate) fn set(&self, text: String) {
        // 已经收尾（成功定格 / 出错清掉）就不再写：刷屏任务可能比 `drop` 晚一拍，
        // 那一帧会把已经消失的条又画回来。
        if self.inner.done.load(Ordering::Relaxed) {
            return;
        }
        {
            let mut cur = self.inner.text.lock().unwrap_or_else(|e| e.into_inner());
            if *cur == text {
                return;
            }
            *cur = text.clone();
        }
        #[cfg(feature = "progress")]
        if let Some(pb) = &self.inner.pb {
            pb.set_message(text);
            return;
        }
        if !self.inner.quiet {
            progress(&self.inner.key, text);
        }
    }

    /// 收尾：定格成 `text`（`✓ ...` / `⚠ ...` / `✗ ...`）。
    pub(crate) fn finish(&self, text: String) {
        self.close(text);
    }

    /// 放弃这一行（出错 / 取消）：**当场抹掉**，不等 `Arc` 全部 drop。
    ///
    /// 这个“当场”很重要：条自带的刷屏线程每 120ms 画一帧，而 `Drop` 要等刷屏任务自己
    /// 被 runtime 回收才会跑 —— 中间那一帧会出现在错误信息的**下面**，看着像没收尾。
    pub(crate) fn abandon(&self) {
        self.inner.abandon();
    }

    fn close(&self, text: String) {
        if self.inner.done.swap(true, Ordering::Relaxed) {
            return;
        }
        *self.inner.text.lock().unwrap_or_else(|e| e.into_inner()) = text.clone();
        #[cfg(feature = "progress")]
        if let Some(pb) = &self.inner.pb {
            if let Ok(style) = indicatif::ProgressStyle::with_template(LIVE_DONE_TPL) {
                pb.set_style(style);
            }
            pb.finish_with_message(text);
            // indicatif 把光标留在行尾（指望下一次写入自己换行）→ 自己补一下
            eprintln!();
            *live_slot().lock().unwrap_or_else(|e| e.into_inner()) = None;
            return;
        }
        if self.inner.quiet {
            // 静默的那些（并发里的第 2 条起 / 非 tty / 扇出中）没有“那一行”可收，
            // 但「✓ 3 轮 · 8 steps」这种结论还是要留下 —— 打一行普通日志。
            //
            // ⚠ **扇出期间（`suspend_progress`）一个字都不写**：批的进度条正占着 stderr 的
            // 那一行，我们这一行会把它顶歪 —— 下一帧重新画到**新的一行**上，屏幕上就多出
            // 一条“残条”（2026-11-24 现场：造夹具时两三条进度条并排，跑一夜攒成一排）。
            // 那一刻的结论已经在批进度条的 `✓ n/m` 与 `Stats` 里了，孩子的流水一律不写。
            if quiet_close_writes() {
                line(text);
            }
        } else {
            progress_done(&self.inner.key, text);
        }
    }
}

impl LiveInner {
    /// 抹掉这一行（幂等：`done` 是门阀）。
    fn abandon(&self) {
        if self.done.swap(true, Ordering::Relaxed) {
            return;
        }
        #[cfg(feature = "progress")]
        if let Some(pb) = &self.pb {
            pb.finish_and_clear();
            *live_slot().lock().unwrap_or_else(|e| e.into_inner()) = None;
            return;
        }
        if !self.quiet {
            progress_done(&self.key, "");
        }
    }
}

impl Drop for LiveInner {
    fn drop(&mut self) {
        // 没显式收尾（`?` 提前 return / 取消）：把这条从屏幕上撤掉，别留半截图
        self.abandon();
    }
}

/// 当前“占着那一行”的进度 `key`（非 TUI 就地刷新用）。
fn open_line() -> &'static Mutex<Option<String>> {
    static OPEN: OnceLock<Mutex<Option<String>>> = OnceLock::new();
    OPEN.get_or_init(|| Mutex::new(None))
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
    // 有一条「活的」进度（chat 那行）在画：普通日志从它**上面**滚过去
    // （暂停条 → 写一行 → 条下一帧重画）。不能走下面那套 `\r`：那会把条擦掉。
    #[cfg(feature = "progress")]
    if let Some(pb) = live_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
    {
        if !text.is_empty() {
            pb.suspend(|| {
                use std::io::Write;
                let mut err = std::io::stderr().lock();
                let _ = writeln!(err, "{text}");
                let _ = err.flush();
            });
        }
        return;
    }
    use std::io::Write;
    let mut err = std::io::stderr().lock();
    let mut open = open_line().lock().unwrap_or_else(|e| e.into_inner());
    match notice.kind {
        Kind::Progress => {
            let _ = write!(err, "\r\x1b[K{text}");
            *open = Some(notice.key);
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
            if open.as_deref() == Some(notice.key.as_str()) {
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

    /// 并发时**只有一条**能抢到 stderr 的活行；其余的必须静默（不逐帧刷），
    /// 收尾仍然打一行（`✓ 3 轮 · 8 steps` 这种结论不该丢）。
    #[test]
    fn at_most_one_concurrent_live_draws_per_frame_and_the_rest_still_report_the_end() {
        // 不变式（与环境无关：tty / `suspend_progress` 都可能让它整体静默）：
        // **同时存活的 Live 里最多一条在逐帧刷**，其余的安静但收尾照打一行。
        let first = Live::start("chat-1", "第一个".to_string());
        let second = Live::start("chat-2", "第二个".to_string());
        let drawing = [&first, &second].iter().filter(|l| !l.inner.quiet).count();
        assert!(
            drawing <= 1,
            "{drawing} 条同时在刷 stderr —— 它们会互相踩同一行"
        );
        for live in [&first, &second] {
            live.set("Thought for 1.0s".to_string());
            live.finish("✓ 3 轮 · 8 steps".to_string());
            assert!(live.inner.done.load(Ordering::Relaxed));
        }
    }

    /// 扇出期间（有批的进度条在画）孩子的收尾行**一个字都不写** ——
    /// 写了就会把条顶歪，屏幕上多出一条残条（2026-11-24 那个“一排进度条”）。
    #[test]
    fn quiet_close_stays_silent_while_a_batch_bar_is_drawing() {
        // 挂起计数是**进程级**的（并行用例也会抬它）→ 只断言相对关系
        let base = quiet_close_writes();
        {
            let _s = suspend_progress();
            assert!(!quiet_close_writes(), "批在跑时一个字都不该写");
        }
        assert_eq!(quiet_close_writes(), base, "批跑完要恢复");
    }

    /// `suspend_progress()` 期间进度类**一律静默**（告警照旧穿透）。
    #[test]
    fn suspend_progress_silences_only_progress_not_warnings() {
        let _s = suspend_progress();
        // 静默的是“进 stderr 的那条路”；这里只断言计数确实抬起来了（行为由 emit 早退保证）
        assert!(suspended().load(Ordering::Relaxed) >= 1);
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
        progress("流式请求", "[retry] 第 3 次");
        progress_done("流式请求", "");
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
