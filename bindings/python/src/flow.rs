//! `pie.Ledger` 的薄封装（**零编排逻辑**）。
//!
//! 2026-12-11：`pie.Sample` / `pie.Batch` / `pie.Stats` 一起删了 —— 扇出归调用方（`p.fork(...)` +
//! asyncio），核心库不再有批处理，也就没有“样本行”这层壳。

use std::sync::Mutex;

use pyo3::prelude::*;
use serde_json::Value;

use crate::{json_to_py, pie_error, py_to_json};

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
    m.add_class::<PyLedger>()?;
    Ok(())
}
