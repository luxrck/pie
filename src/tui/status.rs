//! 状态栏 / 活动指示：模型、上下文占用、**思考计时**、spinner（渲染在界面**最下方**）。
//!
//! 窗口不在前台时整条一起变灰（`focused = false` → “活的”那两档从 accent 降成 muted），
//! 与输入框上边框 / 光标同一口径（见 [`status_line`] / [`activity_line`]）。
//!
//! 状态栏只读 `Snapshot`（App 在回合开始时/结束时抓一份），回合进行中不去抢会话锁。

use std::time::Instant;

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::pane::fmt_duration;
use super::theme::{Palette, spinner};
/// 当前活动（决定状态栏显示什么，也带着计时起点）。
///
/// 没有 `Eq`：`Retry` 带了退避秒数（`f64`）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Activity {
    Idle,
    /// 已提交、还没收到任何增量（等首个响应）
    Waiting {
        since: Instant,
    },
    /// 思考中（收到过 reasoning 增量）
    Thinking {
        since: Instant,
    },
    /// 正在输出正文（`since` = **首个**正文增量那一刻）
    Streaming {
        since: Instant,
    },
    /// 正在跑工具
    Tool {
        since: Instant,
    },
    /// 已请求取消，等回合收尾（`Esc` 之后）
    Stopping {
        since: Instant,
    },
    /// 正在**退避重试**（`since` = 这一长退避的开始，`delay` = 要等多久）。
    ///
    /// 右下角画成 `⠹ Retry 1/5 after 2.1s`（倒计时）—— 重试是「这个回合在等」，
    /// 一眼就该在状态栏看到，不必在消息流里占一行。
    Retry {
        since: Instant,
        attempt: u32,
        total: u32,
        delay: f64,
    },
}

/// 状态栏用的会话快照（回合中锁被任务握着，所以读这份缓存）。
#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub model: String,
    pub reasoning_effort: String,
    pub cwd: String,
    pub prompt_tokens: Option<i64>,
    pub budget: usize,
    pub calls: i64,
    pub busy: bool,
}

/// **端点现在能不能用** —— 状态栏那个环的颜色就是它。
///
/// 为什么需要它：以前这个信号是「余额能不能查到」（右下角那个 `¥405.30`）。
/// 余额不再常驻状态栏之后，健康态得单独表达，否则「连不上」和「刚启动还没请求过」
/// 在界面上长得一模一样。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ApiHealth {
    /// 还没发过任何请求（刚启动）
    #[default]
    Unknown,
    /// 最近一次请求成功（或服务端正常回了错误码：通信是通的）
    Ok,
    /// 连不上 / 超时 / 鉴权被拒
    Down,
}

/// 4x4 点阵的**环**（外圈 12 个点，两个 braille 字符宽），按占比顺时针点亮。
///
/// 为什么 12 档而不是百分比：状态栏只有两格宽，精确数字由旁边的 `42%` 给。
/// 点位顺序 = 顺时针（上边从左到右 → 右边 → 下边从右到左 → 左边）。
/// `(是否右半格, braille 位)`。
const RING: [(bool, u8); 12] = [
    (false, 0x01),
    (false, 0x10),
    (true, 0x01),
    (true, 0x10), // ── 上边
    (true, 0x20),
    (true, 0x40), // ── 右边
    (true, 0x80),
    (true, 0x08), // ── 右下
    (false, 0x80),
    (false, 0x08), // ── 下边
    (false, 0x04),
    (false, 0x02), // ── 左边
];

/// 上下文占比 → 一个**环形**进度（两个 braille 字符）。
///
/// `0%` 时两个都是空白（看不见）—— 左边紧跟着的 `0%` 就是付他的说明。
pub fn ring(percent: f64) -> String {
    let lit = ((percent.clamp(0.0, 100.0) / 100.0) * RING.len() as f64).round() as usize;
    let mut left = 0x2800u32; // U+2800 = 空白 braille
    let mut right = 0x2800u32;
    for (i, (is_right, bit)) in RING.iter().enumerate() {
        if i < lit {
            if *is_right {
                right |= *bit as u32;
            } else {
                left |= *bit as u32;
            }
        }
    }
    let l = char::from_u32(left).unwrap_or(' ');
    let r = char::from_u32(right).unwrap_or(' ');
    format!("{l}{r}")
}

