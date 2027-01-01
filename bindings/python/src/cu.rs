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

#[pyclass(frozen, name = "_CuLuma")]
struct Luma(cu::Luma);

#[pymethods]
impl Luma {
    #[new]
    fn new(py: Python<'_>, png: &[u8]) -> PyResult<Self> {
        py.detach(|| cu::Luma::new(png))
            .map(Self)
            .map_err(PyValueError::new_err)
    }

    fn changes(&self, previous: &Self) -> Option<[u32; 4]> {
        self.0.changes(&previous.0)
    }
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

#[pyclass(name = "_CuControl", module = "pie._pie_rs")]
struct Controller {
    inner: cu::Control,
}

#[pymethods]
impl Controller {
    #[new]
    fn new(background: bool) -> Self {
        Self {
            inner: cu::Control::new(background),
        }
    }

    #[getter]
    fn pointer(&self, py: Python<'_>) -> Option<(i32, i32)> {
        py.detach(|| self.inner.pointer())
    }

    #[getter]
    fn editor_window(&self, py: Python<'_>) -> Option<String> {
        py.detach(|| self.inner.editor_window())
    }

    #[pyo3(signature=(target,batch,frame=None,private=false))]
    fn act(
        &self,
        py: Python<'_>,
        target: &Bound<'_, PyAny>,
        batch: &Bound<'_, PyAny>,
        frame: Option<&str>,
        private: bool,
    ) -> PyResult<Py<PyAny>> {
        let batch = actions(batch)?;
        let invalid = || PyValueError::new_err("invalid_target");
        let result = if let Ok(stream) = target.extract::<PyRef<'_, Stream>>() {
            if private || frame.is_some() {
                return Err(invalid());
            }
            let control = self.inner.clone();
            stream.call(py, move |c| control.act(cu::Target::Capture(c), &batch))?
        } else if target.is_instance_of::<PyDict>() {
            if frame.is_some() {
                return Err(invalid());
            }
            let w = decode(target)?;
            py.detach(|| {
                self.inner.act(
                    if private {
                        cu::Target::App(&w)
                    } else {
                        cu::Target::Desktop(&w)
                    },
                    &batch,
                )
            })
            .map_err(PyRuntimeError::new_err)?
        } else {
            if private {
                return Err(invalid());
            }
            let id = target.extract::<Option<String>>()?;
            let frame = frame
                .map(str::parse)
                .transpose()
                .map_err(PyValueError::new_err)?;
            if frame.is_some() && id.is_none() {
                return Err(invalid());
            }
            py.detach(|| {
                let t = match (id.as_deref(), frame.as_ref()) {
                    (Some(id), Some(f)) => cu::Target::Frame(id, f),
                    (id, _) => cu::Target::Window(id),
                };
                self.inner.act(t, &batch)
            })
            .map_err(PyRuntimeError::new_err)?
        };
        to_py(py, &result)
    }
}

#[pyfunction]
fn _cu_snapshot() -> PyResult<String> {
    cu::snapshot_id().map_err(PyRuntimeError::new_err)
}

#[pyfunction]
fn _cu_compact(
    py: Python<'_>,
    snapshot: &Bound<'_, PyAny>,
    pixels: (i32, i32),
    limit: usize,
    query: &str,
) -> PyResult<Py<PyAny>> {
    #[derive(serde::Deserialize)]
    struct Surface {
        bounds: cu::Rect,
        #[serde(default)]
        title: String,
    }
    #[derive(serde::Deserialize)]
    struct Tree {
        window: Surface,
        nodes: Vec<cu::Node>,
        truncated: bool,
    }
    let tree: Tree = decode(snapshot)?;
    let table = cu::compact(
        &tree.nodes,
        tree.window.bounds,
        &tree.window.title,
        pixels,
        limit,
        query,
        tree.truncated,
    )
    .map_err(PyValueError::new_err)?;
    to_py(py, &table)
}

#[cfg(any(windows, target_os = "macos"))]
#[pyfunction]
fn _cu_cursor_run() -> PyResult<()> {
    cu::cursor::run().map_err(PyRuntimeError::new_err)
}

#[cfg(target_os = "macos")]
#[pyfunction]
fn _cu_cursor_window(id: u32) {
    cu::cursor::set_window_id(id);
}

