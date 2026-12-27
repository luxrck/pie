//! `edit`：一次调用做多个精确替换（含 `all` / `regex` / 诊断 diff）。
//!
//! 原在 `src/tools/core.rs`（单文件）里，拆出来时**逻辑一行没改**，只搬位置 + 补 `use`。

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use super::text::*;
use crate::tools::core::*;
// ⚠ 工具描述（`function.description`）**不能**只靠 doc 注释：schemars 会把 doc 里的单换行
// 合并成空格（`merge_description_lines`），而这里要多行 —— 用下面的
// `#[schemars(description = ...)]` 显式给。
#[derive(Deserialize, JsonSchema)]
#[schemars(description = "一次调用做多个精确替换。\n\n\
**匹配规则**：每个 `oldText` 默认要求**在原文中恰好命中 1 处**；所有 edits 都基于**同一份原文**匹配，不是逐条叠加。\n\n\
要**全量替换**（改名 / 统一格式）给那条加 `all: true`；要**正则**加 `regex: true`（支持环视 / 反向引用）—— 两者的细节、上限与陷阱见字段说明。\n\n\
**编辑纪律**（不做很容易白花一次往返）：\n\
- **改前先 read 你要改的那一段**：oldText 从**最近一次** read 的输出里整段复制（含缩进与空行），别凭记忆写；\n\
- oldText 多带几行上下文（**至少 3 行**），别用单行或高重复片段（`}`、`return …`、表格行）—— 命中多次时会把每一处的行号与上下文列出来；\n\
- 同一次调用的多条 edits **互不依赖**：不能引用另一条 edit 的新文本（要级联就分两次调用）；\n\
- **任何一条不成立，整次调用什么都不写入**（原子）→ 重新 read 再改，不要接着用旧内容；\n\
- 改动较大或相邻，就用**一条** edit 覆盖整块，不要拆成多条挨着的 edits。\n\n\
oldText 找不到 / 命中多处 **不算工具故障**（头区是 `replaced: 0` + `applied: false`，不是 `status: failed`）：\n\
正文先说“没有写入任何内容”，再给「原文里最接近的位置 + unified diff」\n\
（`-` 是你写的、`+` 是原文实际内容，`@@` 第二个行号是原文行号）和下一步提示 ——\n\
照 `+` 侧原样重抄（或加长锢点 / 加 `\"all\": true` / 拆成两次调用）再试一次就行。")]
pub struct Edit {
    /// Path to the file to edit (relative or absolute)
    pub path: String,
    /// One or more targeted replacements. Each edit is matched against the original file, not incrementally. Do not include overlapping or nested edits. If two changes touch the same block or nearby lines, merge them into one edit instead.
    #[serde(deserialize_with = "deserialize_edits")]
    pub edits: Vec<EditOp>,
}

// `edits` 数组的元素。**故意不加 doc 注释**：`items` 不该带 description，
// 而 schemars 会把结构体 doc 填上去。
#[derive(Deserialize, JsonSchema)]
#[allow(non_snake_case)]
pub struct EditOp {
    /// Exact text for one targeted replacement. By default it must be **unique** in the original file; set `all: true` to replace **every** occurrence (still at least one). Must not overlap any other edits[].oldText in the same call.
    pub oldText: String,
    /// Replacement text for this targeted edit.
    pub newText: String,
    /// 把 `oldText` 的**每一处**都替换掉（默认要求唯一；`all` 时至少命中一次，返回的 `replaced` 是**实际替换处数**）。
    /// 仅在确实要「全量改名」时用；命中过多（> 500 处）会被拒绝，改用 `writ` 或更长的锚点。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub all: bool,
    /// 把 `oldText` 当**正则**（默认仍是字面匹配）。`newText` 里 `$1`/`${name}` 取捕获组、`$$` 是字面 `$`。
    /// 默认不跨行（`.` 不匹配换行）：跨行加 `(?s)`，按行锚点用 `(?m)`。零宽匹配会被拒。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub regex: bool,
}

/// `edits` 的反序列化：**接受模型常发错的两种形状**。
///
/// 实测（pi 的 `prepareEditArguments` 里点名过 Opus 4.6 / GLM-5.1）：有的模型把整个 `edits`
/// 发成一个 JSON **字符串**，有的直接发**单个对象**而不是单元素数组。两种都修掉 ——
/// 报「参数解析失败」白花一次往返，而意图是明确的。
fn deserialize_edits<'de, D>(deserializer: D) -> Result<Vec<EditOp>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error as _;
    let raw = Value::deserialize(deserializer)?;
    let raw = match raw {
        Value::String(text) => serde_json::from_str(&text).map_err(D::Error::custom)?,
        other => other,
    };
    let array = match raw {
        Value::Array(_) => raw,
        Value::Object(_) => Value::Array(vec![raw]),
        other => {
            return Err(D::Error::custom(format!(
                "edits 必须是数组（收到 {}）",
                match other {
                    Value::Null => "null",
                    Value::Bool(_) => "布尔",
                    Value::Number(_) => "数字",
                    _ => "未知",
                }
            )));
        }
    };
    serde_json::from_value(array).map_err(D::Error::custom)
}

