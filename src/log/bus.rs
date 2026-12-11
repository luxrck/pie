//! **词汇 + 出口**：一条告警长什么样（[`Notice`] / [`Kind`] / [`Retry`]）、往哪投
//! （[`install`] 的 sink 槽位）、以及分发器 [`emit`]。
//!
//! 这里不含任何“怎么画”—— 画在 `stderr`（终端）与 TUI（sink）两边各有一份。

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
    ///
    /// 现在只有 `progress(key, None)` 会产出它，所以 `text` 恒为空：
    /// 「带着一句结论收尾」是先发一帧 `Some(✓ …)` 再发 `None`（两次调用）。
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
    /// `Kind::Progress` 且是**退避重试**时带上（见 [`crate::log::retry`]）：TUI 侧不把它放进
    /// 消息流，而是显示在状态栏右下角（带倒计时）；从 `text` 里抠数字太脆，所以要结构化。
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

/// **一条告警该去哪**（唯一的分发点）：
///
/// 1. `Debug`：装了 sink（= TUI）就一律不画；否则 `PIE_DEBUG` 时落 stderr。
///    理由：消息流只放用户要看的；而 TUI 里 stderr 会砸屏，所以那一档只有非 TUI 才有意义。
/// 2. `Stream`：只服务 TUI（没 sink 就丢掉）——它**永远**不走 stderr。
/// 3. 有 sink 就交给它；接住了（返回 `true`）就结束。
/// 4. 挂着 `suspend_progress`（有人在画进度）→ 除告警外一律静默，别抢人家那行。
/// 5. 剩下的一律走 [`crate::log::stderr::write`]。
pub(super) fn emit(notice: Notice) {
    if notice.kind == Kind::Debug {
        if slot_lock().is_none()
            && std::env::var_os("PIE_DEBUG").is_some()
            && !notice.text.is_empty()
        {
            eprintln!("{}", notice.text);
        }
        return;
    }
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
    if notice.kind != Kind::Warn && crate::log::quiet::progress_suspended() {
        return;
    }
    crate::log::stderr::write(&notice);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log::{debug, progress, warn};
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
