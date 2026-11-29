//! `pie.batch`：**薄封装核心库的 [`pie::Batch`]** —— 阶段 / 旋钮 / 终端一一对应。
//!
//! 这里不写编排：并发、保序、失败策略、`resume`、进度、`Stats` 全在核心库里；
//! 本模块只做三件事：
//!   1. Python 的 `list` / jsonl 路径 → 一个 `Source<PyVal>`（`id=` 决定 `Sample.id`）；
//!   2. 每个 stage / 终端一对一转发，Python 回调（同步函数或协程）→ 核心库的 `async` 闭包；
//!   3. 进度 sink / `Stats` / `Sample` 的类型转换。
//!
//! 2026-11-23 之前这套编排在 `_batch.py` 里用 asyncio 重写过一遍（两份实现会各自漂移），
//! 现在只剩这一份；`_batch.py` 只留 `batch(...)` 入口与 `async for` 的糖。

use std::sync::{Arc, Mutex as StdMutex};

use futures_util::StreamExt;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList};
use serde_json::Value;

use pie::{ErrorPolicy, Pie, Sample, Source};

use crate::flow::PySample;
use crate::progress::PyProgressState;
use crate::{json_to_py, pie_error};

/// Python 对象的一层壳：`pyo3::Py<T>` 在 0.29 没实现 `Clone`（要 `clone_ref(py)`），
/// 而核心库的 `Sample<T>` / `filter` 阶段都要求 `T: Clone` —— 这里补上（拿 GIL 复制引用）。
#[derive(Debug)]
pub(crate) struct PyVal(pub(crate) Py<PyAny>);

impl Clone for PyVal {
    fn clone(&self) -> Self {
        PyVal(Python::attach(|py| self.0.clone_ref(py)))
    }
}

impl PyVal {
    fn get(&self, py: Python<'_>) -> Py<PyAny> {
        self.0.clone_ref(py)
    }
}

// ---------------------------------------------------------------- 源

/// 批的源：内存里的行（已转成 Python 对象）或一个 jsonl 文件。
enum PySource {
    Rows(Vec<(String, PyVal, pie::Meta)>),
    Path {
        path: std::path::PathBuf,
        id_field: Option<String>,
        on_error: ErrorPolicy,
        total: Option<u64>,
    },
}

impl Source<PyVal> for PySource {
    fn into_stream(self) -> pie::SampleStream<PyVal> {
        match self {
            PySource::Rows(rows) => Box::pin(futures_util::stream::iter(
                rows.into_iter()
                    .map(|(id, data, meta)| Ok(Sample::with_meta(id, data, meta))),
            )),
            PySource::Path {
                path,
                id_field,
                on_error,
                ..
            } => {
                // 复用核心库的 jsonl 加载（读不出来的记录怎么办、`id=` 取字段都在那儿）
                let mut json = pie::Json::file(path).on_error(on_error);
                if let Some(field) = id_field {
                    json = json.id_field(&field);
                }
                let src: pie::SampleStream<Value> = json.into_stream();
                Box::pin(src.map(|step| {
                    step.map(|sample| {
                        let data = PyVal(Python::attach(|py| {
                            json_to_py(py, &sample.data).unwrap_or_else(|_| py.None())
                        }));
                        Sample::with_meta(sample.id, data, sample.meta)
                    })
                }))
            }
        }
    }

    fn total(&self) -> Option<u64> {
        match self {
            PySource::Rows(rows) => Some(rows.len() as u64),
            PySource::Path { total, .. } => *total,
        }
    }
}

/// 数一下 jsonl 有多少行（只为进度条的分母；读不动就当未知）。
fn count_lines(path: &std::path::Path) -> Option<u64> {
    let text = std::fs::read_to_string(path).ok()?;
    Some(text.lines().filter(|l| !l.trim().is_empty()).count() as u64)
}

// ---------------------------------------------------------------- 阶段

enum Stage {
    Map {
        f: Py<PyAny>,
        n: Option<usize>,
        ordered: bool,
    },
    Filter(Py<PyAny>),
    FlatMap(Py<PyAny>),
    Dedup(Py<PyAny>),
}

// ---------------------------------------------------------------- 进度

/// 把 Python 的进度 sink 接到核心库的 [`pie::Progress`] 上。
///
/// 对象有 `update` / `finish` 就调方法，否则当可调用对象调（与 `_batch.py` 时代的约定一致）。
struct PySink {
    sink: Py<PyAny>,
}

impl PySink {
    fn call(&self, method: &str, state: &pie::ProgressState) {
        Python::attach(|py| {
            let Ok(st) = Py::new(py, PyProgressState { inner: *state }) else {
                return;
            };
            let bound = self.sink.bind(py);
            if bound.hasattr(method).unwrap_or(false) {
                let _ = bound.call_method1(method, (st,));
            } else if method == "update" && bound.is_callable() {
                let _ = bound.call1((st,));
            }
        });
    }
}