/// 把**可兼容的重叠** ops 合并（git merge 语义：重叠区两边都保持原文 → 不冲突）。
///
/// 每个 op 用「公共前/后缀」拆成三段：`[保持的前缀][改动][保持的后缀]`。
/// 两个 op 若**改动区间**（在原文坐标里）不相交，就一定能合：把并集区间里各自那段换掉即可。
/// 若改动区间相交 → 真的是同一处被两种方式改过，报冲突（交给 `problems`）。
pub(crate) fn merge_compatible(
    content: &str,
    replacements: &mut Vec<(usize, usize, String)>,
    labels: &mut Vec<String>,
) {
    // (op 下标, 改动区间 in 原文, 改动后的文本)
    loop {
        let mut merged_any = false;
        let n = replacements.len();
        'outer: for i in 0..n {
            for j in (i + 1)..n {
                let (si, ei, _) = replacements[i];
                let (sj, ej, _) = replacements[j];
                if sj >= ei || si >= ej {
                    continue; // 不相交
                }
                let a = changed_span(content, &replacements[i]);
                let b = changed_span(content, &replacements[j]);
                let insertion = |(s, e, text): &(usize, usize, String)| s == e && !text.is_empty();
                let conflicting_inserts =
                    insertion(&a) && insertion(&b) && a.0 == b.0 && a.2 != b.2;
                if (a.0 < b.1 && b.0 < a.1) || conflicting_inserts {
                    // 改动区间相交 → 冲突（这里不 push，交给外层统一报，避免重复）
                    continue;
                }
                // 兼容：按改动位置把并集区间重建
                let (start, end) = (si.min(sj), ei.max(ej));
                let mut chunks = vec![a, b];
                // 同一起点先插入再替换。两个锚点要求相同的插入时只应用一次。
                chunks.sort_by_key(|c| (c.0, c.1));
                chunks.dedup();
                let mut out = String::with_capacity(end - start);
                let mut pos = start;
                for (cs, ce, text) in chunks {
                    out.push_str(&content[pos..cs]);
                    out.push_str(&text);
                    pos = ce;
                }
                out.push_str(&content[pos..end]);
                replacements[i] = (start, end, out);
                labels[i] = format!("{}+{}", labels[i], labels[j]);
                replacements.remove(j);
                labels.remove(j);
                merged_any = true;
                break 'outer;
            }
        }
        if !merged_any {
            break;
        }
    }
}

/// 一个 op 的「改动区间」（原文坐标）：用公共前/后缀剥掉保持不变的头尾。
///
/// 返回 `(start, end, 改动后的文本)`；`start == end` 表示纯插入，`文本` 为空表示纯删除。
fn changed_span(content: &str, op: &(usize, usize, String)) -> (usize, usize, String) {
    let (start, end, new) = op;
    let old = &content[*start..*end];
    let oc: Vec<char> = old.chars().collect();
    let nc: Vec<char> = new.chars().collect();
    let mut p = 0usize;
    while p < oc.len() && p < nc.len() && oc[p] == nc[p] {
        p += 1;
    }
    let mut q = 0usize;
    while q < oc.len() - p && q < nc.len() - p && oc[oc.len() - 1 - q] == nc[nc.len() - 1 - q] {
        q += 1;
    }
    // 把字符下标换算回字节下标
    let byte_at = |chars: &[char], n: usize, base: usize, s: &str| -> usize {
        base + chars[..n]
            .iter()
            .map(|c| c.len_utf8())
            .sum::<usize>()
            .min(s.len() - base)
    };
    let cs = byte_at(&oc, p, *start, content);
    let ce = byte_at(&oc, oc.len() - q, *start, content);
    let ns = byte_at(&nc, p, 0, new);
    let ne = byte_at(&nc, nc.len() - q, 0, new);
    (cs, ce, new[ns..ne].to_string())
}

/// 回溯引擎的步数上限：超过就报错（而不是把 `edit` 卡死）。
///
/// `edit` 只处理单个文件、且目标是换掉一小段文本，正常模式几万步内必然匹配完；
/// 而 `(a+)+$` 这类灾难性回溯会在毫秒级冲破它。
const FANCY_BACKTRACK_LIMIT: usize = 100_000;

