//! `/` 命令补全：候选表 + 匹配 + 面板渲染。
//!
//! **候选表是唯一事实来源**（`/help` 文案也从它生成，避免两处漂移）。
//!
//! `@` 文件路径补全（候选是扫出来的、不在这个表里）在 [`super::files`]；它只是**共用**
//! 这里的 [`panel_lines`] 画面板，匹配与接受都是另一条路（见 `App::completions`）。
//!
//! 匹配规则（三条，按序）：
//!   1. `/model ` 前缀 → 端点可用模型列表（「← 当前」标注现用那个）；
//!   2. `/thinking ` 前缀 → 思考级别（`config::reasoning_levels()`，同上标注）；
//!   3. 其它以 `/` 开头 → 候选表里**前缀命中**的项（完整命令也在内，所以刚打完就还留着面板）。

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::theme::Palette;

/// 命令补全候选：(命令, 说明)。
///
/// 多词命令（`/compact tools`）照样进表：前缀匹配天然支持「打 `/c` 看到 `/compact` 和
/// `/compact tools`」；`is_complete_command` 也认它们。
///
/// ⚠ 说明是**纯文本**：面板不解析 markdown，写 `**` / 反引号会原样显示成噪声。
/// 也别写太长 —— 超宽的会按显示宽度折行（续行缩进对齐），但折多了面板一样挤。
pub const COMMANDS: &[(&str, &str)] = &[
    ("/help", "显示帮助"),
    ("/status", "查看 token 用量"),
    ("/thinking", "查看思考深度；/thinking <level> 切换"),
    ("/model", "查看模型；/model <id> 切换"),
    ("/balance", "查一次账号余额（也显示在状态栏右下角）"),
    (
        "/compact",
        "工具级 + 轮次级压缩（/compact [tools|turns|auto]）",
    ),
    ("/clear", "归档当前窗口，开新窗口"),
    ("/cd", "切换工作目录（/cd <路径>；数据目录跟着走）"),
    (
        "/tab",
        "切正文视图：无参列出，/tab <id> 看它的轨迹；Esc 退出",
    ),
    (
        "/task",
        "起一个 subagent：/task [agent=… tools=… name=… mode=…] <描述>；无参 = 列出",
    ),
    ("/info", "看 agent 详情：无参 = 当前 tab，含它的子 agent"),
    (
        "/cancel",
        "打断当前回合（无参 = 当前 tab；支持 glob）；进程不退，可继续 /send",
    ),
    ("/send", "给 agent 递一句话（/send <id> <text>）"),
    ("/save", "保存会话"),
    ("/reset", "清空对话历史"),
    ("/exit", "退出 pie；/exit <id> 结束那些 agent（支持 glob）"),
];

/// 已移除的旧命令 → 现在该用什么。
///
/// 「`/` 开头但不是已知命令」的输入本来是按普通消息发出去的（为了保护粘进来的绝对路径），
/// 但把 `/quit` 当成情给模型就很困惑了 —— 这几个名字拦一下，告诉用户改用什么。
pub const REMOVED: &[(&str, &str)] = &[
    ("stop", "/stop 已移除：按 Esc 停止本回合"),
    (
        "paste",
        "/paste 已移除：按 Ctrl+G 把剪贴板图片路径插进输入框",
    ),
    ("quit", "/quit 已移除：用 /exit，或 Ctrl+C"),
];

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

/// `/help` 的**底部一行**：不住在候选表里的那几个入口（它们不是 `/` 命令，面板列不出来）。
///
/// 面板本身由 [`COMMANDS`] 直接生成（唯一事实来源，不再维护一份拼好的帮助正文）。
pub const HELP_FOOTER: &str =
    "@path 文件路径 · !cmd 跑 shell · !!cmd 交还终端 · Esc 停止回合 · Ctrl+G 粘图";

/// 是不是已移除的旧命令？是就给一句「改用什么」。
pub fn removed_hint(text: &str) -> Option<&'static str> {
    let name = text.split_whitespace().next().unwrap_or("");
    let name = name.strip_prefix('/').unwrap_or(name);
    REMOVED
        .iter()
        .find(|(cmd, _)| *cmd == name)
        .map(|(_, hint)| *hint)
}

