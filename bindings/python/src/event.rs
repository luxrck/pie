//! Extension events are mutable during the callback. The core validates changes.
//! Per-turn output frames are read-only snapshots.

use pyo3::exceptions::{PyKeyError, PyRuntimeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyIterator};

use serde_json::Value;

use pie::event::Fact;

#[pyclass(name = "Event", module = "pie", frozen)]
pub struct PyEvent {
    kind: String,
    view: Py<PyDict>,
    readonly: bool,
}

impl PyEvent {
    /// 宿主侧构造：`event` 是那份事件（只读，用来取名字），`view` 由线上 JSON 建。
    pub(crate) fn from_fact(py: Python<'_>, event: &Fact) -> PyResult<Self> {
        let wire = serde_json::to_value(event)
            .map_err(|e| PyValueError::new_err(format!("事件序列化失败: {e}")))?;
        Self::from_value(py, event.topic.name(), wire, true)
    }
    fn from_value(py: Python<'_>, kind: &str, wire: Value, readonly: bool) -> PyResult<Self> {
        let obj = crate::json_to_py(py, &wire)?;
        let view = obj
            .bind(py)
            .cast::<PyDict>()
            .map_err(|_| PyRuntimeError::new_err("事件不是 JSON 对象（不可能）"))?
            .clone()
            .unbind();
        Ok(Self {
            kind: kind.into(),
            view,
            readonly,
        })
    }

    fn with_view<'py, T>(
        &self,
        py: Python<'py>,
        f: impl FnOnce(Bound<'py, PyDict>) -> T,
    ) -> PyResult<T> {
        Ok(f(self.view.bind(py).clone()))
    }
}

#[pymethods]
impl PyEvent {
    #[getter]
    fn kind(&self) -> &str {
        &self.kind
    }

    #[getter]
    fn data(&self, py: Python<'_>) -> Py<PyDict> {
        self.view.clone_ref(py)
    }

    /// **改写**事件：`data` 可以是 dict（`Mapping`）或 JSON 文本。
    ///
    fn set_data(&self, py: Python<'_>, data: Bound<'_, PyAny>) -> PyResult<()> {
        if self.readonly {
            pie::notice::warn(
                "turn(on_event=…) 是纯观察路径：set_data 无效（要改写就用 session.on）".to_string(),
            );
            return Ok(());
        }
        let value = match data.cast::<pyo3::types::PyString>() {
            Ok(s) => serde_json::from_str::<Value>(&s.to_string())
                .map_err(|e| PyValueError::new_err(format!("不是合法 JSON: {e}")))?,
            Err(_) => crate::py_to_json(&data)?,
        };
        let dict = self.view.bind(py);
        dict.clear();
        let obj = crate::json_to_py(py, &value)?;
        let new = obj
            .bind(py)
            .cast::<PyDict>()
            .map_err(|_| PyValueError::new_err("事件必须是 JSON 对象（dict）"))?;
        for (k, v) in new.iter() {
            dict.set_item(k, v)?;
        }
        Ok(())
    }

    /// 读糖：`ev["type"]` / `ev["arguments"]["command"]`（等价于 `ev.data[...]`）。
    fn __getitem__(&self, py: Python<'_>, key: &str) -> PyResult<Py<PyAny>> {
        match self.with_view(py, |v| v.get_item(key))?? {
            Some(v) => Ok(v.unbind()),
            None => Err(PyKeyError::new_err(key.to_string())),
        }
    }

    /// 读糖：`ev["x"] = …` 与 `ev.data["x"] = …` 等价（改不生效的键由白名单兜住）。
    fn __setitem__(&self, py: Python<'_>, key: &str, value: Bound<'_, PyAny>) -> PyResult<()> {
        self.with_view(py, |v| v.set_item(key, value))?
    }

    /// 读糖：`del ev["x"]`（是否生效仍由白名单决定）。
    fn __delitem__(&self, py: Python<'_>, key: &str) -> PyResult<()> {
        self.with_view(py, |v| v.del_item(key))?
    }

    /// 读糖：`ev.get("x")` / `ev.get("x", default)`。
    #[pyo3(signature = (key, default = None))]
    fn get(
        &self,
        py: Python<'_>,
        key: &str,
        default: Option<Bound<'_, PyAny>>,
    ) -> PyResult<Py<PyAny>> {
        let got = self.with_view(py, |v| v.get_item(key))??;
        match got {
            Some(v) => Ok(v.unbind()),
            None => Ok(default.map(|d| d.unbind()).unwrap_or_else(|| py.None())),
        }
    }