/// `fancy-regex` 没有 `expand`（`regex` 才有）→ 自己展开 `$1` / `${name}` / `$$` / `$0`。
fn expand_groups(caps: &fancy_regex::Captures<'_, str>, tpl: &str) -> String {
    let mut out = String::with_capacity(tpl.len());
    let mut chars = tpl.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '$' {
            out.push(c);
            continue;
        }
        match chars.peek().copied() {
            Some('$') => {
                chars.next();
                out.push('$');
            }
            Some('{') => {
                chars.next();
                let mut name = String::new();
                for c in chars.by_ref() {
                    if c == '}' {
                        break;
                    }
                    name.push(c);
                }
                if let Some(m) = caps.name(&name) {
                    out.push_str(m.as_str());
                }
            }
            Some(d) if d.is_ascii_digit() => {
                let mut num = String::new();
                while let Some(d) = chars.peek().copied().filter(char::is_ascii_digit) {
                    num.push(d);
                    chars.next();
                }
                if let Ok(idx) = num.parse::<usize>()
                    && let Some(m) = caps.get(idx)
                {
                    out.push_str(m.as_str());
                }
            }
            _ => out.push('$'),
        }
    }
    out
}

/// 一次 `all: true` 最多替换多少处：再多几乎肯定是锚点太宽（`}` / 空格 / 常见词），
/// 与其把文件改烂，不如让模型换更长的锚点或 `writ`。
/// 重叠但**兼容**的 ops 会被合并（重叠区两边都保持原文）。
///
/// ```
/// # fn main() {
/// // "abcdefg"：edit1 只改 e，edit2 只改 f —— 重叠区 "cde" 两边都说"保持原文" → 合
/// # }
/// ```
const _: () = ();

pub(crate) const MAX_ALL_REPLACEMENTS: usize = 500;

/// 诊断 diff 的**格子上限**（`oldText 行数 × 实际比较的原文行数`）：过了就只在锚点附近开窗口。
///
/// 诊断只在「oldText 找不到」这条错误路径上跑 —— 一次几 MB 可以接受，但不能因为一份 5 万行的
/// 文件把内存吃穿（LCS 表是 `u32`，200 万格 = 8 MB）。
const DIFF_MAX_CELLS: usize = 2_000_000;

/// 开窗口时在 oldText **前面**留多少行上下文（窗口尾部不再外扩：多出来的行只会变成一堆
/// 「原文多出来的 `+`」噪声）。
const DIFF_CONTEXT: usize = 3;

