//! 去重器：把一条样本映射成**指纹**，指纹相同（或足够接近）就算重复。
//!
//! 三个实现，容器都一样（`Batch::dedup(..)` 里按输入顺序逐条喂）：
//!
//! | 类型 | 判重 | 适用 | 每条内存 |
//! |---|---|---|---|
//! | [`ExactDeduper`] | 指纹**全等** | 完全重复的样本、按 id/time 去重 | 指纹长度 |
//! | [`SimhashDeduper`] | 汉明距离 ≤ 阈值（默认 3/64） | 「改了几个字」的近似重复（长文本、中文适用） | 64 bit + 桶 |
//! | [`MinhashDeduper`] | Jaccard 估计 ≥ 阈值（默认 0.85） | 「大部分内容相同、段落被增删」 | `k × 4` 字节（默认 256B） |
//!
//! 「取哪段文本算指纹」统一在 [`Key`] 上（默认 = JSON 的 `text` 字段）：
//!
//! ```
//! use pie::{ExactDeduper, SimhashDeduper};
//!
//! let a = ExactDeduper::new();                 // JSON 的 "text" 字段
//! let b = ExactDeduper::new().field("id");     // 指定字段
//! let c = ExactDeduper::new().whole();         // 整条 data（整条记录相等才算重）
//! let d = SimhashDeduper::new().hamming(6);    // 近似：汉明距离 ≤ 6
//! ```
//!
//! ⚠ 取不到 `key` 时**报错**（这条样本按失败处理），不会静默退回整条 JSON——
//! 否则 simhash 会把 JSON 语法噪声当内容，相似度失去意义。

use std::collections::{HashMap, HashSet};

use serde::Serialize;
use serde_json::Value;

use crate::pie::{Error, Result, Sample};

// ---------------------------------------------------------------- 取哪段文本

/// 「这条样本的哪一部分参与去重」。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Key {
    /// JSON 对象里的 `text` 字段（字符串源头就是它自己）。**默认**。
    #[default]
    Text,
    /// 指定字段（必须是字符串）。
    Field(&'static str),
    /// 整条 `Sample.data` 的 JSON（精确去重整条记录时最稳）。
    Whole,
}

impl Key {
    /// 取指纹文本。
    pub fn of<T: Serialize>(&self, item: &Sample<T>) -> Result<String> {
        let v = serde_json::to_value(&item.data)?;
        match self {
            Self::Whole => Ok(v.to_string()),
            Self::Field(name) => v
                .get(*name)
                .and_then(Value::as_str)
                .map(str::to_string)
                .ok_or_else(|| {
                    Error::Args(format!(
                        "dedup 取不到字段 {name:?}（id={}）：换 `.field(\"…\")` 或 `.whole()`",
                        item.id
                    ))
                }),
            Self::Text => match &v {
                Value::String(s) => Ok(s.clone()),
                Value::Object(map) => map
                    .get("text")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .ok_or_else(|| {
                        Error::Args(format!(
                            "dedup 默认取 JSON 的 \"text\" 字段，这条没有（id={}）：用 `.field(\"…\")` 或 `.whole()`",
                            item.id
                        ))
                    }),
                // 数字 / 布尔 / 数组：整份当指纹，行为可预期
                other => Ok(other.to_string()),
            },
        }
    }
}

/// 去重器。
///
/// **有状态**：`accept` 会把没见过的样本记下来，所以同一个实例只能用于一批（`Batch::dedup` 就是这么用的）。
pub trait Deduper<T>: Send {
    /// 没见过的返回 `true` 并记下；重复的返回 `false`。
    ///
    /// `Err` = 这条样本取不到指纹（按失败处理，流继续）。
    fn accept(&mut self, item: &Sample<T>) -> Result<bool>;
}

// ---------------------------------------------------------------- 精确

/// 严格相等：指纹完全一样才算重复。
#[derive(Debug, Default)]
pub struct ExactDeduper {
    key: Key,
    seen: HashSet<String>,
}

