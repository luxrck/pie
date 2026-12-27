//! 把 `tracing` 里的**通知**（`target = "pie::notice"`）接进 TUI 的消息流。
//!
//! 为什么叫 `trace` 而不是 `notice`：[`pie_core::notice`] 是**发**的那一侧（一行文本 → `tracing`），
//! 这里只是**收**的那一侧（`tracing` → 消息流）。两套并存但方向相反，名字必须分开，否则
//! 读代码时很容易把「发一行告警」和「把告警接进界面」当成一回事。
//! （`pie::notice` 这个 target 仍是同一个 —— 发的那一侧没改名。）
//!
//! 为什么要有这一层：一行文本的通知/诊断已经归 [`pie_core::notice`] → `tracing` 了（那是日志的
//! 形状：一行一条、可过滤、可落盘），而 TUI 期间**绝不能往 stderr 写**——raw mode +
//! alternate screen 下那些字节会落在光标处，而 ratatui 的双缓冲 diff 只重画变化的单元格，
//! 被砸坏的行再也不会被修复。
//!
//! 所以：TUI 装一个**只接 `pie::notice`** 的 subscriber，写出来的每一行直接变成
//! [`UiEvent::Notice`]（消息流里一条 `· …`）。别的一概不接：
//!
//! - `pie::debug`（诊断）在 TUI 里**本来就不显示**（要看得 `PIE_LOG=pie::debug=debug` +
//!   非 TUI 形态跑，或落文件）；
//! - 装的是**全局** subscriber（进程内一份），所以 TUI 起的回合里任何线程发的通知都接得到。

use std::io::Write;

use tokio::sync::mpsc::UnboundedSender;
use tracing::Level;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

use crate::app::UiEvent;

/// 装 subscriber（进程内只能装一次：重复装会失败，**静默放过**）。
///
/// 没有清理动作 —— `tracing` 的全局 subscriber 不支持卸载，而 TUI 一个进程只跑一次。
pub(crate) fn install(tx: UnboundedSender<UiEvent>) -> Option<()> {
    let writer = LineWriter { tx };
    let layer = tracing_subscriber::fmt::layer()
        // 只要正文：目标/级别/时间戳都是给日志文件看的，消息流里只要那句话
        .without_time()
        .with_level(false)
        .with_target(false)
        .with_ansi(false)
        .with_writer(writer);
    // 只接 `pie::notice`（且只要 info 及以上）：诊断（`pie::debug`）在 TUI 里本来就不显示。
    let only_notices = tracing_subscriber::filter::Targets::new()
        .with_target(pie_core::notice::TARGET, Level::INFO);
    tracing_subscriber::registry()
        .with(only_notices)
        .with(layer)
        .try_init()
        .ok()
}

/// `fmt::layer` 写一条就吐一段字节：按行切开送进消息流。
struct LineWriter {
    tx: UnboundedSender<UiEvent>,
}

impl Write for LineWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let text = String::from_utf8_lossy(buf);
        for line in text.lines() {
            let line = line.trim_end();
            if line.is_empty() {
                continue;
            }
            // 频道关了 = TUI 已经退出（`rx` 被 drop）→ **写回 stderr**
            // （收尾阶段那些告警不能静默吞掉；这也正好替代了“卸载出口”那个动作）
            if self.tx.send(UiEvent::Notice(line.to_string())).is_err() {
                eprintln!("{line}");
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for LineWriter {
    type Writer = LineWriter;

    fn make_writer(&'a self) -> Self::Writer {
        LineWriter {
            tx: self.tx.clone(),
        }
    }
}
