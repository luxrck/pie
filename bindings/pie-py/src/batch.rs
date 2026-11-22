//! Batch SDK 的 Python 绑定：**只出原语**，编排在 Python 侧（`python/pie/_batch.py`）。
//!
//! 为什么不把 Rust 的 `Batch` 直接搬过来：它的阶段是 `async` 闭包，而 Python 回调要么是普通函数、
//! 要么是 coroutine —— 让 tokio 的任务去 await 一个 Python coroutine，要跨语言传 waker、跨 FFI 传播
//! `CancelledError`、还要处理「loop 归谁」的问题。同一件事在 Python 侧用 asyncio 写一遍只要百来行，
//! 而且栈是纯 Python 的（好调试）。所以这里只出：
//!
//!   - [`PyPie`]   ：配置 + 共享资源（模型/思考深度/缓存/tape/取消/记账）
//!   - [`PyLlm`]   ：一次模型调用（返回 Python 可 await 的对象）
//!   - [`PyExactDeduper`] / [`PySimhashDeduper`] / [`PyMinhashDeduper`]：去重器（`add(value) -> bool`）
//!
//! 去重器接收的是**任意 Python 对象**（转成 JSON 再走核心的 `Key`），所以 `key=` 的默认值
//! （JSON 的 `text` 字段）与 Rust 侧完全一致。

use std::sync::Mutex;

use pyo3::prelude::*;
use pyo3::types::PyDict;
use serde_json::Value;

use pie::{Cache, Error as PieErrorCore, Evidence, JudgeOptions, Llm, Pie, Rubric};

use crate::chat::PyChat;
use crate::pie_error;

// ---------------------------------------------------------------- Pie

/// 「一套配置 + 共享资源」的根：建一次，反复派生 `llm()` / `batch()`。
///
/// ```python
/// import pie
/// p = pie.Pie()                       # 读 ~/.pie/config.toml
/// p = pie.Pie(config=pie.Config.load("/proj"))   # 用某个目录的 config.toml
/// p = pie.Pie().model("deepseek-chat").cache("storage")
/// ```
#[pyclass(name = "Pie", module = "pie", skip_from_py_object)]
#[derive(Clone)]
pub struct PyPie {
    pub inner: Pie,
}

impl PyPie {
    pub(crate) fn wrap(inner: Pie) -> Self {
        Self { inner }
    }
}

#[pymethods]
impl PyPie {
    /// `Pie(config=None)`：不给 config 就读默认配置（`PIE_CONFIG_FILE` → `<数据根>/config.toml` → 默认值）。
    #[new]
    #[pyo3(signature = (config=None))]
    fn new(config: Option<&crate::PyConfig>) -> PyResult<Self> {
        let inner = match config {
            Some(c) => Pie::from_config(c.inner.clone()),
            None => Pie::new(),
        }
        .map_err(|e| pie_error(e))?;
        Ok(Self { inner })
    }

    /// 换默认模型（返回**新** `Pie`；原来那个不变）。
    fn model(&self, id: &str) -> Self {
        Self::wrap(self.inner.clone().model(id))
    }

    /// 换默认思考深度（`"none"` / `"off"` = 关掉）。
    fn reasoning_effort(&self, level: &str) -> Self {
        Self::wrap(self.inner.clone().reasoning_effort(level))
    }

    /// 缓存策略：`"off"`（默认）/ `"storage"` / 目录路径。
    fn cache(&self, kind: &str) -> Self {
        let cache = if kind.eq_ignore_ascii_case("off") {
            Cache::Off
        } else if kind.eq_ignore_ascii_case("storage") {
            Cache::Storage
        } else {
            Cache::Dir(kind.into())
        };
        Self::wrap(self.inner.clone().cache(cache))
    }

    /// 回放录制（之后模型调用**只回放、不联网**）。
    fn tape(&self, path: &str) -> PyResult<Self> {
        self.inner
            .clone()
            .tape(path)
            .map(Self::wrap)
            .map_err(pie_error)
    }

