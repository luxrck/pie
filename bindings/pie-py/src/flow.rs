//! `pie.Sample` / `pie.Ledger` 的薄封装 —— **零编排逻辑**（编排全在核心库的 `Batch`）。
//!
//! 2026-11-24 之前这里还有一个 `PySpawn`（Python 侧的第二个 builder，只覆盖 `Batch` 23 个方法里
//! 的 11 个）—— 已删：`Pie.spawn(items, id=…)` 现在就是
//! `p.batch(items, id=…).sessions().concurrency(SPAWN_CONCURRENCY)`，返回的类是**同一个** `Batch`。

use std::sync::Mutex;

use pyo3::prelude::*;
use pyo3::types::PyDict;
use serde_json::Value;

use pie::{Meta, Sample};

use crate::{json_to_py, pie_error, py_to_json};

// ---------------------------------------------------------------- Sample

/// 管线里的一行 **或** 一次扇出的产物（核心库 [`pie::Sample`]）。
///
/// 两边共用一个类 —— 这正是 `p.batch(...).collect()` 和 `p.spawn(...).collect()`
/// 返回同一个类型的原因：用户侧只需要记 `id` / `data` / `meta` 三样。
///
/// - 管线行（`p.batch`）：`Sample(id, data, meta=…)`；
/// - 扇出产物（`p.spawn` / `.sessions()`）：另有 `session_dir` / `steps` / `usage()` / `brief`
///   四个**回执**字段（子会话落在哪、问了几次模型、用哪版经验包）。
///
/// **失败的行不进结果**（`Stats.failures` / `Stats.failed` 才是它的去处，与 Rust 同口径）。
#[pyclass(name = "Sample", module = "pie")]
pub struct PySample {
    #[pyo3(get, set)]
    pub(crate) id: String,
    #[pyo3(get, set)]
    pub(crate) data: Py<PyAny>,
    /// 来源（`{"source", "line", "extra"}`）。
    #[pyo3(get, set)]
    pub(crate) meta: Py<PyAny>,
    /// 子会话目录（会话型批才有；父会话没 id 时是 `None`）。
    #[pyo3(get, set)]
    pub(crate) session_dir: Option<String>,
    /// 这条子任务问了几次模型（会话型批才有）。
    #[pyo3(get, set)]
    pub(crate) steps: usize,
    /// 经验包版本（会话型批 + `brief`）。
    #[pyo3(get, set)]
    pub(crate) brief: Option<String>,
    /// 用量（仅 `spawn`；管线行没有）。
    usage: Option<pie::llm::UsageTracker>,
}

impl PySample {
    /// 从核心库的行转过来（`pie.batch` 用）：`data` 已是 Python 对象。
    pub(crate) fn from_sample(
        py: Python<'_>,
        sample: &Sample<crate::pybatch::PyVal>,
    ) -> PyResult<Self> {
        Ok(Self {
            id: sample.id.clone(),
            data: sample.data.0.clone_ref(py),
            meta: meta_to_py(py, &sample.meta)?,
            session_dir: sample.session_dir.as_ref().map(|d| d.display().to_string()),
            steps: sample.steps,
            brief: sample.brief.clone(),
            usage: Some(sample.usage.clone()),
        })
    }
}

#[pymethods]
impl PySample {
    #[new]
    #[pyo3(signature = (id, data, meta=None))]
    fn new(py: Python<'_>, id: String, data: Py<PyAny>, meta: Option<Py<PyAny>>) -> PyResult<Self> {
        Ok(Self {
            id,
            data,
            meta: match meta {
                Some(m) => m,
                None => PyDict::new(py).into_any().unbind(),
            },
            session_dir: None,
            steps: 0,
            brief: None,
            usage: None,
        })
    }

    /// 这条子任务的用量（管线行 → `None`）。
    fn usage(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let Some(u) = &self.usage else {
            return Ok(py.None());
        };
        let d = PyDict::new(py);
        d.set_item("calls", u.calls)?;
        d.set_item("prompt_tokens", u.prompt_tokens)?;
        d.set_item("completion_tokens", u.completion_tokens)?;
        d.set_item("total_tokens", u.total_tokens)?;
        Ok(d.into_any().unbind())
    }

    fn as_dict(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let d = PyDict::new(py);
        d.set_item("id", self.id.clone())?;
        d.set_item("data", self.data.clone_ref(py))?;
        d.set_item("meta", self.meta.clone_ref(py))?;
        d.set_item("session_dir", self.session_dir.clone())?;
        d.set_item("steps", self.steps)?;
        d.set_item("brief", self.brief.clone())?;
        d.set_item("usage", self.usage(py)?)?;
        Ok(d.into_any().unbind())
    }

    fn __repr__(&self, py: Python<'_>) -> String {
        format!(
            "<pie.Sample id={} data={:?} steps={} dir={:?}>",
            self.id,
            self.data
                .bind(py)
                .repr()
                .map(|r| r.to_string())
                .unwrap_or_default(),
            self.steps,
            self.session_dir
        )
    }
}

/// `Meta` → dict（`{"source", "line", "extra"}`）。`Sample` 的回执/来源都靠它。
fn meta_to_py(py: Python<'_>, meta: &Meta) -> PyResult<Py<PyAny>> {
    let d = PyDict::new(py);
    d.set_item("source", meta.source.clone())?;
    d.set_item("line", meta.line)?;
    d.set_item("extra", json_to_py(py, &Value::Object(meta.extra.clone()))?)?;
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
    m.add_class::<PySample>()?;
    m.add_class::<PyLedger>()?;
    Ok(())
}
