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
pub mod entry;
pub mod event;
/// `exec` 工具（会话内持久的 Python 解释器）+ 它独占的两块：`exec::host`（长活宿主传输）
/// 与 `driver.py`（嵌进二进制的驱动）。
///
/// **基础能力**（2026-12-09 起）：默认构建就带，不再有 feature 门。运行时缺 Python/IPython 会报错，
/// 不影响编译。
pub mod exec;
/// `<数据根>/extensions/` 的加载入口：一个目录，按 artifact 自己声明的 facet 分派。
pub mod extensions;
pub mod header;
pub mod inbox;
pub mod judge;
pub mod ledger;
pub mod llm;
pub mod notice;
pub mod pie;
pub mod session;
pub mod state;
pub mod tools;
/// **前端通道**：叙事（进度块 / 流式输出 / 重试）+ 结构化消息（tab / 状态段）+ 对话框。
/// 出口由 TUI 装，没装就静默丢弃（叙事退化成 stderr，`ask` 则立刻 `Err`）。
pub mod ui;
/// `.wasm` 扩展执行器（`docs/wasm-extension.md`）。
///
/// 默认**不开**（`Cargo.toml` 的 `wasm` feature）：它把 wasmtime + cranelift 拉进依赖图，
/// 编译时间与体积都明显上涨。等执行器验完（step 4/5）再翻成默认 feature。
#[cfg(feature = "wasm")]
pub mod wasm;

/// 测试用的进程级 `tracing` sink（全局只能装一次，集中在一处）。
#[cfg(test)]
pub(crate) mod test_trace;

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
pub mod tui;
