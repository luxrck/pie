//! Keep each native capture on its owning thread. Neither a Python reference
//! nor the GIL crosses the channel (ScreenCaptureKit / WinRT callbacks).
use crate::{py_to_json, to_py};
use pie_cu as cu;
use pyo3::{
    exceptions::{PyRuntimeError, PyValueError},
    prelude::*,
    types::{PyBytes, PyDict},
};
use std::sync::mpsc;
use std::thread;

fn actions(value: &Bound<'_, PyAny>) -> PyResult<Vec<cu::Action>> {
    let batch: Vec<cu::Action> = serde_json::from_value(py_to_json(value)?)
        .map_err(|e| PyValueError::new_err(e.to_string()))?;
    if batch.iter().any(|a| matches!(a, cu::Action::Key { .. })) {
        cu::refresh_keyboard_layout();
    }
    Ok(batch)
}

fn image(py: Python<'_>, shot: cu::Screenshot, seq: Option<u64>) -> PyResult<Py<PyAny>> {
    let out = PyDict::new(py);
    out.set_item("window", to_py(py, &shot.window)?)?;
    out.set_item("frame", shot.frame.to_string())?;
    out.set_item("width", shot.width)?;
    out.set_item("height", shot.height)?;
    out.set_item("png", PyBytes::new(py, &shot.png))?;
    if let Some(seq) = seq {
        out.set_item("seq", seq)?;
    }
    Ok(out.into_any().unbind())
}

#[pyfunction]
fn _cu_refresh_layout() {
    cu::refresh_keyboard_layout();
}

#[pyfunction]
fn _cu_status(py: Python<'_>) -> PyResult<Py<PyAny>> {
    to_py(py, &py.detach(cu::status))
}

#[pyfunction]
fn _cu_windows(py: Python<'_>) -> PyResult<Py<PyAny>> {
    to_py(
        py,
        &py.detach(cu::windows).map_err(PyRuntimeError::new_err)?,
    )
}

#[pyfunction]
fn _cu_tree(py: Python<'_>, window: &str, depth: usize) -> PyResult<Py<PyAny>> {
    to_py(
        py,
        &py.detach(|| cu::tree(window, depth))
            .map_err(PyRuntimeError::new_err)?,
    )
}

#[pyfunction]
fn _cu_screenshot(py: Python<'_>, window: &str, width: Option<i32>) -> PyResult<Py<PyAny>> {
    image(
        py,
        py.detach(|| cu::screenshot(window, width))
            .map_err(PyRuntimeError::new_err)?,
        None,
    )
}

#[pyfunction]
fn _cu_mask_png(
    py: Python<'_>,
    png: &[u8],
    window: &Bound<'_, PyAny>,
    fields: &Bound<'_, PyAny>,
) -> PyResult<Py<PyBytes>> {
    let bounds = serde_json::from_value(py_to_json(window)?)
        .map_err(|e| PyValueError::new_err(e.to_string()))?;
    let rects: Vec<cu::Rect> = serde_json::from_value(py_to_json(fields)?)
        .map_err(|e| PyValueError::new_err(e.to_string()))?;
    let out = py
        .detach(|| cu::mask_png(png, bounds, &rects))
        .map_err(PyRuntimeError::new_err)?;
    Ok(PyBytes::new(py, &out).unbind())
}

#[pyfunction]
fn _cu_same_target(
    py: Python<'_>,
    action: &Bound<'_, PyAny>,
    before: &[u8],
    after: &[u8],
) -> PyResult<bool> {
    let action: cu::Action = serde_json::from_value(py_to_json(action)?)
        .map_err(|e| PyValueError::new_err(e.to_string()))?;
    py.detach(|| action.same_target(before, after))
        .map_err(PyValueError::new_err)
}

#[pyfunction]
fn _cu_act(
    py: Python<'_>,
    window: Option<&str>,
    batch: &Bound<'_, PyAny>,
    background: bool,
    frame: Option<&str>,
) -> PyResult<Py<PyAny>> {
    let batch = actions(batch)?;
    let control = cu::Control {
        background,
        frame: frame
            .map(str::parse)
            .transpose()
            .map_err(PyValueError::new_err)?,
    };
    to_py(
        py,
        &py.detach(|| control.act_many(window, &batch))
            .map_err(PyRuntimeError::new_err)?,
    )
}

#[pyfunction]
fn _cu_launch(py: Python<'_>, name: &str) -> PyResult<()> {
    py.detach(|| cu::launch_app(name))
        .map_err(PyRuntimeError::new_err)
}

#[pyfunction]
fn _cu_layout(py: Python<'_>, binding: Option<(u32, u64)>) -> PyResult<Py<PyAny>> {
    to_py(
        py,
        &py.detach(|| cu::desktop_layout(binding))
            .map_err(PyRuntimeError::new_err)?,
    )
}

fn decode<T: serde::de::DeserializeOwned>(value: &Bound<'_, PyAny>) -> PyResult<T> {
    serde_json::from_value(py_to_json(value)?).map_err(|e| PyValueError::new_err(e.to_string()))
}

#[pyfunction]
fn _cu_map(
    py: Python<'_>,
    bounds: &Bound<'_, PyAny>,
    frame: [u32; 2],
    action: &Bound<'_, PyAny>,
) -> PyResult<Py<PyAny>> {
    to_py(
        py,
        &cu::map_pointer(decode(bounds)?, frame, decode(action)?).map_err(PyValueError::new_err)?,
    )
}