#[cfg(any(windows, target_os = "macos"))]
#[pyfunction]
fn _cu_input_focus(py: Python<'_>, window: &Bound<'_, PyAny>) -> PyResult<Option<String>> {
    let window = decode(window)?;
    py.detach(|| cu::input_focus(&window))
        .map_err(PyRuntimeError::new_err)
}

#[cfg(windows)]
#[pyfunction]
fn _cu_window_class(window: &str) -> PyResult<String> {
    cu::window_class(window).map_err(PyRuntimeError::new_err)
}

#[cfg(windows)]
#[pyfunction]
fn _cu_input_stamp() -> PyResult<(u32, i32, i32)> {
    cu::input_stamp().map_err(PyRuntimeError::new_err)
}

#[cfg(any(windows, target_os = "macos"))]
#[pyfunction]
fn _cu_editor_focus_at(
    py: Python<'_>,
    window: &Bound<'_, PyAny>,
    x: i32,
    y: i32,
) -> PyResult<Option<bool>> {
    let w = serde_json::from_value(py_to_json(window)?)
        .map_err(|e| PyValueError::new_err(e.to_string()))?;
    py.detach(|| cu::editor_focus_at(&w, x, y))
        .map_err(PyRuntimeError::new_err)
}

#[cfg(any(windows, target_os = "macos"))]
#[pyfunction]
fn _cu_secure_fields(
    py: Python<'_>,
    window: &Bound<'_, PyAny>,
    truncated: bool,
) -> PyResult<Py<PyAny>> {
    let w = decode(window)?;
    to_py(
        py,
        &py.detach(|| cu::secure_fields(&w, truncated))
            .map_err(PyRuntimeError::new_err)?,
    )
}

#[cfg(any(windows, target_os = "macos"))]
#[pyfunction]
fn _cu_privacy_masks(py: Python<'_>, window: &str) -> PyResult<Py<PyAny>> {
    to_py(
        py,
        &py.detach(|| cu::privacy_masks(window))
            .map_err(PyRuntimeError::new_err)?,
    )
}

#[cfg(any(windows, target_os = "macos"))]
#[pyfunction]
fn _cu_application(py: Python<'_>, name: &str) -> PyResult<Py<PyAny>> {
    to_py(
        py,
        &py.detach(|| cu::application(name))
            .map_err(PyRuntimeError::new_err)?,
    )
}

#[pyfunction]
fn _cu_launch(py: Python<'_>, name: &str) -> PyResult<()> {
    py.detach(|| cu::launch_app(name))
        .map_err(PyRuntimeError::new_err)
}