impl pie::Progress for PySink {
    fn update(&self, state: &pie::ProgressState) {
        self.call("update", state);
    }
    fn finish(&self, state: &pie::ProgressState) {
        self.call("finish", state);
    }
}

// ---------------------------------------------------------------- Stats

/// 一批跑完的汇总（= Rust [`pie::Stats`]，字段一一对应）。
#[pyclass(name = "Stats", module = "pie", skip_from_py_object)]
pub struct PyStats {
    pub(crate) inner: pie::Stats,
}

#[pymethods]
impl PyStats {
    #[getter]
    fn items(&self) -> usize {
        self.inner.items
    }
    #[getter]
    fn kept(&self) -> usize {
        self.inner.kept
    }
    #[getter]
    fn dropped(&self) -> usize {
        self.inner.dropped
    }
    #[getter]
    fn failed(&self) -> usize {
        self.inner.failed
    }
    /// 期间发生的模型调用次数（成功+失败，含重试）。
    #[getter]
    fn calls(&self) -> i64 {
        self.inner.calls
    }
    #[getter]
    fn tokens_prompt(&self) -> i64 {
        self.inner.tokens_prompt
    }
    #[getter]
    fn tokens_completion(&self) -> i64 {
        self.inner.tokens_completion
    }
    /// 期间命中的缓存条数（`calls` 的子集）。
    #[getter]
    fn cache_hits(&self) -> u64 {
        self.inner.cache_hits
    }
    /// 期间回放的 tape 条数（`calls` 的子集）。
    #[getter]
    fn tape_hits(&self) -> u64 {
        self.inner.tape_hits
    }
    #[getter]
    fn elapsed(&self) -> f64 {
        self.inner.elapsed.as_secs_f64()
    }

    /// 失败清单（`[(id, 说明)]`，最多 20 条 —— 与核心库同口径）。
    #[getter]
    fn failures(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let list = PyList::empty(py);
        for f in &self.inner.failures {
            list.append((f.id.clone(), f.error.to_string()))?;
        }
        Ok(list.into_any().unbind())
    }

    fn as_dict(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let d = PyDict::new(py);
        d.set_item("items", self.inner.items)?;
        d.set_item("kept", self.inner.kept)?;
        d.set_item("dropped", self.inner.dropped)?;
        d.set_item("failed", self.inner.failed)?;
        d.set_item("calls", self.inner.calls)?;
        d.set_item("tokens_prompt", self.inner.tokens_prompt)?;
        d.set_item("tokens_completion", self.inner.tokens_completion)?;
        d.set_item("cache_hits", self.inner.cache_hits)?;
        d.set_item("tape_hits", self.inner.tape_hits)?;
        d.set_item("elapsed", self.inner.elapsed.as_secs_f64())?;
        d.set_item("failures", self.failures(py)?)?;
        Ok(d.into_any().unbind())
    }

    fn __repr__(&self) -> String {
        format!(
            "<Stats kept={} dropped={} failed={} calls={} elapsed={:.1}s>",
            self.inner.kept,
            self.inner.dropped,
            self.inner.failed,
            self.inner.calls,
            self.inner.elapsed.as_secs_f64()
        )
    }
}

// ---------------------------------------------------------------- 批

/// 开跑前攒下的全部决定（`pie::Batch` 不是 `Clone`，所以每次开跑按它重建一条）。
struct Builder {
    pie: Pie,
    source: PySource,
    stages: Vec<Stage>,
    concurrency: usize,
    on_error: ErrorPolicy,
    progress: Option<Py<PyAny>>,
    take: Option<usize>,
    skip: usize,
    resume: Option<std::path::PathBuf>,
    sessions: bool,
    inherit: bool,
    brief: Option<String>,
    tools: Option<pie::tools::Registry>,
    max_steps: Option<usize>,
}

/// `Ready` = 还没跑；`Streaming` = 已经开跑（`next()` 逐条拉时临时借出）。
enum State {
    Ready(Box<Builder>),
    Streaming(Option<pie::Batch<PyVal>>),
    Done,
}

/// 一条批：`pie.batch(源)` → 阶段 → 终端（`collect` / `for_each` / `write_jsonl` / `next`）。
///
/// 惰性：阶段只登记，`await ....collect()` 才开跑，且**只能跑一次**（流是单次消费的）。
/// 链式方法都是**就地改自己并返回同一个对象**（与 `_batch.py` 时代的用法一致）。
#[pyclass(name = "Batch", module = "pie")]
pub struct PyBatch {
    state: Arc<StdMutex<State>>,
}

