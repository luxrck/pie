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

use std::sync::{Arc, Mutex};

use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList};
use serde_json::Value;

use pie::{Cache, Error as PieErrorCore, Llm, Pie};

use crate::pie_error;

// ---------------------------------------------------------------- Pie

/// 「一套配置 + 共享资源」的根：建一次，反复派生 `llm()` / `batch()`。
///
/// ```python
/// import pie
/// p = pie.Pie()                       # 读 ~/.pie/config.toml
/// p = pie.Pie.load("/proj")           # 目录 → <dir>/config.toml，数据也落在那儿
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

    /// 从**目录或文件**加载（口径同 CLI `-c`）。
    #[staticmethod]
    fn load(path: &str) -> PyResult<Self> {
        Pie::load(path).map(Self::wrap).map_err(pie_error)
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
        self.inner.clone().tape(path).map(Self::wrap).map_err(pie_error)
    }

    /// 真跑 + 把结果追加到 jsonl。
    fn recording(&self, path: &str) -> PyResult<Self> {
        self.inner
            .clone()
            .recording(path)
            .map(Self::wrap)
            .map_err(pie_error)
    }

    /// 一条任务的 agent（= 一条会话，带工具循环）：`await p.agent().run("…")`。
    ///
    /// 参数与 `pie.agent(..)` 同：`persist`（落盘目录/id）、`max_steps`、`parallel_tools`、`tools`。
    #[pyo3(signature = (persist=None, max_steps=None, parallel_tools=None, tools=None))]
    fn agent(
        &self,
        persist: Option<String>,
        max_steps: Option<usize>,
        parallel_tools: Option<bool>,
        tools: Option<&crate::PyRegistry>,
    ) -> PyAgent {
        let agent = self.inner.agent();
        PyAgent::wrap(build_agent(agent, persist, max_steps, parallel_tools, tools))
    }

    /// 一次调用句柄：`await p.llm().text("…")`。
    fn llm(&self) -> PyLlm {
        PyLlm {
            inner: self.inner.llm(),
        }
    }

    /// 取消这个 `Pie` 下面的一切在飞调用（粘滞：之后的新调用立刻 `CancelledError`）。
    fn cancel(&self) {
        self.inner.cancel().cancel();
    }

    /// 取消之后复位（否则一直处于取消态）。
    fn reset_cancel(&self) {
        self.inner.cancel().reset();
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
    fn choose(
        &self,
        py: Python<'_>,
        prompt: String,
        options: Vec<String>,
    ) -> PyResult<Py<PyAny>> {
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

    fn __repr__(&self) -> String {
        format!("<pie.Llm model={}>", self.inner.model_id())
    }
}

// ---------------------------------------------------------------- Agent

fn build_agent(
    mut agent: pie::Agent,
    persist: Option<String>,
    max_steps: Option<usize>,
    parallel_tools: Option<bool>,
    tools: Option<&crate::PyRegistry>,
) -> pie::Agent {
    if let Some(dir) = persist {
        agent = agent.persist(Some(&dir));
    }
    if let Some(n) = max_steps {
        agent = agent.max_steps(n);
    }
    if let Some(on) = parallel_tools {
        agent = agent.parallel_tools(on);
    }
    if let Some(reg) = tools {
        agent = agent.tools(reg.inner.clone());
    }
    agent
}

/// 一条任务的 agent：`await agent.run("任务")`，可多次 `run`（历史累积）。
///
/// ```python
/// a = pie.agent(persist="runs/x", max_steps=8)
/// await a.run("看看当前目录")
/// await a.run("把上面那个文件补个测试")     # 接着同一个会话
/// a.session_path(), a.steps(), a.usage()
/// ```
#[pyclass(name = "Agent", module = "pie", skip_from_py_object)]
#[derive(Clone)]
pub struct PyAgent {
    /// `Agent::run(&mut self)` → 跑之前把它 take 出来，跑完放回去（期间这个句柄「忙」）。
    inner: Arc<Mutex<Option<pie::Agent>>>,
}

impl PyAgent {
    fn wrap(agent: pie::Agent) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Some(agent))),
        }
    }

    /// 取出 → 应用 → 放回（`persist` / `max_steps` 这些是消费型建造者）。
    fn with<F>(&self, f: F) -> Self
    where
        F: FnOnce(pie::Agent) -> pie::Agent,
    {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(agent) = guard.take() {
            *guard = Some(f(agent));
        }
        Self {
            inner: Arc::clone(&self.inner),
        }
    }

    fn peek<T>(&self, f: impl FnOnce(&pie::Agent) -> T) -> PyResult<T> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .as_ref()
            .map(f)
            .ok_or_else(|| pie_error("agent 正忙（上一次 run 还没结束）"))
    }
}

#[pymethods]
impl PyAgent {
    /// 落盘：之后历史写进 `<数据根>/sessions/<id>/`。
    fn persist(&self, id: &str) -> Self {
        self.with(|a| a.persist(Some(id)))
    }

    /// 单回合最多几步。
    fn max_steps(&self, n: usize) -> Self {
        self.with(|a| a.max_steps(n))
    }

