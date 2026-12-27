//! 正文区的**标签页**：一个 `Tab` 类型 + 一个注册表，`/tab <key>` 是唯一入口，`Esc` 是唯一出口。
//!
//! 为什么要有这层：以前正文区有**三套并列状态**——`Tab::{Chat, Repl}` 那个枚举、`ext_tabs`（扩展推的行）、
//! `follow`（tail 任务轨迹）。三套各自判优先级、各自处理 Esc / 滚轮，`/tab` 又只认扩展那一套。
//! 现在统一成「一个 key → 一个 `Tab`」（REPL 画布已于 2026-12-09 删除：`exec` 工具的结果就是普通工具行）：
//!
//! | key | 内容 |
//! | --- | --- |
//! | agent 全名（`chat-1/c03`） | `follow = Some(..)`：跟着那个子会话的 `session.jsonl` |
//! | `<owner>:<id>` | `follow = None`：扩展 `ui.tab-*` 推来的行 |
//!
//! **对话不是 tab**：它是“家”（`active == None`），拥有输入框 / 历史 / 选区 / 滚动，
//! 塞进注册表只会让生命周期和输入状态纠缠。
//!
//! ## 正文只有一份实现：[`Transcript`]
//!
//! 主界面和每个 tab 的正文都是同一个 `Transcript`（`cells` + 排版缓存 + 滚动 + 拖选 + 滚动条）。
//! 所以「折行 / 滚动条 / 拖选复制」这些能力**只有一份代码**：扩展推来的行也照样折行、能滚、
//! 能拖选复制（以前是另一套：长行截断、不能滚）。`Tab` 只多两样东西：`label`，和
//! “内容是从哪来的”——`follow: Option<Follow>`。

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Instant;

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::widgets::{Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState};

use super::pane::{Cell, Pane as WrapPane};
use super::theme::Palette;

// ---------------------------------------------------------------- 正文（唯一的实现）

/// 一块**可滚动的正文**：主界面与每个 tab 各持有一个，渲染/滚动/选区/滚动条全在这里。
///
/// 几何（`body` / `bar` / `top`）也记在这儿：拖选与滚动条拖动都要把**屏幕坐标**换算成显示行/列，
/// 而那只对“正在画的那一块”有意义。
pub(crate) struct Transcript {
    /// 内容（主界面：消息流；tab：那个子会话的轨迹 / 扩展推来的行）
    pub(crate) cells: Vec<Cell>,
    /// 排版缓存（按 cell 增量重建；宽度 / 简洁模式 / 配色变了才整份重排）
    pane: WrapPane,
    /// 距底部的滚动偏移（0 = 贴底跟随）
    scroll: u16,
    /// 上一帧的正文矩形（**不含**右缘滚动条那一列）
    pub(crate) body: Rect,
    /// 上一帧的滚动条那一列（宽度 0 = 没留）
    pub(crate) bar: Rect,
    /// 上一帧的「顶部显示行」（框选 / 滚动条要它）
    pub(crate) top: u16,
    /// 框选：`(起点, 终点)`，都是 `(绝对显示行, 单元格列)`
    pub(crate) selection: Option<((u16, u16), (u16, u16))>,
    /// 本帧的两个样式（滚动条 thumb / 框选高亮）——渲染入口从 `Palette` 取，别处不自持配色
    thumb_color: ratatui::style::Color,
    selection_style: Style,
}

impl Default for Transcript {
    fn default() -> Self {
        Self {
            cells: Vec::new(),
            pane: WrapPane::default(),
            scroll: 0,
            body: Rect::default(),
            bar: Rect::default(),
            top: 0,
            selection: None,
            thumb_color: ratatui::style::Color::Reset,
            selection_style: Style::default(),
        }
    }
}

