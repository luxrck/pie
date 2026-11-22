//! 扇出：**薄封装核心库的 [`pie::Spawn`]**，一行编排逻辑都不在这里写。
//!
//! 为什么不自己在 Python 里写一套 `asyncio` 编排（2026-11-22 定）：那会立刻长出**第二套语义**
//! ——子会话的目录 key、`ChildOutcome` 的字段、失败策略、上下文继承、预算，两边各一份，改一处忘一处
//! （实测踩过：Python 那套用 `p.fork()` 的毫秒 key → 同毫秒派生的兄弟撞同一个 `children/` 目录；
//! Rust 的 `fork_owned(inherit, &item.id)` 天然唯一）。
//!
//! 于是这里只做三件事：
//!   1. Python 的 `list` → 一个 [`Source<Value>`]（`Item.id` 取 `id=` 指定的字段，否则 `#i`）；
//!   2. `Spawn` builder 的每个方法一对一转发（`prompt` / `each` / `inherit` / `concurrency` /
//!      `on_error` / `tools` / `budget`），`collect()` 交回 `Vec<ChildOutcome>`；
//!   3. `each` 的 Python 回调 ← 核心库的 `Fn(Pie, Item) -> Future<Result<String>>`：
//!      用 `into_future` 把 Python 协程变成 Rust future（**要带 `TaskLocals`**，否则 tokio 线程上
//!      `get_running_loop()` 会失败——见 `pyo3_async_runtimes` 文档「在 Rust runtime 上调用 Python」）。

use std::sync::Mutex;

use pyo3::prelude::*;
use pyo3::types::PyDict;
use serde_json::Value;

use pie::{
    Budget, ChildOutcome, ErrorPolicy, Inherit, Item, ItemStream, Meta, Pie, Progress, ProgressBar,
    Source, Spawn, Step,
};
use pie::tools::Registry;

use crate::batch::PyPie;
use crate::{json_to_py, pie_error, py_to_json};

// ---------------------------------------------------------------- Item 源

/// Python 传进来的 `list`（每条是一个 JSON 值）：转成核心库的源。
///
/// `Item.id` 的口径与核心库一致：给了 `id="字段"` 就取那个字段，否则用序号 `#0` / `#1`…
struct PyItems {
    rows: Vec<Value>,
    id_field: Option<String>,
}

impl Source<Value> for PyItems {
    fn into_stream(self) -> ItemStream<Value> {
        let PyItems { rows, id_field } = self;
        let items: Vec<Step<Value>> = rows
            .into_iter()
            .enumerate()
            .map(|(n, data)| {
                let id = id_field
                    .as_deref()
                    .and_then(|field| data.get(field))
                    .and_then(|v| match v {
                        Value::Null => None,
                        Value::String(s) => Some(s.clone()),
                        other => Some(other.to_string()),
                    })
                    .unwrap_or_else(|| format!("#{n}"));
                Ok(Item {
                    id,
                    data,
                    meta: Meta::default(),
                })
            })
            .collect();
        Box::pin(futures_util::stream::iter(items))
    }

    fn total(&self) -> Option<u64> {
        Some(self.rows.len() as u64)
    }
}

// ---------------------------------------------------------------- ChildOutcome

/// 一条子任务跑完的产物（核心库 [`pie::ChildOutcome`] 的只读视图）。
///
/// 字段与 Rust **一一对应**（`usage` / `brief` 以前在 Python 那套里没有 —— 那是自己算的，
/// 所以 `_prov` 里的经验包版本只能拿 FNV 手搓；现在直接用核心库给的）。
#[pyclass(name = "ChildOutcome", module = "pie", skip_from_py_object)]
#[derive(Clone)]
pub struct PyChildOutcome {
    #[pyo3(get)]
    key: String,
    #[pyo3(get)]
    text: String,
    /// 子会话目录（父会话没 id 时是 `None`）。
    #[pyo3(get)]
    session_dir: Option<String>,
    #[pyo3(get)]
    steps: usize,
    /// 经验包版本（`Inherit::Brief` 才有，= `brief/<sha8>.md` 的文件名）。
    #[pyo3(get)]
    brief: Option<String>,
    inner: ChildOutcome,
}