/// 活动指示文本：`⠹ Thinking… 3.4s`（空闲 → None）。
///
/// 这是纯函数（`now` 由调用方给），方便单测与快照测试。
///
/// `focused = false`（终端窗口不在前台）→ 强调色降成 muted（`Palette::style_emphasis`）：整条
/// 状态栏一起变灰，与输入框上边框 / 光标同一个口径。
pub fn activity_line(
    palette: &Palette,
    activity: Activity,
    frame: u64,
    now: Instant,
    focused: bool,
) -> Option<Line<'static>> {
    let accent = palette.style_emphasis(focused);
    // 退避重试：倒计时到 0 就退回普通「等响应」（退避结束了，新一次请求已经在路上，
    // 剩下的时间不是我们能算的）。
    if let Activity::Retry {
        since,
        attempt,
        total,
        delay,
    } = activity
    {
        let left = delay - now.saturating_duration_since(since).as_secs_f64();
        if left > 0.0 {
            return Some(Line::from(vec![
                Span::styled(format!("{} ", spinner(frame)), accent),
                Span::styled(format!("Retry {attempt}/{total}"), palette.style_muted()),
                Span::styled(format!(" after {left:.1}s"), accent),
            ]));
        }
        return Some(Line::from(vec![
            Span::styled(format!("{} ", spinner(frame)), accent),
            Span::styled("Waiting".to_string(), palette.style_muted()),
            Span::styled(
                format!("… {}", fmt_duration(now.saturating_duration_since(since))),
                accent,
            ),
        ]));
    }
    let (label, since) = match activity {
        Activity::Idle => return None,
        // 上面已经处理过（它有自己的形状）
        Activity::Retry { .. } => unreachable!(),
        Activity::Waiting { since } => ("Waiting", since),
        Activity::Thinking { since } => ("Thinking", since),
        Activity::Tool { since } => ("Running tool", since),
        Activity::Stopping { since } => ("Stopping", since),
        Activity::Streaming { since } => ("Responding", since),
    };
    let elapsed = now.saturating_duration_since(since);
    Some(Line::from(vec![
        Span::styled(format!("{} ", spinner(frame)), accent),
        Span::styled(label.to_string(), palette.style_muted()),
        Span::styled(format!("… {}", fmt_duration(elapsed)), accent),
    ]))
}

