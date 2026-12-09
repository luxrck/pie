//! 正文区的**标签页**：一个 `View` trait + 一个注册表，`/tab <key>` 是唯一入口。
//!
//! 为什么要有这层：以前正文区有**三套并列状态**——`Tab::{Chat, Repl}`（画布）、
//! `ext_tabs`（扩展推的行）、`follow`（tail 任务轨迹）。三套各自判优先级、各自处理 Esc /
//! 滚轮，`/tab` 又只认扩展那一套。现在统一成「一个 key → 一个 `View`」：
//!
//! | key | 谁 | 内容 |
//! | --- | --- | --- |
//! | `repl` | 内置（`feature = "repl"`） | REPL 画布（见 `app.rs` 的桥接） |
//! | `task:<id>` | 内置 | `tail -f` 那个子会话的 `session.jsonl` |
//! | `ext:<owner>:<id>` | 扩展（`ui.tab-*`） | 宿主缓存的行（`TabLine`） |
//!
//! **对话不是 tab**：它是“家”（`active == None`），拥有输入框 / 历史 / 选区 / 滚动，
//! 塞进注册表只会让生命周期和输入状态纠缠。

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Instant;

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use super::pane::{Cell, Pane as WrapPane};
use super::theme::Palette;

/// 一个按键被谁吃了。
///
/// `Consumed` / `Close` 是给“会自己处理键”的视图留的（tail / 行视图现在都不用）；
/// 现在 Esc 统一由 `App::on_escape` 收。
#[allow(dead_code)]
pub(crate) enum KeyOutcome {
    /// 不认（交给外层继续处理）。
    Ignored,
    /// 吃了（别再看对话的键）。
    Consumed,
    /// `Esc`：回对话（视图**不销毁**；`/tab` 能直接切回来）。
    Close,
}

/// 正文区的一块视图（标签页）。
///
/// 只放“怎么画 + 怎么被操作”；**不碰 App 的其它状态**（palette / 焦点由调用方递进来）。
pub(crate) trait View {
    /// `/tab` 列表与状态栏用的短标记（`repl` / `c03` / `B`）。
    fn label(&self) -> String;
    /// 画正文区整块（自己管滚动）。
    fn render(&mut self, f: &mut Frame, area: Rect, pal: &Palette, lean: bool, focused: bool);
    /// 按键：默认不认。
    fn on_key(&mut self, _key: &crossterm::event::KeyEvent) -> KeyOutcome {
        KeyOutcome::Ignored
    }
    /// 滚轮/点击：返回 `true` = 吃了。
    fn on_wheel(&mut self, _column: u16, _row: u16, _delta: i32) -> bool {
        false
    }
    /// 定时轮询（tail 读文件）；`App` 每帧调一次**当前**那块。
    fn poll(&mut self, _now: Instant) {}
    /// 状态栏那句提示（`None` = 用默认的）。
    fn hint(&self, _busy: bool) -> Option<String> {
        None
    }
    /// **出站队列**：已投递、还没被对方读到的话（画在面板区，`› ` + 与用户消息同样的样式）。
    /// 空 = 这一帧不占面板。
    fn outbox(&self, _pal: &Palette) -> Vec<Line<'static>> {
        Vec::new()
    }
    /// 这个视图能接受“发一条话”吗（能的话 `App` 会把回车从对话抢过来）。
    fn as_tail(&mut self) -> Option<&mut TailTab> {
        None
    }
    /// 出站队列条数（`/info` 要报“还有几条没被读到”）；普通视图 = 0。
    fn pending(&self) -> usize {
        0
    }
    /// 占正文区时要不要把 `body`/`bar` 标成“没有消息流”（纯行视图一般是）。
    fn plain_body(&self) -> bool {
        false
    }
    /// 行视图（`ui.tab-push` 只对它们有意义）；其它视图返回 `None`。
    fn as_lines(&mut self) -> Option<&mut LinesTab> {
        None
    }
}

/// 注册表：`key → 视图`，外加“现在看哪一块”。
#[derive(Default)]
pub(crate) struct Tabs {
    map: BTreeMap<String, Box<dyn View>>,
    /// 打开顺序（`/tab` 列表与将来的 Tab/Shift-Tab 循环按它）。
    order: Vec<String>,
    /// `None` = 对话。
    active: Option<String>,
}