impl Transcript {
    /// 画进 `area`（整块正文区，**含**右缘留给滚动条的那一列）。
    ///
    /// 右缘那一列**固定**留出（`width > 2` 时）：排版宽度与“有没有溢出”无关，
    /// 否则内容一长一短会左右抖一列。
    pub(crate) fn render(
        &mut self,
        f: &mut Frame,
        area: Rect,
        pal: &Palette,
        lean: bool,
        live: bool,
    ) {
        self.thumb_color = pal.cancelled;
        self.selection_style = pal.style_selection();
        let bar_w = u16::from(area.width > 2);
        self.bar = Rect {
            x: area.right() - bar_w,
            width: bar_w,
            ..area
        };
        let body = Rect {
            width: area.width - bar_w,
            ..area
        };
        self.pane.layout(&self.cells, pal, body.width, lean, live);
        let total = self.pane.total();
        let bottom = total.saturating_sub(body.height as usize);
        // 内容变短时把偏移夹回可用范围（不然「往上滚了 N 行」会一直留着，得先滚回来才动）
        self.scroll = self.scroll.min(bottom.min(u16::MAX as usize) as u16);
        let offset = bottom.saturating_sub(self.scroll as usize);
        self.top = offset.min(u16::MAX as usize) as u16;
        self.body = body;
        // 只克隆**可见窗口**里的显示行：`pane` 已按 `body.width` 折好行，这里既不用再折
        // （所以不交给 `Paragraph::wrap`），也不用 `Paragraph::scroll` 跳过前 `offset` 行。
        let lines: Vec<ratatui::text::Line<'static>> = self
            .pane
            .iter()
            .skip(offset)
            .take(body.height as usize)
            .map(|r| r.line.clone())
            .collect();
        f.render_widget(Paragraph::new(lines), body);
        self.paint_selection(f);
        self.render_scrollbar(f, total);
    }

    /// 用一批现成的单元格起一块正文（`-r` 回放历史时用）。
    pub(crate) fn with_cells(cells: Vec<Cell>) -> Self {
        Self {
            cells,
            ..Self::default()
        }
    }

    /// 距底滚动偏移（0 = 贴底）——测试、`App::on_escape` 的「回底」分支、
    /// 底部那条 `↓ 还有 N 行 · esc` 提示条都读它。
    pub(crate) fn scroll_value(&self) -> u16 {
        self.scroll
    }

    /// 上一帧真的重排了几条（测试用：验证增量排版没白干）。
    #[cfg(test)]
    pub(crate) fn relaid(&self) -> usize {
        self.pane.relaid()
    }

    /// 折行后的总显示行数（上一帧的排版结果）。
    pub(crate) fn total(&self) -> usize {
        self.pane.total()
    }

    /// 点一下某条显示行：能展开就展开/收起。
    ///
    /// 返回 `true` = 这一点被吃掉了（调用方就不该再当“点击”以外的意思解）。
    ///
    /// 为什么点完就地重排：展开会改行数，而 `top`（顶部显示行）从**文档顶部**算 ——
    /// 不动 `scroll` 的话，展开上面那一条会把正在看的行推走（像在 `less` 里前面插了几行）。
    /// 所以记下“这条 cell 的首行原本在屏幕第几行”，重排后再把它算回原位。
    pub(crate) fn toggle_at(
        &mut self,
        line: u16,
        palette: &Palette,
        width: u16,
        lean: bool,
        live: bool,
    ) -> bool {
        // 行号口径只有一个：`top`（顶部显示行）+ 屏幕内行。
        let at = self.top as usize + line as usize;
        let Some(idx) = self.pane.cell_index_at(at) else {
            return false;
        };
        let anchor = self.first_row_of(idx).saturating_sub(self.top as usize);
        // 本来就贴底（跟看着最新那行）→ 展开后也贴底；否则把被点那行钉在原地。
        let was_bottom = self.scroll == 0;
        let toggled = self
            .cells
            .get_mut(idx)
            .is_some_and(|c| c.toggle_expand(lean, live));
        if !toggled {
            return false;
        }
        self.pane.layout(&self.cells, palette, width, lean, live);
        // 点一下不是选中（否则会留下一个 1 字符的选区，松开时被当成复制）
        self.selection = None;
        if was_bottom {
            self.scroll = 0;
        } else if self.body.height > 0 {
            let height = self.body.height as usize;
            let bottom = self.total().saturating_sub(height);
            let new_top = self.first_row_of(idx).saturating_sub(anchor).min(bottom);
            self.scroll = (bottom - new_top).min(u16::MAX as usize) as u16;
        }
        true
    }

    /// 第 `idx` 条 cell 的首行在**整份文档**里的绝对行号（与 `Pane::cell_index_at` 同一口径）。
    fn first_row_of(&self, idx: usize) -> usize {
        (0..idx).map(|i| self.pane.rows_of(i)).sum()
    }

    /// 往上最多能滚多少行（贴底 = 0）：总显示行数 - 可见高度。
    pub(crate) fn max_scroll(&self) -> u16 {
        self.total()
            .saturating_sub(self.body.height as usize)
            .min(u16::MAX as usize) as u16
    }

