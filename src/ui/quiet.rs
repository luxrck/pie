//! **进程级挂起**（`suspend_progress`）与「要不要逐帧刷」的判据（[`can_draw`]）。
//!
//! 两件事放一起是因为它们回答同一个问题：**这一刻该不该往屏幕上写**。
//! 一个是“别写了，别人在画”（挂起），一个是“没地方画 / 画了也没人看”（去重与降级）。

use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

/// 有没有人在画进度条（调用方自己 —— Python 那边 `rich` 画的活条、TUI 的进度块都算）。
///
/// 挂着时**挂起** chat 类的就地刷新：两边都往 stderr 的同一行写，会互相踩。
fn suspended() -> &'static AtomicUsize {
    static N: OnceLock<AtomicUsize> = OnceLock::new();
    N.get_or_init(|| AtomicUsize::new(0))
}

/// 现在是不是“有人在画进度”的挂起态。
///
/// **两处**用它：`bus::emit` 里进度类一律静默（别抢别人那行）；逐回合的收尾行该不该打。
pub(crate) fn progress_suspended() -> bool {
    suspended().load(Ordering::Relaxed) > 0
}

/// 挂起就地刷新的凭据（drop 即恢复）。
pub struct Suspend;

/// **把“这段时间别写进度”交给调用方**：调用方自己画活条时（`rich` / `indicatif` / TUI）
/// 调它，期间 `progress` 与逐回合收尾行都不写；一行通知（`crate::notice`）照旧穿透。
pub fn suspend_progress() -> Suspend {
    suspended().fetch_add(1, Ordering::Relaxed);
    Suspend
}

impl Drop for Suspend {
    fn drop(&mut self) {
        suspended().fetch_sub(1, Ordering::Relaxed);
    }
}

/// 有没有界面在接事件（TUI 装了 sink）。
///
/// 两个用处：`can_draw()` 的一半；“收尾时那块留着还是换行”也靠它
/// （TUI 里进度块由它自己管，非 TUI 的 tty 上手写完得换行）。
pub(crate) fn has_ui() -> bool {
    super::notice::slot_lock().is_some()
}

/// 现在该不该往终端/界面**逐帧**刷一行（`chat` 那行的思考计时 / 工具名）。
///
/// 两个条件满足一个就行：
/// - **TUI 装了 sink** → 帧走进度块，绝不自己碰 stderr；
/// - **非 TUI 但 stderr 是 tty** → 帧走 `stderr::write` 里那套 `\r\x1b[K` 就地刷新。
///
/// 两个都不满足（重定向到文件/管道）→ **不逐帧**，只留收尾那一行（否则 150ms 一帧就是刷屏）。
/// 调用方拿它当唯一判据，别再自己 `is_terminal()` / 自己也画一套。
pub(crate) fn can_draw() -> bool {
    has_ui() || super::stderr::is_tty()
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

    /// `suspend_progress()` 期间进度类**一律静默**（告警照旧穿透）。
    #[test]
    fn suspend_progress_silences_only_progress_not_warnings() {
        let _s = suspend_progress();
        // 静默的是“进 stderr 的那条路”；这里只断言计数确实抬起来了（行为由 emit 早退保证）
        assert!(suspended().load(Ordering::Relaxed) >= 1);
    }

    /// `can_draw()` 是“要不要逐帧刷”的**唯一判据**：TUI 装了 sink 或 stderr 是 tty。
    #[test]
    fn can_draw_is_the_single_criterion() {
        // 测试进程一般没装 sink；结果只取决于 stderr 是不是 tty（两种都不该 panic）
        assert_eq!(can_draw(), has_ui() || crate::ui::stderr::is_tty());
    }
}
