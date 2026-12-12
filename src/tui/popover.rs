//! **popover**：输入框上方那块「用完就收」的区域 —— 它的**实例**与渲染。
//!
//! 为什么叫 popover：它挂在输入框上、临时展开（候选 / 选项 / 快照），
//! 输入一变、`Esc`、或答完就收 —— 和 Web / iOS 里 popover 的语义逐字对得上。
//!
//! 里面是两层东西：
//!   - **实例**（[`Popover`] + [`Popovers`]）：可以**叠放**的「一块你在看的东西」——
//!     关掉栈顶，下面那个自动回来（`Info` 在下、`Ask` 在上）；每个实例自己记 `scroll`。
//!   - **候选列表的渲染**（[`list_lines`]）：补全候选与对话框选项共用的一份排版
//!     （高亮项、滚动窗口、说明的折行）。
//!
//! 补全候选**不是**实例：它每帧现算（`App::completions`），没有「打开 / 关闭」的生命周期，
//! 只是「栈空时的默认内容」。

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::theme::Palette;

/// 面板一次最多显示几项（**滚动窗口**：窗跟高亮走，见 [`list_lines`]）。
pub const MAX_SHOWN: usize = 12;

/// 说明文字按**显示宽度**折行（一个汉字 2 列）。
///
/// 不折的后果是 `Paragraph` 把超出的部分**直接裁掉**（它没开 `Wrap`）——
/// `/task` 那条描述就是这么被切碎成“…别的动”的。
///
/// ⚠ 可用宽度再小也**不设下限**：宁可窄终端上一个字一行，也不要让整段被裁掉。
fn wrap_desc(text: &str, avail: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut w = 0usize;
    for ch in text.chars() {
        let cw = crate::tui::pane::char_width(ch);
        if w + cw > avail && !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
            w = 0;
        }
        cur.push(ch);
        w += cw;
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// 面板内容：最多 `MAX_SHOWN` 行（高亮项带 `▸` 前缀 + 亮色），放不下的折成一行提示。
///
/// 高亮项一定在窗口里：`index` 超过 `MAX_SHOWN` 时窗口**跟着高亮走**（尽量居中，贴边就贴住），
/// 行数恒为 `shown`（面板高度不跳），每行只取 `matches[start..end]` 里真正的那几项。
pub fn list_lines(
    matches: &[(String, String)],
    index: usize,
    palette: &Palette,
    width: usize,
) -> Vec<Line<'static>> {
    let mut out: Vec<Line<'static>> = Vec::new();
    if matches.is_empty() {
        return out;
    }
    let index = index.min(matches.len() - 1);
    let shown = matches.len().min(MAX_SHOWN);
    // ⚠ 两条边界都不能想当然：`saturating_sub` 防「前面不够扣」（`index < shown/2` 时
    // usize 下溢会 panic）；`.min(n - shown)` 防窗口越过后尾（shown ≤ n，所以不会反向溢出）。
    // 别用「以 index 为中心、两边各摊一份」那种算法：那样窗口长会变成 2×shown，
    // 高亮反而被 `take(shown)` 截掉。
    let start = index.saturating_sub(shown / 2).min(matches.len() - shown);
    let end = start + shown;
    for (offset, (cmd, desc)) in matches[start..end].iter().enumerate() {
        let (mark, style_cmd, style_desc) = if start + offset == index {
            (
                "▸ ",
                Style::default()
                    .fg(palette.accent)
                    .add_modifier(Modifier::BOLD),
                palette.style_muted(),
            )
        } else {
            ("  ", palette.style_muted(), palette.style_faint())
        };
        // 说明为空就不画那截 ` — `（文件路径候选多数不带说明）
        let mut spans = vec![
            Span::styled(mark.to_string(), style_cmd),
            Span::styled(format!("{cmd} "), style_cmd),
        ];
        if desc.is_empty() {
            out.push(Line::from(spans));
            continue;
        }
        // 说明**按显示宽度折行**，续行缩进对齐到说明的起始列（`▸ /task — ` 那么宽）。
        // 注意这里**不解析 markdown**（面板是纯文本）：描述里写 `**` / 反引号会原样显示。
        let head: String = format!("{mark}{cmd} — ");
        let head_w: usize = head.chars().map(crate::tui::pane::char_width).sum();
        let avail = width.saturating_sub(head_w).max(1);
        let chunks = wrap_desc(desc, avail);
        let (first, rest) = chunks.split_first().expect("desc 非空就有至少一段");
        spans.push(Span::styled(format!("— {first}"), style_desc));
        out.push(Line::from(spans));
        for chunk in rest {
            out.push(Line::from(vec![
                Span::raw(" ".repeat(head_w)),
                Span::styled(chunk.clone(), style_desc),
            ]));
        }
    }
    out
}

