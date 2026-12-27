//! 终端输出 → **给模型看的纯文本**。
//!
//! 工具的 stdout 是给终端看的：`cargo fmt --check` / `git diff` / `ls --color` 都带 ANSI 样式，
//! 进度条还会用 `\r` 回行首重写。这些字节对模型是纯垃圾（颜色码不是内容，`\r` 覆盖掉的中间态
//! 也不是），却照样进历史、照样算 token —— 一个彩色 diff 能白白多几百个 token。
//!
//! 所以**发请求前**（[`crate::llm::Message::to_api`]）过一遍 [`sanitize`]；而**历史与事件保持
//! 原文**，因为 TUI 要拿它渲染颜色（`ansi-to-tui`），外部观察者（Python / wasm）也可能要样式。
//!
//! 剥掉的四类（按危害排）：
//!   1. **转义序列**：SGR（`ESC[31m`）、光标/擦除（`ESC[K` `ESC[2J`）、OSC/DCS（标题、超链接）；
//!   2. **行内覆盖**：`\r` —— 只留这一行**最后**写进去的东西（进度条刷 100 次只该剩最后一条）；
//!   3. **退格** `\b` 与其它 C0（`\x07` BEL…）、C1（U+0080–U+009F）；
//!   4. **制表符** `\t` —— 展开成空格（`\t` 在 ratatui 里宽度是 0，表格会错位）。
//!
//! ⚠ 这里**不做终端仿真**：`ESC[2A`（上移两行）之后的内容不会被搬回去，只把序列本身吞掉。
//! 那需要一整个屏幕缓冲，而工具输出是流——代价不成比例。`\r` 是唯一值得模拟的（进度条太常见）。

/// `\t` 展开成几个空格（按显示列对齐到它的整数倍）。
pub const TAB_WIDTH: usize = 4;

/// 把一段终端输出整理成**无样式、无控制字符**的纯文本（见模块文档）。
///
/// 幂等：`sanitize(sanitize(x)) == sanitize(x)`（已经干净的输入原样返回）。
pub fn sanitize(raw: &str) -> String {
    let mut out: Vec<char> = Vec::with_capacity(raw.len());
    // 当前行在 `out` 里的起点（`\r` 覆盖 / `\b` 退格都只动这一行）
    let mut line_start = 0usize;
    let mut it = raw.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '\n' => {
                out.push('\n');
                line_start = out.len();
            }
            // 行内覆盖：`\r\n` 是换行；孤立 `\r` 回到行首重写（之后的内容会盖掉这一行）
            '\r' => {
                if it.peek() == Some(&'\n') {
                    it.next();
                    out.push('\n');
                    line_start = out.len();
                } else {
                    out.truncate(line_start);
                }
            }
            '\t' => {
                // 按**字符数**近似列宽（中文算 1，会偏一点；tab 前基本都是 ASCII 缩进）
                let col = out.len() - line_start;
                let pad = TAB_WIDTH - col % TAB_WIDTH;
                out.extend(std::iter::repeat_n(' ', pad));
            }
            '\u{8}' => {
                if out.len() > line_start {
                    out.pop();
                }
            }
            // ESC：吞掉整条转义序列（见 `skip_escape`）
            '\u{1b}' => skip_escape(&mut it),
            // 其余 C0（BEL / VT / FF…）、DEL、C1：不值钱，直接扔
            c if c.is_control() => {}
            c if ('\u{80}'..='\u{9f}').contains(&c) => {}
            c => out.push(c),
        }
    }
    out.into_iter().collect()
}