impl PyBatch {
    /// 同上，但在已经借出（`PyRef`）的情况下就地改（`Pie.spawn` 走这条）。
    pub(crate) fn into_spawn_ref(&self) -> PyResult<()> {
        Self::edit_state(&self.state, |b| {
            b.sessions = true;
            b.concurrency = pie::SPAWN_CONCURRENCY;
            Ok(())
        })
    }

    fn edit_state(
        state: &StdMutex<State>,
        f: impl FnOnce(&mut Builder) -> PyResult<()>,
    ) -> PyResult<()> {
        let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
        match &mut *state {
            State::Ready(b) => f(b),
            State::Streaming(_) | State::Done => Err(pie_error(
                "这条批已经开跑了：阶段/旋钮不能再改（流是单次消费的）",
            )),
        }
    }

    fn take_batch(&self, py: Python<'_>) -> PyResult<pie::Batch<PyVal>> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match std::mem::replace(&mut *guard, State::Done) {
            State::Ready(b) => build(py, *b),
            _ => Err(pie_error("这条批已经跑过了（流是单次消费的）")),
        }
    }
}

/// 按 builder 造一条可跑的 `pie::Batch`（阶段顺序 = 登记顺序）。
fn build(py: Python<'_>, b: Builder) -> PyResult<pie::Batch<PyVal>> {
    let locals = locals_of(py)?;
    let concurrency = b.concurrency;
    let mut batch = b
        .pie
        .batch(b.source)
        .concurrency(concurrency)
        .on_error(b.on_error);
    if b.sessions {
        batch = batch.sessions();
    }
    if b.inherit {
        batch = batch.inherit();
    }
    if let Some(t) = &b.brief {
        batch = batch.brief(t.clone());
    }
    if let Some(t) = b.tools.clone() {
        batch = batch.tools(t);
    }
    if let Some(n) = b.max_steps {
        batch = batch.max_steps(n);
    }
    if let Some(sink) = &b.progress {
        batch = batch.progress(PySink {
            sink: sink.clone_ref(py),
        });
    }
    if let Some(n) = b.take {
        batch = batch.take(n);
    }
    if b.skip > 0 {
        batch = batch.skip(b.skip);
    }
    if let Some(path) = &b.resume {
        batch = batch.resume(path).map_err(pie_error)?;
    }
    for stage in b.stages {
        batch = match stage {
            Stage::Map { f, n, ordered } => {
                let mapper = map_adapter(py, f, locals.clone());
                match (n, ordered) {
                    (Some(1), _) => batch.sequential(mapper),
                    (Some(k), _) => batch.concurrent(k, mapper),
                    (None, false) => batch.unordered(concurrency, mapper),
                    (None, true) => batch.map(mapper),
                }
            }
            Stage::Filter(f) => {
                let f = f.clone_ref(py);
                let locals = locals.clone();
                batch.filter(move |pie: Pie, sample: Arc<Sample<PyVal>>| {
                    let f = Python::attach(|py| f.clone_ref(py));
                    let locals = locals.clone();
                    async move {
                        let owned = (*sample).clone();
                        let got = call_stage(locals, f, pie, owned)
                            .await
                            .map_err(py_failure)?;
                        Python::attach(|py| got.bind(py).is_truthy()).map_err(py_failure)
                    }
                })
            }
            Stage::FlatMap(f) => {
                let f = f.clone_ref(py);
                let locals = locals.clone();
                batch.flat_map(move |pie: Pie, sample: Sample<PyVal>| {
                    let f = Python::attach(|py| f.clone_ref(py));
                    let locals = locals.clone();
                    async move {
                        let got = call_stage(locals, f, pie, sample)
                            .await
                            .map_err(py_failure)?;
                        Python::attach(|py| -> PyResult<Vec<PyVal>> {
                            let mut out = Vec::new();
                            for piece in got.bind(py).try_iter()? {
                                out.push(PyVal(piece?.unbind()));
                            }
                            Ok(out)
                        })
                        .map_err(py_failure)
                    }
                })
            }
            Stage::Dedup(d) => {
                let d = d.clone_ref(py);
                batch.filter(move |_pie: Pie, sample: Arc<Sample<PyVal>>| {
                    let d = Python::attach(|py| d.clone_ref(py));
                    async move {
                        let data = sample.data.clone().0;
                        Python::attach(|py| -> PyResult<bool> {
                            d.call_method1(py, "add", (data,))
                                .and_then(|v| v.is_truthy(py))
                        })
                        .map_err(py_failure)
                    }
                })
            }
        };
    }
    Ok(batch)
}