/// 行级 LCS → **unified diff**（与 `git diff` 同形：`@@` 头 + ` `/`-`/`+` 三类行）。
///
/// `old` = 模型抄的那段（`-` 侧，行号从 1 起）；`window` = 原文的一段（`+` 侧）；`offset` =
/// `window` 在原文里的 0 基行偏移 —— 所以 `@@` 的 `+` 侧报的是**原文真实行号**，模型能直接拿它去
/// `read` 回来。
///
/// **不按位置配对**：以前是 `old[k]` ↔ `window[k]` 逐行硬比，oldText 漏抄 / 多抄一行时，后面所有
/// 本来相同的行都会被报成一对 `-`/`+`，看起来像「整段都变了」。这里先算行的 LCS 再回溯
/// （git 的 Myers 只是同一目标的更快实现，输出形状一致）。
pub(crate) fn unified_diff(old: &[&str], window: &[&str], offset: usize) -> String {
    const MAX_LINES: usize = 60;

    /// 一条 diff 行：`tag` 是 ` `/`-`/`+`，`a`/`b` 是它在两侧的行号（1 起）。
    struct Op<'a> {
        tag: u8,
        text: &'a str,
        a: usize,
        b: usize,
    }

    let (n, m) = (old.len(), window.len());
    if n == 0 || m == 0 {
        return String::new();
    }
    // `lcs[i][j]` = old[i..] 与 window[j..] 的 LCS 长度（oldText 通常几十行，window 由
    // `DIFF_MAX_CELLS` 卡过 → 这张表有上界）
    let stride = m + 1;
    let mut lcs = vec![0u32; (n + 1) * stride];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            lcs[i * stride + j] = if old[i] == window[j] {
                lcs[(i + 1) * stride + j + 1] + 1
            } else {
                lcs[(i + 1) * stride + j].max(lcs[i * stride + j + 1])
            };
        }
    }

    // 回溯：相同就保留；两边都不同时先删后增（与 git 的 `-` 在 `+` 前一致）
    let mut ops: Vec<Op> = Vec::with_capacity(n + m);
    let (mut i, mut j) = (0usize, 0usize);
    let (mut a, mut b) = (1usize, offset + 1);
    while i < n && j < m {
        if old[i] == window[j] {
            ops.push(Op {
                tag: b' ',
                text: old[i],
                a,
                b,
            });
            (i, j, a, b) = (i + 1, j + 1, a + 1, b + 1);
        } else if lcs[(i + 1) * stride + j] >= lcs[i * stride + j + 1] {
            ops.push(Op {
                tag: b'-',
                text: old[i],
                a,
                b,
            });
            (i, a) = (i + 1, a + 1);
        } else {
            ops.push(Op {
                tag: b'+',
                text: window[j],
                a,
                b,
            });
            (j, b) = (j + 1, b + 1);
        }
    }
    for text in &old[i..] {
        ops.push(Op {
            tag: b'-',
            text,
            a,
            b,
        });
        a += 1;
    }
    for text in &window[j..] {
        ops.push(Op {
            tag: b'+',
            text,
            a,
            b,
        });
        b += 1;
    }

    // 改动位置 → 各自扩 `CONTEXT` 行上下文 → 挨着 / 重叠的合成一个 hunk
    let mut hunks: Vec<(usize, usize)> = Vec::new();
    for (k, op) in ops.iter().enumerate() {
        if op.tag == b' ' {
            continue;
        }
        let (from, to) = (
            k.saturating_sub(DIFF_CONTEXT),
            (k + DIFF_CONTEXT).min(ops.len() - 1),
        );
        match hunks.last_mut() {
            Some(last) if from <= last.1 + 1 => last.1 = last.1.max(to),
            _ => hunks.push((from, to)),
        }
    }
    if hunks.is_empty() {
        return String::new(); // 逐行一致（只可能差在行尾换行之类）→ 不硬凑一个空 diff
    }

    let mut out = vec![
        "--- 你的 oldText".to_string(),
        "+++ 原文实际内容".to_string(),
    ];
    // 行数预算：先切出要显示的段。**第一处就超预算时截它自己**（总比只给两行文件头强），
    // 后面的 hunk 直接不要 —— 模型要的是「改哪了」，不是整份文件。
    let mut shown: Vec<(usize, usize)> = Vec::new();
    let mut truncated = false;
    let mut budget = MAX_LINES;
    for (from, to) in &hunks {
        let len = to - from + 1;
        if len > budget {
            truncated = true;
            if shown.is_empty() {
                shown.push((*from, *from + budget.max(1) - 1));
            }
            break;
        }
        budget -= len;
        shown.push((*from, *to));
    }

    for (from, to) in shown {
        let hunk = &ops[from..=to];
        // `@@` 头：两侧各自的起点与行数。纯插入 / 纯删除时那一侧是 0 行，起点取「前一行」
        // （git 的 `-0,0` / `+4,0` 就是这个规矩）。
        let a_start = hunk
            .iter()
            .find(|o| o.tag != b'+')
            .map_or(hunk[0].a - 1, |o| o.a);
        let b_start = hunk
            .iter()
            .find(|o| o.tag != b'-')
            .map_or(hunk[0].b - 1, |o| o.b);
        let a_len = hunk.iter().filter(|o| o.tag != b'+').count();
        let b_len = hunk.iter().filter(|o| o.tag != b'-').count();
        out.push(format!(
            "@@ -{} +{} @@",
            diff_span(a_start, a_len),
            diff_span(b_start, b_len)
        ));
        out.extend(hunk.iter().map(|o| format!("{}{}", o.tag as char, o.text)));
    }
    if truncated {
        out.push(format!("…（diff 已截断，共 {} 处改动）", hunks.len()));
    }
    out.join("\n")
}

/// `@@` 里的一段：`起点,行数`；行数为 1 时省略逗号（与 git 的写法一致）。
pub(crate) fn diff_span(start: usize, len: usize) -> String {
    if len == 1 {
        start.to_string()
    } else {
        format!("{start},{len}")
    }
}