    /// 读糖：`"type" in ev`。
    fn __contains__(&self, py: Python<'_>, key: &str) -> PyResult<bool> {
        self.with_view(py, |v| v.contains(key))?
    }

    /// 读糖：`set(ev)` / `for k in ev`（键）。
    fn __iter__(&self, py: Python<'_>) -> PyResult<Py<PyIterator>> {
        let keys = self.with_view(py, |v| v.keys())?;
        Ok(PyIterator::from_object(&keys)?.unbind())
    }

    /// 读糖：`len(ev)`。
    fn __len__(&self, py: Python<'_>) -> PyResult<usize> {
        self.with_view(py, |v| v.len())
    }

    fn __repr__(&self) -> PyResult<String> {
        let kind = &self.kind;
        Ok(format!("<pie.Event {kind}>"))
    }
}

/// The same snapshot and operation queue as Rust tools. No Session lock or GIL during UI waits.
#[pyclass(name = "Ctx", module = "pie", frozen)]
pub struct PyCtx(pub pie::Ctx);

#[pymethods]
impl PyCtx {
    #[getter]
    fn session(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let v = &self.0.session;
        Ok(py
            .import("pie._tool")?
            .getattr("SessionView")?
            .call1((
                &v.id,
                &v.title,
                &v.path,
                &v.cwd,
                &v.model,
                &v.reasoning_effort,
            ))?
            .unbind())
    }
    #[getter]
    fn call(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let v = &self.0.call;
        Ok(py
            .import("pie._tool")?
            .getattr("CallInfo")?
            .call1((&v.id, &v.name, v.origin, v.depth))?
            .unbind())
    }
    #[getter]
    fn owner(&self) -> &str {
        self.0.owner()
    }
    #[getter]
    fn state(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        Ok(py
            .import("pie._tool")?
            .getattr("_State")?
            .call1((PyState(self.0.state.clone()),))?
            .unbind())
    }
    fn is_cancelled(&self) -> bool {
        self.0.is_cancelled()
    }
    #[cfg(feature = "asyncio")]
    fn cancelled<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let ctx = self.0.clone();
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            ctx.cancelled().await;
            Ok(())
        })
    }
    #[pyo3(signature=(method,**params))]
    fn submit(
        &self,
        py: Python<'_>,
        method: &str,
        params: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<Py<PyAny>> {
        let params = params
            .map(|p| crate::py_to_json(p.as_any()))
            .transpose()?
            .unwrap_or_else(|| serde_json::json!({}));
        #[cfg(feature = "asyncio")]
        let locals = pyo3_async_runtimes::tokio::get_current_locals(py).ok();
        let receipt = py
            .detach(|| {
                let _enter = crate::runtime().enter();
                #[cfg(feature = "asyncio")]
                if let Some(locals) = locals {
                    return self.0.submit_with(method, params, |task| {
                        pyo3_async_runtimes::tokio::scope(locals, task)
                    });
                }
                self.0.submit(method, params)
            })
            .map_err(crate::OpError::new_err)?;
        Ok(Py::new(
            py,
            PyReceipt {
                id: receipt.id,
                state: receipt.state(),
                inner: Some(receipt),
            },
        )?
        .into_any())
    }
    fn emit(&self, topic: &str, data: &Bound<'_, PyAny>) -> PyResult<()> {
        let data = crate::py_to_json(data)?;
        let _enter = crate::runtime().enter();
        self.0.emit(topic, data).map_err(PyValueError::new_err)
    }
}

#[pyclass(name = "_StateMap", module = "pie", frozen)]
pub(crate) struct PyState(pie::StateMap);

#[pymethods]
impl PyState {
    fn __getitem__(&self, py: Python<'_>, key: &str) -> PyResult<Py<PyAny>> {
        let value = self
            .0
            .get(key)
            .ok_or_else(|| PyKeyError::new_err(key.to_owned()))?;
        crate::json_to_py(py, &value)
    }
    fn __setitem__(&self, key: &str, value: &Bound<'_, PyAny>) -> PyResult<()> {
        self.0.insert(key, crate::py_to_json(value)?);
        Ok(())
    }
    fn __delitem__(&self, key: &str) -> PyResult<()> {
        self.0
            .remove(key)
            .ok_or_else(|| PyKeyError::new_err(key.to_owned()))?;
        Ok(())
    }
    fn keys(&self) -> Vec<String> {
        self.0.keys()
    }
    fn clear(&self) {
        self.0.clear()
    }
}