/// 状态栏：**左边**是常驻信息 `<模型> <思考深度> · <目录> │ <环> <百分比>`
/// （**不带 `pie` 前缀**——用户点名去掉，省下的列给目录）；**右边**贴屏幕右边缘的只有
/// **活动指示**（转圈 + 耗时）——它一直变，单独占右边一位，不会把用量推来推去。
///
/// `health` = **端点现在能不能用**，它就是那个环的**颜色**（绿 = 正常、红 = 连不上、
/// 灰 = 还没请求过）。为什么把这个信号挂在环上：以前它是“余额能不能查到”
/// （右下角那个 `¥405.30`）—— 余额不再常驻状态栏之后，这个信号得单独表达。
/// `focused = false`（窗口不在前台）→ 名字与活动指示一起降成 muted（与输入框上边框 / 光标同款）；
/// 环只降绿/红，不变灰（那会和 Unknown 撞）。
///
/// ⚠ 参数 9 个（clippy 会念）也是故意的：每个都来自不同来源、按帧现取，打包成结构体只是
/// 把字段挪到调用点去一个个填，反而多一层。
#[allow(clippy::too_many_arguments)]
pub fn status_line(
    palette: &Palette,
    snap: &Snapshot,
    activity: Activity,
    frame: u64,
    now: Instant,
    width: u16,
    health: ApiHealth,
    focused: bool,
    // 状态栏的**具名段**（`ui.status` 推进来的）：按 key 排序、拼在 cwd 后面。
    // 放最后是因为它最不重要 —— 状态栏挤的时候 `trim_to` 会先从尾部截掉它，而模型/cwd 保住。
    extra: &std::collections::BTreeMap<String, String>,
) -> Line<'static> {
    // 思考深度为空就不占位（不然会多一个空段落：`deepseek-flash  · /tmp`）
    let effort = snap.reasoning_effort.trim();
    let mut name = if effort.is_empty() {
        format!("{} · {}", snap.model, snap.cwd)
    } else {
        format!("{} {} · {}", snap.model, effort, snap.cwd)
    };
    for text in extra.values() {
        name.push_str(" · ");
        name.push_str(text);
    }
    // 上下文占比：一个**环**（两格 braille）+ 百分比。环的**颜色**就是端点健康态。
    //
    // 绝对值（`385,357/920,576`）不在这里了：太宽，而且两个数字里真正要随时盯的只有水位。
    // provider 还没上报（新会话）按 0 算 —— 位置固定，不会一会儿是 `N calls` 一会儿是百分比。
    // （配置没写窗口 → 没有分母，这一块整个不显示。）
    let (ring_text, pct_text) = if snap.budget > 0 {
        let tokens = snap.prompt_tokens.unwrap_or(0) as f64;
        let pct = (tokens * 100.0 / snap.budget as f64).clamp(0.0, 100.0);
        (ring(pct), format!("{pct:.0}%"))
    } else {
        (String::new(), String::new())
    };
    // 环的颜色：正常绿 / 连不上红 / 还没请求过灰。
    let ring_style = match health {
        ApiHealth::Ok => Style::default().fg(palette.ok),
        ApiHealth::Down => Style::default().fg(palette.fail),
        ApiHealth::Unknown => palette.style_muted(),
    };

    // —— 左侧尾部：上下文环 + 百分比（常驻信息，紧跟在名字后面）
    let mut tail: Vec<Span<'static>> = Vec::new();
    let mut tail_len = 0usize;
    if !ring_text.is_empty() {
        tail.push(Span::styled("│ ".to_string(), palette.style_muted()));
        tail_len += 2;
        tail.push(Span::styled(ring_text, ring_style));
        tail_len += 2; // 两个 braille 字符
        tail_len += 1 + pct_text.chars().count();
        tail.push(Span::styled(format!(" {pct_text}"), palette.style_muted()));
    }

    // —— 右侧：只有活动指示（空闲 → 什么也没有）
    let right = activity_line(palette, activity, frame, now, focused);
    let right_len = right
        .as_ref()
        .map(|line| {
            line.spans
                .iter()
                .map(|s| s.content.chars().count())
                .sum::<usize>()
        })
        .unwrap_or(0);

    // 名字按剩余宽度截尾（右侧块 + 尾部 + 两边空格 + 至少 1 格间隔）
    let name_max = (width as usize).saturating_sub(tail_len + right_len + 3);
    let name_text = trim_to(&name, name_max);
    // 名字是这一行里最「亮」的一档——窗口失焦时它跟活动指示一起变灰（连粗体一起去掉）。
    let mut name_style = palette.style_emphasis(focused);
    if focused {
        name_style = name_style.add_modifier(Modifier::BOLD);
    }
    let mut spans: Vec<Span<'static>> = Vec::new();
    spans.push(Span::styled(format!("{name_text} "), name_style));
    spans.extend(tail);
    // 中间填空：把活动指示顶到屏幕右边缘
    let used = name_text.chars().count() + 1 + tail_len;
    let pad = (width as usize).saturating_sub(used + right_len);
    if pad > 0 {
        spans.push(Span::raw(" ".repeat(pad)));
    }
    if let Some(right) = right {
        spans.extend(right.spans);
    }
    Line::from(spans)
}

