//! `pie.Event`：回调收到的事件（**可读可改**）。
//!
//! 三个面的语义一致（改的都是宿主那份），形状各按语言最顺手的来：
//!   - Rust：`&mut Event`（结构化字段直接赋值）；
//!   - wasm：`current_event::data()` / `set_data(json)`（跨 component model 只能字符串）；
//!   - **Python：`ev.data` 就是 dict 本体**（不是副本）—— 改它就生效，`ev["x"] = …` 同理。
//!
//! 白名单在宿主侧（[`pie::event::apply_rewrite`]）：只有 `tool_call` 的 `name` / `arguments`
//! 能被改写；改了别的键**不生效**，而且这里会打一条 warn —— 不让"改了以为生效"静默发生。
//!
//! ⚠ `ev` 是**一次性**的：回调返回后宿主取走改动，之后再改它不再生效（`set_data` 会报错）。

use std::sync::{Arc, Mutex};

use pyo3::exceptions::{PyKeyError, PyRuntimeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyIterator};

use serde_json::Value;

use pie::event::Event;

/// 回调期间的事件状态。
pub(crate) struct State {
    /// 事件名（`tool_call` / `turn_done` …）。
    kind: &'static str,
    /// 回调开始时的线上 JSON —— 用来判断"到底改没改"。
    baseline: Value,
    /// 事件的 dict 视图（**同一个对象**，读/改都在这上面）。
    view: Py<PyDict>,
    /// `turn(on_event=…)` 那条路是**纯观察**：`set_data` 无效（只 warn）。
    readonly: bool,
}

/// 回调收到的事件对象。成员见模块文档（`kind` / `data` / `set_data` + dict 读糖）。
#[pyclass(name = "Event", module = "pie")]
pub struct PyEvent {
    state: Arc<Mutex<State>>,
}

/// 回调结束后把 dict 视图写回事件（白名单由 [`pie::event::apply_rewrite`] 决定）。
///
/// 拿 `state` 而不是 `&PyEvent`：调用点要先把 `PyEvent` move 进 `Py::new` 才能交给 Python。
/// 返回 `(生效, 改了但没生效)` —— 后者已在里面打过 warn。
pub(crate) fn apply(
    py: Python<'_>,
    state: &Arc<Mutex<State>>,
    event: &mut Event,
) -> PyResult<(bool, bool)> {
    let (baseline, view, readonly, kind) = {
        let st = state
            .lock()
            .map_err(|_| PyRuntimeError::new_err("事件状态被毒化了"))?;
        (
            st.baseline.clone(),
            st.view.clone_ref(py),
            st.readonly,
            st.kind,
        )
    };
    if readonly {
        return Ok((false, false));
    }
    let after = crate::py_to_json(view.bind(py))?;
    if after == baseline {
        return Ok((false, false)); // 没改
    }
    let changed = pie::event::apply_rewrite(event, &after);
    if !changed {
        pie::notice::warn(format!(
            "改了 {kind} 的不可改写字段（白名单：tool_call 的 name / arguments），已忽略"
        ));
    }
    Ok((changed, !changed))
}

impl PyEvent {
    /// 宿主侧构造：`event` 是那份事件（只读，用来取名字），`view` 由线上 JSON 建。
    pub(crate) fn new(py: Python<'_>, event: &Event, readonly: bool) -> PyResult<Self> {
        let wire = pie::event::to_wire(event)
            .map_err(|e| PyValueError::new_err(format!("事件序列化失败: {e}")))?;
        let obj = crate::json_to_py(py, &wire)?;
        let view = obj
            .bind(py)
            .cast::<PyDict>()
            .map_err(|_| PyRuntimeError::new_err("事件不是 JSON 对象（不可能）"))?
            .clone()
            .unbind();
        Ok(Self {
            state: Arc::new(Mutex::new(State {
                kind: event.name(),
                baseline: wire,
                view,
                readonly,
            })),
        })
    }

