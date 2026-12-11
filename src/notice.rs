//! **一行文本的通知 / 诊断**——出口是 `tracing`，不是本模块。
//!
//! 判据：这两档都是“**一行一条、不可撤销、也不存在副作用**”的东西 —— 正是日志的形状。
//! 所以它们只负责把句子发成 `tracing` 事件，**去哪由装 subscriber 的人决定**：
//!
//! | 谁 | 装什么 | 效果 |
//! | --- | --- | --- |
//! | CLI 一次性 / `--stat` | `tracing_subscriber::fmt` → stderr（`main::init_tracing`） | 与以前一样一行一条 |
//! | TUI | 一个只接 `pie::notice` 的 layer → 消息流（`tui::notice`） | 进历史区，绝不碰 stderr |
//! | Python 绑定 | `fmt` → stderr（`bindings/pie-py` 模块初始化） | SDK 用户看得到 `[retry]` / `✓ …` |
//! | 别处（当作库用） | 爱装不装 | 不装就**什么都不输出**（零开销） |
//!
//! 两个 target：
//! - [`TARGET`]（`pie::notice`）：用户能据此做点什么的句子（默认级别 `info`）；
//! - [`DEBUG_TARGET`]（`pie::debug`）：写工具 / 改核心的人才要看的细节（默认**关**，
//!   `PIE_LOG=pie::debug=debug` 才出来）。
//!
//! 为什么要包一层而不是各处直接 `tracing::info!`：85 处调用点的措辞是“一句人话”，
//! 隔夜想换通道（比如落一份 `notice.log`）只改这里；另外 `line` 还带“扇出期间静默”的规则。

/// 用户可见通知的 target（默认级别 `info`）。
pub const TARGET: &str = "pie::notice";

/// 诊断的 target（默认**不输出**，要看得开 `PIE_LOG=pie::debug=debug`）。
pub const DEBUG_TARGET: &str = "pie::debug";

/// 一行**通知**（原 `log::warn`）：用户能据此做点什么的一句话。
///
/// 级别用 `info`：它不是“告警”也不是“错误”，而是过程叙事（压缩统计、接管了子会话、
/// 重试了几次…）。想把它关掉就 `PIE_LOG=pie::notice=warn`。
pub fn warn(msg: impl Into<String>) {
    tracing::info!(target: TARGET, "{}", msg.into());
}

/// 一行**诊断**（原 `log::debug`）：工具附件契约、历史修复记账这类细节。
///
/// 默认不输出（`pie::debug` 这个 target 不在默认 filter 里）—— 以前它在 TUI 下**永远丢失**，
/// 现在 `PIE_LOG=pie::debug=debug` 就能落文件。
pub fn debug(msg: impl Into<String>) {
    tracing::debug!(target: DEBUG_TARGET, "{}", msg.into());
}

/// 拼出 `EnvFilter` 的说明串：**默认那句（通知 info）** + 调用方的 `PIE_LOG`。
///
/// 为什么不能无脑拼：`EnvFilter` 里一个**全局级别**（`info` / `debug` …）与目标级指令混在一起时，
/// 目标那句会被吃掉（实测：`pie::notice=info,info` → 一条都不出）。所以调用方给的是全局级别时
/// 就不加——它本来就盖住了通知。给了具体 target（`pie::spawn=debug`）时则要把通知那句
/// 接在前面，否则用户一开调试，过程叙事就静默了。
pub fn env_filter_spec(spec: Option<&str>) -> String {
    let Some(spec) = spec.map(str::trim).filter(|s| !s.is_empty()) else {
        return format!("{TARGET}=info");
    };
    let global = spec.split(',').map(str::trim).any(|d| {
        matches!(
            d.to_ascii_lowercase().as_str(),
            "trace" | "debug" | "info" | "warn" | "error" | "off"
        )
    });
    if global {
        spec.to_string()
    } else {
        format!("{TARGET}=info,{spec}")
    }
}

/// 打一整行结论（`✓ 3 轮 · 8 steps`），**扇出期间静默**。
///
/// 与 [`warn`] 的唯一区别：调用方自己挂着 `suspend_progress`（在画进度条）时一个字都不写 ——
/// 那时屏幕上那一行归它，我们这一行会把它顶歪（2026-11-24 现场：两三条进度条并排）。
pub(crate) fn line(msg: impl Into<String>) {
    if crate::ui::progress_suspended() {
        return;
    }
    warn(msg);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 共享的进程级 sink（见 [`crate::test_trace`]）：全量跑时别的用例也在打印，所以各自先 clear。
    fn buf() -> std::sync::Arc<std::sync::Mutex<Vec<u8>>> {
        crate::test_trace::capture_clear()
    }

    /// 通知走 `tracing` 的 `pie::notice`，诊断走 `pie::debug` —— 一句话各自落到自己的 target 上。
    #[test]
    fn notices_and_diagnostics_land_on_their_own_targets() {
        let buf = buf();
        warn("[retry] 通知这一行");
        debug("诊断那一行");
        let text = crate::test_trace::text(&buf);
        // 共享 sink 是 `with_target(true)` 的：「谁发的」看得出来
        assert!(text.contains("[retry] 通知这一行"), "{text}");
        assert!(text.contains("pie::notice"), "{text}");
        assert!(text.contains("诊断那一行"), "{text}");
        assert!(text.contains("pie::debug"), "{text}");
    }

    /// `line()` 在挂了 `suspend_progress` 时**一个字都不写**。
    #[test]
    fn line_is_silent_while_the_caller_draws() {
        let buf = buf();
        let s = crate::ui::suspend_progress();
        line("扇出期间的收尾行");
        assert!(
            !crate::test_trace::text(&buf).contains("扇出期间的收尾行"),
            "有人在画进度 → 收尾行不写"
        );
        drop(s);
        line("扇出结束后的收尾行");
        assert!(crate::test_trace::text(&buf).contains("扇出结束后的收尾行"));
    }
}