/// 输入值对应的补全候选（空 `Vec` = 不显示面板）。
pub fn matches(
    value: &str,
    models: &[String],
    model: &str,
    effort: &str,
    levels: &[String],
    busy: bool,
) -> Vec<(String, String)> {
    if !value.starts_with('/') {
        return Vec::new();
    }
    // `/model <prefix>`：列可用模型（当前那个标 ←）
    if let Some(prefix) = value.strip_prefix("/model ")
        && allowed("/model", busy)
    {
        return models
            .iter()
            .filter(|m| m.starts_with(prefix))
            .map(|m| {
                let desc = if m == model {
                    "← 当前"
                } else {
                    "切换模型"
                };
                (format!("/model {m}"), desc.to_string())
            })
            .collect();
    }
    // `/thinking <prefix>`：列思考级别
    if let Some(prefix) = value.strip_prefix("/thinking ")
        && allowed("/thinking", busy)
    {
        // 候选来自**当前模型**支持的档位（服务端 `effort.supported_levels`）；
        // 还没拉到就用本地四档（见 `App::thinking_levels` 的初值）。
        return levels
            .iter()
            .map(String::as_str)
            .filter(|lv| lv.starts_with(prefix))
            .map(|lv| {
                let desc = if lv == effort {
                    "← 当前"
                } else {
                    "切换思考深度"
                };
                (format!("/thinking {lv}"), desc.to_string())
            })
            .collect();
    }
    // `/compact <prefix>`：子命令（不再把三条完整命令并排塞进命令表 —— 那是"补全"的活）
    if let Some(prefix) = value.strip_prefix("/compact ")
        && allowed("/compact", busy)
    {
        const MODES: [(&str, &str); 3] = [
            ("tools", "只做工具级压缩"),
            ("turns", "只做轮次级压缩"),
            ("auto", "自动（按水位）"),
        ];
        return MODES
            .iter()
            .filter(|(m, _)| m.starts_with(prefix))
            .map(|(m, d)| (format!("/compact {m}"), (*d).to_string()))
            .collect();
    }
    COMMANDS
        .iter()
        .filter(|(cmd, _)| cmd.starts_with(value) && allowed(cmd, busy))
        .map(|(cmd, desc)| ((*cmd).to_string(), (*desc).to_string()))
        .collect()
}

/// 这条命令在**回合进行中**能不能用。
///
/// 判据只有一个：它要不要拿会话锁。`/task`（读账本）、`/help`、`/tab`、`/exit`、`/balance`
/// 都不拿 —— 回合跑着时照样能用，而"看 task 跑到哪了"恰恰那时最需要。
pub fn allowed_while_busy(text: &str) -> bool {
    let name = text.split_whitespace().next().unwrap_or("");
    !BUSY_BLOCKED
        .iter()
        .any(|b| b.split_whitespace().next() == Some(name))
}

/// **回合进行中**（会话锁被那一轮占着）用不了的命令。
///
/// 它们都会走 `with_session*`，那时候只会回一句「此刻不可用」—— 面板干脆不列，省得用户选了
/// 又被拒。（`/help` `/balance` `/tab` `/repl` `/exit` 不需要锁，照常可用。）
const BUSY_BLOCKED: &[&str] = &[
    "/status",
    "/thinking",
    "/model",
    "/compact",
    "/clear",
    "/cd",
    "/save",
    "/reset",
];

/// 这条命令此刻能不能用（`busy` = 有回合在跑）。
fn allowed(cmd: &str, busy: bool) -> bool {
    !busy
        || !BUSY_BLOCKED
            .iter()
            .any(|blocked| cmd == *blocked || cmd.starts_with(&format!("{blocked} ")))
}

/// 输入值是否已经是完整命令（此时回车直接提交，不再替换成候选）。
pub fn is_complete_command(value: &str) -> bool {
    if COMMANDS.iter().any(|(cmd, _)| *cmd == value) {
        return true;
    }
    // 子命令不在命令表里（它们由 `/compact <prefix>` 的补全产生），但敲完整就该直接执行。
    matches!(value, "/compact tools" | "/compact turns" | "/compact auto")
}