/// 吃掉 ESC 之后的那条序列（ESC 本身已经被消费）。
///
/// 三种形状（与终端 / `ansi-to-tui` 同一套分类）：
///   - **CSI** `ESC [ … 0x40..=0x7e`：参数/中间字节一直吞到终止字节；
///   - **字符串型** `ESC ] P X ^ _`（OSC / DCS / SOS / PM / APC）：吞到 `BEL` 或 `ST`（`ESC \`）；
///   - **其它**：可选中间字节（0x20–0x2F）+ 一个终止字节（`ESC 7` / `ESC =` / `ESC(B`）。
///
/// 未终止（垃圾 / 被截断）的序列会吞到输入结束 —— 宁可多吞，不要漏个 ESC 出去。
fn skip_escape<I: Iterator<Item = char>>(it: &mut std::iter::Peekable<I>) {
    match it.next() {
        Some('[') => {
            for c in it.by_ref() {
                if ('\u{40}'..='\u{7e}').contains(&c) {
                    break;
                }
            }
        }
        Some(']') | Some('P') | Some('X') | Some('^') | Some('_') => {
            while let Some(c) = it.next() {
                if c == '\u{7}' {
                    break;
                }
                if c == '\u{1b}' {
                    if it.peek() == Some(&'\\') {
                        it.next();
                    }
                    break;
                }
            }
        }
        Some(c) if ('\u{20}'..='\u{2f}').contains(&c) => {
            for c in it.by_ref() {
                if !('\u{20}'..='\u{2f}').contains(&c) {
                    break;
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::sanitize;

    /// 颜色码剥掉、正文一个字不动（`cargo fmt --check` 的实际形状）。
    #[test]
    fn sgr_codes_are_dropped_and_text_survives() {
        let raw = "\u{1b}[31m-\u{1b}[0m old\n\u{1b}[32m+\u{1b}[0m new\n";
        assert_eq!(sanitize(raw), "- old\n+ new\n");
    }

    /// `\r` = **行内覆盖**：进度条刷多少次都只剩最后一次写进去的那段。
    #[test]
    fn carriage_return_keeps_only_the_last_write_of_the_line() {
        assert_eq!(sanitize("下载 10%\r下载 50%\r下载 100%"), "下载 100%");
        // `\r\n` 是换行，不是覆盖
        assert_eq!(sanitize("a\r\nb"), "a\nb");
        // 覆盖只影响当前行，前面的行不动
        assert_eq!(
            sanitize("第一行\n进度 1\r进度 2\n第三行"),
            "第一行\n进度 2\n第三行"
        );
    }

    /// 退格删前一个字符（进度条 / 强调动画的常见写法），不会删到上一行。
    #[test]
    fn backspace_deletes_within_the_current_line_only() {
        assert_eq!(sanitize("abc\u{8}"), "ab");
        assert_eq!(sanitize("ab\n\u{8}x"), "ab\nx", "行首退格不该吃掉换行");
    }

    /// tab 展开成空格（ratatui 里 `\t` 宽度是 0，不展开表格就错位）。
    #[test]
    fn tabs_become_spaces_up_to_the_next_stop() {
        assert_eq!(sanitize("a\tb"), "a   b");
        assert_eq!(sanitize("abcd\te"), "abcd    e");
        assert_eq!(sanitize("\tx"), "    x");
    }

    /// OSC / DCS 这类**带载荷**的序列整段丢（连标题、超链接的 URI 一起）。
    #[test]
    fn control_strings_are_dropped_with_their_payload() {
        // OSC 8 超链接：留文本、丢 URI
        let link = "\u{1b}]8;;https://example.com\u{7}点我\u{1b}]8;;\u{7}";
        assert_eq!(sanitize(link), "点我");
        // 窗口标题（ST 结尾）
        assert_eq!(sanitize("\u{1b}]0;标题\u{1b}\\正文"), "正文");
    }

    /// 光标移动 / 擦除：序列吞掉，后面的正文照留（不做终端仿真 —— 见模块文档）。
    #[test]
    fn cursor_and_erase_sequences_are_consumed_without_simulating() {
        assert_eq!(sanitize("ab\u{1b}[Kcd"), "abcd");
        assert_eq!(sanitize("\u{1b}[2J\u{1b}[H新"), "新");
        assert_eq!(sanitize("\u{1b}[1;31m红\u{1b}[m"), "红");
    }

    /// 其它控制字符（BEL / C1）与零散 ESC 序列都清掉。
    #[test]
    fn stray_controls_and_esc_variants_disappear() {
        assert_eq!(sanitize("响\u{7}铃"), "响铃");
        assert_eq!(sanitize("a\u{1b}7b\u{1b}=c"), "abc");
        assert_eq!(sanitize("x\u{85}y"), "xy", "C1（NEL）也是控制字符");
    }

    /// 真实形状：`git diff --color=always` 的几行（粗体头 + 青色 `@@` + 绿色 `+`）。
    ///
    /// ⚠ 行首那个 `+` 是**内容**（不是 ANSI），必须留着 —— 模型靠它分增减。
    #[test]
    fn real_git_diff_color_output_becomes_plain_text() {
        let raw = "\u{1b}[1mdiff --git a/x b/x\u{1b}[m\n\
                   \u{1b}[36m@@ -1,2 +1,3 @@\u{1b}[m\n\
                   \u{1b}[32m+\u{1b}[m\u{1b}[32m新增\u{1b}[m\n";
        assert_eq!(
            sanitize(raw),
            "diff --git a/x b/x\n@@ -1,2 +1,3 @@\n+新增\n"
        );
    }

    /// 幂等：已经干净的东西过第二遍不该再变（`to_api` 每次请求都跑一遍，历史会反复过它）。
    #[test]
    fn sanitizing_is_idempotent() {
        let once = sanitize("\u{1b}[32m+\u{1b}[0m 一行\n\t两格\u{8}\r最终");
        assert_eq!(sanitize(&once), once);
    }
}