    /// 回调结束后把 dict 视图写回事件（白名单由 [`pie::event::apply_rewrite`] 决定）。
    ///
    /// 返回 `(生效, 改了但没生效)`：后者用来打一条 warn（改了不可改写的键就是这种情况）。
    #[allow(dead_code)]
    pub(crate) fn apply(&self, py: Python<'_>, event: &mut Event) -> PyResult<(bool, bool)> {
        apply(py, &self.state, event)
    }

    /// 拿内部状态（调用点要先把 `PyEvent` move 进 `Py::new`，所以预先 clone 一份 `Arc`）。
    pub(crate) fn state(&self) -> Arc<Mutex<State>> {
        Arc::clone(&self.state)
    }

    fn with_view<'py, T>(
        &self,
        py: Python<'py>,
        f: impl FnOnce(Bound<'py, PyDict>) -> T,
    ) -> PyResult<T> {
        let view = self
            .state
            .lock()
            .map_err(|_| PyRuntimeError::new_err("事件状态被毒化了"))?
            .view
            .clone_ref(py)
            .into_bound(py);
        Ok(f(view))
    }
}

#[pymethods]
impl PyEvent {
    /// 事件名（= dict 里的 `type`；清单见 `pie.event_names()`）。
    #[getter]
    fn kind(&self) -> PyResult<&'static str> {
        Ok(self
            .state
            .lock()
            .map_err(|_| PyRuntimeError::new_err("事件状态被毒化了"))?
            .kind)
    }

    /// 事件的 **dict 本体**（与内部同一个对象）：读它、改它都直接生效（白名单见 `set_data`）。
    #[getter]
    fn data(&self, py: Python<'_>) -> PyResult<Py<PyDict>> {
        Ok(self
            .state
            .lock()
            .map_err(|_| PyRuntimeError::new_err("事件状态被毒化了"))?
            .view
            .clone_ref(py))
    }

    /// **改写**事件：`data` 可以是 dict（`Mapping`）或 JSON 文本。
    ///
    /// 白名单：只有 `tool_call` 的 `name` / `arguments` 会生效，其余键忽略 + 一条 warn。
    /// `turn(on_event=…)` 那条纯观察路径上调它无效（同样 warn）。
    fn set_data(&self, py: Python<'_>, data: Bound<'_, PyAny>) -> PyResult<()> {
        let (readonly, view) = {
            let st = self
                .state
                .lock()
                .map_err(|_| PyRuntimeError::new_err("事件状态被毒化了"))?;
            (st.readonly, st.view.clone_ref(py))
        };
        if readonly {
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
        let dict = view.bind(py);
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
        let kind = self
            .state
            .lock()
            .map_err(|_| PyRuntimeError::new_err("事件状态被毒化了"))?
            .kind;
        Ok(format!("<pie.Event {kind}>"))
    }
}

pub(crate) fn observer(callback: Py<PyAny>) -> impl Fn(&pie::event::Fact) + Send + Sync {
    move |fact| {
        Python::attach(|py| {
            let result = crate::json_to_py(py, &serde_json::json!(fact))
                .and_then(|data| callback.call1(py, (data,)));
            if let Err(err) = result {
                err.print(py)
            }
        })
    }
}
pub(crate) fn hook(
    callback: Py<PyAny>,
) -> impl Fn(&mut pie::event::Hook<'_>) -> Result<(), String> + Send + Sync {
    move |hook| {
        let outcome = Python::attach(|py| -> PyResult<Option<String>> {
            let data = crate::json_to_py(py, &serde_json::json!(&*hook))?;
            let reply = callback.call1(py, (data.bind(py),))?;
            if !reply.is_none(py) {
                return reply.extract::<String>(py).map(Some);
            }
            hook.apply(&crate::py_to_json(data.bind(py))?);
            Ok(None)
        });
        match outcome {
            Ok(Some(reason)) => Err(reason),
            Ok(None) => Ok(()),
            Err(e) => {
                Python::attach(|py| e.print(py));
                Ok(())
            }
        }
    }
}