impl PyChildOutcome {
    fn wrap(out: ChildOutcome) -> Self {
        Self {
            key: out.key.clone(),
            text: out.text.clone(),
            session_dir: out
                .session_dir
                .as_ref()
                .map(|d| d.display().to_string()),
            steps: out.steps,
            brief: out.brief.clone(),
            inner: out,
        }
    }
}

#[pymethods]
impl PyChildOutcome {
    /// 这条子任务的用量（`{calls, prompt_tokens, completion_tokens, total_tokens}`）。
    fn usage(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let u = &self.inner.usage;
        let d = PyDict::new(py);
        d.set_item("calls", u.calls)?;
        d.set_item("prompt_tokens", u.prompt_tokens)?;
        d.set_item("completion_tokens", u.completion_tokens)?;
        d.set_item("total_tokens", u.total_tokens)?;
        Ok(d.into_any().unbind())
    }

    fn as_dict(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let d = PyDict::new(py);
        d.set_item("key", self.key.clone())?;
        d.set_item("text", self.text.clone())?;
        d.set_item("session_dir", self.session_dir.clone())?;
        d.set_item("steps", self.steps)?;
        d.set_item("brief", self.brief.clone())?;
        d.set_item("usage", self.usage(py)?)?;
        Ok(d.into_any().unbind())
    }

    fn __repr__(&self) -> String {
        format!(
            "<pie.ChildOutcome {} steps={} dir={:?}>",
            self.key, self.steps, self.session_dir
        )
    }
}

// ---------------------------------------------------------------- Spawn

/// 每条子任务干什么（= 核心库的 `Spec`）。
enum Spec {
    Template(String),
    Each(Py<PyAny>),
}

impl Spec {
    fn dup(&self, py: Python<'_>) -> Self {
        match self {
            Spec::Template(t) => Spec::Template(t.clone()),
            Spec::Each(f) => Spec::Each(f.clone_ref(py)),
        }
    }
}

/// 上下文策略（= 核心库的 `Inherit`，但把 `Brief` 的正文存成 `String` 以便跨 await）。
enum Kind {
    None,
    Brief(String),
    Forked,
}

/// 扇出一批子任务：`p.spawn(items)` → 链 → `await .collect()`。
///
/// 与 Rust 的 [`pie::Spawn`] **一一对应**（方法名、默认值、语义都一样），
/// 只多两处绑定层的东西：`items` 是 Python 的 `list`、`each` 收 Python 协程。
///
/// ```python
/// rows = await (
///     p.spawn(scenes, id="id")
///      .prompt("为场景 {id} 合成 3 条 task")
///      .inherit("brief", brief)
///      .concurrency(8)
///      .collect()
/// )
/// ```
#[pyclass(name = "Spawn", module = "pie", skip_from_py_object)]
pub struct PySpawn {
    pie: Pie,
    rows: Vec<Value>,
    id_field: Option<String>,
    spec: Option<Spec>,
    inherit: Kind,
    concurrency: usize,
    on_error: ErrorPolicy,
    tools: Option<Registry>,
    budget: Budget,
    progress: Option<std::sync::Arc<dyn Progress>>,
}

impl PySpawn {
    pub(crate) fn new(pie: Pie, rows: Vec<Value>, id_field: Option<String>) -> Self {
        Self {
            pie,
            rows,
            id_field,
            spec: None,
            inherit: Kind::None,
            concurrency: 8, // 核心库 `DEFAULT_CONCURRENCY`
            on_error: ErrorPolicy::Keep,
            tools: None,
            budget: Budget::default(),
            progress: None,
        }
    }

    /// 复制一份（`Spawn` 的建造者在 Rust 里是消费型；Python 侧按 `Pie` 的老规矩返回新对象）。
    fn copy(&self, py: Python<'_>) -> Self {
        Self {
            pie: self.pie.clone(),
            rows: self.rows.clone(),
            id_field: self.id_field.clone(),
            spec: self.spec.as_ref().map(|s| s.dup(py)),
            inherit: match &self.inherit {
                Kind::None => Kind::None,
                Kind::Forked => Kind::Forked,
                Kind::Brief(t) => Kind::Brief(t.clone()),
            },
            concurrency: self.concurrency,
            on_error: self.on_error,
            tools: self.tools.clone(),
            budget: Budget {
                children: self.budget.children,
                steps_per_child: self.budget.steps_per_child,
            },
            progress: self.progress.clone(),
        }
    }
}