#[pyfunction]
fn _cu_desktop_act(
    py: Python<'_>,
    window: &Bound<'_, PyAny>,
    action: &Bound<'_, PyAny>,
    private: bool,
) -> PyResult<Py<PyAny>> {
    let window = decode(window)?;
    let action = decode(action)?;
    to_py(
        py,
        &py.detach(|| cu::desktop_act(&window, &action, private))
            .map_err(PyRuntimeError::new_err)?,
    )
}

#[pyfunction]
fn _cu_compose<'py>(
    py: Python<'py>,
    bounds: &Bound<'py, PyAny>,
    layers: Vec<(Bound<'py, PyAny>, Bound<'py, PyBytes>)>,
    width: u32,
) -> PyResult<(u32, u32, Bound<'py, PyBytes>)> {
    let bounds = decode(bounds)?;
    let layers = layers
        .into_iter()
        .map(|(r, png)| Ok((decode(&r)?, png.as_bytes().to_vec())))
        .collect::<PyResult<Vec<_>>>()?;
    let (w, h, png) = py
        .detach(|| cu::compose_windows(bounds, layers, width))
        .map_err(PyRuntimeError::new_err)?;
    Ok((w, h, PyBytes::new(py, &png)))
}

type Job = Box<dyn FnOnce(&cu::Session) + Send>;

#[pyclass(name = "_CuSession", module = "pie._pie_rs")]
struct Stream {
    worker: Option<(mpsc::Sender<Job>, thread::JoinHandle<()>)>,
}

impl Stream {
    fn call<T: Send + 'static>(
        &self,
        py: Python<'_>,
        job: impl FnOnce(&cu::Session) -> cu::Result<T> + Send + 'static,
    ) -> PyResult<T> {
        let (worker, _) = self
            .worker
            .as_ref()
            .ok_or_else(|| PyRuntimeError::new_err("stream_closed"))?;
        py.detach(|| {
            let (tx, rx) = mpsc::sync_channel(1);
            worker
                .send(Box::new(move |session| {
                    let _ = tx.send(job(session));
                }))
                .map_err(|_| "stream_closed")?;
            rx.recv().map_err(|_| "stream_closed")?
        })
        .map_err(PyRuntimeError::new_err)
    }
}

#[pymethods]
impl Stream {
    #[new]
    fn new(py: Python<'_>, window: String, width: Option<i32>) -> PyResult<Self> {
        let (tx, jobs) = mpsc::channel::<Job>();
        let (ready, rx) = mpsc::sync_channel(1);
        let worker = thread::Builder::new()
            .name("pie-cu".into())
            .spawn(move || match cu::Session::attach(&window, width) {
                Ok(session) => {
                    let _ = ready.send(Ok(()));
                    for job in jobs {
                        job(&session);
                    }
                }
                Err(error) => {
                    let _ = ready.send(Err(error));
                }
            })?;
        py.detach(move || rx.recv())
            .map_err(|_| PyRuntimeError::new_err("stream_closed"))?
            .map_err(PyRuntimeError::new_err)?;
        Ok(Self {
            worker: Some((tx, worker)),
        })
    }

    fn close(&mut self, py: Python<'_>) {
        if let Some((tx, thread)) = self.worker.take() {
            drop(tx);
            py.detach(move || {
                let _ = thread.join();
            });
        }
    }

    fn window(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        to_py(py, &self.call(py, cu::Session::window)?)
    }

    fn tree(&self, py: Python<'_>, depth: usize) -> PyResult<Py<PyAny>> {
        to_py(py, &self.call(py, move |s| s.tree_at_depth(depth))?)
    }

    fn screenshot(&self, py: Python<'_>, after: u64, wait_ms: u64) -> PyResult<Py<PyAny>> {
        let (seq, shot) = self.call(py, move |s| s.screenshot_after(after, wait_ms))?;
        image(py, shot, Some(seq))
    }

    fn act(&self, py: Python<'_>, batch: &Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
        let batch = actions(batch)?;
        to_py(py, &self.call(py, move |s| s.act_many(&batch))?)
    }
}

pub(crate) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(_cu_refresh_layout, m)?)?;
    m.add_function(wrap_pyfunction!(_cu_status, m)?)?;
    m.add_function(wrap_pyfunction!(_cu_windows, m)?)?;
    m.add_function(wrap_pyfunction!(_cu_tree, m)?)?;
    m.add_function(wrap_pyfunction!(_cu_screenshot, m)?)?;
    m.add_function(wrap_pyfunction!(_cu_act, m)?)?;
    m.add_function(wrap_pyfunction!(_cu_mask_png, m)?)?;
    m.add_function(wrap_pyfunction!(_cu_same_target, m)?)?;
    m.add_function(wrap_pyfunction!(_cu_map, m)?)?;
    m.add_function(wrap_pyfunction!(_cu_desktop_act, m)?)?;
    m.add_function(wrap_pyfunction!(_cu_layout, m)?)?;
    m.add_function(wrap_pyfunction!(_cu_compose, m)?)?;
    m.add_function(wrap_pyfunction!(_cu_launch, m)?)?;
    m.add_class::<Stream>()
}