    /// 真跑 + 把结果追加到 jsonl。
    fn recording(&self, path: &str) -> PyResult<Self> {
        self.inner
            .clone()
            .recording(path)
            .map(Self::wrap)
            .map_err(pie_error)
    }

    /// **一次对话**（可链）：`await p.chat("…")` → `{text, texts, steps}`。
    ///
    /// 会话住在 `Pie` 里面：连着调就是**多轮**（历史累积），`p.clone()` 是同一段对话的另一个入口。
    /// 想串成一条链：`await p.chat("a").chat("b")`；要收敛/循环用
    /// `await p.chat("…").until(lambda t: …).max_turns(6)`（`until` = 重复最后一步到成立）。
    fn chat(&self, text: String) -> PyChat {
        PyChat::new(self.inner.clone()).chain_chat(text)
    }

    /// 这条会话一共问了几次模型（= `Session.usage.calls`）。
    fn steps(&self) -> usize {
        self.inner.steps()
    }

    /// 会话历史（dict 列表，字段与 JSONL 一致）；还没会话 → 空列表。
    fn history(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        crate::to_py(py, &self.inner.history())
    }

    /// 会话 id（还没会话 → `None`）。
    fn session_id(&self) -> Option<String> {
        self.inner.session_id()
    }

    /// 会话目录（还没会话 → `None`）。
    fn session_dir(&self) -> Option<String> {
        self.inner.session_dir().map(|p| p.display().to_string())
    }

    /// **在 workspace `ws` 里开一条新会话**（= Rust `Pie::at`）：
    /// workspace = `ws`（`MEMORY.md` / `AGENTS.md` / `SYSTEM.md` 从这儿取），
    /// 会话落 `ws/.pie_session/`。`ws` 里已经有一条会话 → 报错（要接着跑用 `load(ws)`）。
    ///
    /// 返回**新的** `Pie`。
    fn at(&self, ws: std::path::PathBuf) -> PyResult<Self> {
        self.inner
            .clone()
            .at(ws.as_path())
            .map(Self::wrap)
            .map_err(pie_error)
    }

    /// **接上 `ws` 里那条会话**（= Rust `Pie::load`）：从 `ws/.pie_session/` 恢复，workspace = `ws`。
    fn load(&self, ws: std::path::PathBuf) -> PyResult<Self> {
        self.inner
            .clone()
            .load(ws.as_path())
            .map(Self::wrap)
            .map_err(pie_error)
    }

    /// **打开 `ws` 的会话**（= Rust `Pie::open`）：有就接上、没有就开一条。
    ///
    /// “不关心是不是第一次”的日常入口；要**断言**状态用 `load`（必须已有）/ `at`（必须没有）。
    fn open(&self, ws: std::path::PathBuf) -> PyResult<Self> {
        self.inner
            .clone()
            .open(ws.as_path())
            .map(Self::wrap)
            .map_err(pie_error)
    }

    /// 派生**一条独立对话**（子任务用）：`mode="none"`（默认，空上下文）/ `"forked"`（带父历史）/
    /// `"brief"`（把 `brief=` 的经验包拼进 system prompt）。`"isolated"` 是 `"none"` 的旧名。
    #[pyo3(signature = (mode=None, brief=None))]
    fn fork(&self, mode: Option<&str>, brief: Option<String>) -> PyResult<Self> {
        let how = match mode.unwrap_or("none") {
            "none" | "isolated" => pie::Inherit::None,
            "forked" => pie::Inherit::Forked,
            "brief" => {
                let text = brief.ok_or_else(|| {
                    pie_error("mode=\"brief\" 需要 brief=…（经验包正文）")
                })?;
                // 生命周期：Brief 得活到 fork 调用结束，所以先落到局部
                let b = pie::Brief::new(text);
                return self.inner.fork(pie::Inherit::Brief(&b)).map(Self::wrap).map_err(pie_error);
            }
            other => {
                return Err(pie_error(format!(
                    "未知的 inherit 模式 {other:?}（isolated / forked / brief）"
                )));
            }
        };
        self.inner.fork(how).map(Self::wrap).map_err(pie_error)
    }