#[pymethods]
impl PySpawn {
    /// 每条子任务发同一句话（模板里只支持 `{id}`；要按数据拼就换 `each(..)`）。
    fn prompt(slf: PyRef<'_, Self>, template: String) -> PyResult<Py<PySpawn>> {
        let py = slf.py();
        let mut next = slf.copy(py);
        next.spec = Some(Spec::Template(template));
        Ok(Py::new(py, next)?)
    }

    /// 每条子任务跑一段**任意代码**：`async def f(child, item) -> str`。
    ///
    /// `child` 是一条**独立会话**的 `pie.Pie`；`item` 是 `{"id", "data", "meta"}`。
    /// 返回的字符串进 `ChildOutcome.text`，子会话落在 `children/<key>/`。
    fn each(slf: PyRef<'_, Self>, f: Py<PyAny>) -> PyResult<Py<PySpawn>> {
        let py = slf.py();
        let mut next = slf.copy(py);
        next.spec = Some(Spec::Each(f));
        Ok(Py::new(py, next)?)
    }

    /// 上下文策略：`mode=None|"none"` / `"brief"`（配 `brief=…`）/ `"forked"`。
    #[pyo3(signature = (mode=None, brief=None))]
    fn inherit(slf: PyRef<'_, Self>, mode: Option<&str>, brief: Option<String>) -> PyResult<Py<PySpawn>> {
        let py = slf.py();
        let mut next = slf.copy(py);
        next.inherit = match mode.unwrap_or("none") {
            "none" => Kind::None,
            "forked" => Kind::Forked,
            "brief" => Kind::Brief(brief.ok_or_else(|| {
                pie_error("inherit(\"brief\") 需要 brief=…（`await p.brief(..)` 的产物）")
            })?),
            other => {
                return Err(pie_error(format!(
                    "未知的继承模式 {other:?}（none / brief / forked）"
                )));
            }
        };
        Ok(Py::new(py, next)?)
    }

    /// 同时跑几条（核心库默认 8）。
    fn concurrency(slf: PyRef<'_, Self>, n: usize) -> PyResult<Py<PySpawn>> {
        let py = slf.py();
        let mut next = slf.copy(py);
        next.concurrency = n.max(1);
        Ok(Py::new(py, next)?)
    }

    /// 单条失败怎么办：`"keep"`（默认，记进统计继续）/ `"fail_fast"`（第一条失败就抛）。
    ///
    /// 只有这两档 —— 与核心库 `ErrorPolicy` 一致（**没有** `"skip"` 这个近义名）。
    fn on_error(slf: PyRef<'_, Self>, policy: &str) -> PyResult<Py<PySpawn>> {
        let py = slf.py();
        let mut next = slf.copy(py);
        next.on_error = match policy {
            "keep" => ErrorPolicy::Keep,
            "fail_fast" => ErrorPolicy::FailFast,
            other => {
                return Err(pie_error(format!(
                    "未知的失败策略 {other:?}（keep / fail_fast）"
                )));
            }
        };
        Ok(Py::new(py, next)?)
    }

    /// 子任务的工具集（只影响这一批）：`"read,ls"` 或一张 `Registry`。
    fn tools(slf: PyRef<'_, Self>, tools: &Bound<'_, PyAny>) -> PyResult<Py<PySpawn>> {
        let py = slf.py();
        let mut next = slf.copy(py);
        let root = &next.pie;
        next.tools = Some(if let Ok(spec) = tools.extract::<String>() {
            pie::IntoTools::into_tools(
                spec,
                root.config().tool_defaults(),
            )
        } else if let Ok(reg) = tools.cast::<crate::PyRegistry>() {
            reg.borrow().inner.clone()
        } else {
            return Err(pyo3::exceptions::PyTypeError::new_err(
                "tools() 收字符串（--tools 说明）或 pie.Registry",
            ));
        });
        Ok(Py::new(py, next)?)
    }

    /// 硬上限：子任务数 / 每条几步（= 核心库 `Budget`）。
    #[pyo3(signature = (children=None, steps_per_child=None))]
    fn budget(
        slf: PyRef<'_, Self>,
        children: Option<usize>,
        steps_per_child: Option<usize>,
    ) -> PyResult<Py<PySpawn>> {
        let py = slf.py();
        let mut next = slf.copy(py);
        next.budget = Budget {
            children,
            steps_per_child,
        };
        Ok(Py::new(py, next)?)
    }

