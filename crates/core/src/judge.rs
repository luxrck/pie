//! 按 rubric（评分表）给「回答 + 证据」打分。
//!
//! 位置放在核心库（不是绑定侧）：判分要用的东西——请求、重试、取消、usage 记账、
//! `json_object` 与「容错解析」——全在 [`Pie`] 里（入口是 [`Pie::judge`]）；写 Python 只会在
//! Rust→Python→Rust 之间来回绕，还把记账丢掉。
//!
//! 三件事分开：
//!
//! | 类型 | 是什么 | 谁产出 |
//! |---|---|---|
//! | [`Rubric`] + [`Criterion`] | 评分表：若干条评分项（id / 权重 / 类型 / 判据 / 该看哪） | 调用方（我们生成、或读 `rubric.json` / Harbor `judge.toml`） |
//! | [`Evidence`] | 证据包：任务原话 + 回答 + 产物清单 + 文本摘录 + 工具调用摘要 | **调用方**（取证据是业务侧的事，本模块不碰文件系统） |
//! | [`Judgement`] | 结果：总分 + 逐条 `met/quote/score` + 漏判/多判 + `error` | 本模块 |
//!
//! 三条硬规则（都是踩过的坑）：
//!   1. 模型只回 `met`（或 `value`）+ `quote`，**分数由我们算**（不让模型直接打 0.8）；
//!   2. `met = true` 但 `quote` 为空 → **按 false 计**（"返回了个字符串就当通过"是这个领域最常见的漏判）；
//!   3. 任何基础设施错误 → [`Judgement::error`] 非空，**不返回 `Err`**：调用方要能区分
//!      「判了不过」和「没判成」（后者不该记成模型失败）。
//!
//! ```no_run
//! # use pie_core as pie;
//! # async fn demo(pie: &pie::Pie) -> pie::Judgement {
//! use pie::{Evidence, JudgeOptions, Rubric}; // 模块是 pub(crate)，几个类型在 crate 根上
//!
//! let rubric = Rubric::load("tests/quality/rubric.json".as_ref()).unwrap();
//! let ev = Evidence { answer: "已生成 PDF，桌面上有一份".into(), ..Default::default() };
//! pie.judge(&rubric, &ev, JudgeOptions::default()).await
//! # }
//! ```

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::llm::Message;
use crate::pie::{LlmOptions, Pie, Prompt};
use crate::{Error, pie::Result};

// ---------------------------------------------------------------- 评分项

/// 评分项的取值方式。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CriterionKind {
    /// 是否达成（`met: bool`）→ 0 / 1
    #[default]
    Binary,
    /// 李克特量表（`value: 1..=scale`）→ `(value-1)/(scale-1)`
    Likert,
    /// 数值区间（`value` 落在 `range` 里）→ 线性归一
    Numeric,
}

/// 一条评分项。
///
/// 字段名与 `rewardkit` / Harbor 的 `[[criterion]]` 对齐：`description` 是它的写法，
/// 这里用 `criterion`（并接受 `description` 作为别名）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Criterion {
    /// 稳定 id（结果里按它对齐；缺省会自动补 `r1..rn`）
    #[serde(default)]
    pub id: String,
    /// 权重（默认 1.0）
    #[serde(default = "one")]
    pub weight: f64,
    /// 取值方式（默认 binary）
    #[serde(rename = "type", default)]
    pub kind: CriterionKind,
    /// 判据本身（给人看的一句话；模型按它判）
    #[serde(alias = "description")]
    pub criterion: String,
    /// 「该看哪」的提示（可空）：`回复里的文件名` / `桌面上的文件清单` …
    #[serde(default)]
    pub evidence: String,
    /// `likert` 的上限（默认 5）
    #[serde(default = "scale_default")]
    pub scale: f64,
    /// `numeric` 的取值范围（默认 0..=1）
    #[serde(default)]
    pub range: Option<(f64, f64)>,
}

fn one() -> f64 {
    1.0
}

fn scale_default() -> f64 {
    5.0
}