    /// 从当前对话**蒸馏经验包**（`await p.brief(3000)` → `str`）。空对话 → 抛错。
    fn brief(&self, py: Python<'_>, max_chars: usize) -> PyResult<Py<PyAny>> {
        let pie = self.inner.clone();
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let b = pie.brief(max_chars).await.map_err(|e| Python::attach(|_| pie_error(e)))?;
            Ok::<String, pyo3::PyErr>(b.text().to_string())
        })
        .map(|obj| obj.unbind())
    }

    /// **设定**这个 `Pie` 的工具集（之后的 `chat` / `spawn` / `agent` 都用它）：
    /// `p.tools("read,ls")`（按 `--tools` 说明裁内置）或 `p.tools(registry)`（整张表，可含自定义工具）。
    fn tools(&self, tools: &Bound<'_, PyAny>) -> PyResult<Self> {
        let inner = if let Ok(spec) = tools.extract::<String>() {
            self.inner.clone().tools(spec)
        } else if let Ok(reg) = tools.cast::<crate::PyRegistry>() {
            self.inner.clone().tools(reg.borrow().inner.clone())
        } else {
            return Err(pyo3::exceptions::PyTypeError::new_err(
                "tools() 收字符串（--tools 说明）或 pie.Registry",
            ));
        };
        Ok(Self::wrap(inner))
    }

    /// 扇出**一批子任务**（= 核心库 `Pie::spawn`）：链上 `prompt`/`each`/`inherit`/… 然后 `await .collect()`。
    ///
    /// 参数只有两个绑定层的东西：`items`（Python 的 `list`）和 `id`（用哪个字段当 `Item.id`，
    /// 不给就是序号 `#0` / `#1`…，与核心库的 `Vec` 源一致）。其余全部转发。
    #[pyo3(signature = (items, id=None))]
    fn spawn(&self, items: &Bound<'_, PyAny>, id: Option<String>) -> PyResult<crate::flow::PySpawn> {
        let rows: Vec<Value> = crate::py_to_json(items)?
            .as_array()
            .ok_or_else(|| {
                pyo3::exceptions::PyTypeError::new_err("spawn(items)：要一个 list（每条一个 JSON 值）")
            })?
            .clone();
        Ok(crate::flow::PySpawn::new(
            self.inner.clone(),
            rows,
            id,
        ))
    }

    /// 一次调用句柄：`await p.llm().text("…")`。
    fn llm(&self) -> PyLlm {
        PyLlm {
            inner: self.inner.llm(),
        }
    }

    /// 成话回合默认是否**流式**（核心库 `Pie::stream`；**SDK 默认 `true`**）。
    ///
    /// 流式下 `timeout_seconds` 按“等不到数据”计（每来一块就重置），非流式后端是“算完才发”，
    /// 高思考 + 长输出很容易撞满。要一次性拿全就 `p.stream(false)`。
    fn stream(&self, on: bool) -> Self {
        Self::wrap(self.inner.clone().stream(on))
    }

    /// 把当前会话写盘（没有会话 → 报 `NoConv`）。
    ///
    /// 为什么要手动调：`chat()` **不会**自动落盘（核心库只给 `Session::save`，
    /// 子任务那边是 `run_child` 自己调一次）。`persist(id)` 只给了目录，不写文件。
    fn save(&self) -> PyResult<()> {
        self.inner.save().map_err(pie_error)
    }

    /// 取消这个 `Pie` 下面的一切在飞调用（粘滞：之后的新调用立刻 `CancelledError`）。
    fn cancel(&self) {
        self.inner.cancel();
    }

    /// 这一支是否已被取消（自己或上游）——`while not p.cancelled():` 用。
    fn cancelled(&self) -> bool {
        self.inner.cancelled()
    }

    /// 累计用量：`{calls, prompt_tokens, completion_tokens, ...}`。
    fn usage(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let u = self.inner.usage();
        let d = PyDict::new(py);
        d.set_item("calls", u.calls)?;
        d.set_item("prompt_tokens", u.prompt_tokens)?;
        d.set_item("completion_tokens", u.completion_tokens)?;
        d.set_item("total_tokens", u.total_tokens)?;
        Ok(d.into_any().unbind())
    }

    /// 命中计数：`{tape, cache}`（是 `usage()["calls"]` 的子集）。
    fn hits(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let h = self.inner.hits();
        let d = PyDict::new(py);
        d.set_item("tape", h.tape)?;
        d.set_item("cache", h.cache)?;
        Ok(d.into_any().unbind())
    }

    fn __repr__(&self) -> String {
        format!("<pie.Pie model={}>", self.inner.config().model)
    }
}