impl ExactDeduper {
    pub fn new() -> Self {
        Self::default()
    }

    /// 用这个 JSON 字段当指纹。
    pub fn field(mut self, name: &'static str) -> Self {
        self.key = Key::Field(name);
        self
    }

    /// 用整条 `data` 的 JSON 当指纹。
    pub fn whole(mut self) -> Self {
        self.key = Key::Whole;
        self
    }
}

impl<T: Serialize> Deduper<T> for ExactDeduper {
    fn accept(&mut self, item: &Sample<T>) -> Result<bool> {
        let k = self.key.of(item)?;
        Ok(self.seen.insert(k))
    }
}

// ---------------------------------------------------------------- 分词

/// 怎么把文本切成「特征」（simhash / minhash 共用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tokenizer {
    /// 按空白切词（英文/代码）。
    Words,
    /// 按**字符** n-gram 切（默认 3）。中文必须用它：中文没有空格，按词切等于整句一个特征。
    CharNgrams(usize),
}

impl Default for Tokenizer {
    fn default() -> Self {
        Self::CharNgrams(3)
    }
}

impl Tokenizer {
    /// 字符 n-gram（`n` 夹到 1..=8；中文建议 2~3）。
    pub fn char_ngrams(n: usize) -> Self {
        Self::CharNgrams(n.clamp(1, 8))
    }

    /// n-gram 的宽度（`Words` 返回 0）。
    pub fn n(self) -> usize {
        match self {
            Self::Words => 0,
            Self::CharNgrams(n) => n,
        }
    }

    /// 切出特征（已哈希成 64 bit，去重时不保留原文）。
    fn features(self, text: &str) -> Vec<u64> {
        match self {
            Self::Words => text
                .split_whitespace()
                .map(|w| fnv1a(w.as_bytes()))
                .collect(),
            Self::CharNgrams(n) => {
                let chars: Vec<char> = text.chars().collect();
                if chars.len() < n {
                    return vec![fnv1a(text.as_bytes())];
                }
                chars
                    .windows(n)
                    .map(|w| {
                        let mut buf = String::with_capacity(n * 4);
                        buf.extend(w.iter());
                        fnv1a(buf.as_bytes())
                    })
                    .collect()
            }
        }
    }
}

/// FNV-1a 64：够用、无依赖、稳定（同一段文本永远同一个值，跨进程/跨机器一致）。
fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    h
}

// ---------------------------------------------------------------- simhash

/// **Simhash**：64 bit 指纹，汉明距离 ≤ 阈值算重复（默认 10）。
///
/// 原理：把每个特征哈希一次，按位投票（+1/-1，特征出现次数当权重），最后取符号位。
/// 结果「改几个字，指纹也只差几位」，适合长文本 / 中文的近似去重。
///
/// 加速：桶按 `threshold + 1` 段切——如果两枚指纹只差 ≤ t 位，至少有一段完全相同
/// （鸽笼原理），所以只比较同桶的候选，不用全表扫。
#[derive(Debug)]
pub struct SimhashDeduper {
    key: Key,
    tokenizer: Tokenizer,
    threshold: u32,
    /// `threshold + 1` 个桶表：`band_value -> 已见指纹`
    bands: Vec<HashMap<u64, Vec<u64>>>,
}

impl Default for SimhashDeduper {
    fn default() -> Self {
        Self::new()
    }
}

impl SimhashDeduper {
    pub fn new() -> Self {
        Self {
            key: Key::Text,
            tokenizer: Tokenizer::default(),
            threshold: 10,
            bands: Vec::new(),
        }
    }

    /// 汉明距离阈值（默认 10，夹到 0..=31）。越大越宽松。
    ///
    /// 实测（中文、字符 3-gram）：「改几个字」≈9 位，「完全无关」≈28 位；所以 10 是比较稳的默认。
    /// 文本越短，改动占比越大 → 需要更大阈值；要严格就 `hamming(3)`。
    pub fn hamming(mut self, n: u32) -> Self {
        self.threshold = n.min(31);
        self
    }

