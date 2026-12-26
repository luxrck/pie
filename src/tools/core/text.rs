//! 跨工具共用的文本与快照件：BOM / 换行归一 / splice / 文件锁，以及 `read` 快照（`edit` 用）。
//!
//! 原在 `src/tools/core.rs`（单文件）里，拆出来时**逻辑一行没改**，只搬位置 + 补 `use`。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use crate::sync::LockExt;
/// 一次（或几次）read 留下的痕迹：整文件内容 hash + **读过的行区间**（1 起、闭区间）。
#[derive(Clone)]
pub(crate) struct ReadMark {
    pub(crate) hash: String,
    /// 读过的行区间（合并过的）。文件一变就清空 —— 旧范围对新内容没意义。
    pub(crate) ranges: Vec<(usize, usize)>,
}

/// 会话级的 **read 快照**：绝对路径 → [`ReadMark`]（只存 hash 与行号，**不存内容**）。
///
/// 只服务一件事：`edit` 在 `oldText` 找不到时区分「你抄错了」与「**你手上那份是旧的**」——
/// 后者工具自己看不出来（它无状态，只认磁盘上的当前内容），而那是 `not_found` 的主要成因。
/// 行区间是后加的：实测失败里 34% 是「本会话压根没读过这个文件」、有 read 的那批里 77% 只
/// **局部读**过 —— 光说「文件变了」不够，得把「你读过的是哪几行」摆出来。
#[derive(Default)]
pub(crate) struct ReadSnapshots(std::sync::Mutex<HashMap<PathBuf, ReadMark>>);

impl ReadSnapshots {
    /// 记一笔：`hash` 是**整文件**内容的 id（流式算的，见 [`TextScan`]），`lines` 是这次实际
    /// 读到的行区间。
    pub(crate) fn record(&self, path: &Path, hash: String, lines: (usize, usize)) {
        let mut map = self.0.lock_ok();
        let mark = map.entry(snapshot_key(path)).or_insert_with(|| ReadMark {
            hash: hash.clone(),
            ranges: Vec::new(),
        });
        if mark.hash != hash {
            // 文件变了：旧的行号对新内容没意义
            mark.hash = hash;
            mark.ranges.clear();
        }
        // 插入并按需合并（相邻 / 重叠都并 —— 多次局部 read 会拼成几段）
        mark.ranges.push(lines);
        mark.ranges.sort_unstable();
        let mut merged: Vec<(usize, usize)> = Vec::with_capacity(mark.ranges.len());
        for &(s, e) in mark.ranges.iter() {
            match merged.last_mut() {
                Some(last) if s <= last.1 + 1 => last.1 = last.1.max(e),
                _ => merged.push((s, e)),
            }
        }
        mark.ranges = merged;
    }

    /// 上次读到的是哪一份？`None` = 本次会话还没读过它。
    pub(crate) fn last(&self, path: &Path) -> Option<ReadMark> {
        self.0.lock_ok().get(&snapshot_key(path)).cloned()
    }
}

/// 快照表的键：尽量用绝对路径 —— 同一个文件被「相对路径 read、绝对路径 edit」提到时也要对得上。
pub(crate) fn snapshot_key(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// 剥 UTF-8 BOM：返回 `(BOM, 剩下的正文)`。
///
/// 模型看不见 BOM，照抄下来的 `oldText` 也不会带它 —— 所以 `edit` 匹配前必须剥掉，写回时原样加回
/// （否则整个文件的第一行永远改不动）。
pub(crate) fn split_bom(s: &str) -> (&str, &str) {
    match s.strip_prefix('\u{feff}') {
        Some(rest) => ("\u{feff}", rest),
        None => ("", s),
    }
}

/// CRLF → LF（只折 `\r\n`；孤立 `\r` 是另一种历史行尾，原样留着）。
///
/// 为什么要折：`read` 用 `lines()` 显示，`\r\n` 在模型眼里就是 `\n`，它照抄的 `oldText` 里只有
/// `\n` —— 不折的话「跨行的 oldText」在 CRLF 文件上**必然找不到**。写回时靠 [`splice_text`] 还
/// 原每一行自己的行尾。
pub(crate) fn normalize_to_lf(s: &str) -> std::borrow::Cow<'_, str> {
    if s.contains("\r\n") {
        std::borrow::Cow::Owned(s.replace("\r\n", "\n"))
    } else {
        std::borrow::Cow::Borrowed(s)
    }
}