/// 余额 → 状态栏右下角那一小段文本（`¥110.00`；多币种用 `·` 连）。
///
/// 金额**直接用服务端给的字符串**（它特意用字符串传输避免浮点误差，这里也不动它）；
/// 币种给个常见符号，认不出就用代码本身。一条明细都没有 → `None`（那一块不画）。
pub fn balance_text(balance: &crate::llm::Balance) -> Option<String> {
    if balance.balance_infos.is_empty() {
        return None;
    }
    Some(
        balance
            .balance_infos
            .iter()
            .map(|b| format!("{}{}", currency_symbol(&b.currency), b.total_balance))
            .collect::<Vec<_>>()
            .join(" · "),
    )
}

/// 余额明细（`/balance` 用）：总余额 + 赠金/充值拆开 + 能不能调 API。
pub fn balance_detail(balance: &crate::llm::Balance) -> String {
    let mut lines: Vec<String> = balance
        .balance_infos
        .iter()
        .map(|b| {
            let s = currency_symbol(&b.currency);
            format!(
                "{s}{}（赠金 {s}{} / 充值 {s}{}）",
                b.total_balance, b.granted_balance, b.topped_up_balance
            )
        })
        .collect();
    if lines.is_empty() {
        lines.push("（服务端没给余额明细）".to_string());
    }
    lines.push(format!(
        "可调用 API：{}",
        if balance.is_available {
            "是"
        } else {
            "否（余额不足或已停用）"
        }
    ));
    lines.join("\n")
}

fn currency_symbol(currency: &str) -> String {
    match currency {
        "CNY" => "¥".to_string(),
        "USD" => "$".to_string(),
        other => format!("{other} "),
    }
}

/// 「空输入按 ⏎」能做的那件事（决定提示文案）。
///
/// 三种情形的动作是**同一个**（`Session::retry`：拿现有历史再跑一轮、不新增提问），
/// 只是用户看到的“为什么该按回车”不一样。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Pending {
    /// 没有可接的东西（上一轮已正常结束）——同车就是普通发送
    #[default]
    None,
    /// 上一回合以失败收场（重试用完 / 网络 / 服务端错）
    Retry,
    /// 历史末尾悬着一轮没跑完（`-r` 载入时最后一条是没人回答的 user）
    Continue,
}

impl Pending {
    pub fn is_some(self) -> bool {
        !matches!(self, Pending::None)
    }
}

/// 键位提示文案（**唯一事实来源**）。
///
/// 它不是单独占一行渲染的底栏，而是被 `App::render` 当成**输入框的 placeholder** 嗂进去
/// （空输入时才显示）——省下一整行给消息流；代价是输入框里有字时它就看不见了。
///
/// `pending` 非 `None` 时，最重要的键是 ⏎（接着跑），所以整条提示换掉——常规键位提示先让位。
pub fn hint_text(busy: bool, pending: Pending) -> &'static str {
    if !busy {
        match pending {
            Pending::Retry => return "上一回合失败 · ⏎ 重试 · 写点补充再 ⏎ = 照常发送",
            Pending::Continue => return "上一轮没答完 · ⏎ 继续 · 写点补充再 ⏎ = 照常发送",
            Pending::None => {}
        }
    }
    if busy {
        "Esc 停止 · PgUp/PgDn 历史/滚动 · Ctrl+C 退出"
    } else {
        "⏎ 发送 · ⇧⏎ 换行 · PgUp/PgDn 历史/滚动 · Ctrl+G 粘贴图片 · Ctrl+C 退出"
    }
}