/// `map` 闭包：Python 回调 → 核心库的 `async` 闭包。
fn map_adapter(
    py: Python<'_>,
    f: Py<PyAny>,
    locals: pyo3_async_runtimes::TaskLocals,
) -> impl Fn(
    Pie,
    Sample<PyVal>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<PyVal, pie::Error>> + Send>>
+ Send
+ Sync
+ 'static {
    let f = f.clone_ref(py);
    move |pie: Pie, sample: Sample<PyVal>| {
        let f = Python::attach(|py| f.clone_ref(py));
        let locals = locals.clone();
        Box::pin(async move {
            call_stage(locals, f, pie, sample)
                .await
                .map(PyVal)
                .map_err(py_failure)
        })
    }
}

/// 调一次 Python 回调（`f(child, sample)`）：同步函数与协程都支持，返回值原样带回。
async fn call_stage(
    locals: pyo3_async_runtimes::TaskLocals,
    f: Py<PyAny>,
    pie: Pie,
    sample: Sample<PyVal>,
) -> PyResult<Py<PyAny>> {
    pyo3_async_runtimes::tokio::scope(locals, async move {
        let got = Python::attach(|py| -> PyResult<Py<PyAny>> {
            let child = Py::new(py, crate::batch::PyPie::wrap(pie))?;
            let s = Py::new(py, PySample::from_sample(py, &sample)?)?;
            f.call1(py, (child, s))
        })?;
        let is_awaitable = Python::attach(|py| got.bind(py).hasattr("__await__"))?;
        if !is_awaitable {
            return Ok(got);
        }
        Python::attach(|py| pyo3_async_runtimes::tokio::into_future(got.into_bound(py)))?.await
    })
    .await
}

/// `PyErr` → 核心库错误（消息里保留 Python 的异常文本，`Stats.failures` 看得到）。
fn py_failure(e: PyErr) -> pie::Error {
    pie::Error::Args(format!(
        "Python 回调失败：{}",
        Python::attach(|_| e.to_string())
    ))
}

fn locals_of(py: Python<'_>) -> PyResult<pyo3_async_runtimes::TaskLocals> {
    Ok(pyo3_async_runtimes::TaskLocals::with_running_loop(py)?.copy_context(py)?)
}

/// `"keep"` / `"fail_fast"` → 核心库的 `ErrorPolicy`。
///
/// 旧取值 `"skip"` / `"fail"`（曾经叫 `bad_line=`）也认 —— 它们是**同一条轴**：
/// 源里读不出来的记录、阶段里失败的样本，都是“遇到坏的怎么办”。
fn parse_error_policy(policy: &str) -> PyResult<ErrorPolicy> {
    match policy.to_ascii_lowercase().as_str() {
        "keep" | "skip" => Ok(ErrorPolicy::Keep),
        "fail_fast" | "fail" => Ok(ErrorPolicy::FailFast),
        other => Err(pie_error(format!(
            "未知的失败策略 {other:?}（keep / fail_fast；旧名 skip / fail 仍认）"
        ))),
    }
}

#[pymethods]
impl PyBatch {
    /// `Batch(source, pie=None, id=None, on_error="keep")`。
    ///
    /// `source`：`list`（每条一个 Python 对象）或 jsonl **路径**；
    /// `id`：用哪个字段当 `Sample.id`（不给 → `#i` / 行哈希）；
    /// `on_error`：源里读不出来的记录 / 阶段里失败的样本怎么办 —— `"keep"`（默认，跳过继续）/ `"fail_fast"`
    /// （第一条就停）。旧名 `bad_line=` 与旧取值 `"skip"` / `"fail"` 仍认。
    #[new]
    #[pyo3(signature = (source, pie=None, id=None, on_error="keep", bad_line=None))]
    fn new(
        source: &Bound<'_, PyAny>,
        pie: Option<PyRef<'_, crate::batch::PyPie>>,
        id: Option<&str>,
        on_error: &str,
        bad_line: Option<&str>,
    ) -> PyResult<Self> {
        let root = match pie {
            Some(p) => p.inner.clone(),
            None => crate::batch::PyPie::new_public(None)?.inner,
        };
        let policy = parse_error_policy(bad_line.unwrap_or(on_error))?;
        let source = if let Ok(path) = source.extract::<String>() {
            let p = std::path::PathBuf::from(&path);
            PySource::Path {
                total: count_lines(&p),
                path: p,
                id_field: id.map(str::to_string),
                on_error: policy,
            }
        } else {
            let mut rows = Vec::new();
            for (n, value) in source.try_iter()?.enumerate() {
                let value = value?;
                let key = match id {
                    Some(field) => value
                        .get_item(field)
                        .ok()
                        .and_then(|v| v.extract::<String>().ok())
                        .ok_or_else(|| {
                            pie_error(format!("这条没有字符串字段 {field:?}（`id=` 指定用它的）"))
                        })?,
                    None => format!("#{n}"),
                };
                rows.push((key, PyVal(value.unbind()), pie::Meta::default()));
            }
            PySource::Rows(rows)
        };
        Ok(Self {
            state: Arc::new(StdMutex::new(State::Ready(Box::new(Builder {
                pie: root,
                source,
                stages: Vec::new(),
                concurrency: 4,
                // 源层面与阶段层面**同一套策略词**（`keep` = 跳过继续 / `fail_fast` = 第一条就停）
                on_error: policy,
                progress: None,
                take: None,
                skip: 0,
                resume: None,
                sessions: false,
                inherit: false,
                brief: None,
                tools: None,
                max_steps: None,
            })))),
        })
    }