// ---------------------------------------------------------------- Llm

/// 一次模型调用句柄（`p.llm()`）。所有方法返回**可 await** 的对象。
///
/// ```python
/// llm = pie.Pie().llm()
/// await llm.text("用一句话解释 KV cache")
/// await llm.json("给这段打标：…")          # → dict / list / str（解析好的 JSON）
/// await llm.yes("这条与编程有关吗？", "…")  # → bool
/// await llm.choose("属于哪类？", ["代码", "散文"])  # → int（下标）
/// ```
#[pyclass(name = "Llm", module = "pie", skip_from_py_object)]
#[derive(Clone)]
pub struct PyLlm {
    pub inner: Llm,
}

impl PyLlm {
    /// 在 tokio 上跑一个核心 future，把结果转成 Python 对象（期间释放 GIL）。
    fn spawn<F, T, C>(py: Python<'_>, fut: F, conv: C) -> PyResult<Py<PyAny>>
    where
        F: std::future::Future<Output = std::result::Result<T, pie::Error>> + Send + 'static,
        T: Send + 'static,
        C: Fn(Python<'_>, T) -> PyResult<Py<PyAny>> + Send + 'static,
    {
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let got = fut.await.map_err(|e| Python::attach(|_py| pie_error(e)))?;
            Python::attach(|py| conv(py, got))
        })
        .map(|obj| obj.unbind())
    }
}

#[pymethods]
impl PyLlm {
    /// 「一句话进、一句话出」：返回可 await 的正文。
    fn text(&self, py: Python<'_>, prompt: String) -> PyResult<Py<PyAny>> {
        let llm = self.inner.clone();
        Self::spawn(py, async move { llm.text(prompt).await }, |py, s| {
            Ok(s.into_pyobject(py)?.into_any().unbind())
        })
    }

    /// 多轮消息（`[{"role": "user", "content": "…"}]`），返回正文。
    fn chat(&self, py: Python<'_>, messages: &Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
        let msgs: Vec<pie::llm::Message> = serde_json::from_value(crate::py_to_json(messages)?)
            .map_err(|e| pie_error(format!("messages 解析失败（要 API 形状的 dict 列表）: {e}")))?;
        let llm = self.inner.clone();
        Self::spawn(py, async move { llm.chat(&msgs).await }, |py, s| {
            Ok(s.into_pyobject(py)?.into_any().unbind())
        })
    }

    /// 结构化输出：解析成 Python 值（`dict` / `list` / `str` / …），带一次「按报错修复」重试。
    fn json(&self, py: Python<'_>, prompt: String) -> PyResult<Py<PyAny>> {
        let llm = self.inner.clone();
        Self::spawn(
            py,
            async move { llm.json::<Value>(prompt).await },
            |py, v| crate::to_py(py, &v),
        )
    }

    /// 二分类判定：返回 `bool`。
    fn yes(&self, py: Python<'_>, question: String, context: String) -> PyResult<Py<PyAny>> {
        let llm = self.inner.clone();
        Self::spawn(
            py,
            async move { llm.yes(&question, &context).await },
            |py, b| Ok(b.into_pyobject(py)?.to_owned().into_any().unbind()),
        )
    }

    /// 多选一：返回**下标**（解析不出来就报错）。
    fn choose(&self, py: Python<'_>, prompt: String, options: Vec<String>) -> PyResult<Py<PyAny>> {
        let llm = self.inner.clone();
        Self::spawn(
            py,
            async move {
                let opts: Vec<&str> = options.iter().map(String::as_str).collect();
                llm.choose(prompt, &opts).await
            },
            |py, i| Ok(i.into_pyobject(py)?.into_any().unbind()),
        )
    }

