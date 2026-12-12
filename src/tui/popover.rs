//! **popover**：输入框上方那块「用完就收」的区域 —— 它的**渲染**。
//!
//! 为什么叫 popover：它挂在输入框上、临时展开（候选 / 选项 / 快照），
//! 输入一变、`Esc`、或答完就收 —— 和 Web / iOS 里 popover 的语义逐字对得上。
//!
//! 分工（第 1 步做完的样子）：
//!   - **区域**：`App::render` 里由 `Layout` 切出来（`let [body, popover, input, status] = …`）；
//!   - **内容**：`commands`（`/` 命令候选）/ `files`（`@` 路径）/ `App::asks`（对话框选项）/ `info_panel`；
//!   - **怎么画**：就是这个文件 —— 高亮项、滚动窗口、说明的折行。
//!
//! 第 2 步会把「谁能显示 / 怎么收」也收进一个 `Popover` 结构体（现在散在 `App` 的 10 个字段里）。

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::theme::Palette;

/// 面板一次最多显示几项（**滚动窗口**：窗跟高亮走，见 [`panel_lines`]）。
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
pub fn panel_lines(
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
    fn panel_lines_window_follows_the_highlight() {
        let palette = Palette::mocha();
        // 样本要比上限多出富余（否则窗口根本没机会滚，`rows.len() == MAX_SHOWN` 这条也不成立）
        let n = MAX_SHOWN + 8;
        let many: Vec<(String, String)> = (0..n)
            .map(|i| (format!("/cmd{i}"), "说明".to_string()))
            .collect();
        let rows_of = |index: usize| rows_text(&panel_lines(&many, index, &palette, 100));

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
    fn panel_lines_highlight_and_overflow_hint() {
        let palette = Palette::mocha();
        // 同上：样本要比上限多，窗口才真的在「有溢出」的状态下测
        let many: Vec<(String, String)> = (0..MAX_SHOWN + 8)
            .map(|i| (format!("/cmd{i}"), "说明".to_string()))
            .collect();
        let lines = panel_lines(&many, 1, &palette, 100);
        // 面板是**滚动窗口**：最多 `MAX_SHOWN` 行（不再有「… 还有 N 个候选」那种尾巴）
        assert_eq!(lines.len(), MAX_SHOWN, "窗口最多 {MAX_SHOWN} 行");
        let rows = rows_text(&lines);
        assert!(rows[1].starts_with("▸ /cmd1 "), "{}", rows[1]);
        assert!(!rows[0].starts_with('▸'));

        // 项数不够就不凑数（窗口长度 = min(项数, MAX_SHOWN)）
        assert_eq!(panel_lines(&many[..3], 0, &palette, 100).len(), 3);
        assert!(panel_lines(&[], 0, &palette, 100).is_empty());
    }

    /// 说明为空时不再画那截 ` — `（`@` 文件候选多数不带说明）。
    #[test]
    fn panel_lines_omit_the_dash_when_there_is_no_description() {
        let palette = Palette::mocha();
        let items = vec![
            ("src/tui/app.rs".to_string(), String::new()),
            ("src/tui/".to_string(), "目录".to_string()),
        ];
        let rows = rows_text(&panel_lines(&items, 0, &palette, 100));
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
        let lines = panel_lines(&items, 0, &palette, 20);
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