    // ---- 旋钮（就地改自己，返回同一个对象） ----

    /// 同时在飞几条（默认 4）。
    fn concurrency(slf: PyRef<'_, Self>, n: usize) -> PyResult<Py<Self>> {
        Self::edit_state(&slf.state, |b| {
            b.concurrency = n.max(1);
            Ok(())
        })?;
        Ok(slf.into())
    }

    /// `"keep"`（默认）/ `"fail_fast"`。
    fn on_error(slf: PyRef<'_, Self>, policy: &str) -> PyResult<Py<Self>> {
        let p = parse_error_policy(policy)?;
        Self::edit_state(&slf.state, |b| {
            b.on_error = p;
            Ok(())
        })?;
        Ok(slf.into())
    }

    /// 进度 sink：`pie.ProgressBar.basic()` / `off()` / 任意 `callable(state)`。
    fn progress(slf: PyRef<'_, Self>, sink: Py<PyAny>) -> PyResult<Py<Self>> {
        Self::edit_state(&slf.state, |b| {
            b.progress = Some(sink);
            Ok(())
        })?;
        Ok(slf.into())
    }

    /// 只取前 n 条。
    fn take(slf: PyRef<'_, Self>, n: usize) -> PyResult<Py<Self>> {
        Self::edit_state(&slf.state, |b| {
            b.take = Some(n);
            Ok(())
        })?;
        Ok(slf.into())
    }

    /// 跳过前 n 条。
    fn skip(slf: PyRef<'_, Self>, n: usize) -> PyResult<Py<Self>> {
        Self::edit_state(&slf.state, |b| {
            b.skip = n;
            Ok(())
        })?;
        Ok(slf.into())
    }

    /// 断点续跑：跳过这份 jsonl 里写过的 id（与 `write_jsonl(同一个 path)` 搭配 = 追加）。
    fn resume(slf: PyRef<'_, Self>, path: &str) -> PyResult<Py<Self>> {
        Self::edit_state(&slf.state, |b| {
            b.resume = Some(std::path::PathBuf::from(path));
            Ok(())
        })?;
        Ok(slf.into())
    }

    /// 每条一条**受管子会话**（落 `<父>/children/<id>/`；懒建：不 chat 就不建）。
    fn sessions(slf: PyRef<'_, Self>) -> PyResult<Py<Self>> {
        Self::edit_state(&slf.state, |b| {
            b.sessions = true;
            Ok(())
        })?;
        Ok(slf.into())
    }

    /// 复制父会话历史给每条 item（开批时快照一次）。
    fn inherit(slf: PyRef<'_, Self>) -> PyResult<Py<Self>> {
        Self::edit_state(&slf.state, |b| {
            b.inherit = true;
            Ok(())
        })?;
        Ok(slf.into())
    }

    /// 经验包：拼进每条 item 的 system prompt。
    fn brief(slf: PyRef<'_, Self>, text: &str) -> PyResult<Py<Self>> {
        Self::edit_state(&slf.state, |b| {
            b.brief = Some(text.to_string());
            Ok(())
        })?;
        Ok(slf.into())
    }

    /// 每条 item 的步数上限。
    fn max_steps(slf: PyRef<'_, Self>, n: usize) -> PyResult<Py<Self>> {
        Self::edit_state(&slf.state, |b| {
            b.max_steps = Some(n);
            Ok(())
        })?;
        Ok(slf.into())
    }

    /// 这条批里每条 item 用的工具集：`"read,ls"` 或 `pie.Registry`。
    fn tools(slf: PyRef<'_, Self>, tools: &Bound<'_, PyAny>) -> PyResult<Py<Self>> {
        let reg = {
            let state = slf.state.lock().unwrap_or_else(|e| e.into_inner());
            let State::Ready(b) = &*state else {
                return Err(pie_error(
                    "这条批已经开跑了：阶段/旋钮不能再改（流是单次消费的）",
                ));
            };
            if let Ok(spec) = tools.extract::<String>() {
                Ok(pie::IntoTools::into_tools(
                    spec.as_str(),
                    b.pie.config().tool_defaults(),
                ))
            } else if let Ok(reg) = tools.cast::<crate::PyRegistry>() {
                Ok(reg.borrow().inner.clone())
            } else {
                Err(pyo3::exceptions::PyTypeError::new_err(
                    "tools() 收字符串（--tools 说明）或 pie.Registry",
                ))
            }
        }?;
        Self::edit_state(&slf.state, |b| {
            b.tools = Some(reg);
            Ok(())
        })?;
        Ok(slf.into())
    }

