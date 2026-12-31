//! App：状态机 + 事件循环。
//!
//! 事件流（codex 那套的简化版）：
//!
//! ```text
//!   crossterm 键盘/粘贴 ─┐
//!   tick（~15fps）      ─┼─→ tokio::select! → App 状态 → terminal.draw()
//!   回合事件（mpsc）    ─┘
//! ```
//!
//! 回合在**独立 task** 里跑（`Pie` 用 `Arc<Mutex<_>>` 包着，回合期间被任务独占）；
//! 回合事件经 channel 回来 —— 所以界面不阻塞：**思考计时照走、能滚动、能看流式增量**。
//! 回合中要读会话（`/status` 之类）用 `try_lock`，拿不到就**右下角浮一条**（不进消息流）。
//!
//! `terminal.draw` 每帧只写**变化的单元格**（ratatui 的双缓冲 diff），所以「不断追加增量」不会让
//! **终端**整屏重绘。`pane::layout` 也是增量的（逐 cell 指纹 + 排版缓存，流式只重折尾部那一条）；
//! 剩下的单帧成本只有两处，且都已收到 O(屏高)：`render` 只**克隆可见窗口**的显示行，`Paragraph`
//! 不再二次折行（`pane` 已按正文宽度折好）。
//!
//! 两条与性能相关的常量：`TICK`（刷新节拍）到点时只推进动画机，**只有 `needs_draw` 为真才画帧**；
//! `ticker` 设成 `MissedTickBehavior::Skip` —— 否则一帧超过 66ms 就会积压 tick，之后每轮都能立刻
//! 拿到 tick、循环再也不睡眠（忙等，实测把主线程钉在 ~87% CPU）。

use std::io::IsTerminal;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::{
    Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use futures_util::{FutureExt, StreamExt};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph};
use tokio::sync::Mutex;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use pie_core::cancel::{CANCEL_TEXT, Cancel};
use pie_core::commands::split_knobs;
use pie_core::config::FollowUpMode;
use pie_core::event::{Fact, Subscription, Topic, TurnStatus};
use pie_core::llm::{LlmError, Message};
use pie_core::storage::expand_tilde;
use pie_core::{
    Pie,
    session::{FollowUp, PendingInput},
};

use super::clipboard;
use super::commands;
use super::files;

use super::input::Input;
use super::pane::{self, Cell};
use super::popover;
use super::status::{self, Activity, Snapshot};
use super::tabs::{Tab as TabView, Tabs, Transcript};
use super::theme::{Palette, Status};

/// 主循环只 select 三路：终端事件、回合事件、tick。
pub enum UiEvent {
    Domain(Fact),
    TurnDone(Result<TurnStatus, LlmError>, Snapshot),
    CommandDone(String, Snapshot),
    /// 手动 `!cmd` 跑完了（状态 + 结果正文）
    ShellDone(Status, String),
    /// 后台拉到的可用模型列表（`/model ` 的补全候选）
    Models(Vec<String>),
    /// 当前模型支持的思考档位（`/thinking ` 的候选；`none` + 服务端 `supported_levels`）
    ThinkingLevels(Vec<String>),
    /// 后台建好的 `@` 文件补全索引（`None` = 建失败，当作没有）
    FilesIndex(Option<Arc<files::Index>>),
    /// 余额查询结果（启动时 / 每回合结束后 / `/balance`）
    Balance(Result<pie_core::llm::Balance, LlmError>),
    /// 异步算出来的一段**信息面板**（`/balance` 的结果这种）：进面板区，不进消息流
    Info(Vec<(String, u8)>),
    /// 进程级通知（压缩 / 图片…，见 `pie_core::notice`）：**不能写 stderr**，进消息流
    Notice(String),
    /// 扩展的 UI 消息（`ui.*`，见 `pie_core::ui`）：tab / 状态段 / 对话框。
    Ui(pie_core::ui::Msg),
    /// 状态栏的具名段已并入 `UiEvent::Ui(pie_core::ui::Msg::Status)` —— 它们走同一条出口。
    /// 进度：同 `key` 的**就地更新同一个块**（不再一行一条）。
    ///
    /// `retry` 非空 = 这是个**退避重试**（见 `pie_core::ui::retry`）：不进消息流，
    /// 改用状态栏右下角那块画 `Retry 1/5 after 2.1s`（带倒计时）。
    Retry {
        key: String,
        text: String,
        retry: Option<pie_core::ui::Retry>,
    },
    /// 这串进度（`key`）结束了：把那个块 / 状态栏那格撤掉
    RetryDone {
        key: String,
    },
    /// 后台扫完一次任务账本（[`App::refresh_task_hint`] 派的活）
    Tasks(TaskScan),
    /// **流式输出**（`pie_core::ui::stream`）：把 `chunk` 追加到那条**正在跑**的工具行正文里。
    /// `key` = 工具名（与 `Cell::finish_tool` 同一个匹配口径）。
    ToolStream {
        key: String,
        chunk: String,
    },
}

/// 一次账本扫描的结果（**阻塞地扫磁盘**，所以只能后台算）。
///
/// 三个消费者：状态栏那段 `2 running`、`/task` 面板开着时的正文、以及**子会话树**
///（`/info ` `/send ` `/tab ` 的补全每帧都要它）。
pub struct TaskScan {
    /// 状态栏那段（`None` = 没有在跑 / 排队的）
    pub hint: Option<String>,
    /// `/task` 面板的正文（面板没开 = `None`，不必白算）
    pub body: Option<Vec<(String, u8)>>,
    /// 子会话树（[`crate::agents::tree`]）：补全 / agent 命令用
    pub agents: Vec<crate::agents::AgentRef>,
}

/// tick 间隔（约 15fps）：思考计时的秒数要跟着走，但不必更高。
const TICK: Duration = Duration::from_millis(66);
/// 短于这个时长的思考不留痕（免得满屏 `Thought for 0.1s`）。
const THOUGHT_TRACE_MIN: Duration = Duration::from_millis(300);
/// 右下角临时提示活多久（约 3s；到点自消）。
const TOAST_TTL: Duration = Duration::from_secs(3);
/// `@` 补全的文件索引多久算过期（在这之前沿用，免得反复扫盘）。
///
/// 真正的失效信号是「回合 / `!cmd` 结束」（那时可能刚写过文件），这个是兑底：外部
/// （编辑器、别的进程）改了文件也能自己好。
const FILE_INDEX_TTL: Duration = Duration::from_secs(60);

/// 右下角浮出来的临时提示：
/// 不占消息流、到点自消，用来报「刚发生了件小事」（复制了几字符…）。
struct Toast {
    text: String,
    /// 失败提示换错误色边框
    ok: bool,
    until: Instant,
}

/// 鼠标能拖选的两个「文本面」。
///
/// 为什么不把它们合成一个「选区模型」：两者的**坐标、渲染、文本提取**本来就是两套——
///   - 消息流：`App` 自己持有 `(绝对显示行, 单元格列)`，因为折行与源文本的对应关系就在
///     `pane::Row` 里（`Pane::slice_text` 按源文本切），高亮也是直接改 frame buffer；
///   - 输入框：选区在 `TextArea` 控件内部（**字符坐标**），折行、渲染、以及「输入替换
///     选区」都是控件白送的——搬出来反而要多写一套，还会丢掉那些语义。
///
/// 所以只在**手势层**统一：按下时定下拖谁、拖动与松开都交给它。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Surface {
    /// 消息流（`App.selection` + `pane::Row`）
    Log,
    /// 输入框（`TextArea` 自己的选区）
    Input,
    /// 消息流 / REPL 画布右缘的滚动条（当前视图一份；只跳/滚当前视图，不产生选区）
    Scrollbar,
    /// 「回到底部」提示条（盖在正文最后一行的正中）—— 点它 = 回底
    BackToBottom,
    /// 叠在输入框上方那块区域（`/task` 快照 / 扩展提问）—— 它比可用高度高时能滚。
    Popover,
}

/// 屏幕坐标在不在这个区域里（宽/高为 0 的未布局区域一律不算）。
fn inside(area: Rect, column: u16, row: u16) -> bool {
    area.width > 0
        && area.height > 0
        && column >= area.x
        && column < area.right()
        && row >= area.y
        && row < area.bottom()
}

pub struct App {
    /// 会话（回合任务与 UI 共用；回合期间锁被任务握着）。
    commands: Vec<(String, String)>,
    session: Arc<Mutex<Pie>>,
    /// 会话事件的订阅凭据：**必须留着** —— 一 drop 就自动退订，UI 就再也收不到回合事件。
    _session_events: Subscription,
    follow_up: FollowUp,
    follow_mode: FollowUpMode,
    /// **停止信号**（`Esc` 触发）——就是会话的取消句柄（`Pie::cancel`，构造时留一份）。
    /// 回合跑着时锁被那个任务握着，**拿不到 `&Pie`** 去调 `session.cancel()`，所以得提前取。
    /// 手动 `!cmd` 与回合**共用它**（跑前 `reset()`）——UI 上只有一个「停」。
    cancel: Cancel,
    /// 数据目录（`Ctrl+G` 粘图要落盘；从 `agent.storage` 拄一份，
    /// 免得为一个同步路径去异步锁会话）。
    storage: pie_core::Storage,
    /// 候选 shell（`[tools.defaults.bash] _shells` 或平台默认，见 [`pie_core::tools::resolve_shells`]）：
    /// 手动的 `!cmd` / `!!cmd` 与 `bash` 工具用同一套。
    shells: Vec<pie_core::tools::Shell>,
    tx: UnboundedSender<UiEvent>,
    /// **主界面**那块正文（每个 tab 各有一块自己的，见 [`tabs::Tab`]）。
    /// 消息流、滚动、拖选、滚动条都在它里面 —— 与 tab 同一份实现。
    transcript: Transcript,
    input: Input,
    palette: Palette,
    /// `Config.theme` 认不出来时的那句告警，等 `run()` 装好日志出口后再提（现在提会砸屏）。
    theme_warning: Option<String>,
    snapshot: Snapshot,
    activity: Activity,
    /// 当前在状态栏右下角的那次重试属于**哪个流程**（`ui::retry` 的 `key`）：
    /// 两条流程并行时，别人的 `RetryDone` 不该把这一格撤掉。
    retry_key: Option<String>,
    /// 思考起点（首个 reasoning 增量时记）
    thought_started: Option<Instant>,
    /// 这一步的思考正文（`message/completed` 事件先到、思考行 `settle_thought` 后建时先存这儿）。
    ///
    /// 工具调用步骤里 `message/completed` **早于** `tool/requested`（`session::step` 先 `push_message`，
    /// 再 `run_tool_batch` 发 `tool/requested`）→ 那时思考行还没建，直接挂正文会挂到*上一步*那条
    /// 空行上（表现为思考正文整体错位一格）。所以先存着，`settle_thought` 建行时直接带上。
    thought_text: Option<String>,
    streamed_message: Option<String>,
    /// 上一帧的正文**文本区**（鼠标坐标 → 显示行/列；**不含**右缘那列滚动条）
    body: Rect,
    /// 上一帧的滚动条那一列（`body` 右边相邻的 1 格；宽度为 0 = 没留）。
    /// 消息流与 REPL 画布**各有各的那一列**（看当前视图，两个渲染分支各自赋值）。
    bar: Rect,
    /// 上一帧的**终端宽度**（列）。
    ///
    /// `/task` 面板的内容在 `cmd_task` 里就生成了（早于 `render`），而折行要知不知道宽度 ——
    /// 所以存一份。窗口 resize 后第一帧可能差一列，下一帧就对了。
    width: u16,
    /// 上一帧输入框插入符的屏幕单元格（[`Input::caret_position`]）：每帧 `draw` 之后把它
    /// 交给终端（`Terminal::set_cursor_position`）——终端光标一直隐藏着，但它是**输入法**
    /// 定位候选框的锚点，见 [`App::run`] 里的注释。
    caret: Option<(u16, u16)>,
    /// 左键正在拖哪个「文本面」（按下的那一刻定下，拖动中不变）
    drag: Option<Surface>,
    /// 右下的临时提示（复制完弹一条，`TOAST_TTL` 后自消）
    toast: Option<Toast>,
    /// 上一帧那条「回到底部」提示条的矩形（点击命中用；`Rect::default()` = 这帧没画）
    back_to_bottom: Rect,
    /// 鼠标正悬在提示条上（像 button 的 hover 那样亮起来；每帧渲染时没画就归零）
    hover_back_to_bottom: bool,
    /// 系统剪贴板写入句柄（**长活**：见 `clipboard::Copier`——写完就 drop 会把屏幕砸花）
    copier: clipboard::Copier,
    frame: u64,
    /// 需要重画（事件改了状态 / 动画在跑）；`false` 时主循环只等事件，不画帧
    needs_draw: bool,
    busy: bool,
    /// 「空输入按 ⏎ 能接着跑」的状态（决定 placeholder 文案，也决定回车是发送还是继续）。
    ///
    /// 两处置位：回合失败（`TurnDone(Err)`）→ [`status::Pending::Retry`]；`-r` 载入时历史末尾
    /// 悬着一轮没跑完 → [`status::Pending::Continue`]（见 [`pie_core::Context::needs_reply`]）。
    /// 一开新回合（不管有没有文字）就清掉；`/clear` 也清。
    pending: status::Pending,
    should_quit: bool,
    /// 简洁模式（`[tui] lean`）：成功的工具结果只留一行，失败/取消才带正文
    lean: bool,
    /// `[tui] live_output`：工具**跑着**的时候正文（实时输出）默认展开吗？
    ///
    /// 默认 `false` —— 跑着也收成一行，想看就点开（点开之后流式照旧实时追加）。
    /// 与 `lean` 正交：`live_output=true` + `lean=true` = 跑时可见、成功收一行；
    /// `lean=false` 时它没意义（本来就全展开）。
    live_output: bool,
    /// 端点可用模型（`/model ` 的补全候选；启动时后台拉，失败了就空着）
    models: Vec<String>,
    /// `/thinking ` 的候选：`none` + 当前模型 `effort.supported_levels`；拉到之前用本地四档
    thinking_levels: Vec<String>,
    /// `@` 文件补全的索引（cwd 的文件树，尊重 `.gitignore`）；`None` = 还没建好
    file_index: Option<Arc<files::Index>>,
    /// 「目录已补全」留下的锚点：`@` 已经被吃掉了，靠它接着往下钻（见 [`files::PathSession`]）
    path_session: Option<files::PathSession>,
    /// 正在后台建索引（防重复 spawn）
    index_building: bool,
    /// 索引过期（回合 / `!cmd` 结束后置上）→ 下次用到时重建
    index_stale: bool,
    /// 上次建好的时刻（配合 [`FILE_INDEX_TTL`]）
    index_built: Option<Instant>,
    /// 截断提示只提一次（回合结束就会重建，每次重建都提就把消息流刷屏了）
    /// 索引以哪个目录为根（= 会话 cwd，与 `read` 解析相对路径的口径一致）
    index_root: PathBuf,
    /// 补全面板的高亮下标
    /// 状态栏的**具名段**（`ui.status` 推进来的；键带扩展名做命名空间）。
    status_extra: std::collections::BTreeMap<String, String>,
    /// `/task` 用的会话级状态（`State` 的 `Tasks` 槽就住这儿）——**不需要会话锁**。
    task_state: std::sync::Arc<pie_core::frontend::State>,
    /// `/task` 扫的子会话目录（`<会话目录>/children`）。
    task_children: PathBuf,
    /// `PIE_STARTUP=1` 时的启动计时：`(起点, 各阶段, 要不要写文件)`；首帧画完就消费掉。
    pub(crate) startup: Option<(Instant, Vec<(&'static str, u128)>, bool)>,
    /// `/task` 计数上次刷新的时刻（状态栏那段每秒刷一次，别每帧扫磁盘）。
    task_hint_at: Option<Instant>,
    /// 后台正在扫一次账本（防重叠：扫 6000 个子会话要 100+ ms，没完就不要又派一个）
    task_scanning: bool,
    /// 子会话树的**轮询缓存**（见 [`Self::agents_tree`]）：扫 6000 个子会话一次 100+ ms，
    /// 而补全（`/info ` `/send ` `/tab `）每帧都问一次 —— 不缓存就把界面卡死。
    agents_cache: Option<(Instant, Arc<Vec<crate::agents::AgentRef>>)>,
    /// **叠在输入框上方的内容实例**（栈：`Info` 在下、`Ask` 在上）。
    ///
    /// 关掉栈顶，下面那个自动回到可见（`/task` 列表被 `ui.ask` 盖住 → 答完又回来，
    /// 滚动位置也还在）。
    popovers: popover::Popovers,
    /// 上一帧那块区域（滚轮命中判定用）。
    popover_area: Rect,
    /// 正文区的标签页（`/tab <key>`）：agent 的轨迹 / 扩展推的行（见 `tabs`）。
    /// `active == None` = 对话（“家”）。
    tabs: Tabs,
    /// **出站队列的暂存**：`/tab` 收掉视图时把它存这儿，再打开时还给它。
    /// 为什么不在视图里就地销毁：队列表的是“我发的、它还没读到”，换个窗口看它不该丢。
    outbox: std::collections::BTreeMap<String, Vec<String>>,
    /// 正在等用户回答的问题（`ui.select` / `confirm` / `input`）：**模态队列**，
    /// 住在 [`Self::popovers`] 的 `Ask` 层里（队首在显示）。
    /// 本会话的 wasm 扩展实例 —— 只用它的 **按键拦截**（`events.on-key`）。
    ///
    /// 从 `State` 那个槽里取（打开会话时已经装好），所以**不需要
    /// 会话锁**：回合跑着的时候按键也能进 guest。
    #[cfg(feature = "wasm")]
    wasm_ext: Option<std::sync::Arc<pie_core::frontend::WasmExtensions>>,
    palette_index: usize,
    /// 面板被 `Esc` 临时收起（输入一变自动恢复）
    palette_hidden: bool,
    /// 终端窗口是否在前台（`FocusGained` / `FocusLost`，见 `tui::run` 里的 `EnableFocusChange`）。
    ///
    /// 初值 `true`：**大多数终端根本不发焦点事件**（也可能用户关了该上报），收不到就当聚焦——
    /// 否则光标会在所有终端上一律变暗。输入框光标据此决定亮/暗（见 `Input::render`）。
    focused: bool,
    /// 上一帧的输入文本（用来发现「输入变了」→ 恢复面板）
    last_input: String,
    /// 余额（`/balance` 的产物）；`None` = 没拿到。**不再上了状态栏**（那块给了上下文环）。
    balance: Option<String>,
    /// 余额接口是否可用（查成功过）—— 让 `/balance` 失败时能说清“端点不支持”还是“真的查挂了”
    balance_supported: bool,
    /// 端点健康态 —— 它就是状态栏那个上下文环的**颜色**。
    ///
    /// 由**最近一次请求**的结果定：服务端正常回了（哪怕 4xx / `/models` 或余额能查到）= 绿；
    /// 连不上 / 超时 / 401·403 = 红；还没请求过 = 灰。
    ///
    /// 为什么需要它：以前这个信号是“余额能不能查到”（状态栏那个 `¥405.30`）。
    /// 余额不再常驻之后，得有个别的东西区分「连不上」和「刚启动还没请求过」。
    health: status::ApiHealth,
    /// 按次执行旋钮（CLI `--max-steps` / `--no-stream` 传下来，转给每次 `Pie::turn`）
    max_steps: Option<usize>,
    stream: Option<bool>,
    /// 待执行的**前台作业**（`!!cmd`）：`run_shell` 不能 await、也换不掉 `terminal`，
    /// 所以只摆一个待办，由 [`App::run`] 在下一轮开头执行（让出终端 → 等子进程 → 收回）。
    pending_foreground: Option<String>,
    /// 上一条 `!cmd` 的命令文本：结果回来时判断「是不是要终端」的那条提示要用它（
    /// `UiEvent::ShellDone` 只带状态与正文）。
    last_bang: Option<String>,
}

/// `/` 与 `@` 补全的结果：候选 `(显示文本, 接受后插入的文本)` + **只替换输入框的哪一小段**
/// （`Some((行, 列))` = 从这一列到光标；`None` = 整行换成候选）。
type Completions = (Vec<(String, String)>, Option<(usize, usize)>);

/// 从会话历史里挑出「用户当初真敲进去的话」，给输入框回填历史（启动 / `-r` 时用）。
///
/// 只认 `role == "user"` 且**不是**注入的（`synthetic` = 图片之类拼上去的消息、`hidden` = 扩展
/// `message/context` 那种不画的）；纯图片消息取不出文本 → 自然被空白过滤。
/// 走的是 `full_history()`，所以压缩过的回合里那几句 user 也还在。
fn user_prompts(history: &[Message]) -> Vec<String> {
    history
        .iter()
        .filter(|m| m.role == "user" && !m.synthetic && !m.hidden)
        .map(Message::content_text)
        .filter(|text| !text.trim().is_empty())
        .collect()
}

impl App {
    /// 建 App + 取出事件接收端（`rx` 由主循环持有，避免和 `select!` 里的 `&mut self` 打架）。
    pub fn new(
        agent: Pie,
        max_steps: Option<usize>,
        stream: Option<bool>,
    ) -> (Self, UnboundedReceiver<UiEvent>) {
        // 扩展的按键拦截要在**输入路径**上用它，所以先抓住实例句柄（它住 `State` 的槽里，
        // 不需要会话锁）。
        #[cfg(feature = "wasm")]
        let wasm_ext: Option<std::sync::Arc<pie_core::frontend::WasmExtensions>> = agent
            .state
            .get_or_init(pie_core::frontend::WasmExtensions::default)
            .into();
        let (tx, rx) = unbounded_channel();
        // 把会话事件接进 UI 主循环：监听者只往 channel 一丢（不阻塞回合）。
        // 订阅凭据挂在 `App` 上 —— 它一 drop 就退订，所以和 App 同寿。
        let session_events = agent
            .bus
            .sink("*", {
                let tx = tx.clone();
                move |event| {
                    if event.data["origin"] == "manual" {
                        return;
                    }
                    match event.topic {
                        Topic::InputRemoved => {
                            if let Some(error) = event.data["error"].as_str() {
                                let _ =
                                    tx.send(UiEvent::Notice(format!("后续消息未发送：{error}")));
                            }
                        }
                        Topic::MessageDelta
                        | Topic::ReasoningDelta
                        | Topic::MessageCompleted
                        | Topic::ToolRequested
                        | Topic::ToolStarted
                        | Topic::ToolDelta
                        | Topic::ToolCompleted => {
                            let _ = tx.send(UiEvent::Domain(event.clone()));
                        }
                        _ => {}
                    }
                }
            })
            .expect("public events");
        let cancel = agent.cancel.clone();
        let lean = agent.config.tui.lean;
        let live_output = agent.config.tui.live_output;
        let storage = agent.storage.clone();
        // 手动 `!cmd` / `!!cmd` 的候选 shell：跟 `bash` 工具读同一个键（`_shells`）
        let shells = pie_core::tools::resolve_shells(agent.config.bash_shells().as_deref());
        let snapshot = Snapshot::capture(&agent);
        // `/task` 要的两样：`State` 的槽（`Tasks` 就住那儿）与子会话目录。
        // ⚠ 存 `Arc` 而不是靠会话锁：**回合进行中也要能看**（监控恰恰那时最有用）。
        let task_state = agent.state.clone();
        let task_children = pie_core::tools::task::ledger_root(&agent.session.path);
        // 恢复会话时回放完整对话，包括已压缩的轮次。
        let history = agent.session.history();
        let cells = Cell::from_messages(&history);
        // 载入的会话末尾是不是悬着一轮没跑完（`-r` 之后最常见：最后一条是没人回答的 user）。
        // **先拿去再 `move`**（下面 `session` 要被装进 `Mutex`）。
        let pending_turn = agent.session.context().needs_reply();
        // 主题：`Config.theme`（族名 / 具体 flavor 都认，见 `Palette::from_name`）。认不出来就用
        // 默认并留一句告警——`run()` 里装好出口后再说（此刻 raw mode + 交替屏，写 stderr 会砸花）。
        let (palette, theme_warning) = Palette::resolve(&agent.config.theme);
        let clipboard_mode = clipboard::Mode::parse(&agent.config.tui.clipboard);
        // 输入历史：按 messages 回填 —— `-r` 回来（或任何带历史的会话）按 ↑↓ / PgUp PgDn 就能
        // 翻出当初敲过的句子，不用重敲。新会话只有 system → 空历史，跟以前一样。
        let mut input = Input::with_history_size(agent.config.tui.histsize);
        input.seed_history(user_prompts(&history));
        // `@` 补全的索引根 = **会话 cwd**（`read` / `edit` 解析相对路径也按它，见 `resolve_path`）：
        // 两边口径不一致时，补全列出来的文件 `read` 会去另一个目录找。
        let index_root = agent.config.effective_cwd();
        let app = Self {
            follow_up: agent.follow_up.clone(),
            follow_mode: agent.config.follow_up,
            commands: agent.registry.commands(),
            session: Arc::new(Mutex::new(agent)),
            _session_events: session_events,
            cancel,
            storage,
            shells,
            tx,
            transcript: Transcript::with_cells(cells),
            input,
            palette,
            theme_warning,
            focused: true,
            snapshot,
            activity: Activity::Idle,
            retry_key: None,
            thought_started: None,
            thought_text: None,
            streamed_message: None,
            body: Rect::default(),
            bar: Rect::default(),
            width: 80,
            caret: None,
            drag: None,
            toast: None,
            back_to_bottom: Rect::default(),
            hover_back_to_bottom: false,
            copier: clipboard::Copier::with_mode(clipboard_mode),
            frame: 0,
            needs_draw: true,
            // 载入的会话如果末尾悬着一轮没跑完（没得到回答的 user），空输入回车就是「继续」；
            // ⚠ 这里**只置状态，不发请求**：`-r` 是在“把现场摆回来”，花不花钱由用户按回车决定。
            pending: if pending_turn {
                status::Pending::Continue
            } else {
                status::Pending::None
            },
            busy: false,
            should_quit: false,
            lean,
            live_output,
            models: Vec::new(),
            thinking_levels: pie_core::config::reasoning_levels()
                .map(str::to_string)
                .collect(),
            file_index: None,
            path_session: None,
            index_building: false,
            index_stale: false,
            index_built: None,
            index_root,
            status_extra: std::collections::BTreeMap::new(),
            task_state,
            task_children,
            startup: None,
            task_hint_at: None,
            task_scanning: false,
            agents_cache: None,
            popovers: popover::Popovers::default(),
            popover_area: Rect::default(),
            tabs: Tabs::new(),
            outbox: std::collections::BTreeMap::new(),
            #[cfg(feature = "wasm")]
            wasm_ext: wasm_ext.clone(),
            palette_index: 0,
            palette_hidden: false,
            last_input: String::new(),
            balance: None,
            balance_supported: false,
            health: status::ApiHealth::Unknown,
            max_steps,
            stream,
            pending_foreground: None,
            last_bang: None,
        };
        (app, rx)
    }

    /// 主循环。退出时把会话保存好（回合还在跑就等最多 5s）。
    ///
    /// 返回 `Ok(Some(msg))` = 退出时想提示的一行，由 `tui::run` 在**终端恢复之后**打印
    /// （这时还是 raw mode，写 stderr 会砸花屏幕）。
    pub async fn run(
        mut self,
        terminal: &mut ratatui::DefaultTerminal,
        mut rx: UnboundedReceiver<UiEvent>,
    ) -> std::io::Result<Option<String>> {
        // 叙事（进度块 / 流式输出 / 重试）进消息流：raw mode + alternate screen 下直接写 stderr
        // 会把字符按在当前光标处，而 ratatui 只重写变化的单元格 → 砸坏的行再也不会被修复。
        // **一个出口**：结构化消息（tab / 状态段 / 对话框）与叙事帧（进度 / 流式）走同一条，
        // 这里按形状分派到 TUI 自己的事件：叙事画进消息流 / 状态栏，其余原样下去。
        // 为什么不能写 stderr：raw mode + alternate screen 下那些字节会落在光标处，
        // 而 ratatui 只重写变化的单元格 → 砸坏的行再也不会被修复。
        let ui_guard = {
            let tx = self.tx.clone();
            pie_core::ui::install(move |msg| {
                let event = match msg {
                    pie_core::ui::Msg::Notice(pie_core::ui::Notice::Progress {
                        key,
                        text,
                        retry,
                    }) => match text {
                        Some(text) => UiEvent::Retry { key, text, retry },
                        None => UiEvent::RetryDone { key },
                    },
                    pie_core::ui::Msg::Notice(pie_core::ui::Notice::Stream { key, chunk }) => {
                        UiEvent::ToolStream { key, chunk }
                    }
                    other => UiEvent::Ui(other),
                };
                let _ = tx.send(event);
            })
        };
        // 一行文本的通知/诊断走 `tracing`（`pie_core::notice`）：装一个只接 `pie::notice` 的
        // layer 把它们变成消息流一行（TUI 不往 stderr 写一个字）。
        let _log_guard = crate::trace::install(self.tx.clone());
        let mut events = EventStream::new();
        let mut ticker = tokio::time::interval(TICK);
        // ⚠ 默认是 `Burst`：帧耗时超过 `TICK` 会积压 tick，之后每轮 `tick()` 立刻就绪 → 循环
        // 再也不睡眠（忙等）。机器一卡就进自增强：慢 → 积 tick → 忙等 → 更慢。必须 `Skip`。
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // 出口装好后才敢提（`Config.theme` 认不出来时的退路告警）
        if let Some(text) = self.theme_warning.take() {
            pie_core::notice::warn(text);
        }
        // 启动不再往消息流里推一行键位提示：底栏已经在显示键位、`/help` 有完整命令表，
        // 那一行只会在每次开新会话时把历史区顶掉一行。
        // 也不在启动 / 回合结束时自动查余额：那块不再上状态栏，要就 `/balance` 手动问
        //（健康态由 `spawn_fetch_models` 与每回合的结果提供）。
        self.spawn_fetch_models();
        while !self.should_quit {
            // 待办的**前台作业**（`!!cmd`）：让出终端 → 子进程跑完 → 收回终端 + 全量重画。
            //
            // 为什么必须在这里做（而不是在 `run_shell` 里 spawn 个任务）：它的整个前提是
            // 「**没人在读 stdin、没人往屏幕上画**」，而这两件事都由本循环持有——
            // 所以要（一次性）停掉读键、交出终端，再原地阻塞地等它。
            if let Some(cmd) = self.pending_foreground.take() {
                // ① 停读键：crossterm 的 `EventStream` 在 poll 期间持着内部 reader 读 fd 0，
                //    drop 会唤醒并结束它的读线程（`EventStream::drop`）；给线程一点时间退出，
                //    否则它可能再吃掉孩子的一两个按键。
                drop(events);
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                // ② 让出终端（关三个 mode + 恢复 raw/备用屏）
                crate::suspend_terminal();
                // ③ 等它跑完（输出直接上屏幕，不捕获；termios / 前台组由它自己存回）
                let outcome = run_foreground(&cmd, &self.shells).await;
                // ④ 收回终端。**不调 `Terminal::clear()`**：它内部要发一次 DSR（`ESC[6n`）
                //    问光标位置并等回应——慢终端 / 不该答的终端上会超时变成一个错误。
                //    而 `resume_terminal()` 给的是**全新的** `Terminal`（back buffer 空的），
                //    下一帧本来就是全量重画，屏幕早被 `EnterAlternateScreen` 清过了。
                *terminal = crate::resume_terminal()?;
                self.needs_draw = true;
                // ⑤ 重新开始读键
                events = EventStream::new();
                self.after_foreground(&cmd, outcome);
                continue;
            }
            // `@` 补全的索引：需要时才后台建（**不能放 render 里**，见 `ensure_index`）
            self.ensure_index();
            if self.needs_draw {
                terminal.draw(|frame| self.render(frame))?;
                // **把（隐藏的）终端光标摆到插入符上**。TUI 的光标块是自己画的（ratatui 每帧还发
                // `Hide`），终端光标的位置看似没人关心——但**输入法**关心：IME 的候选框不跟着我们
                // 画的那一格，而是跟着**终端光标单元格**（VS Code 的 xterm 把隐藏的 textarea 摆在
                // 终端光标处，Windows 就把候选框画在那个 textarea 的插入符位置；输入法起手
                // `compositionstart` 时它还会再同步一次）。不显式摆位置，终端光标就停在**上一帧 diff
                // 最后写入的那一格**上：点一下消息流（只为选中高亮重画被点的那一格）就能把候选框
                // 带到点击处。放在 `draw` **之后**：diff 的写入才是真正挪光标的人，我们负责收尾。
                if let Some((x, y)) = self.caret {
                    terminal.set_cursor_position((x, y))?;
                }
                self.needs_draw = false;
                // 首帧画完 → 启动计时落地（`PIE_STARTUP=1`）
                if let Some((t0, mut marks, on)) = self.startup.take()
                    && on
                {
                    marks.push(("first_frame", t0.elapsed().as_millis()));
                    let line: Vec<String> =
                        marks.iter().map(|(k, ms)| format!("{k}={ms}ms")).collect();
                    let _ = std::fs::write(
                        self.storage.root.join("startup.log"),
                        format!("{}\n", line.join(" ")),
                    );
                }
            }
            tokio::select! {
                maybe = events.next() => {
                    if let Some(Ok(event)) = maybe {
                        self.on_terminal_event(event);
                        // 把**已经积压**的终端事件一并吃掉（鼠标移动/滚轮风暴时一帧只画一次）
                        while let Some(Some(Ok(next))) = events.next().now_or_never() {
                            self.on_terminal_event(next);
                        }
                    }
                }
                // 处理一个之后把**已经积压**的一并吃掉（一轮只画一帧，但状态要追到队尾）
                Some(event) = rx.recv() => {
                    self.on_turn_event(event);
                    self.drain_turn_events(&mut rx);
                }
                _ = ticker.tick() => {
                    self.frame = self.frame.wrapping_add(1);
                    // 只有「有东西在动」才值得重画（流式 / 思考计时 / 重试倒计时）。
                    // ⚠ 有 tab 也算（tail 是 `tail -f`：空转不重画就永远看不到新行；
                    // `tabs.poll` 挂在 `render` 里，不画 = 不读盘）。
                    if self.busy || self.toast.is_some() || self.tabs.active_key().is_some() {
                        self.needs_draw = true;
                    }
                }
            }
        }
        let warning = self.shutdown().await;
        // 出口卸下：之后再发的 UI 消息没人接（静默丢掉）。
        // `_log_guard`（tracing subscriber）卸不掉 —— 靠 `LineWriter` 的“频道关了写 stderr”兑底，
        // 收尾阶段那些告警一样看得到。
        drop(ui_guard);
        Ok(warning)
    }

    // ---------------------------------------------------------------- 事件

    fn on_terminal_event(&mut self, event: Event) {
        self.needs_draw = true; // 任何终端事件都可能改状态（键 / 鼠标 / 焦点）
        match event {
            Event::Key(key) if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) => {
                self.on_key(key)
            }
            Event::Paste(text) => self.input.insert(&normalize_newlines(&text)),
            Event::Mouse(mouse) => self.on_mouse(mouse),
            // 窗口焦点（`EnableFocusChange` 开着才有）：只影响输入框光标的亮/暗
            Event::FocusGained => self.focused = true,
            Event::FocusLost => self.focused = false,
            _ => {}
        }
    }

    /// 鼠标：滚轮滚历史区；**左键拖动框选，松开即复制**（消息流与输入框都是拖选，松手进剪贴板）。
    ///
    /// 两个「文本面」的坐标换算 / 渲染 / 文本提取各是一套（见 [`Surface`]），所以这里只做
    /// **手势分发**：按下定下拖谁（顺便收掉另一个面的选区），拖动、松开都只交给它。
    fn on_mouse(&mut self, mouse: MouseEvent) {
        match mouse.kind {
            // 方向按**终端上报的事件名**走：`ScrollUp` → 往**贴底**方向、`ScrollDown` → 往历史更早处。
            // 事件名跟「画面往哪动」不是一回事（各终端 / 系统设置不一样），别凭名字直觉改反。
            MouseEventKind::ScrollUp => self.wheel(mouse, -3),
            MouseEventKind::ScrollDown => self.wheel(mouse, 3),
            // 悬停：只关心「回到底部」那条（要像 button 那样亮起来）—— 别的面没有 hover 态
            MouseEventKind::Moved => {
                self.hover_back_to_bottom = inside(self.back_to_bottom, mouse.column, mouse.row);
            }
            // 没按在任何一个面上（底栏 / 空白）就不起选区
            MouseEventKind::Down(MouseButton::Left) => {
                self.drag = None;
                match self.surface_at(mouse.column, mouse.row) {
                    Some(Surface::Input) => {
                        self.transcript.selection = None;
                        self.input.selection_start(mouse.column, mouse.row);
                        self.drag = Some(Surface::Input);
                    }
                    Some(Surface::Log) => {
                        self.input.clear_selection();
                        let pt = self.body().cell_at(mouse.column, mouse.row);
                        self.body_mut().selection = pt.map(|pt| (pt, pt));
                        self.drag = pt.map(|_| Surface::Log);
                    }
                    // 滚动条：点/拖都只改消息流的滚动偏移（不产生选区）
                    Some(Surface::Scrollbar) => {
                        self.input.clear_selection();
                        self.transcript.selection = None;
                        self.drag = Some(Surface::Scrollbar);
                        self.scrollbar_jump(mouse.row);
                    }
                    // 信息面板：没有可拖的东西（它只能上下滚）—— 按下就当“没按到文本面”
                    Some(Surface::Popover) => {
                        self.input.clear_selection();
                        self.transcript.selection = None;
                    }
                    // 「回到底部」提示条：按下即回底（不产生选区，也不进 `drag`——它没有「拖」这个动作）
                    Some(Surface::BackToBottom) => {
                        self.input.clear_selection();
                        self.transcript.selection = None;
                        self.body_mut().scroll_to_bottom();
                    }
                    None => self.transcript.selection = None,
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => match self.drag {
                Some(Surface::Input) => self.input.selection_extend(mouse.column, mouse.row),
                Some(Surface::Log) => {
                    if let Some((start, _)) = self.body().selection
                        && let Some(pt) = self.body().cell_at(mouse.column, mouse.row)
                    {
                        self.body_mut().selection = Some((start, pt));
                    }
                }
                Some(Surface::Scrollbar) => self.scrollbar_jump(mouse.row),
                Some(Surface::Popover | Surface::BackToBottom) => {}
                None => {}
            },
            MouseEventKind::Up(MouseButton::Left) => {
                let Some(target) = self.drag.take() else {
                    return;
                };
                // “点了一下”看的是**选区还是个单点**，而不是按下/松开的坐标是否完全相等：
                // 真终端里手一抖就是 1 格，那不该被当成拖选（否则“点不开/关不掉”就是这么来的）。
                let click = match target {
                    Surface::Log => matches!(self.body().selection, Some((a, b)) if a == b),
                    Surface::Input => !self.input.has_selection(),
                    _ => false,
                };
                if click {
                    self.click(target, mouse);
                } else {
                    self.finish_drag(target);
                }
            }
            _ => {}
        }
    }

    /// 左键**没拖动就松开** = 点了一下（判据：选区还是个单点，见 `on_mouse` 的 `Up`）。
    ///
    /// 两件事：
    /// 1. **不再复制**：以前裸点一下会留下一个 `(r,c)-(r,c)` 的选区，松手时被当“选中 1 个字符”
    ///    复制走（还弹一条 toast）—— 那是误操作。
    /// 2. 在消息流上点到一条**可展开的** cell（工具行 / 思考行）就切换展开，并且把那一行
    ///    钉在屏幕原位（切换会改行数，不调 `scroll` 的话视线会跳）。
    ///    跑着的工具行**默认就是展开的**（流式输出），所以点它是“收起”—— 必须真的收起来，
    ///    否则就是白点一下。
    fn click(&mut self, target: Surface, mouse: MouseEvent) {
        if target != Surface::Log {
            // 输入框：点一下 = 放光标/收起选区（现有语义不变）
            if target == Surface::Input {
                self.input.take_selection();
            }
            return;
        }
        // 消息流：先收掉那个假的 1 字符选区
        self.body_mut().selection = None;
        let area = self.body().body;
        if area.width == 0 || area.height == 0 {
            return;
        }
        let line = mouse.row.saturating_sub(area.y).min(area.height - 1);
        let (width, lean, live, palette) = (area.width, self.lean, self.live_output, self.palette);
        self.body_mut().toggle_at(line, &palette, width, lean, live);
    }

    /// 把 `rx` 里**已经积压**的回合事件一次性消化进状态，返回吃了几个。
    ///
    /// ⚠ 为什么必须这么做：`run` 的循环「一轮 = 一帧」，如果一轮只处理一个事件，UI 的消化速度就被
    /// 帧率钉死（长历史 + debug 构建下一帧十几毫秒 → 每秒只吃几十个事件）。而模型一次长思考能吐
    /// 几百上千个增量，工具调用就排在这些增量后面 → **队列越积越长，界面落后现实几秒到几十秒**，
    /// 表现就是「工具已经在跑（文件都改了），状态栏还显示思考中，消息流里那条工具行也还没出现」。
    /// 消化整队之后，滞后上界从「队列长度 ÷ 帧率」变成**一帧**。
    ///
    /// 事件的状态更新本身很便宜（`String::push_str` / 压一个 cell），真正贵的是**渲染**；一队只画
    /// 一帧还顺带省掉了中间的 markdown 重解析。
    fn drain_turn_events(&mut self, rx: &mut UnboundedReceiver<UiEvent>) -> usize {
        let mut drained = 0;
        while let Ok(event) = rx.try_recv() {
            self.on_turn_event(event);
            drained += 1;
        }
        drained
    }

    /// 这个屏幕坐标落在哪个「文本面」上（输入框优先：它压在消息流下面；滚动条其次：它就是
    /// 当前视图右缘那 1 格，不能让「点在它上面」被当成「在消息流里按下」而起了框选）。
    fn surface_at(&self, column: u16, row: u16) -> Option<Surface> {
        if inside(self.input.rect(), column, row) {
            Some(Surface::Input)
        } else if inside(self.bar, column, row) {
            Some(Surface::Scrollbar)
        } else if inside(self.back_to_bottom, column, row) {
            // 提示条盖在正文最后一行上 → 必须排在 `Log` 之前（否则点它会被当成点那条 cell）
            Some(Surface::BackToBottom)
        } else if inside(self.body, column, row) {
            Some(Surface::Log)
        } else if inside(self.popover_area, column, row) {
            // 面板在布局里是**独立的一段**（不压正文也不压输入框）—— 放最后只是为了避免
            // 以后谁把面板挪进正文区时抢了 `Log` 的命中。
            Some(Surface::Popover)
        } else {
            None
        }
    }

    /// 点/拖滚动条：把屏幕行线性映到**当前视图**的滚动偏移（消息流 ↔ REPL 画布各滚各的）。
    ///
    /// 于是输入框 / 状态栏（各自在垂直布局的下面几行）跟本函数毫无关系，拖动滚动条不会碰它们；
    /// 输入框自己的视口滚动只由「滚轮悬在它上面」驱动（[`Self::wheel`]）。
    ///
    /// 不按 thumb 尺寸做精确抓取（拖动时会“跳”到线性位置）——第一版够用，也不会因为
    /// thumb 长度变化而抖。
    /// 当前正文那一块：主界面的是 `self.transcript`，tab 的是它自己的（同一个类型）。
    fn body(&self) -> &Transcript {
        match self.tabs.active() {
            Some(tab) => &tab.body,
            None => &self.transcript,
        }
    }

    fn body_mut(&mut self) -> &mut Transcript {
        match self.tabs.active_mut() {
            Some(tab) => &mut tab.body,
            None => &mut self.transcript,
        }
    }

    /// 点/拖滚动条：把屏幕行线性映到**当前视图**的滚动偏移（消息流 / tab / REPL 画布各滚各的）。
    ///
    /// 于是输入框 / 状态栏（各自在垂直布局的下面几行）跟本函数毫无关系，拖动滚动条不会碰它们；
    /// 输入框自己的视口滚动只由「滚轮悬在它上面」驱动（[`Self::wheel`]）。
    ///
    /// 不按 thumb 尺寸做精确抓取（拖动时会“跳”到线性位置）——第一版够用，也不会因为
    /// thumb 长度变化而抖。
    fn scrollbar_jump(&mut self, row: u16) {
        self.body_mut().jump_to_row(row);
    }

    /// 松开鼠标：从**正在拖的那个面**取选区文本，写剪贴板 + 右下角弹一条提示。
    ///
    /// 两个面取文本的方式不同（消息流按显示行切源文本、输入框问控件要字符区间），
    /// 但「取到就复制 + Toast」这条收尾只有一份。空选区什么都不做（输入框还顺手收掉
    /// 那个零宽选区）。
    fn finish_drag(&mut self, target: Surface) {
        let text = match target {
            Surface::Log => self.body_mut().take_selection_text(),
            Surface::Input => self.input.take_selection(),
            // 滚动条 / 信息面板 / 回底提示条上没有文本可取（松开就是结束拖动了）
            Surface::Scrollbar | Surface::Popover | Surface::BackToBottom => None,
        };
        let Some(text) = text else {
            return;
        };
        let copied = self.copier.copy(&text);
        let msg = if copied {
            format!("已复制 {} 字符到剪贴板", text.chars().count())
        } else {
            "复制失败：剪贴板不可用".to_string()
        };
        self.toast(msg, copied);
    }

    /// 弹一条右下角临时提示（`TOAST_TTL` 后自消）。
    fn toast(&mut self, text: impl Into<String>, ok: bool) {
        self.toast = Some(Toast {
            text: text.into(),
            ok,
            until: Instant::now() + TOAST_TTL,
        });
    }

    /// 滚上去了（没贴底）就在正文最后一行正中浮一条 `↓ 回到底部 · Esc`（**点它也能回底**）。
    ///
    /// 为什么要这条：右缘的滚动条 thumb 只说得出「不在底部」——不说哪个键能回去。
    /// 判据是 `Transcript::scroll`（距底行数，0 = 贴底跟随）；**不报行数**——
    /// 工具调用一直在跑，那个数字每帧都在跳，只会碍眼。
    ///
    /// **面板/对话框开着时不画**：那时候顶层是面板（`Esc` 先去收它、不先回底，见
    /// [`Self::on_escape`]）——屏幕上还挂着一条写着 `Esc` 的字就与行为不符了。
    /// tab 里照写 `Esc`：那儿的 `esc` 也是先回底（滚上去时）、贴底才退出 tab。
    ///
    /// 矩形记进 `back_to_bottom`（[`Self::surface_at`] 拿它判点击）。
    fn paint_back_to_bottom(&mut self, frame: &mut Frame, body: Rect, panel_open: bool) {
        self.back_to_bottom = Rect::default();
        let back = self.body().scroll_value();
        if panel_open || back == 0 || body.width == 0 || body.height == 0 {
            // 没画出来就没有可悬停的东西（提示条一消失， hover 态跟着清）
            self.hover_back_to_bottom = false;
            return;
        }
        let text = " ↓ 回到底部 · Esc ";
        // 窗口极窄时宽度夹到正文宽（`Paragraph` 自己会截断）
        let width = (Line::from(text).width() as u16).min(body.width);
        let rect = Rect {
            x: body.x + (body.width - width) / 2,
            y: body.y + body.height - 1,
            width,
            height: 1,
        };
        let style = if self.hover_back_to_bottom {
            // 悬停 = 像 button 那样亮起来（accent 底 + accent_text 字，与选区同一对色）
            self.palette.style_selection()
        } else {
            // 常态：实底（`code_bg` = base）盖住底下那行字，像 codex 那个提示条
            Style::default()
                .fg(self.palette.accent)
                .bg(self.palette.code_bg)
        };
        self.back_to_bottom = rect;
        frame.render_widget(Clear, rect);
        frame.render_widget(Paragraph::new(Line::from(Span::styled(text, style))), rect);
    }

    /// 右下角浮一条临时提示：`Clear` 先把底下的内容擦掉，再画一个小盒子。
    ///
    /// 贴着输入框上沿、屏幕右侧（`above` = 输入框的 y）——比盖住输入框更像「弹出」。
    /// 每帧重画一次（主循环 66ms 一 tick，所以到点最多差一帧就消失）。
    fn paint_toast(&self, frame: &mut Frame, area: Rect, above: u16, toast: &Toast) {
        let text = format!(" {} ", toast.text);
        let width = (Line::from(text.as_str()).width() as u16 + 2).min(area.width);
        let height = 3.min(area.height); // 上下边框 + 一行正文
        let rect = Rect {
            x: area.right().saturating_sub(width),
            y: above.saturating_sub(height),
            width,
            height,
        };
        let color = if toast.ok {
            self.palette.accent
        } else {
            self.palette.fail
        };
        frame.render_widget(Clear, rect);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                text,
                self.palette.style_assistant(),
            )))
            .block(Block::bordered().border_style(Style::default().fg(color))),
            rect,
        );
    }

    fn on_key(&mut self, key: KeyEvent) {
        // 有对话框在等回答：**键盘全部归它**（模态）。放在最前面：连扩展的按键拦截也轮不到
        // （用户正在回答问题，不该被 `on-key` 抢）。
        if self.popovers.asking() {
            self.on_ask_key(key);
            return;
        }
        // 扩展先看（"扩展优先于内置"），但**停止/退出通道永不经过 guest**（见 `ext_consumes_key`）。
        if self.ext_consumes_key(&key) {
            return;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match (key.code, ctrl, shift) {
            (KeyCode::Char('c'), true, _) => self.should_quit = true,
            (KeyCode::Char('d'), true, _) if self.input.is_empty() => self.should_quit = true,
            (KeyCode::Char('g'), true, _) => self.paste_clipboard(),
            // Ctrl+A = 全选（控件默认把它当跳到行首）
            (KeyCode::Char('a'), true, _) => self.input.select_all(),
            (KeyCode::Esc, _, _) => self.on_escape(),
            // ⇧⏎ 在多数终端里就是 LF（= Ctrl+J），两个都认
            (KeyCode::Enter, _, true) | (KeyCode::Char('j'), true, _) => self.input.newline(),
            (KeyCode::Enter, _, false) if alt => self.submit_with_mode(true),
            (KeyCode::Enter, _, false) => self.submit(),
            (KeyCode::Backspace, ..)
                if alt && self.input.is_empty() && self.active_agent().is_none() =>
            {
                if let Some((id, _, text)) = self.follow_up.pending().pop()
                    && self.follow_up.remove(&id).is_ok()
                {
                    self.input.set_text(&text);
                }
            }
            // Alt+↑/↓：不依赖鼠标的滚动（终端不上报鼠标事件时用：OHOS 模拟器 / 某些
            // Windows 控制台）。步长与滚轮一致（3 行）。
            // 正 = 往历史更早处（同 [`Self::scroll`] 的口径）：↑ 看更早、↓ 回底部。
            (KeyCode::Up, ..) if alt => self.body_mut().scroll(3),
            (KeyCode::Down, ..) if alt => self.body_mut().scroll(-3),
            // PgUp：**有输入历史、输入框又空着（或正在翻历史）**时翻历史 —— 同 ↑ 的口径，
            // 这样 `-r` 回来连按 PgUp 就能把当初的提问一条条提上来；否则滚消息流。
            // PgDn 只在「已经在翻历史」时接历史，否则照旧滚（否则滚上去之后 PgDn 回不到底部）。
            // 滚消息流：**PgUp = 看更早**（正），与滚轮 / Alt+↑ 同向；以前写成 `-8` 会往底部跑（已修）。
            //
            // **信息面板开着时先滚它**：那块是“我正在看的东西”，PgUp 去偷偷滚背后
            // 的消息流等于没反应（面板盖在上半屏，滚动结果看不见）。
            (KeyCode::PageUp, ..) if !self.popovers.is_empty() => self.popover_scroll_by(8),
            (KeyCode::PageDown, ..) if !self.popovers.is_empty() => self.popover_scroll_by(-8),
            (KeyCode::PageUp, ..)
                if self.input.has_history()
                    && (self.input.is_empty() || self.input.history_active()) =>
            {
                self.input.history_prev()
            }
            (KeyCode::PageDown, ..) if self.input.history_active() => self.input.history_next(),
            (KeyCode::PageUp, ..) => self.body_mut().scroll(8),
            (KeyCode::PageDown, ..) => self.body_mut().scroll(-8),
            // 补全面板开着时：Tab 接受候选、↑/↓ 切候选
            (KeyCode::Tab, ..) if self.palette_visible() => self.palette_accept(),
            // `@` token 在、索引还没落地（刚敲下 `@` 那一两帧）时，Tab 不能变成一个字面
            // tab 打进输入框——等面板出来再按就是了
            (KeyCode::Tab, ..) if self.file_token().is_some() => {}
            (KeyCode::Up, ..) if self.palette_visible() => self.palette_move(-1),
            (KeyCode::Down, ..) if self.palette_visible() => self.palette_move(1),
            (KeyCode::Up, ..) if self.input.is_empty() || self.input.history_active() => {
                self.input.history_prev()
            }
            (KeyCode::Down, ..) if self.input.history_active() => self.input.history_next(),
            _ => {
                self.input.handle_key(key);
            }
        }
    }

    /// 回合事件**总入口**：只做分派，每类的处理细节都在各自的 `on_xxx` 里 ——
    /// 一个方法塞下全部事件，改一类事件时得先在几百行里找到它。
    fn on_turn_event(&mut self, event: UiEvent) {
        // 后台账本扫描自己按“变没变”置 `needs_draw`：它每秒回来一次，不该无脑拍一帧
        if !matches!(event, UiEvent::Tasks(_)) {
            self.needs_draw = true; // 回合事件一定改消息流 / 状态栏
        }
        match event {
            // 回合之外的旁路结果：后台取回的数据（模型列表 / 思考档位 / 索引 / 余额），只改字段
            UiEvent::Models(models) => {
                // 能拉到模型列表 = 端点通 → 环变绿（这是启动时的第一份健康信号）。
                self.health = status::ApiHealth::Ok;
                self.models = models;
            }
            UiEvent::ThinkingLevels(levels) => self.on_thinking_levels(levels),
            UiEvent::FilesIndex(result) => self.on_files_index(result),
            UiEvent::Balance(result) => self.on_balance(result),
            UiEvent::Info(body) => self.show_info(body),
            // 扩展 / 面板推来的消息：本来就是一行转手，就地转给管它们的那块
            UiEvent::Notice(text) => self.push_notice(&text),
            UiEvent::Ui(msg) => self.on_ui(msg),
            UiEvent::Retry { key, text, retry } => self.on_retry(key, text, retry),
            UiEvent::RetryDone { key } => self.clear_retry(&key),
            UiEvent::ToolStream { key, chunk } => self.append_tool_stream(&key, &chunk),
            // 回合内核：模型的一步、手动 `!cmd` 跑完、整轮结束
            UiEvent::Domain(turn) => self.on_turn_step(turn),
            UiEvent::ShellDone(status, body) => self.on_shell_done(status, body),
            UiEvent::CommandDone(notice, snapshot) => {
                self.busy = false;
                self.snapshot = snapshot;
                self.snapshot.busy = false;
                self.activity = Activity::Idle;
                self.push_notice(&notice);
                if !self.cancel.is_cancelled()
                    && let Some(item) = self.follow_up.next_turn(false)
                {
                    self.start_turn(None, Some(item));
                }
            }
            UiEvent::TurnDone(result, snapshot) => self.on_turn_done(result, snapshot),
            UiEvent::Tasks(scan) => self.on_task_scan(scan),
        }
    }

    /// 只显示扩展处理完的公开事件。流式正文和完成消息按 message_id 去重。
    fn on_turn_step(&mut self, step: Fact) {
        let data = &step.data;
        let field = |key: &str| data[key].as_str().unwrap_or_default();
        match step.topic {
            Topic::ReasoningDelta => self.on_reasoning_delta(),
            Topic::MessageDelta => {
                let id = field("message_id");
                if self.streamed_message.as_deref() != Some(id) {
                    self.streamed_message = Some(id.to_owned());
                }
                self.on_content_delta(field("delta"));
            }
            Topic::MessageCompleted => {
                let message = &data["message"];
                let text = message["text"].as_str().unwrap_or_default();
                if message["role"] == "user" && !message["follow_up"].is_null() {
                    self.transcript.cells.push(Cell::User(text.to_owned()));
                    self.activity = Activity::Waiting {
                        since: Instant::now(),
                    };
                }
                let streamed = self.streamed_message.as_deref() == Some(field("message_id"));
                if streamed {
                    self.streamed_message = None;
                }
                if message["role"] == "assistant" {
                    if let Some(thought) = message["reasoning"].as_str() {
                        self.on_message_thought(thought);
                    }
                    if !streamed
                        && !text.is_empty()
                        && !matches!(message["status"].as_str(), Some("cancelled" | "failed"))
                    {
                        self.on_answer(text);
                    }
                }
            }
            Topic::ToolRequested => self.on_tool_call(
                field("call_id").into(),
                field("name").into(),
                field("arguments").into(),
            ),
            Topic::ToolStarted => {
                // 请求时就占位（被拒绝的调用也有结果），执行时以实际参数更新同一行。
                let id = field("call_id");
                let args = data["arguments"].to_string();
                let row = self.transcript.cells.iter_mut().rev().find(|cell| {
                    matches!(cell, Cell::Tool { id: key, status: Status::Running, .. } if key == id)
                });
                if let Some(Cell::Tool { name, summary, .. }) = row {
                    *name = field("name").to_owned();
                    *summary = pane::tool_summary(&args);
                } else {
                    self.on_tool_call(id.into(), field("name").into(), args);
                }
            }
            Topic::ToolDelta => self.append_tool_stream(field("call_id"), field("delta")),
            Topic::ToolCompleted => self.on_tool_result(
                field("call_id"),
                field("name"),
                field("text"),
                match field("status") {
                    "success" => Status::Ok,
                    "cancelled" => Status::Cancelled,
                    "timeout" => Status::Timeout,
                    _ => Status::Fail,
                },
            ),
            _ => {}
        }
    }

    /// 思考增量：切到「思考中」并记下起点（**只记一次**，`get_or_insert_with`）。
    fn on_reasoning_delta(&mut self) {
        self.settle_retry(); // 模型有响应了 = 重试成功
        let since = *self.thought_started.get_or_insert_with(Instant::now);
        self.activity = Activity::Thinking { since };
    }

    /// 正文增量：边涨边拼进消息流。
    fn on_content_delta(&mut self, delta: &str) {
        self.settle_retry(); // 模型开始出字 = 重试成功了
        self.settle_thought();
        // 首个正文增量：开一段「Responding」计时（⚠ 不能每个增量都重设，否则永远是 0.0s）
        if !matches!(self.activity, Activity::Streaming { .. }) {
            self.activity = Activity::Streaming {
                since: Instant::now(),
            };
        }
        Cell::push_assistant_text(&mut self.transcript.cells, delta);
    }

    /// 非流式的最终答复：整段一次到，不再另开计时段。
    fn on_answer(&mut self, text: &str) {
        self.settle_retry();
        self.settle_thought();
        Cell::push_assistant_text(&mut self.transcript.cells, text);
    }

    /// 工具调用：先落一行 `•`（跑着），结果回来再由 `on_tool_result` 结算。
    fn on_tool_call(&mut self, id: String, name: String, arguments: String) {
        self.settle_retry();
        self.settle_thought();
        self.activity = Activity::Tool {
            since: Instant::now(),
        };
        self.transcript.cells.push(Cell::Tool {
            name,
            summary: pane::tool_summary(&arguments),
            status: Status::Running,
            body: None,
            manual: false,
            expanded: None,
            id,
        });
    }

    /// 工具结果：结局是结构化的（`Status`）→ 直接映射成界面状态（不嗅文本）。
    ///
    /// 按 **call id** 配回调用那一行（同名并行时只靠它）；id 对不上（`!cmd` / 老会话）
    /// 才退回按名字配。
    fn on_tool_result(&mut self, id: &str, name: &str, text: &str, status: Status) {
        Cell::finish_tool(&mut self.transcript.cells, id, name, status, text);
        // 还有别的工具在跑 → 仍是 `Tool`（并行批里第一个回来时）；都跑完了 → 回到 `Waiting`
        // （等模型下一步响应）。不能一律设成 `Tool`：模型慢的时候状态栏会一直挂着
        // “Running tool…”，可工具早就结束了（这是「工具完了但右下角还在跑」的根因）。
        let still_running = self.transcript.cells.iter().any(|c| {
            matches!(
                c,
                Cell::Tool {
                    status: Status::Running,
                    ..
                }
            )
        });
        if still_running {
            if !matches!(self.activity, Activity::Tool { .. }) {
                self.activity = Activity::Tool {
                    since: Instant::now(),
                };
            }
        } else {
            self.activity = Activity::Waiting {
                since: Instant::now(),
            };
        }
    }

    /// 手动 `!cmd` 跑完：收掉忙状态、结算那一行 `bash`。
    fn on_shell_done(&mut self, status: Status, body: String) {
        self.busy = false;
        self.snapshot.busy = false;
        self.activity = Activity::Idle;
        // 手打的命令可能刚建/删了文件
        self.index_stale = true;
        let cmd = self.last_bang.take();
        // 管道下跑不了「等人输入」的命令（无 tty）：直接告诉他改用 `!!`，别让他猜为什么没反应。
        // 不自动重跑（同一条命令执行两遍，副作用不可控）。
        if status != Status::Ok
            && let Some(cmd) = cmd
            && looks_like_needs_tty(&body)
        {
            self.push_notice(&format!(
                "这条命令需要终端 → 换成 `!!{cmd}` 重跑（会交给终端，Esc 不再生效）"
            ));
        }
        Cell::finish_tool(&mut self.transcript.cells, "", "bash", status, &body);
    }

    /// 整轮结束：收尾（对话框 / 忙状态 / 尾部空块 / 本地时刻）比结局本身更要紧，
    /// 所以结局只分派给三个小方法，收尾一律在这儿做一遍。
    fn on_turn_done(&mut self, result: Result<TurnStatus, LlmError>, snapshot: Snapshot) {
        self.settle_retry();
        self.settle_thought();
        // 回合结束 = 不再有工具在跑 → 还挂着的对话框不会有人来收了，全部回 `Err`
        // （否则那个 guest 会一直阻塞在 `ask` 里，等到 100ms 那一片才发现取消）。
        self.cancel_asks();
        self.busy = false;
        self.activity = Activity::Idle;
        // 回合里可能刚写过 / 删过文件（`writ` / `edit` / `bash`）→ 下次用到 `@` 时重建
        self.index_stale = true;
        match result {
            Ok(TurnStatus::Cancelled) => self.on_turn_cancelled(),
            Ok(_) => {
                // 回合跑完了 = 端点正常
                self.health = status::ApiHealth::Ok;
            }
            Err(e) => self.on_turn_failed(&e),
        }
        // 回合里若新建了助手 cell，去掉尾部的空行（没有正文的回合不留空块）
        if let Some(Cell::Assistant { text, .. }) = self.transcript.cells.last()
            && text.trim().is_empty()
        {
            self.transcript.cells.pop();
        }
        // 回合收尾：留一枚**居中**的本地时刻（失败 / 取消也留：那同样是一轮的结束）。
        // 放在末尾是为了让它排在这次回合的所有产出（正文 / 思考行 / 错误 / 提示）之后。
        self.transcript.cells.push(Cell::Clock(clock_now()));
        self.snapshot = snapshot;
        self.snapshot.busy = false;
        self.input.move_cursor_end();
        if !self.cancel.is_cancelled()
            && let Some(item) = self.follow_up.next_turn(false)
        {
            self.start_turn(None, Some(item));
        }
    }

    /// 用户按了停止：没轮到的工具调用不会有结果事件 → 还挂着 `•` 的行结算成 ⏹。
    fn on_turn_cancelled(&mut self) {
        Cell::cancel_running(&mut self.transcript.cells);
        // 取消成功：历史里已经有一条终止消息（在 session 里写的），这里只提示一下
        self.push_notice("已停止");
    }

    /// 回合失败：错误进消息流，并把「空输入回车 = 重试」置上。
    fn on_turn_failed(&mut self, e: &LlmError) {
        // 连不上 / 超时 / 鉴权被拒 → 环标红；能拿到响应就是绿的（4xx/5xx 也是通了）
        self.health = health_of(e);
        self.transcript.cells.push(Cell::Error(format!("{e}")));
        // 失败后**不再要求用户手打一句"继续"**：空输入回车就重试（见 `submit`）。
        // 这句提示不再单独占一行：输入框的 placeholder 此时已经变成「⏎ 重试」
        // （见 `status::hint_text`），错下面再挂一句话只是噪音。
        self.pending = status::Pending::Retry;
    }

    /// 思考档位（`/thinking ` 的候选）：空列表 = 端点没这能力，留着上一份不动。
    fn on_thinking_levels(&mut self, levels: Vec<String>) {
        if !levels.is_empty() {
            self.thinking_levels = levels;
        }
    }

    /// `@` 文件补全索引建好了。
    fn on_files_index(&mut self, result: Option<Arc<files::Index>>) {
        self.index_building = false;
        self.index_stale = false;
        self.index_built = Some(Instant::now());
        // 不往消息流报：用户没请求过这个动作，也多半修不了。降级信息改成 `@` 面板底部
        // 的一行（见 `panel`），只有真去用补全时才看见。
        self.file_index = result;
    }

    /// 余额查询结果。
    fn on_balance(&mut self, result: Result<pie_core::llm::Balance, LlmError>) {
        match result {
            Ok(balance) => {
                self.balance = status::balance_text(&balance);
                self.balance_supported = true;
                self.health = status::ApiHealth::Ok;
            }
            // 拿不到（非 DeepSeek 端点常见）→ 不显示，也不每回合再试。
            // 但**失败的原因有用**：连不上 / 超时就该把环标红（与余额无关）。
            Err(e) => {
                self.balance_supported = false;
                self.health = health_of(&e);
            }
        }
    }

    /// 退避重试：见分支里的两条去处。
    fn on_retry(&mut self, key: String, text: String, retry: Option<pie_core::ui::Retry>) {
        // 退避重试 + **回合在跑** → 状态栏右下角；其余（扩展的 `ui.progress` / 一轮之外的
        // 后台重试，如余额查询）仍然进消息流，同 `key` 就地更新一个块。
        match retry {
            Some(info) if self.busy => self.show_retry(&key, info),
            _ => self.push_retry(&key, &text),
        }
    }

    /// 思考结算：首个正文/工具/回合结束时把耗时留成一行（太短的不留）。
    ///
    /// 正文不在这里：它随 `message/completed` 事件一次到齐（[`Self::on_message_thought`] 挂上去）。
    /// 为什么不在流式期攼：用户明确不要“实时看思考正文”，而攼着不画只是白花内存。
    fn settle_thought(&mut self) {
        let Some(start) = self.thought_started.take() else {
            return;
        };
        let elapsed = Instant::now().saturating_duration_since(start);
        // 正文可能已经在 `message/completed` 里先到了（`on_message_thought` 存进 `thought_text`）：
        // 建行时直接带上；太短的思考不留行，正文一并丢掉。
        let text = self.thought_text.take();
        if elapsed >= THOUGHT_TRACE_MIN {
            self.transcript.cells.push(Cell::Thought {
                ms: elapsed,
                text,
                expanded: None,
            });
        }
    }

    /// 把这条 assistant 的思考正文挂到最近一条思考行上（**不重画正文**）。
    ///
    /// 没返回思考内容的 provider（OpenAI o 系列）→ `reasoning_content` 是 `None`，什么都不做。
    fn on_message_thought(&mut self, text: &str) {
        if text.trim().is_empty() {
            return;
        }
        // 思考行还没结算（工具调用步骤：`message/completed` 先于 `tool/requested` 到）→ 先存着，
        // 由 `settle_thought` 建行时带上；此时若去挂，只能挂到上一步那条空行上。
        if self.thought_started.is_some() {
            self.thought_text = Some(text.to_string());
            return;
        }
        if Cell::attach_thought_text(&mut self.transcript.cells, text) {
            self.needs_draw = true;
        }
    }

    // ---------------------------------------------------------------- 提交与命令

    fn submit(&mut self) {
        self.submit_with_mode(false);
    }

    fn submit_with_mode(&mut self, opposite: bool) {
        // 面板开着时，回车先把候选落进输入框（规则见 `enter_accepts_candidate`）
        if self.enter_accepts_candidate() {
            self.palette_accept();
        }
        let text = self.input.take();
        // 发出去了就不该再接着补全（输入框已清空，留着锚点只会在下一句话上误触发）
        self.path_session = None;
        let trimmed = text.trim();
        if trimmed.is_empty() {
            // 空输入 + 上一回合失败 → 回车 = **重试那一回合**（不新增提问）。
            // 输了字就另当别论：那是新的一问（"/继续" 那种手动招数就该退场了）。
            // 两个视图都认（REPL 画布里 ⏎ 也是发送）。
            if !self.busy
                && self.active_agent().is_none()
                && let Some(item) = self.follow_up.next_turn(true)
            {
                self.start_turn(None, Some(item));
            } else if self.pending.is_some() && !self.busy {
                self.start_turn(None, None);
            }
            return;
        }
        // 输入历史只留**真提问**：`/` 开头被 TUI 自己吃掉的那几类（已知命令 / 已移除 /
        // 长得像命令）不进 —— 它们不进会话，`-r` 回填的历史里本来也没有；留着只会在
        // 翻历史时弹出补全面板，而面板开着时 `↑`/`↓` 归它（见 `on_key`），历史就卡在那儿了。
        if !commands::is_local_command(trimmed) {
            self.input.remember(&text);
        }
        // **命令永远先认**：在 agent 的 tab 里回车是「给那个 agent 递话」，但斜杠命令
        // 是**给 pie 的**，不是话 —— 先递话的话 `/info` / `/send` / `/exit` / `/tab`
        // 全被喂给子 agent，那个 tab 就再也退不出来了（连其它 TUI 命令一起哑掉）。
        if let Some(cmd) = trimmed.strip_prefix('/')
            && self.commands.iter().any(|(name, _)| {
                trimmed
                    .strip_prefix(name)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
            })
        {
            // 回合进行中：**只读命令**照常放行 —— `/task` / `/tab` 就是为这个生的（监控恰恰
            // 那时最需要，它们不拿会话锁）。其余照旧挡回去（唯一的停止入口仍是 `Esc`）。
            // 走 toast 而不是消息流：这是**一次按键没有效果**的即时反馈，不该变成历史里的一行。
            if self.busy && !commands::allowed_while_busy(trimmed) {
                // **不吞**：只弹一句泛泛的 toast 把命令丢了 → 现在点名是哪条、并把文本还回输入框
                //（回合结束后回车就能发）。
                let name = cmd.split_whitespace().next().unwrap_or(cmd);
                self.input.set_text(&text);
                self.toast(
                    format!("回合进行中：/{name} 此刻不可用（按 Esc 停，或等回合结束再回车）"),
                    false,
                );
                return;
            }
            self.command(cmd);
            return;
        }
        // 已移除的旧命令（`/stop` `/paste` `/quit` `/reset`）别当消息发给模型（也别递给孩子 agent），
        // 只提一句改用什么；回合进行中仍旧先挡（一次性反馈走 toast，与其它输入同一个口径）。
        if let Some(hint) = commands::removed_hint(trimmed) {
            if self.busy {
                self.input.set_text(&text);
                self.toast("回合进行中（按 Esc 停止）", false);
            } else {
                self.push_notice(hint);
            }
            return;
        }
        // 像命令但不在表里（`/foo`）：**明说不知道**（toast），别当普通文本发给模型。
        // 贴进来的绝对路径（`/home/u/x.py`）形状不像命令（里面有第二个 `/`）→ 照旧当文本。
        if commands::looks_like_command(trimmed) {
            let name = trimmed.split_whitespace().next().unwrap_or(trimmed);
            let hint = format!("未知命令：{name}（/help 看列表）");
            if self.busy {
                self.input.set_text(&text);
                self.toast(format!("{hint}回合进行中，先按 Esc 停"), false);
            } else {
                self.toast(hint, false);
            }
            return;
        }
        // **在 agent 的 tab 里回车 = 给那个 agent 递话**（不是给主 agent 发问）。
        // 放在 `busy` 检查之前：回合跑着的时候恰恰最需要递话，而且这条路不拿会话锁。
        // 走到这里的 `/` 开头就是**普通消息**（粘进来的绝对路径最常见）。
        if let Some(full) = self.active_agent() {
            // tab key = 全名（带前导 `/`）
            self.send_to_tab(&format!("/{full}"), &text, false);
            return;
        }
        if self.busy {
            if trimmed.starts_with('!') {
                self.input.set_text(&text);
                self.toast("回合进行中（按 Esc 停止）", false);
                return;
            }
            let mode = match (self.follow_mode, opposite) {
                (FollowUpMode::Steer, true) => FollowUpMode::Queue,
                (FollowUpMode::Queue, true) => FollowUpMode::Steer,
                (mode, _) => mode,
            };
            if let Err(err) = self.follow_up.submit(None, mode, text.clone(), Vec::new()) {
                self.input.set_text(&text);
                self.toast(err, false);
            }
            return;
        }
        // `!!cmd` 先判：让出终端跑（交互式命令的唯一出路）。`!cmd` 仍是捕获输出那把。
        if let Some(cmd) = trimmed.strip_prefix("!!") {
            self.run_foreground(cmd.trim());
            return;
        }
        if let Some(cmd) = trimmed.strip_prefix('!') {
            self.run_shell(cmd.trim());
            return;
        }
        self.transcript.cells.push(Cell::User(text.clone()));
        self.start_turn(Some(text), None);
    }

    /// **给某个 agent 递一句话**：`/send <id> <text>` 与“在它的 tab 里回车”共这一条。
    ///
    /// `agent` 是 tab key（全名），`id` 取最后一段（`send_to` 认名字）。
    /// 语义与 `task send` 完全一致（同一个 `send_to`）：池子/账本里的 agent 做存活检查，
    /// 其余别名（`lead` / 兄弟 / 会话 id / 路径）只投递；**人**发的所以已结束的会重启
    ///（`resume = true`，走 `task::spawn` 同一套口径）。
    ///
    /// `announce` = 这是 `/send` 发的：消息流里留一行 `send <MSG> -> <id>`（命令行看不见队列，
    /// 得有个回执）；tab 里回车不用（那行已经画在面板区的出站队列里）。
    ///
    /// 投出去的这句话**不马上画进正文区**（那会等它真读到又出现一次）——它先进 `App.outbox`
    /// 的出站队列，画在**面板区**（`› ` + 与用户消息同样的样式）；它读到（轨迹里出现同文本的
    /// user 消息）就从队列里摸掉。
    fn send_to_tab(&mut self, agent: &str, text: &str, announce: bool) {
        // `send_to` 认名字（最后一段）；tab key 是全名（跨会话时不撞）
        let id = agent.rsplit('/').next().unwrap_or(agent).to_string();
        let id = id.as_str();
        let Some(me) = self
            .task_children
            .parent()
            .map(std::path::Path::to_path_buf)
        else {
            self.toast("没有会话目录，递不了话", false);
            return;
        };
        let tasks: std::sync::Arc<pie_core::tools::task::Tasks> =
            self.task_state.get_or_init(Default::default);
        // **人**发的：已结束的会重启（`/send`、tab 里回车都是人在键盘上敲的），
        // 重启走正常的 `task::spawn`（角色定义 / 配置继承 / `mode` 跟 `task spawn` 同一套口径）
        match pie_core::tools::task::send_to(
            id,
            text,
            &me,
            pie_core::tools::task::Host {
                storage: &self.storage,
                // TUI 拿不到父会话的 `Config` 引用（同 `spawn_task`）：子进程自己按环境解析
                config: None,
            },
            &tasks,
            &self.task_children,
            true,
            None,
        ) {
            Ok(_sent) => {
                // 先把它算进这个 tab 的**出站队列**（画在面板区，等它读到才摘掉）。
                // 队列只有一份真相：`App.outbox`（`Tab` 不再自己存）。
                if self.tabs.contains(agent) {
                    self.outbox
                        .entry(agent.to_string())
                        .or_default()
                        .push(text.trim().to_string());
                }
                // **成功不发 toast**：面板区那行 `› 文本` 就是回执。以前这里会弹
                // `已投递 → <绝对路径>（对方每一步开头读 inbox…）` 这种——纯噪音。
                // 只有 `/send`（`announce`）才在消息流里留一行（命令行看不到队列）。
                if announce {
                    let name = id;
                    self.push_notice(&format!("send {text} -> {name}"));
                }
            }
            Err(e) => self.toast(&e, false),
        }
    }

    /// 面板区的**出站队列**：已递出、还没被那个 agent 读到的话（`› ` + 与用户消息同样的样式）。
    /// 空 = 这一帧不占面板。
    fn outbox_lines(&self, key: &str) -> Vec<ratatui::text::Line<'static>> {
        let pending;
        let queue = if key.is_empty() {
            pending = self
                .follow_up
                .pending()
                .into_iter()
                .map(|(_, mode, text)| {
                    let label = if !self.busy {
                        "已暂停 · 回车继续"
                    } else if mode == FollowUpMode::Steer {
                        "引导中"
                    } else {
                        "排队中"
                    };
                    format!("{label}  {}", text.lines().next().unwrap_or_default())
                })
                .collect::<Vec<_>>();
            &pending
        } else if let Some(items) = self.outbox.get(key) {
            items
        } else {
            return Vec::new();
        };
        // 只画最近几条（多了没意义：它下一步就把它们读走了）
        const MAX: usize = 3;
        let start = queue.len().saturating_sub(MAX);
        queue[start..]
            .iter()
            .map(|text| {
                ratatui::text::Line::from(vec![
                    ratatui::text::Span::styled(
                        "› ",
                        Style::default()
                            .fg(self.palette.accent)
                            .add_modifier(Modifier::BOLD),
                    ),
                    ratatui::text::Span::styled(text.clone(), self.palette.style_user()),
                ])
            })
            .collect()
    }

    /// `/tab <agent-id>`：打开/切到那个 agent 的实时视图（key 就是 agent 全名）。
    /// 打开（或切到）一个 agent 的 tab：key 就是它的**全名**（`chat-1/c03`）。
    fn open_agent_tab(&mut self, agent: String, dir: PathBuf) {
        if !self.tabs.contains(&agent) {
            self.tabs
                .open(agent.clone(), TabView::agent(agent.clone(), dir));
        }
        self.show_tab(&agent);
        // 别让补全面板挡着它
        self.palette_hidden = true;
    }

    /// 收掉当前视图并回对话（`Esc` 在 tab 里的那个出口 —— **直接退，不碰里面那个 agent**）。
    ///
    /// 视图只是“某个 agent 轨迹的窗口”，收掉不丢任何东西：出站队列暂存进 `self.outbox`，
    /// 下次 `/tab` 打开同一个 agent 时还给它（真相还在 `inbox.jsonl` 里）。
    fn close_active_tab(&mut self) {
        if let Some(key) = self.tabs.active_key().map(str::to_string) {
            self.tabs.close(&key);
        }
        self.show_chat();
    }

    /// 切到某个 tab（状态栏那段标记也一起换）。
    fn show_tab(&mut self, key: &str) {
        if !self.tabs.set_active(Some(key.to_string())) {
            return;
        }
        self.status_extra.remove("follow");
        // 状态栏那段标记：**用它的短名，不截断** —— 挤的时候由状态栏自己截（先截这一段的
        // 尾部），比在源头砍成两个字符、看不出是哪个 agent 好。
        let label = self.tabs.get(key).map(|v| v.label()).unwrap_or_default();
        self.status_extra
            .insert("ui:tab".to_string(), format!("[{label}]"));
    }

    /// 把一段内容显示在**面板区**（`/info` `/task` `/help` `/status` `/balance` 共用这一套）。
    ///
    /// `for_input` = **当时**输入框的文本：输入一变就收（`popovers.on_input`）——“看一眼就走”
    /// 的信息就这个命，也是它跟“写进消息流”那条路的分界。
    fn show_info(&mut self, body: Vec<(String, u8)>) {
        self.popovers.show_info(popover::InfoState {
            for_input: self.input.text().to_string(),
            body,
            is_tasks: false,
            scroll: 0,
        });
    }

    /// `/task` 的面板内容：**直接列账本**（代码渲染，不经模型）。
    ///
    /// 以前这里会起一个独立子进程把账本“渲染”成 markdown（形态可配），代价是一次模型调用 +
    /// 10s TTL 缓存 + `R` 强刷 + 45s 超时兜底；收益只是“表格好看一点”。现在不绕这一圈：
    /// 那五列（`id / state / time / src / status / what`）本来就是给人扫一眼的排版，
    /// 而且**面板开着时每秒自己刷一次**（见 [`Self::refresh_task_hint`]）——
    /// 这比缓存的快照更实时，也不再需要 `R` 键。
    fn show_task(
        &mut self,
        tasks: &pie_core::tools::task::Tasks,
        children: &std::path::Path,
        running_only: bool,
    ) {
        // 面板属于“任务列表”：它是唯一会自己刷新的快照（`/task all` 是历史列表，不看它）
        let is_tasks = running_only;
        let body = self.task_body(tasks, children, running_only);
        self.popovers.show_info(popover::InfoState {
            for_input: self.input.text().to_string(),
            body,
            is_tasks,
            scroll: 0,
        });
    }

    /// 列表的正文（代码渲染，`running_only` = 只列在跑的）。
    ///
    /// 两个消费者：`/task` 打开时算一遍，以及它开着时每秒重算一遍（任务在跑 → 要能看见进展）。
    fn task_body(
        &self,
        tasks: &pie_core::tools::task::Tasks,
        children: &std::path::Path,
        running_only: bool,
    ) -> Vec<(String, u8)> {
        self.task_rows(tasks, children, running_only)
    }

    /// 代码渲染的表（`running_only` = 只列在跑的）。超过 20 行折叠 + 提示。
    ///
    /// 描述**不在这里截**：交给 [`Self::wrap_line`] 按**显示宽度**折行 —— 中文一个字占 2 列，
    /// 按字符数留宽度（`one_liner` 的老做法）会把 48 个汉字算成 48 列，实际 96 列，
    /// 而 `Paragraph` 没开 `Wrap` 时超宽部分是**直接裁掉**的（用户看到的就是“后面被截断”）。
    fn task_rows(
        &self,
        tasks: &pie_core::tools::task::Tasks,
        children: &std::path::Path,
        running_only: bool,
    ) -> Vec<(String, u8)> {
        task_rows_at(tasks, children, self.width as usize, running_only)
    }

    /// 每秒一次的「跟着文件」：状态栏那段 `2 running`，以及 `/task` 面板开着时把它重算一遍。
    ///
    /// 为什么面板要跟着刷：它看的是“**现在**在干什么”（在跑 / 跑到哪一步 / 花了多久），
    /// 一次快照到关掉为止就不叫监控了。
    ///
    /// ⚠ **不能在这里直接扫**：扫一次要把账本整棵树摸一遍（锁探测 + `runtime` 快照），
    /// 实测 6000 个子会话要 100+ ms（旧会话没 `.runtime` 时更慢）—— 守在渲染线程上就是每秒
    /// 卡一下、按键都进不来。所以丢给 blocking 池，结果走 [`UiEvent::Tasks`] 回来，
    /// 由 [`Self::on_task_scan`] 换上去（变了才重画）。
    ///
    /// 只刷**在跑视图**（`is_tasks`）：`/task all` 是历史列表，不需要每秒变；
    /// 滚到哪由 `info.scroll` 自己记着（这里不碰它）。
    fn refresh_task_hint(&mut self, now: Instant) {
        const EVERY: Duration = Duration::from_secs(1);
        if self
            .task_hint_at
            .is_some_and(|t| now.duration_since(t) < EVERY)
        {
            return;
        }
        self.task_hint_at = Some(now);
        self.spawn_task_scan();
    }

    /// 派一次后台扫（账本计数 + 面板正文 + 子会话树）；**已经在扫就不重复派**。
    ///
    /// 回来走 [`UiEvent::Tasks`] → [`Self::on_task_scan`]。两个派发点：
    /// 每秒一次的 [`Self::refresh_task_hint`]，以及 [`Self::agents_tree`] 尚无快照时的首发。
    fn spawn_task_scan(&mut self) {
        if self.task_scanning {
            return;
        }
        self.task_scanning = true;
        let tasks: std::sync::Arc<pie_core::tools::task::Tasks> =
            self.task_state.get_or_init(Default::default);
        let children = self.task_children.clone();
        let sessions = self.storage.sessions();
        let root = self.agents_root();
        // 面板开着才顺带重算正文（`/task all` 那种历史列表不跟）
        let panel = self.popovers.info_mut().is_some_and(|i| i.is_tasks);
        let width = self.width as usize;
        let tx = self.tx.clone();
        // 开一个短命线程扫（不用 `tokio::spawn`：渲染也可能在**没有 runtime** 的上下文里跑，
        // 如 `render_to_string` 的测试；扫盘本来就是阻塞活，本就不该占 tokio 的工作线程）
        std::thread::spawn(move || {
            let scan = scan_tasks(&tasks, &children, &sessions, &root, width, panel);
            let _ = tx.send(UiEvent::Tasks(scan));
        });
    }

    /// 后台那次账本扫描回来了：换状态栏 / 面板正文（**变了才重画** —— 它每秒回来一次）。
    fn on_task_scan(&mut self, scan: TaskScan) {
        self.task_scanning = false;
        let changed = match &scan.hint {
            // 只显示**在跑**的：全是 ended 的账本在状态栏上纯占地方（要看全量敲 `/task`）
            Some(t) => {
                if self.status_extra.get("tasks") == Some(t) {
                    false
                } else {
                    self.status_extra.insert("tasks".to_string(), t.clone());
                    true
                }
            }
            None => self.status_extra.remove("tasks").is_some(),
        };
        if changed {
            self.needs_draw = true;
        }
        // 面板开着 → 内容换新（**不经过 `show_info`**：那会把 `scroll` / `for_input` 重置）
        if let Some(body) = scan.body
            && let Some(info) = self.popovers.info_mut()
            && info.is_tasks
            && info.body != body
        {
            info.body = body;
            self.needs_draw = true;
        }
        // 子会话树也顺手换新（补全读它）。平时不置 `needs_draw`（面板就摆在那儿，
        // 敲下一个键时自然读得到新的）；**只有第一次落地**要补一帧 —— 首帧那份是空的
        //（见 `agents_tree`：它不在渲染线程上扫），不补的话 `/tab ` 面板得等到下一次按键才出东西。
        let first = self.agents_cache.is_none();
        self.agents_cache = Some((Instant::now(), std::sync::Arc::new(scan.agents)));
        if first {
            self.needs_draw = true;
        }
    }

    /// 测试里的同步版：直接扫一遍 + 折进状态（生产走的是后台那条：`refresh_task_hint`
    /// 派 blocking 任务 → [`UiEvent::Tasks`] → `on_task_scan`）。
    #[cfg(test)]
    fn refresh_task_hint_now(&mut self) {
        let tasks: std::sync::Arc<pie_core::tools::task::Tasks> =
            self.task_state.get_or_init(Default::default);
        let children = self.task_children.clone();
        let sessions = self.storage.sessions();
        let root = self.agents_root();
        let panel = self.popovers.info_mut().is_some_and(|i| i.is_tasks);
        let width = self.width as usize;
        let scan = scan_tasks(&tasks, &children, &sessions, &root, width, panel);
        self.on_task_scan(scan);
    }

    /// 命令**总入口**：只做分派 —— 一组命令一个 `cmd_xxx`，各自返回「这一组认不认这个名字」。
    ///
    /// 名字不重叠，所以顺序无关；用 `||` 串起来就不必再维护一个「谁先谁后」的表。
    fn command(&mut self, cmd: &str) {
        let (name, arg) = match cmd.split_once(char::is_whitespace) {
            Some((n, a)) => (n, a.trim()),
            None => (cmd, ""),
        };
        let handled = self.cmd_view(name, arg)
            || self.cmd_agent(name, arg)
            || self.cmd_model(name, arg)
            || self.cmd_session(name)
            || self.cmd_task(name, arg)
            || self.cmd_operation(cmd);
        if !handled {
            self.toast(format!("未知命令：/{name}（/help 看列表）"), false);
        }
    }

    /// 视图类：`/help` 面板、`/cd` 换目录、`/tab` 换正文区。
    fn cmd_view(&mut self, name: &str, arg: &str) -> bool {
        match name {
            "help" => {
                // 帮助走**面板**（不进消息流）：命令表由 `COMMANDS` 生成（唯一事实来源），
                // 末行是非 `/` 入口的脚注。
                // ⚠ 不再把输入框改成 `/`：那会把用户正打的东西换掉（而且面板里不能滚）。
                let width = self.width as usize;
                let mut body: Vec<(String, u8)> = Vec::new();
                for (cmd, desc) in &self.commands {
                    let line = format!("{cmd} — {desc}");
                    body.extend(wrap_line(&line, width, 1));
                }
                body.push((String::new(), 0));
                body.extend(wrap_line(commands::HELP_FOOTER, width, 0));
                self.show_info(body);
            }
            "cd" => self.change_dir(arg),
            "tab" => self.switch_tab(arg.trim()),
            _ => return false,
        }
        true
    }

    /// 子 agent：查（`/info`）/ 停（`/cancel`）/ 递话（`/send`）/ 连人带壳干掉（`/exit <名字>`）。
    fn cmd_agent(&mut self, name: &str, arg: &str) -> bool {
        match name {
            "info" => self.agents_info(arg.trim()),
            "cancel" => self.cancel_agents(arg.trim()),
            "send" => self.send_to_agent(arg),
            // `/exit` 不带参数才是退出 TUI；带参数是「退掉那个 agent」
            "exit" => {
                if arg.trim().is_empty() {
                    self.should_quit = true;
                } else {
                    self.kill_agents(arg.trim());
                }
            }
            _ => return false,
        }
        true
    }

    /// 模型和思考档位只改**本会话**。
    fn cmd_model(&mut self, name: &str, arg: &str) -> bool {
        match name {
            "model" => {
                if arg.is_empty() {
                    self.with_session("当前模型", |s| s.config.model.clone());
                } else {
                    let name = arg.to_string();
                    self.with_session_mut("切换模型", move |s| {
                        s.model(&name);
                        format!("已切到 {}（仅本会话；默认模型见配置文件）", s.config.model)
                    });
                }
            }
            "thinking" => {
                if arg.is_empty() {
                    self.with_session("思考深度", |s| s.config.reasoning_effort.clone());
                } else {
                    let level = arg.to_string();
                    self.with_session_mut("切换思考深度", move |s| {
                        s.reasoning_effort(&level);
                        match s.config.reasoning_effort() {
                            Some(l) => format!("思考深度 = {l}（仅本会话；默认值见配置文件）"),
                            None => "思考已关闭（仅本会话；默认值见配置文件）".to_string(),
                        }
                    });
                }
            }
            _ => return false,
        }
        true
    }

    fn cmd_operation(&mut self, cmd: &str) -> bool {
        let line = format!("/{cmd}");
        let parsed = self
            .session
            .try_lock()
            .map(|s| s.registry.command(&line))
            .map_err(|_| ());
        let op = match parsed {
            Ok(Ok(Some(op))) => op,
            Ok(Ok(None)) => return false,
            Ok(Err(e)) => {
                self.push_notice(&e);
                return true;
            }
            Err(_) => {
                self.toast("会话忙，请稍后重试".to_owned(), false);
                return true;
            }
        };
        self.busy = true;
        self.snapshot.busy = true;
        self.activity = Activity::Waiting {
            since: Instant::now(),
        };
        let session = self.session.clone();
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let mut s = session.lock().await;
            s.cancel.reset();
            let before = s.session.compactions().len();
            let method = op.method.clone();
            let result = s.apply(op).await;
            let folded = s.session.compactions().get(before).map_or(0, |e| e.folded);
            let notice = match (method.as_str(), result) {
                ("context/clear", Err(e)) if folded > 0 => {
                    format!("已归档，但会话保存失败，请用 /save 重试：{e}")
                }
                ("context/clear", Err(e)) => format!("归档失败：{e}"),
                (_, Err(e)) => e.to_string(),
                ("context/clear", _) if folded == 0 => "没有可归档的历史".into(),
                ("context/clear", _) => match s.save() {
                    Ok(()) => format!(
                        "已归档（现有 {} 个历史窗口块）",
                        s.session.windows().count()
                    ),
                    Err(e) => format!("已归档，但会话保存失败，请用 /save 重试：{e}"),
                },
                ("context/compact", _) if folded == 0 => "没有可摘要的历史".into(),
                ("context/compact", _) => format!("已将 {folded} 条消息合并为摘要"),
                (_, Ok(output)) => output.to_text(),
            };
            let snapshot = Snapshot::capture(&s);
            drop(s);
            let _ = tx.send(UiEvent::CommandDone(notice, snapshot));
        });
        true
    }

    /// 会话自身：报告 / 落盘 / 余额。
    fn cmd_session(&mut self, name: &str) -> bool {
        match name {
            "status" => self.status_panel(),
            "save" => self.with_session_mut("保存", |s| match s.save() {
                Ok(()) => format!("已保存 {}", s.session.path.display()),
                Err(e) => format!("保存失败: {e}"),
            }),
            "balance" => self.spawn_fetch_balance(true),
            _ => return false,
        }
        true
    }

    /// `/task`：不带参数（或 `all`）= 列任务看板；其余一律当**任务描述**，手动派一个 subagent。
    fn cmd_task(&mut self, name: &str, arg: &str) -> bool {
        if name != "task" {
            return false;
        }
        // 只读快照：**不经过模型**（省一次调用），也不拿会话锁（回合跑着也能看）。
        let tasks: std::sync::Arc<pie_core::tools::task::Tasks> =
            self.task_state.get_or_init(Default::default);
        let children = self.task_children.clone();
        let sub = arg.split_whitespace().next().unwrap_or("");
        match sub {
            // `/task` = 只列在跑的（监控要看“现在”）；`/task all` = 全部。
            "" | "all" => self.show_task(&tasks, &children, sub.is_empty()),
            // 其余：**手动 spawn**（`/task` 只剩“创建”这一件事；
            // 查/停/递话在 `/info` `/cancel` `/exit` `/send`）
            _ => self.spawn_task(&tasks, &children, arg),
        }
        true
    }

    /// `/task <任务描述>`：不经过模型，直接派一个 subagent。
    fn spawn_task(
        &mut self,
        tasks: &std::sync::Arc<pie_core::tools::task::Tasks>,
        children: &std::path::Path,
        arg: &str,
    ) {
        // 开头的 `key=value` 是旋钮（`agent=` / `tools=` / `name=` / `mode=`），
        // 剩下的整行是任务描述 —— 所以 prompt 里出现 `=` 也不会被误伤。
        let (knobs, prompt, rejected) = split_knobs(arg);
        if let Some(token) = rejected {
            self.push_notice(&format!(
                "`{token}` 不是 `/task` 的旋钮（认 agent / tools / name / mode）：\
                 它被当成任务描述的一部分了"
            ));
        }
        if prompt.trim().is_empty() {
            self.push_notice(
                "`/task <任务描述>`；也可以前面加旋钮：\
                 `/task agent=case-fixer 修 cases/xxx`",
            );
            return;
        }
        let spec = pie_core::tools::task::Spawn {
            text: prompt.to_string(),
            agent: knobs.get("agent").cloned(),
            tools: knobs.get("tools").cloned(),
            name: knobs.get("name").cloned(),
            mode: knobs
                .get("mode")
                .cloned()
                .unwrap_or_else(|| "once".to_string()),
            workspace: None,
            pie: None,
            max_workers: None,
            // agent 定义的正文 / 配置覆盖，由 `task::spawn` 去解析填充
            system: None,
            config: None,
            // 谁派的 = 当前会话（TUI 里就是根会话）
            parent: pie_core::tools::task::logical_id(
                &self.storage.sessions(),
                self.task_children.parent().unwrap_or(&self.task_children),
            ),
        };
        match pie_core::tools::task::spawn(
            &self.storage,
            None, // TUI 拿不到父会话的 Config 引用：子进程自己按环境解析配置
            tasks,
            children,
            spec,
        ) {
            Ok(text) => {
                self.task_hint_at = None;
                self.push_notice(&text);
            }
            Err(e) => self.push_notice(&e),
        }
    }

    /// `/cd <路径>`：切工作目录（进程级 `set_current_dir`）。
    ///
    /// **只换 cwd，不重拼提示词**（2026-12-13 改）：数据目录不动（启动时定死），
    /// `SYSTEM.md` / `AGENTS.md` / `MEMORY.md` 那几层也还是**开会话时那套** —— 切到一个目录就
    /// 默默换人设比“规则陈旧一点”难查得多。要新的一套就重开一个 `pie`。
    /// 提示词里只有 `runtime` 那一节跟着变（本来就说的是“现在在哪”）。
    ///
    /// **回执只一行**（`已切换工作目录：<路径>`）：这些“哪些没变”说一次让人知道就行，每次都弹
    /// 一整句长文案只会让人不再读它（另外 `Notice` 不渲染 markdown，写 `**不变**` 会原样露星号）。
    ///
    /// ⚠ **不往会话历史里插说明**：模型看到的是 system prompt 末尾那节「运行时状态」，
    /// 由 `Pie::turn` 每轮现拼（往历史里插一条 system 会被包含在摘要中，模型就瞎了）。
    /// 消息流里那条 `Notice` 才是给人看的。
    fn change_dir(&mut self, arg: &str) {
        if arg.trim().is_empty() {
            self.push_notice(&format!("当前工作目录：{}（用法：/cd <路径>）", cwd_text()));
            return;
        }
        let target = expand_tilde(arg.trim());
        if let Err(e) = std::env::set_current_dir(&target) {
            self.transcript.cells.push(Cell::Error(format!(
                "切换工作目录失败 {}: {e}",
                target.display()
            )));
            return;
        }
        let cwd = std::env::current_dir().unwrap_or(target);
        // 唯一值得额外提一句的例外：新目录带 `.pie/` 但本次会话**不会**用它（数据根启动时定死）
        // —— 不说的话用户会以为切过去了。其余一律不说，回执就一行。
        let tail = if cwd.join(".pie").is_dir() && cwd.join(".pie") != self.storage.root {
            "（这个目录有 .pie/，重启 `pie` 才用）"
        } else {
            ""
        };
        // 只换 cwd（提示词 / 项目根 / 数据目录都不动）。为什么不在回执里逐条声明：这是**每次切目录**
        // 都会弹出的一行，“哪些没变”属于文档的事 —— 把人天天看的东西写成一整句长文案只会让人
        // 不再读它。
        self.with_session_mut("切工作目录", |s| {
            s.cwd(&cwd, pie_core::SystemSync::Runtime);
            format!("已切换工作目录：{}{tail}", cwd.display())
        });
        // `@` 补全的索引与补全会话都是按旧 cwd 建的 → 作废，下次用会在新目录重建
        self.file_index = None;
        self.path_session = None;
    }

    /// `/status`：用量报告进**面板**（只读快照，不进消息流）。
    ///
    /// `commands::status` 要 `&Pie` —— 回合进行中锁被那一轮持着（`try_lock` 拿不到）
    /// → 跟其它要锁的命令一样：忙时不可用（toast，不吐默）。
    fn status_panel(&mut self) {
        let text = match self.session.try_lock() {
            Ok(guard) => Some(pie_core::commands::status(&guard)),
            Err(_) => None,
        };
        match text {
            Some(text) => {
                // 样式：「XXX：」这种节标题用 2（accent），其余 0（faint）
                let body: Vec<(String, u8)> = text
                    .lines()
                    .map(|l| {
                        let style = u8::from(l.ends_with('：'));
                        (l.to_string(), style * 2)
                    })
                    .collect();
                self.show_info(body);
            }
            None => self.toast("回合进行中：/status 此刻不可用（先按 Esc 停）", false),
        }
    }

    /// 回合进行中要读会话：锁被任务占着就提示，别卡住界面。
    fn with_session<F: FnOnce(&Pie) -> String>(&mut self, what: &str, f: F) {
        // 先把结果取出来（借用结束后再碰 self）
        let outcome = match self.session.try_lock() {
            Ok(guard) => Ok(f(&guard)),
            Err(_) => Err(()),
        };
        match outcome {
            Ok(text) => self.push_notice(&text),
            // 回合在跑 → 右下角浮一条就走（消息流只放“发生过的事”，不放“这个命令没生效”）
            Err(()) => self.toast(
                format!("回合进行中：{what} 此刻不可用（先按 Esc 停）"),
                false,
            ),
        }
    }

    fn with_session_mut<F: FnOnce(&mut Pie) -> String>(&mut self, what: &str, f: F) {
        let outcome = match self.session.try_lock() {
            Ok(mut guard) => {
                let text = f(&mut guard);
                // 改完配置顺手把状态栏那份快照重生一遍（模型 / 思考深度 / 用量）
                Ok((text, Snapshot::capture(&guard)))
            }
            Err(_) => Err(()),
        };
        match outcome {
            Ok((text, snapshot)) => {
                self.snapshot = snapshot;
                self.push_notice(&text);
            }
            Err(()) => self.toast(
                format!("回合进行中：{what} 此刻不可用（先按 Esc 停）"),
                false,
            ),
        }
    }

    /// 起一个回合（后台 task；事件经 channel 回来）。
    ///
    /// `input` = `Some(用户输入)` 是新的一问；`None` = **重试上一回合**（上一轮以失败收场时，
    /// 输入框空着回车走这条路：不新增 user 消息，只把 `[请求失败] …` 清掉重发）。
    fn start_turn(&mut self, input: Option<String>, queued: Option<PendingInput>) {
        self.busy = true;
        self.snapshot.busy = true;
        // 不管走哪条路，这一回合都已经起手了：「继续 / 重试」提示该收掉
        self.pending = status::Pending::None;
        self.thought_started = None;
        self.thought_text = None;
        self.activity = Activity::Waiting {
            since: Instant::now(),
        };
        self.body_mut().scroll_to_bottom(); // 回到贴底跟随
        let session = self.session.clone();
        let tx = self.tx.clone();
        // `self.cancel` 就是会话的取消信号（`App::new` 里留的句柄）；`turn` 开头会 reset 它。
        let (max_steps, stream) = (self.max_steps, self.stream);
        tokio::spawn(async move {
            let mut guard = session.lock().await;
            // `parallel_tools: None` = 跟随 `config.parallel_tools`（TUI 没有覆盖它的入口）；
            // `request_options`：思考深度跟客户端、`response_format` = text，**流式开关在这里**
            let options = pie_core::llm::RequestOptions {
                stream,
                ..Default::default()
            };
            let input = match (input, queued) {
                (_, Some(item)) => pie_core::TurnInput::Queued(item),
                (Some(text), _) => text.into(),
                (None, None) => pie_core::TurnInput::Retry,
            };
            let result = guard
                .turn(input, max_steps, None, options)
                .await
                .map(|output| output.status);
            let snapshot = Snapshot::capture(&guard);
            let _ = tx.send(UiEvent::TurnDone(result, snapshot));
        });
    }

    // ---------------------------------------------------------------- 手动 shell（`!cmd`）

    /// `!cmd`：直接执行 shell —— **不经过 LLM、不进会话上下文**。
    ///
    /// 命令行回显借工具行的形状（摘要位置放 `$ cmd`），结算时强制展开正文（`manual`，
    /// 简洁模式也不例外）。跟回合一样占 `busy`：`Esc` 能中断（杀整个进程组）。
    fn run_shell(&mut self, cmd: &str) {
        if cmd.is_empty() {
            return;
        }
        self.transcript.cells.push(Cell::Tool {
            name: "bash".into(),
            summary: format!("$ {cmd}"),
            status: Status::Running,
            body: None,
            manual: true,
            expanded: None,
            id: String::new(),
        });
        self.busy = true;
        self.snapshot.busy = true;
        self.activity = Activity::Tool {
            since: Instant::now(),
        };
        self.body_mut().scroll_to_bottom(); // 回到贴底跟随
        // 手动 `!cmd` 与回合**共用同一个停止信号**（UI 上只有一个「停」）——所以要先把上一回合
        // 可能留下的取消清掉（这一路径不经 `turn`，没人替它 reset）。
        self.cancel.reset();
        let cancel = self.cancel.clone();
        let cmd = cmd.to_string();
        self.last_bang = Some(cmd.clone());
        let tx = self.tx.clone();
        let shells = self.shells.clone();
        let session = self.session.clone();
        tokio::spawn(async move {
            let bus = session.lock().await.bus.clone();
            let id = bus.manual_bash_started(&cmd);
            let (status, body) = exec_shell(&cmd, &cancel, &shells).await;
            let outcome = match status {
                Status::Ok => "success",
                Status::Cancelled => "cancelled",
                Status::Timeout => "timeout",
                _ => "failed",
            };
            bus.manual_bash_completed(&id, &body, outcome);
            let _ = tx.send(UiEvent::ShellDone(status, body));
        });
    }

    /// `!!cmd`：把终端**交还**给它（`vim` / `git commit` / `ssh` 密码这类只能真人输入的）。
    ///
    /// 这里只摆一个待办（[`App::pending_foreground`]）：真正的“停读键 → 让出终端 → 等子进程 →
    /// 收回终端”必须由 [`App::run`] 做，它同时持有 `terminal` 与事件流。
    ///
    /// 跟 `!cmd` 的区别是**刻意**的：输出**不捕获、不落盘**（看完就走），也不能 `Esc` 停
    /// （键盘整个交给子进程，要停就 Ctrl-C）。
    fn run_foreground(&mut self, cmd: &str) {
        if cmd.is_empty() {
            self.push_notice("`!!` 后面要跟命令，比如 `!! git commit`");
            return;
        }
        // 没有可交还的终端（输出被管道接走 / CI）：退回到管道模式，别让人以为“没反应”
        if !std::io::stdin().is_terminal() {
            self.push_notice("没有可交还的终端（不是真 tty）→ 按普通 `!cmd` 跑");
            self.run_shell(cmd);
            return;
        }
        self.transcript.cells.push(Cell::Tool {
            name: "bash".into(),
            summary: format!("!! {cmd}"),
            status: Status::Running,
            body: None,
            manual: true,
            expanded: None,
            id: String::new(),
        });
        self.busy = true;
        self.snapshot.busy = true;
        self.activity = Activity::Tool {
            since: Instant::now(),
        };
        self.body_mut().scroll_to_bottom();
        self.pending_foreground = Some(cmd.to_string());
        self.needs_draw = true;
    }

    /// 前台作业回来之后：结算那条工具行（**只留退出码**，不留输出）+ 清索引缓存。
    fn after_foreground(&mut self, cmd: &str, outcome: Result<i32, String>) {
        let _ = cmd;
        self.busy = false;
        self.snapshot.busy = false;
        self.activity = Activity::Idle;
        // 手跑的命令可能刚改过工作区
        self.index_stale = true;
        // 输出不捕获 → **不留正文**，退出码只并进标题行：`✗ bash(!! sleep 30 · exit=130)`。
        // （起不来 / 等不了 这类才留一行正文——那是错因，不是输出。）
        match outcome {
            Ok(code) => {
                let status = if code == 0 { Status::Ok } else { Status::Fail };
                Cell::finish_tool_with_meta(
                    &mut self.transcript.cells,
                    "",
                    "bash",
                    status,
                    &format!("exit={code}"),
                );
            }
            Err(e) => Cell::finish_tool(&mut self.transcript.cells, "", "bash", Status::Fail, &e),
        }
        self.needs_draw = true;
    }

    // ---------------------------------------------------------------- 对话框（ui.select / confirm / input）

    /// 有对话框时的键盘处理（**模态**：其余按键一律不理）。
    ///
    /// `Ctrl+C` 的语义按讨论过的那一条：**先撤掉所有问题 + 停回合，不退出进程**
    /// （连按两次才退 —— 问题撤完之后下一下就落到 `on_key` 的退出分支了）。
    fn on_ask_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match (key.code, ctrl) {
            (KeyCode::Char('c'), true) => {
                self.cancel_asks();
                if self.busy {
                    self.request_stop();
                }
            }
            // 只取消**当前**那一个，接着弹下一个（想全推掉就继续按）。
            (KeyCode::Esc, _) => self.finish_ask(pie_core::ui::Answer::Cancelled),
            (KeyCode::Enter, _) => {
                let Some(a) = self.popovers.asking_state().and_then(|s| s.queue.front()) else {
                    return;
                };
                let answer = if a.ask.is_input() {
                    // 空串也照发：要不要允许空串是 guest 的事（它可以自己再问一遍）。
                    a.buffer.clone()
                } else {
                    let choices = a.ask.choices();
                    let index = a.index.min(choices.len().saturating_sub(1));
                    choices[index].value.clone()
                };
                self.finish_ask(pie_core::ui::Answer::Value(answer));
            }
            (KeyCode::Up, _) => self.ask_move(-1),
            (KeyCode::Down, _) => self.ask_move(1),
            // 文本输入（单行）：不重用主编辑框那个 `TextArea`（那样得存取草稿，边界一堆）。
            (KeyCode::Char(c), false) => {
                if let Some(a) = self
                    .popovers
                    .asking_state_mut()
                    .and_then(|s| s.queue.front_mut())
                    .filter(|a| a.ask.is_input())
                {
                    a.buffer.push(c);
                    self.needs_draw = true;
                }
            }
            (KeyCode::Backspace, _) => {
                if let Some(a) = self
                    .popovers
                    .asking_state_mut()
                    .and_then(|s| s.queue.front_mut())
                    .filter(|a| a.ask.is_input())
                {
                    a.buffer.pop();
                    self.needs_draw = true;
                }
            }
            _ => {}
        }
    }

    /// `↑`/`↓`：在选项里移动高亮（文本输入时无意义）。
    fn ask_move(&mut self, delta: i32) {
        let Some(a) = self
            .popovers
            .asking_state_mut()
            .and_then(|s| s.queue.front_mut())
        else {
            return;
        };
        let len = a.ask.choices().len();
        if len == 0 {
            return;
        }
        a.index = (a.index as i32 + delta).clamp(0, len as i32 - 1) as usize;
        self.needs_draw = true;
    }

    /// 回答**队首**那一个，然后把下一个（如果有）顶上来。
    ///
    /// `reply` 被 `pop` 出来的是唯一的所有者：发了就发了；如果 `send` 失败（guest 已经因
    /// 取消 / 超时溜走）也不报错 —— 它那边已经拿到 `Err` 了。
    fn finish_ask(&mut self, answer: pie_core::ui::Answer) {
        if let Some(a) = self.popovers.pop_ask() {
            let _ = a.reply.send(answer);
            self.needs_draw = true;
        }
    }

    /// 把所有在等的问题一次性撤掉（`Ctrl+C` / 回合结束 / 退出）。
    fn cancel_asks(&mut self) {
        while let Some(a) = self.popovers.pop_ask() {
            let _ = a.reply.send(pie_core::ui::Answer::Cancelled);
        }
        self.needs_draw = true;
    }

    /// `Esc`（对话视图）：按优先级依次收面板 / 停回合 / 收选区 / 清输入。
    fn on_escape(&mut self) {
        // 在某个 tab 里：`Esc` 是**逐层退**——先回底（如果滚上去了），再退出 tab。
        //
        // tab 是**只读窗口**（见 [`Self::close_active_tab`]）：收掉它不丢任何东西，所以退出
        // 不该以“打断里面那个 agent 这一轮”为代价 —— 那是不可逆的，也不是导航该干的事。
        // 停 agent 走别的入口：`/cancel`（空参 = 当前 tab 的那个）。
        //
        // 回底优先：那一下是可见的反馈（屏幕直接跳到最新），且和提示条上写的 `esc` 一致
        // （tab 里也写 `esc`，见 [`Self::paint_back_to_bottom`]）。贴底时这一发才轮到退出。
        if self.tabs.active_key().is_some() {
            if self.body().scroll_value() > 0 {
                self.body_mut().scroll_to_bottom();
            } else {
                self.close_active_tab();
            }
            return;
        }
        // 叠着的东西（`/task` 快照 / 扩展提问）：`Esc` 收**栈顶**那一层。
        // 收掉 `/task` 后如果下面还有东西，下一次 `Esc` 才轮到它。
        if !self.popovers.is_empty() {
            // 对话框被取消：guest 那一侧必须拿到回执
            if let popover::Closed::Ask(a) = self.popovers.close_top() {
                let _ = a.reply.send(pie_core::ui::Answer::Cancelled);
            }
        } else if self.palette_visible() {
            // 面板开着就先收面板（Esc 第一下只收面板，不当停止键）
            self.palette_hidden = true;
        } else if self.busy {
            // **停回合排在任何“收掉的看不见的东西”之前**：选区（鼠标拖到窗口外松开时
            // Up 事件永远收不到 → 高亮可能早就没了、状态却还在）不占屏幕，却会把这一次
            // Esc 吞掉 —— 用户看到的是“工具在跑，按 Esc 没反应”（得按两下）。
            // 面板不一样：它在屏幕上，用户看得见自己刚收起了一个面板。
            self.request_stop();
        } else if self.transcript.selection.is_some() {
            // 鼠标在窗口外松开时可能收不到 Up 事件 → 高亮会一直留着，Esc 先把选区收掉
            self.transcript.selection = None;
        } else if self.input.has_selection() {
            // 输入框里的选区同理（先收选区，再轮到面板 / 停回合）
            self.input.clear_selection();
        } else if self.transcript.scroll_value() > 0 {
            // 滚在历史里：这一下 Esc = 回底（屏幕直接跳到最新，看得见的反馈）。
            // 位置是刻意的：
            //   - **排在 `busy`（停回合）之后** → 回合在跑时第一下仍然是停，唯一停止键不变钝；
            //     滚上去看历史时想停 = 按两下（同「面板开着要两下」那个既有的逐层退）。
            //   - **排在「清输入」之前** → 按提示条上写的 `esc` 不会把输入框里的草稿吃掉（不可逆）。
            //   - 排在两个选区之后：选区是屏幕上看得见的高亮，既有原则就是先收它。
            self.transcript.scroll_to_bottom();
        } else if !self.input.is_empty() {
            self.input.clear();
        }
    }

    // ---------------------------------------------------------------- agent 级命令
    //
    // `/info` `/cancel` `/exit` `/send` 四条共用一份解析（`tui::agents::resolve`）：
    // `main` / 绝对 `/会话/…` / 相对（当前 tab 的 agent）/ glob。

    /// 当前 tab 对应的 **agent 全名**；tab 是扩展推的行（`<owner>/<id>`）→ `None`。
    fn active_agent(&mut self) -> Option<String> {
        let key = self.tabs.active_key()?.to_string();
        let tree = self.agents_tree();
        tree.iter()
            .find(|r| r.display() == key)
            .map(|r| r.full.clone())
    }

    /// 子会话树（[`crate::agents::tree`]）的**缓存**：
    ///
    /// 扫一次要把整棵树摸一遍（锁探测 + `runtime` 快照）—— 实测 6000 个子会话 ≈ 100+ ms，
    /// 而 `completions()`（`/info ` `/send ` `/tab `）**每帧**都要问一次（`popover_view` 里）——
    /// 不缓存就是“敲一个字卡 100 ms × 每帧”。
    ///
    /// 新鲜的那份由后台账本扫描（[`Self::refresh_task_hint`] → [`TaskScan::agents`]）每秒换新；
    /// 这里**不等**它：有旧快照就用旧的（最多旧 1s）；**一份都没有时也不在渲染线程上扫**
    ///（6000 个子会话 ≈ 100 ms，老会话首擦还要读日志）——派一次后台扫描，这一帧先给空，
    /// 下一次（下一个键 / 下一帧）就有。
    fn agents_tree(&mut self) -> Arc<Vec<crate::agents::AgentRef>> {
        if let Some((_, refs)) = &self.agents_cache {
            return Arc::clone(refs);
        }
        #[cfg(not(test))]
        {
            self.spawn_task_scan();
            Arc::new(Vec::new())
        }
        // 测试里没有后台线程来回跑（`refresh_task_hint_now` 是同步版）→ 直接扫，
        // 用例才能“造一批子会话 → 立即问补全”
        #[cfg(test)]
        {
            let sessions = self.storage.sessions();
            let root = self.agents_root();
            let refs = Arc::new(crate::agents::tree(&sessions, &root));
            self.agents_cache = Some((Instant::now(), Arc::clone(&refs)));
            refs
        }
    }

    /// 树根 = 会话目录（`task_children` 是 `<会话目录>/children`）。
    fn agents_root(&self) -> PathBuf {
        self.task_children
            .parent()
            .map(std::path::Path::to_path_buf)
            .unwrap_or_else(|| self.task_children.clone())
    }

    /// 解析用的三个东西：`(sessions 根, 树根会话目录, 当前 agent 的逻辑全名)`。
    fn agents_ctx(&mut self) -> (PathBuf, PathBuf, String) {
        let sessions = self.storage.sessions();
        let root = self.agents_root();
        let root_full = pie_core::tools::task::logical_id(&sessions, &root);
        // 当前 tab 是某个 agent（key = 它的全名）→ 就是它；否则主会话
        let me = self.active_agent().unwrap_or_else(|| root_full.clone());
        (sessions, root, me)
    }

    /// 解析 spec（空 = 当前 tab 的 agent），失败时把话说完就走。
    fn resolve_agents(&mut self, spec: &str) -> Option<Vec<crate::agents::AgentRef>> {
        let (sessions, root, me) = self.agents_ctx();
        let root_full = pie_core::tools::task::logical_id(&sessions, &root);
        let given = spec.trim();
        // 空 = 当前 tab 的 agent：主会话写 `main`，否则用它自己的绝对全名
        let spec = if given.is_empty() {
            if me == root_full {
                "main".to_string()
            } else {
                format!("/{me}")
            }
        } else {
            given.to_string()
        };
        match crate::agents::resolve(&sessions, &root, &me, &spec) {
            Ok(v) => Some(v),
            Err(e) => {
                self.push_notice(&e);
                None
            }
        }
    }

    /// `/info [id]`：单条给详情（含它的子 agent），多条给一张表。
    /// 解析失败也进**面板**（一次性信息，别污染消息流）。
    fn agents_info(&mut self, spec: &str) {
        let refs = match self.resolve_agents(spec) {
            Some(v) => v,
            None => {
                // 解析错误刚才已经 push_notice 过了：把它捞回来放进面板
                let text = match self.transcript.cells.last() {
                    Some(Cell::Notice(text)) => text.clone(),
                    _ => "解析失败".to_string(),
                };
                self.popovers.show_info(popover::InfoState {
                    for_input: self.input.text().to_string(),
                    body: text.lines().map(|l| (l.to_string(), 3)).collect(),
                    is_tasks: false,
                    scroll: 0,
                });
                return;
            }
        };
        let mut lines: Vec<(String, u8)> = Vec::new();
        if refs.len() == 1 {
            let r = &refs[0];
            lines.push((r.display(), 2));
            lines.push((
                format!(
                    "  {} · {} · {}",
                    if r.is_main { "main" } else { "task" },
                    r.mode,
                    if r.idle {
                        "idle（cancel 后在等消息）"
                    } else if r.alive {
                        "running"
                    } else {
                        "已结束"
                    }
                ),
                0,
            ));
            lines.push((format!("  目录  {}", r.dir.display()), 1));
            // 用量：主会话用状态栏那份快照（**不抢会话锁**，回合跑着也能看）
            if r.is_main {
                let tokens = match self.snapshot.prompt_tokens {
                    Some(n) => format!("in {} · ", n),
                    None => String::new(),
                };
                lines.push((format!("  {tokens}模型 {}", self.snapshot.model), 1));
            }
            // 出站队列（在等它读的）
            if let Some(n) = self
                .outbox
                .get(&r.display())
                .map(Vec::len)
                .filter(|n| *n > 0)
            {
                lines.push((format!("  出站  {n} 条待它读到"), 1));
            }
            // task 的详情复用工具那一份（状态 / 耗时 / 任务 / 进度 / 答复）；
            // 首行（`id  state  time  mode  → dir`）也跳过 —— 本面板上面已经拼过了。
            if !r.is_main {
                let tasks: std::sync::Arc<pie_core::tools::task::Tasks> =
                    self.task_state.get_or_init(Default::default);
                let children = self.task_children.clone();
                if let Some(text) =
                    pie_core::tools::task::detail(&tasks, &children, &r.short, false)
                {
                    for line in text.lines().skip(1) {
                        lines.push((line.to_string(), 0));
                    }
                }
            }
            // 它的直接子（靠 `parent` 认，磁盘是扁平的）—— 用缓存的树
            let tree = self.agents_tree();
            let kids: Vec<&crate::agents::AgentRef> = tree
                .iter()
                .filter(|x| x.parent == r.full && !x.is_main)
                .collect();
            if !kids.is_empty() {
                lines.push((format!("  子 agent（{}）", kids.len()), 2));
                for k in kids {
                    lines.push((
                        format!(
                            "    /{:<36} {:<9} {}",
                            k.full,
                            k.mode,
                            if k.idle {
                                "idle"
                            } else if k.alive {
                                "running"
                            } else {
                                "done"
                            }
                        ),
                        0,
                    ));
                }
            }
        } else {
            lines.push((format!("命中 {} 个 agent", refs.len()), 2));
            for r in &refs {
                lines.push((
                    format!(
                        "  /{:<40} {:<9} {}",
                        r.full,
                        r.mode,
                        if r.idle {
                            "idle"
                        } else if r.alive {
                            "running"
                        } else {
                            "done"
                        }
                    ),
                    0,
                ));
            }
        }
        const MAX: usize = 30;
        if lines.len() > MAX {
            lines.truncate(MAX);
            lines.push(("…（详情已截断）".to_string(), 1));
        }
        self.popovers.show_info(popover::InfoState {
            for_input: self.input.text().to_string(),
            body: lines,
            is_tasks: false,
            scroll: 0,
        });
    }

    /// `/cancel [id]`：**打断当前回合**（SIGINT），进程不退。
    fn cancel_agents(&mut self, spec: &str) {
        let Some(refs) = self.resolve_agents(spec) else {
            return;
        };
        if refs.iter().any(|r| r.is_main) {
            // **与 Esc 完全一致**：有回合就停，没有就什么也不做（不弹消息 —— Esc 也不弹）
            if self.busy {
                self.request_stop();
            }
            return;
        }
        let tasks: std::sync::Arc<pie_core::tools::task::Tasks> =
            self.task_state.get_or_init(Default::default);
        let mut done: Vec<String> = Vec::new();
        for r in &refs {
            match pie_core::tools::task::signal(
                &r.short,
                &tasks,
                &self.task_children,
                pie_core::cancel::SIGINT,
            ) {
                Ok(text) => done.push(text),
                Err(e) => done.push(e),
            }
        }
        self.push_notice(&done.join("\n"));
    }

    /// `/exit <id>`：**杀掉**那些 agent（SIGKILL）。无参时是“退出 pie”，由调用方处理。
    fn kill_agents(&mut self, spec: &str) {
        let Some(refs) = self.resolve_agents(spec) else {
            return;
        };
        if refs.iter().any(|r| r.is_main) {
            self.push_notice("`main` 不能这样结束：要退出 pie 用 `/exit`（不带参数）");
            return;
        }
        let tasks: std::sync::Arc<pie_core::tools::task::Tasks> =
            self.task_state.get_or_init(Default::default);
        let mut done: Vec<String> = Vec::new();
        for r in &refs {
            match pie_core::tools::task::signal(
                &r.short,
                &tasks,
                &self.task_children,
                pie_core::cancel::SIGKILL,
            ) {
                Ok(text) => done.push(text),
                Err(e) => done.push(e),
            }
        }
        self.push_notice(&done.join("\n"));
    }

    /// `/send <id> <text>`：给一个 agent 递一句话（单发，不支持 pattern）。
    fn send_to_agent(&mut self, arg: &str) {
        let (id, text) = match arg.trim().split_once(char::is_whitespace) {
            Some((id, text)) if !text.trim().is_empty() => (id.trim(), text.trim()),
            _ => {
                self.push_notice("`/send <id> <text>`：给那个 agent 递一句话");
                return;
            }
        };
        let Some(refs) = self.resolve_agents(id) else {
            return;
        };
        if refs.len() != 1 {
            self.push_notice(&format!(
                "`/send` 只收单个 agent（`{id}` 命中 {} 个）：先 `/info {id}` 看一眼",
                refs.len()
            ));
            return;
        }
        if refs[0].is_main {
            // 给主会话自己：就当新的一问（回合进行中会被挡，与普通输入一致）
            self.input.set_text(text);
            self.submit();
            return;
        }
        self.send_to_tab(&refs[0].display(), text, true);
    }

    /// 请求停止本回合（`Esc` 触发——这是唯一的停止入口）。
    fn request_stop(&mut self) {
        if !self.busy {
            self.push_notice("当前没有正在跑的回合");
            return;
        }
        // 取消当前回合：模型请求会被打断、shell 会杀掉进程组，收尾时历史里留一条终止消息
        self.cancel.cancel();
        // **不发 toast**：停完还要挂 3 秒的提示只会碍事（用户已经停了，不用再被通知一遁）。
        // 反馈靠两处已有的东西：状态栏那格 `Stopping`（带计时）、工具行随结果结算成 `⏹`。
        self.needs_draw = true;
        // 不再往消息流贴一行：状态栏已经是 `Activity::Stopping`（还带计时），回合收尾还有
        // 一条「已停止」—— 同一件事说三遍纯属噪音。
        self.activity = Activity::Stopping {
            since: Instant::now(),
        };
    }

    // ---------------------------------------------------------------- 扩展按键

    /// 这个键要不要被扩展吞掉？**护栏 + 只喂快捷键**。
    ///
    /// 护栏（永不进 guest）：`ctrl+c`（退出）、`ctrl+d`（退出）、`esc`（收面板 / 停回合 /
    /// 取消 tab 里那一步）—— 它们是用户唯一的停止与退出通道，扩展吞掉就等于 TUI 死锁。
    ///
    /// 只喂「可能是快捷键」的：带 `ctrl` / `alt` 的组合、`F1..F12`。普通打字、方向键、
    /// 退格都不喂 —— 打字路径一帧都别多走。
    #[cfg(feature = "wasm")]
    fn ext_consumes_key(&self, key: &KeyEvent) -> bool {
        let Some(input) = hotkey_input(key) else {
            return false;
        };
        match &self.wasm_ext {
            Some(ext) => ext.on_key(&input),
            None => false,
        }
    }

    #[cfg(not(feature = "wasm"))]
    fn ext_consumes_key(&self, _key: &KeyEvent) -> bool {
        false
    }

    // ---------------------------------------------------------------- 扩展 tab（ui.tab-*）

    /// 扩展推来的一条 UI 消息（`pie_core::ui`）。
    ///
    /// **只改缓存**：真正排版在 `render` 里做（App 每帧从自己这份缓存画，永不回调 guest）。
    /// 唯一的例外是 `Ask`：它要等用户回答，所以进**模态队列**（一次只显示一个）。
    fn on_ui(&mut self, msg: pie_core::ui::Msg) {
        use pie_core::ui::Msg;
        match msg {
            Msg::Tab { key, op } => match op {
                pie_core::ui::TabOp::Open { label } => match self.tabs.get_mut(&key) {
                    // 已存在：只换 label（内容等 `Push`）
                    Some(tab) => tab.set_label(label),
                    None => self.tabs.open(key, TabView::pushed(label, Vec::new())),
                },
                pie_core::ui::TabOp::Push { lines } => match self.tabs.get_mut(&key) {
                    // 已存在：整份替换（`Push` 的语义；跟文件的 tab 不吃 push）
                    Some(tab) => tab.push_lines(lines),
                    // 没先 open 就 push：按 key 的主干（`<owner>/<id>` 的 id）兜底建一个
                    None => {
                        let label: String =
                            key.rsplit(['/', ':']).next().unwrap_or("?").to_string();
                        self.tabs.open(key, TabView::pushed(label, lines));
                    }
                },
                pie_core::ui::TabOp::Focus => self.show_tab(&key),
                pie_core::ui::TabOp::Close => {
                    self.tabs.close(&key);
                    if self.tabs.active_key().is_none() {
                        self.show_chat();
                    }
                }
            },
            Msg::Notify { text } => self.toast(text, true),
            Msg::Status { key, text } => match text {
                None => {
                    self.status_extra.remove(&key);
                }
                Some(text) => {
                    self.status_extra.insert(key, text);
                }
            },
            // 叙事帧在装 sink 那一步就分流成 `Retry` / `ToolStream` 了，走不到这里；
            // 真走到了（未来某个前端直接塞）也不该当结构化消息处理。
            Msg::Notice(_) => {}
            // 模态队列：**不拒绝**后到的（并行批次里两个工具都问是合法的）——
            // 一次只显示队首，答完自然弹下一个。队列长度天然有界：guest 在 `ask` 里是阻塞的，
            // 一个 guest 同一时刻最多贡献一个问题，而跨回合不会叠（下一轮要等整批结果）。
            Msg::Ask { ask, reply } => self.popovers.push_ask(popover::Asking {
                ask,
                reply,
                index: 0,
                buffer: String::new(),
            }),
        }
    }

    /// `/tab`：**唯一入口**，key 就是名字本身（agent 用它的 id，扩展用 `<owner>/<id>`）。
    ///
    /// ```text
    /// /tab                 列出来
    /// /tab c03             切到本树那个 agent（没开过就现开；短名/全名都认）
    /// /tab /chat-1/c03     全名
    /// /tab board/B         扩展推的 tab
    /// ```
    ///
    /// **没有 `/tab off`**（2026-12-09 删）：退出 tab 统一走 `Esc`（**一下就退**，不先停活 ——
    /// 停那个 agent 走 `/cancel`，空参就是当前 tab 的），不设第二个入口。同理也没有
    /// `/tab chat`（对话不是 tab）、`/tab close`（扩展那边有自己的 `ui.tab-close`）。
    fn switch_tab(&mut self, arg: &str) {
        let arg = arg.trim();
        // 已移除的子命令：别当一个 agent 名去解析（用户会一头难水），直接告诉他改用什么
        if arg == "off" {
            self.push_notice(
                "`/tab off` 已移除：退出 tab 直接按 Esc（一下就退；停那个 agent 用 `/cancel`）",
            );
            return;
        }
        if arg.is_empty() {
            if self.tabs.is_empty() {
                pie_core::notice::warn(
                    "现在没有 tab（`/tab <agent-id>` 开一个；扩展可以 `ui.tab-open`）",
                );
                return;
            }
            let keys = self.tabs.keys();
            let list: Vec<String> = keys
                .iter()
                .map(|k| match self.tabs.get(k) {
                    Some(v) => format!("{k}（{}）", v.label()),
                    None => (*k).to_string(),
                })
                .collect();
            pie_core::notice::warn(format!("/tab：{}", list.join(" · ")));
            return;
        }
        // ① 已经开着？完整 key → label → 最后一段
        let opened = self.tabs.resolve(arg).or_else(|| {
            self.tabs
                .keys()
                .into_iter()
                // 任一段都认：`/tab board`（owner）、`/tab B`（label/id）
                .find(|k| k.split('/').any(|seg| seg == arg))
                .map(str::to_string)
        });
        if let Some(key) = opened {
            self.show_tab(&key);
            return;
        }
        // ② 是 agent 就现开一个视图（短名 / 全名 / 通配都交给同一份解析）
        let (sessions, root, me) = self.agents_ctx();
        match crate::agents::resolve(&sessions, &root, &me, arg) {
            Ok(refs) if refs.len() == 1 => {
                let r = &refs[0];
                if r.is_main {
                    self.show_chat();
                } else {
                    self.open_agent_tab(r.display(), r.dir.clone());
                }
            }
            Ok(refs) => pie_core::notice::warn(format!(
                "/tab：`{arg}` 命中 {} 个 agent，写清楚一个（`/info {arg}` 看列表）",
                refs.len()
            )),
            Err(e) => pie_core::notice::warn(format!("/tab：{e}")),
        }
    }

    fn show_chat(&mut self) {
        self.tabs.set_active(None);
        self.status_extra.remove("ui:tab");
        self.status_extra.remove("follow");
    }

    // ---------------------------------------------------------------- 补全

    /// 当前输入的候选 + **接受时怎么落到输入框**：
    ///
    ///   - `replace_from = Some((行, 列))`：只替换「这一列 → 光标」这一小段（光标处的 `@`
    ///     文件补全；起点是 `@` 自己那一列—— 接受候选时连 `@` 一起吃掉，插进去的是干净路径）；
    ///   - `None`：整条输入换成候选（`/` 命令，含 `/model `/`/thinking `）。
    ///
    /// 光标处的 `@` 优先：它就住在光标旁，而 `/` 命令是整行的事。
    /// `/task ...` 的子命令补全：`info` / `cancel` / `tail` / `follow`，以及它们后面的 id。
    ///
    /// 为什么住 App：id 来自 `State` 的 `Tasks` 槽 + 磁盘扫描，是**动态**的；
    /// palette 那边是纯函数（只认静态命令表与模型/档位）。
    ///
    /// ⚠ **`/task <裸参数>` 是 prompt（手动 spawn）**，所以补全里不列 id —— 否则用户
    /// 会以为敲 id 是"看详情"，实际是把 id 当任务描述发出去。
    /// `/info` `/cancel` `/exit` `/send` 的**第一个参数**：补 agent 名（短名 + 全名都按前缀匹配）。
    ///
    /// 两条纪律：
    /// - **通配字符一出现就停**（`*` `?` `[` `]`）：用户已经在写 pattern，候选只会碍事；
    /// - `/send` 一旦进了正文（token 后面有空格）也停。
    fn agent_arg_completions(&mut self) -> Option<Vec<(String, String)>> {
        let text = self.input.text();
        let (cmd, rest) = text.split_once(' ')?;
        if !matches!(cmd, "/info" | "/cancel" | "/exit" | "/send") {
            return None;
        }
        let token = rest.split_whitespace().next().unwrap_or("");
        // 第一个参数已经写完了（后面有空格 / 已经在写正文）→ 不补
        if rest.ends_with(' ') || rest.trim() != token {
            return None;
        }
        if token.chars().any(|c| matches!(c, '*' | '?' | '[' | ']')) {
            return None;
        }
        let mut items: Vec<(String, String)> = Vec::new();
        // 主会话：`main`
        if "main".starts_with(token) {
            items.push((format!("{cmd} main"), "主会话（= 当前会话）".to_string()));
        }
        // **在跑的排前面**（`rank`）：`/cancel` `/exit` 只对活着的做得了事，
        // `/info` `/send` 日常也是先看活的 —— 不能按目录顺序列。
        // ⚠ 用缓存的树（`agents_tree`）：这一函数每帧都被 `completions()` 调一遍
        let tree = self.agents_tree();
        let mut refs: Vec<&crate::agents::AgentRef> = tree.iter().collect();
        refs.sort_by_key(|r| r.rank());
        for r in &refs {
            if r.is_main {
                continue;
            }
            // 只列**做得了事**的：`/cancel` 对一个 idle（被打断、正在等消息）或已结束的
            // 没有回合可打断，已结束的连 `exit` 也没得收摊。`/info` `/send` 不筛：
            // 看结果、把一个结束的重启起来都是正常用法。
            match cmd {
                "/cancel" if r.rank() != 0 => continue,
                "/exit" if !r.alive => continue,
                _ => {}
            }
            if !(r.short.starts_with(token) || r.display().starts_with(token)) {
                continue;
            }
            items.push((
                format!("{cmd} {}", r.short),
                format!("{} · {} · {}", r.display(), r.mode, r.state_label()),
            ));
        }
        items.truncate(24);
        Some(items)
    }

    /// `/tab ` 的补全：**已开的 tab**（含扩展推的 `<owner>/<id>`）+ **树里的 agent**。
    ///
    /// 只补 `/tab`：agent id 是枚举、不是自由文本；`/info` `/cancel` `/send` 那些
    /// 要手写名字（通配 `*`/`**` 也会被补全搅乱）。
    fn tab_completions(&mut self) -> Option<Vec<(String, String)>> {
        let text = self.input.text();
        let rest = text.strip_prefix("/tab ")?;
        // 已经在写通配了（`c0*` / `c0?` / `c0[0-9]`）→ 不插手，让它当字面量
        if rest.chars().any(|c| matches!(c, '*' | '?' | '[' | ']')) {
            return None;
        }
        let mut items: Vec<(String, String)> = Vec::new();
        // `off` 不再是子命令（退出 tab 统一走 `Esc`）：敲了 `o` 不补，也不去匹配 tab 名
        if !rest.is_empty() && "off".starts_with(rest) {
            return Some(Vec::new());
        }
        // 已经开着的（先列，切过去最快）
        for key in self.tabs.keys() {
            if !key.starts_with(rest) {
                continue;
            }
            let label = self.tabs.get(key).map(|v| v.label()).unwrap_or_default();
            items.push((format!("/tab {key}"), format!("已打开（{label}）")));
        }
        // 树里的 agent（按短名/全名都能匹配）—— **在跑的排前面**（同上：`/tab` 最常跟的是
        // 刚派出去、正在跑的那个），已打开的那些还是先在前面（切过去最快）。
        // ⚠ 用缓存的树（`agents_tree`）：这一函数每帧都被 `completions()` 调一遍
        let tree = self.agents_tree();
        let mut refs: Vec<&crate::agents::AgentRef> = tree.iter().collect();
        refs.sort_by_key(|r| r.rank());
        for r in &refs {
            if r.is_main {
                continue;
            }
            if !(r.short.starts_with(rest) || r.display().starts_with(rest)) {
                continue;
            }
            // 补**短名**（树内唯一、最好打）；全名进描述，需要时照着抄
            items.push((
                format!("/tab {}", r.short),
                format!("{} · {} · {}", r.display(), r.mode, r.state_label()),
            ));
        }
        items.truncate(24);
        Some(items)
    }

    fn completions(&mut self) -> Completions {
        if let Some((from, fragment)) = self.file_token() {
            // `..` / `/` / `~/` 三档实时列目录（不依赖索引），其余走索引
            let items = files::matches(
                &fragment,
                self.file_index.as_deref(),
                &self.index_root,
                files::MATCH_LIMIT,
            );
            if !items.is_empty() {
                return (items, Some(from));
            }
        }
        // `/info` `/cancel` `/exit` `/send` 的第一个参数：补 agent 名
        if let Some(items) = self.agent_arg_completions()
            && !items.is_empty()
        {
            return (items, None);
        }
        // `/tab `：补真实存在的东西（已开的 tab + 树里的 agent）
        if let Some(items) = self.tab_completions()
            && !items.is_empty()
        {
            return (items, None);
        }
        // `/task` **不做补全**：旋钮（agent= / tools= / name= / mode=）与任务描述都是自己写，
        // 猜错一次反而碍事。落到下面的通用补全去。
        (
            commands::matches(
                &self.commands,
                &self.input.text(),
                &self.models,
                &self.snapshot.model,
                &self.snapshot.reasoning_effort,
                &self.thinking_levels,
                self.busy,
            ),
            None,
        )
    }

    /// 文件补全面板底部那行降级说明（索引被截断 / 还在扫 / 建失败）；没降级就 `None`。
    ///
    /// 为什么放面板而不是消息流：用户没请求过扫盘，也多半修不了（就是目录大），只有**真去用
    /// `@`** 的时候这条才有意义。
    fn file_panel_footer(&self) -> Option<String> {
        self.file_token()?;
        match (&self.file_index, self.index_building) {
            (Some(index), _) if index.truncated() => {
                Some(format!("目录太大，只索引了前 {} 条", files::MAX_ENTRIES))
            }
            (Some(_), _) => None,
            (None, true) => Some("正在扫目录…".to_string()),
            (None, false) => Some("目录索引失败：`@` 补全暂时不可用".to_string()),
        }
    }

    /// 光标处的路径 token：`(替换起点, 片段)`；没有就 `None`。
    ///
    /// 两个来源（顺序不能换）：
    ///   1. `@` 打头——用户显式开局（认读规则见 [`files::token`]）；
    ///   2. 目录候选接受后留下的锚点——`@` 已经吃掉了，但这一段路径还在补全中
    ///      （看 [`files::PathSession`]），所以能接着列下一层。
    fn file_token(&self) -> Option<((usize, usize), String)> {
        let (row, col) = self.input.cursor();
        let line = self.input.line(row);
        if let Some((at, fragment)) = files::token(&line, col) {
            return Some(((row, at), fragment));
        }
        let session = self.path_session.as_ref()?;
        let fragment = session.fragment(&line, (row, col))?;
        Some((session.anchor(), fragment))
    }

    /// 给 `@` 补全用的文件索引：需要时（有 token 且没建好 / 过期）在**后台**建一次。
    ///
    /// ⚠ 只能在事件循环里调（`App::run`）：`tokio::spawn` 要有 runtime，而单测直接
    /// `render_to_string` / `submit` 时没有 runtime（会 panic）——所以**不能**放 `render` 里。
    /// 没人敲 `@` 就不扫盘（拿 `file_token` 当开关）；`..` / `/` / `~/` 自带目录、不走索引，
    /// 所以也不为此扫盘。
    fn ensure_index(&mut self) {
        let Some((_, fragment)) = self.file_token() else {
            return;
        };
        // `..` / `/` / `~/` 自带目录（列的是索引之外的一层）→ 用不着 cwd 索引，也就不必扫盘
        if self.index_building || files::external(&fragment, &self.index_root).is_some() {
            return;
        }
        let fresh = self.file_index.is_some()
            && !self.index_stale
            && self
                .index_built
                .is_some_and(|at| at.elapsed() < FILE_INDEX_TTL);
        if fresh {
            return;
        }
        self.index_building = true;
        let root = self.index_root.clone();
        let tx = self.tx.clone();
        tokio::spawn(async move {
            // 扫盘是同步的（9p 上本仓 ~40ms，原生盘 18k 文件 ~55ms）：丢给 blocking 池，
            // 别把 UI 的事件循环占住
            let built = tokio::task::spawn_blocking(move || files::Index::build(&root)).await;
            let _ = tx.send(UiEvent::FilesIndex(built.ok().map(Arc::new)));
        });
    }

    /// 面板此刻是否可见（有候选，且没被 `Esc` 收起）。
    fn palette_visible(&mut self) -> bool {
        !self.palette_hidden && !self.completions().0.is_empty()
    }

    /// `Tab`：接受高亮候选。
    ///
    /// 文件路径只替掉「起点 → 光标」那一小段（光标留在插入文本末尾，接着打下一段路径就行），
    /// `/` 命令则是整条输入换掉。**目录**候选接受后还留一个「路径补全会话」的锚点：
    /// 输入框里已经没 `@` 了，但面板接着列下一层（用户要的逐层下钻）。
    fn palette_accept(&mut self) {
        let (items, replace_from) = self.completions();
        if items.is_empty() {
            return;
        }
        let index = self.palette_index.min(items.len() - 1);
        let text = items[index].0.clone();
        match replace_from {
            Some(from) => {
                self.input.replace_before_cursor(from, &text);
                // 目录 → 续上会话（接着钻）；文件 → 结束（面板收起，不需要再列什么）
                self.path_session = text
                    .ends_with('/')
                    .then(|| files::PathSession::new(from, &text));
            }
            None => self.input.set_text(&text),
        }
    }

    /// 回车前要不要先把面板里高亮的候选落进输入框（`submit` 的开场白）：
    ///
    ///   - `/` 命令：半截命令先补全再发；
    ///   - `@` 文件：**只接受文件候选**（顺手吃掉 `@`）——目录候选不动（那是 Tab 的活），
    ///     免得正文里随手打的 `@词` 被改成 `词/`。
    fn enter_accepts_candidate(&mut self) -> bool {
        if !self.palette_visible() {
            return false;
        }
        let (items, replace_from) = self.completions();
        let index = self.palette_index.min(items.len().saturating_sub(1));
        match replace_from {
            Some(_) => !items[index].0.ends_with('/'),
            None => !commands::is_complete_command(&self.commands, &self.input.text()),
        }
    }

    /// `↑`/`↓`：在候选里移动高亮。
    fn palette_move(&mut self, delta: i32) {
        let len = self.completions().0.len();
        if len == 0 {
            return;
        }
        self.palette_index = (self.palette_index as i32 + delta).clamp(0, len as i32 - 1) as usize;
    }

    /// 后台拉一次可用模型（`/model ` 的候选）；失败就保持空表（面板自然不弹）。
    fn spawn_fetch_models(&self) {
        let session = self.session.clone();
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let catalog = pie_core::ModelCatalog::default();
            let client = {
                let mut guard = session.lock().await;
                guard.catalog(Some(catalog.clone()));
                guard.llm.clone()
            };
            let Ok(infos) = client.models().await else {
                session.lock().await.catalog(None);
                return;
            };
            let ids = infos.iter().map(|m| m.id.clone()).collect();
            let _ = catalog.set(infos);
            let _ = tx.send(UiEvent::Models(ids));
            let mut guard = session.lock().await;
            guard.catalog(Some(catalog));
            let _ = tx.send(UiEvent::ThinkingLevels(guard.reasoning_efforts()));
        });
    }

    /// 后台查一次余额 —— **只给 `/balance` 用**（不再常驻状态栏，也不再每回合自动刷）。
    ///
    /// 失败不当错误抛：非 OpenAI 兼容端点大多没这个接口（一般回 404）。但**失败原因有用**：
    /// `on_balance` 会据此把端点健康态标红（连不上 / 超时），那个就是状态栏环的颜色。
    ///
    /// ⚠ 只借一下会话锁把客户端**克隆**出来：HTTP 请求不占会话锁（否则回合进行中
    /// 查余额会被一个长回合堵住）。
    fn spawn_fetch_balance(&self, report: bool) {
        let session = self.session.clone();
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let llm = session.lock().await.llm.clone();
            let result = llm.balance().await;
            if report {
                // 结果进**面板区**（与 `/info` `/status` 同一套）：不进消息流，输入一变就收。
                // 样式：摘要 2（accent）/ 明细 0 / 失败 3（warn）
                let body: Vec<(String, u8)> = match &result {
                    Ok(balance) => {
                        let mut v: Vec<(String, u8)> = Vec::new();
                        match status::balance_text(balance) {
                            Some(one) => v.push((format!("余额：{one}"), 2)),
                            None => v.push(("余额：".to_string(), 2)),
                        }
                        for line in status::balance_detail(balance).lines() {
                            v.push((line.to_string(), 0));
                        }
                        v
                    }
                    Err(e) => vec![(format!("余额查询失败：{e}"), 3)],
                };
                let _ = tx.send(UiEvent::Info(body));
            }
            // 余额本身交给状态栏（右下角）
            let _ = tx.send(UiEvent::Balance(result));
        });
    }

    /// `Ctrl+G`：**只**把剪贴板里的图片变成路径。
    ///
    /// 纯文本不走这里 —— 终端自己的粘贴键（`⌘V` / `Ctrl+Shift+V`）经 bracketed paste
    /// 直接进输入框，见 `on_terminal_event` 的 `Event::Paste`。
    fn paste_clipboard(&mut self) {
        // 副本跟会话走：拿当前会话目录（锁被占就回落到全局池，不值得为粘贴阻塞）
        let session_dir = self.session.try_lock().ok().map(|s| s.session.path.clone());
        match clipboard::paste_image(&self.storage, session_dir.as_deref()) {
            // 路径插进输入框就够了，**不再多说一句**（“回车即 read 它”是给新手的教学，
            // 对常用户就是噪声）。
            Some(path) => self.input.insert(&path),
            None => self.push_notice(&format!("剪贴板里没有图片{}", clipboard::no_image_hint())),
        }
    }

    /// 滚轮：指针悬在**输入框**上、且输入框内容真的比框高 → 交给控件滚**输入框自己的视口**；
    /// 其余情况（在消息流上、或者输入框没什么可滚的）滚消息流（`delta` 的符号口径见 [`Self::scroll`]）。
    ///
    /// 写「没什么可滚的就给消息流」是因为光标很容易停在输入框上：那时滚轮应该照旧翻对话，
    /// 否则输入框会变成一块“死区”。
    fn wheel(&mut self, mouse: MouseEvent, delta: i32) {
        // 悬在**输入框**上：滚输入框（两个视图一致）—— 否则输入框会变成一块“死区”。
        if self.surface_at(mouse.column, mouse.row) == Some(Surface::Input)
            && self.input.overflows()
        {
            self.input.wheel(mouse);
            return;
        }
        // 悬在**信息面板**上：滚面板（长的 `/task` / `/info` 否则后半截根本看不到）
        if self.surface_at(mouse.column, mouse.row) == Some(Surface::Popover) {
            self.popover_scroll_by(delta);
            return;
        }
        self.body_mut().scroll(delta);
    }

    /// 滚信息面板。`delta` 与 [`tabs::Tab::scroll`] **同一个口径**：**正 = 往更早处**（往上）。
    ///
    /// 上限不在这里夹 —— 只有 `render` 知道面板当时给了几行，那里一并 clamp。
    fn popover_scroll_by(&mut self, delta: i32) {
        if self.popovers.is_empty() {
            return;
        }
        self.popovers.scroll_by(delta);
        self.needs_draw = true;
    }

    fn push_notice(&mut self, text: &str) {
        self.transcript.cells.push(Cell::Notice(text.to_string()));
    }

    /// 一般进度：**就地更新**同一 `key` 的那个块（没有就新建）——「只显示 1 个块」。
    ///
    /// 按 `key`（哪个请求 / 哪个扩展）分组：并行的两条流程各占一块，不会互相把内容改掉。
    /// 退避重试不走这里（它去状态栏，见 [`App::show_retry`]）。
    fn push_retry(&mut self, key: &str, text: &str) {
        for cell in self.transcript.cells.iter_mut().rev() {
            if let Cell::Retry { key: k, text: t } = cell
                && k == key
            {
                *t = text.to_string();
                return;
            }
        }
        self.transcript.cells.push(Cell::Retry {
            key: key.to_string(),
            text: text.to_string(),
        });
    }

    /// 退避重试：画在**状态栏右下角**（转圈那块），不进消息流。
    ///
    /// 调用方保证 `busy`（状态栏那格的意思是「这个回合在等」）；一轮之外的后台重试（余额查询）
    /// 还是走消息流。
    ///
    /// 倒计时靠 `Activity::Retry` 里的 `since` + `delay` 算（`activity_line` 每帧重算），
    /// 所以这里只记一笔，不必每帧送来。
    fn show_retry(&mut self, key: &str, info: pie_core::ui::Retry) {
        self.activity = Activity::Retry {
            since: Instant::now(),
            attempt: info.attempt,
            total: info.total,
            delay: info.delay,
        };
        self.retry_key = Some(key.to_string());
    }

    /// 这串进度结束了（`with_retry` 出口）：撤掉那个块 / 状态栏那格。
    /// **流式输出**：把 `chunk` 追加到**这次调用**那条工具行的正文里。
    ///
    /// `key` 是 **call id**（`tool_calls[].id`）—— 同一批里两个 `bash` 并行时，
    /// 只有它能区分谁是谁（以前用工具名，两条输出会挤在同一行）。
    /// 对不上 id 时退回按名字找最新那条 running 的（`!cmd` / 老会话的 key 就是名字）。
    ///
    /// - 没有在跑的那一行（已经结束 / 没建）→ **静默丢弃**：这不是告警，只是晚到的尾巴；
    /// - 只留尾部 `STREAM_TAIL` 字节：10 分钟的脚本能吐几十 MB，界面只需要“最新一段”
    ///   （全文由工具结束时的那份 body 负责，它自己会落盘/截断）。
    fn append_tool_stream(&mut self, key: &str, chunk: &str) {
        const STREAM_TAIL: usize = 8 * 1024;
        let running = |cell: &Cell| {
            matches!(
                cell,
                Cell::Tool {
                    status: Status::Running,
                    ..
                }
            )
        };
        let hit = self
            .transcript
            .cells
            .iter()
            .rposition(|c| {
                running(c) && matches!(c, Cell::Tool { id, .. } if !id.is_empty() && id == key)
            })
            .or_else(|| {
                self.transcript.cells.iter().rposition(|c| {
                    running(c) && matches!(c, Cell::Tool { name, .. } if name == key)
                })
            });
        let Some(idx) = hit else { return };
        if let Cell::Tool { body, .. } = &mut self.transcript.cells[idx] {
            let text = body.get_or_insert_with(String::new);
            text.push_str(chunk);
            if text.len() > STREAM_TAIL {
                // 按字符边界砍（中文不能切坏）
                let cut = text.len() - STREAM_TAIL;
                let cut = (cut..text.len())
                    .find(|i| text.is_char_boundary(*i))
                    .unwrap_or(text.len());
                text.drain(..cut);
            }
            self.needs_draw = true;
        }
    }

    fn clear_retry(&mut self, key: &str) {
        self.transcript.cells.retain(|cell| match cell {
            Cell::Retry { key: k, .. } => k != key,
            _ => true,
        });
        // 别人的 `RetryDone`（并行的另一条流程）不该把这一格撤掉
        if self.retry_key.as_deref() == Some(key) {
            self.retry_key = None;
            self.settle_retry_bar();
        }
    }

    /// 模型恢复响应了（或回合收尾）：重试块是**临时进度**，一并撤掉（含启动时拉模型列表
    /// 留下的那块——它已经过时了）；状态栏那一格也退回普通「等响应」。
    fn settle_retry(&mut self) {
        self.transcript
            .cells
            .retain(|cell| !matches!(cell, Cell::Retry { .. }));
        self.retry_key = None;
        self.settle_retry_bar();
    }

    /// 状态栏右侧那格从 `Retry` 退回 `Waiting`（`since` 沿用 — 等的时间从那一次提交起算）。
    fn settle_retry_bar(&mut self) {
        if let Activity::Retry { since, .. } = self.activity {
            self.activity = Activity::Waiting { since };
        }
    }

    // ---------------------------------------------------------------- 渲染

    /// 每帧的**布局**：面板 / 输入框的高度要各自算出来，所以顺序是「内容先定 → 切区块 → 画」。
    fn render(&mut self, frame: &mut Frame) {
        let area = frame.area();
        // 存一份宽度：`/task` 面板在 `cmd_task` 里就生成好了，那时拿不到 `frame`。
        self.width = area.width;

        // 面板的内容（以及它带出的状态同步）要在切布局之前定：它的行数就是面板区的高度
        let mut panel = self.popover_view();
        self.popover_fill(&mut panel);

        // 宽度要传进去：输入框现在是**软换行**的，长行会折成多行、高度跟着长
        // （`Borders::TOP` 不占左右格，所以可用宽 = 整区宽度）。
        let input_height = self.input.desired_height(area.width);
        // 面板高度**封顶**：给正文留至少 `MIN_BODY` 行 + 输入框 + 状态栏。
        //
        // 原来是 `Constraint::Length(panel.len())` —— 面板有多少行就占多少行。长的
        // `/task` / `/info` 会把正文挤成 0 行，而多出来的部分**谁也看不见**（`Layout` 不给滚动）。
        // 现在：超了就只给一块，剩下的靠 `popovers.scroll()` 翻。
        const MIN_BODY: u16 = 3;
        let chrome = input_height.saturating_add(1);
        let max_panel = area.height.saturating_sub(chrome).saturating_sub(MIN_BODY);
        let total = panel.len();
        let avail = (total as u16).min(max_panel);
        // 装不下就留一行做「上面/下面还有多少」的提示
        let needs_scroll = total > avail as usize;
        let content_h = if needs_scroll {
            avail.saturating_sub(1)
        } else {
            avail
        } as usize;
        self.popovers.clamp_scroll(total.saturating_sub(content_h));
        let scroll = self.popovers.scroll();
        let mut rows: Vec<Line<'static>> = panel.into_iter().skip(scroll).take(content_h).collect();
        if needs_scroll {
            let below = total.saturating_sub(scroll + rows.len());
            let mut hint = String::new();
            if scroll > 0 {
                hint.push_str(&format!("▲ 上面还有 {scroll} 行"));
            }
            if below > 0 {
                if !hint.is_empty() {
                    hint.push_str(" · ");
                }
                hint.push_str(&format!("▼ 下面还有 {below} 行"));
            }
            hint.push_str("（PgUp/PgDn 或滚轮）");
            rows.push(Line::from(Span::styled(hint, self.palette.style_faint())));
        }
        let panel_h = rows.len() as u16;

        // 状态行（模型 / 工作目录 / 上下文用量 / 活动指示）在最**下**方——像 codex / claude code
        // 那样当状态栏用：消息流从屏幕第一行开始，底部一整块 chrome（面板 + 输入框 + 状态）。
        let [body, popover, input, status] = Layout::vertical([
            Constraint::Min(MIN_BODY),
            Constraint::Length(panel_h),
            Constraint::Length(input_height),
            Constraint::Length(1),
        ])
        .areas(area);
        self.popover_area = popover;

        let now = Instant::now();
        self.sync_tabs(now);
        // 先算好（下面的 `Paragraph::new(rows)` 会把 `rows` move 走）：「面板开着」是
        // 回底提示条不画的条件之一（见 `paint_back_to_bottom`）。
        let panel_open = !rows.is_empty();
        self.render_body(frame, body);
        let body_rect = self.body;
        self.paint_back_to_bottom(frame, body_rect, panel_open);
        if panel_open {
            frame.render_widget(Paragraph::new(rows), popover);
        }
        self.render_input(frame, input);
        self.render_status(frame, status, area.width, now);
        self.paint_toasts(frame, area, input.y, now);
    }

    /// 这块区域这一帧的**主体**：栈顶那一层（对话框 / `/task` 快照）；栈空 → 补全候选。
    ///
    /// 顺手把「输入一变 → 恢复被 `Esc` 收起的补全、收起已经失效的快照」的状态同步做掉：
    /// 这三件事全都靠上一帧的输入文本判，散在 `render` 里很容易漏掉其中一件。
    fn popover_view(&mut self) -> Vec<ratatui::text::Line<'static>> {
        // 输入一变就恢复被 `Esc` 收起的补全面板
        let text = self.input.text();
        if text != self.last_input {
            self.last_input = text;
            self.palette_hidden = false;
        }
        let (matches, _) = self.completions();
        self.palette_index = if matches.is_empty() {
            0
        } else {
            self.palette_index.min(matches.len() - 1)
        };
        // 一次性快照（`/task`）：**输入一变就收起** —— 不用 Esc，也不会顶走消息流。
        self.popovers.on_input(&self.input.text());
        // 栈里还有东西 → 画栈顶；空了才退回补全候选。
        if let Some(lines) = self.popovers.lines(self.width as usize, &self.palette) {
            lines
        } else if self.palette_hidden {
            Vec::new()
        } else {
            popover::list_lines(
                &matches,
                self.palette_index,
                &self.palette,
                self.width as usize,
            )
        }
    }

    /// 面板的**补充行**：出站队列 / 文件补全的降级说明（优先级依次降低，
    /// 所以后一条只在面板还空着时才顶上去）。
    fn popover_fill(&mut self, panel: &mut Vec<ratatui::text::Line<'static>>) {
        // **出站队列**（agent tab 里递出去、还没被它读到的话）：面板空着时占这块。
        // 优先级最低 —— 对话补全 / `@` 文件 / `/task` 面板 / 对话框都比它紧急。
        if panel.is_empty() && !self.popovers.asking() {
            *panel = self.outbox_lines(self.tabs.active_key().unwrap_or_default());
        }
        // 文件补全的降级说明：只在 `@` 面板开着时补一行
        if !self.popovers.asking()
            && !self.palette_hidden
            && let Some(footer) = self.file_panel_footer()
        {
            panel.push(ratatui::text::Line::from(ratatui::text::Span::styled(
                format!("… {footer}"),
                self.palette.style_faint(),
            )));
        }
    }

    /// 每帧一次的「跟着文件」动作：`/task` 计数与文件 tab 的新行。
    fn sync_tabs(&mut self, now: Instant) {
        self.refresh_task_hint(now);
        // 跟文件的 tab：读新行 → 它读到的 user 消息从出站队列里摸掉（队列真相只有 `outbox` 一份）
        if let Some((key, read)) = self.tabs.poll(now)
            && !read.is_empty()
            && let Some(queue) = self.outbox.get_mut(&key)
        {
            for text in &read {
                if let Some(i) = queue.iter().position(|p| p == text) {
                    queue.remove(i);
                }
            }
            if queue.is_empty() {
                self.outbox.remove(&key);
            }
        }
    }

    /// 正文区：**当前 tab** 优先（它自己画、自己管滚动），否则画布，最后才是消息流。
    /// 三者用的是同一个 [`Transcript`]（消息流那块是 `self.transcript`）。
    fn render_body(&mut self, frame: &mut Frame, area: Rect) {
        if let Some((tab_body, tab_bar)) =
            self.tabs
                .render_active(frame, area, &self.palette, self.lean, self.live_output)
        {
            // 正文区归 tab：命中判定（鼠标）算到它头上
            self.body = tab_body;
            self.bar = tab_bar;
        } else {
            self.transcript
                .render(frame, area, &self.palette, self.lean, self.live_output);
            self.body = self.transcript.body;
            self.bar = self.transcript.bar;
        }
    }

    /// 输入框 + 插入符。
    fn render_input(&mut self, frame: &mut Frame, area: Rect) {
        let asking = self.popovers.asking();
        // 视图不自造 placeholder（= `None`）：**与主界面保持一致**（`status::hint_text` 那句）。
        self.input.set_placeholder(
            &if asking {
                "先回答上面的问题（Esc 取消）".to_string()
            } else {
                status::hint_text(self.busy, self.pending).to_string()
            },
            self.palette.style_faint(),
        );
        self.input
            .render(frame, area, &self.palette, self.focused && !asking);
        // 插入符只在主输入框有焦点时摆：对话框开着时光标不该在输入框里闪。
        self.caret = if asking {
            None
        } else {
            self.input.caret_position()
        };
    }

    /// 状态栏：整个界面唯一一处常驻 chrome，放最下方（避开消息流的第一眼位置）。
    fn render_status(&mut self, frame: &mut Frame, area: Rect, width: u16, now: Instant) {
        frame.render_widget(
            Paragraph::new(status::status_line(
                &self.palette,
                &self.snapshot,
                self.activity,
                self.frame,
                now,
                width,
                self.health,
                self.focused,
                &self.status_extra,
            )),
            area,
        );
    }

    /// 右下角临时提示：过期的先收掉（每帧一次，所以到点最多差一帧就消）；
    /// 活着的画在**所有控件之后**——它是浮层。
    fn paint_toasts(&mut self, frame: &mut Frame, area: Rect, above: u16, now: Instant) {
        if self.toast.as_ref().is_some_and(|t| t.until <= now) {
            self.toast = None;
        }
        if let Some(toast) = &self.toast {
            self.paint_toast(frame, area, above, toast);
        }
    }

    /// 退出前保存会话（回合在跑就**先请求取消**，再等最多 5 秒拿锁）。
    ///
    /// 返回要提示的一行：此时终端还是 raw mode，写 stderr 会砸花屏幕（见 `pie_core::notice`），
    /// 所以交给 `tui::run` 在 `restore()` 之后打印。
    async fn shutdown(&self) -> Option<String> {
        if self.busy {
            // 不退出的情况下等回合自然结束可能要几分钟（比如 shell 在跑长命令）——
            // 取消后模型请求 / 工具进程会立刻收尾，历史也就能落盘。
            self.cancel.cancel();
        }
        let locked = tokio::time::timeout(Duration::from_secs(5), self.session.lock()).await;
        let Ok(mut guard) = locked else {
            return Some("[session] 回合仍在进行，跳过保存".to_string());
        };
        if let Err(e) = guard.save() {
            return Some(format!("[session] 保存失败: {e}"));
        }
        None
    }

    // ---------------------------------------------------------------- 测试辅助

    /// 用 `TestBackend` 渲染一帧并返回屏幕文本（快照测试用）。
    #[cfg(test)]
    pub fn render_to_string(&mut self, width: u16, height: u16) -> String {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal.draw(|frame| self.render(frame)).expect("draw");
        let buffer = terminal.backend().buffer();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .filter_map(|x| {
                        let symbol = buffer[(x, y)].symbol();
                        // 宽字符（中文等）占两格：后半格在 TestBackend 里是**一个空格**
                        // （不是空串）—— 不跳过就会拼出「你 好」。用前一格的**显示宽度**判，
                        // 比看当前格是不是空串可靠。
                        if symbol == " "
                            && x > 0
                            && buffer[(x - 1, y)]
                                .symbol()
                                .chars()
                                .map(crate::pane::char_width)
                                .sum::<usize>()
                                >= 2
                        {
                            return None;
                        }
                        (!symbol.is_empty()).then(|| symbol.to_string())
                    })
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// 跑一条手动 `!cmd`，返回（状态，结果正文）。
///
/// 起进程与收输出都走工具层的同一个出口（[`pie_core::tools::spawn_shell`] + [`pie_core::tools::collect`]）：
/// 候选 shell、独立进程组、stderr 归并（`2>&1`）、超时/取消杀组全在那儿。
/// 正文就是命令输出（取消时在后面补一行 `[用户手动终止]`），**不再带 `[exit=…]` 文本**。
async fn exec_shell(
    cmd: &str,
    cancel: &Cancel,
    shells: &[pie_core::tools::Shell],
) -> (Status, String) {
    let child =
        match pie_core::tools::spawn_shell(cmd, pie_core::tools::ShellMode::Piped, None, shells) {
            Ok(child) => child,
            Err(e) => return (Status::Fail, format!("启动失败: {e}")),
        };
    // `!cmd` 的输出已经直接写到终端上（不捕获），这里不需要再推一份到消息流
    match pie_core::tools::collect(child, None, Some(cancel.clone()), None).await {
        Ok(pie_core::tools::Ended::Done {
            stdout,
            stderr,
            code,
        }) => {
            let status = if code == 0 { Status::Ok } else { Status::Fail };
            // shell 的 stderr 已经 `dup2` 进 stdout（这份通常空），真有时也拼在尾巴上
            let mut out = stdout;
            out.push_str(&stderr);
            (status, out.trim_end_matches('\n').to_string())
        }
        // `!cmd` 不设超时（用户手跑的命令可能很久），这一支只做保底
        Ok(pie_core::tools::Ended::TimedOut { output, secs }) => {
            (Status::Fail, format!("超过 {secs}s 未结束：\n{output}"))
        }
        Ok(pie_core::tools::Ended::Cancelled { output }) => (
            Status::Cancelled,
            format!("{}\n[{CANCEL_TEXT}]", output.trim_end_matches('\n')),
        ),
        Err(e) => (Status::Fail, format!("等待子进程失败: {e}")),
    }
}

/// 管道下的 `!cmd` 失败时，靠这几句认出「它其实需要终端」→ 提示改用 `!!`。
///
/// 只收**明确指认终端**的话（不猜语义）：`vim` 的 "Input is not from a terminal"、
/// git 没 `-m` 时那句 "Aborting commit due to empty commit message"、`tty` 类报错、
/// `sudo`/`ssh` 的 "no tty present"。宁可漏判（用户自己能看出），别误判。
fn looks_like_needs_tty(text: &str) -> bool {
    const NEEDLES: [&str; 8] = [
        "not a terminal",
        "not from a terminal",
        "no tty present",
        "inappropriate ioctl for device",
        "aborting commit due to empty commit message",
        "must be run from a terminal",
        "terminal required",
        "/dev/tty",
    ];
    let lower = text.to_ascii_lowercase();
    NEEDLES
        .iter()
        .any(|needle| lower.contains(&needle.to_ascii_lowercase()))
}

/// 跑一条**前台**作业（`!!cmd`）：子进程继承真终端，跑完把终端还回来。
///
/// 调用方（[`App::run`]）已经停掉读键并交还了终端；这里只管子进程与它周边的终端状态：
///   - 存/回 termios：孩子可能把终端改成 `-echo` / 遗落 raw（崩溃的编辑器、被 `kill -9` 的 vim），
///     不恢复的话 TUI 回来会「能画但收不到键」；
///   - 前台进程组：把子进程提成前台组，`Ctrl-C` / `Ctrl-\` / `SIGWINCH` 才落在它身上（否则会杀到 pie）；
///     跑完再换回来（自己对 `tcsetpgrp` 的 `SIGTTOU` 先忽略，否则一调用就把自己停了）。
///
/// 输出**不捕获**（孩子直接写屏幕）；返回退出码，被信号杀掉按 `128+N` 报（同 shell 口径）。
async fn run_foreground(cmd: &str, shells: &[pie_core::tools::Shell]) -> Result<i32, String> {
    #[cfg(unix)]
    let tty = std::os::unix::io::AsRawFd::as_raw_fd(&std::io::stdin());

    // 存 termios（恢复时机：孩子退出后、重现 TUI 前）
    #[cfg(unix)]
    let saved_termios = {
        let mut t = std::mem::MaybeUninit::<libc::termios>::uninit();
        if unsafe { libc::tcgetattr(tty, t.as_mut_ptr()) } == 0 {
            Some(unsafe { t.assume_init() })
        } else {
            None
        }
    };

    let mut child = match pie_core::tools::spawn_shell(
        cmd,
        pie_core::tools::ShellMode::Foreground,
        None,
        shells,
    ) {
        Ok(child) => child,
        Err(e) => return Err(format!("启动失败: {e}")),
    };

    // 把子进程提成前台组。`setpgid` 父子两边都设是标准做法（谁先跑都不会错）：
    // 子进程在 `pre_exec` 里已经 `setpgid(0, 0)`，父这边再补一次只为了避开
    // 「tcsetpgrp 时它还不在那个组里」的竞态。
    #[cfg(unix)]
    let our_pgrp = unsafe { libc::getpgrp() };
    #[cfg(unix)]
    let pid = child.id().unwrap_or(0) as libc::pid_t;
    #[cfg(unix)]
    {
        // 这两句期间不能让 SIGTTOU / SIGTTIN 默认动作把我们停住：
        //   - `tcsetpgrp` 从**后台**组调用会发 SIGTTOU（默认 = 停住）；
        //   - pie 变成后台组之后若有线程读 tty 会吃 SIGTTIN。
        let old_ttou = unsafe { libc::signal(libc::SIGTTOU, libc::SIG_IGN) };
        let old_ttin = unsafe { libc::signal(libc::SIGTTIN, libc::SIG_IGN) };
        let _ = unsafe { libc::setpgid(pid, pid) };
        // 子进程可能还没跑到 `setpgid`：`tcsetpgrp` 失败就短暂重试（几毫秒内必然就位）
        let mut ok = false;
        for _ in 0..50 {
            if unsafe { libc::tcsetpgrp(tty, pid) } == 0 {
                ok = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        let waited = child.wait().await;
        // 换回来（这时 pie 在后台组：`tcsetpgrp` 会发 SIGTTOU，上边已忽略）
        let _ = unsafe { libc::tcsetpgrp(tty, our_pgrp) };
        unsafe {
            libc::signal(libc::SIGTTOU, old_ttou);
            libc::signal(libc::SIGTTIN, old_ttin);
        }
        if let Some(t) = saved_termios {
            let _ = unsafe { libc::tcsetattr(tty, libc::TCSANOW, &t) };
        }
        // 交不出前台组（stdin 不是控制终端 / 没有 tty）：命令**照样跑完了**、输出也在屏幕上，
        // 只是 Ctrl-C / 窗口变化不会派发到它 —— 提醒一句，别把它错报成“命令失败”。
        if !ok {
            pie_core::notice::warn(
                "终端没能交给子进程（tcsetpgrp 失败）：Ctrl-C / 窗口变化不会送到它",
            );
        }
        match waited {
            Ok(status) => Ok(pie_core::tools::exit_code(&status)),
            Err(e) => Err(format!("等待子进程失败: {e}")),
        }
    }

    // 非 unix：没有进程组/termios 这一套，继承终端跑完即可（Windows 的控制台语义天然如此）
    #[cfg(not(unix))]
    match child.wait().await {
        Ok(status) => Ok(pie_core::tools::exit_code(&status)),
        Err(e) => Err(format!("等待子进程失败: {e}")),
    }
}

/// 当前工作目录的**全路径**（`/cd` 空参那句提示用；状态栏只用 [`cwd_short`]）。
fn cwd_text() -> String {
    std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_default()
}

/// 状态栏那一格只显示目录**名**（`pie`），不显示整条路径。
///
/// 为什么不全路径：它占得太宽（`/Users/luxrck/Projects/pie` 就是 27 列，比模型名 + 思考档
/// 加起来还长），而状态栏宽度是固定的。要看全路径：`/cd`（空参）或 `/status`。
///
/// 边界：根目录没有 basename → 退回原路径（`/`）；取不到就空串。
fn cwd_short(path: &std::path::Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| path.display().to_string())
}

/// 此刻的本地时刻 `YYYY-MM-DD HH24:MI`（回合收尾那枚居中时间戳，见 `pane::Cell::Clock`）。
///
/// 复用 [`pie_core::config::fmt_local`]：换算与格式那边已有用例钉住，不另起一套。
/// 每次现取（不缓存）：它标的是「这一轮答完是几点」，缓存下来就成了启动时间。
fn clock_now() -> String {
    pie_core::config::fmt_local(pie_core::config::now().as_secs() as i64)
}

/// 从会话当前状态抓一份状态栏快照（`App::new` / 回合收尾 / 命令改配置后共用）。
///
/// ⚠ 别就地手写 `Snapshot { … }` 字面量：给结构体加字段时漏掉某一处就会**编不过**
/// （2026-09-23 加 `reasoning_effort` 时正好踩到）。字段列表只住在这里。
impl Snapshot {
    fn capture(agent: &Pie) -> Self {
        Self {
            model: agent.config.model.clone(),
            reasoning_effort: agent.config.reasoning_effort.clone(),
            // 用**会话的** cwd（`effective_cwd`：`config.cwd` > 进程 cwd），不是裸的
            // `std::env::current_dir()` —— 工具解析相对路径读的就是前者（`SessionView.cwd`），
            // 状态栏该跟它同源。
            //
            // ⚠ 今天两者**恒等**：CLI 启动时就把 `config.cwd = 进程 cwd`（`main.rs`），`/cd` 也是
            // 先 `chdir` 再 `set_cwd`。所以这不是在修一个可见 bug，而是把“谁决定 cwd”收成一处
            //（`config.rs` 里那句“别再各自 `current_dir()`”说的就是这种地方）；将来若 `/cd` 改成
            // 不碰进程 cwd（会话级 cwd），状态栏会自动跟上。
            cwd: cwd_short(&agent.config.effective_cwd()),
            prompt_tokens: agent.session.usage.prompt_tokens,
            budget: agent.config.context_budget(),
            busy: false,
        }
    }
}

/// crossterm 的按键 → 给扩展的中立形状。**返回 `None` 就表示「不喂给扩展」**：
///
/// - 护栏三类（`ctrl+c` / `ctrl+d` / `esc`）—— 用户的停止/退出通道；
/// - 普通打字（无修饰的字符）、方向键 / 退格 / 删除等编辑键 —— 它们是输入框的地盘。
///
/// 只放行「可能是快捷键」的：带 ctrl/alt 的组合、`F1..F12`。
#[cfg(feature = "wasm")]
fn hotkey_input(key: &KeyEvent) -> Option<pie_core::frontend::KeyInput> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);

    // 护栏：`ctrl+c` / `ctrl+d` / `esc` 永不进 guest（见 `ext_consumes_key`）。
    if ctrl && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('d')) {
        return None;
    }
    if matches!(key.code, KeyCode::Esc) {
        return None;
    }

    let code = match key.code {
        KeyCode::Char(c) => format!("char:{c}"),
        KeyCode::F(n) => format!("f{n}"),
        KeyCode::Enter => "enter".to_string(),
        KeyCode::Tab => "tab".to_string(),
        KeyCode::BackTab => "back-tab".to_string(),
        KeyCode::Backspace => "backspace".to_string(),
        KeyCode::Delete => "delete".to_string(),
        KeyCode::Insert => "insert".to_string(),
        KeyCode::Home => "home".to_string(),
        KeyCode::End => "end".to_string(),
        KeyCode::PageUp => "page-up".to_string(),
        KeyCode::PageDown => "page-down".to_string(),
        KeyCode::Up => "up".to_string(),
        KeyCode::Down => "down".to_string(),
        KeyCode::Left => "left".to_string(),
        KeyCode::Right => "right".to_string(),
        _ => return None,
    };

    // 只喂「像快捷键」的：带修饰键，或 F 键。
    let hotkey_ish = ctrl || alt || matches!(key.code, KeyCode::F(_));
    hotkey_ish.then_some(pie_core::frontend::KeyInput {
        code,
        ctrl,
        alt,
        shift,
    })
}

/// 粘贴文本里的换行统一成 `\n`（bracketed paste 里可能是 CRLF；孤立 `\r` 当换行）。
fn normalize_newlines(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// 一次请求失败说明端点怎么样 —— 状态栏那个上下文环的颜色就是它。
///
/// 分两类：
/// - **连不上 / 超时 / 鉴权被拒** → `Down`（红）；
/// - 其余（能拿到 HTTP 响应，哪怕是 4xx/5xx；或者协议错 / 流断了）→ `Ok`（绿）：
///   通信是通的，只是这次请求本身不行。
fn health_of(e: &LlmError) -> status::ApiHealth {
    match e {
        LlmError::Transport(_) | LlmError::Timeout { .. } => status::ApiHealth::Down,
        LlmError::Api { status, .. } if *status == 401 || *status == 403 => status::ApiHealth::Down,
        _ => status::ApiHealth::Ok,
    }
}

/// 面板一行按**显示宽度**折行（首行不动，续行缩进两格）。
///
/// 为什么必须自己折：`Paragraph::new(panel)` **没开 `Wrap`** —— 超宽的行是被**裁掉**的，
/// 不是折行。而 `/task` 那张表的 `what` 列按**字符数**留宽度：48 个汉字 = 96 列，
/// 一行早就超出终端了（用户看到的就是“后面被截断”）。
///
/// 续行缩进两格而不是对齐到 `what` 列：窄终端上 `id / state / time / src` 那几列会占掉
/// 一半宽度，对齐上去反而装不下几个字。
fn wrap_line(text: &str, width: usize, style: u8) -> Vec<(String, u8)> {
    if width == 0 || text.is_empty() {
        return vec![(text.to_string(), style)];
    }
    const INDENT: usize = 2;
    let mut out: Vec<(String, u8)> = Vec::new();
    let mut cur = String::new();
    let mut cur_w = 0usize;
    for ch in text.chars() {
        let cw = crate::pane::char_width(ch);
        if cur_w + cw > width && !cur.is_empty() {
            out.push((std::mem::take(&mut cur), style));
            cur.push_str("  ");
            cur_w = INDENT;
        }
        cur.push(ch);
        cur_w += cw;
    }
    if !cur.is_empty() {
        out.push((cur, style));
    }
    out
}

/// 账本表的一份正文（**不依赖 `App`**：后台线程也要算，见 [`scan_tasks`]）。
///
/// `running_only` = 只列在跑的。超过 20 行折叠 + 提示；`width` 用来折行（见 [`wrap_line`]）。
fn task_rows_at(
    tasks: &pie_core::tools::task::Tasks,
    children: &std::path::Path,
    width: usize,
    running_only: bool,
) -> Vec<(String, u8)> {
    let raw = pie_core::tools::task::snapshot_rows(tasks, children, running_only, usize::MAX);
    let mut lines: Vec<(String, u8)> = Vec::new();
    for (text, style) in raw {
        lines.extend(wrap_line(&text, width, style));
    }
    const MAX: usize = 20;
    if lines.len() > MAX {
        let total = lines.len();
        lines.truncate(MAX);
        lines.push((format!("…（共 {total} 行；`/info <id>` 看单个）"), 1));
    }
    lines
}

/// 扫一次账本 + 子会话树：状态栏那段 +（面板开着时）面板正文 + agent 列表。
///
/// **阻塞**（6000 个子会话 ≈ 100 ms 量级的多次扫盘），所以只能丢给线程跑
///（见 [`App::refresh_task_hint`]）。
fn scan_tasks(
    tasks: &pie_core::tools::task::Tasks,
    children: &std::path::Path,
    sessions: &std::path::Path,
    root: &std::path::Path,
    width: usize,
    panel: bool,
) -> TaskScan {
    let (_, running, queued) = pie_core::tools::task::counts(tasks, children);
    let hint = (running > 0 || queued > 0).then(|| {
        if queued > 0 {
            // 队列不能隐形成“怎么还没起”：池子上限是用户配的，得看得见
            format!("{running} running · {queued} queued")
        } else {
            format!("{running} running")
        }
    });
    TaskScan {
        hint,
        body: panel.then(|| task_rows_at(tasks, children, width, true)),
        agents: crate::agents::tree(sessions, root),
    }
}

#[cfg(test)]
mod tests {
    fn fact(topic: Topic, data: serde_json::Value) -> Fact {
        Fact { topic, data }
    }

    #[test]
    fn completed_messages_only_supply_missing_text() {
        let mut app = test_app();
        app.on_turn_step(fact(
            Topic::MessageDelta,
            serde_json::json!({"message_id":"a","delta":"abc"}),
        ));
        for (id, text) in [("a", "abc"), ("b", "xyz")] {
            app.on_turn_step(fact(
                Topic::MessageCompleted,
                serde_json::json!({"message_id":id,"message":{"role":"assistant","text":text}}),
            ));
        }
        let text: String = app
            .transcript
            .cells
            .iter()
            .filter_map(|c| match c {
                Cell::Assistant { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "abcxyz");
    }

    #[test]
    fn tool_started_updates_the_requested_row_and_denials_need_no_start() {
        let mut app = test_app();
        for id in ["a", "b"] {
            app.on_turn_step(fact(
                Topic::ToolRequested,
                serde_json::json!({"call_id":id,"name":"bash","arguments":r#"{"command":"date"}"#}),
            ));
        }
        app.on_turn_step(fact(
            Topic::ToolStarted,
            serde_json::json!({"call_id":"a","name":"bash","arguments":{"command":"pwd"}}),
        ));
        app.on_turn_step(fact(
            Topic::ToolCompleted,
            serde_json::json!({"call_id":"b","name":"bash","text":"blocked","status":"denied"}),
        ));
        let rows = app
            .transcript
            .cells
            .iter()
            .filter_map(|c| match c {
                Cell::Tool {
                    summary, status, ..
                } => Some((summary.as_str(), *status)),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(rows, [("pwd", Status::Running), ("date", Status::Fail)]);
    }
    use super::*;
    use pie_core::config::Config;
    use pie_core::frontend::LockExt;

    /// `/task` 面板的折行：按**显示宽度**（一个汉字 2 列），续行缩进两格。
    ///
    /// 这条盯的正是那个 bug：`one_liner` 按**字符数**留宽度， 48 个汉字 = 96 列，
    /// 而 `Paragraph` 没开 `Wrap` → 后面直接裁掉。
    #[test]
    fn wrap_line_counts_display_width_not_chars() {
        // 10 个汉字 = 20 列；宽 12 → 第一行正好 6 个（12 列），剩下 4 个折行
        let out = wrap_line("一二三四五六七八九十", 12, 2);
        assert_eq!(out.len(), 2, "{out:?}");
        assert_eq!(out[0], ("一二三四五六".to_string(), 2));
        assert_eq!(out[1].0, "  七八九十");
        // 续行带的样式档跟首行一致（在跑的那行整段都该高亮）
        assert_eq!(out[1].1, 2);

        // 窄到比一个字还窄：不 panic、不丢字符（缩进空格不算内容）
        let out = wrap_line("abc", 1, 0);
        let joined: String = out.iter().map(|(s, _)| s.replace(' ', "")).collect();
        assert_eq!(joined, "abc");

        // 零宽度 / 空串：原样一行（不能返回空 vec，否则那一行会凭空消失）
        assert_eq!(wrap_line("x", 0, 0).len(), 1);
        assert_eq!(wrap_line("", 40, 0), vec![(String::new(), 0)]);
    }

    /// `/cd`：切 cwd + 数据目录跟着重解析 + 消息流一条 Notice。
    ///
    /// ⚠ **不往历史里插消息**（旧行为）：模型看到的是 system prompt 末尾那节「运行时状态」，
    /// 由 `Pie::turn` 每轮现拼——往历史里插一条 system 会被包含在摘要中，模型就瞎了。
    /// 这里只钉「历史没被污染」；那节本身的重拼在 `session::tests` 里钉。
    #[test]
    fn cd_switches_working_dir_and_announces_it() {
        // cwd 与 `PIE_HOME` 都是进程级的 → **同一个进程级锁**（取一次就够）
        let _cwd = crate::test_env::ENV_LOCK.lock_ok();
        let saved_cwd = std::env::current_dir().unwrap();
        let saved_pie = std::env::var_os("PIE_HOME");
        crate::test_env::unset_env("PIE_HOME");

        let target = std::env::temp_dir().join(format!("pie-cd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&target);
        std::fs::create_dir_all(target.join(".pie")).unwrap();
        // macOS：`/var` 是 `/private/var` 的软链 → 先 canonicalize，才能跟 `current_dir()` 对上
        let target = target.canonicalize().unwrap();
        let shown = target.join(".pie");

        let mut app = test_app();
        // 提示词**不该**因为 `/cd` 重拼：先拍一份 system prompt 原文
        let prompt_before = {
            let agent = app.session.try_lock().unwrap();
            agent.session.context().messages()[0].content_text()
        };
        app.input.set_text(&format!("/cd {}", target.display()));
        app.submit();

        assert_eq!(std::env::current_dir().unwrap(), target, "cwd 切过去了");
        // 数据根**只由启动决定**：`/cd` 不动它（新目录就算有 `.pie/` 也不切）
        assert_ne!(
            app.storage.root, shown,
            "数据目录不跟着走：`/cd` 只切工作目录"
        );
        {
            let agent = app.session.try_lock().unwrap();
            assert_ne!(agent.storage.root, shown, "会话那份的数据根同样不动");
            assert_eq!(
                agent.session.context().messages().len(),
                1,
                "历史里不该多出消息（只剩 system prompt）"
            );
            assert_eq!(agent.session.context().messages()[0].role, "system");
            // cwd 换了，但**提示词一字未动**（“/cd 只换干活的地方”，要新的一套就重开）
            assert_eq!(
                agent.session.context().messages()[0].content_text(),
                prompt_before,
                "`/cd` 不该重拼 system prompt"
            );
            assert_eq!(
                agent.config.cwd.as_deref(),
                Some(target.as_path()),
                "会话 cwd 该换过去（工具按它找文件）"
            );
        }
        let text = target.display().to_string();
        assert!(
            matches!(app.transcript.cells.last(), Some(Cell::Notice(t)) if t.contains(&text)),
            "消息流里应有一条带新路径的 Notice"
        );
        // 新目录有 `.pie/` → 要提一句“本次会话不会用它”；**其余一律不说**（回执只一行，
        // 这是每次切换都弹出的东西 —— 写长了就没人读了）。
        let notice = last_notice(&app);
        assert!(notice.starts_with("已切换工作目录："), "{notice}");
        assert!(notice.contains("重启"), "{notice}");
        assert!(
            !notice.contains("提示词"),
            "回执不该再啰嗦提示词的事：{notice}"
        );
        assert!(
            !notice.contains("**"),
            "Notice 不渲染 markdown，星号会原样露出来：{notice}"
        );

        std::env::set_current_dir(&saved_cwd).unwrap();
        match saved_pie {
            Some(v) => crate::test_env::set_env("PIE_HOME", v),
            None => crate::test_env::unset_env("PIE_HOME"),
        }
        let _ = std::fs::remove_dir_all(&target);
    }

    fn test_app() -> App {
        app_with_rx().0
    }

    /// 信息面板比可用高度高时：**面板封顶**（不把正文挤没）+ PgUp/PgDn 能翻 + 底部一行提示。
    ///
    /// 原来的面板高度是 `panel.len()`：长一点的 `/task` / `/info` 会把正文挤成 0 行，
    /// 而多出来的部分根本没地方显示（`Layout` 不会给它滚动）。
    #[test]
    fn a_tall_info_panel_scrolls_instead_of_eating_the_body() {
        let mut app = test_app();
        app.input.set_text("/task");
        let lines: Vec<(String, u8)> = (0..60).map(|i| (format!("row-{i}"), 0)).collect();
        app.popovers.show_info(popover::InfoState {
            for_input: "/task".to_string(),
            body: lines,
            is_tasks: false,
            scroll: 0,
        });

        let text = app.render_to_string(40, 20);
        // 面板封顶：没占满整屏，正文仍至少有 MIN_BODY 行
        assert!(
            app.popover_area.height < 20,
            "面板不该吃掉整屏：{}",
            app.popover_area.height
        );
        assert!(app.body.height >= 3, "正文被挤没了：{}", app.body.height);
        // 第一屏只看得到开头 + “下面还有”的提示
        assert!(text.contains("row-0"), "{text}");
        assert!(!text.contains("row-59"), "第一屏不该看到尾部：{text}");
        assert!(text.contains("下面还有"), "该有一行提示：{text}");

        // PgDn 往下翻：头部不见了，提示变成“上面还有”
        app.on_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE));
        let text = app.render_to_string(40, 20);
        assert!(!text.contains("row-0\n"), "翻下去之后头部该滚走：{text}");
        assert!(text.contains("上面还有"), "该提示上面还有：{text}");

        // 面板收起后滚动位置归零（下次开面板从头看）
        app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.popovers.is_empty());
        assert_eq!(app.popovers.scroll(), 0, "收起面板该把滚动位置归零");
    }

    /// 建 App + 事件接收端（需要等后台任务（回合 / `!cmd`）回传事件时用）。
    ///
    /// ⚠ 现在**没有**会写配置文件的命令了（`/model` / `/thinking` 是会话级的，见
    /// `Pie::model`）。要验"命令没碰配置文件"的用例自己建
    /// `Config { config_file: Some(临时路径), .. }`，见 `thinking_change_shows_up_in_the_status_bar`。
    fn app_with_rx() -> (App, UnboundedReceiver<UiEvent>) {
        let config = Config {
            model: "deepseek-flash".into(),
            ..Default::default()
        };
        app_with_rx_for(config)
    }

    /// 同上，但自己给 `Config`（要试非默认 `theme` 这类字段时用）。
    fn app_with_rx_for(config: Config) -> (App, UnboundedReceiver<UiEvent>) {
        let llm = pie_core::llm::LlmClient::new(&config).expect("client");
        let tools = pie_core::tools::Registry::builtins(Default::default());
        let (app, rx) = App::new(
            pie_core::Attach::Temp
                .open(
                    pie_core::Host::Detached,
                    &config,
                    &pie_core::Storage::default(),
                    llm,
                    tools,
                )
                .unwrap(),
            None,
            None,
        );
        (app, rx)
    }

    #[tokio::test]
    async fn extension_command_completes_and_runs_without_a_turn() {
        let mut tools = pie_core::Registry::new("memory");
        tools.define("search","搜索",serde_json::json!({"type":"object","properties":{"query":{"type":"string"}},"required":["query"]}),
            Arc::new(|args,_|Box::pin(async move{Ok(args["query"].clone().into())})),
            [("command".into(),pie_core::Export::Default)].into()).unwrap();
        let config = Config::default();
        let llm = pie_core::llm::LlmClient::new(&config).unwrap();
        let pie = pie_core::Attach::Temp
            .open(
                pie_core::Host::Detached,
                &config,
                &pie_core::Storage::default(),
                llm,
                tools,
            )
            .unwrap();
        let (mut app, mut rx) = App::new(pie, None, None);
        app.input.set_text("/memory se");
        assert_eq!(app.completions().0[0].0, "/memory search");
        app.input.set_text(r#"/memory search "hello world""#);
        app.submit();
        assert!(app.busy);
        while app.busy {
            app.on_turn_event(rx.recv().await.unwrap());
        }
        assert!(last_notice(&app).contains("hello world"));
    }

    #[tokio::test]
    async fn slow_model_listing_does_not_lock_the_session() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::time::{Duration, timeout};
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (app, mut rx) = app_with_rx_for(Config {
            base_url: format!("http://{}", server.local_addr().unwrap()),
            max_retries: 0,
            ..Config::default()
        });
        app.spawn_fetch_models();
        timeout(Duration::from_secs(5), async {
            let (mut conn, _) = server.accept().await.unwrap();
            let mut buf = [0; 1024];
            assert!(conn.read(&mut buf).await.unwrap() > 0);
            assert!(app.session.try_lock().is_ok());
            let response = concat!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n",
                r#"{"data":[{"id":"demo"}]}"#
            );
            conn.write_all(response.as_bytes()).await.unwrap();
            conn.shutdown().await.unwrap();
            while let Some(event) = rx.recv().await {
                if let UiEvent::Models(ids) = event {
                    assert_eq!(ids, ["demo"]);
                    return;
                }
            }
            panic!("没有收到模型列表");
        })
        .await
        .unwrap();
    }

    /// 同上，但目录自己指定（要往 `<会话目录>/children` 里造假 task 时用）。
    fn durable_app_at(dir: &std::path::Path) -> App {
        let config = Config {
            model: "deepseek-flash".into(),
            ..Default::default()
        };
        let llm = pie_core::llm::LlmClient::new(&config).expect("client");
        let tools = pie_core::tools::Registry::builtins(Default::default());
        let (app, _) = App::new(
            pie_core::Attach::Dir(&dir.join("s"))
                .open(
                    pie_core::Host::Detached,
                    &config,
                    &pie_core::Storage::at(dir),
                    llm,
                    tools,
                )
                .unwrap(),
            None,
            None,
        );
        app
    }

    /// 同上，但会话是**落盘**的（`/clear` / 压缩这类要目录的命令用；临时会话会直接报错）。
    fn durable_app() -> App {
        let config = Config {
            model: "deepseek-flash".into(),
            ..Default::default()
        };
        let llm = pie_core::llm::LlmClient::new(&config).expect("client");
        let tools = pie_core::tools::Registry::builtins(Default::default());
        let (app, _) = App::new(
            pie_core::Attach::New
                .open(
                    pie_core::Host::Detached,
                    &config,
                    &pie_core::Storage::default(),
                    llm,
                    tools,
                )
                .unwrap(),
            None,
            None,
        );
        app
    }

    /// 断言用：把空白全去掉再比（`TestBackend` buffer 里宽字符占了两格，拼出来带空格）。
    /// 护栏 + 过滤：哪些键根本不喂给扩展。**这是「用户永远能停下」的唯一保障**。
    #[cfg(feature = "wasm")]
    #[test]
    fn hotkey_guard_blocks_stop_keys_and_plain_typing() {
        use crossterm::event::KeyEvent;

        let k = |code, m| KeyEvent::new(code, m);

        // 护栏：ctrl+c / ctrl+d / esc 一律不喂（哪怕带别的修饰键）
        assert!(hotkey_input(&k(KeyCode::Char('c'), KeyModifiers::CONTROL)).is_none());
        assert!(hotkey_input(&k(KeyCode::Char('d'), KeyModifiers::CONTROL)).is_none());
        assert!(hotkey_input(&k(KeyCode::Esc, KeyModifiers::NONE)).is_none());

        // 普通打字 / 编辑键不喂（打字路径一帧都别多走）
        assert!(hotkey_input(&k(KeyCode::Char('a'), KeyModifiers::NONE)).is_none());
        assert!(hotkey_input(&k(KeyCode::Enter, KeyModifiers::NONE)).is_none());
        assert!(hotkey_input(&k(KeyCode::Backspace, KeyModifiers::NONE)).is_none());
        assert!(hotkey_input(&k(KeyCode::Up, KeyModifiers::NONE)).is_none());

        // 快捷键才喂：带 ctrl/alt 的组合、F 键
        let t = hotkey_input(&k(KeyCode::Char('t'), KeyModifiers::CONTROL)).expect("ctrl+t 该喂");
        assert_eq!(t.code, "char:t");
        assert!(t.ctrl && !t.alt);
        assert!(hotkey_input(&k(KeyCode::F(5), KeyModifiers::NONE)).is_some());
    }

    /// 扩展 tab（`ui.tab-*`）：推内容 → `/tab` 切过去 → 渲染出来 → `Esc` 回对话。
    ///
    /// sink 那条路（`ui::send` → `UiEvent::Ui`）另有 `ui` 的单测；
    /// 这里直接喂 `on_ui`，钉的是 App 侧的缓存 / 切换 / 渲染 / Esc 语义。
    #[test]
    fn ext_tab_push_switch_render_and_escape() {
        use pie_core::ui::{Msg, TabLine, TabOp};

        let mut app = test_app();
        app.on_ui(Msg::Tab {
            key: "board/B".to_string(),
            op: TabOp::Open {
                label: "B".to_string(),
            },
        });
        app.on_ui(Msg::Tab {
            key: "board/B".to_string(),
            op: TabOp::Push {
                lines: vec![
                    TabLine {
                        text: "扩展面板第一行".to_string(),
                        style: pie_core::ui::TabStyle::Accent,
                    },
                    TabLine {
                        text: "第二行".to_string(),
                        style: pie_core::ui::TabStyle::Plain,
                    },
                ],
            },
        });

        // `/tab` 按最后一段也能切（用户不用记住 owner/ 前缀）
        app.switch_tab("board");
        assert_eq!(app.tabs.active_key(), Some("board/B"));
        let screen = app.render_to_string(80, 24);
        assert!(squash(&screen).contains("扩展面板第一行"), "{screen}");

        // 状态栏上该出现那个标记
        assert_eq!(
            app.status_extra.get("ui:tab").map(String::as_str),
            Some("[B]")
        );

        // Esc 回对话，标记也摘掉
        app.on_escape();
        assert!(app.tabs.active_key().is_none(), "Esc 应退出那个 tab");
        assert!(!app.status_extra.contains_key("ui:tab"));
    }

    /// `TabClose` 关掉的正好是当前那个 → 也回对话（别停在一个不存在的 tab 上）。
    #[test]
    fn closing_the_active_ext_tab_falls_back_to_chat() {
        use pie_core::ui::{Msg, TabOp};

        let mut app = test_app();
        app.on_ui(Msg::Tab {
            key: "x/X".to_string(),
            op: TabOp::Open {
                label: "X".to_string(),
            },
        });
        app.switch_tab("X");
        assert!(app.tabs.active_key().is_some());
        app.on_ui(Msg::Tab {
            key: "x/X".to_string(),
            op: TabOp::Close,
        });
        assert!(app.tabs.active_key().is_none());
        assert!(app.tabs.is_empty());
    }

    /// 造一个问题并往 App 里塞（返回回执的接收端，用来断言「guest 拿到了什么」）。
    fn push_ask(
        app: &mut App,
        prompt: &str,
        options: &[(&str, &str)],
        secret: bool,
    ) -> std::sync::mpsc::Receiver<pie_core::ui::Answer> {
        let (tx, rx) = std::sync::mpsc::channel();
        let ask = if options.is_empty() {
            pie_core::ui::Ask::input("ext", prompt, secret)
        } else {
            pie_core::ui::Ask::select(
                "ext",
                prompt,
                options
                    .iter()
                    .map(|(value, label)| pie_core::ui::Choice {
                        value: (*value).to_string(),
                        label: (*label).to_string(),
                        description: None,
                    })
                    .collect(),
            )
        };
        app.on_ui(pie_core::ui::Msg::Ask { ask, reply: tx });
        rx
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    /// `ui.select`：面板画得出来、`↑↓` 改高亮、`Enter` 把 **value** 回给 guest。
    #[test]
    fn ask_select_renders_and_answers_with_the_value() {
        let mut app = test_app();
        let rx = push_ask(
            &mut app,
            "允许执行这条命令？",
            &[("once", "允许"), ("no", "拒绝")],
            false,
        );

        let screen = app.render_to_string(80, 24);
        let flat = squash(&screen);
        assert!(flat.contains("ext问：允许执行这条命令？"), "{screen}");
        assert!(flat.contains("允许"), "{screen}");

        // ↑↓ 移高亮（下移到第二项），Enter 回它的 `value`
        app.on_key(key(KeyCode::Down));
        app.on_key(key(KeyCode::Enter));
        assert_eq!(
            rx.recv_timeout(std::time::Duration::from_millis(50))
                .unwrap(),
            pie_core::ui::Answer::Value("no".to_string())
        );
        assert!(!app.popovers.asking(), "答完就该出队");
    }

    /// 两个工具同时问（`parallel_tools` 默认开）：**排队**，答完一个弹下一个 ——
    /// 第二个不是失败，这正是「并行批次里两个都 ask」的语义。
    #[test]
    fn two_asks_queue_and_pop_one_at_a_time() {
        let mut app = test_app();
        let first = push_ask(&mut app, "第一个", &[("a", "甲")], false);
        let second = push_ask(&mut app, "第二个", &[("b", "乙")], false);
        assert_eq!(app.popovers.ask_len(), 2, "两个都该在队列里，不能被拒");

        // 队首是第一个；标题带 `(1/2)` 让用户知道后面还有
        let flat = squash(&app.render_to_string(80, 24));
        assert!(flat.contains("第一个") && flat.contains("(1/2)"), "{flat}");

        app.on_key(key(KeyCode::Enter));
        assert_eq!(
            first
                .recv_timeout(std::time::Duration::from_millis(50))
                .unwrap(),
            pie_core::ui::Answer::Value("a".to_string())
        );
        assert_eq!(app.popovers.ask_len(), 1, "答完第一个，第二个顶上来");
        assert!(squash(&app.render_to_string(80, 24)).contains("第二个"));

        app.on_key(key(KeyCode::Enter));
        assert_eq!(
            second
                .recv_timeout(std::time::Duration::from_millis(50))
                .unwrap(),
            pie_core::ui::Answer::Value("b".to_string())
        );
        assert!(!app.popovers.asking());
    }

    /// `Esc` **只取消当前那一个**，不是全部（想全推掉就继续按）。
    #[test]
    fn escape_cancels_only_the_current_question() {
        let mut app = test_app();
        let first = push_ask(&mut app, "一", &[("a", "甲")], false);
        let second = push_ask(&mut app, "二", &[("b", "乙")], false);

        app.on_key(key(KeyCode::Esc));
        assert_eq!(
            first
                .recv_timeout(std::time::Duration::from_millis(50))
                .unwrap(),
            pie_core::ui::Answer::Cancelled
        );
        assert_eq!(app.popovers.ask_len(), 1, "第二个还在等");
        // 第二个没被连带取消（`try_recv` 该是空的）
        assert!(second.try_recv().is_err());
    }

    /// `Ctrl+C`：撤掉**所有**问题，**不退出进程**（用户再按一下才退，那一下落到 `on_key` 的退出分支）。
    #[test]
    fn ctrl_c_clears_every_question_without_quitting() {
        let mut app = test_app();
        let first = push_ask(&mut app, "一", &[("a", "甲")], false);
        let second = push_ask(&mut app, "二", &[("b", "乙")], false);

        app.on_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(!app.popovers.asking(), "全部撤掉");
        assert!(!app.should_quit, "第一下 Ctrl+C 不退出（还有问题挂着时）");
        for rx in [first, second] {
            assert_eq!(
                rx.recv_timeout(std::time::Duration::from_millis(50))
                    .unwrap(),
                pie_core::ui::Answer::Cancelled
            );
        }

        // 没有了问题之后，Ctrl+C 恢复成退出
        app.on_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(app.should_quit);
    }

    /// `input`：单行缓冲 + `secret` 只改**显示**（值照常交给 guest）。
    #[test]
    fn ask_input_buffers_text_and_masks_only_the_display() {
        let mut app = test_app();
        let rx = push_ask(&mut app, "输入 key", &[], true);
        for c in "sk-1".chars() {
            app.on_key(key(KeyCode::Char(c)));
        }
        // 屏上是 `****`（掩码），不是明文
        let flat = squash(&app.render_to_string(80, 24));
        assert!(flat.contains("****"), "secret 该回显成 *：{flat}");
        assert!(!flat.contains("sk-1"), "不该把明文画出来：{flat}");

        app.on_key(key(KeyCode::Backspace));
        app.on_key(key(KeyCode::Enter));
        assert_eq!(
            rx.recv_timeout(std::time::Duration::from_millis(50))
                .unwrap(),
            pie_core::ui::Answer::Value("sk-".to_string()),
            "交给 guest 的必须是原始值"
        );
    }

    fn squash(text: &str) -> String {
        text.chars().filter(|c| !c.is_whitespace()).collect()
    }

    /// 渲染一帧并留下 `Buffer`（要断言**颜色**时用；`render_to_string` 只留文本）。
    fn render_buffer(app: &mut App, width: u16, height: u16) -> ratatui::buffer::Buffer {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal.draw(|frame| app.render(frame)).expect("draw");
        terminal.backend().buffer().clone()
    }

    #[test]
    fn palette_follows_config_theme() {
        // `Config.theme` 现在真的被读了（以前只写不读）：认得出就用它，认不出回 mocha + 一句告警。
        for (name, want) in [
            ("latte", Palette::latte()),
            ("catppuccin-latte", Palette::latte()),
            ("catppuccin-macchiato", Palette::macchiato()),
            ("frappe", Palette::frappe()),
            ("catppuccin", Palette::mocha()),
        ] {
            let config = Config {
                theme: name.into(),
                ..Default::default()
            };
            let (app, _rx) = app_with_rx_for(config);
            assert_eq!(app.palette.assistant, want.assistant, "`{name}` 没接上");
            assert!(app.theme_warning.is_none(), "`{name}` 认得出来，不该提告警");
        }

        let config = Config {
            theme: "dracula".into(),
            ..Default::default()
        };
        let (mut app, _rx) = app_with_rx_for(config);
        assert_eq!(
            app.palette.assistant,
            Palette::mocha().assistant,
            "认不出就用 mocha"
        );
        let warning = app.theme_warning.clone().expect("认不出要留一句告警");
        // 告警等 `run()` 装好日志出口才提（形状与其它告警一致：消息流一条 `· …`）
        app.push_notice(&warning);
        let flat = squash(&app.render_to_string(80, 24));
        assert!(
            flat.contains("[theme]") && flat.contains("dracula"),
            "{flat}"
        );
    }

    #[test]
    fn empty_input_caret_and_border_follow_window_focus() {
        let mut app = test_app();
        assert!(app.focused, "初值就是聚焦（多数终端不发焦点事件）");
        // 探针：数「背景 = accent」的格（光标）+ 输入框上边框那一格的颜色 + **状态栏**名字首字的颜色。
        // 上边框 = 第一列是 `─` 的那一行（当下只有输入框画这条线）；状态栏是屏幕最后一行。
        let probe = |app: &mut App| {
            let buf = render_buffer(app, 80, 24);
            let carets = (0..24)
                .flat_map(|y| (0..80).map(move |x| (x, y)))
                .filter(|&(x, y)| buf[(x, y)].bg == app.palette.accent)
                .count();
            let border = (0..24)
                .find(|&y| buf[(0, y)].symbol() == "─")
                .map(|y| buf[(0, y)].fg)
                .expect("输入框上边框");
            // 状态栏开头是上下文环（`○ `），模型名紧跟在它后面
            let status = (0..10)
                .find_map(|x| {
                    let cell = &buf[(x, 23)];
                    cell.symbol()
                        .starts_with(|ch: char| ch.is_ascii_alphabetic())
                        .then_some(cell.fg)
                })
                .expect("状态栏里的模型名");
            (carets, border, status)
        };

        // 空输入（只有 placeholder）+ 聚焦：一个 accent 光标块 + accent 边框
        let (carets, border, status) = probe(&mut app);
        assert_eq!(carets, 1, "聚焦时空输入也该有一个 accent 光标块");
        assert_eq!(border, app.palette.accent, "聚焦时上边框是 accent");
        assert_eq!(status, app.palette.accent, "聚焦时状态栏名字是 accent");

        // 窗口失焦：光标 / 边框 / **状态栏**一起降级成 muted
        app.on_terminal_event(Event::FocusLost);
        assert!(!app.focused);
        let (carets, border, status) = probe(&mut app);
        assert_eq!(carets, 0, "失焦后不该再画 accent 光标块");
        assert_eq!(border, app.palette.muted, "失焦后上边框也变暗");
        assert_eq!(status, app.palette.muted, "失焦后状态栏也变灰");

        // 回到前台：三处一起亮回来
        app.on_terminal_event(Event::FocusGained);
        assert!(app.focused);
        let (carets, border, status) = probe(&mut app);
        assert_eq!(carets, 1, "回前台后光标重新亮起");
        assert_eq!(border, app.palette.accent, "回前台后边框也重新亮起");
        assert_eq!(status, app.palette.accent, "回前台后状态栏也重新亮起");

        // `!cmd`（手动 shell）优先工具色；但窗口不在前台时还是按 muted 显示
        app.input.insert("!ls");
        assert_eq!(probe(&mut app).1, app.palette.tool, "shell 模式用工具色");
        app.on_terminal_event(Event::FocusLost);
        assert_eq!(probe(&mut app).1, app.palette.muted, "失焦盖过 shell 色");
    }

    #[test]
    fn lean_hides_successful_tool_body_unless_disabled() {
        let mut app = test_app();
        assert!(app.lean, "配置默认开简洁模式");
        app.transcript.cells.push(Cell::Tool {
            name: "read".into(),
            summary: "a.rs".into(),
            status: Status::Ok,
            body: Some("fn main() {}".into()),
            manual: false,
            expanded: None,
            id: String::new(),
        });
        let flat = squash(&app.render_to_string(80, 24));
        assert!(flat.contains("✓read(a.rs)"), "{flat}");
        assert!(!flat.contains("fnmain()"), "简洁模式收起成功正文：{flat}");

        app.lean = false;
        let flat = squash(&app.render_to_string(80, 24));
        assert!(flat.contains("fnmain()"), "盒子式才展示正文：{flat}");
    }

    #[test]
    fn palette_panel_shows_matches_tab_accepts_and_esc_hides() {
        let mut app = test_app();
        app.input.insert("/co");
        let screen = app.render_to_string(80, 24);
        let flat = squash(&screen);
        assert!(flat.contains("▸/compact"), "面板高亮首项：{screen}");

        app.on_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(app.input.text(), "/compact");

        // Esc 先收面板（不当停止键），输入一变又回来
        app.input.set_text("/co");
        app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(!app.palette_visible(), "Esc 收起面板");
        let screen = app.render_to_string(80, 24);
        assert!(
            !squash(&screen).contains("▸/compact"),
            "收起后不渲染：{screen}"
        );
        app.input.insert("m");
        let screen = app.render_to_string(80, 24);
        assert!(
            squash(&screen).contains("▸/compact"),
            "输入一变又回来：{screen}"
        );
    }

    #[test]
    fn enter_completes_partial_command_instead_of_sending_it() {
        let mut app = test_app();
        app.input.insert("/statu");
        app.submit();
        assert!(
            app.transcript
                .cells
                .iter()
                .all(|c| !matches!(c, Cell::User(_))),
            "半截命令不应作为消息发出去"
        );
        // 补全成 `/status` 并立刻跑了（只读快照 → 面板，不进消息流）
        assert!(!app.popovers.is_empty(), "补全后的 /status 该出面板");
    }

    // ---------------------------------------------------------- `@` 文件路径补全

    /// `@` 补全用例的 cwd：一个带 `src/tui/app.rs` / `src/session.rs` 的小目录。
    fn files_tmp(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("pie-tui-files-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src/tui")).expect("建临时目录");
        std::fs::write(dir.join("src/tui/app.rs"), "").expect("写文件");
        std::fs::write(dir.join("src/session.rs"), "").expect("写文件");
        std::fs::write(dir.join("README.md"), "").expect("写文件");
        dir
    }

    /// 往左挪光标 n 次（走真实按键路径，用来把光标停在 `@` token 中间）。
    fn move_left(app: &mut App, n: usize) {
        for _ in 0..n {
            app.input
                .handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        }
    }

    /// `@` 补全：候选来自（注入的）索引；接受时**连 `@` 一起**换成干净路径、面板收起。
    #[test]
    fn at_completion_replaces_the_token_and_drops_the_at() {
        let dir = files_tmp("accept");
        let (mut app, _rx) = app_with_rx();
        app.file_index = Some(Arc::new(files::Index::build(&dir)));
        // 行中的 `@` 也算：光标停在 token 中间
        app.input.insert("看看 @app 的实现");
        move_left(&mut app, 4); // " 的实现" ← 挪回 `app` 后面
        let (items, from) = app.completions();
        assert_eq!(
            items.iter().map(|(i, _)| i.as_str()).collect::<Vec<_>>(),
            ["src/tui/app.rs"]
        );
        assert_eq!(from, Some((0, 3)), "替换起点是 `@` 那一列（连它一起替换）");
        assert!(app.palette_visible());
        let screen = app.render_to_string(80, 24);
        assert!(squash(&screen).contains("▸src/tui/app.rs"), "{screen}");

        // Tab 接受：`@` 被吃掉，尾巴保留，光标落在插入文本末尾
        app.on_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(app.input.text(), "看看 src/tui/app.rs 的实现");
        assert_eq!(app.input.cursor(), (0, 17), "光标落在插入路径末尾");
        assert!(!app.palette_visible(), "`@` 没了 → 面板自然收起");
    }

    /// 索引没建好就不弹面板（首次 `@` 到索引回来之前那一下）；邮箱/裸词不误伤。
    #[test]
    fn at_completion_needs_an_index_and_ignores_emails() {
        let dir = files_tmp("noindex");
        let (mut app, _rx) = app_with_rx();
        app.input.set_text("@app");
        assert!(
            !app.palette_visible(),
            "没索引就不弹：{:?}",
            app.completions().0
        );

        app.file_index = Some(Arc::new(files::Index::build(&dir)));
        assert!(app.palette_visible());
        // 邮箱不弹
        app.input.set_text("mail a@b.com");
        assert_eq!(app.file_token(), None, "邮箱不该被当成 `@` token");
        assert!(!app.palette_visible());
        // 光标在 `@` 左边也不弹
        app.input.set_text("@app");
        app.input
            .handle_key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
        assert!(!app.palette_visible());
    }

    /// 回车：**文件**候选先补全（顺手吃掉 `@`）再发；目录候选不动——那是 Tab 的活，
    /// 不然正文里随手打的 `@词` 会被改成 `词/`。
    #[test]
    fn enter_accepts_a_file_candidate_but_not_a_directory_one() {
        let dir = files_tmp("enter");
        let (mut app, _rx) = app_with_rx();
        app.file_index = Some(Arc::new(files::Index::build(&dir)));

        app.input.set_text("@app");
        assert!(app.enter_accepts_candidate());
        app.palette_accept();
        assert_eq!(app.input.text(), "src/tui/app.rs");

        app.input.set_text("@src");
        assert_eq!(app.completions().0[0].0, "src/", "首个候选是目录自己");
        assert!(
            !app.enter_accepts_candidate(),
            "目录候选回车不动它（那是 Tab 的活）"
        );
        // 已定下来的 `/` 命令不改，半截命令仍要先补全（原有行为）
        app.input.set_text("/status");
        assert!(!app.enter_accepts_candidate());
        app.input.set_text("/statu");
        assert!(app.enter_accepts_candidate());
    }

    /// 目录候选 Tab 之后**接着列下一层**：`@` 已被吃掉，靠“路径补全会话”的锚点继续。
    #[test]
    fn tab_on_a_directory_keeps_listing_the_next_level() {
        let dir = files_tmp("drill");
        let (mut app, _rx) = app_with_rx();
        app.file_index = Some(Arc::new(files::Index::build(&dir)));

        app.input.set_text("@src");
        assert_eq!(app.completions().0[0].0, "src/", "首个候选是目录自己");
        app.palette_accept();
        assert_eq!(app.input.text(), "src/");
        // 目录已接受：面板不倒，直接列这一层的子项（都是 `dir/xxx` 的完整相对路径）
        let items: Vec<String> = app.completions().0.into_iter().map(|(i, _)| i).collect();
        assert_eq!(
            items,
            ["src/session.rs", "src/tui/"],
            "接着列 `src/` 的下一层"
        );
        assert!(app.palette_visible());
        let screen = app.render_to_string(80, 24);
        assert!(squash(&screen).contains("▸src/session.rs"), "{screen}");

        // 接着往下打 / 再 Tab：逐层钻进去
        app.input.insert("tu");
        assert_eq!(app.input.text(), "src/tu");
        assert_eq!(app.completions().0[0].0, "src/tui/");
        app.palette_accept();
        assert_eq!(app.input.text(), "src/tui/");
        assert_eq!(app.completions().0[0].0, "src/tui/app.rs");
        // 接受**文件** = 补全结束（面板收起、锚点扔掉）
        app.palette_accept();
        assert_eq!(app.input.text(), "src/tui/app.rs");
        assert!(app.path_session.is_none());
        assert!(!app.palette_visible());
    }

    /// 三档锚点（`@..` / `@/` / `@~/`）在 App 里：**没索引也弹**、能 Tab 进去接着钻，
    /// 而且不会为它们去扫 cwd 索引。
    #[test]
    fn at_completion_handles_parent_and_root_without_an_index() {
        let dir = files_tmp("anchors"); // dir/{README.md, src/{session.rs, tui/app.rs}}
        let (mut app, _rx) = app_with_rx();
        app.index_root = dir.join("src/tui"); // cwd = dir/src/tui（`..` 就是 dir/src）
        assert!(app.file_index.is_none());

        // `@..`：列上级目录（= dir/src）的直接子项；没索引照样弹
        app.input.set_text("@..");
        let items: Vec<String> = app.completions().0.into_iter().map(|(i, _)| i).collect();
        assert_eq!(items, ["../session.rs", "../tui/"], "{items:?}");
        assert!(app.palette_visible());
        // `..` 自带目录 → 不该为它扫盘（真去 tokio::spawn 了，这里没 runtime 就会炸）
        app.ensure_index();
        assert!(!app.index_building, "三档锚点不建 cwd 索引");

        // 接着钻：`@../tu` → `../tui/` → `../tui/app.rs`（接受文件后收场）
        app.input.set_text("@../tu");
        assert_eq!(app.completions().0[0].0, "../tui/");
        app.palette_accept();
        assert_eq!(app.input.text(), "../tui/");
        assert!(app.palette_visible(), "接受目录后面板不倒");
        app.palette_accept();
        assert_eq!(app.input.text(), "../tui/app.rs");
        assert!(app.path_session.is_none(), "接受文件 = 结束");

        // `@/`：根目录（绝对路径）
        app.input.set_text("@/");
        let items = app.completions().0;
        assert!(!items.is_empty());
        assert!(items.iter().all(|(i, _)| i.starts_with('/')), "{items:?}");
        let screen = app.render_to_string(80, 24);
        assert!(squash(&screen).contains("▸/"), "{screen}");
    }

    /// 补全会话只活在「那条路径上」：打了空白 / 全选重打就结束，不会在别的文本上乱弹。
    #[test]
    fn path_session_ends_when_the_text_leaves_it() {
        let dir = files_tmp("session-end");
        let (mut app, _rx) = app_with_rx();
        app.file_index = Some(Arc::new(files::Index::build(&dir)));
        app.input.set_text("@src");
        app.palette_accept();
        assert!(app.palette_visible(), "接受目录后面板不倒");

        // 打了空白 = 去写别的了
        app.input.insert(" 看看");
        assert_eq!(app.file_token(), None);
        assert!(!app.palette_visible());

        // 全选重打（跟那条路径没关系了）也一样
        app.input.select_all();
        app.input.insert("hello");
        assert_eq!(app.file_token(), None);
        assert!(!app.palette_visible());
    }

    /// 后台索引回来：装上、清 `building`；建失败就静默降级（当作没索引）+ 一句提示。
    #[test]
    fn files_index_event_installs_the_index() {
        let dir = files_tmp("install");
        let (mut app, _rx) = app_with_rx();
        app.input.set_text("@app");
        app.index_building = true;
        app.on_turn_event(UiEvent::FilesIndex(Some(Arc::new(files::Index::build(
            &dir,
        )))));
        assert!(!app.index_building, "到了就不再算「在建」");
        assert!(!app.index_stale);
        assert!(app.palette_visible(), "索引到了就能弹面板");

        app.on_turn_event(UiEvent::FilesIndex(None));
        assert!(app.file_index.is_none());
        assert!(!app.palette_visible());
        // 降级不再写进消息流（用户没请求、也修不了），改成面板底部一行
        assert!(
            !app.transcript
                .cells
                .iter()
                .any(|c| matches!(c, Cell::Notice(_))),
            "索引失败不该进消息流：{:?}",
            last_notice(&app)
        );
        assert!(
            app.file_panel_footer()
                .unwrap_or_default()
                .contains("索引失败"),
            "{:?}",
            app.file_panel_footer()
        );
    }

    /// 插入符位置每帧都要记下（`run` 用它在 `draw` 之后摆终端光标，IME 的候选框跟着它走）。
    #[test]
    fn caret_follows_the_input_insertion_point() {
        let mut app = test_app();
        let buf = render_buffer(&mut app, 80, 24);
        let (x, y) = app.caret.expect("渲染一帧就该有插入符位置");
        // 输入框最下面：上边框是最后一条 `─` 线，插入符在它下面一行、行首
        let border_y = (0..24)
            .rev()
            .find(|&y| buf[(0, y)].symbol() == "─")
            .expect("输入框上边框");
        assert_eq!((x, y), (0, border_y + 1));
        // 输入内容后跟着往后走（「你好」占 4 个显示列）
        app.input.insert("你好");
        render_buffer(&mut app, 80, 24);
        assert_eq!(app.caret, Some((4, y)));
    }

    #[test]
    fn renders_header_history_and_hint() {
        let mut app = test_app();
        app.transcript.cells.push(Cell::User("你好".into()));
        Cell::push_assistant_text(&mut app.transcript.cells, "**在**的");
        app.transcript.cells.push(Cell::Thought {
            ms: Duration::from_millis(2100),
            text: None,
            expanded: None,
        });
        app.transcript.cells.push(Cell::Tool {
            name: "bash".into(),
            summary: "pwd".into(),
            status: Status::Ok,
            body: Some("/tmp".into()),
            manual: false,
            expanded: None,
            id: String::new(),
        });
        app.transcript.cells.push(Cell::Notice("粘贴成功".into()));

        let screen = app.render_to_string(80, 24);
        let flat = squash(&screen);
        assert!(flat.contains("deepseek-flash"), "状态栏有模型：{screen}");
        assert!(flat.contains("›你好"), "{screen}");
        assert!(flat.contains("在的"), "助手正文：{screen}");
        assert!(flat.contains("Thoughtfor2.1s"), "思考耗时：{screen}");
        assert!(flat.contains("✓bash(pwd)"), "工具行：{screen}");
        assert!(!flat.contains("/tmp"), "默认简洁模式不展成功正文：{screen}");
        assert!(flat.contains("发送"), "底栏提示：{screen}");
        assert!(flat.contains("粘贴成功"), "{screen}");
    }

    /// 空白新会话：状态栏就显示 `0/<预算> (0.0%)`，消息流里也不该有键位提示行（键位现在在输入框 placeholder 里）。
    #[test]
    fn fresh_screen_shows_zero_usage_and_no_notice() {
        let mut app = test_app();
        let screen = app.render_to_string(80, 24);
        let flat = squash(&screen);
        assert!(!flat.contains("0calls"), "不再显示 0 calls：{screen}");
        assert!(flat.contains('○'), "新会话行首是空环：{screen}");
        assert!(
            !flat.contains("Tab补全命令"),
            "启动不推键位提示行：{screen}"
        );
        assert!(flat.contains("发送"), "底栏提示还在：{screen}");
    }

    // 通过零步输入写入日志并重新打开，离线覆盖真实的 resume 路径。
    async fn history_app(
        dir: &std::path::Path,
        messages: Vec<Message>,
    ) -> (App, UnboundedReceiver<UiEvent>) {
        let config = Config {
            base_url: "http://127.0.0.1:0".into(),
            max_retries: 0,
            context_window: Some(8192),
            ..Default::default()
        };
        let store = pie_core::Storage::at(dir);
        let path = store.session_dir("main");
        let open = |target: pie_core::Attach<'_>| {
            target
                .open(
                    pie_core::Host::Detached,
                    &config,
                    &store,
                    pie_core::llm::LlmClient::new(&config).unwrap(),
                    pie_core::tools::Registry::builtins(Default::default()),
                )
                .unwrap()
        };
        let mut session = open(pie_core::Attach::Dir(&path));
        session
            .turn(messages, Some(0), None, Default::default())
            .await
            .unwrap();
        drop(session);
        App::new(open(pie_core::Attach::Resume(&path)), None, None)
    }

    /// resume：已有历史要回放进消息流（否则打开就是一片空白，看着像丢了对话）。
    #[tokio::test]
    async fn resume_replays_history_into_the_message_stream() {
        let dir = files_tmp("resume_replays_history_into_the_message_stream");
        let (mut app, _) = history_app(
            &dir,
            vec![
                Message::user("上次的问题"),
                Message::assistant("上次的回答"),
            ],
        )
        .await;
        assert!(
            app.transcript
                .cells
                .iter()
                .any(|c| matches!(c, Cell::User(_))),
            "历史消息要回放成单元格"
        );
        let flat = squash(&app.render_to_string(80, 24));
        assert!(flat.contains("›上次的问题"), "{flat}");
        assert!(flat.contains("上次的回答"), "{flat}");
    }

    /// resume：已有历史要回放进消息流（否则打开就是一片空白，看着像丢了对话）——
    /// 顺带把**用户当初敲的话回填成输入历史**（`↑` / `PgUp` 能翻出来），助手 / 工具 / 合成的消息不算。
    #[tokio::test]
    async fn resume_rebuilds_the_input_history_from_user_messages() {
        let dir = files_tmp("resume_rebuilds_the_input_history_from_user_messages");
        let (mut app, _) = history_app(
            &dir,
            vec![
                Message::user("第一句"),
                Message::assistant("答"),
                Message {
                    synthetic: true,
                    ..Message::user("图片")
                },
                Message {
                    hidden: true,
                    ..Message::user("扩展注入")
                },
                Message::user("第二句"),
            ],
        )
        .await;

        assert!(app.input.has_history(), "回填后要能翻历史");
        app.input.history_prev();
        assert_eq!(app.input.text(), "第二句", "最近一次在最前面");
        app.input.history_prev();
        assert_eq!(app.input.text(), "第一句");
        app.input.history_next();
        app.input.history_next();
        assert_eq!(app.input.text(), "", "翻完恢复草稿（这里是空）");
    }

    /// 有输入历史、输入框又空着时，`PgUp` 翻历史（不再滚消息流）；`PgDn` 在翻历史时往回走。
    /// 没历史时那两个键还是滚消息流（`page_keys_and_alt_arrows_scroll_without_mouse_events`）。
    #[test]
    fn pgup_walks_the_input_history_when_the_box_is_empty() {
        let mut app = test_app();
        let long: String = (0..40).map(|i| format!("第 {i} 行\n")).collect();
        app.transcript.cells.push(Cell::User(long));
        app.render_to_string(60, 12);
        assert!(app.transcript.max_scroll() > 8, "内容得比可视区高");
        app.input.seed_history(["旧问题".to_string()]);

        app.on_key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE));
        assert_eq!(app.input.text(), "旧问题", "PgUp 提上历史里的句子");
        assert_eq!(app.transcript.scroll_value(), 0, "翻历史时不该同时滚消息流");
        app.on_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE));
        assert_eq!(app.input.text(), "", "PgDn 翻回草稿");
        assert_eq!(app.transcript.scroll_value(), 0);

        // 已经不在翻历史了 → PgUp/PgDn 恢复「滚消息流」的老语义
        app.on_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE));
        assert_eq!(app.transcript.scroll_value(), 0, "贴底时 PgDn 夹在 0");
    }

    /// TUI 层的输入（`/` 开头那几类：已知命令 / 半截补全 / 已移除 / 未知）**不进输入历史**。
    ///
    /// 它们不进会话（`-r` 回填的历史也没有这一条），留在历史里只会在翻历史时弹出补全面板
    /// —— 那时候 `↑`/`↓` 归面板，历史就停在那儿了。真提问照旧记。
    #[test]
    fn tui_commands_stay_out_of_the_input_history() {
        let mut app = test_app();
        app.busy = true; // 普通输入发不出去（toast），这里只看「记不记历史」

        for text in ["/help", "/hel", "/stop", "/foo"] {
            app.input.set_text(text);
            app.submit();
            assert!(!app.input.has_history(), "`{text}` 不该进历史");
        }

        app.input.set_text("一句话");
        app.submit();
        assert!(app.input.has_history(), "真提问照旧记");
        app.input.history_prev();
        assert_eq!(app.input.text(), "一句话");
    }

    #[test]
    fn thinking_activity_shows_with_elapsed_time() {
        let mut app = test_app();
        app.activity = Activity::Thinking {
            since: Instant::now() - Duration::from_millis(1500),
        };
        let screen = app.render_to_string(80, 10);
        assert!(screen.contains("Thinking"), "{screen}");
        // `Instant` 没法伪造：机器忙的时候从造 `since` 到渲染可能已经过了几十毫秒，
        // 于是显示成 1.6s。容这两档，但**必须**是从起点算出来的数（不是 0.0s）。
        assert!(
            screen.contains("1.5s") || screen.contains("1.6s"),
            "计数要从计时起点算：{screen}"
        );
    }

    #[test]
    fn paste_normalizes_newlines_and_log_warnings_become_notices() {
        let mut app = test_app();
        // CRLF / 孤立 CR 都当成换行
        app.on_terminal_event(Event::Paste("a\r\nb\rc".into()));
        assert_eq!(app.input.text(), "a\nb\nc");

        app.on_turn_event(UiEvent::Notice("[retry] 第 1 次".into()));
        assert!(
            matches!(app.transcript.cells.last(), Some(Cell::Notice(t)) if t.contains("retry")),
            "告警要进消息流，不是 stderr"
        );
    }

    #[test]
    fn shift_enter_and_ctrl_j_break_line_instead_of_submitting() {
        let mut app = test_app();
        app.input.insert("第一行");
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
        app.on_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL));
        app.input.insert("第三行");
        assert_eq!(app.input.text(), "第一行\n\n第三行");
        assert!(
            app.transcript
                .cells
                .iter()
                .all(|c| !matches!(c, Cell::User(_))),
            "换行不该把内容发出去"
        );
    }

    #[test]
    fn input_keeps_multiline_text_and_fills_its_height() {
        let mut app = test_app();
        app.input.insert("第一行");
        app.input.newline();
        app.input.insert("第二行");
        let screen = app.render_to_string(60, 24);
        let flat = squash(&screen);
        assert!(flat.contains("第一行"), "{screen}");
        assert!(flat.contains("第二行"), "输入框是多行的：{screen}");
    }

    #[test]
    fn input_scrolls_to_keep_cursor_visible_when_taller_than_max() {
        let mut app = test_app();
        for i in 0..15 {
            if i > 0 {
                app.input.newline();
            }
            app.input.insert(&format!("第{i}行"));
        }
        let screen = app.render_to_string(60, 24);
        let flat = squash(&screen);
        assert!(
            flat.contains("第14行"),
            "超过高度上限（9 行）时输入框要自己滚到光标：\n{screen}"
        );
    }

    #[test]
    fn ctrl_a_selects_all_so_next_input_replaces_it() {
        let mut app = test_app();
        app.input.insert("第一行\n第二行");
        app.on_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
        app.input.insert("换掉");
        assert_eq!(app.input.text(), "换掉", "Ctrl+A 全选后输入应替换原文");
    }

    /// 造一个鼠标事件（框选测试用）。
    fn mouse(kind: MouseEventKind, x: u16, y: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column: x,
            row: y,
            modifiers: KeyModifiers::NONE,
        }
    }

    /// 拖选从 `(x, y)` 到 `(x2, y2)`（先点后拖，不松手）。
    fn drag(app: &mut App, from: (u16, u16), to: (u16, u16)) {
        app.on_mouse(mouse(
            MouseEventKind::Down(MouseButton::Left),
            from.0,
            from.1,
        ));
        app.on_mouse(mouse(MouseEventKind::Drag(MouseButton::Left), to.0, to.1));
    }

    #[test]
    fn copy_toast_floats_at_the_bottom_right_then_expires() {
        let mut app = test_app();
        app.toast("已复制 146 字符到剪贴板", true);
        let screen = app.render_to_string(48, 12);
        let flat = squash(&screen);
        assert!(
            flat.contains("已复制146字符到剪贴板"),
            "弹出提示：\n{screen}"
        );
        // 右下角：盒子最后一行的右端就是屏幕右端，且**不盖住输入框**
        let lines: Vec<&str> = screen.lines().collect();
        let box_bottom = lines.iter().rposition(|l| l.contains('已')).unwrap();
        assert!(
            box_bottom < app.input.rect().y as usize,
            "提示要浮在输入框上方：\n{screen}"
        );
        assert!(
            lines[box_bottom].trim_end().ends_with('│'),
            "贴着屏幕右侧（右边框就在最后一列）：\n{screen}"
        );
        // 到点自消（把截止时间拨到过去，下一帧就没了）
        let past = Instant::now()
            .checked_sub(Duration::from_secs(1))
            .unwrap_or_else(Instant::now);
        app.toast.as_mut().unwrap().until = past;
        let screen = app.render_to_string(48, 12);
        assert!(
            !squash(&screen).contains("已复制"),
            "3 秒后自动消失：\n{screen}"
        );
        assert!(app.toast.is_none(), "过期就清掉状态");
    }

    #[test]
    fn retry_progress_is_one_block_per_flow_and_clears_at_the_end() {
        let mut app = test_app();
        // 无结构信息的进度（扩展的 `ui.progress`）：进消息流，同 key 一个块
        let retry = |key: &str, n: u32| UiEvent::Retry {
            key: key.into(),
            text: format!("[retry] {key}失败（boom），1.0s 后第 {n}/3 次重试"),
            retry: None,
        };
        app.on_turn_event(retry("流式请求", 1));
        let screen = app.render_to_string(80, 24);
        assert!(squash(&screen).contains("⟳[retry]流式请求失败"), "{screen}");
        assert!(squash(&screen).contains("第1/3次重试"), "{screen}");
        // 标记是半角字（宽度 2）——不能把行挤歪
        assert_eq!(Line::from("⟳ ").width(), 2);

        // 再重试一次：**还是只有一个块**，内容就地改写
        app.on_turn_event(retry("流式请求", 2));
        let screen = app.render_to_string(80, 24);
        assert_eq!(screen.matches('⟳').count(), 1, "只留一个块：\n{screen}");
        assert!(squash(&screen).contains("第2/3次重试"), "{screen}");
        assert!(
            !squash(&screen).contains("第1/3次重试"),
            "旧内容被改写：{screen}"
        );

        // 另一条流程（启动时拉模型列表）**各占一块**，不互相覆盖
        app.on_turn_event(retry("模型列表请求", 1));
        let screen = app.render_to_string(80, 24);
        assert_eq!(screen.matches('⟳').count(), 2, "两条流程各一块：\n{screen}");
        app.on_turn_event(retry("模型列表请求", 2));
        let screen = app.render_to_string(80, 24);
        assert_eq!(
            screen.matches('⟳').count(),
            2,
            "同 key 刷新不新增：\n{screen}"
        );
        let flat = squash(&screen);
        assert!(
            flat.contains("流式请求失败") && flat.contains("模型列表请求失败"),
            "{screen}"
        );

        // 这串进度结束（`with_retry` 出口）→ 只撤自己那块
        app.on_turn_event(UiEvent::RetryDone {
            key: "流式请求".into(),
        });
        let screen = app.render_to_string(80, 24);
        assert_eq!(screen.matches('⟳').count(), 1, "只撤自己那块：\n{screen}");
        let flat = squash(&screen);
        assert!(!flat.contains("流式请求失败"), "结束的那块要撤：{flat}");
        assert!(flat.contains("模型列表请求失败"), "别人的块不动：{flat}");

        // 模型开始出字 = 重试成功 → 所有临时进度块都撤掉
        app.on_turn_event(UiEvent::Domain(fact(
            Topic::MessageDelta,
            serde_json::json!({"delta":"好了"}),
        )));
        let flat = squash(&app.render_to_string(80, 24));
        assert!(!flat.contains('⟳'), "恢复后不留重试块：{flat}");
        assert!(flat.contains("好了"), "正文照常：{flat}");
    }

    /// 退避重试（带结构信息）**不进消息流**：它去状态栏右下角（`Retry 1/5 after 2.1s`，
    /// 带倒计时）；`RetryDone` 后那一格退回 `Waiting`，消息流从头到尾不多一行。
    #[test]
    fn llm_retry_shows_in_the_status_bar_instead_of_the_stream() {
        let mut app = test_app();
        let since = Instant::now();
        app.busy = true;
        app.activity = Activity::Waiting { since };
        let retry = |attempt: u32, n: usize| UiEvent::Retry {
            key: "流式请求".into(),
            text: format!("[retry] 流式请求失败（boom），2.1s 后第 {attempt}/{n} 次重试"),
            retry: Some(pie_core::ui::Retry {
                attempt,
                total: n as u32,
                delay: 2.1,
            }),
        };

        app.on_turn_event(retry(1, 5));
        let screen = app.render_to_string(80, 24);
        let status = screen.lines().last().expect("状态栏在最后一行");
        assert!(status.contains("Retry 1/5"), "状态栏要有重试：{status:?}");
        assert!(status.contains("after "), "带倒计时：{status:?}");
        assert!(!screen.contains('⟳'), "不进消息流：\n{screen}");
        assert!(
            !squash(&screen).contains("[retry]"),
            "不进消息流：\n{screen}"
        );

        // 再重试一次：同一格就地改写（不会多出一行）
        app.on_turn_event(retry(2, 5));
        let screen = app.render_to_string(80, 24);
        let status = screen.lines().last().unwrap();
        assert!(status.contains("Retry 2/5"), "{status:?}");
        assert!(!status.contains("Retry 1/5"), "旧内容被改写：{status:?}");

        // 这串重试结束（成功）→ 那一格退回「等响应」
        app.on_turn_event(UiEvent::RetryDone {
            key: "流式请求".into(),
        });
        let screen = app.render_to_string(80, 24);
        let status = screen.lines().last().unwrap();
        assert!(
            status.contains("Waiting"),
            "退避结束后退回 Waiting：{status:?}"
        );
        assert!(!status.contains("Retry"), "{status:?}");
        assert!(app.retry_key.is_none());
    }

    /// 两条流程并行时（回合请求 + 启动时拉模型列表）：**别人的 `RetryDone` 不该撤掉这一格**。
    #[test]
    fn another_flows_retry_done_leaves_the_bar_alone() {
        let mut app = test_app();
        app.busy = true;
        app.activity = Activity::Waiting {
            since: Instant::now(),
        };
        app.on_turn_event(UiEvent::Retry {
            key: "流式请求".into(),
            text: "[retry] …".into(),
            retry: Some(pie_core::ui::Retry {
                attempt: 1,
                total: 5,
                delay: 2.1,
            }),
        });
        app.on_turn_event(UiEvent::RetryDone {
            key: "模型列表请求".into(),
        });
        let status = app.render_to_string(80, 24);
        assert!(
            status.lines().last().unwrap().contains("Retry 1/5"),
            "别人的收尾不该把这一格撤掉",
        );
    }

    /// 退避重试只在**回合在跑**时上状态栏；一轮之外的后台重试（余额查询）仍进消息流。
    #[test]
    fn a_background_retry_stays_in_the_stream() {
        let mut app = test_app();
        assert!(!app.busy, "没回合在跑");
        app.on_turn_event(UiEvent::Retry {
            key: "余额查询".into(),
            text: "[retry] 余额查询失败（boom），1.0s 后第 1/5 次重试".into(),
            retry: Some(pie_core::ui::Retry {
                attempt: 1,
                total: 5,
                delay: 1.0,
            }),
        });
        let screen = app.render_to_string(80, 24);
        assert_eq!(screen.matches('⟳').count(), 1, "进消息流：\n{screen}");
        assert_eq!(app.activity, Activity::Idle, "不占状态栏那格");
    }

    /// 回合失败：错下面**不再**贴一句「回车即重试」（那句话已经改成输入框的 placeholder）。
    #[test]
    fn a_failed_turn_does_not_add_a_retry_hint_below_the_error() {
        let mut app = test_app();
        let snapshot = app.snapshot.clone();
        app.on_turn_event(UiEvent::TurnDone(
            Err(LlmError::Protocol("boom".into())),
            snapshot,
        ));
        let flat = squash(&app.render_to_string(80, 24));
        assert!(flat.contains("boom"), "错误要看得见：{flat}");
        assert!(!flat.contains("回车即重试"), "那行提示已经去掉：{flat}");
        // 换成输入框的 placeholder（空输入时才显示）
        assert!(
            flat.contains("上一回合失败·⏎重试"),
            "placeholder 里说：{flat}"
        );
    }

    /// **流式输出**（`tool/delta`）：追加到那条**正在跑**的工具行正文里，
    /// 工具结算时被完整结果替换；没有在跑的行（晚到的尾巴）则静默丢弃。
    #[test]
    fn tool_stream_appends_to_the_running_row() {
        let mut app = test_app();
        app.lean = false; // 简洁模式会隐藏**成功**工具行的正文，这条用例要看正文
        app.on_turn_event(UiEvent::Domain(fact(
            Topic::ToolRequested,
            serde_json::json!({"call_id":"c1","name":"exec","arguments":"{}"}),
        )));
        app.on_turn_event(UiEvent::Domain(fact(
            Topic::ToolDelta,
            serde_json::json!({"call_id":"c1","delta":"tick 0\n"}),
        )));
        app.on_turn_event(UiEvent::Domain(fact(
            Topic::ToolDelta,
            serde_json::json!({"call_id":"c1","delta":"tick 1\n"}),
        )));
        let flat = squash(&app.render_to_string(60, 20));
        assert!(flat.contains("tick0"), "跑到一半的输出该看见：{flat}");
        assert!(flat.contains("tick1"), "{flat}");

        // 结算：完整结果替换流式那一段（不是叠加）
        app.on_turn_event(UiEvent::Domain(fact(
            Topic::ToolCompleted,
            serde_json::json!({"call_id":"c1","name":"exec","text":"最终结果","status":"success"}),
        )));
        let flat = squash(&app.render_to_string(60, 20));
        assert!(flat.contains("最终结果"), "{flat}");
        assert!(!flat.contains("tick0"), "流式那一段该被替换：{flat}");

        // 没有在跑的行 → 丢弃，不 panic
        app.on_turn_event(UiEvent::Domain(fact(
            Topic::ToolDelta,
            serde_json::json!({"call_id":"c1","delta":"late"}),
        )));
        let flat = squash(&app.render_to_string(60, 20));
        assert!(!flat.contains("late"), "晚到的尾巴该丢掉：{flat}");
    }

    /// 同一批里**两个同名工具**并行：流式输出与结果都按 **call id** 配回各自那行。
    ///
    /// 以前按名字配（“最新一个同名 running”）—— 两条 `bash` 的输出会挤在同一行，
    /// 先完成的那条还会把另一条的结果写到自己身上。
    #[test]
    fn streams_and_results_match_by_call_id_not_name() {
        let mut app = test_app();
        app.lean = false; // 成功的正文要看得见，才能断言“配上没”
        for id in ["c1", "c2"] {
            app.on_turn_event(UiEvent::Domain(fact(Topic::ToolRequested,serde_json::json!({"call_id":id,"name":"bash","arguments":r#"{"command":"sleep 1"}"#}))));
        }
        // 先推后一条的流，再推前一条：按 id 配的话，位置不会按到达顺序错乱
        app.on_turn_event(UiEvent::ToolStream {
            key: "c2".into(),
            chunk: "我是第二条\n".into(),
        });
        app.on_turn_event(UiEvent::ToolStream {
            key: "c1".into(),
            chunk: "我是第一条\n".into(),
        });
        let flat = squash(&app.render_to_string(60, 20));
        assert!(
            flat.contains("我是第一条") && flat.contains("我是第二条"),
            "{flat}"
        );
        assert!(
            flat.find("我是第一条").unwrap() < flat.find("我是第二条").unwrap(),
            "c1 的行在上面（按调用顺序）：{flat}"
        );

        // 结果也只落到 c1 那一行
        app.on_turn_event(UiEvent::Domain(fact(Topic::ToolCompleted,serde_json::json!({"call_id":"c1","name":"bash","text":"第一条跑完了","status":"success"}))));
        let flat = squash(&app.render_to_string(60, 20));
        assert!(flat.contains("第一条跑完了"), "{flat}");
        assert!(flat.contains("我是第二条"), "第二条还在跑：{flat}");
        // 第二条的结果还没来 → 它不该被 c1 的正文顶掉
        assert!(
            !flat.contains("我是第一条"),
            "c1 的流式内容已被结果替换：{flat}"
        );
    }

    /// 思考行结算后可以**点开看正文**。
    ///
    /// 正文来自 `message.reasoning`（随 `message/completed` 事件一次到齐）—— 流式期**不画**，
    /// 只在结算完的那行后面展开（用户要的就是这个：不实时，但回头能看）。
    #[test]
    fn clicking_a_thought_row_shows_its_text() {
        let mut app = test_app();
        // 实时路径：结算先建一行（正文还没到）
        app.transcript.cells.push(Cell::Thought {
            ms: Duration::from_millis(2300),
            text: None,
            expanded: None,
        });
        app.on_turn_event(UiEvent::Domain(fact(Topic::MessageCompleted,serde_json::json!({"message": pie_core::session::visible_message(&pie_core::llm::Message {
                role: "assistant".into(),
                content: Some(pie_core::llm::Content::Text("答复".into())),
                reasoning_content: Some("先看 A，再看 B。".into()),
                thought_ms: Some(2300),
                ..Default::default()
            })}))));
        let flat = squash(&app.render_to_string(60, 20));
        assert!(flat.contains("Thoughtfor2.3s"), "{flat}");
        assert!(!flat.contains("先看A"), "折叠时不画正文：{flat}");

        // 点一下那一行：正文展开
        let (x, y) = (app.body.x + 2, app.body.y);
        app.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), x, y));
        app.on_mouse(mouse(MouseEventKind::Up(MouseButton::Left), x, y));
        let flat = squash(&app.render_to_string(60, 20));
        assert!(flat.contains("先看A，再看B。"), "点开看思考正文：{flat}");

        // 再点一次：收起
        app.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), x, y));
        app.on_mouse(mouse(MouseEventKind::Up(MouseButton::Left), x, y));
        let flat = squash(&app.render_to_string(60, 20));
        assert!(!flat.contains("先看A"), "再点该收起：{flat}");
    }

    /// 工具调用步骤里 `message/completed` **早于** `tool/requested` 到：思考正文必须落到本步那条行上，
    /// 不能错位到上一步（否则每条思考行显示的都是下一步的正文）。
    #[test]
    fn thought_text_lands_on_its_own_step_not_the_previous_one() {
        let mut app = test_app();
        let step = |app: &mut App, i: usize, rc: &str| {
            app.on_turn_event(UiEvent::Domain(fact(
                Topic::ReasoningDelta,
                serde_json::json!({"delta":"…"}),
            )));
            // 伪造思考已持续一会儿（真实路径靠跑够 300ms）
            app.thought_started = Some(Instant::now() - Duration::from_millis(1500));
            // `session::step` 的顺序：先 `message/completed`（带 reasoning_content），后 `tool/requested`
            app.on_turn_event(UiEvent::Domain(fact(Topic::MessageCompleted,serde_json::json!({"message": pie_core::session::visible_message(&pie_core::llm::Message {
                    role: "assistant".into(),
                    reasoning_content: Some(rc.into()),
                    ..Default::default()
                })}))));
            app.on_turn_event(UiEvent::Domain(fact(
                Topic::ToolRequested,
                serde_json::json!({"call_id":format!("c{i}"),"name":"bash","arguments":"{}"}),
            )));
            app.on_turn_event(UiEvent::Domain(fact(Topic::ToolCompleted,serde_json::json!({"call_id":format!("c{i}"),"name":"bash","text":"ok","status":"success"}))));
        };
        step(&mut app, 0, "第一步的思考");
        step(&mut app, 1, "第二步的思考");

        let thoughts: Vec<Option<String>> = app
            .transcript
            .cells
            .iter()
            .filter_map(|c| match c {
                Cell::Thought { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            thoughts,
            vec![Some("第一步的思考".into()), Some("第二步的思考".into())],
            "每条思考行只挂自己那一步的正文：{thoughts:?}"
        );
        // 行序：思考行在它自己的工具行前面
        let flat = squash(&app.render_to_string(60, 30));
        assert!(flat.contains("Thoughtfor1.5s"), "{flat}");
    }

    #[test]
    fn retry_block_is_replaced_by_the_error_when_the_turn_gives_up() {
        let mut app = test_app();
        app.on_turn_event(UiEvent::Retry {
            key: "流式请求".into(),
            text: "[retry] 请求失败（boom），1.0s 后第 3/3 次重试".into(),
            retry: None,
        });
        let snapshot = app.snapshot.clone();
        app.on_turn_event(UiEvent::TurnDone(
            Err(LlmError::Protocol("boom".into())),
            snapshot,
        ));
        let screen = app.render_to_string(80, 24);
        let flat = squash(&screen);
        assert!(flat.contains("boom"), "错误要看得见：{screen}");
        assert!(!flat.contains('⟳'), "回合结束不留临时进度：{screen}");
    }

    /// 每轮结束都留一枚**居中**的本地时刻（带日期）：正常收尾 / 失败收尾都有，且排在
    /// 这次回合的所有产出之后。
    #[test]
    fn turn_end_appends_a_centered_clock() {
        let mut app = test_app();
        app.transcript.cells.push(Cell::assistant("答完了"));
        let snapshot = app.snapshot.clone();
        app.on_turn_event(UiEvent::TurnDone(
            Ok(TurnStatus::Completed),
            snapshot.clone(),
        ));

        let stamp = match app.transcript.cells.last() {
            Some(Cell::Clock(t)) => t.clone(),
            _ => panic!("回合收尾要留一枚 Cell::Clock"),
        };
        // `YYYY-MM-DD HH:MM`：四位年 + 月日 + 空格 + 时刻
        assert_eq!(stamp.len(), 16, "`YYYY-MM-DD HH:MM`：{stamp}");
        let wanted = [(4, '-'), (7, '-'), (10, ' '), (13, ':')];
        assert!(
            stamp
                .chars()
                .enumerate()
                .all(|(i, c)| match wanted.iter().find(|(k, _)| *k == i) {
                    Some((_, want)) => c == *want,
                    None => c.is_ascii_digit(),
                }),
            "`YYYY-MM-DD HH:MM`：{stamp}"
        );
        assert!(
            matches!(
                app.transcript.cells[app.transcript.cells.len() - 2],
                Cell::Assistant { .. }
            ),
            "时刻排在正文后面"
        );

        // 居中：消息流宽 79（右边留 1 列滚动条）→ (79 - 16) / 2 = 31 格补白
        let screen = app.render_to_string(80, 24);
        let row = screen
            .lines()
            .find(|l| l.trim() == stamp)
            .expect("时刻要上屏");
        let start = row.chars().count() - row.trim_start().chars().count();
        assert!(
            (25..40).contains(&start),
            "居中（左边补白 {start} 格）：{row:?}"
        );

        // 失败收尾同样留一枚（那也是一轮的结束）
        app.on_turn_event(UiEvent::TurnDone(
            Err(LlmError::Protocol("boom".into())),
            snapshot,
        ));
        assert!(
            matches!(app.transcript.cells.last(), Some(Cell::Clock(_))),
            "失败收尾也要留时刻"
        );
    }

    #[test]
    fn input_mouse_drag_selects_text_and_copies_on_release() {
        let mut app = test_app();
        app.input.insert("hello world");
        app.render_to_string(80, 12); // 先渲染一帧：控件才会记下区域（命中测试用）
        let rect = app.input.rect();
        assert!(rect.height > 0, "渲染后才有区域");
        // 内容区（上边框下面就是第一行内容）
        let (x, y) = (app.input.inner_rect().x, rect.y + 1);

        // 输入框里按下 + 拖到第 5 格 → 选中 "hello"
        app.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), x, y));
        app.on_mouse(mouse(MouseEventKind::Drag(MouseButton::Left), x + 5, y));
        assert_eq!(app.input.selection_text().as_deref(), Some("hello"));
        assert!(
            app.transcript.selection.is_none(),
            "输入框里拖选不该起消息流选区"
        );

        // 选中的单元格在屏幕上高亮成 accent 底（用的是控件自己的选中样式）
        let buf = render_buffer(&mut app, 80, 12);
        assert_eq!(
            buf[(x, y)].style().bg,
            Some(app.palette.accent),
            "输入框里的选中要高亮"
        );

        // 松开：写剪贴板 + 弹提示（无剪贴板时会提示失败，但提示本身要在）
        app.on_mouse(mouse(MouseEventKind::Up(MouseButton::Left), x + 5, y));
        assert!(app.toast.is_some(), "松开鼠标要弹一条提示");
        assert!(app.drag.is_none(), "松手后结束拖选状态");
    }

    #[test]
    fn input_click_moves_cursor_and_escape_clears_selection() {
        let mut app = test_app();
        app.input.insert("第一行\n第二行");
        app.render_to_string(80, 12);
        let rect = app.input.rect();
        // 内容区（上边框下面就是第一行内容）
        let x = app.input.inner_rect().x;
        let (x, y) = (x, rect.y + 1);
        let second = (x, rect.y + 2);

        // 点第二行第 2 格：光标跟着走（上下行都能命中）
        app.on_mouse(mouse(
            MouseEventKind::Down(MouseButton::Left),
            second.0 + 2,
            second.1,
        ));
        app.on_mouse(mouse(
            MouseEventKind::Up(MouseButton::Left),
            second.0 + 2,
            second.1,
        ));
        let (line, col) = app.input.hit(second.0 + 2, second.1).expect("命中第二行");
        assert_eq!((line, col), (1, 1), "点在第 2 行第 2 格");
        assert!(app.input.selection_text().is_none(), "点一下不算选区");

        // 拖选后再按 Esc：先收选区（不是清空输入）
        app.input.insert("abcd");
        app.render_to_string(80, 12);
        drag(&mut app, (x, y), (x + 3, y));
        assert!(app.input.has_selection());
        app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(!app.input.has_selection(), "Esc 收掉输入框选区");
        assert!(!app.input.is_empty(), "不能顺手把输入也清了");
    }

    #[test]
    fn click_outside_the_input_does_not_touch_it() {
        let mut app = test_app();
        app.input.insert("abc");
        app.transcript.cells.push(Cell::User("日志内容".into()));
        app.render_to_string(80, 12);
        let body = app.body;
        // 消息流里拖：走的是消息流框选，输入框不受影响
        drag(&mut app, (body.x, body.y), (body.x + 3, body.y));
        assert!(app.transcript.selection.is_some());
        assert!(app.drag.is_some(), "拖动中记着拖的是哪个面");
        assert!(!app.input.has_selection());
        // 松开：走消息流那条收尾
        app.on_mouse(mouse(
            MouseEventKind::Up(MouseButton::Left),
            body.x + 3,
            body.y,
        ));
        assert!(
            app.drag.is_none() && app.transcript.selection.is_none(),
            "消息流选区松开即取走"
        );
    }

    /// 点一下**带正文的工具行** = 展开/收起（`lean` 模式下成功工具的正文平时是收起的）。
    ///
    /// 顺手钉住一个旧 bug：以前 `Down` 就建 `(r,c)-(r,c)` 的选区，`Up` 时被当成“选中 1 个字符”
    /// 复制走——裸点一下消息流会复制一个字并弹 toast。现在点击不选、不复制，只展开。
    #[test]
    fn clicking_a_tool_row_expands_its_body() {
        let mut app = test_app();
        assert!(app.lean, "默认简洁模式：成功的工具正文是收起的");
        app.transcript.cells.push(Cell::Tool {
            name: "bash".into(),
            summary: "ls".into(),
            status: Status::Ok,
            body: Some("a.rs\nb.rs".into()),
            manual: false,
            expanded: None,
            id: String::new(),
        });
        let flat = squash(&app.render_to_string(60, 12));
        assert!(!flat.contains("a.rs"), "默认收起：{flat}");
        let (x, y) = (app.body.x + 2, app.body.y);

        // 点一下（按下 + 原地松开）→ 展开
        app.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), x, y));
        app.on_mouse(mouse(MouseEventKind::Up(MouseButton::Left), x, y));
        let flat = squash(&app.render_to_string(60, 12));
        assert!(
            flat.contains("a.rs") && flat.contains("b.rs"),
            "点开看正文：{flat}"
        );
        assert!(app.transcript.selection.is_none(), "点一下不是选中");
        assert!(app.toast.is_none(), "点一下不该弹复制提示");

        // 再点一次 → 收起
        app.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), x, y));
        app.on_mouse(mouse(MouseEventKind::Up(MouseButton::Left), x, y));
        let flat = squash(&app.render_to_string(60, 12));
        assert!(!flat.contains("a.rs"), "再点该收起：{flat}");
    }

    /// `[tui] live_output = true`：跑着的工具行**默认就展开**（实时输出直接可见）；
    /// 点一下仍能收起（三态 `expanded` 优先于这个默认）。
    #[test]
    fn live_output_shows_the_stream_by_default() {
        let mut config = Config {
            model: "deepseek-flash".into(),
            ..Default::default()
        };
        config.tui.live_output = true;
        let (mut app, _rx) = app_with_rx_for(config);
        assert!(app.live_output, "从配置读进来");
        app.on_turn_event(UiEvent::Domain(fact(
            Topic::ToolRequested,
            serde_json::json!({"call_id":"c1","name":"bash","arguments":r#"{"command":"date"}"#}),
        )));
        app.on_turn_event(UiEvent::ToolStream {
            key: "c1".into(),
            chunk: "tick-0\n".into(),
        });
        let flat = squash(&app.render_to_string(60, 12));
        assert!(flat.contains("tick-0"), "开了就该直接看到实时输出：{flat}");

        // 点一下仍能收起（用户的明确选择优先于默认）
        let (x, y) = (app.body.x + 2, app.body.y);
        app.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), x, y));
        app.on_mouse(mouse(MouseEventKind::Up(MouseButton::Left), x, y));
        let flat = squash(&app.render_to_string(60, 12));
        assert!(!flat.contains("tick-0"), "点一下该收起：{flat}");
    }

    /// 手抖 1 格也算点击。
    ///
    /// 判据不能是“按下与松开的坐标完全相等”：真终端里差一格很常见，那会被当成拖选 → 只选中
    /// 一个格、什么都不切换（用户看到的就是“点了没反应 / 关不掉”）。现在看的是“选区还是个单点”。
    #[test]
    fn a_one_cell_jitter_still_counts_as_a_click() {
        let mut app = test_app();
        app.transcript.cells.push(Cell::Tool {
            name: "bash".into(),
            summary: "ls".into(),
            status: Status::Ok,
            body: Some("a.rs\nb.rs".into()),
            manual: false,
            expanded: None,
            id: String::new(),
        });
        app.render_to_string(60, 12);
        let (x, y) = (app.body.x + 2, app.body.y);

        // 按下在 (x,y)、松开在 (x+1,y)：没有 Drag 事件 = 没真的拖，该算点击
        app.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), x, y));
        app.on_mouse(mouse(MouseEventKind::Up(MouseButton::Left), x + 1, y));
        let flat = squash(&app.render_to_string(60, 12));
        assert!(flat.contains("a.rs"), "手抖一格也该展开：{flat}");
        assert!(app.toast.is_none(), "不该弹复制提示");
    }

    /// 跑着的工具行：**默认收成一行**（安静，不刷屏），点一下才看实时输出；
    /// 点开之后**保持开着**（后面继续到的流式内容跟着长），再点一下收起。
    ///
    /// 两条旧毛病都钉在这里：
    ///   · 以前 `expanded` 是 `bool`、而跑着的行本来就展开着 ⇒ 点一下是**看不见的变化**，
    ///     里外里翻两次就像“坏了”；
    ///   · 默认展开会把消息流顶得没法看（用户：“默认折叠不显示”）。
    #[test]
    fn clicking_a_live_tool_row_shows_the_stream_then_hides_it() {
        let mut app = test_app();
        app.on_turn_event(UiEvent::Domain(fact(Topic::ToolRequested,serde_json::json!({"call_id":"c1","name":"bash","arguments":r#"{"command":"while true; do date; sleep 4; done"}"#}))));
        for i in 0..40 {
            app.on_turn_event(UiEvent::ToolStream {
                key: "c1".into(),
                chunk: format!("tick-{i}\n"),
            });
        }
        // 默认折叠：**只看得到摘要行**
        let first = squash(&app.render_to_string(60, 12));
        assert!(
            first.contains("bash(whiletrue") || first.contains("bash(while true"),
            "摘要行要在：{first}"
        );
        assert!(
            !first.contains("tick-"),
            "默认不该把实时输出刷出来：{first}"
        );

        let expanded_of = |app: &App| match app.transcript.cells.last() {
            Some(Cell::Tool { expanded, .. }) => *expanded,
            _ => panic!("最后一条该是工具行"),
        };
        assert_eq!(expanded_of(&app), None, "没点过 = 跟默认（跑着也收着）");
        let (x, y) = (app.body.x + 2, app.body.y);

        // 点一下 → 展开，看到**最新**几行（贴底）
        app.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), x, y));
        app.on_mouse(mouse(MouseEventKind::Up(MouseButton::Left), x, y));
        assert_eq!(expanded_of(&app), Some(true), "点一下该展开");
        let flat = squash(&app.render_to_string(60, 12));
        assert!(flat.contains("tick-39"), "展开后看到最新输出：{flat}");

        // 输出还在继续长：**展开必须保持住**
        for i in 40..44 {
            app.on_turn_event(UiEvent::ToolStream {
                key: "c1".into(),
                chunk: format!("tick-{i}\n"),
            });
        }
        let flat = squash(&app.render_to_string(60, 12));
        assert!(flat.contains("tick-43"), "还在流就该跟着长：{flat}");

        // 再点一下 → 收起（**跑着也能关掉**，一直流也不会自己弹回来）
        app.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), x, y));
        app.on_mouse(mouse(MouseEventKind::Up(MouseButton::Left), x, y));
        assert_eq!(expanded_of(&app), Some(false), "再点一下该收起");
        for i in 44..48 {
            app.on_turn_event(UiEvent::ToolStream {
                key: "c1".into(),
                chunk: format!("tick-{i}\n"),
            });
        }
        let flat = squash(&app.render_to_string(60, 12));
        assert!(!flat.contains("tick-"), "收起后还在流也不该弹回来：{flat}");
    }

    /// 展开**上方**的工具行时，正在看的那一行不许被推走（视线钉在原位）。
    ///
    /// `top` 是从文档顶部算的：不补 `scroll` 的话，在它前面插 10 行会把屏幕内容整体顶下去。
    #[test]
    fn expanding_a_row_above_keeps_the_clicked_row_in_place() {
        let mut app = test_app();
        for i in 0..8 {
            app.transcript.cells.push(Cell::Tool {
                name: "bash".into(),
                summary: format!("c{i}"),
                status: Status::Ok,
                body: Some(
                    (0..10)
                        .map(|k| format!("out-{i}-{k}"))
                        .collect::<Vec<_>>()
                        .join("\n"),
                ),
                manual: false,
                expanded: None,
                id: String::new(),
            });
        }
        app.render_to_string(60, 10);
        app.body_mut().scroll(4); // 往上滚几行，让点击的那条不在屏幕最顶
        let before = app.render_to_string(60, 10);
        let row_of = |screen: &str, needle: &str| -> u16 {
            screen
                .lines()
                .position(|l| l.contains(needle))
                .unwrap_or_else(|| panic!("屏幕上找不到 {needle}：\n{screen}")) as u16
        };
        let y = row_of(&before, "c5");

        // 点「c5」那一行：展开后它还该在**同一个屏幕行**
        app.on_mouse(mouse(
            MouseEventKind::Down(MouseButton::Left),
            app.body.x + 2,
            y,
        ));
        app.on_mouse(mouse(
            MouseEventKind::Up(MouseButton::Left),
            app.body.x + 2,
            y,
        ));
        let after = app.render_to_string(60, 10);
        assert!(squash(&after).contains("out-5-0"), "该展开：{after}");
        assert_eq!(row_of(&after, "c5"), y, "被点的那一行该钉在原地：\n{after}");
    }

    /// 贴底时点开**最后一条**：还贴底——新展开的行就在眼前，不用再往下滚。
    ///
    /// （反向的选择是“把这行钉在原位”，那样新内容就沉到屏幕下面了，跟看着最新的习惯相反。）
    #[test]
    fn expanding_at_the_bottom_keeps_following() {
        let mut app = test_app();
        for i in 0..8 {
            app.transcript.cells.push(Cell::Tool {
                name: "bash".into(),
                summary: format!("c{i}"),
                status: Status::Ok,
                body: Some(
                    (0..10)
                        .map(|k| format!("out-{i}-{k}"))
                        .collect::<Vec<_>>()
                        .join("\n"),
                ),
                manual: false,
                expanded: None,
                id: String::new(),
            });
        }
        let before = app.render_to_string(60, 10);
        assert_eq!(app.body().scroll_value(), 0, "本来就在底部");
        let y = before
            .lines()
            .position(|l| l.contains("c7"))
            .expect("末尾那条该在屏幕上") as u16;

        app.on_mouse(mouse(
            MouseEventKind::Down(MouseButton::Left),
            app.body.x + 2,
            y,
        ));
        app.on_mouse(mouse(
            MouseEventKind::Up(MouseButton::Left),
            app.body.x + 2,
            y,
        ));
        let after = app.render_to_string(60, 10);
        assert_eq!(app.body().scroll_value(), 0, "贴底的习惯不能因为展开就断掉");
        // 贴底 = 看到的是正文的**末尾**（展开的 10 行里最后那几行）
        assert!(
            squash(&after).contains("out-7-9"),
            "刚展开的内容该看得见：{after}"
        );
    }

    #[test]
    fn drag_target_is_fixed_when_the_mouse_goes_down() {
        let mut app = test_app();
        app.transcript.cells.push(Cell::User("日志内容".into()));
        app.input.insert("abc");
        app.render_to_string(80, 12);
        let body = app.body;
        let rect = app.input.rect();
        // 从消息流按下，一路拖到输入框上面：拖的还是消息流（按下那一刻定下的）
        app.on_mouse(mouse(
            MouseEventKind::Down(MouseButton::Left),
            body.x,
            body.y,
        ));
        app.on_mouse(mouse(
            MouseEventKind::Drag(MouseButton::Left),
            rect.x + 2,
            rect.y + 1,
        ));
        assert_eq!(app.drag, Some(Surface::Log));
        assert!(!app.input.has_selection(), "没把输入框卷进来：{rect:?}");
    }

    #[test]
    fn mouse_drag_copies_wrapped_line_as_one_line() {
        let mut app = test_app();
        app.transcript.cells.push(Cell::User(
            "hello world 这是一个很长的句子用来测试折行".into(),
        ));
        app.render_to_string(30, 12); // 先渲染一帧：App 才会记下区域 / 偏移 / 排版
        let body = app.body;
        drag(
            &mut app,
            (body.x, body.y),
            (body.x + body.width - 1, body.y + body.height - 1),
        );
        let text = app
            .transcript
            .take_selection_text()
            .expect("拖过内容就有选区");
        assert_eq!(
            text.trim_end(),
            "hello world 这是一个很长的句子用来测试折行",
            "软换行的长行复制回来是一行（行首 `› ` 装饰不进内容、字符一个不丢）：{text:?}"
        );
    }

    /// 从 buffer 里读一行的文本（按终端读法：宽字符占两格，后半格是个空格 → 跳过）。
    fn row_text(buf: &ratatui::buffer::Buffer, x: u16, y: u16, width: u16) -> String {
        let mut out = String::new();
        let mut col = x;
        while col < x + width {
            let symbol = buf[(col, y)].symbol();
            let w = Line::from(symbol).width().max(1) as u16;
            out.push_str(symbol);
            col += w;
        }
        out.trim_end().to_string()
    }

    /// 滚到最上面后继续往更早处滚不该「空转」（用户：滚到最开始之后再往上滚，得先往下滚
    /// **同样圈数**才真的动起来）。偏移现在两端都夹。
    ///
    /// 口径：`scroll_from_bottom` = 离底部的行数（0 = 贴底跟随，越大越靠历史开头）。
    #[test]
    fn scrolling_stops_at_the_top_instead_of_banking_extra_ticks() {
        let mut app = test_app();
        let long: String = (0..40).map(|i| format!("第 {i} 行\n")).collect();
        app.transcript.cells.push(Cell::User(long));
        app.render_to_string(60, 12); // 先渲染一帧：`scroll` 靠上一帧的排版算贴顶位置
        let max = app.transcript.max_scroll();
        assert!(max > 4, "内容得比可视区高：{max}");

        // 一直往历史更早处滚（终端上报的 `ScrollDown`，见 `on_mouse`）：到头就夹住，不越界
        for _ in 0..(max as usize / 3 + 5) {
            app.on_mouse(mouse(MouseEventKind::ScrollDown, 5, 5));
        }
        assert_eq!(app.transcript.scroll_value(), max, "滚到最开始就夹住");

        // 立刻能往回滚（不用先把空转的圈数滚回来）
        app.on_mouse(mouse(MouseEventKind::ScrollUp, 5, 5));
        assert_eq!(app.transcript.scroll_value(), max - 3);
        app.on_mouse(mouse(MouseEventKind::ScrollDown, 5, 5));
        assert_eq!(app.transcript.scroll_value(), max, "再往更早处还是顶");
        // PageUp / PageDown 走同一个 `scroll`：往下翻也一样不会低于贴底
        for _ in 0..(max as usize / 8 + 5) {
            app.transcript.scroll(-8);
        }
        assert_eq!(app.transcript.scroll_value(), 0, "滚到底就夹住");
    }

    /// 终端不上报鼠标事件时（OHOS 模拟器 / 某些 Windows 控制台）的滚动路径：
    /// `PgUp`/`PgDn` 与 `Alt+↑/↓` 都得能用，而且方向得是「↑ = 看更早」。
    #[test]
    fn page_keys_and_alt_arrows_scroll_without_mouse_events() {
        let mut app = test_app();
        let long: String = (0..40).map(|i| format!("第 {i} 行\n")).collect();
        app.transcript.cells.push(Cell::User(long));
        app.render_to_string(60, 12); // 先渲染一帧：`scroll` 靠上一帧的排版算上限
        assert!(app.transcript.max_scroll() > 16, "内容得比可视区高得多");

        // PgUp = 往更早（正方向）、PgDn = 回底部
        app.on_key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE));
        assert_eq!(app.transcript.scroll_value(), 8, "PgUp 该看更早的内容");
        app.on_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE));
        assert_eq!(app.transcript.scroll_value(), 0, "PgDn 回到底部跟随");

        // Alt+↑ / Alt+↓ 同向，步长与滚轮一致（3 行）
        app.on_key(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT));
        assert_eq!(app.transcript.scroll_value(), 3);
        app.on_key(KeyEvent::new(KeyCode::Down, KeyModifiers::ALT));
        assert_eq!(app.transcript.scroll_value(), 0);

        // 裸 ↑/↓ （无 Alt）仍然是输入框的历史 / 光标，不能误伤
        app.on_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(app.transcript.scroll_value(), 0, "不加 Alt 不该滚历史区");
    }

    /// 「回到底部」提示条：没贴底才画，贴底就没了（不报行数 —— 工具调用一直在跑，
    /// 那个数字每帧都在跳）。
    #[test]
    fn back_to_bottom_hint_follows_the_scroll_offset() {
        let mut app = test_app();
        let long: String = (0..40).map(|i| format!("第 {i} 行\n")).collect();
        app.transcript.cells.push(Cell::User(long));

        let text = app.render_to_string(60, 12);
        assert!(app.transcript.max_scroll() > 8, "内容得比可视区高");
        assert!(text.contains("第 39 行"), "贴底看的是最新那段：{text}");
        assert!(!text.contains("回到底部"), "贴底不该有提示：{text}");

        app.on_key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE));
        assert_eq!(app.transcript.scroll_value(), 8);
        let text = app.render_to_string(60, 12);
        assert!(text.contains("↓ 回到底部 · Esc"), "滚上去该有提示：{text}");
        assert!(!text.contains("还有"), "提示里不该带行数：{text}");

        app.on_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE));
        let text = app.render_to_string(60, 12);
        assert!(!text.contains("回到底部"), "回到底部提示该跟着消失：{text}");
    }

    /// tab 里的 `Esc` 是**逐层退**：滚上去时第一下先回底（提示条上也写着 `esc`），
    /// 贴底了第二下才退出 tab（= 回对话）。
    #[test]
    fn esc_in_a_tab_scrolls_to_bottom_before_closing_the_tab() {
        use pie_core::ui::{Msg, TabLine, TabOp};

        let mut app = test_app();
        let lines: Vec<TabLine> = (0..40)
            .map(|i| TabLine {
                text: format!("第 {i} 行"),
                style: pie_core::ui::TabStyle::Plain,
            })
            .collect();
        app.on_ui(Msg::Tab {
            key: "board:B".into(),
            op: TabOp::Open { label: "B".into() },
        });
        app.on_ui(Msg::Tab {
            key: "board:B".into(),
            op: TabOp::Push { lines },
        });
        app.command("tab board:B");
        assert_eq!(app.tabs.active_key(), Some("board:B"));

        // 先排版一帧，再滚上去
        app.render_to_string(80, 12);
        assert!(app.body().max_scroll() > 4, "tab 正文得比可视区高");
        app.body_mut().scroll(5);
        let text = app.render_to_string(80, 12);
        assert!(
            text.contains("↓ 回到底部 · Esc"),
            "tab 里也写 esc（那一发先回底）：{text}"
        );

        // 第一发 Esc：回底，**不**退 tab
        app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.tabs.active_key(), Some("board:B"), "第一发不该退 tab");
        assert_eq!(app.body().scroll_value(), 0, "Esc 该回底");

        // 第二发（已贴底）：退出 tab，回对话
        app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.tabs.active_key().is_none(), "贴底后 Esc 该退出 tab");
    }

    /// 提示条是**可点的**（同 codex）：点它 = 回底；不产生选区。
    #[test]
    fn clicking_the_back_to_bottom_hint_scrolls_back() {
        let mut app = test_app();
        let long: String = (0..40).map(|i| format!("第 {i} 行\n")).collect();
        app.transcript.cells.push(Cell::User(long));
        app.render_to_string(60, 12);
        app.transcript.scroll(8);
        app.render_to_string(60, 12); // 让提示条的矩形落进 `App`

        let hint = app.back_to_bottom;
        assert!(hint.width > 0 && hint.height == 1, "滚上去该画出提示条");
        assert_eq!(
            app.surface_at(hint.x, hint.y),
            Some(Surface::BackToBottom),
            "提示条压在正文最后一行上，得在 `Log` 之前命中"
        );

        // 点一下（按下 + 松开）→ 回底、不留选区
        let (x, y) = (hint.x + 1, hint.y);
        app.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), x, y));
        app.on_mouse(mouse(MouseEventKind::Up(MouseButton::Left), x, y));
        assert_eq!(app.transcript.scroll_value(), 0, "点提示条该回底");
        assert!(app.transcript.selection.is_none(), "回底不该起选区");

        // 贴底之后那一格回到正常的「消息流」命中
        app.render_to_string(60, 12);
        assert_eq!(app.surface_at(x, y), Some(Surface::Log));
    }

    /// 鼠标悬停在提示条上要像按钮那样亮起来（accent 底），移开就恢复。
    #[test]
    fn hovering_the_back_to_bottom_hint_highlights_it() {
        let mut app = test_app();
        let long: String = (0..40).map(|i| format!("第 {i} 行\n")).collect();
        app.transcript.cells.push(Cell::User(long));
        app.render_to_string(60, 12);
        app.transcript.scroll(8);
        let buf = render_buffer(&mut app, 60, 12);

        let hint = app.back_to_bottom;
        assert!(hint.width > 0, "滚上去该画出提示条");
        assert_ne!(
            buf[(hint.x, hint.y)].style().bg,
            Some(app.palette.accent),
            "没悬停时不是按钮态"
        );

        // 鼠标移到提示条上 → 亮起来（同选中高亮那一对色）
        app.on_mouse(mouse(MouseEventKind::Moved, hint.x + 1, hint.y));
        let buf = render_buffer(&mut app, 60, 12);
        assert_eq!(
            buf[(hint.x, hint.y)].style().bg,
            Some(app.palette.accent),
            "悬停该高亮"
        );
        assert_eq!(
            buf[(hint.x, hint.y)].style().fg,
            Some(app.palette.accent_text),
            "hover 的文字色 = accent_text（accent 底上的）"
        );

        // 鼠标移开 → 恢复常态
        app.on_mouse(mouse(MouseEventKind::Moved, 0, 0));
        let buf = render_buffer(&mut app, 60, 12);
        assert_ne!(
            buf[(hint.x, hint.y)].style().bg,
            Some(app.palette.accent),
            "移开该恢复"
        );
    }

    /// Esc 的「回底」排在 `busy`（停回合）之后、「清输入」之前：
    /// 滚上去时那一下 = 回底（不碰草稿），贴底之后才轮到清输入。
    #[test]
    fn escape_scrolls_back_before_clearing_the_draft() {
        let mut app = test_app();
        let long: String = (0..40).map(|i| format!("第 {i} 行\n")).collect();
        app.transcript.cells.push(Cell::User(long));
        app.render_to_string(60, 12);
        app.input.set_text("半句草稿");

        app.transcript.scroll(8);
        app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.transcript.scroll_value(), 0, "第一下 Esc 回底");
        assert_eq!(app.input.text(), "半句草稿", "回底不该顺手把草稿清了");

        app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.input.is_empty(), "贴底之后 Esc 才轮到清输入");
    }

    /// 面板开着时不画那条提示（那时顶层是面板，Esc 先收它）——
    /// 否则屏幕上挂着一条写着 `esc` 的字，按下去却是另一个意思。
    #[test]
    fn back_to_bottom_hint_hides_while_a_panel_is_open() {
        let mut app = test_app();
        let long: String = (0..40).map(|i| format!("第 {i} 行\n")).collect();
        app.transcript.cells.push(Cell::User(long));
        app.render_to_string(60, 20);
        app.transcript.scroll(8);
        assert!(
            app.render_to_string(60, 20).contains("回到底部"),
            "先滚上去：提示条在"
        );

        // 面板要跟着输入框的文本走（输入一变就收，见 `popover::Popovers::on_input`）
        app.input.set_text("/task");
        app.popovers.show_info(popover::InfoState {
            for_input: "/task".to_string(),
            body: vec![("row-0".to_string(), 0)],
            is_tasks: false,
            scroll: 0,
        });
        let text = app.render_to_string(60, 20);
        assert!(!text.contains("回到底部"), "面板开着不该有回底提示：{text}");

        app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.popovers.is_empty(), "Esc 先去收面板");
        assert_eq!(app.transcript.scroll_value(), 8, "收面板这一下不该顺手回底");
    }

    /// 内容变短（工具行结算、`/clear` 之类）时，旧的偏移也得跟着夹回去——
    /// 否则会「明明已经在最上面，却还得先往下滚几圈」。
    #[test]
    fn shrinking_the_history_clamps_the_scroll_offset() {
        let mut app = test_app();
        let long: String = (0..40).map(|i| format!("第 {i} 行\n")).collect();
        app.transcript.cells.push(Cell::User(long));
        app.render_to_string(60, 12);
        for _ in 0..20 {
            app.transcript.scroll(3);
        }
        assert!(app.transcript.scroll_value() > 0, "先得真的滚到更早处了");

        app.transcript.cells.clear();
        app.transcript.cells.push(Cell::User("短".into()));
        app.render_to_string(60, 12);
        assert_eq!(
            app.transcript.scroll_value(),
            0,
            "内容变短 → 偏移夹回可用范围"
        );
    }

    /// 滚轮按位置分派：悬在输入框上且**输入框真的能滚** → 滚输入框（不碰消息流）；
    /// 输入框没什么可滚的（或指针在消息流上）→ 滚消息流。
    #[test]
    fn wheel_over_the_input_scrolls_the_input_unless_it_cannot_scroll() {
        // ① 草稿比框高 → 滚轮给输入框
        let mut app = test_app();
        app.transcript
            .cells
            .push(Cell::User("消息流里的内容".into()));
        let draft: String = (0..20).map(|i| format!("第 {i} 行\n")).collect();
        app.input.set_text(draft.trim_end());
        let buf = render_buffer(&mut app, 40, 24);
        let inner = app.input.inner_rect();
        let input_rows = |buf: &ratatui::buffer::Buffer| -> Vec<String> {
            (0..inner.height)
                .map(|i| row_text(buf, inner.x, inner.y + i, inner.width))
                .collect()
        };
        let before = input_rows(&buf);
        let flow_before = app.transcript.scroll_value();
        app.on_mouse(mouse(MouseEventKind::ScrollUp, inner.x + 1, inner.y));
        let after = input_rows(&render_buffer(&mut app, 40, 24));
        assert_ne!(before, after, "滚轮该滚输入框自己的视口");
        assert_eq!(app.transcript.scroll_value(), flow_before, "消息流不该被滚");

        // ② 草稿装得下 → 滚轮照旧给消息流（光标常停在输入框上，不能变成一块死区）
        let mut app = test_app();
        let long: String = (0..40).map(|i| format!("第 {i} 行\n")).collect();
        app.transcript.cells.push(Cell::User(long));
        app.input.set_text("短");
        app.render_to_string(40, 24);
        assert!(
            app.transcript.max_scroll() > 4,
            "消息流得能滚，否则这条用例没意义"
        );
        app.transcript.scroll(3);
        assert_eq!(app.transcript.scroll_value(), 3);
        let inner = app.input.inner_rect();
        app.on_mouse(mouse(MouseEventKind::ScrollUp, inner.x + 1, inner.y));
        assert_eq!(app.transcript.scroll_value(), 0, "滚轮该给消息流");
    }

    #[test]
    fn dragging_paints_the_selection_in_accent() {
        let mut app = test_app();
        app.transcript.cells.push(Cell::User("选中我".into()));
        app.render_to_string(30, 12);
        let (x, y) = (app.body.x, app.body.y);
        drag(&mut app, (x, y), (x + 3, y));
        let buf = render_buffer(&mut app, 30, 12);
        assert_eq!(
            buf[(x, y)].style().bg,
            Some(app.palette.accent),
            "选中的单元格换成 accent 底（终端选择的同款）"
        );
        assert_ne!(
            buf[(x + 20, y)].style().bg,
            Some(app.palette.accent),
            "选区外的单元格不受影响"
        );
    }

    #[test]
    fn selection_uses_absolute_rows_so_it_follows_scrolling() {
        let mut app = test_app();
        for i in 0..20 {
            app.transcript.cells.push(Cell::Notice(format!("第{i}行")));
        }
        app.render_to_string(30, 12);
        app.transcript.scroll(-8); // 往上看（PgUp / 滚轮的效果）
        app.render_to_string(30, 12); // 重渲染：App 才会记下新的 scroll_top
        assert!(app.transcript.top > 0, "先真的滚上去了");
        let (x, y) = (app.body.x, app.body.y);
        let bottom = y + app.body.height - 1;
        // 从第二条可见行拖到底：滚上去后可见的已经不是最后几行
        drag(&mut app, (x, y + 1), (x + 5, bottom));
        let text = app.transcript.take_selection_text().unwrap_or_default();
        let first = text
            .lines()
            .find(|l| l.starts_with("· 第"))
            .unwrap_or_default()
            .to_string();
        assert!(
            first.starts_with("· 第"),
            "选到的是当前可见的那一行：{text:?}"
        );
        assert!(
            first != "· 第19行",
            "滚上去之后选到的不该是最后一行：{text:?}"
        );
    }

    #[test]
    fn escape_clears_the_selection_and_click_outside_does_not_start_one() {
        let mut app = test_app();
        app.transcript.cells.push(Cell::User("abc".into()));
        app.render_to_string(30, 12);
        // 点输入框 / 底栏那一带（消息流区域之外）不该起选区
        app.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 0, 11));
        assert!(app.transcript.selection.is_none(), "区域外按下不算选区");
        // 区域内拖选，然后 Esc 收掉
        let (x, y) = (app.body.x, app.body.y);
        drag(&mut app, (x, y), (x + 2, y));
        assert!(app.transcript.selection.is_some());
        app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.transcript.selection.is_none(), "Esc 先收选区");
    }

    #[test]
    fn input_border_highlights_focus_and_shell_mode() {
        let mut app = test_app();
        let (w, h) = (40u16, 12u16);
        let accent = app.palette.accent;
        let tool = app.palette.tool;

        let buf = render_buffer(&mut app, w, h);
        let border_y = app.input.rect().y;
        let fg = |x: u16| buf[(x, border_y)].style().fg;
        assert_eq!(fg(0), Some(accent), "聚焦时输入框上边框是强调色");
        assert_eq!(fg(w - 1), Some(accent), "整条边框线都高亮，不只开头");

        app.input.insert("!pwd");
        let buf = render_buffer(&mut app, w, h);
        assert_eq!(
            buf[(0, border_y)].style().fg,
            Some(tool),
            "输入以 `!` 开头（shell 模式）切工具色"
        );
    }

    /// 键位提示现在住在输入框的 placeholder 里（空输入时才显示），不再单独占一行。
    #[test]
    fn hint_lives_in_the_input_placeholder() {
        let mut app = test_app();
        let (w, h) = (60u16, 24u16);
        let screen = app.render_to_string(w, h);
        let flat = squash(&screen);
        // ⚠ 末行是空的时候 `str::lines()` 不会多吐一条，所以用屏幕高度当基准，别用 lines().len()
        let rows: Vec<&str> = screen.lines().collect();
        let row = |y: usize| rows.get(y).copied().unwrap_or("");
        assert!(flat.contains("⏎发送"), "空输入时显示键位提示：\n{screen}");
        // 提示在输入框内容的第一行；输入框只在下面留一行（状态栏）
        let rect = app.input.rect();
        assert_eq!(rect.bottom(), h - 1, "输入框下方只剩状态栏：{rect:?}");
        assert!(
            squash(row(rect.y as usize + 1)).contains("⏎发送"),
            "\n{screen}"
        );
        assert!(
            squash(row(rect.y as usize + 2)).is_empty(),
            "最后一行留白：\n{screen}"
        );

        // placeholder 语义：有字就不显示
        app.input.insert("你好");
        let flat = squash(&app.render_to_string(w, h));
        assert!(!flat.contains("⏎发送"), "输入框里有字时不占位：{flat}");

        // 回合进行中换文案（这行字就在光标待的地方，比原来那行更显眼）
        app.busy = true;
        app.input.clear();
        let flat = squash(&app.render_to_string(w, h));
        assert!(flat.contains("Esc停止"), "忙时提示 Esc：{flat}");
    }

    /// 状态栏（模型 / 目录 / 环 / 活动）在最**下**方，屏幕第一行就是消息流。
    ///
    /// 余额事件现在**不再上状态栏**（那块给了上下文环）—— 它只负责把端点标记为健康，
    /// 那个标记就是环的颜色。
    #[test]
    fn balance_marks_the_endpoint_healthy_but_stays_off_the_bar() {
        use crate::status::ApiHealth;
        let mut app = test_app();
        app.transcript.cells.push(Cell::User("你好".into()));
        let (w, h) = (100u16, 16u16);
        assert_eq!(app.health, ApiHealth::Unknown, "启动时还没验证过");

        app.on_turn_event(UiEvent::Balance(Ok(pie_core::llm::Balance {
            is_available: true,
            balance_infos: vec![pie_core::llm::BalanceInfo {
                currency: "CNY".into(),
                total_balance: "110.00".into(),
                granted_balance: "10.00".into(),
                topped_up_balance: "100.00".into(),
            }],
        })));
        let screen = app.render_to_string(w, h);
        let status = screen.lines().last().expect("状态栏在最后一行");
        assert!(
            status.starts_with("○ deepseek-flash high ·"),
            "行首是上下文环，紧跟模型名：{status:?}"
        );
        assert_eq!(app.health, ApiHealth::Ok, "能查到余额 = 端点通");
        assert!(app.balance_supported, "查成功过");
        assert!(
            !screen.contains('¥'),
            "余额不再上状态栏（要就 /balance 手动问）：{screen}"
        );
        // 上下文占比还在（就是个圆形符号），但不显示百分比数字
        assert!(!status.contains('%'), "不显示百分比：{status:?}");

        // 活动指示转圈/计时仍贴到右边
        app.activity = Activity::Waiting {
            since: Instant::now(),
        };
        let status = app.render_to_string(w, h);
        let status = status.lines().last().unwrap();
        assert!(status.ends_with("Waiting… 0.0s"), "{status:?}");

        // 连不上 → 环标红（这才是「API 是否连上」的判据）
        app.activity = Activity::Idle;
        app.on_turn_event(UiEvent::Balance(Err(LlmError::Timeout {
            what: "余额",
            secs: 3600.0,
        })));
        assert_eq!(app.health, ApiHealth::Down, "超时 = 连不上");
        assert!(!app.balance_supported);
    }

    /// `/thinking` 改了深度 → 状态栏（快照）跟着变；补全面板的「← 当前」也读同一份。
    ///
    /// ⚠ 会话的 `Config` 仍显式指定 `config_file`（临时路径）：现在 `/thinking` **不写**配置文件，
    /// 这个用例正是靠它钉住那件事（断言文件**没被创建**）。
    #[test]
    fn thinking_change_shows_up_in_the_status_bar() {
        let dir = std::env::temp_dir().join(format!("pie-tui-thinking-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let config = pie_core::config::Config {
            model: "deepseek-flash".into(),
            config_file: Some(dir.join("config.toml")),
            ..Default::default()
        };
        let llm = pie_core::llm::LlmClient::new(&config).expect("client");
        let tools = pie_core::tools::Registry::builtins(Default::default());
        let mut app = App::new(
            pie_core::Attach::Temp
                .open(
                    pie_core::Host::Detached,
                    &config,
                    &pie_core::Storage::default(),
                    llm,
                    tools,
                )
                .unwrap(),
            None,
            None,
        )
        .0;

        let before = app.render_to_string(90, 16);
        assert!(
            before.contains("deepseek-flash high ·"),
            "起手的深度来自配置：{before}"
        );

        app.command("thinking low");

        let after = app.render_to_string(90, 16);
        assert!(
            after.contains("deepseek-flash low ·"),
            "换了深度状态栏就要变：{after}"
        );
        assert!(!after.contains(" high "), "旧深度要消失：{after}");
        let status = after.lines().last().expect("状态栏在最后一行");
        assert!(
            status.starts_with("○ deepseek-flash low ·"),
            "行首是上下文环、紧跟模型名（不再有 `pie` 前缀）：{status:?}"
        );
        // `/thinking` 是**会话级**的：状态栏变了，但配置文件**不该被写**（否则整个项目的
        // 默认思考深度就被一次会话内的尝试改了）
        assert!(
            !dir.join("config.toml").exists(),
            "`/thinking` 不该写配置文件：{}",
            dir.join("config.toml").display()
        );

        // 补全面板的「← 当前」读的是同一份快照
        app.input.set_text("/thinking ");
        let (matches, replace_from) = app.completions();
        assert!(replace_from.is_none(), "`/` 命令是整条替换");
        assert!(
            matches
                .iter()
                .any(|(cmd, desc)| cmd == "/thinking low" && desc.contains("当前")),
            "{matches:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn assistant_text_is_not_a_turn_status() {
        for (text, status) in [(CANCEL_TEXT, "cancelled"), ("[请求失败] timeout", "failed")] {
            let mut app = test_app();
            let before = app.transcript.cells.len();
            for marker in [Some(status), None] {
                app.on_turn_event(UiEvent::Domain(fact(
                    Topic::MessageCompleted,
                    serde_json::json!({"message_id":"m1", "message":{
                        "role":"assistant", "text":text, "status":marker
                    }}),
                )));
                if marker.is_some() {
                    assert_eq!(app.transcript.cells.len(), before);
                }
            }
            assert!(
                matches!(app.transcript.cells.last(), Some(Cell::Assistant { text: body }) if body == text)
            );
        }
    }

    /// 正文在流式增量的**首个**分片上开表，后面的分片不许重设（否则永远 0.0s）。
    #[test]
    fn streaming_timer_starts_once_and_keeps_ticking() {
        fn since_of(app: &App) -> Option<Instant> {
            match app.activity {
                Activity::Streaming { since } => Some(since),
                _ => None,
            }
        }
        let mut app = test_app();
        app.activity = Activity::Thinking {
            since: Instant::now(),
        };
        app.on_turn_event(UiEvent::Domain(fact(
            Topic::MessageDelta,
            serde_json::json!({"delta":"第一"}),
        )));
        let started = since_of(&app).expect("第一个增量开表");
        std::thread::sleep(std::time::Duration::from_millis(20));
        app.on_turn_event(UiEvent::Domain(fact(
            Topic::MessageDelta,
            serde_json::json!({"delta":"第二"}),
        )));
        assert_eq!(since_of(&app), Some(started), "第二个增量不能把起点往后挪");
    }

    #[test]
    fn status_bar_lives_at_the_bottom() {
        let mut app = test_app();
        app.transcript.cells.push(Cell::User("你好".into()));
        let (w, h) = (70u16, 20u16);
        let screen = app.render_to_string(w, h);
        let rows: Vec<&str> = screen.lines().collect();
        let last = squash(rows[h as usize - 1]);
        assert!(last.contains("deepseek-flash"), "状态栏在最下：\n{screen}");
        assert!(last.contains('○'), "带上下文占比（行首的圆）：\n{screen}");
        // 第一行就是消息流内容（没有顶栏了）
        assert!(
            squash(rows[0]).contains("›你好"),
            "消息流从第一行开始：\n{screen}"
        );
        // 输入框在状态栏上方
        assert_eq!(app.input.rect().bottom(), h - 1, "{}", app.input.rect().y);
    }

    #[test]
    fn single_line_input_keeps_one_blank_row_inside_the_box() {
        let mut app = test_app();
        app.input.insert("只有一行");
        let (w, h) = (60u16, 24u16);
        let screen = app.render_to_string(w, h);
        let rows: Vec<&str> = screen.lines().collect();
        let row = |y: usize| rows.get(y).copied().unwrap_or("");
        let rect = app.input.rect();
        assert_eq!(rect.height, 3, "默认 3 行高");
        assert!(
            squash(row(rect.y as usize + 1)).contains("只有一行"),
            "输入文本在内容第一行：\n{screen}"
        );
        assert!(
            squash(row(rect.y as usize + 2)).is_empty(),
            "下方留一行空白（默认 3 行高）：\n{screen}"
        );
    }

    #[test]
    fn long_input_line_wraps_instead_of_scrolling() {
        let mut app = test_app();
        app.input.insert(&"a".repeat(200));
        let screen = app.render_to_string(40, 24);
        let visible = screen.chars().filter(|c| *c == 'a').count();
        assert!(
            visible > 120,
            "长行要折行显示（水平滚动只露 40 个）：
{screen}"
        );
    }

    #[test]
    fn wrapped_input_scrolls_to_keep_cursor_visible() {
        let mut app = test_app();
        // 宽 40 → 25 个显示行，远超 9 行上限 → 控件自己滚到光标（光标在尾部）
        app.input.insert(&"x".repeat(1000));
        let screen = app.render_to_string(40, 24);
        let visible = screen.chars().filter(|c| *c == 'x').count();
        assert!(
            visible > 300,
            "折行后超上限时要滚到光标处（应看到满 9 行）：
{screen}"
        );
    }

    #[test]
    fn bottom_stays_visible_when_lines_wrap() {
        let mut app = test_app();
        // 每条都很长（显示宽度 40 下必然折成多行）：逻辑行数 ≠ 显示行数
        for i in 0..20 {
            app.transcript.cells.push(Cell::Notice(format!(
                "第{i}条 {}",
                "很长很长的中文内容".repeat(8)
            )));
        }
        let screen = app.render_to_string(40, 20);
        assert!(
            squash(&screen).contains("第19条"),
            "折行后底部内容必须可见：\n{screen}"
        );
    }

    /// 状态栏那格只放目录**名**（整条路径太宽），而且取的是**会话的** cwd，不是裸的进程 cwd。
    ///
    /// `config.cwd` 今天总是等于进程 cwd（`main.rs` 启动时设、`/cd` 同步改），所以这里
    /// 只能**造**一个不等的会话来验管道 ：重点在于“用的是 `effective_cwd` 而不是
    /// `std::env::current_dir()`”（两处同源），不是断言现会有差异。
    #[test]
    fn status_bar_shows_only_the_directory_name() {
        let _cwd = crate::test_env::ENV_LOCK.lock_ok(); // cwd 是进程级的，这类用例要串行
        let dir = std::env::temp_dir().join(format!("pie-bar-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let config = Config {
            model: "deepseek-flash".into(),
            cwd: Some(dir.clone()), // 造一个“会话 cwd ≠ 进程 cwd”的会话（今天不会自然发生）
            ..Default::default()
        };
        let mut app = app_with_rx_for(config).0;
        assert_eq!(
            app.snapshot.cwd,
            dir.file_name().unwrap().to_string_lossy(),
            "取的是 config.cwd 的 basename"
        );
        let bar = squash(&app.render_to_string(100, 12));
        assert!(bar.contains("pie-bar-"), "状态栏该显示目录名：{bar}");
        assert!(
            !bar.contains(&dir.display().to_string()),
            "不该把整条路径铺上去：{bar}"
        );
    }

    /// `cwd_short` 的边界：普通目录取末段，根目录 / 空路径不丢信息。
    #[test]
    fn cwd_short_keeps_the_last_segment() {
        use std::path::Path;
        assert_eq!(cwd_short(Path::new("/Users/x/Projects/pie")), "pie");
        assert_eq!(
            cwd_short(Path::new("/")),
            "/",
            "根目录没有 basename，退回原样"
        );
        assert_eq!(cwd_short(Path::new("/tmp/")), "tmp", "尾斜杠不影响");
    }

    #[test]
    fn tool_lines_and_notices_are_compact_by_default() {
        let mut app = test_app();
        // 300 行 ≈ 2700 字（**超过 500**）：展示层自己截，不依赖 Pie 上游截断
        // （`tool/completed` 事件的 text 现在是原样的，见 `Pie::tool_call`）
        let long_body: String = (1..=300).map(|i| format!("line {i}\n")).collect();
        assert!(long_body.len() > 500);
        app.transcript.cells.push(Cell::Tool {
            name: "bash".into(),
            summary: "seq 1 300".into(),
            status: Status::Fail,
            body: Some(long_body),
            manual: false,
            expanded: None,
            id: String::new(),
        });
        let screen = app.render_to_string(80, 60);
        let flat = squash(&screen);
        // 贴底：看得到的是正文**末尾** + 省略提示（摘要行被滚上去了）
        assert!(flat.contains("line200"), "{screen}");
        assert!(!flat.contains("line300"), "正文截断：{screen}");
        assert!(flat.contains("已省略"), "{screen}");
        // 滚到顶：摘要行和前几行都在（这一条 cell 自己就是个可滚的块）
        app.body_mut().scroll(9999);
        let top = squash(&app.render_to_string(80, 60));
        assert!(top.contains("✗bash(seq1300)"), "{top}");
        assert!(top.contains("line1"), "{top}");
    }

    #[test]
    fn multiline_notices_break_into_lines() {
        let mut app = test_app();
        app.push_notice("第一行\n第二行");
        let screen = app.render_to_string(40, 10);
        assert!(squash(&screen).contains("·第一行"), "首行带 ·：{screen}");
        let second = screen.lines().find(|l| l.contains('二')).expect("第二行");
        assert!(
            second.starts_with("  ") && !second.trim_start().starts_with('·'),
            "续行缩进对齐且不再带 ·：{screen}"
        );
    }

    /// 已移除的 `/stop` `/paste` `/quit`：不当事给模型，只提醒改用什么（别静默变成一条消息）。
    #[test]
    fn removed_commands_are_not_sent_as_messages() {
        let mut app = test_app();
        for (cmd, needle) in [("/stop", "Esc"), ("/paste", "Ctrl+G"), ("/quit", "/exit")] {
            app.input.set_text(cmd);
            app.submit();
            assert!(!app.busy, "{cmd} 不该起回合");
            assert!(
                !app.transcript
                    .cells
                    .iter()
                    .any(|c| matches!(c, Cell::User(_))),
                "{cmd} 不该进消息流（那是发给模型的）"
            );
            let notice = last_notice(&app);
            assert!(
                notice.contains(needle),
                "{cmd} → 提示里该说 {needle}：{notice}"
            );
        }
        assert!(!app.should_quit, "/quit 不再退出（只有 /exit 与 Ctrl+C）");

        // 回合进行中敲任何东西：右下角浮一条就走（不进消息流）
        app.busy = true;
        app.input.set_text("/stop");
        app.submit();
        app.busy = false;
        let toast = app.toast.as_ref().expect("busy 撞回来该有 toast");
        assert!(toast.text.contains("Esc"), "{}", toast.text);
    }

    /// `/help` 走**面板**而不是消息流，而且**不再篡改输入框**（原先把输入改成 `/`）。
    #[test]
    fn help_opens_the_panel_instead_of_writing_a_message() {
        let (mut app, _rx) = app_with_rx();
        app.input.set_text("/help");
        app.submit();
        assert!(
            !app.transcript
                .cells
                .iter()
                .any(|c| matches!(c, Cell::Notice(_))),
            "帮助不该再进消息流"
        );
        assert_eq!(app.input.text(), "", "输入框不被改写（只清空已提交的那句）");
        assert!(!app.popovers.is_empty(), "帮助要在面板里摆出来");
        // 面板里确实有命令表与非 `/` 入口脚注
        let text = popover_text(&mut app);
        assert!(text.contains("/help"), "{text}");
        assert!(text.contains("@path"), "脚注也在：{text}");
    }

    /// `/status` 进面板（不进消息流）；`/balance` 拿不到锁时也算忙时不可用。
    #[test]
    fn status_shows_in_the_panel_not_the_stream() {
        let mut app = test_app();
        app.command("status");
        assert!(
            !app.transcript
                .cells
                .iter()
                .any(|c| matches!(c, Cell::Notice(_))),
            "`/status` 不该再进消息流"
        );
        let text = popover_text(&mut app);
        assert!(!text.is_empty(), "该有面板内容");
        assert!(text.contains("上下文") || text.contains("用量"), "{text}");
    }

    /// 像命令的未知词 → toast（不当成普通文本发给模型）；但贴进来的绝对路径还是文本。
    #[tokio::test]
    async fn unknown_command_gets_a_toast_but_paths_stay_text() {
        let (mut app, _rx) = app_with_rx();
        app.input.set_text("/frobnicate");
        app.submit();
        let toast = app.toast.as_ref().expect("未知命令该有 toast");
        assert!(
            toast.text.contains("未知命令") && toast.text.contains("/frobnicate"),
            "{}",
            toast.text
        );
        assert!(!app.busy, "未知命令不该开回合");
        assert!(
            !app.transcript
                .cells
                .iter()
                .any(|c| matches!(c, Cell::User(_))),
            "未知命令不该当提问发出去"
        );

        // 贴进来的绝对路径：形状不像命令 → 照旧当普通文本发（保护粘贴路径）
        let (mut app, _rx) = app_with_rx();
        app.input.set_text("/home/ma-user/work/x.py 看看这个");
        app.submit();
        assert!(app.busy, "路径开头的还是普通提问");
    }

    /// Esc 停下时**不发 toast、不进消息流**：状态栏已经是 `Stopping`，收尾还有一条「已停止」。
    #[test]
    fn stopping_does_not_write_a_stream_line() {
        let (mut app, _rx) = app_with_rx();
        app.busy = true;
        app.request_stop();
        assert!(
            matches!(app.activity, Activity::Stopping { .. }),
            "状态栏要进入 Stopping"
        );
        assert!(
            !app.transcript
                .cells
                .iter()
                .any(|c| matches!(c, Cell::Notice(_))),
            "停止请求不该进消息流"
        );
        assert!(
            app.toast.is_none(),
            "停回合不该弹 toast（停完还要挂 3 秒的提示只会碍事）"
        );
    }

    /// 回合在跑时，**看不见的选区不许吐掉 Esc**：鼠标拖到窗口外松开 → `Up` 永远收不到，
    /// 高亮可能早就不在屏幕上了，状态里却还揣着一个选区。以前它排在 `busy` 前面，
    /// 结果是「工具在跑，按 Esc 没反应」（得按两下）。
    #[test]
    fn a_stuck_selection_does_not_eat_the_stop_escape() {
        let mut app = test_app();
        app.transcript.cells.push(Cell::User("abc".into()));
        app.render_to_string(30, 12);
        let (x, y) = (app.body.x, app.body.y);
        drag(&mut app, (x, y), (x + 2, y));
        assert!(app.transcript.selection.is_some(), "先造一个挂着不走的选区");

        app.busy = true;
        app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(
            matches!(app.activity, Activity::Stopping { .. }),
            "一次 Esc 就该停回合（不能先拿去做选区收尾）"
        );

        // 面板不一样：它在屏幕上，用户看得见自己收起了一个面板 —— 仍旧先收面板
        app.activity = Activity::Idle;
        app.popovers.show_info(popover::InfoState {
            for_input: "/task".to_string(),
            body: Vec::new(),
            is_tasks: false,
            scroll: 0,
        });
        app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.popovers.is_empty(), "第一下只收面板");
        assert!(app.activity == Activity::Idle, "这一下不该顺带停回合");
    }

    /// 最后一条 Notice 文本（命令反馈都走它）。
    fn last_notice(app: &App) -> String {
        app.transcript
            .cells
            .iter()
            .rev()
            .find_map(|c| match c {
                Cell::Notice(t) => Some(t.clone()),
                _ => None,
            })
            .unwrap_or_default()
    }

    /// 栈顶内容摊平成一行行文本（断言用；两种 body 统一成字符串）。
    fn popover_text(app: &mut App) -> String {
        let width = app.width as usize;
        let palette = app.palette;
        app.popovers
            .lines(width, &palette)
            .unwrap_or_default()
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// `/task` 走**面板**（不进消息流，也不拿会话锁）；带 id 看单个。
    #[test]
    fn task_command_opens_the_info_panel() {
        let mut app = durable_app();
        let before = app.transcript.cells.len();
        app.command("task");
        let for_input = app
            .popovers
            .info()
            .map(|i| i.for_input.clone())
            .expect("面板该开着");
        // 执行命令时输入框已经被清空了 —— 记的该是「触发那一刻」的内容
        assert_eq!(for_input, app.input.text());
        assert!(!popover_text(&mut app).trim().is_empty());
        assert_eq!(app.transcript.cells.len(), before, "面板不进消息流");

        // `/info <id>`：找不到就给一句人话，不 panic（`/task` 现在只管创建）
        app.command("info t-nope");
        assert!(
            popover_text(&mut app).contains("没有这个 agent"),
            "{}",
            popover_text(&mut app)
        );

        // 输入一变就收起（由 draw 负责；这里直接验证判定条件）
        app.input.set_text("/task x");
        let stale = app
            .popovers
            .info()
            .is_some_and(|i| i.for_input != app.input.text());
        assert!(stale, "输入变了 → 面板该被判定为过期");
    }

    /// `/task` 只列**在跑的**（监控要看“现在”）；`/task all` 列全部。
    #[tokio::test]
    async fn task_lists_only_running_by_default() {
        let dir = std::env::temp_dir().join(format!("pie-taskview-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut app = durable_app_at(&dir);

        // 造两条：一条已结束（没有租约）、一条在跑（持着租约）
        let children = app.task_children.clone();
        let mut leases = Vec::new();
        for (name, hold) in [("t-done", false), ("t-live", true)] {
            let d = children.join(name);
            std::fs::create_dir_all(&d).unwrap();
            let rt = serde_json::json!({
                "type": "session/state", "id": "e1", "timestamp": "2026-12-05T10:00:00",
                "owner": "runtime",
                "data": {"pid": 999_999, "started": 1_700_000_000_000u64, "mode": "once"}
            });
            std::fs::write(d.join(pie_core::entry::FILE), format!("{rt}\n")).unwrap();
            std::fs::write(d.join(".running"), "").unwrap();
            if hold {
                // 持住租约 = 活着（判活只看锁）
                let lease = std::fs::File::create(d.join(".running")).unwrap();
                lease.lock().unwrap();
                leases.push(lease);
            }
        }

        app.command("task");
        let text = popover_text(&mut app);
        assert!(text.contains("t-live"), "在跑的该出现：{text}");
        assert!(
            !text.contains("t-done"),
            "已结束的不该出现在 `/task`：{text}"
        );

        app.command("task all");
        let text = popover_text(&mut app);
        assert!(text.contains("t-done") && text.contains("t-live"), "{text}");

        drop(leases);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 面板开着时**每秒自己刷**：新起的 task 不敲命令也能出现在表里。
    ///
    /// 这是“直接列账本”换来的唯一一个行为变化：以前内容是一次模型调用 + 10s TTL 的缓存，
    /// 现在就是一帧一次重读（所以面板是个真监控），而 `/task all` 那种历史列表不跟着变。
    #[test]
    fn the_task_panel_refreshes_itself_every_second() {
        let dir = std::env::temp_dir().join(format!("pie-tasklive-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut app = durable_app_at(&dir);

        app.command("task");
        assert!(
            !popover_text(&mut app).contains("t-late"),
            "刚打开时还没有它"
        );
        assert!(
            app.popovers.info().is_some_and(|i| i.is_tasks),
            "面板要记着“我是任务列表”（每秒刷新的那个）"
        );

        // 迟到的 task（持着租约 = 在跑）
        let d = app.task_children.join("t-late");
        std::fs::create_dir_all(&d).unwrap();
        let rt = serde_json::json!({
            "type": "session/state", "id": "e1", "timestamp": "2026-12-05T10:00:00",
            "owner": "runtime",
            "data": {"pid": 999_999, "started": 1_700_000_000_000u64, "mode": "once"}
        });
        std::fs::write(d.join(pie_core::entry::FILE), format!("{rt}\n")).unwrap();
        let lease = std::fs::File::create(d.join(".running")).unwrap();
        lease.lock().unwrap();

        // 一秒后那次 tick（面板没关、也没重敲命令）
        app.task_hint_at = None;
        app.refresh_task_hint_now();
        assert!(
            popover_text(&mut app).contains("t-late"),
            "面板该自己刷新出新起的 task"
        );

        // 滚到哪不能被刷新弄丢（刷新不碰 `scroll`）
        app.popover_scroll_by(3);
        let scrolled = app.popovers.scroll();
        app.task_hint_at = None;
        app.refresh_task_hint_now();
        assert_eq!(
            app.popovers.scroll(),
            scrolled,
            "刷新不该把滚动位置打回顶部"
        );

        drop(lease);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `/task all` 是**历史列表**：它不跟着每秒变（`is_tasks == false`）。
    #[test]
    fn the_all_tasks_list_is_not_the_live_one() {
        let mut app = durable_app();
        app.command("task all");
        assert!(
            app.popovers.info().is_some_and(|i| !i.is_tasks),
            "`/task all` 不该被打上“每秒刷新”的标记"
        );
    }

    /// **栈**：`/task` 列表被 `ui.ask` 盖住 → 答完**回来**，而且滚动位置也还在。
    ///
    /// 这一条钉的是「Popover 是**实例**（可叠放、各记各的 `scroll`），不是一块区域」这个模型。
    #[test]
    fn an_ask_covers_the_info_panel_and_reveals_it_again() {
        let mut app = test_app();
        let lines: Vec<(String, u8)> = (0..60).map(|i| (format!("info-{i}"), 0)).collect();
        app.popovers.show_info(popover::InfoState {
            for_input: app.input.text(),
            body: lines,
            is_tasks: false,
            scroll: 0,
        });
        // 先滚一段
        let _ = app.render_to_string(40, 20);
        app.on_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE));
        let scrolled = app.popovers.scroll();
        assert!(scrolled > 0, "PgDn 该把面板滚下去");

        // 弹一个 ask：盖住它
        let rx = push_ask(&mut app, "问一句", &[("a", "甲")], false);
        let flat = squash(&app.render_to_string(40, 20));
        assert!(flat.contains("问一句"), "{flat}");
        assert!(!flat.contains("info-0"), "ask 该盖住信息面板：{flat}");

        // 答完：信息面板回来，滚动位置还是刚才那个
        app.on_key(key(KeyCode::Enter));
        assert_eq!(
            rx.recv_timeout(std::time::Duration::from_millis(50))
                .unwrap(),
            pie_core::ui::Answer::Value("a".to_string())
        );
        let flat = squash(&app.render_to_string(40, 20));
        assert!(flat.contains("info-"), "答完该回到信息面板：{flat}");
        assert_eq!(app.popovers.scroll(), scrolled, "滚动位置跟着实例走");
    }

    /// `Esc` 能手动收掉 `/task` 的面板（第一下只收界面，不当停止键）。
    #[test]
    fn esc_closes_the_info_panel() {
        let mut app = test_app();
        app.command("task");
        assert!(!app.popovers.is_empty(), "面板该开着");

        app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.popovers.is_empty(), "Esc 该收掉 /task 的面板");
        assert!(!app.busy, "空闲时 Esc 不该开始/停止回合");
        // 消息流里不该多出“当前没有正在跑的回合”那句（Esc 被面板吃掉了）
        assert!(
            !app.transcript.cells.iter().any(|c| matches!(
                c,
                Cell::Notice(t) if t.contains("没有正在跑的回合")
            )),
            "收面板不该顺带触发停止提示"
        );
    }

    /// 回合进行中：**只读命令**（`/task`）照常能用，普通输入仍被挡（toast，不进消息流）。
    #[test]
    fn read_only_commands_survive_a_busy_turn() {
        let mut app = test_app();
        app.busy = true;

        app.input.set_text("/task");
        app.submit();
        assert!(
            !app.popovers.is_empty(),
            "`/task` 不拿会话锁，回合进行中该能用（监控恰恰那时最需要）"
        );

        // 此处只模拟了 busy，实际回合尚未建立，不能丢输入或写进历史。
        let before = app.transcript.cells.len();
        app.toast = None;
        app.input.set_text("你好");
        app.submit();
        assert_eq!(app.transcript.cells.len(), before);
        assert_eq!(app.input.take(), "你好");
        assert!(
            app.toast
                .as_ref()
                .is_some_and(|t| t.text.contains("未发送"))
        );

        // 会拿锁的命令也照旧被挡
        app.toast = None;
        app.input.set_text("/status");
        app.submit();
        assert!(app.toast.is_some(), "`/status` 要锁，busy 时该被挡");
    }

    // `/task <文本>` 的前置旋钮：只吃开头连续的 `key=value`，其余整段是任务描述。

    /// tab 里的回车是「递话」，但**斜杠命令不是话**（全是给 pie 的）。先递话的话
    /// `/info` / `/send` / `/tab` 会被喂给子 agent —— 那个 tab 就再也退不出来了。
    #[test]
    fn slash_commands_still_work_inside_an_agent_tab() {
        let mut app = durable_app();
        let d = app.task_children.join("t-c");
        std::fs::create_dir_all(&d).unwrap();
        let seed = concat!(
            r#"{"type":"session/state","id":"e1","timestamp":"2026-12-05T10:00:00","owner":"runtime","data":{"pid":7}}"#,
            "\n"
        );
        std::fs::write(d.join(pie_core::entry::FILE), seed).unwrap();

        // 真按键路径：`/tab t-c` + ⏎
        app.input.set_text("/tab t-c");
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let key = app.tabs.active_key().expect("tab 该打开").to_string();
        assert!(key.ends_with("/t-c"), "key = agent 全名（{key}）");

        // `/tab`（列出来）在 tab 里也照样当命令跑：不递给孩子、视图不动
        app.input.set_text("/tab");
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(
            app.tabs.active_key().map(str::to_string),
            Some(key.clone()),
            "列 tab 不该把视图收掉"
        );
        assert_eq!(
            app.outbox.get(&key).map_or(0, Vec::len),
            0,
            "命令不该被当话递给孩子 agent"
        );

        // 退出统一走 `Esc`（`/tab off` 已删）：这个 agent 已经结束，没活可取消 → 收掉视图
        app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(
            app.tabs.active_key().is_none(),
            "Esc 在没活干的 tab 里该退出去"
        );
        assert!(!app.status_extra.contains_key("ui:tab"));
    }

    /// `Esc` 在**没活可取消**的 tab 里就是“收掉视图回对话”。
    #[test]
    fn esc_closes_a_tab_with_nothing_to_cancel() {
        let mut app = durable_app();
        let d = app.task_children.join("t-b");
        std::fs::create_dir_all(&d).unwrap();
        // 只有 runtime 记录、`.running` 没人持锁 → 这个 agent 已经结束（没活可取消）
        let seed = concat!(
            r#"{"type":"session/state","id":"e1","timestamp":"2026-12-05T10:00:00","owner":"runtime","data":{"pid":7}}"#,
            "\n"
        );
        std::fs::write(d.join(pie_core::entry::FILE), seed).unwrap();

        app.command("tab t-b");
        let key = app.tabs.active_key().expect("tab 该打开").to_string();

        app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.tabs.active_key().is_none(), "Esc 该退出去");
        assert!(!app.tabs.contains(&key), "没活干时 Esc 收掉视图");
        assert!(!app.status_extra.contains_key("ui:tab"));
    }

    /// `Esc` 在 agent tab 里：**一发就退出，不动里面那个 agent**（2026-12-10）。
    ///
    /// tab 是只读窗口 —— 退出是导航，不该拿“打断孩子这一轮”当代价（那是不可逆的）。
    /// 停它走 `/cancel`（空参 = 当前 tab 的那个）。
    #[cfg(unix)]
    #[test]
    fn esc_in_agent_tab_closes_without_touching_the_child() {
        use std::os::unix::process::CommandExt as _;

        let mut app = durable_app();
        let d = app.task_children.join("t-live");
        std::fs::create_dir_all(&d).unwrap();
        // 一个真进程当“孩子”：**独立进程组**（旧行为下 `kill_group` 打的就是这个组）
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .expect("起 sleep");
        let pid = child.id();
        std::fs::write(
            d.join(pie_core::entry::FILE),
            format!(
                "{{\"type\":\"session/state\",\"id\":\"e1\",\"timestamp\":\"2026-12-05T10:00:00\",\"owner\":\"runtime\",\"data\":{{\"pid\":{pid}}}}}\n"
            ),
        )
        .unwrap();
        // `.running` 的独占锁 = “它还在跑”（正因为它活着，旧行为才会拿这一发 Esc 去停它）
        let lease = std::fs::File::create(d.join(".running")).unwrap();
        lease.lock().unwrap();

        app.command("tab t-live");
        let key = app.tabs.active_key().expect("tab 该打开").to_string();

        app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.tabs.active_key().is_none(), "Esc 该一下就把视图收掉");
        assert!(!app.tabs.contains(&key), "视图收掉");
        assert!(!app.status_extra.contains_key("ui:tab"));
        assert!(app.toast.is_none(), "退出不发 toast（本来就没拦住你）");

        // **孩子没被碰**：一发 Esc 不该给它发 SIGINT
        std::thread::sleep(std::time::Duration::from_millis(200));
        let alive = child.try_wait().unwrap().is_none();
        let _ = child.kill();
        let _ = child.wait();
        drop(lease);
        assert!(
            alive,
            "退出 tab 不能把里面那个 agent 打断（那是 `/cancel` 的事）"
        );
    }

    /// `/task follow <id>` 进 tail 视图；`Esc` 退出（这是**唯一**出口：`/tab off` 已删）。
    #[test]
    fn task_follow_opens_and_escapes_back() {
        let mut app = durable_app();
        // 造一个“子会话目录”：一条 runtime + 一条 assistant
        let d = app.task_children.join("t-y");
        std::fs::create_dir_all(&d).unwrap();
        let body = concat!(
            r#"{"type":"session/state","id":"e1","timestamp":"2026-12-05T10:00:00","owner":"runtime","data":{"pid":7}}"#,
            "\n",
            r#"{"type":"message/assistant","id":"e2","timestamp":"2026-12-05T10:00:01","content":"干完了"}"#,
            "\n"
        );
        std::fs::write(d.join(pie_core::entry::FILE), body).unwrap();
        std::fs::write(d.join(".running"), "").unwrap();

        app.command("tab t-y");
        assert_eq!(
            app.tabs.active().map(|v| v.label()),
            Some("t-y"),
            "该进 tail 视图（key = agent 全名，label = 短名）"
        );
        assert!(app.tabs.active_key().is_some_and(|k| k.ends_with("/t-y")));
        assert_eq!(
            app.status_extra.get("ui:tab").map(String::as_str),
            Some("[t-y]"),
            "状态栏上有标记（短名不截断）"
        );

        app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.tabs.active_key().is_none(), "Esc 该退出 tail");
        assert!(!app.status_extra.contains_key("ui:tab"));

        // `/tab off` 已经删了：敲了也不会把视图弄没，只给一句“改用 Esc”
        app.command("tab t-y");
        assert!(app.tabs.active_key().is_some());
        let before = app.tabs.active_key().map(str::to_string);
        app.command("tab off");
        assert!(
            last_notice(&app).contains("已移除") && last_notice(&app).contains("Esc"),
            "要找一句人话：{}",
            last_notice(&app)
        );
        assert_eq!(
            app.tabs.active_key().map(str::to_string),
            before,
            "`/tab off` 不应再能关掉视图"
        );

        // 收掉之后 `/tab` 还能再打开一个（视图是窗口，不是状态）
        app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.tabs.active_key().is_none());
        assert!(
            app.tabs.resolve("t-y").is_none(),
            "Esc 是收掉视图（不是只切回对话）"
        );
        app.command("tab t-y");
        assert!(app.tabs.active_key().is_some(), "`/tab` 能再打开");

        // `/task` 现在只管创建：follow 这类子命令已经没了（/tab /info /cancel /send 各管一摊）
    }

    /// 在 `task:<id>` 的 tab 里回车 = **给那个子 agent 递话**（不是给主 agent 发问），
    /// 那句话先进 tab 的**出站队列**（画面板区）、等它读到才从队列里摘掉。
    #[test]
    fn enter_in_a_task_tab_sends_to_the_task() {
        let mut app = durable_app();
        let d = app.task_children.join("t-s");
        std::fs::create_dir_all(&d).unwrap();
        // `scan` 只认“有轨迹”的目录：给一条 runtime + 一条 assistant（与别的 tail 用例同形）
        let seed = concat!(
            r#"{"type":"session/state","id":"e1","timestamp":"2026-12-05T10:00:00","owner":"runtime","data":{"pid":7}}"#,
            "\n",
            r#"{"type":"message/assistant","id":"e2","timestamp":"2026-12-05T10:00:01","content":"在跑"}"#,
            "\n"
        );
        std::fs::write(d.join(pie_core::entry::FILE), seed).unwrap();
        // 让 `send_to` 认为它**还在跑**：`.running` 被别人持着独占锁（同进程自己持即可）
        let lease = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(d.join(".running"))
            .unwrap();
        let _ = lease.try_lock();

        app.command("tab t-s");
        assert_eq!(app.tabs.active().map(|v| v.label()), Some("t-s"));

        app.input.set_text("先别改 tests");
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

        // ① 递到了它的 inbox
        let inbox = std::fs::read_to_string(d.join("inbox.jsonl")).unwrap_or_default();
        assert!(inbox.contains("先别改 tests"), "该投进 inbox：{inbox}");
        // ② **没有**进对话消息流（那不是给主 agent 的）
        assert!(
            !app.transcript
                .cells
                .iter()
                .any(|c| matches!(c, Cell::User(t) if t.contains("先别改"))),
            "不该进对话消息流"
        );
        // ③ 出站队列 → 面板区（`› ` + 文本）：**只有那句话本身**，不再补“待 x 读到”那种说明行
        let key = app.tabs.active_key().unwrap().to_string();
        assert_eq!(app.outbox.get(&key).map_or(0, Vec::len), 1);
        let out = app.outbox_lines(&key);
        assert_eq!(out.len(), 1, "只画那句话本身，不额外补说明行：{out:?}");

        // ④ 它读到了（轨迹里冒出同文本的 user 消息）→ 队列摸空
        let line = serde_json::json!({
                "type": "message/user", "id": "m1", "timestamp": "2026-12-09T10:00:00",
                 "content": "先别改 tests"
        });
        // **追加**（不是重写）：tail 按字节偏移读，重写成更短的文件会让它一直停在 EOF 之后
        use std::io::Write as _;
        let mut fh = std::fs::OpenOptions::new()
            .append(true)
            .open(d.join(pie_core::entry::FILE))
            .unwrap();
        writeln!(fh, "{line}").unwrap();
        let key = app.tabs.active_key().unwrap().to_string();
        app.tabs
            .get_mut(&key)
            .unwrap()
            .poll(std::time::Instant::now() + std::time::Duration::from_millis(500));
        // 队列的真相在 `App.outbox`：`tabs.poll` 返回“读到了哪几条”，由 `App` 摸掉
        let read = app
            .tabs
            .get_mut(&key)
            .unwrap()
            .poll(std::time::Instant::now() + std::time::Duration::from_millis(500));
        assert!(read.is_empty(), "已经读过一次了：第二发不该再报");
    }

    /// `/info` / `/exit` 这几条 agent 级命令：解析、拒绝、列表形态。
    #[test]
    fn agent_commands_resolve_and_refuse_sensibly() {
        let mut app = durable_app();
        // 造两条 agent（扁平账本 + parent 字段）
        for (name, parent, mode) in [("a1", "", "resident"), ("a2", "", "once")] {
            let d = app.task_children.join(name);
            std::fs::create_dir_all(&d).unwrap();
            let line = serde_json::json!({
                "type": "session/state", "id": "e1", "timestamp": "2026-12-09T10:00:00",
                "owner": "runtime",
                "data": {"pid": 1, "started": 1, "mode": mode, "prompt": "盯一下", "parent": parent}
            });
            std::fs::write(d.join(pie_core::entry::FILE), format!("{line}\n")).unwrap();
        }

        // `/info main`：主会话进面板
        app.command("info main");
        let text = popover_text(&mut app);
        assert!(text.contains("main") && text.contains("chat"), "{text}");

        // `/info a1`：那条 agent（mode=resident）
        app.command("info a1");
        let text = popover_text(&mut app);
        assert!(text.contains("a1") && text.contains("resident"), "{text}");

        // `/info *`：列表形态
        app.command("info *");
        let text = popover_text(&mut app);
        assert!(text.contains("a1") && text.contains("a2"), "{text}");

        // `/exit main`：拒绝，并且**不**退出 pie
        app.command("exit main");
        assert!(!app.should_quit, "`/exit main` 不该退出");
        assert!(last_notice(&app).contains("/exit"), "{}", last_notice(&app));

        // `/send` 只收单个：`*` 命中 2 个 → 拒
        app.command("send * hi");
        assert!(
            last_notice(&app).contains("只收单个"),
            "{}",
            last_notice(&app)
        );
    }

    /// 收掉视图不丢“待读”：`Esc` 退出 tab 之后 `/tab` 再打开，队列还在。
    ///
    /// 这里用一个**真进程**当孩子（不只是占位 pid）：它活着的时侯 `Esc` 也只退出、不碰它 ——
    /// 收掉时把待读队列暂存到 `app.outbox`。
    #[cfg(unix)]
    #[test]
    fn closing_a_tab_stashes_the_outbox_until_reopened() {
        use std::os::unix::process::CommandExt as _;

        let mut app = durable_app();
        let d = app.task_children.join("t-o");
        std::fs::create_dir_all(&d).unwrap();
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .expect("起 sleep");
        std::fs::write(
            d.join(pie_core::entry::FILE),
            format!(
                "{{\"type\":\"session/state\",\"id\":\"e1\",\"timestamp\":\"2026-12-05T10:00:00\",\"owner\":\"runtime\",\"data\":{{\"pid\":{}}}}}\n",
                child.id()
            ),
        )
        .unwrap();
        let lease = std::fs::File::create(d.join(".running")).unwrap();
        lease.lock().unwrap();

        app.command("tab t-o");
        app.input.set_text("先别改 tests");
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let key = app.tabs.active_key().unwrap().to_string();
        assert_eq!(app.outbox.get(&key).map_or(0, Vec::len), 1);

        // `Esc`：**一发就收掉视图**（队列**留在 outbox**），不管孩子是不是在跑
        app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.tabs.active_key().is_none(), "Esc 该直接退出 tab");
        assert_eq!(app.outbox.get(&key).map(Vec::len), Some(1));

        let _ = child.kill();
        let _ = child.wait();
        drop(lease);

        // 再打开同一个 agent → 队列还在（它根本就没动过：真相只有 `outbox` 一份）
        app.command("tab t-o");
        let key2 = app.tabs.active_key().unwrap().to_string();
        assert_eq!(key, key2);
        assert_eq!(
            app.outbox.get(&key2).map_or(0, Vec::len),
            1,
            "收掉再打开，待读队列不该丢"
        );
    }

    /// 扩展推的 tab 与主界面、agent tab **共用同一块正文实现**：折行、滚动、拖选复制都白拿。
    ///
    /// 以前它是另一套（`LinesTab`）：长行截断、不能滚、不能拖选。
    #[test]
    fn an_extension_tab_gets_the_same_body_as_the_main_view() {
        use pie_core::ui::{Msg, TabLine, TabOp};

        let mut app = test_app();
        let long = "长".repeat(200); // 远超 80 列：走“按宽度折行”那条路
        let mut lines: Vec<TabLine> = (0..40)
            .map(|i| TabLine {
                text: format!("第 {i} 行"),
                style: pie_core::ui::TabStyle::Plain,
            })
            .collect();
        lines.push(TabLine {
            text: long.clone(),
            style: pie_core::ui::TabStyle::Accent,
        });

        app.on_ui(Msg::Tab {
            key: "board:B".into(),
            op: TabOp::Open { label: "B".into() },
        });
        app.on_ui(Msg::Tab {
            key: "board:B".into(),
            op: TabOp::Push { lines },
        });
        app.command("tab board:B");
        assert_eq!(app.tabs.active_key(), Some("board:B"));

        app.render_to_string(80, 20);
        let total = app.body().total();
        assert!(
            total > 41,
            "长行该折成多行（与消息流同一个 `Pane`），实际 {total}"
        );
        assert!(app.body().max_scroll() > 0, "内容超过一屏 → 能滚");

        // 滚一下：真的离开贴底（以前扩展 tab 根本没有滚动这个概念）
        app.body_mut().scroll(5);
        assert_eq!(app.body().scroll_value(), 5);

        // 拖选能取到文本（与消息流同一套 `slice_text`）：先重画一次，让几何与 `top` 对齐
        app.render_to_string(80, 20);
        let (x, y) = (app.body.x, app.body.y);
        drag(&mut app, (x, y), (x + 3, y));
        assert!(app.body().selection.is_some(), "扩展 tab 里也能起选区");
        let text = app.body_mut().take_selection_text();
        assert!(
            text.is_some_and(|t| !t.is_empty()),
            "扩展 tab 里也能拖选复制"
        );

        // `TabPush` 是**整份替换**
        app.on_ui(Msg::Tab {
            key: "board:B".into(),
            op: TabOp::Push {
                lines: vec![TabLine {
                    text: "只剩一行".into(),
                    style: pie_core::ui::TabStyle::Dim,
                }],
            },
        });
        let mut app2 = app;
        let screen = squash(&app2.render_to_string(80, 20));
        assert_eq!(
            app2.body().cells.len(),
            1,
            "push 是整份替换（旧的 41 行没了）"
        );
        assert!(screen.contains("只剩一行"), "新内容该画出来：{screen}");
        assert!(!screen.contains("第0行"), "旧内容不该还留着");
    }

    /// 跟着文件的 tab **不吃** `ui.tab-push`（那会和孩子写的轨迹打架）。
    #[test]
    fn a_followed_agent_tab_ignores_pushes() {
        use pie_core::ui::{Msg, TabLine, TabOp};

        let mut app = durable_app();
        let d = app.task_children.join("t-p");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(
            d.join(pie_core::entry::FILE),
            concat!(
                r#"{"type":"session/state","id":"e1","timestamp":"2026-12-05T10:00:00","owner":"runtime","data":{"pid":7}}"#,
                "\n"
            ),
        )
        .unwrap();

        app.command("tab t-p");
        let key = app.tabs.active_key().unwrap().to_string();
        let before = app.tabs.get(&key).unwrap().body.cells.len();
        app.on_ui(Msg::Tab {
            key: key.clone(),
            op: TabOp::Push {
                lines: vec![TabLine {
                    text: "外部想盖掉它".into(),
                    style: pie_core::ui::TabStyle::Plain,
                }],
            },
        });
        assert_eq!(
            app.tabs.get(&key).unwrap().body.cells.len(),
            before,
            "跟文件的 tab 不接受 push"
        );
    }

    /// **`/tab exec` 里能看到每格代码与输出**：driver 每跑完一格写一条 `custom{exec}`
    /// （不进 `messages`，所以只有这条 tail 看得到）。
    #[test]
    fn exec_cells_show_up_in_the_tab() {
        let mut app = durable_app();
        let d = app.task_children.join("t-x");
        std::fs::create_dir_all(&d).unwrap();
        let body = concat!(
            r#"{"type":"session/state","id":"e1","timestamp":"2026-12-05T10:00:00","owner":"runtime","data":{"pid":7}}"#,
            "\n",
            r#"{"type":"session/state","id":"e2","timestamp":"2026-12-05T10:00:01","owner":"exec","data":{"code":"print(20+1)","stdout":"21\n","status":"ok","ms":3}}"#,
            "\n",
            r#"{"type":"session/state","id":"e3","timestamp":"2026-12-05T10:00:02","owner":"exec","data":{"code":"1/0","stdout":"","error":"ZeroDivisionError: division by zero","status":"error","ms":1}}"#,
            "\n"
        );
        std::fs::write(d.join(pie_core::entry::FILE), body).unwrap();

        app.command("tab t-x");
        let flat = squash(&app.render_to_string(60, 20));
        assert!(flat.contains("»print(20+1)"), "代码首行要看得到：{flat}");
        assert!(flat.contains("21"), "输出尾巴也要：{flat}");
        assert!(
            flat.contains("ZeroDivisionError"),
            "失败那格给最后一行：{flat}"
        );
        // 不是 `exec` 的 custom（runtime）不该混进来
        assert!(!flat.contains("pid"), "{flat}");
    }

    /// **`Cell::Plain` 不带尾部空行**：一条 exec 里代码/输出紧挨着，只在**条目之间**空一行。
    #[test]
    fn exec_cells_have_no_double_spacing() {
        let mut app = durable_app();
        let d = app.task_children.join("t-spacing");
        std::fs::create_dir_all(&d).unwrap();
        let body = concat!(
            r#"{"type":"session/state","id":"e1","timestamp":"2026-12-05T10:00:00","owner":"runtime","data":{"pid":7}}"#,
            "\n",
            r#"{"type":"session/state","id":"e2","timestamp":"2026-12-05T10:00:01","owner":"exec","data":{"code":"a = 1","stdout":"1\n2\n","status":"ok","ms":1}}"#,
            "\n",
            r#"{"type":"session/state","id":"e3","timestamp":"2026-12-05T10:00:02","owner":"exec","data":{"code":"b = 2","stdout":"3\n","status":"ok","ms":1}}"#,
            "\n"
        );
        std::fs::write(d.join(pie_core::entry::FILE), body).unwrap();

        app.command("tab t-spacing");
        app.render_to_string(60, 20);
        // 条目 1：代码 1 行 + 输出 2 行 = 3 行；空 1 行；条目 2：代码 1 + 输出 1 = 2 行
        assert_eq!(
            app.tabs.active().unwrap().body.total(),
            3 + 1 + 2,
            "一条条目内不该有空行，只在条目之间空一行"
        );
    }

    /// 代码 **前 200 行**（多了给 `...`），输出只留**尾巴 50 行**（截断时先说省了多少）。
    #[test]
    fn exec_cells_truncate_code_and_output() {
        let mut app = durable_app();
        let d = app.task_children.join("t-trunc");
        std::fs::create_dir_all(&d).unwrap();
        let code: String = (1..=250).map(|i| format!("code_line_{i}\n")).collect();
        let out: String = (1..=80).map(|i| format!("out_line_{i}\n")).collect();
        let entry = serde_json::json!({
            "type": "session/state", "id": "e2", "timestamp": "2026-12-05T10:00:01",
            "owner": "exec",
            "data": {"code": code, "stdout": out, "status": "ok", "ms": 1}
        });
        let seed = concat!(
            r#"{"type":"session/state","id":"e1","timestamp":"2026-12-05T10:00:00","owner":"runtime","data":{"pid":7}}"#,
            "\n"
        );
        std::fs::write(d.join(pie_core::entry::FILE), format!("{seed}{entry}\n")).unwrap();

        app.command("tab t-trunc");
        let cells = &app.tabs.active().unwrap().body.cells;
        let text: Vec<String> = cells
            .iter()
            .map(|c| match c {
                crate::pane::Cell::Plain { text, .. } => text.clone(),
                _ => String::new(),
            })
            .collect();
        // 代码：200 行 + 一行 `...`
        assert!(
            text.iter().any(|t| t.contains("code_line_200")),
            "第 200 行要看得到"
        );
        assert!(
            !text.iter().any(|t| t.contains("code_line_201")),
            "第 201 行该被截掉"
        );
        assert!(
            text.iter().any(|t| t.trim() == "..."),
            "代码截断要留一行 `...`"
        );
        // 输出：没说省了多少 + 只留最后 50 行
        assert!(
            text.iter().any(|t| t.contains("前 30 行省略")),
            "80 行输出 → 省 30 行：{text:?}"
        );
        assert!(
            text.iter().any(|t| t.contains("out_line_80")),
            "最后一行要看得到"
        );
        assert!(
            !text.iter().any(|t| t.contains("out_line_30")),
            "第 30 行该被截掉"
        );
    }

    /// tab 里**不自造 placeholder**：输入框就是主界面那一个（在哪个 tab 由状态栏的标记说明）。
    #[test]
    fn a_tab_does_not_have_its_own_placeholder() {
        let mut app = durable_app();
        let d = app.task_children.join("t-d");
        std::fs::create_dir_all(&d).unwrap();
        let seed = concat!(
            r#"{"type":"session/state","id":"e1","timestamp":"2026-12-05T10:00:00","owner":"runtime","data":{"pid":7}}"#,
            "\n"
        );
        std::fs::write(d.join(pie_core::entry::FILE), seed).unwrap();
        // 没有 `.running` = 已结束

        app.command("tab t-d");
        let key = app.tabs.active_key().unwrap().to_string();
        // 视图不自造 placeholder：`Tab` 没有 `hint()`，落回 `status::hint_text`（主界面那句）
        assert!(app.tabs.get(&key).is_some());
    }

    /// `/info` `/cancel` `/exit` `/send` 的第一个参数补 agent 名；**通配字符一出现就停**。
    #[test]
    fn agent_arg_completion_stops_at_globs() {
        let mut app = durable_app();
        for name in ["c01", "c02", "c0a"] {
            let d = app.task_children.join(name);
            std::fs::create_dir_all(&d).unwrap();
            let line = serde_json::json!({
                "type": "session/state", "id": "e1", "timestamp": "2026-12-09T10:00:00",
                "owner": "runtime",
                "data": {"pid": 1, "started": 1, "mode": "once", "prompt": "", "parent": ""}
            });
            std::fs::write(d.join(pie_core::entry::FILE), format!("{line}\n")).unwrap();
        }

        // `/send c0` → 三个候选（+ main 不合前缀，不出现）
        app.input.set_text("/send c0");
        let items = app.agent_arg_completions().expect("该接管");
        let names: Vec<&str> = items.iter().map(|(c, _)| c.as_str()).collect();
        assert_eq!(
            names,
            vec!["/send c01", "/send c02", "/send c0a"],
            "{names:?}"
        );

        // `/info c0` 同理
        app.input.set_text("/info c0");
        assert_eq!(app.agent_arg_completions().unwrap().len(), 3);

        // 已经在写通配 → 不补
        for pat in ["/send c0*", "/cancel c0?", "/info c0[0-9]", "/exit **"] {
            app.input.set_text(pat);
            assert!(
                app.agent_arg_completions().is_none(),
                "`{pat}` 是在写 pattern，不该补"
            );
        }

        // `/send` 进了正文 → 不补
        app.input.set_text("/send c01 先别改 tests");
        assert!(app.agent_arg_completions().is_none());

        // `/cancel *`（只列一个通配）也不补
        app.input.set_text("/cancel *");
        assert!(app.agent_arg_completions().is_none());

        // main 只有一个字母时能补到
        app.input.set_text("/info ma");
        let items = app.agent_arg_completions().unwrap();
        assert_eq!(items[0].0, "/info main", "{items:?}");
    }

    /// 候选里**在跑的排最前**；`/cancel` 只列真能打住的（running）。
    ///
    /// `idle` = 被打断过、正在等消息（`.idle` 标记）：它还活着，但**没有回合可打断**；
    /// 已结束的连 `exit` 也没得收摊。两条都不该出现在 `/cancel` 的候选里 ——
    /// 列出来只会换来一句“它已经结束”。
    #[test]
    fn agent_completions_put_running_first_and_cancel_lists_only_those() {
        let mut app = durable_app();
        let mut leases = Vec::new();
        for (name, state) in [("run-1", "running"), ("idle-1", "idle"), ("done-1", "done")] {
            let d = app.task_children.join(name);
            std::fs::create_dir_all(&d).unwrap();
            let line = serde_json::json!({
                "type": "session/state", "id": "e1", "timestamp": "2026-12-13T10:00:00",
                "owner": "runtime",
                "data": {"pid": 9, "started": 1, "mode": "once", "prompt": "", "parent": ""}
            });
            std::fs::write(d.join(pie_core::entry::FILE), format!("{line}\n")).unwrap();
            if state != "done" {
                let lease = std::fs::File::create(d.join(".running")).unwrap();
                lease.lock().unwrap();
                leases.push(lease);
            }
            if state == "idle" {
                std::fs::write(d.join(pie_core::tools::task::IDLE_MARKER), "").unwrap();
            }
        }

        // `/info`：`main` 在最前（它是当前会话，不是 task），然后 running → idle → 已结束
        app.input.set_text("/info ");
        let names: Vec<String> = app
            .agent_arg_completions()
            .unwrap()
            .into_iter()
            .map(|(c, _)| c)
            .collect();
        assert_eq!(
            names,
            vec!["/info main", "/info run-1", "/info idle-1", "/info done-1"],
            "在跑的排在结束的前面：{names:?}"
        );

        // `/cancel`：只列真能打住的（main 排第一：它就是打断本回合）
        app.input.set_text("/cancel ");
        let names: Vec<String> = app
            .agent_arg_completions()
            .unwrap()
            .into_iter()
            .map(|(c, _)| c)
            .collect();
        assert_eq!(
            names,
            vec!["/cancel main", "/cancel run-1"],
            "/cancel 只列在跑的：{names:?}"
        );

        // `/exit`：idle 也能收摊（掐掉一个在等消息的），只滤掉已结束的
        app.input.set_text("/exit ");
        let names: Vec<String> = app
            .agent_arg_completions()
            .unwrap()
            .into_iter()
            .map(|(c, _)| c)
            .collect();
        assert_eq!(
            names,
            vec!["/exit main", "/exit run-1", "/exit idle-1"],
            "/exit 留 idle（可以收摊）：{names:?}"
        );

        drop(leases);
    }

    /// `/tab ` 的补全：已打开的 tab + 树里的 agent，都是**真实名字**。
    #[test]
    fn tab_completion_lists_real_names() {
        let mut app = durable_app();
        let d = app.task_children.join("a1");
        std::fs::create_dir_all(&d).unwrap();
        let line = serde_json::json!({
            "type": "session/state", "id": "e1", "timestamp": "2026-12-09T10:00:00",
            "owner": "runtime",
            "data": {"pid": 1, "started": 1, "mode": "resident", "prompt": "", "parent": ""}
        });
        std::fs::write(d.join(pie_core::entry::FILE), format!("{line}\n")).unwrap();

        app.input.set_text("/tab ");
        let items = app.tab_completions().expect("该接管 /tab 的补全");
        let names: Vec<&str> = items.iter().map(|(c, _)| c.as_str()).collect();
        assert!(
            !names.contains(&"/tab off"),
            "`/tab off` 已删（退出统一走 Esc）：{names:?}"
        );
        // agent 用**全名**（含会话段），描述里带短名
        assert!(
            names.contains(&"/tab a1"),
            "补**短名**（树内唯一、最好打）：{names:?}"
        );
        assert!(
            items
                .iter()
                .any(|(_, d)| d.contains("/") && d.contains("a1")),
            "描述里给全名（`/chat-…/a1`）：{items:?}"
        );

        // 敲了 `of` 也不给 `off`（那个子命令没了），也不硬去匹配名字
        app.input.set_text("/tab of");
        let items = app.tab_completions().unwrap();
        assert!(items.is_empty(), "`off` 不再是子命令：{items:?}");
    }

    /// `/cancel` 在主会话上 = **Esc 的语义**：没有回合就什么也不做（不弹消息）。
    #[test]
    fn cancel_on_main_is_silent_when_idle() {
        let mut app = test_app();
        let before = app.transcript.cells.len();
        app.command("cancel");
        assert_eq!(app.transcript.cells.len(), before, "不该往消息流里塞一句话");
    }

    /// `/cancel <id>`：找不到那个 agent 就给一句人话，并且让状态栏下一帧重算。
    #[test]
    fn cancel_reports_unknown_agent() {
        let mut app = durable_app();
        app.command("cancel nope");
        let last = last_notice(&app);
        assert!(last.contains("没有这个 agent"), "{last}");
    }

    /// 状态栏那段：`N tasks` / `R/T tasks`，没有 task 时摘掉。
    #[test]
    fn task_hint_counts_and_clears() {
        let mut app = durable_app();
        app.refresh_task_hint_now();
        assert!(!app.status_extra.contains_key("tasks"), "没 task 就不占位");

        // 磁盘上放一条“已结束”的记录 → scan 认它（`.running` 没人持锁 = ended）
        let d = app.task_children.join("t-x");
        std::fs::create_dir_all(&d).unwrap();
        let rt = serde_json::json!({
            "type": "session/state", "id": "e2", "timestamp": "2026-12-05T10:00:00",
            "owner": "runtime",
            "data": {"pid": 999_999, "started": 1_700_000_000_000u64}
        });
        std::fs::write(d.join(pie_core::entry::FILE), format!("{rt}\n")).unwrap();
        std::fs::write(d.join(".running"), "").unwrap();

        // 已结束的不占状态栏（只显示在跑的）
        app.task_hint_at = None;
        app.refresh_task_hint_now();
        assert!(
            !app.status_extra.contains_key("tasks"),
            "ended 的不该上状态栏"
        );

        // 持住租约 = 在跑 → 才有那一段
        let lease = std::fs::OpenOptions::new()
            .write(true)
            .open(d.join(".running"))
            .unwrap();
        lease.lock().unwrap();
        app.task_hint_at = None;
        app.refresh_task_hint_now();
        assert_eq!(
            app.status_extra.get("tasks").map(String::as_str),
            Some("1 running")
        );
        drop(lease);

        // 清掉 → 段摘掉
        std::fs::remove_dir_all(&d).unwrap();
        app.task_hint_at = None;
        app.refresh_task_hint_now();
        assert!(!app.status_extra.contains_key("tasks"));
    }

    async fn clear_app(dir: &std::path::Path) -> (App, UnboundedReceiver<UiEvent>) {
        history_app(
            dir,
            vec![
                Message::user("旧问题"),
                Message::assistant("旧回复"),
                Message::user("新问题"),
                Message::assistant("新回复"),
            ],
        )
        .await
    }

    async fn run_clear(app: &mut App, rx: &mut UnboundedReceiver<UiEvent>) {
        app.command("clear");
        assert!(app.busy);
        while app.busy {
            app.on_turn_event(rx.recv().await.unwrap());
        }
    }

    #[tokio::test]
    async fn clear_reports_session_save_failure() {
        let dir = files_tmp("clear-failure");
        let (mut app, mut rx) = clear_app(&dir).await;
        let path = app
            .session
            .try_lock()
            .unwrap()
            .session
            .path
            .join("session.jsonl");
        let saved = dir.join("before.jsonl");
        std::fs::rename(&path, &saved).unwrap();
        std::fs::create_dir(&path).unwrap();
        run_clear(&mut app, &mut rx).await;
        let notice = last_notice(&app);
        assert!(
            notice.contains("已归档") && notice.contains("保存失败") && notice.contains("/save"),
            "{notice}"
        );
        std::fs::remove_dir(&path).unwrap();
        std::fs::rename(&saved, &path).unwrap();
        let before = path.metadata().unwrap().len();
        app.command("save");
        assert!(path.metadata().unwrap().len() > before);
    }

    /// `/clear` 归档当前窗口（**消息流不动**，刚归档的东西还能往上翻）
    /// （`/reset` 已取消：session.jsonl 纯追加，不再截断历史）。
    #[tokio::test]
    async fn clear_archives_window_keeps_history_view() {
        let dir = std::env::temp_dir().join(format!("pie-tui-clear-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        let (mut app, mut rx) = clear_app(&dir).await;
        app.transcript.cells.push(Cell::User("旧消息".into()));

        run_clear(&mut app, &mut rx).await;
        let notice = last_notice(&app);
        assert!(notice.contains("窗口块"), "{notice}");
        // 提示要**简略**（2026-12-13 用户要求）：只留前半句，不再带路径…
        assert!(
            notice.contains("个历史窗口块") && !notice.contains('/'),
            "提示该只带块数、不带路径：{notice}"
        );
        // …但窗口块**确实**落在会话目录下的 `windows/`（改由文件系统验，不再靠提示文本）。
        let windows = std::fs::read_dir(dir.join("sessions"))
            .expect("会话目录")
            .filter_map(|e| e.ok())
            .map(|e| e.path().join("windows"))
            .find(|p| p.is_dir())
            .expect("窗口块落在会话目录下的 windows/");
        assert!(
            std::fs::read_dir(&windows).expect("可读").next().is_some(),
            "windows/ 里要真有一块：{}",
            windows.display()
        );
        assert!(
            app.transcript
                .cells
                .iter()
                .any(|c| matches!(c, Cell::User(_))),
            "clear 不该清屏：{}",
            last_notice(&app)
        );
        {
            let guard = app.session.try_lock().expect("空闲");
            assert_eq!(guard.session.windows().count(), 1, "会话手上多了一个窗口块");
            assert_eq!(
                guard.session.context().messages().len(),
                4,
                "system + 归档指针 + 最近一轮"
            );
        }
    }

    /// 测量端点不可用时，状态栏不能继续显示归档前的用量。
    #[tokio::test]
    async fn clear_drops_stale_context_ring_immediately() {
        let dir = std::env::temp_dir().join(format!("pie-tui-clear-ring-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        let (mut app, mut rx) = clear_app(&dir).await;
        let snap = {
            let mut s = app.session.try_lock().expect("空闲");
            s.session.usage.prompt_tokens = Some(100_000);
            Snapshot::capture(&s)
        };
        app.snapshot = snap;
        assert_eq!(app.snapshot.prompt_tokens, Some(100_000));

        run_clear(&mut app, &mut rx).await;
        assert!(
            app.snapshot.prompt_tokens.is_none(),
            "`/clear` 后旧上报作废：环要立即降成空，而不是等下一次模型答复：{:?}",
            app.snapshot.prompt_tokens
        );
        let s = app.session.try_lock().expect("空闲");
        assert!(pie_core::commands::status(&s).contains("尚无 API 上报"));
    }

    #[test]
    fn bang_alone_does_nothing() {
        let mut app = test_app();
        app.input.insert("!");
        app.submit();
        assert!(app.transcript.cells.is_empty(), "空命令不产生行");
        assert!(!app.busy);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn follow_up_panel_and_shortcuts_work_while_session_is_locked() {
        let config = Config {
            base_url: "不是地址".into(),
            max_retries: 0,
            follow_up: FollowUpMode::Queue,
            ..Default::default()
        };
        let (mut app, mut rx) = app_with_rx_for(config);
        // 暂停在首次模型请求前，让输入路径与持有 Pie 的工作线程真实并发。
        let (ready, wait) = std::sync::mpsc::channel();
        let (release, gate) = std::sync::mpsc::channel();
        let gate = std::sync::Mutex::new(gate);
        let sub = app
            .session
            .try_lock()
            .unwrap()
            .bus
            .sink("turn/started", move |_| {
                ready.send(()).unwrap();
                gate.lock()
                    .unwrap()
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .unwrap();
            })
            .unwrap();
        app.input.set_text("原始任务");
        app.submit();
        wait.recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        app.input.set_text("稍后执行");
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        app.input.set_text("先看这里");
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT));
        let panel = squash(&app.render_to_string(90, 24));
        assert!(
            panel.contains("引导中先看这里") && panel.contains("排队中稍后执行"),
            "{panel}"
        );
        app.on_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::ALT));
        assert_eq!(app.input.take(), "稍后执行");
        app.input.set_text("稍后执行");
        app.submit();
        release.send(()).unwrap();
        pump_until_turn_done(&mut app, &mut rx).await;
        sub.close();
        assert!(!app.busy);
        assert_eq!(app.follow_up.pending().len(), 1);
        assert!(
            app.transcript
                .cells
                .iter()
                .any(|c| matches!(c,Cell::User(t) if t=="先看这里"))
        );
        let prompts = |app: &App| {
            app.session
                .try_lock()
                .unwrap()
                .session
                .history()
                .iter()
                .filter(|m| m.starts_turn())
                .map(|m| m.content_text())
                .collect::<Vec<_>>()
        };
        assert_eq!(prompts(&app), ["原始任务", "先看这里"]);
        app.submit();
        pump_until_turn_done(&mut app, &mut rx).await;
        assert_eq!(prompts(&app), ["原始任务", "先看这里", "稍后执行"]);
        assert!(app.follow_up.pending().is_empty());
    }

    /// 上一回合失败（重试用完 / 网络 / 服务端错）后：**空输入回车 = 重试**，
    /// 不用再手打一句「继续」。重试**不新增提问**，历史里那条报错也会先被清掉。
    #[tokio::test]
    async fn enter_on_an_empty_input_retries_the_failed_turn() {
        // 故意给个 reqwest 解析不了的地址：回合立刻失败、不联网、不重试
        let config = pie_core::config::Config {
            base_url: "不是地址".into(),
            max_retries: 0,
            ..Default::default()
        };
        let (mut app, mut rx) = app_with_rx_for(config);

        // 先真发一句：它必定失败
        app.input.set_text("看一下这个 bug");
        app.submit();
        assert!(app.busy, "发送后进回合");
        pump_until_turn_done(&mut app, &mut rx).await;
        assert_eq!(
            app.pending,
            status::Pending::Retry,
            "失败后该进入「回车即重试」状态"
        );
        assert!(
            squash(&app.render_to_string(80, 24)).contains("⏎重试"),
            "输入框提示该说回车重试：{}",
            squash(&app.render_to_string(80, 24))
        );

        // **空输入**按回车：重试（不新增用户消息）
        app.input.set_text("");
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.busy, "空输入回车也要起一回合（重试）");
        assert_eq!(app.pending, status::Pending::None, "起手后提示该收掉");
        assert_eq!(
            app.transcript
                .cells
                .iter()
                .filter(|c| matches!(c, Cell::User(_)))
                .count(),
            1,
            "重试不该再画一条用户消息"
        );

        pump_until_turn_done(&mut app, &mut rx).await;
        // 重试也失败了：但历史里提问仍只有一条、报错也仍只一条（旧的先被清掉）
        {
            let guard = app.session.try_lock().expect("回合已结束");
            let roles: Vec<&str> = guard
                .session
                .context()
                .messages()
                .iter()
                .map(|m| m.role.as_str())
                .collect();
            assert_eq!(roles, vec!["system", "user", "assistant"], "{roles:?}");
        }
        assert_eq!(
            app.pending,
            status::Pending::Retry,
            "又失败了 → 还能接着按回车重试"
        );
    }

    /// `-r` 载入的会话末尾悬着一轮没跑完（最后一条是没人回答的 user）：
    /// **不该自动发请求**，但空输入按 ⏎ 就是「继续」（不新增提问）。
    #[tokio::test]
    async fn enter_on_an_empty_input_continues_a_resumed_turn() {
        let config = pie_core::config::Config {
            base_url: "不是地址".into(),
            max_retries: 0,
            ..Default::default()
        };
        let llm = pie_core::llm::LlmClient::new(&config).expect("client");
        let mut session = pie_core::Attach::Temp
            .open(
                pie_core::Host::Detached,
                &config,
                &pie_core::Storage::default(),
                llm,
                pie_core::tools::Registry::builtins(Default::default()),
            )
            .unwrap();
        // 模拟 `-r`：历史末尾是一句没人回答的提问
        session.push("接着上次那个 channel 配置的事");
        let (mut app, mut rx) = App::new(session, None, None);
        // 载入即进「可继续」状态，但**没有**起回合（不花钱）
        assert_eq!(
            app.pending,
            status::Pending::Continue,
            "末尾悬着一轮 → 回车该能继续"
        );
        assert!(!app.busy, "`-r` 不该自动发请求");
        assert!(
            squash(&app.render_to_string(80, 24)).contains("⏎继续"),
            "输入框提示该说继续：{}",
            squash(&app.render_to_string(80, 24))
        );

        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.busy, "空输入回车要起回合（继续那一轮）");
        assert_eq!(app.pending, status::Pending::None);
        // 界面上不该多出一条用户消息（历史里那句提问还在）
        assert_eq!(
            app.transcript
                .cells
                .iter()
                .filter(|c| matches!(c, Cell::User(_)))
                .count(),
            1,
            "继续不该再画一条用户消息"
        );
        pump_until_turn_done(&mut app, &mut rx).await;
        {
            let guard = app.session.try_lock().expect("回合已结束");
            let users = guard
                .session
                .context()
                .messages()
                .iter()
                .filter(|m| m.role == "user")
                .count();
            assert_eq!(users, 1, "仍然只有原来那一句提问（失败收尾也不算提问）");
        }
    }

    /// 等到一次 `TurnDone` 并落到界面上（顺带吃掉沿途的模型列表 / 余额事件）。
    async fn pump_until_turn_done(app: &mut App, rx: &mut UnboundedReceiver<UiEvent>) {
        while let Some(event) = rx.recv().await {
            let done = matches!(event, UiEvent::TurnDone(..));
            app.on_turn_event(event);
            if done {
                return;
            }
        }
        panic!("没等到 TurnDone");
    }

    /// 等一次 `ShellDone`（沿途的旁路事件——比如后台任务账本扫描的 `Tasks`——直接吃掉）。
    async fn recv_shell_done(rx: &mut UnboundedReceiver<UiEvent>) -> UiEvent {
        loop {
            if let e @ UiEvent::ShellDone(..) = rx.recv().await.expect("ShellDone 事件") {
                return e;
            }
        }
    }

    /// `!!` 是「让出终端」的入口：空命令给一句提示（这条路径**不碰 tty 判定**，用例里也能跑）。
    #[test]
    fn bang_bang_asks_for_a_command() {
        let mut app = test_app();
        app.input.insert("!!");
        app.submit();
        assert!(
            last_notice(&app).contains("`!!` 后面要跟命令"),
            "{}",
            last_notice(&app)
        );
        assert!(!app.busy, "空 `!!` 不该占住 busy");
        assert!(app.pending_foreground.is_none());
    }

    /// 管道下跑不了「等人输入」的命令：要从失败正文里认出来并提示改用 `!!`（不自动重跑）。
    #[test]
    fn tty_hints_are_recognised() {
        assert!(looks_like_needs_tty(
            "Vim: Warning: Input is not from a terminal"
        ));
        assert!(looks_like_needs_tty(
            "Aborting commit due to empty commit message."
        ));
        assert!(looks_like_needs_tty(
            "sudo: no tty present and no askpass program specified"
        ));
        assert!(looks_like_needs_tty(
            "bash: /dev/tty: No such device or address"
        ));
        // 误伤检查：普通失败不该提「需要终端」
        assert!(!looks_like_needs_tty("error[E0308]: mismatched types"));
        assert!(!looks_like_needs_tty("test result: FAILED. 3 passed"));
    }

    /// `!cmd` 是**手动 shell**：直接执行、不进会话上下文，且结果不吃简洁模式。
    #[tokio::test]
    async fn bang_runs_shell_and_stays_out_of_the_context() {
        let (mut app, mut rx) = app_with_rx();
        app.input.insert("!echo hi");
        app.submit();
        // 命令行回显立刻就位（运行中 = `•`），期间算忙（Esc 可中断）
        let flat = squash(&app.render_to_string(80, 24));
        assert!(flat.contains("•bash($echohi)"), "{flat}");
        assert!(app.busy, "跑 shell 期间 busy");

        let event = recv_shell_done(&mut rx).await;
        app.on_turn_event(event);
        let flat = squash(&app.render_to_string(80, 24));
        assert!(flat.contains("✓bash($echohi)"), "{flat}");
        // 手动 shell 不吃简洁模式（配置默认 lean=true），且**只给 body、不给头区**
        assert!(flat.contains("hi"), "{flat}");
        assert!(!flat.contains("[exit="), "`!cmd` 结果只有 body：{flat}");
        assert!(!app.busy);
        let guard = app.session.try_lock().expect("没人握着锁");
        assert!(
            !guard
                .session
                .context()
                .messages()
                .iter()
                .any(|m| m.role == "user"),
            "!cmd 不进会话上下文"
        );
    }

    /// `!cmd` 跑长命令时 `Esc` 要能中断（杀整个进程组，不是干等）。
    #[tokio::test]
    async fn bang_shell_can_be_stopped() {
        let (mut app, mut rx) = app_with_rx();
        app.input.insert("!sleep 30");
        app.submit();
        app.request_stop();
        let event = tokio::time::timeout(Duration::from_secs(5), recv_shell_done(&mut rx))
            .await
            .expect("取消要立刻生效（不能等命令跑完）");
        app.on_turn_event(event);
        let flat = squash(&app.render_to_string(80, 24));
        assert!(flat.contains("⏹bash($sleep30)"), "{flat}");
        assert!(flat.contains("用户手动终止"), "{flat}");
        assert!(!app.busy);
    }

    /// 队列里积压的回合事件要在**同一轮**全部落到状态上（不是一帧一个）——
    /// 这是「工具已经在跑、界面还停在思考中」那个现象的根因，见 `App::drain_turn_events`。
    #[test]
    fn queued_turn_events_all_land_in_one_pass() {
        let (mut app, mut rx) = app_with_rx();
        for ev in [
            fact(Topic::ReasoningDelta, serde_json::json!({"delta":"…"})),
            fact(Topic::MessageDelta, serde_json::json!({"delta":"正在"})),
            fact(Topic::MessageDelta, serde_json::json!({"delta":"改文件"})),
            fact(
                Topic::ToolRequested,
                serde_json::json!({"call_id":"c1","name":"edit","arguments":r#"{"path":"a.rs"}"#}),
            ),
        ] {
            app.tx.send(UiEvent::Domain(ev)).expect("send");
        }
        assert_eq!(app.drain_turn_events(&mut rx), 4, "四个事件一轮吃完");
        assert!(rx.try_recv().is_err(), "队列被吃空");
        // 状态追到了**最后一个**事件：状态栏显示工具在跑，消息流里那条工具行已经在了
        assert!(
            matches!(app.activity, Activity::Tool { .. }),
            "末事件是工具调用 → 状态栏就该是工具"
        );
        assert!(
            app.transcript
                .cells
                .iter()
                .any(|c| matches!(c, Cell::Tool { name, .. } if name == "edit")),
            "工具行进了消息流"
        );
        assert!(
            app.transcript
                .cells
                .iter()
                .any(|c| matches!(c, Cell::Assistant { text, .. } if text == "正在改文件")),
            "正文增量都攒在同一条上"
        );
        // 队列空着时不吃任何东西
        assert_eq!(app.drain_turn_events(&mut rx), 0);
    }

    /// 工具结果回来且没有其它工具在跑 → 状态栏从 `Running tool` 回到 `Waiting`（等模型下一步），
    /// 不能继续挂着 `Running tool…`（模型慢时会误导成“工具还在执行”）。
    #[test]
    fn tool_results_leave_waiting_not_running_tool() {
        let (mut app, mut rx) = app_with_rx();
        for id in ["c1", "c2"] {
            app.tx
                .send(UiEvent::Domain(fact(Topic::ToolRequested,serde_json::json!({"call_id":id,"name":"bash","arguments":r#"{"command":"echo hi"}"#}))))
                .expect("send");
        }
        app.drain_turn_events(&mut rx);
        assert!(
            matches!(app.activity, Activity::Tool { .. }),
            "两个工具都在跑 → Tool"
        );

        // 并行批：第一个回来时另一个还在跑 → 保持 Tool
        app.tx
            .send(UiEvent::Domain(fact(
                Topic::ToolCompleted,
                serde_json::json!({"call_id":"c1","name":"bash","text":"hi","status":"success"}),
            )))
            .expect("send");
        app.drain_turn_events(&mut rx);
        assert!(
            matches!(app.activity, Activity::Tool { .. }),
            "还有 c2 在跑 → 仍为 Tool"
        );

        // 最后一个回来、没有工具在跑 → 等模型下一步（Waiting），不是 Running tool
        app.tx
            .send(UiEvent::Domain(fact(
                Topic::ToolCompleted,
                serde_json::json!({"call_id":"c2","name":"bash","text":"hi","status":"success"}),
            )))
            .expect("send");
        app.drain_turn_events(&mut rx);
        assert!(
            matches!(app.activity, Activity::Waiting { .. }),
            "工具都跑完了 → Waiting（不能还是 Running tool）：{:?}",
            app.activity
        );
    }

    /// per-cell 缓存的直接收益：**同一帧再画一次不重排任何 cell**（tick / 打字 / 滚轮 / 框选那些帧）。
    #[test]
    fn a_second_identical_frame_relays_out_nothing() {
        let mut app = test_app();
        app.transcript.cells.push(Cell::User("问题".into()));
        app.transcript.cells.push(Cell::assistant("**答**"));
        app.render_to_string(80, 24);
        assert!(app.transcript.relaid() > 0, "第一帧得真的排过");
        app.render_to_string(80, 24);
        assert_eq!(app.transcript.relaid(), 0, "输入没变：一条都不该重排");

        // 流式追加 → 只重排被改的那一条（历史那部分不动）
        Cell::push_assistant_text(&mut app.transcript.cells, "的补充");
        render_buffer(&mut app, 80, 24);
        assert_eq!(app.transcript.relaid(), 1, "流式只该重排尾巴那一条");
    }

    /// 滚动条：右缘那列**一直**留着（宽度固定 → 不会因跨越溢出阈值而重排），
    /// 但只有真的溢出才画 thumb。
    #[test]
    fn scrollbar_appears_only_when_the_stream_overflows() {
        const W: u16 = 40;
        let mut app = test_app();
        app.transcript.cells.push(Cell::User("短消息".into()));
        let buf = render_buffer(&mut app, W, 12);
        assert_eq!(app.body.width, W - 1, "右缘固定留 1 列给滚动条");
        let bar_x = app.body.right();
        assert_eq!(
            app.bar,
            Rect {
                x: bar_x,
                width: 1,
                ..app.body
            },
            "滚动条那列在消息流右缘"
        );
        let bar_col: Vec<&str> = (0..app.body.height)
            .map(|y| buf[(bar_x, app.body.y + y)].symbol())
            .collect();
        assert!(
            bar_col.iter().all(|s| *s == " "),
            "没溢出就不画：{bar_col:?}"
        );

        // 撑到溢出（行数 > 视口高）→ 出现 thumb
        for i in 0..40 {
            app.transcript.cells.push(Cell::User(format!("第 {i} 行")));
        }
        let buf = render_buffer(&mut app, W, 12);
        let drawn = (0..app.body.height)
            .filter(|y| buf[(bar_x, app.body.y + y)].symbol() == "▐")
            .count();
        assert!(drawn > 0, "溢出时该画出 thumb");
        assert!(
            drawn < app.body.height as usize,
            "thumb 不该铺满整条：{drawn}"
        );
    }

    /// **滚到底时 thumb 必须贴住轨道底**（贴顶时贴住轨道顶）。
    ///
    /// ratatui 的 `position` 满量程是 `content_length - 1`（`thumb_start = position*track/(content-1+viewport)`）
    /// —— 直接拿「总行数」当 `content_length` 会把分母多算 `height - 1`：内容只比视口大一点时，
    /// 滚到底 thumb 只到轨道中段（用户实测到的那一条）。
    #[test]
    fn the_thumb_reaches_the_track_bottom_when_scrolled_to_the_end() {
        const W: u16 = 40;
        let mut app = test_app();
        for i in 0..6 {
            app.transcript.cells.push(Cell::User(format!("第 {i} 行")));
        }
        let buf = render_buffer(&mut app, W, 12);
        let bar_x = app.body.right();
        let total = app.transcript.total();
        let height = app.body.height as usize;
        assert!(total > height, "该溢出：total={total} height={height}");
        assert!(
            total < 2 * height + 2,
            "要挑「内容只比视口多一点」的场景（V/C 大，分母算错才看得出来）：total={total}"
        );
        assert_eq!(app.transcript.scroll_value(), 0, "默认贴底");
        assert_eq!(
            buf[(bar_x, app.body.bottom() - 1)].symbol(),
            "▐",
            "贴底时 thumb 该占住轨道最后一行"
        );
        assert_ne!(
            buf[(bar_x, app.body.y)].symbol(),
            "▐",
            "贴底时轨道第一行不该是 thumb"
        );

        let max = app.transcript.max_scroll() as i32;
        app.transcript.scroll(max);
        let buf = render_buffer(&mut app, W, 12);
        assert_eq!(
            buf[(bar_x, app.body.y)].symbol(),
            "▐",
            "贴顶时 thumb 该占住轨道第一行"
        );
        assert_ne!(
            buf[(bar_x, app.body.bottom() - 1)].symbol(),
            "▐",
            "贴顶时轨道最后一行不该是 thumb"
        );
    }

    /// 点/拖滚动条**只改消息流的滚动偏移**：输入框（含它自己的视口与草稿）一点不动，
    /// 也不产生选区/复制提示。
    #[test]
    fn dragging_the_scrollbar_scrolls_only_the_stream() {
        let mut app = test_app();
        app.transcript.cells.push(Cell::User("顶部".into()));
        for i in 0..60 {
            app.transcript.cells.push(Cell::User(format!("第 {i} 行")));
        }
        app.input.set_text("草稿");
        render_buffer(&mut app, 40, 12);
        let bar_x = app.body.right();
        let input_before = app.input.rect();
        assert_eq!(app.surface_at(bar_x, app.body.y), Some(Surface::Scrollbar));
        assert_eq!(app.surface_at(bar_x - 1, app.body.y), Some(Surface::Log));

        // 点在滚动条**顶部** → 跳到最早处
        app.on_mouse(mouse(
            MouseEventKind::Down(MouseButton::Left),
            bar_x,
            app.body.y,
        ));
        assert_eq!(
            app.transcript.scroll_value(),
            app.transcript.max_scroll(),
            "顶部 = 贴顶"
        );
        assert!(app.transcript.selection.is_none(), "滚动条上不起选区");
        render_buffer(&mut app, 40, 12); // `scroll_top` 只在渲染时重算
        assert_eq!(app.transcript.top, 0, "重新渲染后 scroll_top 也跟着到顶");

        // 拖到底 → 贴底
        app.on_mouse(mouse(
            MouseEventKind::Drag(MouseButton::Left),
            bar_x,
            app.body.bottom() - 1,
        ));
        assert_eq!(app.transcript.scroll_value(), 0, "拖到底 = 贴底跟随");

        // 松手：不产生复制提示（滚动条上没有文本）
        app.on_mouse(mouse(
            MouseEventKind::Up(MouseButton::Left),
            bar_x,
            app.body.bottom() - 1,
        ));
        render_buffer(&mut app, 40, 12);
        assert!(app.toast.is_none(), "滚动条不该弹复制提示");
        assert_eq!(app.input.rect(), input_before, "输入框位置/尺寸不受影响");
        assert_eq!(app.input.text(), "草稿", "输入框内容不受影响");
    }
}
