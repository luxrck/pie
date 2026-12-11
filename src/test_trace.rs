//! 测试用的**进程级 tracing sink**（`#[cfg(test)]`）。
//!
//! 为什么单独一个模块：`tracing` 的全局 subscriber **一个进程只能装一次**
//! （`set_global_default` 第二次会失败）。以前每个要抓事件的用例自己装，于是谁先跑谁赢、
//! 后跑的用例拿到空 buffer —— 单跑绿、全量红（踩过两次，见 `pie::tests::chat_emits_tracing_events`
//! 与 `crate::notice` 的用例）。现在统一走这里：第一个用例装，之后大家共用一块 buffer，
//! 各自**先 clear 再断言自己的那几行**。

use std::io::Write;
use std::sync::{Arc, Mutex, OnceLock};

/// 拿那块共享 buffer（并在第一次调用时装好 subscriber）。
///
/// ⚠ 用 `set_global_default` 而不是 thread-local 的 `set_default`：别处（`pie::chat` 那个
/// 用例）在没有 subscriber 时已经打过 callsite，interest 会被缓存成 `never`，thread-local
/// 救不回来。
pub(crate) fn capture() -> Arc<Mutex<Vec<u8>>> {
    #[derive(Clone)]
    struct Buf(Arc<Mutex<Vec<u8>>>);
    impl Write for Buf {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    static BUF: OnceLock<Arc<Mutex<Vec<u8>>>> = OnceLock::new();
    let buf = BUF.get_or_init(|| Arc::new(Mutex::new(Vec::new()))).clone();
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        let w = buf.clone();
        let sub = tracing_subscriber::fmt()
            .with_writer(move || Buf(w.clone()))
            .with_ansi(false)
            .with_target(true)
            .with_max_level(tracing::Level::DEBUG) // `pie::chat` 是 debug 级
            .finish();
        let _ = tracing::subscriber::set_global_default(sub);
    });
    buf
}

/// 清空共享 buffer 并返回它（每个用例开头调）。
pub(crate) fn capture_clear() -> Arc<Mutex<Vec<u8>>> {
    let buf = capture();
    buf.lock().unwrap().clear();
    buf
}

/// 把 buffer 读成字符串。
pub(crate) fn text(buf: &Arc<Mutex<Vec<u8>>>) -> String {
    String::from_utf8_lossy(&buf.lock().unwrap()).to_string()
}