#[pyfunction]
#[pyo3(signature = (binding, app=None))]
fn _cu_layout(
    py: Python<'_>,
    binding: Option<(u32, u64)>,
    app: Option<&str>,
) -> PyResult<Py<PyAny>> {
    to_py(
        py,
        &py.detach(|| cu::scoped_layout(binding, app))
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

#[cfg(any(windows, target_os = "macos"))]
#[pyfunction]
fn _cu_activate_window(py: Python<'_>, window: &Bound<'_, PyAny>) -> PyResult<()> {
    let window = decode(window)?;
    py.detach(|| cu::activate_window(&window))
        .map_err(PyRuntimeError::new_err)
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

type Job = Box<dyn FnOnce(&cu::Capture) + Send>;

#[pyclass(name = "_CuCapture", module = "pie._pie_rs")]
struct Stream {
    worker: Option<(mpsc::Sender<Job>, thread::JoinHandle<()>)>,
}

impl Stream {
    fn call<T: Send + 'static>(
        &self,
        py: Python<'_>,
        job: impl FnOnce(&cu::Capture) -> cu::Result<T> + Send + 'static,
    ) -> PyResult<T> {
        let (worker, _) = self
            .worker
            .as_ref()
            .ok_or_else(|| PyRuntimeError::new_err("stream_closed"))?;
        py.detach(|| {
            let (tx, rx) = mpsc::sync_channel(1);
            worker
                .send(Box::new(move |capture| {
                    let _ = tx.send(job(capture));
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
            .spawn(move || match cu::Capture::open(&window, width) {
                Ok(capture) => {
                    let _ = ready.send(Ok(()));
                    for job in jobs {
                        job(&capture);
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
        to_py(py, &self.call(py, cu::Capture::window)?)
    }

    fn tree(&self, py: Python<'_>, depth: usize) -> PyResult<Py<PyAny>> {
        // A slow UIA walk must not block actions queued on the WGC worker.
        #[cfg(windows)]
        {
            let expected = self.call(py, cu::Capture::window)?;
            let tree = py
                .detach(|| cu::tree(&expected.id, depth))
                .map_err(PyRuntimeError::new_err)?;
            if tree.window.pid != expected.pid
                || tree.window.process_start != expected.process_start
                || tree.window.app != expected.app
                || tree.window.bounds != expected.bounds
            {
                return Err(PyRuntimeError::new_err("window_changed"));
            }
            to_py(py, &tree)
        }
        #[cfg(not(windows))]
        to_py(py, &self.call(py, move |s| s.tree(depth))?)
    }

    fn read(&self, py: Python<'_>, after: u64, wait_ms: u64) -> PyResult<Py<PyAny>> {
        let (seq, shot) = self.call(py, move |s| s.read(after, wait_ms))?;
        image(py, shot, Some(seq))
    }
}

#[pyfunction]
fn _cu_extension(py: Python<'_>) -> PyResult<crate::tools::PyRegistry> {
    let python = py.import("sys")?.getattr("executable")?.extract()?;
    Ok(crate::tools::PyRegistry {
        inner: cu::tool::extension(python),
    })
}

#[cfg(any(windows, target_os = "macos"))]
#[pyfunction]
fn _cu_installed(py: Python<'_>) -> PyResult<Vec<String>> {
    py.detach(cu::installed).map_err(PyRuntimeError::new_err)
}

pub(crate) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(_cu_refresh_layout, m)?)?;
    m.add_function(wrap_pyfunction!(_cu_status, m)?)?;
    m.add_function(wrap_pyfunction!(_cu_extension, m)?)?;
    #[cfg(any(windows, target_os = "macos"))]
    m.add_function(wrap_pyfunction!(_cu_installed, m)?)?;
    m.add_function(wrap_pyfunction!(_cu_windows, m)?)?;
    m.add_function(wrap_pyfunction!(_cu_tree, m)?)?;
    m.add_function(wrap_pyfunction!(_cu_screenshot, m)?)?;
    m.add_class::<Controller>()?;
    m.add_class::<Luma>()?;
    m.add_function(wrap_pyfunction!(_cu_mask_png, m)?)?;
    m.add_function(wrap_pyfunction!(_cu_same_target, m)?)?;
    m.add_function(wrap_pyfunction!(_cu_map, m)?)?;
    #[cfg(any(windows, target_os = "macos"))]
    m.add_function(wrap_pyfunction!(_cu_activate_window, m)?)?;
    m.add_function(wrap_pyfunction!(_cu_snapshot, m)?)?;
    m.add_function(wrap_pyfunction!(_cu_compact, m)?)?;
    m.add_function(wrap_pyfunction!(_cu_layout, m)?)?;
    m.add_function(wrap_pyfunction!(_cu_compose, m)?)?;
    #[cfg(any(windows, target_os = "macos"))]
    m.add_function(wrap_pyfunction!(_cu_secure_fields, m)?)?;
    #[cfg(any(windows, target_os = "macos"))]
    m.add_function(wrap_pyfunction!(_cu_privacy_masks, m)?)?;
    #[cfg(any(windows, target_os = "macos"))]
    m.add_function(wrap_pyfunction!(_cu_application, m)?)?;
    #[cfg(any(windows, target_os = "macos"))]
    m.add_function(wrap_pyfunction!(_cu_input_focus, m)?)?;
    #[cfg(windows)]
    m.add_function(wrap_pyfunction!(_cu_window_class, m)?)?;
    #[cfg(windows)]
    m.add_function(wrap_pyfunction!(_cu_input_stamp, m)?)?;
    #[cfg(any(windows, target_os = "macos"))]
    m.add_function(wrap_pyfunction!(_cu_editor_focus_at, m)?)?;
    m.add_function(wrap_pyfunction!(_cu_launch, m)?)?;
    #[cfg(any(windows, target_os = "macos"))]
    m.add_function(wrap_pyfunction!(_cu_cursor_run, m)?)?;
    #[cfg(target_os = "macos")]
    m.add_function(wrap_pyfunction!(_cu_cursor_window, m)?)?;
    m.add_class::<Stream>()
}