fn trim_to(text: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    if text.chars().count() <= max {
        return text.to_string();
    }
    format!(
        "{}…",
        text.chars().take(max.saturating_sub(1)).collect::<String>()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn line_text(line: &Line<'_>) -> String {
        line.spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect::<String>()
    }

    /// 状态栏里「模型名」那一段（视图指示在最左边，所以不能拿 `spans[0]` 当名字）。
    fn name_span<'a>(line: &'a Line<'a>) -> &'a Span<'a> {
        line.spans
            .iter()
            .find(|s| s.content.contains("deepseek-flash"))
            .expect("状态栏里应当有模型名")
    }

    /// 测试里的 `status_line` 一律按「对话视图」调用（tab 指示本身另有专门用例）。
    #[allow(clippy::too_many_arguments)]
    fn status_line(
        palette: &Palette,
        snap: &Snapshot,
        activity: Activity,
        frame: u64,
        now: Instant,
        width: u16,
        health: ApiHealth,
        focused: bool,
    ) -> Line<'static> {
        super::status_line(
            palette,
            snap,
            activity,
            frame,
            now,
            width,
            health,
            focused,
            &EMPTY_EXTRA,
        )
    }

    /// 测试里的「没有扩展状态段」。
    static EMPTY_EXTRA: std::collections::BTreeMap<String, String> =
        std::collections::BTreeMap::new();

    #[test]
    fn activity_line_counts_elapsed_time() {
        let palette = Palette::mocha();
        let now = Instant::now();
        let since = now - Duration::from_millis(3400);
        let line = activity_line(&palette, Activity::Thinking { since }, 0, now, true).unwrap();
        let text = line_text(&line);
        assert!(text.contains("Thinking"), "{text}");
        assert!(text.contains("3.4s"), "{text}");
        assert!(activity_line(&palette, Activity::Idle, 0, now, true).is_none());
    }

    /// 退避重试：右下角那块画 `Retry 1/5 after 2.1s`，**倒计时**（不是固定写「2.1s」）；
    /// 退避结束（新一次请求已经在路上）就退回普通「等响应」，不留下一个 0.0s 的假倒计时。
    #[test]
    fn activity_line_counts_down_a_retry() {
        let palette = Palette::mocha();
        let now = Instant::now();
        let retry = |since: Instant| Activity::Retry {
            since,
            attempt: 1,
            total: 5,
            delay: 2.1,
        };
        // 刚进退避：`Retry 1/5 after 2.1s`
        let text = line_text(&activity_line(&palette, retry(now), 0, now, true).unwrap());
        assert!(text.contains("Retry 1/5"), "{text}");
        assert!(text.contains("after 2.1s"), "{text}");
        // 过了 1 秒：倒计时跟着走
        let later = now + Duration::from_millis(1000);
        let text = line_text(&activity_line(&palette, retry(now), 0, later, true).unwrap());
        assert!(text.contains("after 1.1s"), "倒计时要走：{text}");
        // 退避结束：`Retry` 那半不再有意义，退回 `Waiting…`（等首个响应）
        let done = now + Duration::from_millis(2200);
        let text = line_text(&activity_line(&palette, retry(now), 0, done, true).unwrap());
        assert!(
            text.starts_with("Waiting") || text.contains(" Waiting"),
            "{text}"
        );
        assert!(!text.contains("Retry"), "退避结束不该还挂着 Retry：{text}");
    }

    #[test]
    fn status_line_shows_model_dir_and_usage() {
        let palette = Palette::mocha();
        let snap = Snapshot {
            model: "deepseek-flash".into(),
            reasoning_effort: "high".into(),
            cwd: "~/Projects/pie".into(),
            prompt_tokens: Some(24_048),
            budget: 920_576,
            calls: 2,
            busy: false,
        };
        let text = line_text(&status_line(
            &palette,
            &snap,
            Activity::Idle,
            0,
            Instant::now(),
            100,
            ApiHealth::Unknown,
            true,
        ));
        assert!(text.contains("deepseek-flash"), "{text}");
        assert!(
            text.contains("deepseek-flash high · ~/Projects/pie"),
            "左边一直显示思考深度（`/thinking` 改了能一眼看出）：{text}"
        );
        // 不带 `pie` 前缀（用户点名去掉）——模型名紧跟视图指示（别拿 `contains` 判：cwd 里
        // 完全可能正好叫 pie）
        assert!(text.starts_with("deepseek-flash"), "{text}");
        // 深度为空 → 不占位（`{模型} · {目录}`，不会多一个空段落）
        let no_effort = Snapshot {
            reasoning_effort: String::new(),
            ..snap.clone()
        };
        let plain = line_text(&status_line(
            &palette,
            &no_effort,
            Activity::Idle,
            0,
            Instant::now(),
            100,
            ApiHealth::Unknown,
            true,
        ));
        assert!(
            plain.contains("deepseek-flash · ~/Projects/pie"),
            "深度为空就不占位：{plain}"
        );
        // 24,048 / 920,576 = 2.61…% → 环 + 四舍五入到整数百分比（绝对值不上了）
        assert!(text.contains("3%"), "上下文占比 = 环 + 百分比：{text}");
    }

    #[test]
    fn status_line_trims_long_left_side() {
        let palette = Palette::mocha();
        let snap = Snapshot {
            model: "m".into(),
            cwd: "/very/long/path/that/goes/on/and/on/for/ever/and/ever".into(),
            calls: 0,
            ..Default::default()
        };
        let text = line_text(&status_line(
            &palette,
            &snap,
            Activity::Idle,
            0,
            Instant::now(),
            40,
            ApiHealth::Unknown,
            true,
        ));
        assert!(text.contains("…"), "{text}");
        assert!(
            !text.contains("calls"),
            "没有用量上报时不显示 `0 calls`：{text}"
        );
    }

    /// 上下文占比挂在**左边**（紧跟名字）；**右边**只有活动指示，贴屏幕右边缘。
    #[test]
    fn status_line_groups_usage_and_balance_on_the_left() {
        let palette = Palette::mocha();
        let snap = Snapshot {
            model: "deepseek-flash".into(),
            reasoning_effort: "high".into(),
            cwd: "~/Projects/pie".into(),
            prompt_tokens: Some(24_048),
            budget: 920_576,
            ..Default::default()
        };
        let left = "deepseek-flash high · ~/Projects/pie │";

        // 空闲：左边一串常驻信息，右边什么都没有（剩下的都是填空）
        let idle = line_text(&status_line(
            &palette,
            &snap,
            Activity::Idle,
            0,
            Instant::now(),
            // 宽度要放得下「名字 + 环 + 百分比」——这个用例关心的是两段不互相推挤
            120,
            ApiHealth::Ok,
            true,
        ));
        assert!(idle.starts_with(left), "上下文占比挨着名字：{idle:?}");
        assert!(
            idle.contains("3%"),
            "24048/920576 = 2.6% 四舍五入到 3%：{idle:?}"
        );
        assert_eq!(idle.chars().count(), 120, "整行照旧填满：{idle:?}");
        assert!(!idle.contains("Waiting"), "空闲时右边不该有东西：{idle:?}");

        // 忙时：活动指示贴到右边缘，左边的常驻信息一列不挪
        let since = Instant::now();
        let busy = line_text(&status_line(
            &palette,
            &snap,
            Activity::Waiting { since },
            0,
            Instant::now(),
            120,
            ApiHealth::Ok,
            true,
        ));
        assert!(busy.starts_with(left), "左边不动：{busy:?}");
        assert!(
            busy.ends_with("Waiting… 0.0s"),
            "活动指示在右边缘：{busy:?}"
        );
        assert_eq!(busy.chars().count(), 120, "{busy:?}");

        // 窄窗口：名字截尾，但占比（左）与活动指示（右）都还在
        let narrow = line_text(&status_line(
            &palette,
            &snap,
            Activity::Waiting { since },
            0,
            Instant::now(),
            40,
            ApiHealth::Ok,
            true,
        ));
        assert!(narrow.contains('…'), "名字截尾：{narrow:?}");
        assert!(narrow.contains("3%"), "{narrow:?}");
        assert!(narrow.ends_with("Waiting… 0.0s"), "{narrow:?}");
    }

    #[test]
    fn balance_text_and_detail_cover_the_currency_cases() {
        use crate::llm::{Balance, BalanceInfo};
        let info = |currency: &str, total: &str| BalanceInfo {
            currency: currency.into(),
            total_balance: total.into(),
            granted_balance: "0.00".into(),
            topped_up_balance: total.into(),
        };
        assert_eq!(
            balance_text(&Balance {
                is_available: false,
                balance_infos: vec![],
            }),
            None,
            "一条明细都没就 None"
        );
        assert_eq!(
            balance_text(&Balance {
                is_available: true,
                balance_infos: vec![info("USD", "1.50")],
            }),
            Some("$1.50".into())
        );
        assert_eq!(
            balance_text(&Balance {
                is_available: true,
                balance_infos: vec![info("CNY", "110.00"), info("USD", "1.50")],
            }),
            Some("¥110.00 · $1.50".into()),
            "多币种用 · 连"
        );
        assert_eq!(
            balance_text(&Balance {
                is_available: true,
                balance_infos: vec![info("EUR", "2.00")],
            }),
            Some("EUR 2.00".into()),
            "认不出的币种就用代码"
        );

        let detail = balance_detail(&Balance {
            is_available: false,
            balance_infos: vec![BalanceInfo {
                currency: "CNY".into(),
                total_balance: "0.00".into(),
                granted_balance: "0.00".into(),
                topped_up_balance: "0.00".into(),
            }],
        });
        assert!(
            detail.contains("¥0.00（赠金 ¥0.00 / 充值 ¥0.00）"),
            "{detail}"
        );
        assert!(detail.contains("可调用 API：否"), "{detail}");
    }

    /// 光标同一口径；用量 / 余额本来就用 muted，不动。**只是颜色变，文本一个字不变**。
    #[test]
    fn status_line_dims_when_the_window_loses_focus() {
        let palette = Palette::mocha();
        let snap = Snapshot {
            model: "deepseek-flash".into(),
            reasoning_effort: "high".into(),
            cwd: "/tmp".into(),
            budget: 0, // 不显示用量，省得混进尾部的 muted 分隔符
            ..Default::default()
        };
        let now = Instant::now();
        let line = |focused: bool| {
            status_line(
                &palette,
                &snap,
                Activity::Thinking { since: now },
                0,
                now,
                100,
                ApiHealth::Unknown,
                focused,
            )
        };
        let accent_spans = |line: &Line<'_>| {
            line.spans
                .iter()
                .filter(|s| s.style.fg == Some(palette.accent))
                .count()
        };

        let on = line(true);
        // accent 有三处：名字、转圈、耗时（视图指示 `cr` 已移除）
        assert_eq!(accent_spans(&on), 3, "聚焦：名字 + 转圈 + 耗时：{on:?}");
        assert!(
            name_span(&on).style.add_modifier.contains(Modifier::BOLD),
            "聚焦：名字带粗体"
        );

        let off = line(false);
        assert_eq!(accent_spans(&off), 0, "失焦：一个 accent 都不剩：{off:?}");
        assert!(
            !name_span(&off).style.add_modifier.contains(Modifier::BOLD),
            "失焦：名字不再加粗（变灰就该真的变灰）"
        );
        assert_eq!(
            name_span(&off).style.fg,
            Some(palette.muted),
            "名字降成 muted"
        );
        assert!(
            off.spans
                .iter()
                .all(|s| s.style.fg.is_none() || s.style.fg == Some(palette.muted)),
            "失焦后整行只有 muted 一档：{off:?}"
        );
        assert_eq!(line_text(&on), line_text(&off), "变的是颜色，不是文本");

        // 空闲（右边没活动指示）：失焦时名字一样变灰
        let idle = status_line(
            &palette,
            &snap,
            Activity::Idle,
            0,
            now,
            100,
            ApiHealth::Unknown,
            false,
        );
        assert_eq!(accent_spans(&idle), 0, "{idle:?}");
        assert_eq!(name_span(&idle).style.fg, Some(palette.muted));
    }

    /// `Streaming` 也必须带自己的起点：之前拿 `now` 当 `since` → 一直显示 0.0s。
    #[test]
    fn streaming_counts_from_its_own_start() {
        let palette = Palette::mocha();
        let now = Instant::now();
        let line = activity_line(
            &palette,
            Activity::Streaming {
                since: now - std::time::Duration::from_millis(1500),
            },
            0,
            now,
            true,
        )
        .expect("非空闲就有行");
        let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(text.contains("Responding"), "{text}");
        assert!(text.contains("1.5s"), "要按自己的起点算：{text}");
    }

    /// 新会话（还没任何 provider 上报）显示 `0/<预算> (0.0%)`，而不是 `0 calls`。
    /// 上下文环：12 个外圈点顺时针点亮。0% 全空、100% 全亮。
    #[test]
    fn ring_lights_up_clockwise() {
        // 0% → 两个空白 braille（看不见，靠旁边的 `0%` 说明）
        assert_eq!(ring(0.0), "\u{2800}\u{2800}");
        // 100% → 外圈 12 点全亮（左半格 = 左列全 + 两个右上右下，右半格同理）
        assert_eq!(ring(100.0), "\u{289f}\u{28f9}");
        // 50% → 上边 4 点 + 右边 2 点
        assert_eq!(ring(50.0), "\u{2811}\u{2871}");
        // 超范围不 panic、不越界
        assert_eq!(ring(-5.0), ring(0.0));
        assert_eq!(ring(150.0), ring(100.0));
    }

    #[test]
    fn status_line_shows_zero_usage_before_any_report() {
        let palette = Palette::mocha();
        let snap = Snapshot {
            model: "deepseek-flash".into(),
            cwd: "~/Projects/pie".into(),
            budget: 920_576,
            ..Default::default()
        };
        let text = line_text(&status_line(
            &palette,
            &snap,
            Activity::Idle,
            0,
            Instant::now(),
            100,
            ApiHealth::Unknown,
            true,
        ));
        // 上下文占比现在是一个环 + 百分比（绝对值不上了）
        assert!(text.contains("0%"), "{text}");
        assert!(!text.contains("calls"), "{text}");

        // 窗口没配（预算 0）→ 没有分母，整块不显示
        let no_budget = Snapshot {
            budget: 0,
            calls: 3,
            ..snap.clone()
        };
        let text = line_text(&status_line(
            &palette,
            &no_budget,
            Activity::Idle,
            0,
            Instant::now(),
            100,
            ApiHealth::Unknown,
            true,
        ));
        // 没有用量块 → 一个分隔符都不剩（视图指示 `cr` 里也没有）
        assert_eq!(text.matches('│').count(), 0, "{text}");
        assert!(!text.contains("calls"), "{text}");
    }

    /// 失败后（`retry`）的提示把常规键位换掉：那种时刻该按的是 ⏎；回合进行中则不抢提示。
    #[test]
    fn hint_text_swaps_in_retry_only_when_idle() {
        assert!(hint_text(false, Pending::Retry).contains("重试"));
        assert!(
            !hint_text(true, Pending::Retry).contains("重试"),
            "回合进行中先显示停止 / 滚动"
        );
        assert!(!hint_text(false, Pending::None).contains("重试"));
    }

    /// `-r` 之后「上一轮没答完」的提示：说的是**继续**（不是重试），但也是按 ⏎。
    #[test]
    fn hint_text_says_continue_for_a_pending_turn() {
        let text = hint_text(false, Pending::Continue);
        assert!(text.contains("继续") && text.contains("⏎"), "{text}");
        assert!(!text.contains("失败") && !text.contains("重试"), "{text}");
        assert_eq!(Pending::default(), Pending::None);
        assert!(!Pending::None.is_some() && Pending::Retry.is_some());
    }
}