    /// 滚历史：`delta` **正 = 往更早处滚**，负 = 往底滚。两端都夹住。
    pub(crate) fn scroll(&mut self, delta: i32) {
        let max = self.max_scroll() as i32;
        self.scroll = (self.scroll as i32 + delta).clamp(0, max) as u16;
    }

    /// 滚到贴底（新内容进来 / 用户发话时把视线拉回最新）。
    pub(crate) fn scroll_to_bottom(&mut self) {
        self.scroll = 0;
    }

    /// 拖动滚动条：把轨道行 `row`（绝对屏幕行）线性映到滚动偏移。
    pub(crate) fn jump_to_row(&mut self, row: u16) {
        let height = self.body.height as usize;
        let total = self.pane.total();
        if height == 0 || total <= height {
            return; // 没溢出：滚动条根本没画
        }
        let y = (row.saturating_sub(self.body.y) as usize).min(height - 1);
        let max_off = total - height;
        let offset = y * max_off / (height - 1).max(1);
        self.scroll = (max_off - offset) as u16;
    }

    /// 屏幕坐标 → 选区的 `(绝对显示行, 单元格列)`；超出正文区域就贴到边上。
    pub(crate) fn cell_at(&self, column: u16, row: u16) -> Option<(u16, u16)> {
        let area = self.body;
        if area.width == 0 || area.height == 0 {
            return None;
        }
        let col = column.saturating_sub(area.x).min(area.width - 1);
        let line = row.saturating_sub(area.y).min(area.height - 1);
        Some((self.top.saturating_add(line), col))
    }

    /// 取走选区文本（不碰剪贴板——这一半是纯逻辑，好测）。空选区返回 `None`。
    pub(crate) fn take_selection_text(&mut self) -> Option<String> {
        let ((r1, c1), (r2, c2)) = self.selection.take()?;
        let ((r1, c1), (r2, c2)) = if (r1, c1) <= (r2, c2) {
            ((r1, c1), (r2, c2))
        } else {
            ((r2, c2), (r1, c1))
        };
        let text = self
            .pane
            .slice_text(r1 as usize, c1 as usize, r2 as usize, c2 as usize);
        (!text.is_empty()).then_some(text)
    }

    /// 画当前视图的滚动条：**只有真的溢出才画**（否则 thumb 会铺满整条轨道，像块实心的）。
    fn render_scrollbar(&self, frame: &mut Frame, total: usize) {
        let (bar, height) = (self.bar, self.body.height);
        if bar.width == 0 || total <= height as usize {
            return;
        }
        // `top` 是「顶部显示行」（满量程 `total - height`），而 ratatui 把 `position` 的满量程当成
        // `content_length - 1`（`thumb_start = position*track/(content-1+viewport)`）——直接传「总行数」
        // 会让分母多算 `height - 1`：滚到底 thumb 只到轨道 `total/(total+height-1)` 处，永远差一截。
        // 改传「可滚位置数」（满量程正好 = 最大偏移 `total - height`）两边才对上。
        let mut state = ScrollbarState::new(total - height as usize + 1)
            .position(self.top as usize)
            .viewport_content_length(height as usize);
        frame.render_stateful_widget(
            Scrollbar::new(ScrollbarOrientation::VerticalRight)
                .thumb_symbol("▐")
                .track_symbol(None) // 只画 thumb（codex / claude code 那种极简风）
                .begin_symbol(None)
                .end_symbol(None)
                .thumb_style(Style::default().fg(self.thumb_color)),
            bar,
            &mut state,
        );
    }

    /// 框选高亮：选中的单元格换成 accent 底 + accent_text 字（同终端选择 / 输入框选中）。
    fn paint_selection(&self, frame: &mut Frame) {
        let Some(((r1, c1), (r2, c2))) = self.selection else {
            return;
        };
        let ((r1, c1), (r2, c2)) = if (r1, c1) <= (r2, c2) {
            ((r1, c1), (r2, c2))
        } else {
            ((r2, c2), (r1, c1))
        };
        let body = self.body;
        let style = self.selection_style;
        let buf = frame.buffer_mut();
        for r in r1..=r2 {
            let Some(line) = r.checked_sub(self.top) else {
                continue;
            };
            if line >= body.height {
                break; // 越往下越不可见，后面都不用画
            }
            let from = if r == r1 { c1 } else { 0 };
            let to = if r == r2 {
                c2.saturating_add(1) // 光标压住的那个单元格也算
            } else {
                body.width
            };
            for x in from..to.min(body.width) {
                buf[(body.x + x, body.y + line)].set_style(style);
            }
        }
    }
}

// ---------------------------------------------------------------- 注册表