    /// 进度条（= Rust 的 `Spawn::progress` + 内建 `ProgressBar::basic`）：
    /// `True` = stderr 上一行刷新（非 tty 自动关），`False` = 不画。
    fn progress(slf: PyRef<'_, Self>, on: bool) -> PyResult<Py<PySpawn>> {
        let py = slf.py();
        let mut next = slf.copy(py);
        next.progress = if on {
            Some(std::sync::Arc::new(ProgressBar::basic()))
        } else {
            None
        };
        Ok(Py::new(py, next)?)
    }

    /// 真跑（= Rust 的 `Spawn::collect`）。
    fn collect(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let owned = self.copy(py);
        // `each` 的 Python 协程要靠这个 loop 才能被驱动（tokio 线程上 `get_running_loop()` 会失败）
        let locals = pyo3_async_runtimes::TaskLocals::with_running_loop(py)?.copy_context(py)?;
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let PySpawn {
                pie,
                rows,
                id_field,
                spec,
                inherit,
                concurrency,
                on_error,
                tools,
                budget,
                progress,
            } = owned;
            let src = PyItems { rows, id_field };
            let mut spawn: Spawn<'_, Value, PyItems> = pie
                .spawn::<Value, PyItems>(src)
                .concurrency(concurrency)
                .on_error(on_error)
                .budget(budget);
            if let Some(reg) = tools {
                spawn = spawn.tools(reg);
            }
            if let Some(sink) = progress {
                spawn = spawn.progress(sink);
            }
            let spec = spec.ok_or_else(|| {
                Python::attach(|_| pie_error("spawn: 没说每条跑什么（先 .prompt(..) 或 .each(..)）"))
            })?;
            match spec {
                Spec::Template(template) => spawn = spawn.prompt(template),
                Spec::Each(f) => {
                    spawn = spawn.each(move |child: Pie, item: Item<Value>| {
                        // 每次调用一份新的 `Py` 句柄（闭包是 `Fn`，会被反复调）
                        let f = Python::attach(|py| f.clone_ref(py));
                        let locals = locals.clone();
                        async move {
                            // Python 协程 → Rust future（带 TaskLocals，才拿得到 asyncio loop）
                            let got = pyo3_async_runtimes::tokio::scope(locals, async move {
                                let awaitable = Python::attach(|py| -> PyResult<Py<PyAny>> {
                                    let child = Py::new(py, PyPie::wrap(child))?;
                                    let item = item_as_py(py, &item)?;
                                    f.call1(py, (child, item))
                                })?;
                                let out = Python::attach(|py| {
                                    pyo3_async_runtimes::tokio::into_future(awaitable.into_bound(py))
                                })?
                                .await?;
                                Python::attach(|py| out.bind(py).extract::<String>())
                            })
                            .await;
                            got.map_err(|e| {
                                pie::Error::Args(format!(
                                    "Python 子任务回调失败：{}",
                                    Python::attach(|_| e.to_string())
                                ))
                            })
                        }
                    });
                }
            }
            // `Inherit::Brief` 借一个局部 `Brief`（它要活到 `.collect()` 结束）
            let rows = match &inherit {
                Kind::Brief(text) => {
                    let brief = pie::Brief::new(text.clone());
                    spawn.inherit(Inherit::Brief(&brief)).collect().await
                }
                Kind::Forked => spawn.inherit(Inherit::Forked).collect().await,
                Kind::None => spawn.inherit(Inherit::None).collect().await,
            }
            .map_err(|e| Python::attach(|_| pie_error(e)))?;
            Python::attach(|py| -> PyResult<Py<PyAny>> {
                let list = pyo3::types::PyList::empty(py);
                for out in rows {
                    list.append(Py::new(py, PyChildOutcome::wrap(out))?)?;
                }
                Ok(list.into_any().unbind())
            })
        })
        .map(|obj| obj.unbind())
    }

    fn __await__(slf: PyRef<'_, Self>, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let coro = slf.collect(py)?;
        Ok(coro.bind(py).call_method0("__await__")?.unbind())
    }

    fn __repr__(&self) -> String {
        format!(
            "<pie.Spawn items={} spec={} concurrency={}>",
            self.rows.len(),
            match self.spec {
                Some(Spec::Template(_)) => "prompt",
                Some(Spec::Each(_)) => "each",
                None => "none",
            },
            self.concurrency
        )
    }
}

