//! pie —— 核心库（agent harness：config / llm / tools / session / context）。
//!
//! TUI、Server 和 CLI 通过本库共享会话与工具。
//!
//! 模块职责（**`pub mod` 就是对外 API 面**；标「内部」的是 `pub(crate) mod`，只给本 crate 用）：
//!   - [`config`]  —— 配置加载/保存 + 分层 system prompt + 全局记忆种子（绑定在用）
//!   - [`llm`]     —— OpenAI 兼容客户端（reqwest + 手写 SSE，无 SDK）+ 重试 + Files API（绑定在用）
//!   - [`tools`]   —— read / edit / writ / bash（结构体即参数：一个工具 = 一个结构体）
//!   - `exec` —— 会话内持久的 IPython（长活子进程，状态挂 `state::State`）；传输层 `repl::host` 与驱动 `driver.py` 在 `src/repl/`；基础能力（不是 cargo feature），`--tools core,exec` 才装。
//!   - [`cli`] —— 会话/图片文件的列表与维护（`pie sessions` / `files list|gc` 的数据源；绑定在用）
//!   - `state`   —— **内部**：会话级状态（工具的长活对象 + 会话自己派生数据；`exec` 的块落盘那一条也住这儿）
//!   - [`session`] —— 会话持久化和恢复
//!   - [`Pie`] —— 模型、工具和单轮执行入口
//!   - [`context`] —— 模型上下文、语义摘要与本地归档
//!   - [`event`] —— 域事件订阅、公开通知与单轮输出帧。
//!   - [`ctx`] —— 工具和扩展共用的会话快照与状态。
//!   - [`op`] —— 工具及扩展通过 [`Ctx::submit`] 提交的宿主操作。
//!   - [`cancel`]  —— 取消信号（TUI 的 Esc；绑定在用 `Cancel`）
//!   - [`notice`]  —— 一行通知/诊断的出口（`tracing`；TUI 期间不碰 stderr）
//!   - `arch`    —— **内部**：平台专场（目前只有 OHOS：`getsockopt` 兜底）
//!
pub use pie_macros::op;
#[doc(hidden)]
pub mod __private {
    pub use {schemars, serde};
}

mod declaration;

#[cfg(target_family = "wasm")]
mod guest;
#[cfg(target_family = "wasm")]
pub use guest::*;
#[cfg(target_family = "wasm")]
pub use pie_macros::export;

pub mod ctx;
#[cfg(not(target_family = "wasm"))]
pub mod op;
#[cfg(not(target_family = "wasm"))]
pub use ctx::Ctx;
#[cfg(not(target_family = "wasm"))]
pub use op::{Op, Receipt};
/// **内部模块**（`pub(crate)`）：平台专场（OHOS 兜底）。
#[cfg(not(target_family = "wasm"))]
pub(crate) mod arch;
#[cfg(not(target_family = "wasm"))]
pub(crate) mod attach;
/// **取消信号**（TUI 的 Esc）：绑定按 `pie::cancel::Cancel` 用、CLI 要 `CANCEL_TEXT` → 公开。
#[cfg(not(target_family = "wasm"))]
pub mod cancel;
#[cfg(not(target_family = "wasm"))]
pub mod cli;
#[doc(hidden)]
#[cfg(not(target_family = "wasm"))]
pub mod commands;
#[cfg(not(target_family = "wasm"))]
pub mod config;
#[cfg(not(target_family = "wasm"))]
pub mod context;
#[cfg(not(target_family = "wasm"))]
pub mod entry;
#[cfg(not(target_family = "wasm"))]
pub mod event;
/// `<数据根>/extensions/` 的加载入口：一个目录，按 artifact 自己声明的 facet 分派。
///
/// **有意公开**：宿主（CLI 只是第一个消费者）要 `pie::extensions::install_tools` 才把
/// `<数据根>/extensions/` 里的 artifact 装进注册表 —— 这是扩展体系对外的装线口子。
#[cfg(not(target_family = "wasm"))]
pub mod extensions;
#[cfg(not(target_family = "wasm"))]
pub(crate) mod inbox;
#[cfg(not(target_family = "wasm"))]
pub(crate) mod judge;
#[cfg(not(target_family = "wasm"))]
pub mod ledger;
#[cfg(not(target_family = "wasm"))]
pub mod llm;
#[cfg(not(target_family = "wasm"))]
pub mod notice;
#[cfg(not(target_family = "wasm"))]
pub(crate) mod pie;
#[cfg(not(target_family = "wasm"))]
pub(crate) mod prompt;
#[cfg(not(target_family = "wasm"))]
pub mod repl;
#[cfg(not(target_family = "wasm"))]
mod sdk;
#[cfg(not(target_family = "wasm"))]
pub mod session;
/// **内部模块**（`pub(crate)`）：会话级状态（工具的长活对象等）。
#[cfg(not(target_family = "wasm"))]
mod state;
#[cfg(not(target_family = "wasm"))]
pub use state::{State, StateMap};
/// 工作区与全局数据目录、内容寻址和文件写入。
#[cfg(not(target_family = "wasm"))]
pub mod storage;
#[cfg(not(target_family = "wasm"))]
pub use config::Config;
#[cfg(not(target_family = "wasm"))]
pub use storage::{Storage, StoreType};
#[cfg(not(target_family = "wasm"))]
pub mod mcp;
/// 锁毒化不当失败：`lock_ok()` / `read_ok()` / `write_ok()`。
#[cfg(not(target_family = "wasm"))]
pub(crate) mod sync;
/// 终端输出 → 给模型看的纯文本（剥 ANSI / 控制字符；**发请求前**才用，历史存原文）。
#[cfg(not(target_family = "wasm"))]
pub mod text;
#[cfg(not(target_family = "wasm"))]
pub mod tools;
/// **内部模块**（`pub(crate)`）：会话目录树（`IDLE_MARKER` 等）；对外经 `tools::task` 再用。
#[cfg(not(target_family = "wasm"))]
pub(crate) mod tree;
#[cfg(not(target_family = "wasm"))]
mod turn;
#[cfg(not(target_family = "wasm"))]
pub use pie::{ModelCatalog, Pie, SystemSync};
#[cfg(not(target_family = "wasm"))]
pub use session::Session;
#[cfg(not(target_family = "wasm"))]
pub use turn::{TurnInput, TurnOutput};
/// **前端通道**：叙事（进度块 / 流式输出 / 重试）+ 结构化消息（tab / 状态段）+ 对话框。
/// 出口由 TUI 装，没装就静默丢弃（叙事退化成 stderr，`ask` 则立刻 `Err`）。
///
/// **有意公开**：这是「怎么给 pie 装一个前端」的公开面（TUI 只是其中一个实现），
/// 库自己一个 UI 依赖都不带。
#[cfg(not(target_family = "wasm"))]
pub mod ui;
/// `.wasm` 扩展执行器（`docs/wasm-extension.md`）。
///
/// 默认**不开**（`Cargo.toml` 的 `wasm` feature）：它把 wasmtime + cranelift 拉进依赖图，
/// 编译时间与体积都明显上涨。等执行器验完（step 4/5）再翻成默认 feature。
#[cfg(all(feature = "wasm", not(target_family = "wasm")))]
pub(crate) mod wasm;