/// 一个 tab：一块 [`Transcript`] + 一个短标记 + “内容从哪来”。
pub(crate) struct Tab {
    /// 状态栏 / `/tab` 列表里的短标记（agent 用短名，扩展给什么用什么）
    label: String,
    pub(crate) body: Transcript,
    /// `Some` = 正跟着一个子会话的轨迹（`task:<id>`，要定时读盘、能被 `Esc` 打断）；
    /// `None` = 内容由外部整份推（`ext:<owner>:<id>`，`ui.tab-push` 直接替换）。
    pub(crate) follow: Option<Follow>,
}

/// “正跟着一个子会话”的那点状态。
///
/// 只有两样是推不出来的：目录（比每帧反查 agents 树便宜）、读到第几字节。
/// 其余（id / idle / 待读队列）都从 key、`.idle` 标记、`App.outbox` 现取。
pub(crate) struct Follow {
    pub(crate) dir: PathBuf,
    /// 已读到的字节偏移（只消费完整行）
    pos: u64,
    /// 上次轮询时刻（节流到 200ms，别每帧读盘）
    at: Option<Instant>,
    /// `tool_call_id → 工具行在 `body.cells` 里的下标`。
    ///
    /// 必须**跨轮**保持：这里是逐条读 `session.jsonl` 的（一条消息一次 `append_messages`），
    /// 每次新建映射的话，tool 结果就永远配不上它的调用行 —— 界面上就是
    /// `• bash(命令)` 和 `✓ bash()`（摘要空）成对出现。
    pending: std::collections::HashMap<String, usize>,
}

impl Tab {
    /// 最多留多少条正文行（跟文件的语义是“只看最近的”；多了丢最旧）。
    ///
    /// 比“条数”大得多是因为一条 `custom{exec}` 自己就能占 250 行（代码 200 + 输出 50）；
    /// 设得太小会把**同一条**的头尾拆开（`remove(0)` 从头吃）。
    const MAX_CELLS: usize = 600;
    /// 轮询间隔（别每帧读盘）。
    const EVERY: std::time::Duration = std::time::Duration::from_millis(200);

    /// `task:<id>`：跟着 `dir` 下的 `session.jsonl`。
    ///
    /// `id` 是 agent 的**全名**（`chat-1/c03`，也就是 tab 的 key）；`label` 取最后一段当短名
    /// （状态栏与 `/tab` 列表里显示它）。
    pub(crate) fn agent(id: impl Into<String>, dir: PathBuf) -> Self {
        let id = id.into();
        let label = id.rsplit('/').next().unwrap_or(&id).to_string();
        let mut tab = Self {
            label,
            body: Transcript::default(),
            follow: Some(Follow {
                dir,
                pos: 0,
                at: None,
                pending: std::collections::HashMap::new(),
            }),
        };
        tab.read_new();
        tab
    }

    /// `ext:<owner>:<id>`：扩展推内容（`ui.tab-push` 整份替换）。
    pub(crate) fn pushed(label: impl Into<String>, lines: Vec<pie_core::ui::TabLine>) -> Self {
        let mut tab = Self {
            label: label.into(),
            body: Transcript::default(),
            follow: None,
        };
        tab.push_lines(lines);
        tab
    }

    pub(crate) fn label(&self) -> &str {
        &self.label
    }

    pub(crate) fn set_label(&mut self, label: impl Into<String>) {
        self.label = label.into();
    }

    /// 扩展 `ui.tab-push`：**整份替换**。跟着文件的 tab 不吃 push（那会和孩子写的轨迹打架）。
    pub(crate) fn push_lines(&mut self, lines: Vec<pie_core::ui::TabLine>) {
        if self.follow.is_some() {
            return;
        }
        self.body.cells = lines
            .into_iter()
            .map(|l| Cell::Plain {
                text: l.text,
                style: l.style,
            })
            .collect();
        self.body.scroll_to_bottom();
    }

    /// 定时轮询（读文件）。返回**它刚读到的那几条 user 消息文本** —— `App` 拿它们去清 `outbox`
    /// 里对应的“还没被读到”条目（出站队列的真相现在只有 `App.outbox` 一份）。
    pub(crate) fn poll(&mut self, now: Instant) -> Vec<String> {
        let Some(follow) = &mut self.follow else {
            return Vec::new();
        };
        if follow
            .at
            .is_some_and(|t| now.duration_since(t) < Self::EVERY)
        {
            return Vec::new();
        }
        follow.at = Some(now);
        self.read_new()
    }