impl Criterion {
    /// 便捷构造（binary）。
    pub fn binary(id: impl Into<String>, criterion: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            weight: 1.0,
            kind: CriterionKind::Binary,
            criterion: criterion.into(),
            evidence: String::new(),
            scale: 5.0,
            range: None,
        }
    }

    /// 把一个 `value`（或 `met`）折算成 0..=1 的分数。
    fn score_of(&self, reply: &CriterionReply) -> Option<f64> {
        let raw = match self.kind {
            CriterionKind::Binary => reply.met.map(|m| if m { 1.0 } else { 0.0 }).or(reply.value),
            CriterionKind::Likert => reply
                .value
                .or(reply.met.map(|m| if m { self.scale } else { 1.0 })),
            CriterionKind::Numeric => reply.value.or(reply.met.map(|m| if m { 1.0 } else { 0.0 })),
        }?;
        let norm = match self.kind {
            CriterionKind::Binary => raw,
            CriterionKind::Likert => {
                let span = (self.scale - 1.0).max(f64::EPSILON);
                (raw - 1.0) / span
            }
            CriterionKind::Numeric => {
                let (lo, hi) = self.range.unwrap_or((0.0, 1.0));
                let span = (hi - lo).abs().max(f64::EPSILON);
                (raw - lo) / span
            }
        };
        Some(norm.clamp(0.0, 1.0))
    }
}

// ---------------------------------------------------------------- 评分表

/// 一整份评分表：若干评分项（+ 可选的模型/阈值默认值）。
///
/// 三种来源（[`Rubric::from_json`] / [`Rubric::from_toml`] / [`Rubric::load`]）：
///   - 我们自己的 `rubric.json`：`[{"id","weight","type","criterion","evidence"}, …]`
///   - 也接受 `{"criteria": [...]}` 和单个对象
///   - Harbor 的 `judge.toml`：`[judge] judge = "openai/x"` + `[[criterion]] description/type`
#[derive(Debug, Clone, Default)]
pub struct Rubric {
    pub criteria: Vec<Criterion>,
    /// 模型覆盖（Harbor 的 `[judge].judge`，`openai/` 前缀会被剥掉）
    pub model: Option<String>,
    /// 阈值默认值（本轮不用，留给调用方读）
    pub threshold: Option<f64>,
}

impl Rubric {
    /// 从 JSON 值构造：数组 / `{"criteria":[…], "model":…}` / 单个对象。
    pub fn from_json(value: &Value) -> Result<Self> {
        let (items, model, threshold) = match value {
            Value::Array(items) => (items.clone(), None, None),
            Value::Object(map) => {
                let items = match map.get("criteria") {
                    Some(Value::Array(items)) => items.clone(),
                    Some(other) => vec![other.clone()],
                    None => vec![value.clone()],
                };
                let model = map.get("model").and_then(Value::as_str).map(strip_provider);
                let threshold = map.get("threshold").and_then(Value::as_f64);
                (items, model, threshold)
            }
            other => {
                return Err(Error::Args(format!(
                    "rubric 要是数组或对象，收到 {}",
                    kind_of(other)
                )));
            }
        };
        let mut criteria: Vec<Criterion> = Vec::with_capacity(items.len());
        for (i, item) in items.iter().enumerate() {
            let mut c: Criterion = serde_json::from_value(item.clone()).map_err(|e| {
                Error::Args(format!("第 {} 条评分项解析失败（{e}）：{item}", i + 1))
            })?;
            if c.id.trim().is_empty() {
                c.id = format!("r{}", i + 1);
            }
            criteria.push(c);
        }
        let rubric = Self {
            criteria,
            model,
            threshold,
        };
        rubric.validate()?;
        Ok(rubric)
    }

    /// 从 Harbor 的 `judge.toml`（或我们自己的 `rubric.toml`）构造。
    pub fn from_toml(text: &str) -> Result<Self> {
        let table: toml::Value =
            toml::from_str(text).map_err(|e| Error::Args(format!("rubric TOML 解析失败：{e}")))?;
        let root = table
            .as_table()
            .ok_or_else(|| Error::Args("rubric TOML 顶层要是 table".into()))?;
        let model = root
            .get("judge")
            .and_then(toml::Value::as_table)
            .and_then(|j| j.get("judge"))
            .and_then(toml::Value::as_str)
            .map(strip_provider);
        let threshold = root
            .get("judge")
            .and_then(toml::Value::as_table)
            .and_then(|j| j.get("threshold"))
            .and_then(toml::Value::as_float);
        let items = match root.get("criterion") {
            Some(toml::Value::Array(items)) => items.clone(),
            Some(other) => vec![other.clone()],
            None => {
                return Err(Error::Args(
                    "rubric TOML 里没有 `[[criterion]]`（Harbor 的 judge.toml 形状）".into(),
                ));
            }
        };
        let mut criteria = Vec::with_capacity(items.len());
        for (i, item) in items.iter().enumerate() {
            let json = toml_to_json(item);
            let mut c: Criterion = serde_json::from_value(json).map_err(|e| {
                Error::Args(format!("第 {} 条评分项解析失败（{e}）：{item}", i + 1))
            })?;
            if c.id.trim().is_empty() {
                c.id = format!("r{}", i + 1);
            }
            criteria.push(c);
        }
        let rubric = Self {
            criteria,
            model,
            threshold,
        };
        rubric.validate()?;
        Ok(rubric)
    }