    // ---- 阶段 ----

    /// 一条进一条出：`fn(p, sample)`（同步函数或协程）。
    fn map(slf: PyRef<'_, Self>, f: Py<PyAny>) -> PyResult<Py<Self>> {
        stage(
            slf,
            Stage::Map {
                f,
                n: None,
                ordered: true,
            },
        )
    }

    /// 这个阶段**串行**（= Rust `Batch::sequential`）。
    fn sequential(slf: PyRef<'_, Self>, f: Py<PyAny>) -> PyResult<Py<Self>> {
        stage(
            slf,
            Stage::Map {
                f,
                n: Some(1),
                ordered: true,
            },
        )
    }

    /// 这个阶段用 n 并发（= Rust `Batch::concurrent`）。
    fn concurrent(slf: PyRef<'_, Self>, n: usize, f: Py<PyAny>) -> PyResult<Py<Self>> {
        stage(
            slf,
            Stage::Map {
                f,
                n: Some(n.max(1)),
                ordered: true,
            },
        )
    }

    /// 这个阶段**不保序**（= Rust `Batch::unordered`）：完成即产出。
    fn unordered(slf: PyRef<'_, Self>, f: Py<PyAny>) -> PyResult<Py<Self>> {
        stage(
            slf,
            Stage::Map {
                f,
                n: None,
                ordered: false,
            },
        )
    }

    /// 留符合条件的（回调返真值）。
    fn filter(slf: PyRef<'_, Self>, f: Py<PyAny>) -> PyResult<Py<Self>> {
        stage(slf, Stage::Filter(f))
    }

    /// 一条进多条出（回调返可迭代对象；`id`/`meta` 沿用输入）。
    fn flat_map(slf: PyRef<'_, Self>, f: Py<PyAny>) -> PyResult<Py<Self>> {
        stage(slf, Stage::FlatMap(f))
    }

    /// 去重（`pie.ExactDeduper` / `SimhashDeduper` / `MinhashDeduper`，或任何有 `add(v) -> bool` 的对象）。
    fn dedup(slf: PyRef<'_, Self>, deduper: Py<PyAny>) -> PyResult<Py<Self>> {
        stage(slf, Stage::Dedup(deduper))
    }

    // ---- 终端 ----

    /// 收走整批（失败的样本不进来；条数/用量看 `run()` 的 `Stats`）。
    ///
    /// 不在事件循环里调用时（例如 `asyncio.run(batch.collect())` 这段参数表达式）返回一个
    /// **协程**：真正的实现在 `_collect`，进 loop 之后再跑（Python 回调要靠 loop 驱动）。
    fn collect(slf: PyRef<'_, Self>, py: Python<'_>) -> PyResult<Py<PyAny>> {
        dispatch(slf, py, "collect")
    }

    /// 严格/宽松按 `on_error` 决定的收集（= Rust `Batch::collect_samples`）：`fail_fast` 会抛。
    fn collect_samples(slf: PyRef<'_, Self>, py: Python<'_>) -> PyResult<Py<PyAny>> {
        dispatch(slf, py, "collect_samples")
    }

    /// 跑完只要汇总。
    fn run(slf: PyRef<'_, Self>, py: Python<'_>) -> PyResult<Py<PyAny>> {
        dispatch(slf, py, "run")
    }

    /// 逐条消费（回调只收 `Sample`）：`fn(sample)`（同步 / 协程都行）。
    fn for_each(slf: PyRef<'_, Self>, py: Python<'_>, f: Py<PyAny>) -> PyResult<Py<PyAny>> {
        match locals_of(py) {
            Ok(_) => call_inner_method(slf, py, "_for_each", &pyo3::types::PyTuple::new(py, [f])?),
            Err(_) => defer(slf, py, "for_each", Some(f)),
        }
    }

    /// 逐条写 jsonl（`{"id": …, "data": …}`，每行 flush）。
    fn write_jsonl(slf: PyRef<'_, Self>, py: Python<'_>, path: &str) -> PyResult<Py<PyAny>> {
        match locals_of(py) {
            Ok(_) => call_inner_method(
                slf,
                py,
                "_write_jsonl",
                &pyo3::types::PyTuple::new(py, [path.to_string()])?,
            ),
            Err(_) => defer(
                slf,
                py,
                "write_jsonl",
                Some(path.into_pyobject(py)?.into_any().unbind()),
            ),
        }
    }