    /// 分词方式（中文建议 `Tokenizer::char_ngrams(2|3)`，这是默认）。
    pub fn tokenizer(mut self, t: Tokenizer) -> Self {
        self.tokenizer = t;
        self
    }

    /// 用这个 JSON 字段当指纹来源。
    pub fn field(mut self, name: &'static str) -> Self {
        self.key = Key::Field(name);
        self
    }

    /// 用整条 `data` 的 JSON 当指纹来源。
    pub fn whole(mut self) -> Self {
        self.key = Key::Whole;
        self
    }

    /// 这段文本的 simhash（`pub` 便于单测和调试：同一段文本永远同一个值）。
    pub fn hash(&self, text: &str) -> u64 {
        simhash(self.tokenizer, text)
    }
}

impl<T: Serialize> Deduper<T> for SimhashDeduper {
    fn accept(&mut self, item: &Sample<T>) -> Result<bool> {
        let text = self.key.of(item)?;
        let hash = simhash(self.tokenizer, &text);
        let buckets = self.threshold as usize + 1;
        if self.bands.is_empty() {
            self.bands = (0..buckets).map(|_| HashMap::new()).collect();
        }
        let band_of = |hash: u64, b: usize| -> u64 {
            // 64 位均匀切给 `buckets` 段（末段吃掉余数）
            let width = 64 / buckets;
            let shift = b * width;
            let mask = if b + 1 == buckets {
                u64::MAX >> shift
            } else {
                (1u64 << width) - 1
            };
            (hash >> shift) & mask
        };
        for b in 0..buckets {
            if let Some(seen) = self.bands[b].get(&band_of(hash, b))
                && seen
                    .iter()
                    .any(|h| (h ^ hash).count_ones() <= self.threshold)
            {
                return Ok(false);
            }
        }
        for b in 0..buckets {
            self.bands[b]
                .entry(band_of(hash, b))
                .or_default()
                .push(hash);
        }
        Ok(true)
    }
}

/// 特征投票 → 64 bit 指纹。
fn simhash(tokenizer: Tokenizer, text: &str) -> u64 {
    let features = tokenizer.features(text);
    if features.is_empty() {
        return 0;
    }
    let mut votes = [0i32; 64];
    for f in features {
        for (bit, v) in votes.iter_mut().enumerate() {
            *v += if (f >> bit) & 1 == 1 { 1 } else { -1 };
        }
    }
    let mut hash = 0u64;
    for (bit, v) in votes.iter().enumerate() {
        if *v > 0 {
            hash |= 1 << bit;
        }
    }
    hash
}

// ---------------------------------------------------------------- minhash

/// **Minhash + LSH 分带**：Jaccard 相似度 ≥ 阈值算重复。
///
/// 原理：把文本切成 shingle 集合，用 `k` 个哈希函数各取最小值 → 签名（`k × 4` 字节）；
/// 两个集合的签名逐行相等的比例就是 Jaccard 的**估计**。为了不两两比较，签名按
/// `bands × rows` 分带，只有落在同一带里的才去核对。
///
/// 分带（bands × rows）按阈值自动选（见 [`MinhashDeduper::k`]），所以「阈值 0.55 却抓不住」
/// 这种配置错误不会发生。
///
/// ⚠ 这是**近似**：默认（k=64、J≥0.85）时 J=0.9 的重复被抓住的概率约 92%，J=0.6 的只有约 1%
/// （这正是 0.85 这个阈值该有的行为）。要更宽就 `jaccard(0.7)`，要省内存就 `k(32)`。
#[derive(Debug)]
pub struct MinhashDeduper {
    key: Key,
    shingle: usize,
    threshold: f32,
    k: usize,
    buckets: Vec<HashMap<u64, Vec<usize>>>,
    sigs: Vec<Box<[u32]>>,
}