/// `Item<Value>` → `{"id", "data", "meta"}`（与 Rust 的字段一一对应）。
fn item_as_py(py: Python<'_>, item: &Item<Value>) -> PyResult<Py<PyAny>> {
    let meta = PyDict::new(py);
    meta.set_item("source", item.meta.source.clone())?;
    meta.set_item("line", item.meta.line)?;
    meta.set_item("extra", json_to_py(py, &Value::Object(item.meta.extra.clone()))?)?;
    let d = PyDict::new(py);
    d.set_item("id", item.id.clone())?;
    d.set_item("data", json_to_py(py, &item.data)?)?;
    d.set_item("meta", meta)?;
    Ok(d.into_any().unbind())
}

// ---------------------------------------------------------------- Ledger

/// append-only 的 jsonl 数据集（核心库 [`pie::ledger::Ledger`] 的薄封装）。
///
/// 以前这个类是 Python 里自己写的一份（139 行，与 `src/ledger.rs` 语义对齐但各改各的）；
/// 现在只转发：`upsert` / `upsert_with(prov=)` / `flush` / `all` / `get` / `len` / `in`。
#[pyclass(name = "Ledger", module = "pie")]
pub struct PyLedger {
    inner: Mutex<pie::ledger::Ledger>,
}

#[pymethods]
impl PyLedger {
    /// `pie.Ledger(path, key="id")`（文件不存在 = 空数据集，`flush` 才建）。
    #[new]
    #[pyo3(signature = (path, key="id"))]
    fn new(path: std::path::PathBuf, key: &str) -> PyResult<Self> {
        let ledger = pie::ledger::Ledger::open(&path, key).map_err(pie_error)?;
        Ok(Self {
            inner: Mutex::new(ledger),
        })
    }

    /// 写一条（同主键 = 更新）。返回 `True`（新插入）/ `False`（更新了已有行）。
    ///
    /// 给了 `prov` 就注入 `_prov`（行里已有 `_prov` 不覆盖）。
    #[pyo3(signature = (row, prov=None))]
    fn upsert(&self, row: &Bound<'_, PyAny>, prov: Option<&Bound<'_, PyAny>>) -> PyResult<bool> {
        let value = py_to_json(row)?;
        let prov = match prov {
            Some(p) => Some(py_to_json(p)?),
            None => None,
        };
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let out = match prov {
            Some(prov) => inner.upsert_with(value, prov),
            None => inner.upsert(value),
        }
        .map_err(pie_error)?;
        Ok(matches!(out, pie::ledger::Upsert::Inserted))
    }

    /// 按主键取一条（没有 → `None`）。
    fn get(&self, py: Python<'_>, key: &str) -> PyResult<Py<PyAny>> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match inner.get(key) {
            Some(row) => json_to_py(py, row),
            None => Ok(py.None()),
        }
    }

    /// 全部行（**首次出现顺序**，主键唯一）。
    fn all(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        json_to_py(py, &Value::Array(inner.all().to_vec()))
    }

    /// 把还没落盘的行追加到文件（`sync_data`：崩溃最多丢最后半行）。
    fn flush(&self) -> PyResult<()> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.flush().map_err(pie_error)
    }

    /// 主键字段名。
    fn key(&self) -> String {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.key().to_string()
    }

    /// 落盘路径。
    fn path(&self) -> String {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.path().display().to_string()
    }

    fn __len__(&self) -> usize {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.len()
    }

    fn __contains__(&self, key: &str) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.get(key).is_some()
    }

    fn __iter__(slf: PyRef<'_, Self>, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let rows = slf.all(py)?;
        Ok(rows.bind(py).try_iter()?.into_any().unbind())
    }

    fn __repr__(&self) -> String {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        format!(
            "Ledger({:?}, key={:?}, rows={})",
            inner.path().display().to_string(),
            inner.key(),
            inner.len()
        )
    }
}

pub fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PySpawn>()?;
    m.add_class::<PyChildOutcome>()?;
    m.add_class::<PyLedger>()?;
    Ok(())
}