impl Tabs {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// 打开（或替换）一个 tab。**不自动切过去**（扩展 push 不该抢焦点）。
    pub(crate) fn open(&mut self, key: impl Into<String>, view: Box<dyn View>) {
        let key = key.into();
        if self.map.insert(key.clone(), view).is_none() {
            self.order.push(key);
        }
    }

    pub(crate) fn contains(&self, key: &str) -> bool {
        self.map.contains_key(key)
    }

    pub(crate) fn get(&self, key: &str) -> Option<&dyn View> {
        self.map.get(key).map(|v| &**v)
    }

    pub(crate) fn get_mut(&mut self, key: &str) -> Option<&mut Box<dyn View>> {
        self.map.get_mut(key)
    }

    /// 按完整 key、再按 label 找（用户不用记 `ext:` 前缀）。
    pub(crate) fn resolve(&self, want: &str) -> Option<String> {
        if self.map.contains_key(want) {
            return Some(want.to_string());
        }
        self.order
            .iter()
            .find(|k| self.map.get(*k).is_some_and(|v| v.label() == want))
            .cloned()
    }

    pub(crate) fn active_key(&self) -> Option<&str> {
        self.active.as_deref()
    }

    pub(crate) fn active(&self) -> Option<&dyn View> {
        let key = self.active.as_deref()?;
        self.get(key)
    }

    pub(crate) fn active_mut(&mut self) -> Option<&mut Box<dyn View>> {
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

    /// 每帧调一次**当前**那块（tail 读文件、画布取图）。
    pub(crate) fn poll(&mut self, now: Instant) {
        if let Some(v) = self.active_mut() {
            v.poll(now);
        }
    }

    /// 把当前那块画进 `area`。返回是否真画了（`false` = 当前没有 tab）。
    pub(crate) fn render_active(
        &mut self,
        f: &mut Frame,
        area: Rect,
        pal: &Palette,
        lean: bool,
        focused: bool,
    ) -> bool {
        let Some(key) = self.active.clone() else {
            return false;
        };
        let Some(view) = self.map.get_mut(&key) else {
            self.active = None;
            return false;
        };
        view.render(f, area, pal, lean, focused);
        true
    }
}

// ---------------------------------------------------------------- 内置视图

/// 扩展 tab（`ui.tab-*` 推来的）：只存**宿主缓存的行**，按可见高度取尾部（长行截断）。
pub(crate) struct LinesTab {
    /// 状态栏上的短标记（扩展给的名字）。
    label: String,
    /// 全量行（**整份替换**，不是增量）。
    lines: Vec<crate::ui::TabLine>,
}

impl LinesTab {
    pub(crate) fn new(label: impl Into<String>, lines: Vec<crate::ui::TabLine>) -> Self {
        Self {
            label: label.into(),
            lines,
        }
    }

    pub(crate) fn label_mut(&mut self) -> &mut String {
        &mut self.label
    }

    /// 整份替换（`TabPush` 的语义）。
    pub(crate) fn set_lines(&mut self, lines: Vec<crate::ui::TabLine>) {
        self.lines = lines;
    }
}

impl View for LinesTab {
    fn label(&self) -> String {
        self.label.clone()
    }

    fn render(&mut self, f: &mut Frame, area: Rect, pal: &Palette, lean: bool, focused: bool) {
        let _ = lean;
        let height = area.height as usize;
        let start = self.lines.len().saturating_sub(height);
        let lines: Vec<Line<'static>> = self.lines[start..]
            .iter()
            .map(|l| {
                let style = match l.style {
                    1 => pal.style_muted(),
                    2 => pal.style_emphasis(focused),
                    3 | 4 => pal.style_error(),
                    _ => Style::default(),
                };
                Line::from(Span::styled(l.text.clone(), style))
            })
            .collect();
        f.render_widget(Paragraph::new(lines), area);
    }

    fn plain_body(&self) -> bool {
        true
    }