    /// 按评分表给证据打分（返回可 await 的 [`pie.Judgement`]）。
    ///
    /// `spec` 吃三种：`dict` / `list`（评分项）、文件路径（`.json`，或 Harbor 的 `judge.toml`）。
    /// `evidence` 吃 `str`（= 回答）或 `{"task","answer","artifacts","excerpts","trace"}`。
    ///
    /// 判分失败（上游报错 / JSON 两次都不合法）**不抛异常**，结果里 `error` 非空 ——
    /// 因为判分侧的调用方（如 rewardkit criterion）只能返回 0..1，抛异常会让整份判分崩掉。
    #[pyo3(signature = (spec, evidence, *, threshold=0.5, samples=1, max_evidence_chars=12_000, temperature=0.0, model=None))]
    fn judge(
        &self,
        py: Python<'_>,
        spec: &Bound<'_, PyAny>,
        evidence: &Bound<'_, PyAny>,
        threshold: f64,
        samples: usize,
        max_evidence_chars: usize,
        temperature: f32,
        model: Option<String>,
    ) -> PyResult<Py<PyAny>> {
        let parsed = rubric_from_py(spec);
        let ev = evidence_from_py(evidence)?;
        let opts = JudgeOptions {
            threshold,
            samples,
            max_evidence_chars,
            temperature,
            model,
        };
        let llm = self.inner.clone();
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            // 评分表不合法也要经过同一条「返回 Judgement」的路（异步接口必须是 awaitable）
            let judged = match parsed {
                Err(reason) => pie::Judgement::failed(reason, opts.threshold),
                Ok(rubric) => llm.judge(&rubric, &ev, opts).await,
            };
            Python::attach(|py| {
                let obj = Py::new(py, PyJudgement { inner: judged })?;
                Ok(obj.into_any())
            })
        })
        .map(|obj| obj.unbind())
    }

    /// `judge` 的**同步**版（给 rewardkit criterion / 脚本）：内部 block_on，期间释放 GIL。
    #[pyo3(signature = (spec, evidence, *, threshold=0.5, samples=1, max_evidence_chars=12_000, temperature=0.0, model=None))]
    fn judge_sync(
        &self,
        py: Python<'_>,
        spec: &Bound<'_, PyAny>,
        evidence: &Bound<'_, PyAny>,
        threshold: f64,
        samples: usize,
        max_evidence_chars: usize,
        temperature: f32,
        model: Option<String>,
    ) -> PyResult<PyJudgement> {
        let rubric = match rubric_from_py(spec) {
            Ok(rubric) => rubric,
            Err(reason) => {
                return Ok(PyJudgement {
                    inner: pie::Judgement::failed(reason, threshold),
                });
            }
        };
        let ev = evidence_from_py(evidence)?;
        let opts = JudgeOptions {
            threshold,
            samples,
            max_evidence_chars,
            temperature,
            model,
        };
        let llm = self.inner.clone();
        let judged = py.detach(|| crate::runtime().block_on(llm.judge(&rubric, &ev, opts)));
        Ok(PyJudgement { inner: judged })
    }

    fn __repr__(&self) -> String {
        format!("<pie.Llm model={}>", self.inner.model_id())
    }
}

// ---------------------------------------------------------------- Judgement

/// 一次判分的结果（`await llm.judge(...)` 的返回值）。
///
/// ```python
/// j = await pie.Pie().llm().judge(rubric, evidence)
/// j.score, j.passed(), j.error, j.unjudged, j.criteria[0]["quote"]
/// j.to_dict()          # 直接 json.dump / 落 reward-details.json
/// ```
#[pyclass(name = "Judgement", module = "pie", skip_from_py_object)]
#[derive(Clone)]
pub struct PyJudgement {
    pub inner: pie::Judgement,
}

#[pymethods]
impl PyJudgement {
    /// `Σ(weight × score) / Σweight`（0..1）
    #[getter]
    fn score(&self) -> f64 {
        self.inner.score
    }