    /// 逐条取：`await batch.next()` → `Sample`，取完 → `None`（`async for` 的底座）。
    fn next(slf: PyRef<'_, Self>, py: Python<'_>) -> PyResult<Py<PyAny>> {
        match locals_of(py) {
            Ok(_) => call_inner_method(slf, py, "_next", &pyo3::types::PyTuple::empty(py)),
            Err(_) => defer(slf, py, "next", None),
        }
    }

    /// 收走整批（失败的样本不进来；条数/用量看 `run()` 的 `Stats`）。
    fn _collect(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let batch = self.take_batch(py)?;
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            // `collect_samples()`：`keep` 剔掉失败行、`fail_fast` 抬成 Err（与 Rust 同口径）
            let rows = batch
                .collect_samples()
                .await
                .map_err(|e| Python::attach(|_| pie_error(e)))?;
            Python::attach(|py| -> PyResult<Py<PyAny>> {
                let list = PyList::empty(py);
                for out in rows {
                    list.append(Py::new(py, PySample::from_sample(py, &out)?)?)?;
                }
                Ok(list.into_any().unbind())
            })
        })
        .map(|obj| obj.unbind())
    }

    /// 严格/宽松按 `on_error` 决定的收集（= Rust `Batch::collect_samples`）：`fail_fast` 会抛。
    fn _collect_samples(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let batch = self.take_batch(py)?;
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let rows = batch
                .collect_samples()
                .await
                .map_err(|e| Python::attach(|_| pie_error(e)))?;
            Python::attach(|py| -> PyResult<Py<PyAny>> {
                let list = PyList::empty(py);
                for out in rows {
                    list.append(Py::new(py, PySample::from_sample(py, &out)?)?)?;
                }
                Ok(list.into_any().unbind())
            })
        })
        .map(|obj| obj.unbind())
    }

    /// 跑完只要汇总（= `for_each` 的空回调）。
    fn _run(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let batch = self.take_batch(py)?;
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let stats = batch
                .run()
                .await
                .map_err(|e| Python::attach(|_| pie_error(e)))?;
            Python::attach(|py| Py::new(py, PyStats { inner: stats }))
        })
        .map(|obj| obj.unbind())
    }

    /// 逐条消费（回调只收 `Sample`）：`fn(sample)`（同步 / 协程都行）。
    fn _for_each(&self, py: Python<'_>, f: Py<PyAny>) -> PyResult<Py<PyAny>> {
        let batch = self.take_batch(py)?;
        let locals = locals_of(py)?;
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let stats = batch
                .for_each(move |sample| {
                    let f = Python::attach(|py| f.clone_ref(py));
                    let locals = locals.clone();
                    async move {
                        pyo3_async_runtimes::tokio::scope(locals, async move {
                            let got = Python::attach(|py| -> PyResult<Py<PyAny>> {
                                let s = Py::new(py, PySample::from_sample(py, &sample)?)?;
                                f.call1(py, (s,))
                            })?;
                            let is_awaitable =
                                Python::attach(|py| got.bind(py).hasattr("__await__"))?;
                            if is_awaitable {
                                Python::attach(|py| {
                                    pyo3_async_runtimes::tokio::into_future(got.into_bound(py))
                                })?
                                .await?;
                            }
                            Ok(())
                        })
                        .await
                        .map_err(py_failure)
                    }
                })
                .await
                .map_err(|e| Python::attach(|_| pie_error(e)))?;
            Python::attach(|py| Py::new(py, PyStats { inner: stats }))
        })
        .map(|obj| obj.unbind())
    }

    /// 逐条写 jsonl（`{"id": …, "data": …}`，每行 flush —— Ctrl-C 不丢已完成的）。
    ///
    /// 与 `resume(同一个 path)` 连用是**追加**（否则覆盖）。
    fn _write_jsonl(&self, py: Python<'_>, path: &str) -> PyResult<Py<PyAny>> {
        let append = {
            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            match &*guard {
                State::Ready(b) => b
                    .resume
                    .as_deref()
                    .is_some_and(|p| p == std::path::Path::new(path)),
                _ => false,
            }
        };
        let batch = self.take_batch(py)?;
        let path = std::path::PathBuf::from(path);
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let file = std::sync::Arc::new(StdMutex::new(
                std::fs::OpenOptions::new()
                    .create(true)
                    .write(true)
                    .append(append)
                    .truncate(!append)
                    .open(&path)
                    .map_err(|e| Python::attach(|_| pie_error(e.to_string())))?,
            ));
            let stats = batch
                .for_each(move |sample| {
                    let file = file.clone();
                    async move {
                        let line = Python::attach(|py| -> PyResult<String> {
                            let d = PyDict::new(py);
                            d.set_item("id", sample.id.clone())?;
                            d.set_item("data", sample.data.get(py))?;
                            py.import("json")?
                                .call_method1("dumps", (d,))?
                                .extract::<String>()
                        })
                        .map_err(py_failure)?;
                        let mut fh = file.lock().unwrap_or_else(|e| e.into_inner());
                        use std::io::Write;
                        writeln!(fh, "{line}")
                            .and_then(|_| fh.flush())
                            .map_err(|e| pie::Error::Io(std::io::Error::other(e.to_string())))
                    }
                })
                .await
                .map_err(|e| Python::attach(|_| pie_error(e)))?;
            Python::attach(|py| Py::new(py, PyStats { inner: stats }))
        })
        .map(|obj| obj.unbind())
    }

    /// 逐条取：`await batch.next()` → `Sample`，取完 → `None`（`async for` 的底座）。
    fn _next(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        // 先把“要不要现在开跑”决定好，再把状态借出去（`await` 期间不持锁）
        let mut batch = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            match std::mem::replace(&mut *guard, State::Done) {
                State::Streaming(Some(b)) => b,
                State::Ready(b) => build(py, *b)?,
                State::Streaming(None) | State::Done => {
                    return pyo3_async_runtimes::tokio::future_into_py(py, async move {
                        Ok(Python::attach(|py| py.None()))
                    })
                    .map(|obj| obj.unbind());
                }
            }
        };
        let state = Arc::clone(&self.state);
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let got = batch.next().await;
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            *guard = State::Streaming(Some(batch));
            match got {
                None => {
                    *guard = State::Done;
                    Ok(Python::attach(|py| py.None()))
                }
                Some(Ok(sample)) => Python::attach(|py| {
                    Py::new(py, PySample::from_sample(py, &sample)?).map(|obj| obj.into_any())
                }),
                Some(Err(failure)) => Err(Python::attach(|_| {
                    pie_error(format!("这条失败了：{}", failure.error))
                })),
            }
        })
        .map(|obj| obj.unbind())
    }

    fn __aiter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    /// `async for sample in batch:` 的底座：`await batch.next()`，`None` → `StopAsyncIteration`。
    fn __anext__(slf: PyRef<'_, Self>, py: Python<'_>) -> PyResult<Py<PyAny>> {
        static HELPER: std::sync::OnceLock<Py<PyAny>> = std::sync::OnceLock::new();
        let helper = match HELPER.get() {
            Some(h) => h.clone_ref(py),
            None => {
                let h = py.import("pie._batch")?.getattr("_anext_helper")?.unbind();
                let _ = HELPER.set(h.clone_ref(py));
                h
            }
        };
        let this: Py<PyBatch> = slf.into();
        helper.call1(py, (this,))
    }

    fn __repr__(&self) -> String {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match &*guard {
            State::Ready(_) => "<pie.Batch ready>".to_string(),
            State::Streaming(_) => "<pie.Batch running>".to_string(),
            State::Done => "<pie.Batch done>".to_string(),
        }
    }
}