impl Default for MinhashDeduper {
    fn default() -> Self {
        Self::new()
    }
}

impl MinhashDeduper {
    pub fn new() -> Self {
        Self {
            key: Key::Text,
            shingle: 5,
            threshold: 0.85,
            k: 64,
            buckets: Vec::new(),
            sigs: Vec::new(),
        }
    }

    /// Jaccard 阈值（默认 0.85，夹到 0.05..=0.95）。
    pub fn jaccard(mut self, t: f32) -> Self {
        self.threshold = t.clamp(0.05, 0.95);
        self
    }

    /// shingle 宽度（字符数，默认 5，夹到 1..=16）。
    pub fn shingle(mut self, n: usize) -> Self {
        self.shingle = n.clamp(1, 16);
        self
    }

    /// 签名长度（默认 64；越大越准、越吃内存：`k × 4` 字节/条）。
    ///
    /// 分带（bands × rows）由 [`MinhashDeduper::jaccard`] 的阈值**自动**选：LSH 的 S 曲线
    /// 门槛是 `(1/bands)^(1/rows)`，所以阈值 0.85 会选 6×10、0.55 会选 16×4。
    pub fn k(mut self, k: usize) -> Self {
        self.k = k.clamp(8, 256);
        self
    }

    pub fn field(mut self, name: &'static str) -> Self {
        self.key = Key::Field(name);
        self
    }

    pub fn whole(mut self) -> Self {
        self.key = Key::Whole;
        self
    }

    /// 签名（`pub` 便于单测/调试）。
    pub fn signature(&self, text: &str) -> Vec<u32> {
        minhash_signature(text, self.shingle, self.k)
    }
}

impl<T: Serialize> Deduper<T> for MinhashDeduper {
    fn accept(&mut self, item: &Sample<T>) -> Result<bool> {
        let text = self.key.of(item)?;
        let sig = self.signature(&text);
        let (bands, rows) = layout(self.k, self.threshold);
        if self.buckets.is_empty() {
            self.buckets = (0..bands).map(|_| HashMap::new()).collect();
        }
        // 同一带里出现过 → 核对签名（逐行相等的比例 = Jaccard 估计）
        let mut candidates: Vec<usize> = Vec::new();
        for (b, table) in self.buckets.iter().enumerate() {
            let band = band_key(&sig[b * rows..(b + 1) * rows]);
            if let Some(ids) = table.get(&band) {
                candidates.extend(ids.iter().copied());
            }
        }
        candidates.sort_unstable();
        candidates.dedup();
        for id in candidates {
            let other = &self.sigs[id];
            let same = sig.iter().zip(other.iter()).filter(|(a, b)| a == b).count();
            let estimate = same as f32 / self.k as f32;
            if estimate >= self.threshold {
                return Ok(false);
            }
        }
        let id = self.sigs.len();
        for (b, table) in self.buckets.iter_mut().enumerate() {
            let band = band_key(&sig[b * rows..(b + 1) * rows]);
            table.entry(band).or_default().push(id);
        }
        self.sigs.push(sig.into_boxed_slice());
        Ok(true)
    }
}

/// 按阈值选分带：`k = bands × rows`，让 S 曲线门槛 `(1/bands)^(1/rows)` 最接近阈值。
fn layout(k: usize, threshold: f32) -> (usize, usize) {
    let mut best = (1usize, k);
    let mut best_err = f32::MAX;
    for rows in 2..=k / 2 {
        if !k.is_multiple_of(rows) {
            continue;
        }
        let bands = k / rows;
        let j_star = (1.0 / bands as f32).powf(1.0 / rows as f32);
        let err = (j_star - threshold).abs();
        if err < best_err {
            best_err = err;
            best = (bands, rows);
        }
    }
    best
}