// ================================================================ 叠放的内容实例

/// 一块可以叠在输入框上方的内容实例。
///
/// **后进先出**：关掉栈顶，下面那个自动回到可见（`/task` 列表被 `ui.ask` 盖住 →
/// 答完又回来，**滚动位置也还在** —— 每个实例自己记 `scroll`）。
///
/// 为什么只有这两个变体：补全候选**不是**实例 —— 它是每帧现算的（`App::completions`），
/// 没有「打开 / 关闭」的生命周期，只是「栈空时的默认内容」。
pub(crate) enum Popover {
    Ask(AskState),
    Info(InfoState),
}

/// 扩展提问：一个**模态队列**（同批工具各问一个，一次只问一个，答完下一个顶上）。
pub(crate) struct AskState {
    pub(crate) queue: std::collections::VecDeque<Asking>,
    pub(crate) scroll: usize,
}

/// 一次性快照（`/task` / `/info`）。
pub(crate) struct InfoState {
    /// 触发它的输入 —— **输入一变就失效**（不用 Esc 也能收）。
    pub(crate) for_input: String,
    pub(crate) body: Body,
    /// 是不是 `/task` 的任务列表（迟到的模型结果要能刷新它）。
    pub(crate) is_tasks: bool,
    /// 渲染后附在**末尾**的一行提示（“（旧视图；按 `R` 刷新）”这类）。
    ///
    /// 为什么不住 `Body` 里：它是**渲染后**的行（要带配色），而 `Body` 只存原始数据。
    pub(crate) foot: Option<String>,
    /// 这条内容自己的 markdown 缓存 —— 宽度变了要重渲（存在 `Rendered(Text)` 里就做不到）。
    pub(crate) md: crate::tui::markdown::MarkdownCache,
    pub(crate) scroll: usize,
}

/// 内容**只存原始数据**，渲染在 [`InfoState::lines`] 里做（带着缓存）。
pub(crate) enum Body {
    /// 代码生成的行：`(文本, 样式档 0 plain / 1 dim / 2 accent / 3 warn / 4 error)`
    Lines(Vec<(String, u8)>),
    /// 原始 markdown
    Markdown(String),
}

/// 要提给用户回答的一问（跨 `ui::ask` 的那条通道）。
///
/// ⚠ 从队列里掉出来的每一条都**必须**回一个 `Answer` —— 回收站里没发回执 = guest 永远挂着。
pub(crate) struct Asking {
    pub(crate) ask: crate::ui::Ask,
    pub(crate) reply: std::sync::mpsc::Sender<crate::ui::Answer>,
    /// `select` / `confirm` 的高亮下标（`options` 为空时无意义）。
    pub(crate) index: usize,
    /// 文本输入的缓冲（`input` 用；单行，不走主编辑框的 `TextArea`）。
    pub(crate) buffer: String,
}

impl InfoState {
    /// 这块内容的行（按 `width` 渲染 markdown，末尾拼上 [`Self::foot`]）。
    fn lines(&mut self, width: usize, palette: &Palette) -> Vec<Line<'static>> {
        let mut out: Vec<Line<'static>> = match &self.body {
            Body::Lines(lines) => lines
                .iter()
                .map(|(text, style)| {
                    let style = match style {
                        2 => palette.style_emphasis(true),
                        1 => palette.style_muted(),
                        3 | 4 => palette.style_error(),
                        _ => palette.style_faint(),
                    };
                    Line::from(Span::styled(text.clone(), style))
                })
                .collect(),
            Body::Markdown(md) => {
                // clone 一次避开「`self.md` 可变借 + `self.body` 不可变借」的冲突；
                // markdown 文本通常不大，且缓存命中的是渲染结果（不是它）。
                let md = md.clone();
                self.md.get(&md, width).lines.clone()
            }
        };
        if let Some(foot) = &self.foot {
            out.push(Line::from(Span::styled(
                foot.clone(),
                palette.style_faint(),
            )));
        }
        out
    }
}

impl AskState {
    /// 当前在问的那一条。
    fn front(&self) -> Option<&Asking> {
        self.queue.front()
    }