/// 首词是不是已知命令名。
///
/// 不能只看 `/` 开头——粘贴进来的绝对路径（`/Users/.../img-x.png`）是最常见的误伤，那种一律
/// 当**普通消息**发出去（否则消息会静默消失）。
pub fn is_known_command(text: &str) -> bool {
    let name = text.split_whitespace().next().unwrap_or("");
    COMMANDS
        .iter()
        .any(|(cmd, _)| cmd.split_whitespace().next() == Some(name))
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

    fn models() -> Vec<String> {
        vec!["deepseek-chat".into(), "deepseek-flash".into()]
    }

    /// `/thinking` 的候选（本地四档）—— 线上来自服务端 `effort.supported_levels`。
    fn levels() -> Vec<String> {
        crate::config::reasoning_levels()
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn matches_commands_by_prefix() {
        let found = matches("/co", &models(), "deepseek-flash", "high", &levels(), false);
        let names: Vec<&str> = found.iter().map(|(c, _)| c.as_str()).collect();
        assert_eq!(names, vec!["/compact"], "子命令只在空格之后才列");

        // 空格之后才展开子命令（`/compact tools` / `turns` / `auto`）
        let found = matches(
            "/compact ",
            &models(),
            "deepseek-flash",
            "high",
            &levels(),
            false,
        );
        let names: Vec<&str> = found.iter().map(|(c, _)| c.as_str()).collect();
        assert_eq!(
            names,
            vec!["/compact tools", "/compact turns", "/compact auto"]
        );
        let found = matches(
            "/compact t",
            &models(),
            "deepseek-flash",
            "high",
            &levels(),
            false,
        );
        let names: Vec<&str> = found.iter().map(|(c, _)| c.as_str()).collect();
        assert_eq!(names, vec!["/compact tools", "/compact turns"]);

        // 完整命令也留着（面板不闪断）
        let found = matches(
            "/help",
            &models(),
            "deepseek-flash",
            "high",
            &levels(),
            false,
        );
        assert_eq!(found.len(), 1);

        // 非 `/` 开头：不显示
        assert!(
            matches(
                "你好",
                &models(),
                "deepseek-flash",
                "high",
                &levels(),
                false
            )
            .is_empty()
        );
        // `/balance` 也在表里（前缀命中）
        let found = matches(
            "/bal",
            &models(),
            "deepseek-flash",
            "high",
            &levels(),
            false,
        );
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0, "/balance");
        assert!(is_known_command("/balance"));
        // 不是已知命令的绝对路径也别乱弹（`/home/x.png` 不命中任何候选）
        assert!(
            matches(
                "/home/luxrck/x.png",
                &models(),
                "deepseek-flash",
                "high",
                &levels(),
                false
            )
            .is_empty()
        );
    }

    /// 回合进行中：会撞会话锁的命令不进面板（省得选了又被拒），不需要锁的照常留着。
    #[test]
    fn matches_hides_lock_needing_commands_while_busy() {
        let cmds = |busy: bool| -> Vec<String> {
            matches("/", &models(), "m", "high", &levels(), busy)
                .into_iter()
                .map(|(cmd, _)| cmd)
                .collect()
        };
        let (idle, busy) = (cmds(false), cmds(true));
        for gone in [
            "/status",
            "/model",
            "/thinking",
            "/compact",
            "/clear",
            "/cd",
            "/save",
            "/reset",
        ] {
            assert!(idle.iter().any(|c| c == gone), "{gone} 空闲时该在");
            assert!(!busy.iter().any(|c| c == gone), "{gone} 回合中不该出现");
        }
        for kept in ["/help", "/balance", "/exit"] {
            assert!(busy.iter().any(|c| c == kept), "{kept} 不要会话锁，该留着");
        }
        // 多词命令跟着它的基名一起藏
        assert!(
            !matches("/compact ", &models(), "m", "high", &levels(), true)
                .iter()
                .any(|(c, _)| c.starts_with("/compact"))
        );
    }

    #[test]
    fn matches_model_and_thinking_prefixes() {
        let found = matches(
            "/model deepseek-f",
            &models(),
            "deepseek-flash",
            "high",
            &levels(),
            false,
        );
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0, "/model deepseek-flash");
        assert_eq!(found[0].1, "← 当前");

        let found = matches(
            "/model ",
            &models(),
            "deepseek-chat",
            "high",
            &levels(),
            false,
        );
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].1, "← 当前");

        let found = matches("/thinking ", &models(), "x", "high", &levels(), false);
        assert_eq!(found.len(), 4);
        assert!(
            found
                .iter()
                .any(|(c, d)| c == "/thinking high" && d == "← 当前")
        );
        let found = matches("/thinking l", &models(), "x", "high", &levels(), false);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0, "/thinking low");
    }

    #[test]
    fn complete_command_and_help_footer() {
        assert!(is_complete_command("/help"));
        assert!(is_complete_command("/compact tools"));
        assert!(!is_complete_command("/he"));
        // 面板直接由 `COMMANDS` 生成；`/help` 只剩一行「非 `/` 入口」的脚注
        assert!(
            COMMANDS
                .iter()
                .any(|(cmd, desc)| *cmd == "/help" && desc.contains("帮助")),
            "候选表里要有 /help"
        );
        assert!(HELP_FOOTER.contains("!cmd 跑 shell"), "{HELP_FOOTER}");
        assert!(HELP_FOOTER.contains("@path 文件路径"), "{HELP_FOOTER}");
        assert!(HELP_FOOTER.contains("Ctrl+G"), "{HELP_FOOTER}");
    }

    /// `/stop` `/paste` `/quit` 已移除（2026-09-23，都是别名）：既不进候选表（面板就是它），
    /// 也不进 `/help` 的脚注；Esc / Ctrl+G 这两个替代入口要说清楚。
    #[test]
    fn removed_aliases_are_gone_from_the_table_and_help() {
        for gone in ["/stop", "/paste", "/quit"] {
            assert!(
                !COMMANDS.iter().any(|(cmd, _)| *cmd == gone),
                "{gone} 不该还在候选表里"
            );
            assert!(!HELP_FOOTER.contains(gone), "{gone} 不该还在 /help 里");
        }
        // 只剩 `/exit` 一个退出入口，且 Esc / Ctrl+G 这两个别名宿主在脚注里
        assert!(is_complete_command("/exit"));
        assert!(HELP_FOOTER.contains("Esc 停止回合"), "{HELP_FOOTER}");
        assert!(HELP_FOOTER.contains("Ctrl+G"), "{HELP_FOOTER}");

        // 敲旧名字要给一句「改用什么」（不要当普通消息发给模型）
        assert!(removed_hint("/stop").unwrap().contains("Esc"));
        assert!(removed_hint("/paste extra").unwrap().contains("Ctrl+G"));
        assert!(removed_hint("/quit").unwrap().contains("/exit"));
        assert!(removed_hint("/help").is_none(), "已移除的才提示");
        assert!(removed_hint("/home/x/a.png").is_none(), "拼进来的路径不拦");
    }

    #[test]
    fn known_command_guards_pasted_paths() {
        assert!(is_known_command("/help"));
        assert!(is_known_command("/model deepseek-flash"));
        assert!(!is_known_command("/Users/luxrck/.pie/files/img-abc.png"));
        assert!(!is_known_command("/tmp"));
        assert!(!is_known_command(""));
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
        let rows_of = |index: usize| -> Vec<String> {
            panel_lines(&many, index, &palette, 100)
                .iter()
                .map(|l| {
                    l.spans
                        .iter()
                        .map(|s| s.content.as_ref())
                        .collect::<String>()
                })
                .collect()
        };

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
        let text = |l: &Line<'_>| {
            l.spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
        };
        assert!(
            text(&lines[1]).starts_with("▸ /cmd1 "),
            "{}",
            text(&lines[1])
        );
        assert!(!text(&lines[0]).starts_with('▸'));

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
        let text = |l: &Line<'_>| {
            l.spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
        };
        let lines = panel_lines(&items, 0, &palette, 100);
        assert_eq!(text(&lines[0]), "▸ src/tui/app.rs ");
        assert_eq!(text(&lines[1]), "  src/tui/ — 目录");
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
        let all: String = lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("")
            .replace(' ', "");
        assert!(all.contains("一二三四五六七八九十"), "说明被裁了：{all:?}");
        // 续行要对齐到说明的起始列（`▸ /task — ` 那么宽），不是顶到最左边
        assert!(
            lines[1].spans[0].content.starts_with("  "),
            "续行该缩进：{:?}",
            lines[1].spans[0].content
        );
    }
}