/// 在 loop 里就直接调 `_<name>`，否则交给 `pie._batch._defer`（进 loop 之后再调）。
fn dispatch(slf: PyRef<'_, PyBatch>, py: Python<'_>, name: &str) -> PyResult<Py<PyAny>> {
    match locals_of(py) {
        Ok(_) => call_inner_method(
            slf,
            py,
            &format!("_{name}"),
            &pyo3::types::PyTuple::empty(py),
        ),
        Err(_) => defer(slf, py, name, None),
    }
}

/// 调 `slf._<name>(*args)`（等价于 Python 里的 `getattr(self, "_" + name)(...)`）。
fn call_inner_method(
    slf: PyRef<'_, PyBatch>,
    py: Python<'_>,
    name: &str,
    args: &Bound<'_, pyo3::types::PyTuple>,
) -> PyResult<Py<PyAny>> {
    let this: Py<PyBatch> = slf.into();
    this.call_method1(py, name, args.clone())
}

/// 返回一个协程：`await getattr(batch, "_" + name)(*extra)` —— 由壳里的 `_defer` 实现。
///
/// （`_defer` 本身是 `async def`，所以它返回的对象就是可 await 的协程，不用再包一层。）
fn defer(
    slf: PyRef<'_, PyBatch>,
    py: Python<'_>,
    name: &str,
    extra: Option<Py<PyAny>>,
) -> PyResult<Py<PyAny>> {
    let helper = py.import("pie._batch")?.getattr("_defer")?;
    let this: Py<PyBatch> = slf.into();
    helper
        .call1((this, name.to_string(), extra))
        .map(|obj| obj.unbind())
}

fn stage(slf: PyRef<'_, PyBatch>, st: Stage) -> PyResult<Py<PyBatch>> {
    PyBatch::edit_state(&slf.state, |b| {
        b.stages.push(st);
        Ok(())
    })?;
    Ok(slf.into())
}

pub fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PyBatch>()?;
    m.add_class::<PyStats>()?;
    Ok(())
}