    fn lines(&self, width: usize, palette: &Palette) -> Vec<Line<'static>> {
        let Some(a) = self.front() else {
            return Vec::new();
        };
        let accent = Style::default()
            .fg(palette.accent)
            .add_modifier(Modifier::BOLD);
        let mut out: Vec<Line<'static>> = Vec::new();
        // 标题带序号：让用户知道后面还有几个（模态队列）。
        let seq = match self.queue.len() {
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
                palette.style_muted(),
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
                palette.style_faint(),
            )));
        } else {
            let items: Vec<(String, String)> = a
                .ask
                .choices()
                .into_iter()
                .map(|o| (o.label, o.description.unwrap_or_default()))
                .collect();
            out.extend(list_lines(&items, a.index, palette, width));
            out.push(Line::from(Span::styled(
                "  ↑↓ 选择 · Enter 确认 · Esc 取消".to_string(),
                palette.style_faint(),
            )));
        }
        out
    }
}

/// 关掉栈顶的是什么。
///
/// `Ask` 返回被取消的那一条 —— **调用方务必给它回 `Answer::Cancelled`**
/// （不回 → guest 永远阻塞在 `ask` 里）。
pub(crate) enum Closed {
    Nothing,
    Ask(Asking),
    Info,
}

/// 叠放容器：**`Info` 在下、`Ask` 在上**（`Ask` 是模态，永远压在最顶）。
///
/// 不变量只有一条：`layers` 里若两者都有，`Ask` 一定在 `Info` 之后。
#[derive(Default)]
pub(crate) struct Popovers {
    layers: Vec<Popover>,
}

impl Popovers {
    pub(crate) fn is_empty(&self) -> bool {
        self.layers.is_empty()
    }

    /// 有对话框在等吗（`App::on_key` 靠它决定键盘归谁）。
    pub(crate) fn asking(&self) -> bool {
        self.layers.iter().any(|l| matches!(l, Popover::Ask(_)))
    }

    /// 对话框队列里还有几个（**测试**与将来的状态栏用）。
    #[cfg(test)]
    pub(crate) fn ask_len(&self) -> usize {
        self.asking_state().map(|s| s.queue.len()).unwrap_or(0)
    }

    fn ask_mut(&mut self) -> Option<&mut AskState> {
        self.layers.iter_mut().find_map(|l| match l {
            Popover::Ask(s) => Some(s),
            _ => None,
        })
    }

    /// [`Self::ask_mut`] 的只读版。
    pub(crate) fn asking_state(&self) -> Option<&AskState> {
        self.layers.iter().find_map(|l| match l {
            Popover::Ask(s) => Some(s),
            _ => None,
        })
    }

    pub(crate) fn asking_state_mut(&mut self) -> Option<&mut AskState> {
        self.ask_mut()
    }

    /// 推一条提问：已有 `Ask` 层就排队，否则**压到最顶**。
    pub(crate) fn push_ask(&mut self, a: Asking) {
        match self.ask_mut() {
            Some(s) => s.queue.push_back(a),
            None => self.layers.push(Popover::Ask(AskState {
                queue: [a].into(),
                scroll: 0,
            })),
        }
    }

    /// 取走队首（答完 / 取消之后调）；队空时把 `Ask` 层也拆了。
    pub(crate) fn pop_ask(&mut self) -> Option<Asking> {
        let (got, empty) = match self.ask_mut() {
            Some(s) => {
                let a = s.queue.pop_front();
                (a, s.queue.is_empty())
            }
            None => (None, false),
        };
        if empty {
            self.layers.retain(|l| !matches!(l, Popover::Ask(_)));
        }
        got
    }

    /// 显示一个信息面板：**替换已有的**（敲两次 `/task` 是刷新，不是叠两层），
    /// 没有就插到「最上面那个 `Ask` 之下」。
    pub(crate) fn show_info(&mut self, i: InfoState) {
        if let Some(slot) = self
            .layers
            .iter_mut()
            .find(|l| matches!(l, Popover::Info(_)))
        {
            *slot = Popover::Info(i);
            return;
        }
        let at = self
            .layers
            .iter()
            .position(|l| matches!(l, Popover::Ask(_)))
            .unwrap_or(self.layers.len());
        self.layers.insert(at, Popover::Info(i));
    }

    /// 栈里那个信息面板（迟到的模型结果要写回它）。
    pub(crate) fn info_mut(&mut self) -> Option<&mut InfoState> {
        self.layers.iter_mut().find_map(|l| match l {
            Popover::Info(s) => Some(s),
            _ => None,
        })
    }