    /// 按扩展名读（`.json` / `.toml` / 其它按 JSON 试）。
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| Error::Args(format!("读不到评分表 {}：{e}", path.display())))?;
        match path.extension().and_then(|e| e.to_str()).unwrap_or("") {
            "toml" => Self::from_toml(&text),
            _ => {
                let value: Value = serde_json::from_str(&text).map_err(|e| {
                    Error::Args(format!("评分表 {} 不是合法 JSON：{e}", path.display()))
                })?;
                Self::from_json(&value)
            }
        }
    }

    /// 空表 / 权重非正 / id 重复都算错（生成侧要在入库前挡住）。
    pub fn validate(&self) -> Result<()> {
        if self.criteria.is_empty() {
            return Err(Error::Args("评分表是空的（至少一条评分项）".into()));
        }
        let mut seen = std::collections::BTreeSet::new();
        for c in &self.criteria {
            if !seen.insert(c.id.clone()) {
                return Err(Error::Args(format!("评分项 id 重复：{}", c.id)));
            }
            if c.weight <= 0.0 || !c.weight.is_finite() {
                return Err(Error::Args(format!(
                    "评分项 {} 的权重必须是正数（收到 {}）",
                    c.id, c.weight
                )));
            }
            if c.criterion.trim().is_empty() {
                return Err(Error::Args(format!("评分项 {} 的判据是空的", c.id)));
            }
        }
        Ok(())
    }

    /// 渲染成给模型看的一段文本。
    fn render(&self) -> String {
        let mut out = String::new();
        for (i, c) in self.criteria.iter().enumerate() {
            let kind = match c.kind {
                CriterionKind::Binary => "binary：回 met(true/false)".to_string(),
                CriterionKind::Likert => format!("likert：回 value(1-{})", trim_num(c.scale)),
                CriterionKind::Numeric => {
                    let (lo, hi) = c.range.unwrap_or((0.0, 1.0));
                    format!("numeric：回 value({}~{} 的数)", trim_num(lo), trim_num(hi))
                }
            };
            out.push_str(&format!(
                "{}. [{}]（{kind}，权重 {}）\n   判据：{}\n",
                i + 1,
                c.id,
                trim_num(c.weight),
                c.criterion.trim()
            ));
            if !c.evidence.trim().is_empty() {
                out.push_str(&format!("   该看：{}\n", c.evidence.trim()));
            }
        }
        out
    }
}

fn strip_provider(model: &str) -> String {
    match model.rsplit_once('/') {
        // `openai/deepseek-flash` → `deepseek-flash`（litellm 的写法）
        Some((provider, name)) if provider.contains("openai") => name.to_string(),
        _ => model.to_string(),
    }
}

fn toml_to_json(value: &toml::Value) -> Value {
    match value {
        toml::Value::String(s) => Value::String(s.clone()),
        toml::Value::Integer(i) => Value::Number((*i).into()),
        toml::Value::Float(f) => serde_json::Number::from_f64(*f)
            .map(Value::Number)
            .unwrap_or(Value::Null),
        toml::Value::Boolean(b) => Value::Bool(*b),
        toml::Value::Datetime(d) => Value::String(d.to_string()),
        toml::Value::Array(items) => Value::Array(items.iter().map(toml_to_json).collect()),
        toml::Value::Table(table) => Value::Object(
            table
                .iter()
                .map(|(k, v)| (k.clone(), toml_to_json(v)))
                .collect(),
        ),
    }
}

