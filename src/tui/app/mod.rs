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
//! 回合在**独立 task** 里跑（`Session` 用 `Arc<Mutex<_>>` 包着，回合期间被任务独占）；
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

use crate::cancel::{CANCEL_TEXT, Cancel};
use crate::event::Subscription;
use crate::llm::{LlmError, Message};
use crate::session::{Session, TurnEvent};

use super::clipboard;
use super::files;

use super::input::Input;
use super::palette;
use super::pane::{self, Cell};
use super::status::{self, Activity, Snapshot};
use super::tabs::{Tab as TabView, Tabs, Transcript};
use super::theme::{Palette, Status};

/// 主循环只 select 三路：终端事件、回合事件、tick。
pub enum UiEvent {
    Turn(TurnEvent),
    TurnDone(Result<String, LlmError>, Snapshot),
    /// 手动 `!cmd` 跑完了（状态 + 结果正文）
    ShellDone(Status, String),
    /// 后台拉到的可用模型列表（`/model ` 的补全候选）
    Models(Vec<String>),
    /// 当前模型支持的思考档位（`/thinking ` 的候选；`none` + 服务端 `supported_levels`）
    ThinkingLevels(Vec<String>),
    /// 后台建好的 `@` 文件补全索引（`None` = 建失败，当作没有）
    FilesIndex(Option<Arc<files::Index>>),
    /// 余额查询结果（启动时 / 每回合结束后 / `/balance`）
    Balance(Result<crate::llm::Balance, LlmError>),
    /// 进程级通知（压缩 / 图片…，见 `crate::notice`）：**不能写 stderr**，进消息流
    Notice(String),
    /// 扩展的 UI 消息（`ui.*`，见 `crate::ui`）：tab / 状态段 / 对话框。
    Ui(crate::ui::Msg),
    /// 状态栏的具名段已并入 `UiEvent::Ui(crate::ui::Msg::Status)` —— 它们走同一条出口。
    /// 进度：同 `key` 的**就地更新同一个块**（不再一行一条）。
    ///
    /// `retry` 非空 = 这是个**退避重试**（见 `crate::ui::retry`）：不进消息流，
    /// 改用状态栏右下角那块画 `Retry 1/5 after 2.1s`（带倒计时）。
    Retry {
        key: String,
        text: String,
        retry: Option<crate::ui::Retry>,
    },
    /// 这串进度（`key`）结束了：把那个块 / 状态栏那格撤掉
    RetryDone {
        key: String,
    },
    /// **流式输出**（`crate::ui::stream`）：把 `chunk` 追加到那条**正在跑**的工具行正文里。
    /// `key` = 工具名（与 `Cell::finish_tool` 同一个匹配口径）。
    ToolStream {
        key: String,
        chunk: String,
    },
    /// `/task` 的**模型渲染**回来了（`md` = 模型给的 markdown；`None` = 失败，`err` 说原因）
    TaskView {
        md: Option<String>,
        err: Option<String>,
    },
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

/// 一个**等用户回答**的问题（`ui.select` / `confirm` / `input`）。
///
/// `reply` 是 guest 那一侧的阻塞通道：答了（或者取消 / App 退出）就给它一条结果；
/// **丢了它** = guest 拿到 `Err("界面没了")` —— 所以任何“从队列里移走”的路径都要发一条。
struct Asking {
    ask: crate::ui::Ask,
    reply: std::sync::mpsc::Sender<crate::ui::Answer>,
    /// `select` / `confirm` 的高亮下标（`options` 为空时无意义）。
    index: usize,
    /// 文本输入的缓冲（`input` 用；单行，不走主编辑框的 `TextArea`）。
    buffer: String,
}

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

/// 信息面板的内容：一行一条（代码渲染）或**已渲染的 markdown**（`/task` 的模型渲染）。
///
/// 为什么要两种：`/task` 的表格现在由 subagent 按 `SYSTEM.md` 的约定产出 markdown，
/// 而 markdown 表格要过 `tui-markdown`（它会按终端宽度折列、画边框）——所以存的不是
/// 字符串数组而是渲染结果。`/task info`、`/task all` 这些还是纯文本路径。
enum PanelBody {
    /// `(文本, 样式档 0 plain / 1 dim / 2 accent / 3 warn / 4 error)`
    Lines(Vec<(String, u8)>),
    /// 已经渲染好的 markdown（宽度一变就重渲，见 `App::render_markdown`）
    Rendered(ratatui::text::Text<'static>),
}

/// `/task` 的**模型渲染**缓存（不落盘：它是派生数据，重建只要一次模型调用）。
///
/// 三个字段各管一件事：`md` 是内容、`at` 是新鲜度、`inflight` 挡住“连按多次 = 多个进程”。
#[derive(Default)]
struct TaskViewState {
    md: Option<String>,
    at: Option<Instant>,
    inflight: bool,
    err: Option<String>,
}

/// 模型渲染的 TTL：这段时间内再按 `/task` 不重新调用（`R` 强制刷新）。
const TASK_VIEW_TTL: Duration = Duration::from_secs(10);
/// 单次渲染的上限：超时就杀掉进程组，退回上一次缓存。
const TASK_VIEW_TIMEOUT: Duration = Duration::from_secs(45);

pub struct App {
    /// 会话（回合任务与 UI 共用；回合期间锁被任务握着）。
    session: Arc<Mutex<Session>>,
    /// 会话事件的订阅凭据：**必须留着** —— 一 drop 就自动退订，UI 就再也收不到回合事件。
    _session_events: Subscription,
    /// **停止信号**（`Esc` 触发）——就是会话的取消句柄（`Session::cancel_handle`，构造时留一份）。
    /// 回合跑着时锁被那个任务握着，**拿不到 `&Session`** 去调 `session.cancel()`，所以得提前取。
    /// 手动 `!cmd` 与回合**共用它**（跑前 `reset()`）——UI 上只有一个「停」。
    cancel: Cancel,
    /// 数据目录（`Ctrl+G` 粘图要落盘；从 `session.config.storage` 拄一份，
    /// 免得为一个同步路径去异步锁会话）。
    storage: crate::config::Storage,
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
    /// 上一帧的正文**文本区**（鼠标坐标 → 显示行/列；**不含**右缘那列滚动条）
    body: Rect,
    /// 上一帧的滚动条那一列（`body` 右边相邻的 1 格；宽度为 0 = 没留）。
    /// 消息流与 REPL 画布**各有各的那一列**（看当前视图，两个渲染分支各自赋值）。
    bar: Rect,
    /// 上一帧输入框插入符的屏幕单元格（[`Input::caret_position`]）：每帧 `draw` 之后把它
    /// 交给终端（`Terminal::set_cursor_position`）——终端光标一直隐藏着，但它是**输入法**
    /// 定位候选框的锚点，见 [`App::run`] 里的注释。
    caret: Option<(u16, u16)>,
    /// 左键正在拖哪个「文本面」（按下的那一刻定下，拖动中不变）
    drag: Option<Surface>,
    /// 右下的临时提示（复制完弹一条，`TOAST_TTL` 后自消）
    toast: Option<Toast>,
    /// 系统剪贴板写入句柄（**长活**：见 `clipboard::Copier`——写完就 drop 会把屏幕砸花）
    copier: clipboard::Copier,
    frame: u64,
    /// 需要重画（事件改了状态 / 动画在跑）；`false` 时主循环只等事件，不画帧
    needs_draw: bool,
    busy: bool,
    /// 「空输入按 ⏎ 能接着跑」的状态（决定 placeholder 文案，也决定回车是发送还是继续）。
    ///
    /// 两处置位：回合失败（`TurnDone(Err)`）→ [`status::Pending::Retry`]；`-r` 载入时历史末尾
    /// 悬着一轮没跑完 → [`status::Pending::Continue`]（见 [`Session::has_pending_turn`]）。
    /// 一开新回合（不管有没有文字）就清掉；`/clear`、`/reset` 也清。
    pending: status::Pending,
    should_quit: bool,
    /// 简洁模式（`[tui] lean`）：成功的工具结果只留一行，失败/取消才带正文
    lean: bool,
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
    /// `/help` 打开的面板：底部多一行「非 `/` 入口」的脚注
    help_panel: bool,
    /// 索引以哪个目录为根（= 会话 cwd，与 `read` 解析相对路径的口径一致）
    index_root: PathBuf,
    /// 补全面板的高亮下标
    /// 状态栏的**具名段**（`ui.status` 推进来的；键带扩展名做命名空间）。
    status_extra: std::collections::BTreeMap<String, String>,
    /// `/task` 用的会话级状态（`SessionState` 的 `Tasks` 槽就住这儿）——**不需要会话锁**。
    task_state: std::sync::Arc<crate::state::SessionState>,
    /// `/task` 扫的子会话目录（`<会话目录>/children`）。
    task_children: PathBuf,
    /// `PIE_STARTUP=1` 时的启动计时：`(起点, 各阶段, 要不要写文件)`；首帧画完就消费掉。
    pub(crate) startup: Option<(Instant, Vec<(&'static str, u128)>, bool)>,
    /// 实时视图并进了 `tabs`（key = `task:<id>`，入口 `/tab task:<id>`）。
    /// `/task` 计数上次刷新的时刻（状态栏那段每秒刷一次，别每帧扫磁盘）。
    task_hint_at: Option<Instant>,
    /// 一次性信息面板（`/task` 这类「敲一下看一份快照」）：`(触发时的输入, 行)`。
    /// 每行带样式档（0 plain / 1 dim / 2 accent），面板默认是 faint —— running 那几行要能亮起来。
    /// 输入一变就自动收起 —— 不用 Esc，也不会顶走消息流。
    info_panel: Option<(String, PanelBody)>,
    /// `/task` 的模型渲染缓存 + 是否有一个在跑
    task_view: TaskViewState,
    /// 面板里 markdown 的渲染缓存（按 `(源, 宽度)` 键 —— 宽度变了要重排表格）
    task_view_md: crate::tui::markdown::MarkdownCache,
    /// `/task` 模型视图的**格式约定**：项目 `SYSTEM.md`（最深一份）的正文，启动时拍一份。
    ///
    /// 为什么要拍：渲染子进程**没有任何工具**（`--tools ""`），读不了文件 —— 所以只能由
    /// pie 把那段约定读出来拼进 prompt。没有 `SYSTEM.md` → 用内置那份通用格式（三列 + status 的键）。
    task_view_spec: Option<String>,
    /// 面板现在显示的是不是 `/task` 的**任务列表**。
    ///
    /// ⚠ 不能靠 `PanelBody` 的类型判：第一次按下 `/task` 时还没有模型结果，面板是 `Lines`
    /// （代码兜底），而结果到了**必须**换成 `Rendered` —— 只看“当前是不是 Rendered”会永远等不到。
    info_panel_is_tasks: bool,
    /// 要不要真去起子进程渲染 `/task`（**测试里关掉**：那会去跑测试自己的可执行文件）
    view_render: bool,
    /// 正文区的标签页（`/tab <key>`）：agent 的轨迹 / 扩展推的行（见 `tabs`）。
    /// `active == None` = 对话（“家”）。
    tabs: Tabs,
    /// **出站队列的暂存**：`/tab` 收掉视图时把它存这儿，再打开时还给它。
    /// 为什么不在视图里就地销毁：队列表的是“我发的、它还没读到”，换个窗口看它不该丢。
    outbox: std::collections::BTreeMap<String, Vec<String>>,
    /// 正在等用户回答的问题（`ui.select` / `confirm` / `input`）：**模态队列**，队首在显示。
    asks: std::collections::VecDeque<Asking>,
    /// 本会话的 wasm 扩展实例 —— 只用它的 **按键拦截**（`events.on-key`）。
    ///
    /// 从 `SessionState` 那个槽里取（`Session::attach_routes` 已经装好），所以**不需要
    /// 会话锁**：回合跑着的时候按键也能进 guest。
    #[cfg(feature = "wasm")]
    wasm_ext: Option<std::sync::Arc<crate::wasm::WasmExtensions>>,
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
    /// 余额（状态栏右下角那一小段，`status::balance_text` 的产物）；`None` = 没拿到
    balance: Option<String>,
    /// 余额接口是否可用（查成功过）→ 回合结束后自动再查一次；失败过就不再每回合白试
    balance_supported: bool,
    /// 按次执行旋钮（CLI `--max-steps` / `--no-stream` 传下来，转给每次 `Session::aturn`）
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
/// `custom_message` 那种不画的）；纯图片消息取不出文本 → 自然被空白过滤。
/// 走的是 `full_history()`，所以压缩过的回合里那几句 user 也还在。
fn user_prompts(history: &[Message]) -> Vec<String> {
    history
        .iter()
        .filter(|m| m.role == "user" && !m.synthetic && !m.hidden)
        .map(Message::content_text)
        .filter(|text| !text.trim().is_empty())
        .collect()
}

/// `/task` 裸文本里的前置旋钮：`agent=case-fixer tools=core 修 xxx` → (`{agent, tools}`, `修 xxx`)。
///
/// 只吃**开头连续**的 `key=value`，且 key 在白名单里；遇到第一个不认识的 token 就停，
/// 剩下的整段都是任务描述（正文里出现 `=` 不会被吃掉）。
///
/// 第三个返回值：**看起来像旋钮但没接受**的第一个 token（`per=8`）—— 它留在正文里，
/// 但调用方要吭一声（悄悄塞进 prompt 是最难查的一类）。
fn split_knobs(
    arg: &str,
) -> (
    std::collections::HashMap<String, String>,
    &str,
    Option<String>,
) {
    const KNOBS: [&str; 4] = ["agent", "tools", "name", "mode"];
    let mut map = std::collections::HashMap::new();
    let mut rejected: Option<String> = None;
    let mut rest = arg.trim_start();
    loop {
        let token_end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let token = &rest[..token_end];
        let Some((key, value)) = token.split_once('=') else {
            break;
        };
        if !KNOBS.contains(&key) {
            // 打错的旋钮（`per=8`）：不当旋钮，但记下来让调用方提示
            rejected.get_or_insert_with(|| token.to_string());
            break;
        }
        if value.is_empty() {
            break;
        }
        map.insert(key.to_string(), value.to_string());
        rest = rest[token_end..].trim_start();
    }
    (map, rest, rejected)
}

impl App {
    /// 建 App + 取出事件接收端（`rx` 由主循环持有，避免和 `select!` 里的 `&mut self` 打架）。
    pub fn new(
        session: Session,
        max_steps: Option<usize>,
        stream: Option<bool>,
    ) -> (Self, UnboundedReceiver<UiEvent>) {
        // 扩展的按键拦截要在**输入路径**上用它，所以先抓住实例句柄（它住 `SessionState` 的槽里，
        // 不需要会话锁）。
        #[cfg(feature = "wasm")]
        let wasm_ext: Option<std::sync::Arc<crate::wasm::WasmExtensions>> = session
            .state
            .get_or_init(crate::wasm::WasmExtensions::default)
            .into();
        let (tx, rx) = unbounded_channel();
        // 把会话事件接进 UI 主循环：监听者只往 channel 一丢（不阻塞回合）。
        // 订阅凭据挂在 `App` 上 —— 它一 drop 就退订，所以和 App 同寿。
        let session_events = session.on("*", {
            let tx = tx.clone();
            move |event: &crate::event::Event| {
                // **只转发回合事件**：会话生命周期（`TurnStart` / `Compacted` / `Cleared`）TUI 没有
                // 消费者 —— 状态栏与消息流都靠 `TurnDone` + `Snapshot` 那条路。
                // （以前这里还投一个 `UiEvent::Session`，收端只写了 `{}`，纯属空跑一趟。）
                if let crate::event::Event::Turn(t) = event {
                    let _ = tx.send(UiEvent::Turn(t.clone()));
                }
                Ok(())
            }
        });
        // 取消句柄也先留一份（同理：回合期间拿不到 `&Session`）
        let cancel = session.cancel_handle();
        let lean = session.config.tui.lean;
        let storage = session.config.storage.clone();
        let snapshot = Snapshot::capture(&session);
        // `/task` 要的两样：`SessionState` 的槽（`Tasks` 就住那儿）与子会话目录。
        // ⚠ 存 `Arc` 而不是靠会话锁：**回合进行中也要能看**（监控恰恰那时最有用）。
        let task_state = session.state.clone();
        let task_children = crate::tools::hub::task::ledger_root(&session.path);
        // `/task` 模型视图的呈现约定：**配置里的 `[tui.task] render_prompt`**
        // （不住 SYSTEM.md —— 那是 agent 的提示词，不是界面模板）
        let task_view_spec = session.config.tui.task.render_prompt.clone();
        // resume 的历史：把已有对话回放进消息流（新会话只有 system → 什么都不做）。
        // 走 `full_history()`，压缩过的回合也是「当初界面上看到的样子」而不是摘要 + 指针。
        // 走 `history_arc()`：缓存命中时不读盘、不克隆整卷消息（`&history` 照样当切片用）。
        let history = session.history_arc();
        let cells = Cell::from_messages(&history);
        // 载入的会话末尾是不是悬着一轮没跑完（`-r` 之后最常见：最后一条是没人回答的 user）。
        // **先拿去再 `move`**（下面 `session` 要被装进 `Mutex`）。
        let pending_turn = session.has_pending_turn();
        // 主题：`Config.theme`（族名 / 具体 flavor 都认，见 `Palette::from_name`）。认不出来就用
        // 默认并留一句告警——`run()` 里装好出口后再说（此刻 raw mode + 交替屏，写 stderr 会砸花）。
        let (palette, theme_warning) = Palette::resolve(&session.config.theme);
        let clipboard_mode = clipboard::Mode::parse(&session.config.tui.clipboard);
        // 输入历史：按 messages 回填 —— `-r` 回来（或任何带历史的会话）按 ↑↓ / PgUp PgDn 就能
        // 翻出当初敲过的句子，不用重敲。新会话只有 system → 空历史，跟以前一样。
        let mut input = Input::with_history_size(session.config.tui.histsize);
        input.seed_history(user_prompts(&history));
        // `@` 补全的索引根 = **会话 cwd**（`read` / `edit` 解析相对路径也按它，见 `resolve_path`）：
        // 两边口径不一致时，补全列出来的文件 `read` 会去另一个目录找。
        let index_root = session.effective_cwd();
        let app = Self {
            session: Arc::new(Mutex::new(session)),
            _session_events: session_events,
            cancel,
            storage,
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
            body: Rect::default(),
            bar: Rect::default(),
            caret: None,
            drag: None,
            toast: None,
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
            models: Vec::new(),
            thinking_levels: crate::config::reasoning_levels()
                .map(str::to_string)
                .collect(),
            file_index: None,
            path_session: None,
            index_building: false,
            index_stale: false,
            index_built: None,
            help_panel: false,
            index_root,
            status_extra: std::collections::BTreeMap::new(),
            task_state,
            task_children,
            startup: None,
            task_hint_at: None,
            info_panel: None,
            task_view: TaskViewState::default(),
            task_view_md: crate::tui::markdown::MarkdownCache::default(),
            task_view_spec,
            info_panel_is_tasks: false,
            view_render: true,
            tabs: Tabs::new(),
            outbox: std::collections::BTreeMap::new(),
            asks: std::collections::VecDeque::new(),
            #[cfg(feature = "wasm")]
            wasm_ext: wasm_ext.clone(),
            palette_index: 0,
            palette_hidden: false,
            last_input: String::new(),
            balance: None,
            balance_supported: false,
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
            crate::ui::install(move |msg| {
                let event = match msg {
                    crate::ui::Msg::Notice(crate::ui::Notice::Progress { key, text, retry }) => {
                        match text {
                            Some(text) => UiEvent::Retry { key, text, retry },
                            None => UiEvent::RetryDone { key },
                        }
                    }
                    crate::ui::Msg::Notice(crate::ui::Notice::Stream { key, chunk }) => {
                        UiEvent::ToolStream { key, chunk }
                    }
                    other => UiEvent::Ui(other),
                };
                let _ = tx.send(event);
            })
        };
        // 一行文本的通知/诊断走 `tracing`（`crate::notice`）：装一个只接 `pie::notice` 的
        // layer 把它们变成消息流一行（TUI 不往 stderr 写一个字）。
        let _log_guard = crate::tui::trace::install(self.tx.clone());
        let mut events = EventStream::new();
        let mut ticker = tokio::time::interval(TICK);
        // ⚠ 默认是 `Burst`：帧耗时超过 `TICK` 会积压 tick，之后每轮 `tick()` 立刻就绪 → 循环
        // 再也不睡眠（忙等）。机器一卡就进自增强：慢 → 积 tick → 忙等 → 更慢。必须 `Skip`。
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // 出口装好后才敢提（`Config.theme` 认不出来时的退路告警）
        if let Some(text) = self.theme_warning.take() {
            crate::notice::warn(text);
        }
        // 启动不再往消息流里推一行键位提示：底栏已经在显示键位、`/help` 有完整命令表，
        // 那一行只会在每次开新会话时把历史区顶掉一行。
        self.spawn_fetch_models();
        self.spawn_fetch_balance(false);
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
                crate::tui::suspend_terminal();
                // ③ 等它跑完（输出直接上屏幕，不捕获；termios / 前台组由它自己存回）
                let outcome = run_foreground(&cmd).await;
                // ④ 收回终端。**不调 `Terminal::clear()`**：它内部要发一次 DSR（`ESC[6n`）
                //    问光标位置并等回应——慢终端 / 不该答的终端上会超时变成一个错误。
                //    而 `resume_terminal()` 给的是**全新的** `Terminal`（back buffer 空的），
                //    下一帧本来就是全量重画，屏幕早被 `EnterAlternateScreen` 清过了。
                *terminal = crate::tui::resume_terminal()?;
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
                None => {}
            },
            MouseEventKind::Up(MouseButton::Left) => {
                if let Some(target) = self.drag.take() {
                    self.finish_drag(target);
                }
            }
            _ => {}
        }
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
        } else if inside(self.body, column, row) {
            Some(Surface::Log)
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
            // 滚动条上没有文本可取（松开就是结束拖动了）
            Surface::Scrollbar => None,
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
        if !self.asks.is_empty() {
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
            // 面板开着时的 `R`：强制重渲 `/task` 的模型视图（TTL 内也重来）
            (KeyCode::Char('r'), false, false) if self.info_panel.is_some() => {
                if matches!(self.info_panel, Some((_, PanelBody::Rendered(_)))) {
                    self.task_view.at = None;
                    let tasks: std::sync::Arc<crate::tools::hub::task::Tasks> =
                        self.task_state.get_or_init(Default::default);
                    let children = self.task_children.clone();
                    self.start_task_render(&tasks, &children);
                }
            }
            (KeyCode::Esc, _, _) => self.on_escape(),
            // ⇧⏎ 在多数终端里就是 LF（= Ctrl+J），两个都认
            (KeyCode::Enter, _, true) | (KeyCode::Char('j'), true, _) => self.input.newline(),
            (KeyCode::Enter, _, false) => self.submit(),
            // Alt+↑/↓：不依赖鼠标的滚动（终端不上报鼠标事件时用：OHOS 模拟器 / 某些
            // Windows 控制台）。步长与滚轮一致（3 行）。
            // 正 = 往历史更早处（同 [`Self::scroll`] 的口径）：↑ 看更早、↓ 回底部。
            (KeyCode::Up, ..) if alt => self.body_mut().scroll(3),
            (KeyCode::Down, ..) if alt => self.body_mut().scroll(-3),
            // PgUp：**有输入历史、输入框又空着（或正在翻历史）**时翻历史 —— 同 ↑ 的口径，
            // 这样 `-r` 回来连按 PgUp 就能把当初的提问一条条提上来；否则滚消息流。
            // PgDn 只在「已经在翻历史」时接历史，否则照旧滚（否则滚上去之后 PgDn 回不到底部）。
            // 滚消息流：**PgUp = 看更早**（正），与滚轮 / Alt+↑ 同向；以前写成 `-8` 会往底部跑（已修）。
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
        self.needs_draw = true; // 回合事件一定改消息流 / 状态栏
        match event {
            // 回合之外的旁路结果：后台取回的数据（模型列表 / 思考档位 / 索引 / 余额），只改字段
            UiEvent::Models(models) => self.models = models,
            UiEvent::ThinkingLevels(levels) => self.on_thinking_levels(levels),
            UiEvent::FilesIndex(result) => self.on_files_index(result),
            UiEvent::Balance(result) => self.on_balance(result),
            // 扩展 / 面板推来的消息：本来就是一行转手，就地转给管它们的那块
            UiEvent::Notice(text) => self.push_notice(&text),
            UiEvent::Ui(msg) => self.on_ui(msg),
            UiEvent::Retry { key, text, retry } => self.on_retry(key, text, retry),
            UiEvent::RetryDone { key } => self.clear_retry(&key),
            UiEvent::ToolStream { key, chunk } => self.append_tool_stream(&key, &chunk),
            UiEvent::TaskView { md, err } => self.apply_task_view(md, err),
            // 回合内核：模型的一步、手动 `!cmd` 跑完、整轮结束
            UiEvent::Turn(turn) => self.on_turn_step(turn),
            UiEvent::ShellDone(status, body) => self.on_shell_done(status, body),
            UiEvent::TurnDone(result, snapshot) => self.on_turn_done(result, snapshot),
        }
    }

    /// 模型这一侧的单步事件：思考 / 正文增量、工具调用与结果。
    ///
    /// 「模型有响应了 = 重试成功」在每一步都得先结算（`settle_retry`），正文与工具调用
    /// 还要顺带把思考行结算掉 —— 所以这两个收尾都在各自的分支里做，不在外层统一做
    /// （`ToolResult` 就不该重开思考行）。
    fn on_turn_step(&mut self, step: TurnEvent) {
        match step {
            // 会话生命周期事件：TUI 暂不消费（回合结束仍走自己的 `TurnDone`）
            TurnEvent::ReasoningDelta { .. } => self.on_reasoning_delta(),
            TurnEvent::ContentDelta { text } => self.on_content_delta(&text),
            TurnEvent::Answer { text } => self.on_answer(&text),
            TurnEvent::ToolCall { name, arguments } => self.on_tool_call(name, arguments),
            TurnEvent::ToolResult {
                name, text, status, ..
            } => self.on_tool_result(&name, &text, status),
            // 完整消息：消息流是**增量拼**出来的（`ContentDelta` / `ToolCall` / `ToolResult`），
            // 不再消费这条 —— 否则同一段正文会显示两遍。
            TurnEvent::Message { .. } => {}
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
    fn on_tool_call(&mut self, name: String, arguments: String) {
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
        });
    }

    /// 工具结果：结局是结构化的（`Status`）→ 直接映射成界面状态（不嗅文本）。
    fn on_tool_result(&mut self, name: &str, text: &str, status: crate::tools::Status) {
        let status = pane::tool_status_flagged(status);
        Cell::finish_tool(&mut self.transcript.cells, name, status, text);
        self.activity = Activity::Tool {
            since: Instant::now(),
        };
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
        Cell::finish_tool(&mut self.transcript.cells, "bash", status, &body);
    }

    /// 整轮结束：收尾（对话框 / 忙状态 / 尾部空块 / 本地时刻）比结局本身更要紧，
    /// 所以结局只分派给三个小方法，收尾一律在这儿做一遍。
    fn on_turn_done(&mut self, result: Result<String, LlmError>, snapshot: Snapshot) {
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
            Ok(text) if text == crate::cancel::CANCEL_TEXT => self.on_turn_cancelled(),
            Ok(text) => self.on_turn_text(&text),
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
        // 刚花掉一点 token，顺手把余额刷新一下（只在接口确实可用时）
        if self.balance_supported {
            self.spawn_fetch_balance(false);
        }
    }

    /// 用户按了停止：没轮到的工具调用不会有结果事件 → 还挂着 `•` 的行结算成 ⏹。
    fn on_turn_cancelled(&mut self) {
        Cell::cancel_running(&mut self.transcript.cells);
        // 取消成功：历史里已经有一条终止消息（在 session 里写的），这里只提示一下
        self.push_notice("已停止");
    }

    /// 回合正常结束：非流式时正文是由 `Answer` 事件推的，这里只防 “既没流式也没 Answer” 的极端情况。
    fn on_turn_text(&mut self, text: &str) {
        if !text.is_empty()
            && !self
                .transcript
                .cells
                .iter()
                .rev()
                .take(3)
                .any(|c| matches!(c, Cell::Assistant { text: t, .. } if !t.is_empty()))
        {
            Cell::push_assistant_text(&mut self.transcript.cells, text);
        }
    }

    /// 回合失败：错误进消息流，并把「空输入回车 = 重试」置上。
    fn on_turn_failed(&mut self, e: &LlmError) {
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
    fn on_balance(&mut self, result: Result<crate::llm::Balance, LlmError>) {
        match result {
            Ok(balance) => {
                self.balance = status::balance_text(&balance);
                self.balance_supported = true;
            }
            // 拿不到（非 DeepSeek 端点常见）→ À 降级成「不显示」，也不每回合再试
            Err(_) => self.balance_supported = false,
        }
    }

    /// 退避重试：见分支里的两条去处。
    fn on_retry(&mut self, key: String, text: String, retry: Option<crate::ui::Retry>) {
        // 退避重试 + **回合在跑** → 状态栏右下角；其余（扩展的 `ui.progress` / 一轮之外的
        // 后台重试，如余额查询）仍然进消息流，同 `key` 就地更新一个块。
        match retry {
            Some(info) if self.busy => self.show_retry(&key, info),
            _ => self.push_retry(&key, &text),
        }
    }

    /// 思考结算：首个正文/工具/回合结束时把耗时留成一行（太短的不留）。
    fn settle_thought(&mut self) {
        let Some(start) = self.thought_started.take() else {
            return;
        };
        let elapsed = Instant::now().saturating_duration_since(start);
        if elapsed >= THOUGHT_TRACE_MIN {
            self.transcript.cells.push(Cell::Thought(elapsed));
        }
    }

    // ---------------------------------------------------------------- 提交与命令

    fn submit(&mut self) {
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
            if self.pending.is_some() && !self.busy {
                self.start_turn(None);
            }
            return;
        }
        // **命令永远先认**：在 agent 的 tab 里回车是「给那个 agent 递话」，但斜杠命令
        // 是**给 pie 的**，不是话 —— 先递话的话 `/info` / `/send` / `/exit` / `/tab`
        // 全被喂给子 agent，那个 tab 就再也退不出来了（连其它 TUI 命令一起哑掉）。
        if let Some(cmd) = trimmed.strip_prefix('/')
            && palette::is_known_command(trimmed)
        {
            // 回合进行中：**只读命令**照常放行 —— `/task` / `/tab` 就是为这个生的（监控恰恰
            // 那时最需要，它们不拿会话锁）。其余照旧挡回去（唯一的停止入口仍是 `Esc`）。
            // 走 toast 而不是消息流：这是**一次按键没有效果**的即时反馈，不该变成历史里的一行。
            if self.busy && !palette::allowed_while_busy(trimmed) {
                self.toast("回合进行中（按 Esc 停止）", false);
                return;
            }
            self.command(cmd);
            return;
        }
        // 已移除的旧命令（`/stop` `/paste` `/quit`）别当消息发给模型（也别递给孩子 agent），
        // 只提一句改用什么；回合进行中仍旧先挡（一次性反馈走 toast，与其它输入同一个口径）。
        if let Some(hint) = palette::removed_hint(trimmed) {
            if self.busy {
                self.toast("回合进行中（按 Esc 停止）", false);
            } else {
                self.push_notice(hint);
            }
            return;
        }
        // **在 agent 的 tab 里回车 = 给那个 agent 递话**（不是给主 agent 发问）。
        // 放在 `busy` 检查之前：回合跑着的时候恰恰最需要递话，而且这条路不拿会话锁。
        // 走到这里的 `/` 开头就是**普通消息**（粘进来的绝对路径最常见）。
        if let Some(full) = self.active_agent() {
            // tab key = 全名（带前导 `/`）
            self.send_to_tab(&format!("/{full}"), &text);
            return;
        }
        if self.busy {
            // 剩下的就是真·输入：回合进行中一律挡回去（唯一的停止入口仍是 `Esc`）。
            self.toast("回合进行中（按 Esc 停止）", false);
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
        self.start_turn(Some(text));
    }

    /// **在某个 agent 的 tab 里回车**：给那个 agent 递一句话（`agent` = 它的全名）。
    ///
    /// 语义与 `task send` 完全一致（同一个 `send_to`）：池子/账本里的 agent 做存活检查，
    /// 其余别名（`lead` / 兄弟 / 会话 id / 路径）只投递。区别只是这里的 id 已由 tab 给定。
    ///
    /// 投出去的这句话**不马上画进正文区**（那会等它真读到又出现一次）——它先进 `App.outbox`
    /// 的出站队列，画在**面板区**（`› ` + 与用户消息同样的样式）；它读到（轨迹里出现同文本的
    /// user 消息）就从队列里摸掉。
    fn send_to_tab(&mut self, agent: &str, text: &str) {
        self.send_to_tab_from(agent, text, false);
    }

    /// `announce` = 这是 `/send` 发的：消息流里留一行 `send <MSG> -> <id>`（命令行看不见队列，
    /// 得有个回执）；tab 里回车不用（那行已经画在面板区的出站队列里）。
    fn send_to_tab_from(&mut self, agent: &str, text: &str, announce: bool) {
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
        let sessions = self.storage.sessions();
        let tasks: std::sync::Arc<crate::tools::hub::task::Tasks> =
            self.task_state.get_or_init(Default::default);
        // **人**发的：已结束的会重启（`/send`、tab 里回车都是人在键盘上敲的）
        match crate::tools::hub::task::send_ext(
            id,
            text,
            &me,
            Some(&sessions),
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
        let Some(queue) = self.outbox.get(key) else {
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

    /// 收掉当前视图并回对话（`Esc` 在“没活可取消”时的那个出口）。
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

    /// 状态栏那段 `2 running`：每秒算一次（`counts` 只做锁探测，不读轨迹）。
    ///
    /// 段塞进 `status_extra`（与扩展的 `ui.status` 同一条渲染路径），空的时候摘掉。
    /// `/task` 的面板内容。优先用**模型渲染**的表格（格式按项目 `SYSTEM.md` 的约定），
    /// 没有就退回代码渲染的简表（兜底：模型超时 / 没配模型 / 测试里关掉了渲染）。
    ///
    /// 缓存策略是 **stale-while-revalidate**：过期了先把旧表画出来、后台再刷新——
    /// 按一下立刻有东西看，不用盯着“渲染中…”等几秒。
    fn task_panel(
        &mut self,
        tasks: &crate::tools::hub::task::Tasks,
        children: &std::path::Path,
        running_only: bool,
    ) {
        // 面板属于“任务列表”（迟到的模型结果要能刷新它）；`/task all` 不算
        self.info_panel_is_tasks = running_only;
        let fresh = self
            .task_view
            .at
            .is_some_and(|at| at.elapsed() < TASK_VIEW_TTL);
        if running_only && !fresh {
            self.start_task_render(tasks, children);
        }
        // 代码兜底也带一列 `status`（它自己写在黑板上的进度）—— 这样 `/task` 不依赖模型调用
        // 也能看到“到哪一步了”；模型视图只是把它排版得更好看。
        let statuses = self.board_statuses();
        // `/task all` 永远走代码渲染（历史列表不需要模型；也避免它挤掉模型视图）
        let body = if !running_only {
            PanelBody::Lines(self.task_rows(tasks, children, false, &statuses))
        } else {
            match self.task_view.md.clone() {
                Some(md) => {
                    let mut text = self.render_markdown(&md);
                    let foot = if self.task_view.inflight {
                        Some("（模型视图刷新中…）".to_string())
                    } else if let Some(err) = self.task_view.err.clone() {
                        Some(format!("（{err}；按 R 重试）"))
                    } else if !fresh {
                        Some("（旧视图；按 R 刷新）".to_string())
                    } else {
                        None
                    };
                    if let Some(foot) = foot {
                        text.lines
                            .push(Line::from(Span::styled(foot, self.palette.style_faint())));
                    }
                    PanelBody::Rendered(text)
                }
                None => {
                    // 还没有模型视图：先给代码表，别让人对着“渲染中…”干等
                    let mut lines = self.task_rows(tasks, children, true, &statuses);
                    let foot = if self.task_view.inflight {
                        "（模型视图渲染中…；先给代码表）".to_string()
                    } else if let Some(err) = self.task_view.err.clone() {
                        format!("（{err}；按 R 重试）")
                    } else {
                        "（代码视图；`/task` 的模型视图稍后可用）".to_string()
                    };
                    lines.push((foot, 1));
                    PanelBody::Lines(lines)
                }
            }
        };
        self.info_panel = Some((self.input.text().to_string(), body));
    }

    /// 代码渲染的表（`running_only` = 只列在跑的）。超过 20 行折叠 + 提示。
    fn task_rows(
        &self,
        tasks: &crate::tools::hub::task::Tasks,
        children: &std::path::Path,
        running_only: bool,
        statuses: &serde_json::Map<String, serde_json::Value>,
    ) -> Vec<(String, u8)> {
        let mut lines =
            crate::tools::hub::task::snapshot_rows(tasks, children, running_only, statuses);
        const MAX: usize = 20;
        if lines.len() > MAX {
            let total = lines.len();
            lines.truncate(MAX);
            lines.push((format!("…（共 {total} 行；`/task info <id>` 看单个）"), 1));
        }
        lines
    }

    /// 读黑板上 `status.*`（每个 task 自己写的进度）。读不到就空表（不影响表格本身）。
    fn board_statuses(&self) -> serde_json::Map<String, serde_json::Value> {
        // 黑板在**作用域根**（`<ws>/.pie/hub.db`），不是 cwd
        crate::tools::hub::board::statuses(
            &crate::tools::hub::db::path_in(&self.storage.root),
            "status.",
        )
    }

    /// 起一个后台渲染（**不占本会话的回合** → 主 agent 跑着时也能按 `/task`）。
    ///
    /// 守卫：`inflight` 挡住连按（一次只跑一个）；`view_render == false` 时什么都不做
    ///（测试：否则会去跑测试自己的可执行文件）。
    fn start_task_render(
        &mut self,
        tasks: &crate::tools::hub::task::Tasks,
        children: &std::path::Path,
    ) {
        if !self.view_render || self.task_view.inflight {
            return;
        }
        // **事实先算好**（存活要看 `.running` 的锁 —— 那个判断不能让 guest 猜）
        let statuses = self.board_statuses();
        let rows = crate::tools::hub::task::rows_json(tasks, children, true, &statuses);
        self.task_view.inflight = true;
        let tx = self.tx.clone();
        // 格式约定（`SYSTEM.md`）也一并带过去：子进程没有工具，自己读不了文件
        let spec = self.task_view_spec.clone();
        tokio::spawn(async move {
            let (md, err) = match crate::tools::hub::task::render_view(
                &rows,
                spec.as_deref(),
                TASK_VIEW_TIMEOUT,
            )
            .await
            {
                Some(md) => (Some(md), None),
                None => (
                    None,
                    Some("模型视图渲染失败（超时或没有可用模型）".to_string()),
                ),
            };
            let _ = tx.send(UiEvent::TaskView { md, err });
        });
    }

    /// 模型渲染回来了：更新缓存，面板正开着**模型视图**就顺手刷新。
    ///
    /// （`/task all` 那种代码表是 `PanelBody::Lines`，不会被迟到的结果挤掉。）
    fn apply_task_view(&mut self, md: Option<String>, err: Option<String>) {
        self.task_view.inflight = false;
        match md {
            Some(md) => {
                self.task_view.md = Some(md);
                self.task_view.at = Some(Instant::now());
                self.task_view.err = None;
            }
            None => self.task_view.err = err.or(Some("渲染失败".to_string())),
        }
        if self.info_panel.is_some()
            && self.info_panel_is_tasks
            && let Some(md) = self.task_view.md.clone()
        {
            let mut text = self.render_markdown(&md);
            if let Some(err) = self.task_view.err.clone() {
                text.lines.push(Line::from(Span::styled(
                    format!("（{err}）"),
                    self.palette.style_error(),
                )));
            }
            self.info_panel = Some((self.input.text().to_string(), PanelBody::Rendered(text)));
        }
        self.needs_draw = true;
    }

    /// markdown → 渲染好的行（宽度取消息流区域；表格会按它折列）。
    fn render_markdown(&mut self, md: &str) -> ratatui::text::Text<'static> {
        let width = if self.body.width > 0 {
            self.body.width as usize
        } else {
            100
        };
        self.task_view_md.get(md, width).clone()
    }

    fn refresh_task_hint(&mut self, now: Instant) {
        const EVERY: Duration = Duration::from_secs(1);
        if self
            .task_hint_at
            .is_some_and(|t| now.duration_since(t) < EVERY)
        {
            return;
        }
        self.task_hint_at = Some(now);
        let tasks: std::sync::Arc<crate::tools::hub::task::Tasks> =
            self.task_state.get_or_init(Default::default);
        // 只显示**在跑**的：全是 ended 的账本在状态栏上纯占地方（要看全量敲 `/task`）。
        let (_, running, queued) = crate::tools::hub::task::counts(&tasks, &self.task_children);
        let text = (running > 0 || queued > 0).then(|| {
            if queued > 0 {
                // 队列不能隐形成“怎么还没起”：池子上限是用户配的，得看得见
                format!("{running} running · {queued} queued")
            } else {
                format!("{running} running")
            }
        });
        match text {
            Some(t) => {
                self.status_extra.insert("tasks".to_string(), t);
            }
            None => {
                self.status_extra.remove("tasks");
            }
        }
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
            || self.cmd_task(name, arg);
        if !handled {
            self.push_notice(&format!("未知命令：/{name}（/help 看列表）"));
        }
    }

    /// 视图类：`/help` 面板、`/cd` 换目录、`/tab` 换正文区。
    fn cmd_view(&mut self, name: &str, arg: &str) -> bool {
        match name {
            "help" => {
                // 帮助走**面板**（不进消息流）：把输入框变成 `/`，面板就把所有命令连同说明列出来
                // （↑/↓ 翻、Tab 补全、Esc 收起）；非 `/` 的那几个入口作为面板底部一行。
                self.input.set_text("/");
                self.help_panel = true;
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

    /// 模型与上下文：`/model`、`/thinking`、`/compact` —— 都只改**本会话**。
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
                        match s.config.normalized_reasoning_effort() {
                            Some(l) => format!("思考深度 = {l}（仅本会话；默认值见配置文件）"),
                            None => "思考已关闭（仅本会话；默认值见配置文件）".to_string(),
                        }
                    });
                }
            }
            "compact" => {
                let mode = match arg {
                    "tools" => crate::context::CompactMode::Tools,
                    "turns" => crate::context::CompactMode::Turns,
                    _ => crate::context::CompactMode::Auto,
                };
                self.with_session_mut("压缩", move |s| {
                    let stats = s.compact(mode);
                    format!(
                        "已压缩（工具级 {} 条 / 轮次级 {} 轮）{}",
                        stats.tools,
                        stats.turns,
                        stats
                            .skipped
                            .map(|s| format!("（{s}）"))
                            .unwrap_or_default()
                    )
                });
            }
            _ => return false,
        }
        true
    }

    /// 会话自身：报告 / 换窗口 / 清历史 / 落盘 / 余额。
    fn cmd_session(&mut self, name: &str) -> bool {
        match name {
            "status" => self.with_session("状态", |s| s.usage_report()),
            "clear" => {
                // 历史被归档成窗口块了：上一回合的"重试 / 继续"不再有意义
                self.pending = status::Pending::None;
                self.with_session_mut("切换窗口", |s| match s.clear_window() {
                    Ok(n) => {
                        let _ = s.save();
                        // 消息流**不动**（刚归档的东西还能往上翻着看）
                        // 窗口块跟着会话走（`<会话目录>/windows/`），别写死全局路径
                        format!(
                            "已切换新窗口（现有 {n} 个历史窗口块，原文在 {}，可经指针回查）",
                            s.path.join("windows").display()
                        )
                    }
                    Err(e) => format!("切换窗口失败：{e}"),
                })
            }
            "reset" => {
                self.transcript.cells.clear();
                self.body_mut().scroll_to_bottom();
                self.pending = status::Pending::None; // 历史都清了，没东西可接
                self.with_session_mut("清空历史", |s| {
                    s.reset();
                    let _ = s.save();
                    "已清空对话历史（保留 system prompt 与记忆）".to_string()
                });
            }
            "save" => self.with_session_mut("保存", |s| match s.save() {
                Ok(()) => format!("已保存 {}", s.path.display()),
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
        let tasks: std::sync::Arc<crate::tools::hub::task::Tasks> =
            self.task_state.get_or_init(Default::default);
        let children = self.task_children.clone();
        let sub = arg.split_whitespace().next().unwrap_or("");
        match sub {
            // `/task` = 只列在跑的（监控要看“现在”）；`/task all` = 全部。
            "" | "all" => self.task_panel(&tasks, &children, sub.is_empty()),
            // 其余：**手动 spawn**（`/task` 只剩“创建”这一件事；
            // 查/停/递话在 `/info` `/cancel` `/exit` `/send`）
            _ => self.spawn_task(&tasks, &children, arg),
        }
        true
    }

    /// `/task <任务描述>`：不经过模型，直接派一个 subagent。
    fn spawn_task(
        &mut self,
        tasks: &std::sync::Arc<crate::tools::hub::task::Tasks>,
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
        let spec = crate::tools::hub::task::Spawn {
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
            parent: crate::tools::hub::task::logical_id(
                &self.storage.sessions(),
                self.task_children.parent().unwrap_or(&self.task_children),
            ),
        };
        match crate::tools::hub::task::spawn(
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
    /// 数据目录**不动**（启动时定死）。提示词层**跟着切**：cwd 层 = 新目录；项目根在
    /// 没被 `-w` / `Pie::at` 显式指定时，也按新 cwd 往上重找（`project_root_markers`，默认 `.git`）。
    ///
    /// ⚠ **不往会话历史里插说明**：模型看到的是 system prompt 末尾那节「运行时状态」，
    /// 由 `Session::aturn` 每轮现拼（往历史里插一条 system 会被轮次级压缩卷进摘要，模型就瞎了）。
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
        // 数据根**不动**（启动时定死）。但新目录若带 `.pie/`，用户很可能以为切过去了 → 说明白。
        let mut tail = String::new();
        let local = cwd.join(".pie");
        if local.is_dir() && local != self.storage.root {
            tail.push_str(&format!(
                "；数据目录不变，仍用 {}（这个目录有 .pie/，重启 `pie` 才会用它）",
                self.storage.root.display()
            ));
        }
        // 提示词层按新 cwd 重算（项目根没显式指定时一起重找），并把结果说给用户看
        self.with_session_mut("切工作目录", |s| {
            s.resync_after_cd();
            let ws = s
                .config
                .workspace
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "（无项目根，只按 cwd）".to_string());
            let layers: Vec<String> = crate::config::prompt_layers(&s.config)
                .iter()
                .map(|p| p.display().to_string())
                .collect();
            format!(
                "已切换工作目录：{}；项目根：{ws}；提示词层：{}{tail}",
                cwd.display(),
                layers.join(" → ")
            )
        });
        // `@` 补全的索引与补全会话都是按旧 cwd 建的 → 作废，下次用会在新目录重建
        self.file_index = None;
        self.path_session = None;
    }

    /// 回合进行中要读会话：锁被任务占着就提示，别卡住界面。
    fn with_session<F: FnOnce(&Session) -> String>(&mut self, what: &str, f: F) {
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

    fn with_session_mut<F: FnOnce(&mut Session) -> String>(&mut self, what: &str, f: F) {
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
    fn start_turn(&mut self, input: Option<String>) {
        self.busy = true;
        self.snapshot.busy = true;
        // 不管走哪条路，这一回合都已经起手了：「继续 / 重试」提示该收掉
        self.pending = status::Pending::None;
        self.thought_started = None;
        self.activity = Activity::Waiting {
            since: Instant::now(),
        };
        self.body_mut().scroll_to_bottom(); // 回到贴底跟随
        let session = self.session.clone();
        let tx = self.tx.clone();
        // `self.cancel` 就是会话的取消信号（`App::new` 里留的句柄）；`aturn` 开头会 reset 它。
        let (max_steps, stream) = (self.max_steps, self.stream);
        tokio::spawn(async move {
            let mut guard = session.lock().await;
            // `parallel_tools: None` = 跟随 `config.parallel_tools`（TUI 没有覆盖它的入口）；
            // `request_options`：思考深度跟客户端、`response_format` = text，**流式开关在这里**
            let options = crate::llm::RequestOptions::default().with_stream(stream);
            let result = match input {
                Some(text) => guard.aturn(&text, max_steps, None, options).await,
                None => guard.retry(max_steps, None, options).await,
            };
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
        });
        self.busy = true;
        self.snapshot.busy = true;
        self.activity = Activity::Tool {
            since: Instant::now(),
        };
        self.body_mut().scroll_to_bottom(); // 回到贴底跟随
        // 手动 `!cmd` 与回合**共用同一个停止信号**（UI 上只有一个「停」）——所以要先把上一回合
        // 可能留下的取消清掉（这一路径不经 `aturn`，没人替它 reset）。
        self.cancel.reset();
        let cancel = self.cancel.clone();
        let cmd = cmd.to_string();
        self.last_bang = Some(cmd.clone());
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let (status, body) = exec_shell(&cmd, &cancel).await;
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
                    "bash",
                    status,
                    &format!("exit={code}"),
                );
            }
            Err(e) => Cell::finish_tool(&mut self.transcript.cells, "bash", Status::Fail, &e),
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
            (KeyCode::Esc, _) => self.finish_ask(crate::ui::Answer::Cancelled),
            (KeyCode::Enter, _) => {
                let Some(a) = self.asks.front() else { return };
                let answer = if a.ask.is_input() {
                    // 空串也照发：要不要允许空串是 guest 的事（它可以自己再问一遍）。
                    a.buffer.clone()
                } else {
                    let choices = a.ask.choices();
                    let index = a.index.min(choices.len().saturating_sub(1));
                    choices[index].value.clone()
                };
                self.finish_ask(crate::ui::Answer::Value(answer));
            }
            (KeyCode::Up, _) => self.ask_move(-1),
            (KeyCode::Down, _) => self.ask_move(1),
            // 文本输入（单行）：不重用主编辑框那个 `TextArea`（那样得存取草稿，边界一堆）。
            (KeyCode::Char(c), false) => {
                if let Some(a) = self.asks.front_mut().filter(|a| a.ask.is_input()) {
                    a.buffer.push(c);
                    self.needs_draw = true;
                }
            }
            (KeyCode::Backspace, _) => {
                if let Some(a) = self.asks.front_mut().filter(|a| a.ask.is_input()) {
                    a.buffer.pop();
                    self.needs_draw = true;
                }
            }
            _ => {}
        }
    }

    /// `↑`/`↓`：在选项里移动高亮（文本输入时无意义）。
    fn ask_move(&mut self, delta: i32) {
        let Some(a) = self.asks.front_mut() else {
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
    fn finish_ask(&mut self, answer: crate::ui::Answer) {
        if let Some(a) = self.asks.pop_front() {
            let _ = a.reply.send(answer);
            self.needs_draw = true;
        }
    }

    /// 把所有在等的问题一次性撤掉（`Ctrl+C` / 回合结束 / 退出）。
    fn cancel_asks(&mut self) {
        while let Some(a) = self.asks.pop_front() {
            let _ = a.reply.send(crate::ui::Answer::Cancelled);
        }
        self.needs_draw = true;
    }

    /// `Esc`（对话视图）：按优先级依次收面板 / 停回合 / 收选区 / 清输入。
    fn on_escape(&mut self) {
        // 在某个 tab 里：`Esc` 是**两步** —— 有活先停（见 [`Self::cancel_in_tab`]），
        // 停完再按一下就退出去（收掉视图并回对话）。
        if self.tabs.active_key().is_some() {
            if self.cancel_in_tab() {
                return;
            }
            self.close_active_tab();
            return;
        }
        // 在 REPL 画布里：`Esc` 就是「返回对话」（其余 Esc 语义留给对话视图）
        if self.info_panel.is_some() {
            // `/task` 那种一次性信息面板：Esc 收它（与补全面板同一档 —— 第一下只收界面）
            self.info_panel = None;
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
        } else if !self.input.is_empty() {
            self.input.clear();
        }
    }

    /// 在 tab 里按 `Esc`：**有活就先停，停完再按一下就退出去**。返回是否真发出了取消。
    ///
    /// - agent tab（`task:<id>`）：在跑的是**孩子**的回合 → 与 `/cancel` 同一条路（SIGINT；
    ///   它自己的回合循环把这一轮作废，进程不退）。停完这一下**要吭一声**：下一发 `Esc`
    ///   已经没事可停了，那一下就是“退出 tab 回主界面”（见 `View::cancelling`）。
    /// - 其它视图（扩展推的行 / REPL 画布）：没有“那个 agent”，就是主回合 —— 与主界面的
    ///   `Esc` 完全一致（状态栏自己会变成 `Stopping`）。
    ///
    /// `false` = 没活干（孩子已经结束 / 已经被上一发 `Esc` 停过 / 主回合空闲）→ 调用方
    /// 退回“收掉视图”
    fn cancel_in_tab(&mut self) -> bool {
        if let Some(full) = self.active_agent() {
            // 上一发 `Esc` 已经打断过它、之后又没有新动静 → 这一下该退出去了（不再补一发 SIGINT）
            if self.tabs.active().is_some_and(|t| t.stopped()) {
                return false;
            }
            let short = full.rsplit('/').next().unwrap_or(&full).to_string();
            let tasks: std::sync::Arc<crate::tools::hub::task::Tasks> =
                self.task_state.get_or_init(Default::default);
            return match crate::tools::hub::task::signal(
                &short,
                &tasks,
                &self.task_children,
                crate::cancel::SIGINT,
            ) {
                Ok(_) => {
                    if let Some(tab) = self.tabs.active_mut() {
                        tab.mark_stopped();
                    }
                    true
                }
                // 已经结束 / 还在排队：没有可打断的东西 —— 让 `Esc` 照旧退出去
                Err(_) => false,
            };
        }
        if self.busy {
            self.request_stop();
            return true;
        }
        false
    }

    /// 请求停止本回合（`Esc` 触发——这是唯一的停止入口）。
    // ---------------------------------------------------------------- agent 级命令
    //
    // `/info` `/cancel` `/exit` `/send` 四条共用一份解析（`tui::agents::resolve`）：
    // `main` / 绝对 `/会话/…` / 相对（当前 tab 的 agent）/ glob。

    /// 当前 tab 对应的 **agent 全名**；tab 是扩展推的行（`<owner>/<id>`）→ `None`。
    fn active_agent(&self) -> Option<String> {
        let key = self.tabs.active_key()?.to_string();
        let sessions = self.storage.sessions();
        let root = self
            .task_children
            .parent()
            .map(std::path::Path::to_path_buf)
            .unwrap_or_else(|| self.task_children.clone());
        crate::tui::agents::tree(&sessions, &root)
            .into_iter()
            .find(|r| r.display() == key)
            .map(|r| r.full)
    }

    /// 解析用的三个东西：`(sessions 根, 树根会话目录, 当前 agent 的逻辑全名)`。
    fn agents_ctx(&self) -> (PathBuf, PathBuf, String) {
        let sessions = self.storage.sessions();
        let root = self
            .task_children
            .parent()
            .map(std::path::Path::to_path_buf)
            .unwrap_or_else(|| self.task_children.clone());
        let root_full = crate::tools::hub::task::logical_id(&sessions, &root);
        // 当前 tab 是某个 agent（key = 它的全名）→ 就是它；否则主会话
        let me = self.active_agent().unwrap_or_else(|| root_full.clone());
        (sessions, root, me)
    }

    /// 解析 spec（空 = 当前 tab 的 agent），失败时把话说完就走。
    fn resolve_agents(&mut self, spec: &str) -> Option<Vec<crate::tui::agents::AgentRef>> {
        let (sessions, root, me) = self.agents_ctx();
        let root_full = crate::tools::hub::task::logical_id(&sessions, &root);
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
        match crate::tui::agents::resolve(&sessions, &root, &me, &spec) {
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
                self.info_panel = Some((
                    self.input.text().to_string(),
                    PanelBody::Lines(text.lines().map(|l| (l.to_string(), 3)).collect()),
                ));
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
                lines.push((
                    format!(
                        "  用量  {tokens}{} calls · 模型 {}",
                        self.snapshot.calls, self.snapshot.model
                    ),
                    1,
                ));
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
            // task 的详情复用工具那一份（状态 / 耗时 / 任务 / 答复 / usage）
            if !r.is_main {
                let tasks: std::sync::Arc<crate::tools::hub::task::Tasks> =
                    self.task_state.get_or_init(Default::default);
                let children = self.task_children.clone();
                if let Some(text) = crate::tools::hub::task::detail(&tasks, &children, &r.short) {
                    for line in text.lines().skip(1) {
                        lines.push((line.to_string(), 0));
                    }
                }
            }
            // 它的直接子（靠 `parent` 认，磁盘是扁平的）
            let (sessions, root, _) = self.agents_ctx();
            let kids: Vec<crate::tui::agents::AgentRef> =
                crate::tui::agents::tree(&sessions, &root)
                    .into_iter()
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
        self.info_panel = Some((self.input.text().to_string(), PanelBody::Lines(lines)));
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
        let tasks: std::sync::Arc<crate::tools::hub::task::Tasks> =
            self.task_state.get_or_init(Default::default);
        let mut done: Vec<String> = Vec::new();
        for r in &refs {
            match crate::tools::hub::task::signal(
                &r.short,
                &tasks,
                &self.task_children,
                crate::cancel::SIGINT,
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
        let tasks: std::sync::Arc<crate::tools::hub::task::Tasks> =
            self.task_state.get_or_init(Default::default);
        let mut done: Vec<String> = Vec::new();
        for r in &refs {
            match crate::tools::hub::task::signal(
                &r.short,
                &tasks,
                &self.task_children,
                crate::cancel::SIGKILL,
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
        self.send_to_tab_from(&refs[0].display(), text, true);
    }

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

    /// 扩展推来的一条 UI 消息（`crate::ui`）。
    ///
    /// **只改缓存**：真正排版在 `render` 里做（App 每帧从自己这份缓存画，永不回调 guest）。
    /// 唯一的例外是 `Ask`：它要等用户回答，所以进**模态队列**（一次只显示一个）。
    fn on_ui(&mut self, msg: crate::ui::Msg) {
        use crate::ui::Msg;
        match msg {
            Msg::Tab { key, op } => match op {
                crate::ui::TabOp::Open { label } => match self.tabs.get_mut(&key) {
                    // 已存在：只换 label（内容等 `Push`）
                    Some(tab) => tab.set_label(label),
                    None => self.tabs.open(key, TabView::pushed(label, Vec::new())),
                },
                crate::ui::TabOp::Push { lines } => match self.tabs.get_mut(&key) {
                    // 已存在：整份替换（`Push` 的语义；跟文件的 tab 不吃 push）
                    Some(tab) => tab.push_lines(lines),
                    // 没先 open 就 push：按 key 的主干（`<owner>/<id>` 的 id）兜底建一个
                    None => {
                        let label: String =
                            key.rsplit(['/', ':']).next().unwrap_or("?").to_string();
                        self.tabs.open(key, TabView::pushed(label, lines));
                    }
                },
                crate::ui::TabOp::Focus => self.show_tab(&key),
                crate::ui::TabOp::Close => {
                    self.tabs.close(&key);
                    if self.tabs.active_key().is_none() {
                        self.show_chat();
                    }
                }
            },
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
            Msg::Ask { ask, reply } => self.asks.push_back(Asking {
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
    /// **没有 `/tab off`**（2026-12-09 删）：退出 tab 统一走 `Esc`（有活先停，停完再按一下就退出），
    /// 不设第二个入口。同理也没有 `/tab chat`（对话不是 tab）、`/tab close`（扩展那边有自己的
    /// `ui.tab-close`）。
    fn switch_tab(&mut self, arg: &str) {
        let arg = arg.trim();
        // 已移除的子命令：别当一个 agent 名去解析（用户会一头难水），直接告诉他改用什么
        if arg == "off" {
            self.push_notice(
                "`/tab off` 已移除：退出 tab 直接按 Esc（有活先停，停完再按一下就退）",
            );
            return;
        }
        if arg.is_empty() {
            if self.tabs.is_empty() {
                crate::notice::warn(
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
            crate::notice::warn(format!("/tab：{}", list.join(" · ")));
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
        match crate::tui::agents::resolve(&sessions, &root, &me, arg) {
            Ok(refs) if refs.len() == 1 => {
                let r = &refs[0];
                if r.is_main {
                    self.show_chat();
                } else {
                    self.open_agent_tab(r.display(), r.dir.clone());
                }
            }
            Ok(refs) => crate::notice::warn(format!(
                "/tab：`{arg}` 命中 {} 个 agent，写清楚一个（`/info {arg}` 看列表）",
                refs.len()
            )),
            Err(e) => crate::notice::warn(format!("/tab：{e}")),
        }
    }

    fn show_chat(&mut self) {
        self.tabs.set_active(None);
        self.status_extra.remove("ui:tab");
        self.status_extra.remove("follow");
    }

    // ---------------------------------------------------------------- 对话框渲染

    /// 对话框的面板（占的就是 palette 那一格：输入框上方）。
    ///
    /// 形状（与 `palette::panel_lines` 同一套视觉）：
    ///
    /// ```text
    ///   computer_use 问：允许执行这条命令？
    ///   只会删构建产物
    ///
    /// ▸  允许             只这一次
    ///    拒绝
    ///
    /// ↑↓ 选择 · Enter 确认 · Esc 取消
    /// ```
    fn ask_panel_lines(&self) -> Vec<Line<'static>> {
        let Some(a) = self.asks.front() else {
            return Vec::new();
        };
        let accent = Style::default()
            .fg(self.palette.accent)
            .add_modifier(Modifier::BOLD);
        let mut out: Vec<Line<'static>> = Vec::new();
        // 标题带序号：让用户知道后面还有几个（模态队列）。
        let seq = match self.asks.len() {
            0 | 1 => String::new(),
            n => format!(" (1/{n})"),
        };
        out.push(Line::from(vec![
            Span::styled("  ".to_string(), accent),
            Span::styled(format!("{} 问：", a.ask.from), accent),
            Span::styled(format!("{}{seq}", a.ask.prompt), Style::default()),
        ]));
        if let Some(detail) = &a.ask.detail {
            out.push(Line::from(Span::styled(
                format!("  {detail}"),
                self.palette.style_muted(),
            )));
        }
        if a.ask.is_input() {
            // 文本输入：`secret` 只改**显示**（值照常交给 guest）。
            let shown = if a.ask.is_secret() {
                "*".repeat(a.buffer.chars().count())
            } else {
                a.buffer.clone()
            };
            out.push(Line::from(vec![
                Span::styled("  ".to_string(), Style::default()),
                Span::styled(shown, Style::default()),
                Span::styled("▏", accent),
            ]));
            out.push(Line::from(Span::styled(
                "  Enter 确认 · Esc 取消".to_string(),
                self.palette.style_faint(),
            )));
        } else {
            let items: Vec<(String, String)> = a
                .ask
                .choices()
                .into_iter()
                .map(|o| (o.label, o.description.unwrap_or_default()))
                .collect();
            out.extend(palette::panel_lines(&items, a.index, &self.palette));
            out.push(Line::from(Span::styled(
                "  ↑↓ 选择 · Enter 确认 · Esc 取消".to_string(),
                self.palette.style_faint(),
            )));
        }
        out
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
    /// 为什么住 App：id 来自 `SessionState` 的 `Tasks` 槽 + 磁盘扫描，是**动态**的；
    /// palette 那边是纯函数（只认静态命令表与模型/档位）。
    ///
    /// ⚠ **`/task <裸参数>` 是 prompt（手动 spawn）**，所以补全里不列 id —— 否则用户
    /// 会以为敲 id 是"看详情"，实际是把 id 当任务描述发出去。
    /// `/info` `/cancel` `/exit` `/send` 的**第一个参数**：补 agent 名（短名 + 全名都按前缀匹配）。
    ///
    /// 两条纪律：
    /// - **通配字符一出现就停**（`*` `?` `[` `]`）：用户已经在写 pattern，候选只会碍事；
    /// - `/send` 一旦进了正文（token 后面有空格）也停。
    fn agent_arg_completions(&self) -> Option<Vec<(String, String)>> {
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
        let (sessions, root, _) = self.agents_ctx();
        for r in crate::tui::agents::tree(&sessions, &root) {
            if r.is_main {
                continue;
            }
            if !(r.short.starts_with(token) || r.display().starts_with(token)) {
                continue;
            }
            items.push((
                format!("{cmd} {}", r.short),
                format!(
                    "{} · {} · {}",
                    r.display(),
                    r.mode,
                    if r.idle {
                        "idle"
                    } else if r.alive {
                        "running"
                    } else {
                        "已结束"
                    }
                ),
            ));
        }
        items.truncate(24);
        Some(items)
    }

    /// `/tab ` 的补全：**已开的 tab**（含扩展推的 `<owner>/<id>`）+ **树里的 agent**。
    ///
    /// 只补 `/tab`：agent id 是枚举、不是自由文本；`/info` `/cancel` `/send` 那些
    /// 要手写名字（通配 `*`/`**` 也会被补全搅乱）。
    fn tab_completions(&self) -> Option<Vec<(String, String)>> {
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
        // 树里的 agent（按短名/全名都能匹配）
        let (sessions, root, _) = self.agents_ctx();
        for r in crate::tui::agents::tree(&sessions, &root) {
            if r.is_main {
                continue;
            }
            if !(r.short.starts_with(rest) || r.display().starts_with(rest)) {
                continue;
            }
            // 补**短名**（树内唯一、最好打）；全名进描述，需要时照着抄
            items.push((
                format!("/tab {}", r.short),
                format!(
                    "{} · {} · {}",
                    r.display(),
                    r.mode,
                    if r.idle {
                        "idle（cancel 后在等消息）"
                    } else if r.alive {
                        "running"
                    } else {
                        "已结束"
                    }
                ),
            ));
        }
        items.truncate(24);
        Some(items)
    }

    fn completions(&self) -> Completions {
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
            palette::matches(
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
    fn palette_visible(&self) -> bool {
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
    fn enter_accepts_candidate(&self) -> bool {
        if !self.palette_visible() {
            return false;
        }
        let (items, replace_from) = self.completions();
        let index = self.palette_index.min(items.len().saturating_sub(1));
        match replace_from {
            Some(_) => !items[index].0.ends_with('/'),
            None => !palette::is_complete_command(&self.input.text()),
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
            let mut guard = session.lock().await;
            if let Ok(models) = guard.models().await {
                let _ = tx.send(UiEvent::Models(models));
                // 顺手取当前模型的思考档位（服务端 `effort.supported_levels`）
                let _ = tx.send(UiEvent::ThinkingLevels(guard.thinking_levels()));
            }
        });
    }

    /// 后台查一次余额（启动时、每回合结束后、`/balance` 共用）。
    ///
    /// `report` = 用户主动问的（`/balance`）：成败都把话说到（进消息流的 Notice）。
    /// 失败不当错误抛：非 OpenAI 兼容端点大多没这个接口（一般回 404）。
    ///
    /// ⚠ 只借一下会话锁把客户端**克隆**出来：HTTP 请求不占会话锁（否则回合进行中
    /// 查余额会被一个长回合堵住）。
    fn spawn_fetch_balance(&self, report: bool) {
        let session = self.session.clone();
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let llm = session.lock().await.llm.clone();
            let result = llm.fetch_balance().await;
            if report {
                let text = match &result {
                    Ok(balance) => format!("余额：\n{}", status::balance_detail(balance)),
                    Err(e) => format!("余额查询失败：{e}"),
                };
                let _ = tx.send(UiEvent::Notice(text));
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
        let session_dir = self.session.try_lock().ok().map(|s| s.path.clone());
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
        self.body_mut().scroll(delta);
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
    fn show_retry(&mut self, key: &str, info: crate::ui::Retry) {
        self.activity = Activity::Retry {
            since: Instant::now(),
            attempt: info.attempt,
            total: info.total,
            delay: info.delay,
        };
        self.retry_key = Some(key.to_string());
    }

    /// 这串进度结束了（`with_retry` 出口）：撤掉那个块 / 状态栏那格。
    /// **流式输出**：把 `chunk` 追加到那条**正在跑**的工具行正文里（同 `finish_tool` 的匹配口径：
    /// 从后往前找 `name == key` 且 `Running` 的那一行）。
    ///
    /// - 没有在跑的那一行（已经结束 / 没建）→ **静默丢弃**：这不是告警，只是晚到的尾巴；
    /// - 只留尾部 `STREAM_TAIL` 字节：10 分钟的脚本能吐几十 MB，界面只需要“最新一段”
    ///   （全文由工具结束时的那份 body 负责，它自己会落盘/截断）。
    fn append_tool_stream(&mut self, key: &str, chunk: &str) {
        const STREAM_TAIL: usize = 8 * 1024;
        for cell in self.transcript.cells.iter_mut().rev() {
            if let Cell::Tool {
                name,
                status: Status::Running,
                body,
                ..
            } = cell
                && name == key
            {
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
                return;
            }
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

        // 面板的内容（以及它带出的状态同步）要在切布局之前定：它的行数就是面板区的高度
        let mut panel = self.panel_view();
        self.panel_fill(&mut panel);

        // 宽度要传进去：输入框现在是**软换行**的，长行会折成多行、高度跟着长
        // （`Borders::TOP` 不占左右格，所以可用宽 = 整区宽度）。
        let input_height = self.input.desired_height(area.width);
        // 状态行（模型 / 工作目录 / 上下文用量 / 活动指示）在最**下**方——像 codex / claude code
        // 那样当状态栏用：消息流从屏幕第一行开始，底部一整块 chrome（面板 + 输入框 + 状态）。
        let [body, palette_area, input, status_row] = Layout::vertical([
            Constraint::Min(3),
            Constraint::Length(panel.len() as u16),
            Constraint::Length(input_height),
            Constraint::Length(1),
        ])
        .areas(area);

        let now = Instant::now();
        self.sync_tabs(now);
        self.render_body(frame, body);
        if !panel.is_empty() {
            frame.render_widget(Paragraph::new(panel), palette_area);
        }
        self.render_input(frame, input);
        self.render_status(frame, status_row, area.width, now);
        self.paint_toasts(frame, area, input.y, now);
    }

    /// 面板这一帧的**主体**：对话框 / `/task` 信息面板 / 补全候选（三者只有一个赢）。
    ///
    /// 顺手把「输入一变 → 恢复被 `Esc` 收起的补全、收起 `/task` 面板」的状态同步做掉：
    /// 这三件事全都靠上一帧的输入文本判，散在 `render` 里很容易漏掉其中一件。
    fn panel_view(&mut self) -> Vec<ratatui::text::Line<'static>> {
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
        // 一次性信息面板（`/task`）：**输入一变就收起** —— 不用 Esc，也不会顶走消息流。
        if self
            .info_panel
            .as_ref()
            .is_some_and(|(for_input, _)| *for_input != self.input.text())
        {
            self.info_panel = None;
        }
        if !self.asks.is_empty() {
            self.ask_panel_lines()
        } else if let Some((_, body)) = &self.info_panel {
            match body {
                PanelBody::Rendered(text) => text.lines.clone(),
                PanelBody::Lines(lines) => lines
                    .iter()
                    .map(|(text, style)| {
                        let style = match style {
                            2 => self.palette.style_emphasis(self.focused),
                            1 => self.palette.style_muted(),
                            3 | 4 => self.palette.style_error(),
                            _ => self.palette.style_faint(),
                        };
                        ratatui::text::Line::from(ratatui::text::Span::styled(text.clone(), style))
                    })
                    .collect(),
            }
        } else if self.palette_hidden {
            Vec::new()
        } else {
            palette::panel_lines(&matches, self.palette_index, &self.palette)
        }
    }

    /// 面板的**补充行**：`/help` 脚注 / 出站队列 / 文件补全的降级说明（优先级依次降低，
    /// 所以后两条只在面板还空着时才顶上去）。
    fn panel_fill(&mut self, panel: &mut Vec<ratatui::text::Line<'static>>) {
        // `/help` 的脚注：非 `/` 的入口（`@path` / `!cmd` / `!!cmd` / Esc / Ctrl+G）
        if self.help_panel && self.asks.is_empty() && !self.palette_hidden && !panel.is_empty() {
            panel.push(ratatui::text::Line::from(ratatui::text::Span::styled(
                palette::HELP_FOOTER,
                self.palette.style_faint(),
            )));
        }
        if !self.input.text().starts_with('/') {
            self.help_panel = false; // 输入框里没有 `/` 了 → 帮助面板的脚注该收
        }
        // **出站队列**（agent tab 里递出去、还没被它读到的话）：面板空着时占这块。
        // 优先级最低 —— 对话补全 / `@` 文件 / `/task` 面板 / 对话框都比它紧急。
        if panel.is_empty()
            && self.asks.is_empty()
            && let Some(key) = self.tabs.active_key()
        {
            *panel = self.outbox_lines(key);
        }
        // 文件补全的降级说明：只在 `@` 面板开着时补一行
        if self.asks.is_empty()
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
                .render_active(frame, area, &self.palette, self.lean)
        {
            // 正文区归 tab：命中判定（鼠标）算到它头上
            self.body = tab_body;
            self.bar = tab_bar;
        } else {
            self.transcript
                .render(frame, area, &self.palette, self.lean);
            self.body = self.transcript.body;
            self.bar = self.transcript.bar;
        }
    }

    /// 输入框 + 插入符。
    fn render_input(&mut self, frame: &mut Frame, area: Rect) {
        let asking = !self.asks.is_empty();
        // 视图不自造 placeholder（= `None`）：**与主界面保持一致**（`status::hint_text` 那句）。
        let tab_hint: Option<String> = None;
        self.input.set_placeholder(
            &if asking {
                "先回答上面的问题（Esc 取消）".to_string()
            } else {
                tab_hint.unwrap_or_else(|| status::hint_text(self.busy, self.pending).to_string())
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
                self.balance.as_deref(),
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
    /// 返回要提示的一行：此时终端还是 raw mode，写 stderr 会砸花屏幕（见 `crate::notice`），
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
                        // 宽字符（中文等）的后半格 symbol 是空串 → 跳过，不然会拼出“你 好”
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
/// 起进程与收输出都走工具层的同一个出口（[`crate::tools::spawn_shell`] + [`crate::tools::collect`]）：
/// 候选 shell、独立进程组、stderr 归并（`2>&1`）、超时/取消杀组全在那儿。
/// 正文就是命令输出（取消时在后面补一行 `[用户手动终止]`），**不再带 `[exit=…]` 文本**。
async fn exec_shell(cmd: &str, cancel: &Cancel) -> (Status, String) {
    let child = match crate::tools::spawn_shell(cmd, crate::tools::ShellMode::Piped, None) {
        Ok(child) => child,
        Err(e) => return (Status::Fail, format!("启动失败: {e}")),
    };
    match crate::tools::collect(child, None, Some(cancel.clone())).await {
        Ok(crate::tools::Ended::Done {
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
        Ok(crate::tools::Ended::TimedOut { output, secs }) => {
            (Status::Fail, format!("超过 {secs}s 未结束：\n{output}"))
        }
        Ok(crate::tools::Ended::Cancelled { output }) => (
            Status::Cancelled,
            format!("{}\n[{CANCEL_TEXT}]", output.trim_end_matches('\n')),
        ),
        Err(e) => (Status::Fail, format!("等待子进程失败: {e}")),
    }
}

/// `/cd` 的 `~` 展开：`~` / `~/x` → 主目录下；其余原样（相对路径按当前 cwd 解析）。
fn expand_tilde(arg: &str) -> PathBuf {
    if arg == "~" {
        return crate::config::home_dir();
    }
    match arg.strip_prefix("~/") {
        Some(rest) => crate::config::home_dir().join(rest),
        None => PathBuf::from(arg),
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
async fn run_foreground(cmd: &str) -> Result<i32, String> {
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

    let mut child = match crate::tools::spawn_shell(cmd, crate::tools::ShellMode::Foreground, None)
    {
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
            crate::notice::warn(
                "终端没能交给子进程（tcsetpgrp 失败）：Ctrl-C / 窗口变化不会送到它",
            );
        }
        match waited {
            Ok(status) => Ok(crate::tools::exit_code(&status)),
            Err(e) => Err(format!("等待子进程失败: {e}")),
        }
    }

    // 非 unix：没有进程组/termios 这一套，继承终端跑完即可（Windows 的控制台语义天然如此）
    #[cfg(not(unix))]
    match child.wait().await {
        Ok(status) => Ok(crate::tools::exit_code(&status)),
        Err(e) => Err(format!("等待子进程失败: {e}")),
    }
}

fn cwd_text() -> String {
    std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_default()
}

/// 此刻的本地时刻 `YYYY-MM-DD HH:MM`（回合收尾那枚居中时间戳，见 `pane::Cell::Clock`）。
///
/// 复用 [`crate::config::fmt_local`]：换算与格式那边已有用例钉住，不另起一套。
/// 每次现取（不缓存）：它标的是「这一轮答完是几点」，缓存下来就成了启动时间。
fn clock_now() -> String {
    crate::config::fmt_local(crate::config::now().as_secs() as i64)
}

/// 从会话当前状态抓一份状态栏快照（`App::new` / 回合收尾 / 命令改配置后共用）。
///
/// ⚠ 别就地手写 `Snapshot { … }` 字面量：给结构体加字段时漏掉某一处就会**编不过**
/// （2026-09-23 加 `reasoning_effort` 时正好踩到）。字段列表只住在这里。
impl Snapshot {
    fn capture(session: &Session) -> Self {
        Self {
            model: session.config.model.clone(),
            reasoning_effort: session.config.reasoning_effort.clone(),
            cwd: cwd_text(),
            prompt_tokens: session.usage.prompt_tokens,
            budget: session.config.context_budget(),
            calls: session.usage.calls,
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
fn hotkey_input(key: &KeyEvent) -> Option<crate::wasm::KeyInput> {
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
    hotkey_ish.then_some(crate::wasm::KeyInput {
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

#[cfg(test)]
mod tests;