    /// 同一批 `tool_call` 是否并发。
    fn parallel_tools(&self, on: bool) -> Self {
        self.with(|a| a.parallel_tools(on))
    }

    /// 换工具集（默认内置五件）。
    fn tools(&self, registry: &crate::PyRegistry) -> Self {
        let reg = registry.inner.clone();
        self.with(|a| a.tools(reg))
    }

    /// 跑一次任务：`await agent.run("…")` → 最终正文。
    fn run(&self, py: Python<'_>, task: String) -> PyResult<Py<PyAny>> {
        let slot = Arc::clone(&self.inner);
        let agent = {
            let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .take()
                .ok_or_else(|| pie_error("agent 正忙（上一次 run 还没结束）"))?
        };
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let mut agent = agent;
            let got = agent.run(&task).await;
            *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(agent);
            got.map_err(|e| Python::attach(|_py| pie_error(e)))
        })
        .map(|obj| obj.unbind())
    }

    /// 一共问了几次模型。
    fn steps(&self) -> PyResult<usize> {
        self.peek(|a| a.steps())
    }

    fn session_id(&self) -> PyResult<String> {
        self.peek(|a| a.session_id())
    }

    fn session_path(&self) -> PyResult<String> {
        self.peek(|a| a.session_path().display().to_string())
    }

    /// **落盘**目录（没 `persist` 过 → `None`）。
    fn persist_dir(&self) -> PyResult<Option<String>> {
        self.peek(|a| a.persist_dir().map(|p| p.display().to_string()))
    }

    fn usage(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let u = self.peek(|a| a.usage())?;
        let d = PyDict::new(py);
        d.set_item("calls", u.calls)?;
        d.set_item("prompt_tokens", u.prompt_tokens)?;
        d.set_item("completion_tokens", u.completion_tokens)?;
        Ok(d.into_any().unbind())
    }

    fn __repr__(&self) -> String {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_ref() {
            Some(a) => format!(
                "<pie.Agent id={} steps={}>",
                a.session_id(),
                a.steps()
            ),
            None => "<pie.Agent busy>".to_string(),
        }
    }
}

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
        let mut d = pie::MinhashDeduper::new().jaccard(jaccard).shingle(shingle).k(k);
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

/// 一次性算某段文本的 simhash（省得为一个值建对象）。
#[pyfunction]
fn simhash(text: &str) -> u64 {
    pie::SimhashDeduper::new().hash(text)
}

// ---------------------------------------------------------------- jsonl 小工具

/// 读 jsonl：一行一个 JSON 值，返回 `list`（坏行默认跳过）。
///
/// 大文件请用 `pie.batch(path)`（它是流式的）；这个只是给「先看一眼」用。
#[pyfunction]
#[pyo3(signature = (path, bad_line="skip"))]
fn read_jsonl(py: Python<'_>, path: &str, bad_line: &str) -> PyResult<Py<PyAny>> {
    let text = std::fs::read_to_string(path).map_err(|e| pie_error(format!("{path}: {e}")))?;
    let list = PyList::empty(py);
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(line) {
            Ok(v) => list.append(crate::to_py(py, &v)?)?,
            Err(e) => {
                if bad_line.eq_ignore_ascii_case("fail") {
                    return Err(pie_error(format!("{path}: 坏行 {e}")));
                }
            }
        }
    }
    Ok(list.into_any().unbind())
}

/// 写 jsonl：每条 `{"id": …, "data": …}`（与 Rust 侧 `write_jsonl` 同格式，便于续跑）。
#[pyfunction]
#[pyo3(signature = (path, items))]
fn write_jsonl(path: &str, items: &Bound<'_, PyAny>) -> PyResult<()> {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| pie_error(format!("{path}: {e}")))?;
    for item in items.try_iter()? {
        let item = item?;
        let line = crate::py_to_json(&item)?;
        writeln!(file, "{line}").map_err(|e| pie_error(format!("{path}: {e}")))?;
    }
    Ok(())
}

/// 读已有 id（续跑用）。
#[pyfunction]
fn read_ids(path: &str) -> PyResult<Vec<String>> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(_) => return Ok(Vec::new()),
    };
    let mut ids = Vec::new();
    for line in text.lines() {
        if let Ok(v) = serde_json::from_str::<Value>(line.trim())
            && let Some(id) = v.get("id").and_then(Value::as_str)
        {
            ids.push(id.to_string());
        }
    }
    Ok(ids)
}

pub fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    let py = m.py();
    m.add_class::<PyPie>()?;
    m.add_class::<PyLlm>()?;
    m.add_class::<PyAgent>()?;
    m.add_class::<PyExactDeduper>()?;
    m.add_class::<PySimhashDeduper>()?;
    m.add_class::<PyMinhashDeduper>()?;
    m.add_function(wrap_pyfunction!(simhash, m)?)?;
    m.add_function(wrap_pyfunction!(read_jsonl, m)?)?;
    m.add_function(wrap_pyfunction!(write_jsonl, m)?)?;
    m.add_function(wrap_pyfunction!(read_ids, m)?)?;
    let _ = py;
    Ok(())
}