    /// 栈里那个信息面板的内容（`/task` 的 `R` 键要判“是不是 markdown 视图”）。
    pub(crate) fn info_body(&self) -> Option<&Body> {
        self.layers.iter().find_map(|l| match l {
            Popover::Info(s) => Some(&s.body),
            _ => None,
        })
    }

    /// 栈里那个信息面板（只读）—— **测试**用。
    #[cfg(test)]
    pub(crate) fn info(&self) -> Option<&InfoState> {
        self.layers.iter().find_map(|l| match l {
            Popover::Info(s) => Some(s),
            _ => None,
        })
    }

    /// `Esc`：收**栈顶**那一层。
    pub(crate) fn close_top(&mut self) -> Closed {
        match self.layers.last() {
            None => Closed::Nothing,
            Some(Popover::Info(_)) => {
                self.layers.pop();
                Closed::Info
            }
            // `Ask` 一定在最后（见类型注释的不变量）
            Some(Popover::Ask(_)) => match self.pop_ask() {
                Some(a) => Closed::Ask(a),
                None => {
                    self.layers.retain(|l| !matches!(l, Popover::Ask(_)));
                    Closed::Nothing
                }
            },
        }
    }

    /// 输入变了：信息面板**自己失效**（不用 Esc）；对话框不动（模态，输入框本来就被它占着）。
    pub(crate) fn on_input(&mut self, text: &str) {
        let stale = self
            .layers
            .iter()
            .any(|l| matches!(l, Popover::Info(i) if i.for_input != text));
        if stale {
            self.layers.retain(|l| !matches!(l, Popover::Info(_)));
        }
    }

    /// 滚栈顶。`delta` 与正文滚动同一个口径：**正 = 往上看更早的**。
    pub(crate) fn scroll_by(&mut self, delta: i32) {
        let scroll = match self.layers.last_mut() {
            Some(Popover::Ask(s)) => &mut s.scroll,
            Some(Popover::Info(s)) => &mut s.scroll,
            None => return,
        };
        *scroll = if delta >= 0 {
            scroll.saturating_sub(delta as usize)
        } else {
            scroll.saturating_add(delta.unsigned_abs() as usize)
        };
    }