    /// 读 `session.jsonl` 的新行，解析成 [`Cell`] 追加。
    fn read_new(&mut self) -> Vec<String> {
        let Some(follow) = &mut self.follow else {
            return Vec::new();
        };
        let path = follow.dir.join(pie_core::entry::FILE);
        let Ok(mut file) = std::fs::File::open(&path) else {
            return Vec::new();
        };
        use std::io::{Read as _, Seek as _, SeekFrom};
        if file.seek(SeekFrom::Start(follow.pos)).is_err() {
            return Vec::new();
        }
        let mut buf = Vec::new();
        if file.read_to_end(&mut buf).is_err() {
            return Vec::new();
        }
        let text = String::from_utf8_lossy(&buf).into_owned();
        let mut read_user: Vec<String> = Vec::new();
        for line in text.split_inclusive('\n') {
            if !line.ends_with('\n') {
                break; // 半行：下次再读
            }
            follow.pos += line.len() as u64;
            let raw = line.trim_end_matches('\n');
            if raw.is_empty() {
                continue;
            }
            let Ok(entry) = serde_json::from_str::<pie_core::entry::Entry>(raw) else {
                continue;
            };
            match entry {
                pie_core::entry::Entry::Message { message, .. } => {
                    if message.role == "user" {
                        read_user.push(message.content_text());
                    }
                    // 逐条也要带上跨轮 `pending`：否则 tool 结果会另起一行（摘要空）
                    Cell::append_messages(&mut self.body.cells, &mut follow.pending, &[message]);
                }
                // **`exec` 的一格**（driver 每跑完一格写一条）：代码首行 + 输出尾巴。
                // 它不进 `messages`（不污染模型上下文），所以只有这里的 tail 看得到 ——
                // 这就是 `/tab exec` 里“这台解释器跑过什么”。
                pie_core::entry::Entry::Custom {
                    custom_type, data, ..
                } if custom_type == "exec" => {
                    // 条目之间空一行（`Cell::Plain` 自己不带尾部空行，见 `pane.rs::end_cell`）
                    if !self.body.cells.is_empty() {
                        self.body.cells.push(Cell::Plain {
                            text: String::new(),
                            style: pie_core::ui::TabStyle::Dim,
                        });
                    }
                    self.body.cells.extend(exec_cells(&data));
                }
                _ => {}
            }
            while self.body.cells.len() > Self::MAX_CELLS {
                self.body.cells.remove(0);
                // `pending` 存的是绝对下标：从头吃掉一条，其余全部左移一格。
                follow.pending.retain(|_, idx| {
                    if *idx == 0 {
                        false
                    } else {
                        *idx -= 1;
                        true
                    }
                });
            }
        }
        read_user
    }
}

/// 一条 `custom{exec}` → 正文行：**代码前 200 行**（多了给一行 `...`）+ **输出尾巴 50 行**
/// （截断时先给一行 `...（前 N 行省略）`）+ 失败时的 `✗ <traceback 末行>`。
///
/// 上限是给“翻看跑到哪了”定的：整段代码/整份输出仍在主消息流那行工具结果里（含落盘指针）。
fn exec_cells(data: &serde_json::Value) -> Vec<Cell> {
    /// 代码最多显示多少行（其余用 `...` 收尾）
    const CODE_LINES: usize = 200;
    /// 输出只显示**尾巴**多少行
    const OUT_LINES: usize = 50;
    const ACCENT: pie_core::ui::TabStyle = pie_core::ui::TabStyle::Accent;
    const DIM: pie_core::ui::TabStyle = pie_core::ui::TabStyle::Dim;

    let text = |key: &str| data.get(key).and_then(serde_json::Value::as_str);
    let mut cells: Vec<Cell> = Vec::new();

    // ① 代码：`» ` 打头，续行两格悬挂缩进
    let code = text("code").unwrap_or_default();
    let code_lines: Vec<&str> = code.lines().collect();
    for (i, line) in code_lines.iter().take(CODE_LINES).enumerate() {
        let prefix = if i == 0 { "» " } else { "  " };
        cells.push(Cell::Plain {
            text: format!("{prefix}{line}"),
            style: ACCENT,
        });
    }
    if code_lines.len() > CODE_LINES {
        cells.push(Cell::Plain {
            text: "  ...".to_string(),
            style: DIM,
        });
    }

    // ② 输出：只留尾巴（截断时先说一句“前面省略了多少”）
    if let Some(out) = text("stdout").filter(|s| !s.trim().is_empty()) {
        let lines: Vec<&str> = out.trim_end().lines().collect();
        let skip = lines.len().saturating_sub(OUT_LINES);
        if skip > 0 {
            cells.push(Cell::Plain {
                text: format!("  ...（前 {skip} 行省略）"),
                style: DIM,
            });
        }
        for line in lines.iter().skip(skip) {
            cells.push(Cell::Plain {
                text: format!("  {line}"),
                style: DIM,
            });
        }
    }

    // ③ 失败：traceback 的最后一行最有信息量
    if data.get("status").and_then(serde_json::Value::as_str) != Some("ok")
        && let Some(err) = text("error").filter(|s| !s.trim().is_empty())
    {
        let last = err.trim_end().lines().last().unwrap_or_default();
        cells.push(Cell::Plain {
            text: format!("  ✗ {last}"),
            style: pie_core::ui::TabStyle::Warn,
        });
    }
    cells
}

