//! pie —— 核心库（agent harness：config / llm / tools / session / context）。
//!
//! 这一层是**给外部用的库**（CLI 二进制、Python 绑定都建立在它之上），所以：
//!   - 只放与交互无关的东西；**TUI 不在必选依赖里**（`tui` feature，默认开——CLI 要用）。
//!   - 绑定侧用 `default-features = false` 依赖本库 → 不会把 ratatui / crossterm / arboard 编进来。
//!
//! 模块职责：
//!   - [`config`]  —— 配置加载/保存 + 分层 system prompt + 全局记忆种子
//!   - [`llm`]     —— OpenAI 兼容客户端（reqwest + 手写 SSE，无 SDK）+ 重试 + Files API
//!   - [`tools`]   —— read / edit / writ / bash（结构体即参数：一个工具 = 一个结构体）
//!   - [`repl`]    —— `repl`：会话内持久的 IPython（长活子进程，状态挂 `state::SessionState`）
//!                    + 它自己的传输层 `repl::host` 与驱动 `driver.py`（都在 `src/repl/` 下）
//!   - [`cli`] —— 会话/图片文件的列表与维护（`pie sessions` / `files list|gc` 的数据源）
//!   - [`state`]   —— 会话级状态（工具的长活对象 + 会话自己派生数据；`repl_blocks` 落盘那一条也住这儿）
//!   - [`session`] —— 会话 JSONL + resume + **回合循环**（`Session::aturn`，原 loop.rs 已并入）
//!   - [`context`] —— 三级压缩 + 落盘指针 + gc
//!   - [`event`] —— 事件词汇表（`TurnEvent` / `ChunkEvent` / `CompactEvent` / `SessionEvent`）+ 观察信封 `Event`
//!   - [`header`] —— 工具结果的头区（`header! { … }` 块 + 空行 + 正文）
//!   - [`action`]  —— 扩展「改实例」的动作通道（宿主发意图 → 落到 `Session` 已有的方法上）
//!   - [`cancel`]  —— 取消信号（TUI 的 Esc）
//!   - [`log`]     —— 告警出口（TUI 期间不能直接写 stderr）
//!   - [`arch`]    —— 平台专场（目前只有 OHOS：`getsockopt` 与终端开关的兜底）
//!
//! ⚠ 目前是**全 pub**（M0 阶段）：先把模块边界立起来、让 CLI 与绑定都能用，真实 API 面等
//! 绑定稳定后再收紧。TUI 与 CLI 参数结构**不属于**对外 API（`pie` 对外就是那个可执行文件）。

pub mod action;
pub mod arch;
pub mod attach;
pub mod cancel;
pub mod cli;
pub mod config;
pub mod context;
pub mod dedup;
pub mod entry;
pub mod event;
/// `<数据根>/extensions/` 的加载入口：一个目录，按 artifact 自己声明的 facet 分派。
pub mod extensions;
pub mod header;
pub mod inbox;
pub mod judge;
pub mod ledger;
pub mod llm;
pub mod log;
pub mod pie;
/// `repl` 工具（会话内持久的 IPython）+ 它独占的两块：`repl::host`（长活宿主传输）
/// 与 `driver.py`（嵌进二进制的驱动）。
///
/// 默认**不编**（`Cargo.toml` 的 `repl` feature）：它要一个真的 Python/IPython 环境，
/// 而插件退役后这套东西只剩它一个用户。要就 `--features repl`。
#[cfg(feature = "repl")]
pub mod repl;
pub mod session;
pub mod state;
pub mod tools;
/// 扩展的 **UI 通道**：结构化消息（tab / 状态段）+ 需要回执的对话框（`ask`）。
/// 出口由 TUI 装，没装就静默丢弃（`ask` 则立刻 `Err`）。
pub mod ui;
/// `.wasm` 扩展执行器（`docs/wasm-extension.md`）。
///
/// 默认**不开**（`Cargo.toml` 的 `wasm` feature）：它把 wasmtime + cranelift 拉进依赖图，
/// 编译时间与体积都明显上涨。等执行器验完（step 4/5）再翻成默认 feature。
#[cfg(feature = "wasm")]
pub mod wasm;

// SDK 常用类型提到 crate 根：`pie::Pie` / `pie::Llm` / `pie::Completion` / `pie::Error`，
// 以及批处理那套：`pie::Batch` / `pie::Sample` / `pie::Json` / `pie::ok` …
pub use attach::Attach;
pub use dedup::{Deduper, ExactDeduper, Key, MinhashDeduper, SimhashDeduper, Tokenizer};
pub use judge::{
    Criterion, CriterionKind, CriterionResult, Evidence, JudgeOptions, Judgement, Rubric,
};
pub use llm::ResponseFormat;
pub use pie::{
    Batch, Brief, Chat, ChatOutcome, Collected, Completion, Error, ErrorPolicy, Failure, FromBatch,
    Inherit, IntoTools, Iter, Json, LlmOptions, LoadOptions, Meta, Name, Pie, Policy, Progress,
    ProgressBar, ProgressState, Prompt, Round, SPAWN_CONCURRENCY, Sample, SampleStream, Source,
    Stats, Step, iter, ok,
};

/// TUI（ratatui + crossterm）。**不进绑定**：`default-features = false` 时整个模块不参与编译，
/// 相关的可选依赖（ratatui / crossterm / ratatui-textarea / tui-markdown / arboard / unicode-width）
/// 也就不会进依赖图。
#[cfg(feature = "tui")]
pub mod tui;
