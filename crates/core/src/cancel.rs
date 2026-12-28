//! 回合取消信号（TUI 的 `Esc`；`aturn` 的 `cancel` 形参也能外部触发）+ 杀**进程组**的原语。
//!
//! 取消信号本身是一个很薄的东西：`AtomicBool`（随时可问「取消了没」）+ `Notify`（取消时唤醒正在等的人）。
//! 放在模块顶层是因为**三层都要用**：`session`（回合循环）、`llm`（请求 race）、`tools`（shell 杀进程组）；
//! 塞进任何一层都会让另外两层反向依赖它。
//!
//! `kill_group` / 两个信号常量就挨着它放：凡要起子进程的地方（`bash` / `repl`）**都要**
//! 「独立进程组 + 按组杀」，而且都踩过同一个坑（见下）—— 字面量散在各处只会漂。
//!
//! `Clone` 是共享语义（内部 `Arc`），所以能随手发给工具、传给等待点。

#[cfg(windows)]
pub(crate) mod windows;
#[cfg(windows)]
pub use windows::listen_for_interrupt;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::sync::Notify;

/// 取消后写入历史 / 返回给调用方的固定文本。
pub const CANCEL_TEXT: &str = "用户手动终止";

/// 中断（`Ctrl-C` 语义；`repl` 用它保住解释器状态）。
#[cfg(unix)]
pub const SIGINT: i32 = libc::SIGINT;
#[cfg(not(unix))]
pub const SIGINT: i32 = 2;

/// 强杀（保不住状态的那条路）。
#[cfg(unix)]
pub const SIGKILL: i32 = libc::SIGKILL;
#[cfg(not(unix))]
pub const SIGKILL: i32 = 9;

/// Unix 给进程组发信号；Windows 只操作 Pie 创建的命名 Job 和中断事件。
///
/// 为什么必须按组：只杀直接子进程，它启动的孙进程（shell 命令 / 插件起的服务）会变孤儿
/// 并继续持有管道写端 → 等待被卡到子孙自然退出。所以起进程时都 `process_group(0)`，杀时按组。
pub fn kill_group(pid: u32, sig: i32) {
    let _ = signal_group(pid, sig);
}

pub(crate) fn signal_group(pid: u32, sig: i32) -> std::io::Result<()> {
    if pid == 0 {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    #[cfg(unix)]
    if unsafe { libc::killpg(pid as libc::pid_t, sig) } == -1 {
        return Err(std::io::Error::last_os_error());
    }
    #[cfg(windows)]
    windows::signal(pid, sig)?;
    Ok(())
}

#[derive(Clone, Default)]
pub struct Cancel {
    flag: Arc<AtomicBool>,
    notify: Arc<Notify>,
}

impl std::fmt::Debug for Cancel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Cancel(cancelled={})", self.is_cancelled())
    }
}

impl Cancel {
    pub fn new() -> Self {
        Self::default()
    }

    /// 触发取消（幂等；已经取消过就什么都不做）。
    pub fn cancel(&self) {
        self.flag.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    /// 复位成「未取消」——下一个回合开头用。
    ///
    /// `Notify` 不用清：它不存 permit（`notify_waiters` 只唤醒**当时**在等的人），而 `cancelled()`
    /// 每次都先查标志位，所以旧回合遗留的唤醒不会误伤新回合。
    pub fn reset(&self) {
        self.flag.store(false, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }

    /// 等到取消触发（已经取消了就立刻返回）。
    ///
    /// 先创建等待者再读标志，避免检查和订阅之间漏掉 notify_waiters。
    pub async fn cancelled(&self) {
        let notified = self.notify.notified();
        if !self.is_cancelled() {
            notified.await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancelled_returns_immediately_if_already_cancelled() {
        let cancel = Cancel::new();
        assert!(!cancel.is_cancelled());
        cancel.cancel();
        assert!(cancel.is_cancelled());
        // 先 cancel 后 await：不能卡住（notify_waiters 不会补发通知）
        tokio::time::timeout(std::time::Duration::from_millis(200), cancel.cancelled())
            .await
            .expect("已经取消了就该立刻返回");
        cancel.cancel(); // 幂等
    }

    #[tokio::test]
    async fn cancelled_wakes_waiters() {
        let cancel = Cancel::new();
        let waiter = cancel.clone();
        let task = tokio::spawn(async move { waiter.cancelled().await });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!task.is_finished(), "还没取消，应该还在等");
        cancel.cancel();
        tokio::time::timeout(std::time::Duration::from_millis(500), task)
            .await
            .expect("取消后要唤醒")
            .expect("join");
    }
}