/// 注册表：`key → Tab`，外加“现在看哪一块”。
#[derive(Default)]
pub(crate) struct Tabs {
    map: BTreeMap<String, Tab>,
    /// 打开顺序（`/tab` 列表按它）。
    order: Vec<String>,
    /// `None` = 对话。
    active: Option<String>,
}

impl Tabs {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// 打开（或替换）一个 tab。**不自动切过去**（扩展 push 不该抢焦点）。
    pub(crate) fn open(&mut self, key: impl Into<String>, tab: Tab) {
        let key = key.into();
        if self.map.insert(key.clone(), tab).is_none() {
            self.order.push(key);
        }
    }

    pub(crate) fn contains(&self, key: &str) -> bool {
        self.map.contains_key(key)
    }

    pub(crate) fn get(&self, key: &str) -> Option<&Tab> {
        self.map.get(key)
    }

    pub(crate) fn get_mut(&mut self, key: &str) -> Option<&mut Tab> {
        self.map.get_mut(key)
    }

    /// 按完整 key、再按 label 找（用户不用记会话段）。
    pub(crate) fn resolve(&self, want: &str) -> Option<String> {
        if self.map.contains_key(want) {
            return Some(want.to_string());
        }
        self.order
            .iter()
            .find(|k| self.map.get(*k).is_some_and(|t| t.label() == want))
            .cloned()
    }

    pub(crate) fn active_key(&self) -> Option<&str> {
        self.active.as_deref()
    }

    pub(crate) fn active(&self) -> Option<&Tab> {
        self.get(self.active.as_deref()?)
    }

    pub(crate) fn active_mut(&mut self) -> Option<&mut Tab> {
        let key = self.active.clone()?;
        self.map.get_mut(&key)
    }

    /// 切到某个 key（`None` = 回对话）。key 不存在 → `false`。
    pub(crate) fn set_active(&mut self, key: Option<String>) -> bool {
        match &key {
            Some(k) if !self.map.contains_key(k) => false,
            _ => {
                self.active = key;
                true
            }
        }
    }

    /// 关掉某个 key；关的是当前那块 → 回对话。返回是否真的关掉了。
    pub(crate) fn close(&mut self, key: &str) -> bool {
        if self.map.remove(key).is_none() {
            return false;
        }
        self.order.retain(|k| k != key);
        if self.active.as_deref() == Some(key) {
            self.active = None;
        }
        true
    }

    /// 所有 key（按打开顺序）。
    pub(crate) fn keys(&self) -> Vec<&str> {
        self.order
            .iter()
            .filter(|k| self.map.contains_key(*k))
            .map(String::as_str)
            .collect()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// 每帧调一次**当前**那块（跟文件的 tab 读盘）。返回 `(key, 新读到的 user 消息)`。
    pub(crate) fn poll(&mut self, now: Instant) -> Option<(String, Vec<String>)> {
        let key = self.active.clone()?;
        let tab = self.map.get_mut(&key)?;
        Some((key, tab.poll(now)))
    }

    /// 把当前那块画进 `area`。返回 `None` = 当前没有 tab；否则是本次用到的
    /// `(正文矩形, 滚动条那一列)`（鼠标命中判定要用）。
    pub(crate) fn render_active(
        &mut self,
        f: &mut Frame,
        area: Rect,
        pal: &Palette,
        lean: bool,
        live: bool,
    ) -> Option<(Rect, Rect)> {
        let key = self.active.clone()?;
        let tab = self.map.get_mut(&key)?;
        tab.body.render(f, area, pal, lean, live);
        Some((tab.body.body, tab.body.bar))
    }
}