impl Tool for Edit {
    async fn call(self, ctx: Ctx) -> ToolResult {
        let Self { path, edits } = self;
        let p = match super::text::write_target(super::resolve_path(&ctx, &path)) {
            Ok(p) => p,
            Err(e) => return err(format!("无法编辑 {path}: {e}")),
        };
        // 读-改-写整段持锁：同一文件的另一条 edit 会在这儿等（`parallel_tools` 下并发是常态，
        // 不加锁会各读一份原文、后写的覆盖先写的）。不同文件照样并行。
        let _lock = file_lock(&p).lock_owned().await;
        if !p.exists() {
            return err(format!("文件不存在: {path}"));
        }
        let raw = match std::fs::read_to_string(&p) {
            Ok(c) => c,
            Err(e) => return err(format!("无法读取 {path}: {e}")),
        };
        // BOM：模型看不见它（`read` 输出里也不会带上一个能照抄的字符）→ 匹配前剥掉、写回时原样加回。
        let (bom, raw_body) = split_bom(&raw);
        // CRLF：`read` 用 `lines()` 显示，`\r\n` 在模型眼里就是 `\n`（它照抄的 `oldText` 只有 `\n`）。
        // 所以**匹配一律在 LF 文本上做**，写回时按「每一行自己的行尾」还原（见 [`splice_text`]）。
        let normalized = normalize_to_lf(raw_body);
        let content: &str = &normalized;
        if edits.is_empty() {
            return err("edits 不能为空");
        }

        // 列表里回显的片段最多 120 字（超长的报错会把工具结果撑大）
        let clip = |s: &str| -> String {
            let t: String = s.chars().take(120).collect();
            if s.chars().count() > 120 {
                format!("{t}…")
            } else {
                t
            }
        };

        // —— 诊断：oldText 找不到时，给出「原文里最接近的位置 + unified diff」——
        // 拿 oldText 里最长的一行当锚（最可能是唯一标识），在原文里找字符级最相似的一行
        // （用 LCS 近似 `difflib.ratio()`）；锚行相似度 < 50% 就不给（宁可不给，不给误导）。
        // 定位到锚之后，把 oldText 与原文**逐行做 LCS** 再出 diff —— 不是按位置配对，见 `unified_diff`。
        let lcs_len = |a: &[char], b: &[char]| -> usize {
            let mut prev = vec![0usize; b.len() + 1];
            let mut cur = vec![0usize; b.len() + 1];
            for &ca in a {
                for (j, &cb) in b.iter().enumerate() {
                    cur[j + 1] = if ca == cb {
                        prev[j] + 1
                    } else {
                        cur[j].max(prev[j + 1])
                    };
                }
                std::mem::swap(&mut prev, &mut cur);
            }
            prev[b.len()]
        };
        let nearest_fragment = |content: &str, old: &str| -> String {
            let old_lines: Vec<&str> = old.lines().collect();
            let c_lines: Vec<&str> = content.lines().collect();
            if old_lines.is_empty() || c_lines.is_empty() {
                return String::new();
            }
            let anchor_idx = (0..old_lines.len())
                .max_by_key(|&k| old_lines[k].trim().chars().count())
                .unwrap_or(0);
            let anchor: Vec<char> = old_lines[anchor_idx].trim().chars().collect();
            if anchor.is_empty() {
                return String::new();
            }
            let mut best: Option<(usize, f64)> = None;
            // 字符级比对也要有预算，避免一行压缩后的源码让失败诊断卡住工具。
            let mut remaining = DIFF_MAX_CELLS;
            for (i, line) in c_lines.iter().enumerate() {
                let line = line.trim();
                let len = line.chars().count();
                // 长度差距过大时，即使较短的一行全部匹配，相似度也达不到 50%。
                if len.min(anchor.len()).saturating_mul(3) < len.max(anchor.len()) {
                    continue;
                }
                let cells = len.saturating_mul(anchor.len());
                if cells > remaining {
                    return String::new();
                }
                remaining -= cells;
                let cand: Vec<char> = line.chars().collect();
                let total = anchor.len() + cand.len();
                let r = if total == 0 {
                    1.0
                } else {
                    2.0 * lcs_len(&anchor, &cand) as f64 / total as f64
                };
                if best.is_none_or(|(_, br)| r > br) {
                    best = Some((i, r));
                }
            }
            let Some((best_i, best_r)) = best else {
                return String::new();
            };
            if best_r < 0.5 {
                return String::new();
            }
            let start = best_i.saturating_sub(anchor_idx);
            // 整份文件比一遍最准（即使锚点估偏了，LCS 也能对齐）；文件大到表装不下就只在锚点
            // 附近开窗口 —— 窗口 = oldText 行长 + **前端** `DIFF_CONTEXT` 行上下文，再受
            // [`DIFF_MAX_CELLS`] 约束（窗口尾部不外扩：那只会多出一堆「原文多出来的 `+`」）。
            let window = (old_lines.len() + DIFF_CONTEXT)
                .min((DIFF_MAX_CELLS / (old_lines.len() + 1)).saturating_sub(1));
            if window == 0 {
                return String::new();
            }
            let (from, to) = if c_lines.len() <= window {
                (0, c_lines.len())
            } else {
                let from = start.saturating_sub(window.saturating_sub(old_lines.len()));
                (from, (from + window).min(c_lines.len()))
            };
            let diff = unified_diff(&old_lines, &c_lines[from..to], from);
            let body = if diff.is_empty() {
                "    （逐行比对没有差异：多半只差在行尾空白 / 换行）".to_string()
            } else {
                diff.lines()
                    .map(|l| format!("    {l}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            format!(
                "原文里最接近的位置在第 {} 行（锚行相似度 {:.0}%）—— 与你的 oldText 的 diff\
                 （`-` 是你写的、`+` 是原文实际的样子；`@@` 后的第二个行号是原文行号）：\n{body}",
                start + 1,
                best_r * 100.0
            )
        };

        // 每处出现的**行号 + 上下文**：不必再 read 一遍就能判断该给哪处加长（`not_unique` 的典型是
        // 「oldText 太短」，见 stats：9 次里含 `}` 这种一字符的）。
        const MAX_SHOWN: usize = 6;
        const CTX_LINES: usize = 2;
        let occurrences = |hits: &[(usize, usize, String)], matched: usize| -> String {
            let lines: Vec<&str> = content.lines().collect();
            let mut out = vec![format!("    出现在 {matched} 处：")];
            for (k, &(byte, end, _)) in hits.iter().take(MAX_SHOWN).enumerate() {
                let span = content[byte..end].lines().count().max(1);
                let first = content[..byte].matches('\n').count() + 1; // 起始行（1 起）
                let from = first.saturating_sub(1 + CTX_LINES);
                let to = (first - 1 + span + CTX_LINES).min(lines.len());
                out.push(format!(
                    "      #{} 第 {}-{} 行：",
                    k + 1,
                    first,
                    first + span - 1
                ));
                for (idx, line) in lines[from..to].iter().enumerate() {
                    let n = from + idx + 1;
                    let mark = if (first..first + span).contains(&n) {
                        '▸'
                    } else {
                        ' '
                    };
                    out.push(format!("      {mark}{n:>5}| {line}"));
                }
            }
            if matched > MAX_SHOWN {
                out.push(format!("      …（共 {matched} 处，只列前 {MAX_SHOWN} 处）"));
            }
            out.join("\n")
        };

        let mut replacements: Vec<(usize, usize, String)> = Vec::new(); // (start, end, new)
        let mut labels: Vec<String> = Vec::new();
        // 两类结局分开收：
        // - `problems`：**这次没改成**（找不到 / 命中多处 / 重叠 / `all` 太宽）→ 回 `applied: false`；
        // - `hard`：**参数真不合法**（空 oldText / 非法正则 / 零宽 / 回溯超限）→ 回 `status: failed`。
        let mut problems: Vec<String> = Vec::new();
        let mut hard: Vec<String> = Vec::new();
        // 当前文件内容的 hash（**惰性算**：只有真要为某条 oldText 出诊断时才需要）
        let mut current_hash: Option<String> = None;

        for (i, e) in edits.iter().enumerate() {
            let old = e.oldText.as_str();
            let new = e.newText.as_str();
            if old.is_empty() {
                hard.push(format!("edits[{i}].oldText 必须是非空字符串"));
                continue;
            }
            // ① 找命中：字面用 `match_indices`；正则用 `captures_iter`（零宽直接拒）
            // 先限制保留的命中数，避免宽匹配在检查上限之前复制数百万份 newText。
            let mut matched = 0;
            let mut hits = Vec::new();
            let keep = if e.all {
                MAX_ALL_REPLACEMENTS
            } else {
                MAX_SHOWN
            };
            if e.regex {
                // 统一用回溯引擎（fancy-regex）：支持环视 / 反向引用；不需要回溯时它自己委托给
                // `regex`（线性）。步数上限把它关在笼子里 —— 模型写错模式也不会把 `edit` 挂死。
                let re = match fancy_regex::RegexBuilder::new(old)
                    .backtrack_limit(FANCY_BACKTRACK_LIMIT)
                    .build()
                {
                    Ok(re) => re,
                    Err(err) => {
                        hard.push(format!(
                            "edits[{i}].oldText 不是合法正则（`regex: true`）：{err}"
                        ));
                        continue;
                    }
                };
                let mut failure = None;
                for caps in re.captures_iter(content) {
                    let caps = match caps {
                        Ok(c) => c,
                        Err(err) => {
                            failure = Some(format!(
                                "回溯超限或匹配失败：{err}\n\
                                 提示：避免 `(a+)+` 这类嵌套量词（灾难性回溯）。"
                            ));
                            break;
                        }
                    };
                    let Some(m) = caps.get(0) else {
                        failure = Some("匹配没有整体捕获组".to_string());
                        break;
                    };
                    if m.start() == m.end() {
                        failure = Some(format!(
                            "命中了**零宽**片段（位置 {}）：这种正则会无限替换（`x*` / `^` / `\\b`），\
                             请加非空约束（`x+` / `^.+`），或先用 `rg -n` 确认想要的匹配。",
                            m.start()
                        ));
                        break;
                    }
                    matched += 1;
                    if matched <= keep {
                        let text = if e.all || matched == 1 {
                            expand_groups(&caps, new)
                        } else {
                            String::new()
                        };
                        hits.push((m.start(), m.end(), text));
                    }
                }
                if let Some(why) = failure {
                    hard.push(format!("edits[{i}].oldText 在 {path} 里：{why}"));
                    continue;
                }
            } else {
                for (start, piece) in content.match_indices(old) {
                    matched += 1;
                    if matched <= keep {
                        let text = if e.all || matched == 1 {
                            new.to_string()
                        } else {
                            String::new()
                        };
                        hits.push((start, start + piece.len(), text));
                    }
                }
            }
            if matched == 0 {
                if e.regex {
                    problems.push(format!(
                        "edits[{i}].oldText（正则）在 {path} 里没有命中：{:?}\n\
                             提示：先在 shell 里试 `rg -n '<pattern>' <path>`；常见原因 —— \
                             `.` 不匹配换行（跨行加 `(?s)`）、`^`/`$` 需按行用 `(?m)`、贪婪改 `.*?`。",
                        clip(old)
                    ));
                    continue;
                }
                let mut msg = vec![format!(
                    "edits[{i}].oldText 在 {path} 中找不到（区分大小写）：{:?}",
                    clip(old)
                )];
                // 诊断 1：引用了同一次调用里另一条 edit 的产物
                for (j, other) in edits.iter().enumerate() {
                    if j == i {
                        continue;
                    }
                    let other_new = other.newText.as_str();
                    if !other_new.is_empty() && other_new.contains(old) {
                        msg.push(format!(
                            "    提示：这段文本出现在 edits[{j}].newText 里 —— edits 是对**原文**一次性应用的，\
                             不能引用同一次调用中另一条 edit 产生的文本；请拆成两次调用。"
                        ));
                        break;
                    }
                }
                // 诊断 2：只差空白 / 缩进 / 换行（两边都去掉所有空白再比）
                let norm =
                    |s: &str| -> String { s.chars().filter(|c| !c.is_whitespace()).collect() };
                let (old_norm, content_norm) = (norm(old), norm(content));
                if !old_norm.is_empty() && content_norm.contains(&old_norm) {
                    msg.push(
                        "    提示：忽略空白/换行后能匹配上 → 多半是缩进或空行与原文不完全一致（请从刚读到的内容里整段复制）。"
                            .to_string(),
                    );
                }
                // 诊断 3：原文里最接近的位置 + unified diff（一眼看出差在哪、该抄哪一行，不必再 read 一遍）
                let hint = nearest_fragment(content, old);
                if !hint.is_empty() {
                    msg.push(format!("    {hint}"));
                }
                // 诊断 4：会话级 read 快照 —— 「文件已变」与「你记错了」要的下一步不一样：
                // 前者得重新 read（整个文件都可能旧了），后者只是「别凭记忆写」（不点破的话
                // 模型会去猜缩进，白白多绕一两轮）。
                let hash =
                    current_hash.get_or_insert_with(|| crate::config::hash_id(raw.as_bytes()));
                // 读过的行区间：「文件没变、但**你压根没读过这一段**」是最难自查的情形，要直接点破。
                let ranges = |mark: &ReadMark| -> String {
                    if mark.ranges.is_empty() {
                        return "（未记到范围）".to_string();
                    }
                    mark.ranges
                        .iter()
                        .map(|(s, e)| {
                            if s == e {
                                format!("第 {s} 行")
                            } else {
                                format!("第 {s}-{e} 行")
                            }
                        })
                        .collect::<Vec<_>>()
                        .join("、")
                };
                msg.push(match ctx.state.get_or_init(ReadSnapshots::default).last(&p) {
                    Some(mark) if mark.hash != *hash => "    提示：这个文件在你上次 read 之后**已被改动** —— \
                         你手上那段是旧副本；请重新 read 后整段复制（整个文件都可能已变，不只这一处）。"
                        .to_string(),
                    Some(mark) => format!(
                        "    提示：文件内容与你上次 read 到的完全一致（那次读到的是{}）—— \
                         若这段不在那个范围里，就是你从没读过它：请 read 到那一段再整段复制，别凭记忆写。",
                        ranges(&mark)
                    ),
                    None => "    提示：本次会话你还没（用 `read`）读过这个文件 —— 先 read 一次再改。".to_string(),
                });
                problems.push(msg.join("\n"));
                continue;
            }
            if matched > 1 && !e.all {
                let mut msg = vec![format!(
                    "edits[{i}].oldText 在 {path} 中出现 {matched} 次，必须唯一：{:?}",
                    clip(old)
                )];
                msg.push(occurrences(&hits, matched));
                msg.push(
                    "    提示：把 oldText 加长到能唯一确定位置（多带几行上下文），与相邻改动合并成一个 edit，\
                     或者——**确实要全量替换**时——给这条加 `\"all\": true`。"
                        .to_string(),
                );
                problems.push(msg.join("\n"));
                continue;
            }
            // `all` 的护栏：一次改掉几百处几乎肯定是锚点选错了（`}` / 空格 / 常见词）
            if matched > MAX_ALL_REPLACEMENTS {
                problems.push(format!(
                    "edits[{i}].oldText 命中 {matched} 处，超过 `all` 的上限 {MAX_ALL_REPLACEMENTS}：\
                     这条锚点太宽（像 `}}` / 空格 / 常见词）。请用更长的锚点、分段替换，或改用 `writ` 重写整个文件。"
                ));
                continue;
            }
            // 注意：两种找法都是**非重叠**的（字面 `match_indices` / 正则 `captures_iter`）
            for (nth, (start, end, text)) in hits.into_iter().enumerate() {
                replacements.push((start, end, text));
                labels.push(if e.all {
                    format!("edits[{i}] #{nth}", nth = nth + 1)
                } else {
                    format!("edits[{i}]")
                });
            }
        }

        // 重叠但**不冲突**的 ops 先合并（git merge 的语义：重叠区两边都说"保持原文"就能合）。
        // 合并失败的（真的对同一处给出不同改法）留在 `problems` 里。
        merge_compatible(content, &mut replacements, &mut labels);

        // 真的替换了几处（`all` 之后 ≠ `edits.len()`）——返回给模型对账用
        let replaced_total = replacements.len();

        let mut order: Vec<usize> = (0..replacements.len()).collect();
        order.sort_by_key(|&k| replacements[k].0);
        for pair in order.windows(2) {
            let (a, b) = (pair[0], pair[1]);
            if replacements[b].0 < replacements[a].1 {
                problems.push(format!(
                    "edits 存在重叠：{} 与 {}（合并失败——重叠区被两边以不同方式改过；\
                     请合并成一个 edit，或拆成两次调用）",
                    labels[a], labels[b]
                ));
            }
        }

        if !hard.is_empty() {
            // 这些是**参数本身不合法**（不是“没改成”）：保持 `status: failed`，
            // 让模型看到“你给我的东西不能用”，而不是“文件里没这段”。
            return err(format!(
                "edit 参数不合法（**未写入任何内容**）：\n{}",
                hard.iter()
                    .map(|m| format!("- {m}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            ));
        }

        if !problems.is_empty() {
            // **没匹配上不是工具故障**：工具跑完了，只是这次一条也没应用。
            // 所以不走 `err(..)`（那会让会话层加 `[工具错误]` + `status: failed`，
            // 读起来像“工具崩了”，会诱导模型去绕 —— 实测踩过）。
            // 改成 `replaced: 0` + `applied: false`：内容仍原样回给模型，
            // 但语义是“这次没改，原因在下面，下一步很明确”。
            let mut body = format!(
                "没有写入任何内容：{} 条 edits 未能应用（所有 edits 对**同一份原文**一次性应用）。",
                problems.len()
            );
            if raw_body != content {
                // 匹配是在 LF 文本上做的，模型手上的 `oldText` 也该是 LF（`read` 就是这么显示的）。
                // 这条只在它硬塞了 `\r` 之类的时候才有用。
                body.push_str(
                    "\n\n（这个文件是 CRLF 行尾；`read` 显示的是 LF，按 LF 写 `oldText` 就行 \
                     —— 写回时会保留原来的行尾）",
                );
            }
            for problem in &problems {
                body.push_str("\n\n");
                body.push_str(problem);
            }
            return Ok(ToolOutput {
                headers: vec![
                    ("replaced".into(), json!(0)),
                    ("applied".into(), json!(false)),
                ],
                ..ToolOutput::text(body)
            });
        }

        let out = format!("{bom}{}", splice_text(raw_body, &replacements, &order));
        // 原子写：写回失败 / 写到一半崩掉不能留下半截源码（`fs::write` 是就地截断）。
        if let Err(e) = crate::storage::write_atomic(&p, out.as_bytes()) {
            return err(format!("写入失败 {path}: {e}"));
        }
        Ok(ToolOutput {
            headers: vec![("replaced".into(), json!(replaced_total))],
            ..ToolOutput::text("")
        })
    }
}