fn kind_of(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn trim_num(v: f64) -> String {
    if (v - v.round()).abs() < 1e-9 {
        format!("{}", v.round() as i64)
    } else {
        format!("{v}")
    }
}

// ---------------------------------------------------------------- 证据包

/// 判分要看的「事实」。**取证据是调用方的事**（文件树 / md5 / PDF 抽文本 / trace 摘要），
/// 本模块只负责渲染和截断。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Evidence {
    /// 用户原话（任务本身）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    /// 被测方的最终回答
    #[serde(default)]
    pub answer: String,
    /// 产物清单（建议带大小）：`["desktop/报告.pdf (12.4 KB)", …]`
    #[serde(default)]
    pub artifacts: Vec<String>,
    /// 文本摘录：`{相对路径: 片段}`
    #[serde(default)]
    pub excerpts: BTreeMap<String, String>,
    /// 工具调用摘要：`["bash(ls Desktop)", "Doc2Pdf(x)"]`
    #[serde(default)]
    pub trace: Vec<String>,
}

impl Evidence {
    /// 接受 `str`（= 回答）或对象。
    pub fn from_value(value: &Value) -> Self {
        match value {
            Value::String(s) => Self {
                answer: s.clone(),
                ..Default::default()
            },
            Value::Object(_) => serde_json::from_value(value.clone()).unwrap_or_default(),
            _ => Self::default(),
        }
    }

    /// 渲染成文本（`max_chars` 是**整个证据**的上限，超了按段截）。
    pub fn render(&self, max_chars: usize) -> String {
        let mut out = String::new();
        if let Some(task) = &self.task {
            out.push_str("## 任务（用户原话）\n");
            out.push_str(task.trim());
            out.push_str("\n\n");
        }
        out.push_str("## 待评的回答\n");
        let answer = self.answer.trim();
        out.push_str(if answer.is_empty() {
            "（空）"
        } else {
            answer
        });
        out.push_str("\n\n");

        if !self.artifacts.is_empty() {
            out.push_str("## 产物清单\n");
            for item in &self.artifacts {
                out.push_str("- ");
                out.push_str(item.trim());
                out.push('\n');
            }
            out.push('\n');
        }
        if !self.excerpts.is_empty() {
            out.push_str("## 产物内容摘录\n");
            for (path, text) in &self.excerpts {
                out.push_str(&format!("### {path}\n"));
                out.push_str(text.trim());
                out.push_str("\n\n");
            }
        }
        if !self.trace.is_empty() {
            out.push_str("## 工具调用\n");
            for item in &self.trace {
                out.push_str("- ");
                out.push_str(item.trim());
                out.push('\n');
            }
            out.push('\n');
        }
        truncate_chars(&out, max_chars)
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if max_chars == 0 || text.chars().count() <= max_chars {
        return text.to_string();
    }
    let head: String = text.chars().take(max_chars).collect();
    format!("{head}\n\n…（证据超过 {max_chars} 字，已截断）")
}

// ---------------------------------------------------------------- 模型回包

#[derive(Debug, Clone, Deserialize)]
struct Reply {
    #[serde(default)]
    criteria: Vec<CriterionReply>,
}

#[derive(Debug, Clone, Deserialize)]
struct CriterionReply {
    id: String,
    #[serde(default)]
    met: Option<bool>,
    #[serde(default)]
    value: Option<f64>,
    #[serde(default)]
    quote: String,
}

// ---------------------------------------------------------------- 结果

/// 单条评分项的结果。
#[derive(Debug, Clone, Serialize)]
pub struct CriterionResult {
    pub id: String,
    pub weight: f64,
    #[serde(rename = "type")]
    pub kind: CriterionKind,
    pub met: bool,
    /// 原始取值（likert / numeric 用；binary 为 `null`）——**总是有键**，方便下游直接取
    pub value: Option<f64>,
    pub score: f64,
    pub quote: String,
}

/// 一次判分的结果。
#[derive(Debug, Clone, Serialize)]
pub struct Judgement {
    /// `Σ(weight × score) / Σweight`，0..=1
    pub score: f64,
    pub threshold: f64,
    pub criteria: Vec<CriterionResult>,
    /// rubric 里有、模型没判的 id
    pub unjudged: Vec<String>,
    /// 模型多给的 id（忽略但记下来）
    pub extra: Vec<String>,
    /// 非空 = 没判成（基础设施问题，**不等于判了不过**）
    pub error: String,
}

impl Judgement {
    /// 判成、每条都判了、且分数达标。
    ///
    /// `unjudged` 非空就不算过：判据要求「逐条给结果」，漏判不能当默认通过（否则少一条就白送分）。
    pub fn passed(&self) -> bool {
        self.error.is_empty() && self.unjudged.is_empty() && self.score + 1e-9 >= self.threshold
    }