    #[getter]
    fn threshold(&self) -> f64 {
        self.inner.threshold
    }

    /// 非空 = 没判成（基础设施问题，≠ 判了不过）
    #[getter]
    fn error(&self) -> &str {
        &self.inner.error
    }

    /// 这次是否命中了 `Pie` 的 prompt 缓存 / tape
    #[getter]
    fn cached(&self) -> bool {
        self.inner.cached
    }

    /// rubric 里有、模型没判的 id（非空时 `passed()` 一律 False）
    #[getter]
    fn unjudged(&self) -> Vec<String> {
        self.inner.unjudged.clone()
    }

    /// 模型多给的 id（已忽略，只为排查留痕）
    #[getter]
    fn extra(&self) -> Vec<String> {
        self.inner.extra.clone()
    }

    /// 逐条结果：`[{"id","weight","type","met","value","score","quote"}]`
    #[getter]
    fn criteria(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        crate::to_py(py, &self.inner.criteria)
    }

    /// 判成 + 每条都判了 + 分数达标。
    fn passed(&self) -> bool {
        self.inner.passed()
    }

    fn to_dict(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        crate::to_py(py, &self.inner)
    }

    fn __repr__(&self) -> String {
        format!(
            "<pie.Judgement score={:.2} threshold={:.2} criteria={} error={:?}>",
            self.inner.score,
            self.inner.threshold,
            self.inner.criteria.len(),
            self.inner.error
        )
    }
}

// ---------------------------------------------------------------- 参数转换

/// `spec`：字符串 / `os.PathLike` → 当文件路径读（`.json` / `.toml`）；其余 → 当 JSON 值。
///
/// 返回 `Err(String)` 而不是 `PyErr`：“评分表不合法”是**调用方的输入问题**，按契约要进
/// `Judgement.error`（不抛异常），否则 rewardkit criterion 会因一条错 rubric 整份崩掉。
fn rubric_from_py(spec: &Bound<'_, PyAny>) -> std::result::Result<Rubric, String> {
    if let Some(path) = spec_path(spec) {
        return Rubric::load(std::path::Path::new(&path)).map_err(|e| e.to_string());
    }
    let json = crate::py_to_json(spec).map_err(|e| e.to_string())?;
    Rubric::from_json(&json).map_err(|e| e.to_string())
}

/// 取 `str` / `pathlib.Path` 里的路径（判分侧经常直接传 `Path`）。
fn spec_path(spec: &Bound<'_, PyAny>) -> Option<String> {
    if let Ok(text) = spec.extract::<String>() {
        return Some(text);
    }
    if spec.hasattr("__fspath__").unwrap_or(false) {
        if let Ok(value) = spec.call_method0("__fspath__") {
            if let Ok(text) = value.extract::<String>() {
                return Some(text);
            }
        }
    }
    None
}

/// `evidence`：字符串 → 回答正文；对象 → 按字段解析。
fn evidence_from_py(evidence: &Bound<'_, PyAny>) -> PyResult<Evidence> {
    let json = crate::py_to_json(evidence)?;
    Ok(Evidence::from_value(&json))
}

// ---------------------------------------------------------------- Chat 的产物
// （`Outcome` → dict 在 `chat.rs` 里，那边是唯一的消费方）

// ---------------------------------------------------------------- 去重器

/// 把 Python 对象包成 `Item<Value>`（`id` 用 JSON 的短哈希，`meta` 空）。
fn as_item(value: &Bound<'_, PyAny>) -> PyResult<pie::Item<Value>> {
    let data = crate::py_to_json(value)?;
    Ok(pie::Item {
        id: String::new(),
        data,
        meta: pie::Meta::default(),
    })
}

fn dedup_err(e: PieErrorCore) -> PyErr {
    pie_error(e)
}