// SDK 常用类型提到 crate 根：`pie::Pie` / `pie::Chat` / `pie::Completion` / `pie::Error` …
// （**扇出/批处理不在核心库**：每个样本拿一个句柄（`fork` / `ephemeral`），并发/续跑/进度
// 都由调用方用 tokio / asyncio 自己写。）
#[cfg(not(target_family = "wasm"))]
pub use attach::{Attach, Host};
#[cfg(not(target_family = "wasm"))]
pub use context::Context;
#[cfg(not(target_family = "wasm"))]
pub use judge::{
    Criterion, CriterionKind, CriterionResult, Evidence, JudgeOptions, Judgement, Rubric,
};
#[cfg(not(target_family = "wasm"))]
pub use llm::{RequestOptions, ResponseFormat};
#[cfg(not(target_family = "wasm"))]
pub use sdk::{
    Brief, Chat, ChatOutcome, Completion, Error, Inherit, IntoTools, Name, Prompt, Round,
};

#[cfg(test)]
#[cfg(not(target_family = "wasm"))]
pub(crate) mod test_trace {
    //! 测试用的**进程级 `tracing` sink**：全量跑时多个用例都要抓事件，而
    //! `set_global_default` 一个进程只能成功一次（第二次静默失败）——谁先跑谁赢、后跑的
    //! 拿到空 buffer（单跑绿、全量红，见 `pie::tests::chat_emits_tracing_events` 与
    //! `crate::notice` 的用例）。所以集中在这里：第一个用例装，之后大家共用一块 buffer，
    //! **各自先 [`capture_clear`] 再断言自己那几行**。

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
}

// Shared implementation details for the workspace frontends.
#[doc(hidden)]
#[cfg(not(target_family = "wasm"))]
pub mod frontend {
    pub use crate::inbox::{Inbox, Source};
    pub use crate::state::State;
    pub use crate::sync::LockExt;
    pub use crate::tools::header::strip_headers;
    #[cfg(feature = "wasm")]
    pub use crate::wasm::KeyInput;
    pub mod tree {
        pub use crate::tree::{Node, Runtime, glob_match, logical_id, resolve, whole};
    }
}

#[cfg(test)]
#[path = "../../../tests/common/env.rs"]
#[cfg(not(target_family = "wasm"))]
mod test_env;

#[cfg(not(target_family = "wasm"))]
pub use tools::{OpDef, OpError, OpResult, Operation, Output, Registry};

#[cfg(not(target_family = "wasm"))]
pub use tools::{Export, Exports, Handler, Registration};

#[cfg(any(target_family = "wasm", feature = "wasm"))]
mod component;
