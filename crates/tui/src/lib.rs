//! TUI：ratatui + crossterm 的交互界面（**参考 codex 的形态**：消息流 + 底部输入区 + 状态栏）。
//!
//! 按 ratatui 的习惯来（每帧 `draw` 只写变化的单元格、内容随流式增量追加、滚动自己算偏移）。
//! 两点与「纯 ratatui 习惯」不同，都是为了复制：
//! **消息流自己折行**（`pane::layout`，而非 `Paragraph::wrap`）→ 知道每个显示行对应源文本的哪一段；
//! **鼠标左键拖动框选、松开即复制**（`App::on_mouse` + `Pane::slice_text`）——鼠标捕获为了滚轮
//! 一直开着，终端自己的选择就不能用了，所以得自己做。
//!
//! 模块划分：
//!   - `app`：状态机 + 事件循环（`select!`：终端事件 / 回合事件 / tick）
//!   - `pane`：消息流面板（用户 / 助手 / 思考耗时 / 工具 / 提示各一条 `Cell`）+ **折行与复制切片**
//!     （`Pane::layout` 增量重排，每块显示行 `Row` 自带 `indent` / `continues`；`Pane::slice_text` 按源文本切选区）
//!   - `markdown`：markdown → `Text`（按单元格缓存，只重解析变化的那条）
//!   - `status`：状态栏（模型、上下文占用、**思考计时**/spinner）与键位提示文案
//!   - `palette`：`/` 命令补全候选表 + 匹配 + 面板渲染
//!   - `files`：`@` 文件路径补全（cwd 索引 + 匹配；索引由 `app` 在后台建）
//!   - `input`：输入框（`ratatui-textarea` + 历史 + 粘贴）
//!   - `theme`：语义色板 / 图标 / spinner 帧
//!   - `clipboard`：`arboard` —— 粘贴（图片 → 位图落本地副本 / 文件引用取原路径，插入路径）
//!     与**写剪贴板**（消息流框选复制）

pub(crate) mod agents;
mod app;
pub mod clipboard;
pub mod commands;
pub mod files;
pub mod input;
pub mod markdown;
#[cfg(target_env = "ohos")]
mod ohos;
pub mod pane;
pub mod popover;
pub mod status;
pub mod tabs;
pub mod theme;
pub(crate) mod trace;

use pie_core::session::Session;

/// 跑 TUI（`pie` 在 TTY 下不带任务时走这里）。
///
/// `max_steps` / `stream` 是 CLI 传下来的**按次**执行旋钮，原样转给每次 `Session::aturn`
/// （见它的文档）；`None` = 默认（不限步数 / 流式）。
///
/// 终端初始化/恢复走 `init_terminal` / `restore_terminal`（一般平台 = ratatui 的
/// `try_init()` / `restore()`，顺带装了 panic hook，崩了也不会把终端留在 raw 模式；
/// OHOS 得自己来，见 `crate::ohos`）；鼠标捕获、**bracketed paste** 与**窗口焦点上报**要自己开，
/// 退出前一定关掉。
///
/// ⚠ bracketed paste 不能省：不开的话终端不会用 `\x1b[200~` 包住粘贴内容，多行粘贴会被拆成
/// 一个个按键（换行 = 回车）→ 粘一段多行文本会在第一行就发出去。
pub async fn run(
    session: Session,
    max_steps: Option<usize>,
    stream: Option<bool>,
) -> std::io::Result<()> {
    // `PIE_STARTUP=1` 时把各阶段耗时写到 `<数据根>/startup.log`（不砸屏：启动阶段已经进了
    // 备用屏，stderr 不能用）。默认零开销。
    let t0 = std::time::Instant::now();
    let watch = std::env::var_os("PIE_STARTUP").is_some();
    let mut marks: Vec<(&'static str, u128)> = Vec::new();
    let mut terminal = init_terminal()?;
    // run 的 future 也可能被宿主直接丢弃，此时不会走到 await 后的清理。
    struct TerminalGuard;
    impl Drop for TerminalGuard {
        fn drop(&mut self) {
            suspend_terminal();
        }
    }
    let guard = TerminalGuard;
    marks.push(("terminal", t0.elapsed().as_millis()));
    enable_modes();

    let (mut app, rx) = app::App::new(session, max_steps, stream);
    marks.push(("app_new", t0.elapsed().as_millis()));
    app.startup = Some((t0, marks, watch));
    let outcome = app.run(&mut terminal, rx).await;

    drop(guard);
    // 退出时的提示（保存失败…）留到终端恢复后再写
    match outcome {
        Ok(warning) => {
            if let Some(warning) = warning {
                eprintln!("{warning}");
            }
            Ok(())
        }
        Err(e) => Err(e),
    }
}

/// 开我们自己的三个终端 mode：鼠标捕获、bracketed paste、窗口焦点上报。
///
/// ⚠ bracketed paste 不能省：不开的话终端不会用 `\x1b[200~` 包住粘贴内容，多行粘贴会被拆成
/// 一个个按键（换行 = 回车）→ 粘一段多行文本会在第一行就发出去。
fn enable_modes() {
    let _ = crossterm::execute!(
        std::io::stdout(),
        crossterm::event::EnableMouseCapture,
        crossterm::event::EnableBracketedPaste,
        // 窗口焦点（`Event::FocusGained/FocusLost`）：目前只用来让输入框光标在失焦时变暗
        crossterm::event::EnableFocusChange
    );
}

/// 把终端**交还**给前台子进程（`!!cmd`）：先关掉我们自己开的三个 mode，再恢复 raw / 备用屏。
///
/// 顺序不能反：`execute!` 是往 stdout 写转义序列，必须在离开备用屏之前写完。
/// 调用方必须同时保证**没有人在读 stdin**（`app` 会在调它之前 drop 掉
/// [`crossterm::event::EventStream`]——crossterm 的读线程会在 poll 期间把按键吃走）。
pub(crate) fn suspend_terminal() {
    let _ = crossterm::execute!(
        std::io::stdout(),
        crossterm::event::DisableMouseCapture,
        crossterm::event::DisableBracketedPaste,
        crossterm::event::DisableFocusChange
    );
    restore_terminal();
}

/// 收回终端：重新开 raw + 备用屏 + 三个 mode。
///
/// 返回**新的** `DefaultTerminal`：旧那个的内部屏幕缓冲已经和现在的终端对不上了，
/// 调用方拿它替换掉（并 `clear()` 一次，强制全量重画）。
pub(crate) fn resume_terminal() -> std::io::Result<ratatui::DefaultTerminal> {
    let terminal = init_terminal()?;
    enable_modes();
    Ok(terminal)
}

/// 初始化终端：raw 模式 + 备用屏 + [`ratatui::DefaultTerminal`]。
///
/// 一般平台就是 `ratatui::try_init()`（不 panic：失败当 `Err` 往上抛，由 `main` 打印）。
#[cfg(not(target_env = "ohos"))]
fn init_terminal() -> std::io::Result<ratatui::DefaultTerminal> {
    ratatui::try_init()
}

#[cfg(not(target_env = "ohos"))]
fn restore_terminal() {
    ratatui::restore();
}

#[cfg(target_env = "ohos")]
fn init_terminal() -> std::io::Result<ratatui::DefaultTerminal> {
    crate::ohos::init()
}

#[cfg(target_env = "ohos")]
fn restore_terminal() {
    crate::ohos::restore();
}

#[cfg(test)]
#[path = "../../../tests/common/env.rs"]
mod test_env;