    fn as_lines(&mut self) -> Option<&mut LinesTab> {
        Some(self)
    }
}

/// `tail -f` 一个 task 的轨迹（`session.jsonl`）：只读那个文件，渲染成人类可读的行。
///
/// 走 `Cell::from_messages`（与主界面回放同一套）—— 折行、markdown、工具行、配色
/// 与消息流**完全一样**，不需要第二套渲染。
pub(crate) struct TailTab {
    /// task id（= key `task:<id>` 里那一段；发消息要用）
    id: String,
    dir: PathBuf,
    /// 已读到的字节偏移（只消费完整行）。
    pos: u64,
    /// 已经解析成消息的轨迹。
    cells: Vec<Cell>,
    /// 排版缓存（按当前宽度折行、增量重建）。
    pane: WrapPane,
    /// 上次轮询的时刻（节流到 200ms，别每帧读盘）。
    at: Option<Instant>,
    /// 离底行数（0 = 贴底跟随）。
    scroll: u16,
    /// **出站队列**：已投递、还没被它读到的话。
    ///
    /// 它就是面板区那几行“待读”的来源：读到一条→从这摆一条（同一句文本），
    /// 所以**不需要“回显 + 去重”**——画布里只会出现真实那一条。
    pending: Vec<String>,
    /// **被 cancel 之后在等消息**（`.idle` 标记）：`poll` 时算，别每帧开文件。
    ///
    /// （原来还有个 `alive`，只服务“已结束所以没人读”那条告警；现在给已结束的 agent
    /// 发消息会重启它，那条告警等于说谎，连字段一起删了。）
    idle: bool,
}

impl TailTab {
    /// 最多留多少条消息（tail 的语义是"只看最近的"；多了丢最旧）。
    const MAX_CELLS: usize = 200;
    /// 轮询间隔。
    const EVERY: std::time::Duration = std::time::Duration::from_millis(200);
    /// 面板最多同时显示几条待读（多了只给汇总）。
    const MAX_OUTBOX: usize = 3;

    pub(crate) fn new(id: String, dir: PathBuf) -> Self {
        let mut t = Self {
            id,
            dir,
            pos: 0,
            cells: Vec::new(),
            pane: WrapPane::default(),
            at: None,
            scroll: 0,
            pending: Vec::new(),
            idle: false,
        };
        t.poll(Instant::now());
        t
    }

    /// 记一条“刚递出去的话”（`App::submit` 在 `send_to` 成功后调）。
    pub(crate) fn submit_pending(&mut self, text: impl Into<String>) {
        self.pending.push(text.into());
    }

    /// 把待读队列整份取走（收掉视图时暂存到 `App.outbox`）。
    pub(crate) fn take_pending(&mut self) -> Vec<String> {
        std::mem::take(&mut self.pending)
    }

    /// 重新打开同一个 agent 时把暂存还回来。
    pub(crate) fn restore_pending(&mut self, pending: Vec<String>) {
        self.pending = pending;
    }

    /// 它读到了（轨迹里出现了同文本的 user 消息）→ 从待读里摘掉一条。
    fn mark_read(&mut self, text: &str) {
        if let Some(index) = self.pending.iter().position(|p| p == text) {
            self.pending.remove(index);
        }
    }

    fn read_new(&mut self) {
        let path = self.dir.join(crate::entry::FILE);
        let Ok(mut file) = std::fs::File::open(&path) else {
            return;
        };
        use std::io::{Read as _, Seek as _, SeekFrom};
        if file.seek(SeekFrom::Start(self.pos)).is_err() {
            return;
        }
        let mut buf = Vec::new();
        if file.read_to_end(&mut buf).is_err() {
            return;
        }
        let text = String::from_utf8_lossy(&buf).into_owned();
        for line in text.split_inclusive('\n') {
            if !line.ends_with('\n') {
                break; // 半行：下次再读
            }
            self.pos += line.len() as u64;
            let raw = line.trim_end_matches('\n');
            if raw.is_empty() {
                continue;
            }
            let Ok(entry) = serde_json::from_str::<crate::entry::Entry>(raw) else {
                continue;
            };
            if let crate::entry::Entry::Message { message, .. } = entry {
                // 它把 inbox 里的话读进去了 → 面板上那条“待读”可以撤了
                if message.role == "user" {
                    let text = message.content_text();
                    self.mark_read(&text);
                }
                self.cells.extend(Cell::from_messages(&[message]));
            }
            while self.cells.len() > Self::MAX_CELLS {
                self.cells.remove(0);
            }
        }
    }