    /// 构造一条「没判成」的结果。
    pub fn failed(reason: impl Into<String>, threshold: f64) -> Self {
        Self {
            score: 0.0,
            threshold,
            criteria: Vec::new(),
            unjudged: Vec::new(),
            extra: Vec::new(),
            error: reason.into(),
        }
    }
}

/// 一次判分的旋钮。
#[derive(Debug, Clone)]
pub struct JudgeOptions {
    /// 只用于 [`Judgement::passed`]，不参与打分
    pub threshold: f64,
    /// 多票（>1 时并发跑 N 次，逐条取均值）
    pub samples: usize,
    /// 证据渲染的字数上限
    pub max_evidence_chars: usize,
    /// 采样温度（默认 0，判分要稳）
    pub temperature: f32,
    /// 模型覆盖（`None` = 用 `Llm` 句柄的模型）
    pub model: Option<String>,
}

impl Default for JudgeOptions {
    fn default() -> Self {
        Self {
            threshold: 0.5,
            samples: 1,
            max_evidence_chars: 12_000,
            temperature: 0.0,
            model: None,
        }
    }
}

// ---------------------------------------------------------------- 入口

impl Pie {
    /// 按评分表给证据打分。
    ///
    /// 失败不返回 `Err`（[`Judgement::error`] 非空），因为判分侧的调用者（例如 rewardkit
    /// criterion）只能返回 0..=1，抛异常会让整份判分崩掉；要严格模式自己检查 `error`。
    pub async fn judge(
        &self,
        rubric: &Rubric,
        evidence: &Evidence,
        opts: JudgeOptions,
    ) -> Judgement {
        if let Err(e) = rubric.validate() {
            return Judgement::failed(format!("评分表不合法：{e}"), opts.threshold);
        }
        let options = LlmOptions {
            model: opts.model.clone(),
            temperature: Some(opts.temperature),
            ..Default::default()
        };
        let messages = build_messages(rubric, evidence, opts.max_evidence_chars);
        let samples = opts.samples.max(1);

        let mut replies: Vec<Reply> = Vec::with_capacity(samples);
        let mut last_error = String::new();
        let mut pending: Vec<Message> = messages;

        for _ in 0..samples {
            match ask_once(self, &pending, &options).await {
                Ok(reply) => replies.push(reply),
                Err(e) => last_error = e.to_string(),
            }
            // 多票之间不复用「修复后」的对话，各跑各的
            pending = rebuild_messages(rubric, evidence, opts.max_evidence_chars);
        }

        if replies.is_empty() {
            return Judgement {
                error: if last_error.is_empty() {
                    "所有采样都失败".to_string()
                } else {
                    last_error
                },
                ..Judgement::failed("", opts.threshold)
            };
        }

        merge(rubric, &replies, opts.threshold)
    }
}

async fn ask_once(pie: &Pie, messages: &[Message], options: &LlmOptions) -> Result<Reply> {
    // `Pie::json::<T>` 自己就带“解析失败 → 把错因带回去重问一次”，这里不用再手搓一遍
    pie.json::<Reply>(Prompt::Messages(messages.to_vec()), options.clone())
        .await
}

fn rebuild_messages(rubric: &Rubric, evidence: &Evidence, max_chars: usize) -> Vec<Message> {
    build_messages(rubric, evidence, max_chars)
}

fn build_messages(rubric: &Rubric, evidence: &Evidence, max_chars: usize) -> Vec<Message> {
    let user = format!(
        "{}\n\n## 评分项（逐条判定，全部都要给出结果）\n\n{}\n## 输出格式（只输出 JSON，不要解释）\n\
         {{\"criteria\":[{{\"id\":\"<评分项的 id>\",\"met\":true,\"quote\":\"<证据原文片段>\"}}]}}\n\n\
         · `met` 只在 binary 用；likert / numeric 用 `value`。\n\
         · `quote` **必须**是上面证据里原样出现的一句话；拿不出来就判 false（或 value 取最低）。\n\
         · 不许编造证据：证据里没提到的内容，一律算没做到。\n",
        evidence.render(max_chars),
        rubric.render()
    );
    vec![Message::system(system_prompt()), Message::user(user)]
}

/// 判分用的 system prompt：优先读 `prompts/judge.md`（项目根 / 当前目录 / `$PIE_JUDGE_PROMPT`），
/// 都没有就用内置这份。**故意不拼 `Config.system_prompt`**（不能让评审带上被测 agent 的人设）。
fn system_prompt() -> String {
    if let Ok(path) = std::env::var("PIE_JUDGE_PROMPT")
        && let Ok(text) = std::fs::read_to_string(&path)
        && !text.trim().is_empty()
    {
        return text;
    }
    let storage = crate::config::Storage::from_env();
    // 判分器的提示跟“被测 agent 的 workspace”无关：它自己按 cwd 找（最近的 `.git` 标记）
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let cwd = cwd.canonicalize().unwrap_or(cwd);
    let root = crate::config::project_root_at(&cwd, &crate::config::default_project_root_markers());
    // cwd 最具体 → 先看它；再看项目根
    for dir in [Some(cwd.as_path()), root.as_deref()].into_iter().flatten() {
        if let Some(file) = storage.prompt_file_at(dir, "judge.md")
            && !file.text.trim().is_empty()
        {
            return file.text;
        }
    }
    DEFAULT_SYSTEM.to_string()
}

const DEFAULT_SYSTEM: &str = "\
你是严格的评审。输入是一段「任务 / 待评的回答 / 证据（产物清单、内容摘录、工具调用）」以及一份评分项清单。

规则：
1. 只依据给出的证据判断，**不要**用常识替被测方补全没做的事；证据里没有的，算没做到。
2. 每条评分项都要给出结果，`id` 必须与输入里的 id 完全一致，不能自造、不能漏。
3. 每条都要给 `quote`：从证据里**原样**摘一句能支撑你结论的话。摘不出来 = 没做到（false / 最低档）。
4. 只输出一个 JSON 对象：{\"criteria\":[{\"id\":\"r1\",\"met\":true,\"quote\":\"…\"}]}
   · binary 用 `met`（true/false）；likert / numeric 用 `value`（数字）。
5. 不要复述任务、不要解释评分标准、不要输出 JSON 之外的任何字符。";

// ---------------------------------------------------------------- 合并/打分

fn merge(rubric: &Rubric, replies: &[Reply], threshold: f64) -> Judgement {
    let mut by_id: BTreeMap<&str, Vec<&CriterionReply>> = BTreeMap::new();
    for reply in replies {
        for item in &reply.criteria {
            by_id.entry(item.id.as_str()).or_default().push(item);
        }
    }

    let mut criteria = Vec::with_capacity(rubric.criteria.len());
    let mut unjudged = Vec::new();
    let mut weight_sum = 0.0;
    let mut weighted = 0.0;

    for c in &rubric.criteria {
        let votes = by_id.get(c.id.as_str());
        let scores: Vec<(f64, &CriterionReply)> = votes
            .into_iter()
            .flatten()
            // 每次采样独立核对引用，不能借另一票的证据给分。
            .filter_map(|r| {
                c.score_of(r)
                    .map(|s| (if r.quote.trim().is_empty() { 0.0 } else { s }, *r))
            })
            .collect();
        if scores.is_empty() {
            unjudged.push(c.id.clone());
            weight_sum += c.weight;
            continue;
        }
        let mean = scores.iter().map(|(s, _)| *s).sum::<f64>() / scores.len() as f64;
        // 引用：优先取"分数最接近均值且非空"的那条的 quote
        let quote = scores
            .iter()
            .filter(|(_, r)| !r.quote.trim().is_empty())
            .min_by(|(a, _), (b, _)| {
                (*a - mean)
                    .abs()
                    .partial_cmp(&(*b - mean).abs())
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .map(|(_, r)| r.quote.trim().to_string())
            .unwrap_or_default();

        let score = mean;
        let value = scores.iter().filter_map(|(_, r)| r.value).next();

        criteria.push(CriterionResult {
            id: c.id.clone(),
            weight: c.weight,
            kind: c.kind,
            met: score >= 0.5,
            value,
            score,
            quote,
        });
        weight_sum += c.weight;
        weighted += c.weight * score;
    }

    let rubric_ids: std::collections::BTreeSet<&str> =
        rubric.criteria.iter().map(|c| c.id.as_str()).collect();
    let mut extra: Vec<String> = by_id
        .keys()
        .filter(|id| !rubric_ids.contains(**id))
        .map(|id| id.to_string())
        .collect();
    extra.sort();
    extra.dedup();

    if weight_sum <= 0.0 {
        return Judgement::failed("所有评分项的权重都是 0", threshold);
    }

    Judgement {
        score: (weighted / weight_sum).clamp(0.0, 1.0),
        threshold,
        criteria,
        unjudged,
        extra,
        error: String::new(),
    }
}

// ---------------------------------------------------------------- 测试

#[cfg(test)]
mod tests {
    use super::*;

    fn rubric(items: &str) -> Rubric {
        let value: Value = serde_json::from_str(items).unwrap();
        Rubric::from_json(&value).unwrap()
    }

    #[test]
    fn accepts_array_object_and_single_item() {
        let array = rubric(r#"[{"id":"a","criterion":"做到了"}]"#);
        assert_eq!(array.criteria.len(), 1);
        let wrapped = rubric(r#"{"criteria":[{"criterion":"没写 id"}]}"#);
        assert_eq!(wrapped.criteria[0].id, "r1");
        let single = rubric(r#"{"description":"单条","type":"binary"}"#);
        assert_eq!(single.criteria[0].criterion, "单条");
    }

    #[test]
    fn parses_harbor_judge_toml() {
        let toml = r#"
[judge]
judge = "openai/deepseek-flash"
[[criterion]]
description = "回复说明了 PDF 在两处"
type = "binary"
[[criterion]]
description = "语气自然"
type = "likert"
"#;
        let r = Rubric::from_toml(toml).unwrap();
        assert_eq!(r.model.as_deref(), Some("deepseek-flash"));
        assert_eq!(r.criteria.len(), 2);
        assert_eq!(r.criteria[0].criterion, "回复说明了 PDF 在两处");
        assert_eq!(r.criteria[1].kind, CriterionKind::Likert);
        assert_eq!(r.criteria[0].id, "r1");
    }

    #[test]
    fn rejects_empty_dup_and_bad_weight() {
        let empty: Value = serde_json::json!([]);
        assert!(Rubric::from_json(&empty).is_err());
        let dup = serde_json::json!([
            {"id":"a","criterion":"x"}, {"id":"a","criterion":"y"}
        ]);
        assert!(Rubric::from_json(&dup).is_err());
        let zero = serde_json::json!([{"id":"a","criterion":"x","weight":0}]);
        assert!(Rubric::from_json(&zero).is_err());
    }

    #[test]
    fn scores_by_kind() {
        let binary = Criterion::binary("a", "x");
        let reply = CriterionReply {
            id: "a".into(),
            met: Some(true),
            value: None,
            quote: "q".into(),
        };
        assert_eq!(binary.score_of(&reply), Some(1.0));

        let likert = Criterion {
            id: "b".into(),
            weight: 1.0,
            kind: CriterionKind::Likert,
            criterion: "x".into(),
            evidence: String::new(),
            scale: 5.0,
            range: None,
        };
        let r3 = CriterionReply {
            id: "b".into(),
            met: None,
            value: Some(3.0),
            quote: "q".into(),
        };
        assert!((likert.score_of(&r3).unwrap() - 0.5).abs() < 1e-9);
        let r9 = CriterionReply {
            id: "b".into(),
            met: None,
            value: Some(9.0),
            quote: "q".into(),
        };
        assert_eq!(likert.score_of(&r9), Some(1.0)); // 夹到 1

        let numeric = Criterion {
            id: "c".into(),
            weight: 1.0,
            kind: CriterionKind::Numeric,
            criterion: "x".into(),
            evidence: String::new(),
            scale: 5.0,
            range: Some((0.0, 200.0)),
        };
        let r100 = CriterionReply {
            id: "c".into(),
            met: None,
            value: Some(100.0),
            quote: "q".into(),
        };
        assert!((numeric.score_of(&r100).unwrap() - 0.5).abs() < 1e-9);
    }

    #[test]
    fn empty_quote_downgrades_a_positive_score() {
        let r = rubric(r#"[{"id":"a","criterion":"做到了"},{"id":"b","criterion":"也说清了"}]"#);
        let reply = Reply {
            criteria: vec![
                CriterionReply {
                    id: "a".into(),
                    met: Some(true),
                    value: None,
                    quote: "  ".into(),
                },
                CriterionReply {
                    id: "b".into(),
                    met: Some(true),
                    value: None,
                    quote: "原话".into(),
                },
            ],
        };
        let j = merge(&r, &[reply], 0.5);
        assert_eq!(j.criteria[0].score, 0.0, "没引用 → 按没做到算");
        assert!(!j.criteria[0].met);
        assert_eq!(j.criteria[1].score, 1.0);
        assert!((j.score - 0.5).abs() < 1e-9);
    }

    #[test]
    fn reports_missing_and_extra_ids() {
        let r = rubric(r#"[{"id":"a","criterion":"x"},{"id":"b","criterion":"y"}]"#);
        let reply = Reply {
            criteria: vec![
                CriterionReply {
                    id: "a".into(),
                    met: Some(true),
                    value: None,
                    quote: "q".into(),
                },
                CriterionReply {
                    id: "zzz".into(),
                    met: Some(true),
                    value: None,
                    quote: "q".into(),
                },
            ],
        };
        let j = merge(&r, &[reply], 0.5);
        assert_eq!(j.unjudged, vec!["b".to_string()]);
        assert_eq!(j.extra, vec!["zzz".to_string()]);
        assert!((j.score - 0.5).abs() < 1e-9);
        assert!(!j.passed(), "漏判一条就不能算过（否则少一条就白送分）");
    }

    #[test]
    fn averages_multiple_samples() {
        let r = rubric(r#"[{"id":"a","criterion":"x"}]"#);
        let yes = Reply {
            criteria: vec![CriterionReply {
                id: "a".into(),
                met: Some(true),
                value: None,
                quote: "q".into(),
            }],
        };
        let no = Reply {
            criteria: vec![CriterionReply {
                id: "a".into(),
                met: Some(false),
                value: None,
                quote: "q".into(),
            }],
        };
        let mut unsupported = yes.clone();
        unsupported.criteria[0].quote.clear();
        assert_eq!(merge(&r, &[unsupported, no.clone()], 0.5).score, 0.0);
        let j = merge(&r, &[yes.clone(), yes.clone(), no], 0.5);
        assert!((j.score - 2.0 / 3.0).abs() < 1e-9);
    }

    #[test]
    fn weights_are_respected() {
        let r = rubric(
            r#"[{"id":"a","criterion":"x","weight":3},{"id":"b","criterion":"y","weight":1}]"#,
        );
        let reply = Reply {
            criteria: vec![
                CriterionReply {
                    id: "a".into(),
                    met: Some(true),
                    value: None,
                    quote: "q".into(),
                },
                CriterionReply {
                    id: "b".into(),
                    met: Some(false),
                    value: None,
                    quote: "q".into(),
                },
            ],
        };
        let j = merge(&r, &[reply], 0.5);
        assert!((j.score - 0.75).abs() < 1e-9);
        assert!(j.passed());
    }

    #[test]
    fn evidence_renders_and_truncates() {
        let mut excerpts = BTreeMap::new();
        excerpts.insert("desktop/a.pdf".to_string(), "营收概览 1,284".to_string());
        let ev = Evidence {
            task: Some("转 PDF".into()),
            answer: "已生成".into(),
            artifacts: vec!["desktop/a.pdf (12.4 KB)".into()],
            excerpts,
            trace: vec!["Doc2Pdf(x)".into()],
        };
        let text = ev.render(10_000);
        assert!(text.contains("## 任务（用户原话）"));
        assert!(text.contains("营收概览 1,284"));
        assert!(text.contains("Doc2Pdf(x)"));

        let short = ev.render(20);
        assert!(short.contains("已截断"));
    }

    #[test]
    fn evidence_accepts_plain_string() {
        let ev = Evidence::from_value(&Value::String("就是一句话".into()));
        assert_eq!(ev.answer, "就是一句话");
        assert!(ev.task.is_none());
    }

    #[test]
    fn prompt_has_system_and_lists_every_criterion() {
        let r =
            rubric(r#"[{"id":"a","criterion":"甲"},{"id":"b","criterion":"乙","type":"likert"}]"#);
        let ev = Evidence {
            answer: "好的".into(),
            ..Default::default()
        };
        let msgs = build_messages(&r, &ev, 1000);
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].role, "system");
        let user = msgs[1].content_text();
        assert!(user.contains("[a]"));
        assert!(user.contains("[b]"));
        assert!(user.contains("likert"));
        assert!(user.contains("quote"));
    }

    #[test]
    fn failed_judgement_is_not_passed() {
        let j = Judgement::failed("上游 401", 0.5);
        assert!(!j.passed());
        assert_eq!(j.error, "上游 401");
    }
}