    /// 栈顶的行。`None` = 栈空（**调用方退回补全候选**）。
    pub(crate) fn lines(&mut self, width: usize, palette: &Palette) -> Option<Vec<Line<'static>>> {
        match self.layers.last_mut() {
            None => None,
            Some(Popover::Ask(s)) => Some(s.lines(width, palette)),
            Some(Popover::Info(s)) => Some(s.lines(width, palette)),
        }
    }

    /// 栈顶当前的滚动偏移（渲染时算高度/切片用）。
    pub(crate) fn scroll(&self) -> usize {
        match self.layers.last() {
            Some(Popover::Ask(s)) => s.scroll,
            Some(Popover::Info(s)) => s.scroll,
            None => 0,
        }
    }

    /// 把栈顶的滚动位置夹回合法范围（渲染算完可见高度后调）。
    pub(crate) fn clamp_scroll(&mut self, max: usize) {
        match self.layers.last_mut() {
            Some(Popover::Ask(s)) => s.scroll = s.scroll.min(max),
            Some(Popover::Info(s)) => s.scroll = s.scroll.min(max),
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::theme::Palette;

    fn rows_text(lines: &[Line<'_>]) -> Vec<String> {
        lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect()
    }

    /// 高亮跑到第 8 项以后：窗口**跟着高亮走**（高亮始终可见、面板高度不变）。
    ///
    /// 早先的实现把「窗口内下标」拿去跟「原列表下标」比、还算出个能撑到 2×shown 长的窗口，
    /// 结果是 `take(shown)` 把高亮截掉（选到第 8 项就一个 ▸ 都没有）。
    #[test]
    fn list_lines_window_follows_the_highlight() {
        let palette = Palette::mocha();
        // 样本要比上限多出富余（否则窗口根本没机会滚，`rows.len() == MAX_SHOWN` 这条也不成立）
        let n = MAX_SHOWN + 8;
        let many: Vec<(String, String)> = (0..n)
            .map(|i| (format!("/cmd{i}"), "说明".to_string()))
            .collect();
        let rows_of = |index: usize| rows_text(&list_lines(&many, index, &palette, 100));

        for index in 0..many.len() {
            let rows = rows_of(index);
            assert_eq!(rows.len(), MAX_SHOWN, "index={index}：窗口长度固定");
            let marked: Vec<&String> = rows.iter().filter(|r| r.starts_with('▸')).collect();
            assert_eq!(marked.len(), 1, "index={index}：有且只有一行带 ▸：{rows:?}");
            assert!(
                marked[0].starts_with(&format!("▸ /cmd{index} ")),
                "index={index}：高亮跑到别的项上了：{rows:?}"
            );
        }

        // 具体位置：开头贴顶、中间居中、末尾贴底
        assert!(rows_of(0)[0].starts_with("▸ /cmd0"), "开头贴顶");
        // 居中那一档：窗口起点 = index - MAX_SHOWN/2（两头都没贴住时）。
        // 取 `n/2` 是为了两头都留出富余：`index` 太靠前会贴顶、太靠后会贴底，都不叫居中。
        let mid = n / 2;
        assert!(
            rows_of(mid)[MAX_SHOWN / 2].starts_with(&format!("▸ /cmd{mid} ")),
            "中间居中：{:?}",
            rows_of(mid)
        );
        let tail = rows_of(n - 1);
        assert!(
            tail[0].contains(&format!("/cmd{}", n - MAX_SHOWN)),
            "末尾时窗口停在最后 {MAX_SHOWN} 项：{tail:?}"
        );
        assert!(
            tail[MAX_SHOWN - 1].starts_with(&format!("▸ /cmd{} ", n - 1)),
            "末尾贴底：{tail:?}"
        );
    }

    #[test]
    fn list_lines_highlight_and_overflow_hint() {
        let palette = Palette::mocha();
        // 同上：样本要比上限多，窗口才真的在「有溢出」的状态下测
        let many: Vec<(String, String)> = (0..MAX_SHOWN + 8)
            .map(|i| (format!("/cmd{i}"), "说明".to_string()))
            .collect();
        let lines = list_lines(&many, 1, &palette, 100);
        // 面板是**滚动窗口**：最多 `MAX_SHOWN` 行（不再有「… 还有 N 个候选」那种尾巴）
        assert_eq!(lines.len(), MAX_SHOWN, "窗口最多 {MAX_SHOWN} 行");
        let rows = rows_text(&lines);
        assert!(rows[1].starts_with("▸ /cmd1 "), "{}", rows[1]);
        assert!(!rows[0].starts_with('▸'));

        // 项数不够就不凑数（窗口长度 = min(项数, MAX_SHOWN)）
        assert_eq!(list_lines(&many[..3], 0, &palette, 100).len(), 3);
        assert!(list_lines(&[], 0, &palette, 100).is_empty());
    }

    /// 说明为空时不再画那截 ` — `（`@` 文件候选多数不带说明）。
    #[test]
    fn list_lines_omit_the_dash_when_there_is_no_description() {
        let palette = Palette::mocha();
        let items = vec![
            ("src/tui/app.rs".to_string(), String::new()),
            ("src/tui/".to_string(), "目录".to_string()),
        ];
        let rows = rows_text(&list_lines(&items, 0, &palette, 100));
        assert_eq!(rows[0], "▸ src/tui/app.rs ");
        assert_eq!(rows[1], "  src/tui/ — 目录");
    }

    /// 说明太长时按**显示宽度**折行，而不是让 `Paragraph` 裁掉尾部。
    ///
    /// 不折的话就是“/task 那条说明显示到‘…别的动’就没了”：面板没开 `Wrap`，
    /// 而一行的宽度是按**字符数**留的 —— 10 个汉字就是 20 列。
    #[test]
    fn long_descriptions_wrap_instead_of_being_cut() {
        let palette = Palette::mocha();
        let items = vec![("/task".to_string(), "一二三四五六七八九十".to_string())];
        // 宽 20：`▸ /task — ` 占 10 列，只剩 10 列给说明 → 10 个汉字得折成两行
        let lines = list_lines(&items, 0, &palette, 20);
        assert_eq!(lines.len(), 2, "该折成两行：{lines:?}");
        // 把所有行拼起来（去掉续行的缩进空格），**一个字符都不能少**
        let all: String = rows_text(&lines).join("").replace(' ', "");
        assert!(all.contains("一二三四五六七八九十"), "说明被裁了：{all:?}");
        // 续行要对齐到说明的起始列（`▸ /task — ` 那么宽），不是顶到最左边
        assert!(
            lines[1].spans[0].content.starts_with("  "),
            "续行该缩进：{:?}",
            lines[1].spans[0].content
        );
    }
}
