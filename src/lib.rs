//! pie —— 核心库（agent harness：config / llm / tools / session / context）。
//!
//! 这一层是**给外部用的库**（CLI 二进制、Python 绑定都建立在它之上），所以：
//!   - 只放与交互无关的东西；**TUI 不在必选依赖里**（`tui` feature，默认开——CLI 要用）。
//!   - 绑定侧用 `default-features = false` 依赖本库 → 不会把 ratatui / crossterm / arboard 编进来。
//!
//! 模块职责（**`pub mod` 就是对外 API 面**；标「内部」的是 `pub(crate) mod`，只给本 crate 用）：
//!   - [`config`]  —— 配置加载/保存 + 分层 system prompt + 全局记忆种子（绑定在用）
//!   - [`llm`]     —— OpenAI 兼容客户端（reqwest + 手写 SSE，无 SDK）+ 重试 + Files API（绑定在用）
//!   - [`tools`]   —— read / edit / writ / bash（结构体即参数：一个工具 = 一个结构体）
//!   - `exec` —— 会话内持久的 IPython（长活子进程，状态挂 `state::SessionState`）；传输层 `exec::host` 与驱动 `driver.py` 在 `src/exec/`；基础能力（不是 cargo feature），`--tools core,exec` 才装。
//!   - [`cli`] —— 会话/图片文件的列表与维护（`pie sessions` / `files list|gc` 的数据源；绑定在用）
//!   - `state`   —— **内部**：会话级状态（工具的长活对象 + 会话自己派生数据；`exec` 的块落盘那一条也住这儿）
//!   - [`session`] —— 会话 JSONL + resume + **回合循环**（`Session::aturn`，原 loop.rs 已并入）
//!   - [`context`] —— 三级压缩 + 落盘指针 + gc（绑定在用 `CompactMode`）
//!   - [`event`] —— 事件词汇表（`TurnEvent` / `ChunkEvent` / `CompactEvent` / `SessionEvent`）+ 观察信封 `Event`
//!     —— **有意公开**：订阅事件（`EventBus` / `Subscription` / `to_wire`）是从外面观察会话的唯一途径
//!   - `header` —— **内部**：工具结果的头区（`header! { … }` 块 + 空行 + 正文）
//!   - `action`  —— **内部**：扩展「改实例」的动作通道（宿主发意图 → 落到 `Session` 已有的方法上）
//!   - [`cancel`]  —— 取消信号（TUI 的 Esc；绑定在用 `Cancel`）
//!   - [`notice`]  —— 一行通知/诊断的出口（`tracing`；TUI 期间不碰 stderr）
//!   - `arch`    —— **内部**：平台专场（目前只有 OHOS：`getsockopt` 与终端开关的兜底）
//!
//! **收窄过一轮**：`pub mod` 只留**别的 crate 真的按 `pie::<模块>::` 在用**的那些 —— CLI
//! （`src/main.rs`）、Python 绑定（`bindings/pie-py`）。（`tests/` 那三个集成测试只跑二进制，
//! 不代表需要 pub。）其余一律 `pub(crate) mod`：**模块不可见就够了，别再去把里面的
//! `pub fn` 逐个改成 `pub(crate) fn`**（那是一次巨大且没有收益的机械改动）。
//!
//! TUI 与 CLI 参数结构**不属于**对外 API（`pie` 对外就是那个可执行文件）：`tui` 是 `pub(crate)`，
//! 外面只留一个入口 `run_tui`。
//!
//! ⚠ `pub(crate) mod x` 里 `pub` 的东西，外面 `pie::X` 也拿不到；根上的 `pub use` 是**facade**
//! （`pub use 私有模块::PubType;` 合法），所以「收窄模块 + 根上挑着 `pub use`」两件事一起做。