pub(crate) fn handler(
    callback: Py<PyAny>,
) -> impl Fn(&mut pie::event::Event, &pie::Ctx) -> Result<(), String> + Send + Sync {
    move |ev, ctx| {
        Python::attach(|py| {
            let call = || -> PyResult<(Option<String>, Value)> {
                let obj = Py::new(
                    py,
                    PyEvent::from_value(py, ev.name(), ev.to_value(), false)?,
                )?;
                let ret = callback.call1(py, (obj.clone_ref(py), PyCtx(ctx.clone())))?;
                let view = obj.borrow(py).data(py);
                Ok((
                    ret.extract::<Option<String>>(py)?,
                    crate::py_to_json(view.bind(py).as_any())?,
                ))
            };
            match call() {
                Ok((Some(reason), _)) => Err(reason),
                Ok((None, data)) => ev.apply(data),
                Err(e) => {
                    e.print(py);
                    Ok(())
                }
            }
        })
    }
}

#[pyclass(name = "Receipt", module = "pie")]
pub struct PyReceipt {
    #[pyo3(get)]
    id: u64,
    #[pyo3(get)]
    state: &'static str,
    inner: Option<pie::Receipt>,
}
#[pymethods]
impl PyReceipt {
    fn result(&mut self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        if self.state == "pending"
            && (tokio::runtime::Handle::try_current().is_ok()
                || py
                    .import("asyncio")?
                    .call_method0("get_running_loop")
                    .is_ok())
        {
            return Err(PyRuntimeError::new_err(
                "当前线程不能阻塞，请使用 await receipt",
            ));
        }
        let receipt = self
            .inner
            .take()
            .ok_or_else(|| PyRuntimeError::new_err("回执已消费"))?;
        use futures_util::FutureExt;
        let value = if self.state == "pending" {
            py.detach(|| crate::runtime().block_on(receipt))
        } else {
            receipt
                .now_or_never()
                .ok_or_else(|| PyRuntimeError::new_err("回执未就绪"))?
        };
        crate::tools::output(py, value)
    }
    #[cfg(feature = "asyncio")]
    fn __await__(&mut self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let receipt = self
            .inner
            .take()
            .ok_or_else(|| PyRuntimeError::new_err("回执已消费"))?;
        let fut = pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let result = receipt.await;
            Python::attach(|py| crate::tools::output(py, result))
        })?;
        Ok(fut.call_method0("__await__")?.unbind())
    }
}
pub(crate) fn listener(
    callback: Py<PyAny>,
) -> impl for<'a> Fn(
    &'a mut pie::event::Event,
    pie::Ctx,
) -> futures_util::future::BoxFuture<'a, Result<(), String>>
+ Send
+ Sync {
    move |ev, ctx| {
        let callback = Python::attach(|py| callback.clone_ref(py));
        Box::pin(async move {
            let (obj, ret, is_async) = Python::attach(|py| -> PyResult<_> {
                let obj = Py::new(
                    py,
                    PyEvent::from_value(py, ev.name(), ev.to_value(), false)?,
                )?;
                let ret = callback.call1(py, (obj.clone_ref(py), PyCtx(ctx)))?;
                let is_async = py
                    .import("inspect")?
                    .call_method1("isawaitable", (ret.bind(py),))?
                    .is_truthy()?;
                Ok((obj, ret, is_async))
            })
            .map_err(|e| e.to_string())?;
            let ret = if is_async {
                crate::tools::await_python(ret)
                    .await
                    .map_err(|e| e.to_string())?
            } else {
                ret
            };
            let (deny, data) = Python::attach(|py| -> PyResult<_> {
                let view = obj.borrow(py).data(py);
                Ok((
                    ret.extract::<Option<String>>(py)?,
                    crate::py_to_json(view.bind(py).as_any())?,
                ))
            })
            .map_err(|e| e.to_string())?;
            if let Some(reason) = deny {
                return Err(reason);
            }
            ev.apply(data)
        })
    }
}