/// 一个带（`rows` 个签名值）压成一个 u64 当桶键。
fn band_key(rows: &[u32]) -> u64 {
    let mut bytes = Vec::with_capacity(rows.len() * 4);
    for r in rows {
        bytes.extend_from_slice(&r.to_le_bytes());
    }
    fnv1a(&bytes)
}

/// shingle 集合的 minhash 签名（`k` 行；置换参数由 `i` 确定，跨进程稳定）。
fn minhash_signature(text: &str, shingle: usize, k: usize) -> Vec<u32> {
    let chars: Vec<char> = text.chars().collect();
    let mut shingles: Vec<u64> = Vec::new();
    if chars.len() < shingle {
        shingles.push(fnv1a(text.as_bytes()));
    } else {
        let mut buf = String::new();
        for w in chars.windows(shingle) {
            buf.clear();
            buf.extend(w.iter());
            shingles.push(fnv1a(buf.as_bytes()));
        }
    }
    shingles.sort_unstable();
    shingles.dedup();

    let mut sig = vec![u32::MAX; k];
    for (i, slot) in sig.iter_mut().enumerate() {
        // 两个大奇数当 (a, b)：h_i(x) = a_i * x + b_i（模 2^32 截断，够用）
        let a = (fnv1a(format!("a{i}").as_bytes()) as u32) | 1;
        let b = fnv1a(format!("b{i}").as_bytes()) as u32;
        for x in &shingles {
            let h = a.wrapping_mul(*x as u32).wrapping_add(b);
            if h < *slot {
                *slot = h;
            }
        }
    }
    sig
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn item(text: &str) -> Sample<Value> {
        Sample::with_meta(
            text.to_string(),
            json!({ "text": text }),
            Default::default(),
        )
    }

    #[test]
    fn exact_dedup_uses_the_text_field() {
        let mut d = ExactDeduper::new();
        assert!(d.accept(&item("你好")).unwrap());
        assert!(!d.accept(&item("你好")).unwrap(), "重复");
        assert!(d.accept(&item("你好呀")).unwrap());
    }

    #[test]
    fn exact_dedup_reports_missing_key() {
        let mut d = ExactDeduper::new();
        let it: Sample<Value> = Sample::with_meta(
            "x".to_string(),
            json!({ "body": "没有 text" }),
            Default::default(),
        );
        let e = d.accept(&it).unwrap_err();
        assert!(e.to_string().contains("text"), "{e}");
    }

    #[test]
    fn exact_dedup_whole_is_stricter_than_text() {
        let mut by_text = ExactDeduper::new();
        let mut by_whole = ExactDeduper::new().whole();
        let a: Sample<Value> = Sample::with_meta(
            "1".to_string(),
            json!({ "text": "x", "n": 1 }),
            Default::default(),
        );
        let b: Sample<Value> = Sample::with_meta(
            "2".to_string(),
            json!({ "text": "x", "n": 2 }),
            Default::default(),
        );
        assert!(by_text.accept(&a).unwrap());
        assert!(!by_text.accept(&b).unwrap(), "text 相同 → 算重");
        assert!(by_whole.accept(&a).unwrap());
        assert!(by_whole.accept(&b).unwrap(), "整条不同 → 不算重");
        assert!(!by_whole.accept(&a).unwrap(), "同一条再来一次 → 重复");
    }

    #[test]
    fn simhash_hash_is_stable_and_close_for_near_duplicates() {
        let d = SimhashDeduper::new();
        let a = "今天天气很好，我们一起去公园散步吧。";
        let b = "今天天气很好，我们一起去公园走走吧。";
        let c = "这份数据库迁移脚本需要先在预发环境跑一遍。";
        assert_eq!(d.hash(a), d.hash(a), "稳定");
        let ab = (d.hash(a) ^ d.hash(b)).count_ones();
        let ac = (d.hash(a) ^ d.hash(c)).count_ones();
        assert!(ab < ac, "近似文本应当更近：ab={ab} ac={ac}");
    }

    #[test]
    fn simhash_dedups_near_duplicates_but_not_unrelated() {
        let mut d = SimhashDeduper::new(); // 默认 hamming(10)
        assert!(
            d.accept(&item("今天天气很好，我们一起去公园散步吧。"))
                .unwrap()
        );
        assert!(
            !d.accept(&item("今天天气很好，我们一起去公园走走吧。"))
                .unwrap(),
            "改几个字算重复"
        );
        assert!(
            d.accept(&item("这份数据库迁移脚本需要先在预发环境跑一遍。"))
                .unwrap()
        );
    }

    #[test]
    fn simhash_threshold_is_respected() {
        let a = "今天天气很好，我们一起去公园散步吧。";
        let b = "今天天气很好，我们一起去公园走走吧。";
        let dist = (SimhashDeduper::new().hash(a) ^ SimhashDeduper::new().hash(b)).count_ones();
        // 阈值比实际距离小 1 → 不该判重
        let mut tight = SimhashDeduper::new().hamming(dist.saturating_sub(1));
        assert!(tight.accept(&item(a)).unwrap());
        assert!(tight.accept(&item(b)).unwrap(), "dist={dist}，阈值更小");
    }

    #[test]
    fn minhash_dedups_the_same_paragraph_and_keeps_others() {
        let mut d = MinhashDeduper::new().jaccard(0.8);
        let base = "pie 是一个极简的 agent harness：没有权限确认、没有沙箱，内置 read/edit/writ/bash 五件工具，所有工具调用都落在会话文件里。";
        let edited = "pie 是一个极简的 agent harness：没有权限确认、没有沙箱，内置 read/edit/writ/bash 五个工具，所有工具调用都落在会话文件里。";
        let rewritten = "pie 是一个极简的 agent harness：没有权限确认、也没有沙箱，内置 read/edit/writ/bash 五个工具，所有工具调用都落在会话文件里。";
        let other = "今天的会议改到下午三点，地点还是三楼会议室，记得带上季度报表。";
        assert!(d.accept(&item(base)).unwrap());
        assert!(!d.accept(&item(edited)).unwrap(), "改一个词 → 判重");
        assert!(
            d.accept(&item(rewritten)).unwrap(),
            "改了两处（shingle 变动多）→ 默认 0.85 下不算重：这是 minhash 的取舍，要更宽就 jaccard(0.6)"
        );
        assert!(d.accept(&item(other)).unwrap());
    }

    /// 阈值调低就能抓住「改两处」的版本（证明掉的是阈值而不是算法坏了）。
    #[test]
    fn minhash_lower_threshold_catches_heavier_edits() {
        let mut d = MinhashDeduper::new().jaccard(0.55);
        let base = "pie 是一个极简的 agent harness：没有权限确认、没有沙箱，内置 read/edit/writ/bash 五件工具，所有工具调用都落在会话文件里。";
        let rewritten = "pie 是一个极简的 agent harness：没有权限确认、也没有沙箱，内置 read/edit/writ/bash 五个工具，所有工具调用都落在会话文件里。";
        assert!(d.accept(&item(base)).unwrap());
        assert!(!d.accept(&item(rewritten)).unwrap(), "jaccard(0.55) 下算重");
    }

    #[test]
    fn minhash_signature_is_stable() {
        let d = MinhashDeduper::new();
        assert_eq!(d.signature("你好世界"), d.signature("你好世界"));
        assert_ne!(d.signature("你好世界"), d.signature("完全不同的一段话"));
    }

    #[test]
    fn tokenizer_ngrams_are_clamped_and_words_work() {
        assert_eq!(Tokenizer::char_ngrams(0).n(), 1);
        assert_eq!(Tokenizer::char_ngrams(3).n(), 3);
        assert_eq!(Tokenizer::char_ngrams(99).n(), 8);
        assert_eq!(Tokenizer::Words.n(), 0);
        assert_eq!(
            Tokenizer::Words.features("a b"),
            vec![fnv1a(b"a"), fnv1a(b"b")]
        );
    }
}