/// **内部模块**（`pub(crate)`）：扩展「改实例」的动作通道。
pub(crate) mod action;
/// **内部模块**（`pub(crate)`）：平台专场（OHOS 兜底）。
pub(crate) mod arch;
pub(crate) mod attach;
/// **取消信号**（TUI 的 Esc）：绑定按 `pie::cancel::Cancel` 用、CLI 要 `CANCEL_TEXT` → 公开。
pub mod cancel;
pub mod cli;
pub mod config;
pub mod context;
pub mod entry;
pub mod event;
/// `exec` 工具（会话内持久的 Python 解释器）+ 它独占的两块：`exec::host`（长活宿主传输）
/// 与 `driver.py`（嵌进二进制的驱动）。
///
/// **基础能力**（2026-12-09 起）：默认构建就带，不再有 feature 门。运行时缺 Python/IPython 会报错，
/// 不影响编译。
pub(crate) mod exec;
/// `<数据根>/extensions/` 的加载入口：一个目录，按 artifact 自己声明的 facet 分派。
///
/// **有意公开**：宿主（CLI 只是第一个消费者）要 `pie::extensions::install_tools` 才把
/// `<数据根>/extensions/` 里的 artifact 装进注册表 —— 这是扩展体系对外的装线口子。
pub mod extensions;
/// **内部模块**（`pub(crate)`）：工具结果的头区。
pub(crate) mod header;
pub(crate) mod inbox;
pub(crate) mod judge;
pub mod ledger;
pub mod llm;
pub mod notice;
pub(crate) mod pie;
pub(crate) mod prompt;
pub mod session;
/// **内部模块**（`pub(crate)`）：会话级状态（工具的长活对象等）。
pub(crate) mod state;
/// **内部模块**（`pub(crate)`）：数据根的落盘原语；对外只经 `config::Storage` 暴露。
pub(crate) mod storage;
/// 锁毒化不当失败：`lock_ok()` / `read_ok()` / `write_ok()`。
pub(crate) mod sync;
/// 终端输出 → 给模型看的纯文本（剥 ANSI / 控制字符；**发请求前**才用，历史存原文）。
pub mod text;
pub mod tools;
/// **内部模块**（`pub(crate)`）：会话目录树（`IDLE_MARKER` 等）；对外经 `tools::task` 再用。
pub(crate) mod tree;
/// **前端通道**：叙事（进度块 / 流式输出 / 重试）+ 结构化消息（tab / 状态段）+ 对话框。
/// 出口由 TUI 装，没装就静默丢弃（叙事退化成 stderr，`ask` 则立刻 `Err`）。
///
/// **有意公开**：这是「怎么给 pie 装一个前端」的公开面（TUI 只是其中一个实现），
/// 库自己一个 UI 依赖都不带。
pub mod ui;
/// `.wasm` 扩展执行器（`docs/wasm-extension.md`）。
///
/// 默认**不开**（`Cargo.toml` 的 `wasm` feature）：它把 wasmtime + cranelift 拉进依赖图，
/// 编译时间与体积都明显上涨。等执行器验完（step 4/5）再翻成默认 feature。
#[cfg(feature = "wasm")]
pub(crate) mod wasm;

// SDK 常用类型提到 crate 根：`pie::Pie` / `pie::Chat` / `pie::Completion` / `pie::Error` …
// （**扇出/批处理不在核心库**：每个样本拿一个句柄（`fork` / `ephemeral`），并发/续跑/进度
// 都由调用方用 tokio / asyncio 自己写。）
pub use attach::Attach;
pub use judge::{
    Criterion, CriterionKind, CriterionResult, Evidence, JudgeOptions, Judgement, Rubric,
};
pub use llm::ResponseFormat;
pub use pie::{
    Brief, Chat, ChatOutcome, Completion, Error, Inherit, IntoTools, LlmOptions, Name, Pie, Prompt,
    Round,
};

/// TUI（ratatui + crossterm）。**不进绑定**：`default-features = false` 时整个模块不参与编译，
/// 相关的可选依赖（ratatui / crossterm / ratatui-textarea / tui-markdown / arboard / unicode-width）
/// 也就不会进依赖图。
#[cfg(feature = "tui")]
pub(crate) mod tui;

/// TUI 形态的入口（`src/main.rs` 就调它这一个）。`tui` 模块本身是 `pub(crate)`。
#[cfg(feature = "tui")]
pub use tui::run as run_tui;

#[cfg(test)]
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