/// 严格相等去重：指纹完全一样才算重复。key 默认取 JSON 的 `text` 字段。
///
/// ```python
/// d = pie.ExactDeduper()                  # 默认 text
/// d = pie.ExactDeduper(key="id")          # 指定字段
/// d = pie.ExactDeduper(whole=True)        # 整条记录相等才算重
/// d.add({"text": "x"})                    # True = 第一次见到
/// ```
#[pyclass(name = "ExactDeduper", module = "pie")]
pub struct PyExactDeduper {
    pub inner: Mutex<pie::ExactDeduper>,
}

#[pymethods]
impl PyExactDeduper {
    #[new]
    #[pyo3(signature = (*, key=None, whole=false))]
    fn new(key: Option<&str>, whole: bool) -> Self {
        let mut d = pie::ExactDeduper::new();
        if whole {
            d = d.whole();
        } else if let Some(k) = key {
            d = d.field(Box::leak(k.to_string().into_boxed_str()));
        }
        Self {
            inner: Mutex::new(d),
        }
    }

    /// 这条见过没？`True` = 第一次见到（并已记下）。
    fn add(&self, value: &Bound<'_, PyAny>) -> PyResult<bool> {
        let item = as_item(value)?;
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        pie::Deduper::accept(&mut *guard, &item).map_err(dedup_err)
    }
}

/// **Simhash**：64 bit 指纹，汉明距离 ≤ 阈值算重复（默认 10）。
///
/// ```python
/// d = pie.SimhashDeduper(hamming=10, key="text")
/// ```
#[pyclass(name = "SimhashDeduper", module = "pie")]
pub struct PySimhashDeduper {
    pub inner: Mutex<pie::SimhashDeduper>,
}

#[pymethods]
impl PySimhashDeduper {
    #[new]
    #[pyo3(signature = (hamming=10, *, key=None, whole=false))]
    fn new(hamming: u32, key: Option<&str>, whole: bool) -> Self {
        let mut d = pie::SimhashDeduper::new().hamming(hamming);
        if whole {
            d = d.whole();
        } else if let Some(k) = key {
            d = d.field(Box::leak(k.to_string().into_boxed_str()));
        }
        Self {
            inner: Mutex::new(d),
        }
    }

    /// 这段文本的 64 bit 指纹（调试/测试用）。
    fn hash(&self, text: &str) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .hash(text)
    }

    fn add(&self, value: &Bound<'_, PyAny>) -> PyResult<bool> {
        let item = as_item(value)?;
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        pie::Deduper::accept(&mut *guard, &item).map_err(dedup_err)
    }
}

/// **Minhash**：Jaccard 相似度 ≥ 阈值算重复（默认 0.85）。
///
/// ```python
/// d = pie.MinhashDeduper(jaccard=0.85, shingle=5, key="text")
/// ```
#[pyclass(name = "MinhashDeduper", module = "pie")]
pub struct PyMinhashDeduper {
    pub inner: Mutex<pie::MinhashDeduper>,
}

#[pymethods]
impl PyMinhashDeduper {
    #[new]
    #[pyo3(signature = (jaccard=0.85, shingle=5, k=64, *, key=None, whole=false))]
    fn new(jaccard: f32, shingle: usize, k: usize, key: Option<&str>, whole: bool) -> Self {
        let mut d = pie::MinhashDeduper::new()
            .jaccard(jaccard)
            .shingle(shingle)
            .k(k);
        if whole {
            d = d.whole();
        } else if let Some(k) = key {
            d = d.field(Box::leak(k.to_string().into_boxed_str()));
        }
        Self {
            inner: Mutex::new(d),
        }
    }

    fn add(&self, value: &Bound<'_, PyAny>) -> PyResult<bool> {
        let item = as_item(value)?;
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        pie::Deduper::accept(&mut *guard, &item).map_err(dedup_err)
    }
}

// ---------------------------------------------------------------- 注册

pub fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PyPie>()?;
    m.add_class::<crate::chat::PyChat>()?;
    m.add_class::<PyLlm>()?;
    m.add_class::<PyJudgement>()?;
    m.add_class::<PyExactDeduper>()?;
    m.add_class::<PySimhashDeduper>()?;
    m.add_class::<PyMinhashDeduper>()?;
    Ok(())
}