/// 把替换（**LF 坐标**）拼回原文。
///
/// 没有 `\r` 的文件走逐字节直拼（与以前逐字一致）；含 `\r` 的（CRLF / 混行尾）先把偏移映回原文、
/// 再把 `new` 里的 `\n` 换成**匹配处那一行自己的**行尾 —— 没动到的行保持原样，不会把整个文件的
/// CRLF 悄悄洗成 LF。
pub(crate) fn splice_text(
    original: &str,
    replacements: &[(usize, usize, String)],
    order: &[usize],
) -> String {
    if !original.contains('\r') {
        let mut out = String::with_capacity(original.len());
        let mut pos = 0usize;
        for &k in order {
            let (start, end, new) = &replacements[k];
            out.push_str(&original[pos..*start]);
            out.push_str(new);
            pos = *end;
        }
        out.push_str(&original[pos..]);
        return out;
    }
    // 归一化坐标 p → 原文坐标：它前面的每个 CRLF 在归一化里都少 1 字节
    let crlf: Vec<usize> = original.match_indices("\r\n").map(|(i, _)| i).collect();
    let to_original = |p: usize| -> usize {
        let before = crlf
            .iter()
            .enumerate()
            .take_while(|&(k, off)| off - k < p)
            .count();
        p + before
    };
    let mut out = String::with_capacity(original.len());
    let mut pos = 0usize;
    let mut ends_with_cr = false;
    let push = |out: &mut String, part: &str, ends_with_cr: &mut bool| {
        if part.is_empty() {
            return;
        }
        // 接缝：上段以孤立的 `\r` 结尾、下段以 `\n` 开头时插一个 `\n`，否则两者并成 CRLF
        // （等于把一个 CR 行尾悄悄改成了 CRLF）。
        if *ends_with_cr && part.starts_with('\n') {
            out.push('\n');
        }
        out.push_str(part);
        *ends_with_cr = part.ends_with('\r');
    };
    for &k in order {
        let (start, end, new) = &replacements[k];
        let start = to_original(*start);
        let end = to_original(*end);
        push(&mut out, &original[pos..start], &mut ends_with_cr);
        let text = match line_ending_at(original, start) {
            "\n" => new.clone(),
            ending => normalize_to_lf(new).replace('\n', ending),
        };
        push(&mut out, &text, &mut ends_with_cr);
        pos = end;
    }
    push(&mut out, &original[pos..], &mut ends_with_cr);
    out
}

/// `offset` 所在那一行的行尾（`\r\n` / `\n`）；最后一行没终止就跟上一行的行尾。
pub(crate) fn line_ending_at(s: &str, offset: usize) -> &'static str {
    match s[offset..].find('\n') {
        Some(i) => {
            let bytes = s.as_bytes();
            if i > 0 && bytes[offset + i - 1] == b'\r' {
                "\r\n"
            } else {
                "\n"
            }
        }
        None if s[..offset].contains("\r\n") => "\r\n",
        None => "\n",
    }
}

/// 原子替换必须落在目标文件上，直接 rename 到链接会把链接本身替换掉。
pub(crate) fn write_target(path: PathBuf) -> std::io::Result<PathBuf> {
    let target = match std::fs::symlink_metadata(&path) {
        Ok(meta) if meta.is_symlink() => std::fs::canonicalize(&path)?,
        Ok(_) => path,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(path),
        Err(e) => return Err(e),
    };
    if !std::fs::metadata(&target)?.is_file() {
        return Err(std::io::Error::other("目标不是普通文件"));
    }
    Ok(target)
}

/// 按**真实路径**串行化「读-改-写」。
///
/// 一批 tool_calls 是并发跑的（`parallel_tools` 默认开）：两条改同一文件的调用会各自读到
/// **同一份原文**，后写的把先写的安静地覆盖掉 —— 两边还都报成功。不同文件照样并行。
///
/// key 取 `canonicalize`（`a.txt` / `./a.txt` / 软链是同一个文件）；文件还不存在时取
/// 「父目录的真实路径 + 文件名」，所以 `writ`（先建文件）与 `edit`（后改它）用的是同一把锁。
pub(crate) fn file_lock(path: &Path) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>> = OnceLock::new();
    let mut map = LOCKS.get_or_init(Default::default).lock_ok();
    Arc::clone(
        map.entry(lock_key(path))
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
    )
}

/// [`file_lock`] 的 key：能 `canonicalize` 就用它，否则「真实的父目录 + 文件名」。
pub(crate) fn lock_key(path: &Path) -> PathBuf {
    if let Ok(real) = std::fs::canonicalize(path) {
        return real;
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    match (std::fs::canonicalize(parent), path.file_name()) {
        (Ok(dir), Some(name)) => dir.join(name),
        _ => path.to_path_buf(),
    }
}