    fn max_scroll(&self, height: usize) -> u16 {
        self.pane
            .total()
            .saturating_sub(height)
            .min(u16::MAX as usize) as u16
    }
}

impl View for TailTab {
    /// 状态栏/`/tab` 列表里的短标记 = 名字的最后一段（`chat-1/a1` → `a1`）。
    fn label(&self) -> String {
        self.id.rsplit('/').next().unwrap_or(&self.id).to_string()
    }

    fn render(&mut self, f: &mut Frame, area: Rect, pal: &Palette, lean: bool, focused: bool) {
        let _ = focused;
        // 与消息流**同一套排版**（`WrapPane` 折行 + 增量重建），只是数据源是子会话。
        self.pane.layout(&self.cells, pal, area.width, lean);
        let total = self.pane.total();
        let bottom = total.saturating_sub(area.height as usize);
        self.scroll = self.scroll.min(bottom.min(u16::MAX as usize) as u16);
        let offset = bottom.saturating_sub(self.scroll as usize);
        let lines: Vec<Line<'static>> = self
            .pane
            .iter()
            .skip(offset)
            .take(area.height as usize)
            .map(|r| r.line.clone())
            .collect();
        f.render_widget(Paragraph::new(lines), area);
    }

    fn on_wheel(&mut self, _column: u16, _row: u16, delta: i32) -> bool {
        let max = self.max_scroll(self.pane.total().max(1)) as i32;
        let _ = max;
        // 贴底跟随 = 0；向上滚 = 变大。
        self.scroll = (self.scroll as i32 + delta).clamp(0, u16::MAX as i32) as u16;
        true
    }

    fn poll(&mut self, now: Instant) {
        if self.at.is_some_and(|t| now.duration_since(t) < Self::EVERY) {
            return;
        }
        self.at = Some(now);
        self.read_new();
        self.idle = crate::tools::hub::task::idle_marker(&self.dir);
    }

    fn hint(&self, _busy: bool) -> Option<String> {
        // **不自造 placeholder**：输入框就是主界面那一个（`⏎ 发送 · …`），
        // 在哪个 tab 由状态栏的 `[短名]` 标记说明 —— 两处都在说“你在跟谁说话”只会重复。
        None
    }

    fn outbox(&self, pal: &Palette) -> Vec<Line<'static>> {
        if self.pending.is_empty() {
            return Vec::new();
        }
        let mut out: Vec<Line<'static>> = Vec::new();
        let start = self.pending.len().saturating_sub(Self::MAX_OUTBOX);
        for text in &self.pending[start..] {
            // 与消息流里的用户输入**同一套视觉**（`› ` 亮色 + `style_user`）
            out.push(Line::from(vec![
                Span::styled(
                    "› ",
                    Style::default()
                        .fg(pal.accent)
                        .add_modifier(ratatui::style::Modifier::BOLD),
                ),
                Span::styled(text.clone(), pal.style_user()),
            ]));
        }
        let hidden = start;
        // **没有“已结束所以没人读”这一档**：给已结束的 agent 发消息会重启它（见 `send_to_tab`），
        // 所以队列只有“还没被读到”一种含义 —— 真正丢了话是异常（它跑崩了），不该在这里许诺。
        let (note, style) = if hidden > 0 {
            (
                format!(
                    "…另有 {hidden} 条（共 {} 条待 {} 读到）",
                    self.pending.len(),
                    self.id
                ),
                pal.style_faint(),
            )
        } else {
            (
                format!("待 {} 读到（它下一步生效）", self.id),
                pal.style_faint(),
            )
        };
        out.push(Line::from(Span::styled(note, style)));
        out
    }

    fn as_tail(&mut self) -> Option<&mut TailTab> {
        Some(self)
    }

    fn pending(&self) -> usize {
        self.pending.len()
    }
}
