//! `Registry`：发给模型的工具集 —— 内置工具 + **从 Python 注册的工具**（M3）。
//!
//! 注册进来的工具走核心的 `Registry::dynamic`：名字/描述/schema 由 Python 侧给
//!（`@pie.op(tool=True)` 从函数签名 + 类型注解生成），调用体就是下面这段「往 Python 里再叫一次」。
//! 两条路（内置 / Python）在核心那边是同一条分发链，模型看不出区别。

use std::sync::Arc;

use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::PyDict;
use serde_json::Value;

use pie::tools::{self, CallFn, OpError, Registry};

use crate::config::PyConfig;

/// 工具名得是 `[A-Za-z0-9_-]{1,64}`：OpenAI 兼容端点对 `function.name` 有这条硬要求，
/// 注册期就拦下来（不然要等整轮请求 400 才知道）。
fn check_tool_name(name: &str) -> PyResult<()> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if ok {
        Ok(())
    } else {
        Err(PyValueError::new_err(format!(
            "非法的工具名 {name:?}：只能用 [A-Za-z0-9_-]、长度 1..=64（API 的 function.name 要求）"
        )))
    }
}

/// 外层 future 被取消时，pyo3 的接收端会被丢弃，Python 任务仍需显式取消。
struct PendingOp(Py<PyAny>);

impl Drop for PendingOp {
    fn drop(&mut self) {
        Python::attach(|py| {
            let _ = self.0.call_method0(py, "cancel");
        });
    }
}

/// Structured results retain all metadata and can be returned by a nested handler.
#[pyclass(name = "Output", module = "pie", frozen)]
pub struct PyOutput(pie::Output);

#[pymethods]
impl PyOutput {
    #[getter]
    fn status(&self) -> &'static str {
        self.0.status.label()
    }
    #[getter]
    fn timeout_secs(&self) -> Option<i64> {
        self.0.status.timeout_secs()
    }
    #[getter]
    fn content(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        crate::json_to_py(py, &self.0.content)
    }
    #[getter]
    fn headers(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        crate::to_py(py, &self.0.headers)
    }
    #[getter]
    fn spill(&self) -> Option<std::path::PathBuf> {
        self.0.spill.clone()
    }
    #[getter]
    fn attachments(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        crate::to_py(py, &self.0.attachments)
    }
    #[getter]
    fn previews(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        crate::to_py(py, &self.0.previews)
    }
}

pub(crate) fn output(py: Python<'_>, result: pie::OpResult) -> PyResult<Py<PyAny>> {
    let out = result.map_err(|e| crate::OpError::new_err(e.to_string()))?;
    if out.status != tools::Status::Success {
        let err = crate::OpError::new_err(out.to_text());
        err.value(py).setattr("status", out.status.label())?;
        err.value(py).setattr("output", PyOutput(out))?;
        return Err(err);
    }
    if out.headers.is_empty()
        && out.attachments.is_empty()
        && out.previews.is_empty()
        && out.spill.is_none()
    {
        return crate::json_to_py(py, &out.content);
    }
    Ok(Py::new(py, PyOutput(out))?.into_any())
}

/// Keep JSON values intact. The structured tool envelope requires a reserved key.
fn result_of(raw: &Bound<'_, PyAny>, tool: &str, ctx: &tools::Ctx) -> PyResult<tools::Output> {
    if let Ok(output) = raw.cast::<PyOutput>() {
        return Ok(output.get().0.clone());
    }
    let Ok(dict) = raw.cast::<PyDict>() else {
        return Ok(crate::py_to_json(raw)?.into());
    };
    if dict.is_empty()
        || !dict.keys().iter().all(|k| {
            matches!(
                k.extract::<String>().as_deref(),
                Ok("body" | "header" | "state")
            )
        })
    {
        return Ok(crate::py_to_json(raw)?.into());
    }
    let field = |name: &str| -> PyResult<Option<Bound<'_, PyAny>>> {
        Ok(match dict.get_item(name)? {
            Some(v) if !v.is_none() => Some(v),
            _ => None,
        })
    };
    let body = match field("body")? {
        Some(v) => v.extract::<String>()?,
        None => String::new(),
    };
    let header = match field("header")? {
        Some(v) => {
            let value = crate::py_to_json(&v)?;
            if !value.is_object() {
                return Err(PyValueError::new_err(format!(
                    "工具 {tool} 的 header 必须是 dict"
                )));
            }
            Some(value)
        }
        None => None,
    };
    if let Some(state) = field("state")? {
        let value = crate::py_to_json(&state)?;
        if !value.is_object() {
            return Err(PyValueError::new_err(format!(
                "工具 {tool} 的 state 必须是 dict"
            )));
        }
        for (key, item) in value.as_object().unwrap() {
            ctx.state.insert(key, item.clone());
        }
    }
    let mut headers = tools::Header::new();
    if let Some(Value::Object(map)) = header {
        headers.extend(map);
    }
    Ok(tools::Output {
        headers,
        content: (body).into(),
        spill: None,
        attachments: Vec::new(),
        previews: Vec::new(),
        status: tools::Status::Success,
    })
}

/// `tools(..)` 的入参 → 一张 `Registry`（`Pie.tools` / `Chat.tools` / `Batch.tools` 共用）。
///
/// - `None`（不给）→ **一个工具都没有**（`Registry()` 的语义）；
/// - `str` → 按 `--tools` 那套说明裁：`""` = 无工具、`"core"` = 全量、其余按名字；
/// - `pie.Registry` → 原样。
pub(crate) fn registry_from_py(
    pie: &pie::Pie,
    value: Option<&Bound<'_, PyAny>>,
) -> PyResult<Registry> {
    let Some(value) = value else {
        return Ok(Registry::empty(pie.config.tool_defaults()));
    };
    if let Ok(spec) = value.extract::<String>() {
        return selected_tools(Some(&spec), &pie.config, &pie.storage);
    }
    if let Ok(reg) = value.cast::<PyRegistry>() {
        return Ok(reg.borrow().inner.clone());
    }
    Err(pyo3::exceptions::PyTypeError::new_err(
        "tools 收 None（无工具）/ 字符串（--tools 说明：\"\"=无、\"core\"=全量）/ pie.Registry",
    ))
}

pub(crate) fn selected_tools(
    spec: Option<&str>,
    config: &pie::Config,
    storage: &pie::Storage,
) -> PyResult<Registry> {
    let dirs = storage.extension_dirs();
    let mut registry =
        pie::extensions::install_tools(Registry::builtins(config.tool_defaults()), &dirs);
    Python::attach(|py| -> PyResult<()> {
        let module = py.import("pie._extensions")?;
        for path in module.getattr("discover")?.call1((dirs,))?.try_iter()? {
            let path = path?.extract::<std::path::PathBuf>()?;
            let extension = PyRegistry::load(py, path.clone())?;
            registry
                .merge(extension.inner)
                .map_err(|e| PyValueError::new_err(format!("{}: {e}", path.display())))?;
        }
        Ok(())
    })?;
    if let Some(spec) = spec {
        let mut selected = pie_cu::tool::for_spec(registry, Some(spec), config.mcp.spec.as_deref())
            .and_then(|r| pie::tools::tools_from_spec(Some(spec), r))
            .map_err(PyValueError::new_err)?;
        if let Some(exports) = &config.mcp.spec {
            selected
                .filter("mcp", exports)
                .map_err(PyValueError::new_err)?;
        }
        return Ok(selected);
    }
    let spec = config.expose.spec();
    let registry = pie_cu::tool::configured(registry, spec.as_deref(), config)
        .and_then(|registry| pie::tools::tools_from_spec(spec.as_deref(), registry))
        .map_err(PyValueError::new_err)?;
    Python::attach(|py| py.detach(|| pie::mcp::install(registry, config)))
        .map_err(PyValueError::new_err)
}

#[pyclass(name = "Registry", module = "pie")]
pub struct PyRegistry {
    pub inner: Registry,
}

#[pymethods]
impl PyRegistry {
    /// 空注册表（自己往里 `register(...)`）。内置工具用 `builtins()`。
    #[new]
    #[pyo3(signature=(name=None))]
    fn new(name: Option<&str>) -> PyResult<Self> {
        if let Some(name) = name {
            check_tool_name(name)?;
        }
        Ok(Self {
            inner: name.map(Registry::new).unwrap_or_default(),
        })
    }
    #[getter]
    fn name(&self) -> Option<&str> {
        self.inner.namespace()
    }
    #[staticmethod]
    fn load(py: Python<'_>, path: std::path::PathBuf) -> PyResult<Self> {
        let registry = py
            .import("pie._extensions")?
            .getattr("load")?
            .call1((path,))?;
        Ok(Self {
            inner: registry.extract::<PyRef<Self>>()?.inner.clone(),
        })
    }
    /// Serve only this registry's MCP exports over stdio until the client disconnects.
    #[pyo3(signature = (config=None))]
    fn serve(&self, py: Python<'_>, config: Option<&PyConfig>) -> PyResult<()> {
        let (core_config, storage) = PyConfig::resolve(config)?;
        let mut registry = self.inner.clone();
        registry
            .filter("tool", &[])
            .map_err(PyValueError::new_err)?;
        let llm = pie::llm::LlmClient::new(&core_config).map_err(crate::pie_error)?;
        let host = pie::Attach::Temp
            .open(pie::Host::Inline, &core_config, &storage, llm, registry)
            .map_err(crate::pie_error)?;
        py.detach(|| crate::runtime().block_on(pie::mcp::serve(host)))
            .map_err(crate::pie_error)
    }
    fn merge(&mut self, other: &Self) -> PyResult<()> {
        self.inner
            .merge(other.inner.clone())
            .map_err(PyValueError::new_err)
    }
    fn exports(&self, kind: &str) -> std::collections::BTreeMap<String, String> {
        self.inner
            .operations()
            .filter_map(|r| Some((r.alias(kind)?, r.name().into())))
            .collect()
    }
    #[getter]
    fn op(slf: Py<Self>, py: Python<'_>) -> PyResult<Py<PyAny>> {
        decorator(py, slf, "_bound", None)
    }
    fn on(slf: Py<Self>, py: Python<'_>, topic: &str) -> PyResult<Py<PyAny>> {
        decorator(py, slf, "_listen", Some(topic))
    }
    fn _listen(&mut self, topic: &str, handler: Py<PyAny>) -> PyResult<()> {
        self.inner
            .on(topic, crate::event::listener(handler))
            .map_err(PyValueError::new_err)
    }

    /// 内置工具集（**默认四件**：read / edit / writ / bash），私有参数从配置的 `[tools.<名字>]` 段注入。
    ///
    /// 可选的 Python 工具需显式启用，如 `from_spec("core,exec,cu")`。
    #[staticmethod]
    fn builtins(config: &PyConfig) -> Self {
        Self {
            inner: Registry::builtins(config.inner.tool_defaults()),
        }
    }

    /// 按 `--tools` 那套说明裁剪：内置名启用该工具，其它名字当 shell 子命令白名单
    /// （`"read,ls,grep"` = read + 只允许 ls/grep 的 shell）。
    /// 先加载扩展，再应用显式筛选，不连接配置中的 MCP 服务。
    #[staticmethod]
    #[pyo3(signature = (spec, config=None))]
    fn from_spec(spec: &str, config: Option<&PyConfig>) -> PyResult<Self> {
        Ok(Self {
            inner: match config {
                Some(config) => selected_tools(Some(spec), &config.inner, &config.storage)?,
                None => selected_tools(
                    Some(spec),
                    &pie::Config::default(),
                    &pie::Storage::default(),
                )?,
            },
        })
    }

    fn names(&self) -> Vec<String> {
        self.inner.names().iter().map(|n| n.to_string()).collect()
    }

    /// Model tools by default, or the MCP tools/list entries for this registry.
    #[pyo3(signature = (kind="tool"))]
    fn specs(&self, py: Python<'_>, kind: &str) -> PyResult<Py<PyAny>> {
        match kind {
            "tool" => crate::to_py(py, &self.inner.specs()),
            "mcp" => {
                let specs: Vec<_> = self
                    .inner
                    .operations()
                    .filter_map(|reg| {
                        let name = reg.alias("mcp")?;
                        Some(serde_json::json!({
                            "name": name,
                            "description": reg.definition.description,
                            "inputSchema": reg.definition.parameters,
                        }))
                    })
                    .collect();
                crate::to_py(py, &specs)
            }
            _ => Err(PyValueError::new_err(format!("未知工具出口: {kind}"))),
        }
    }

    #[pyo3(signature = (declaration=None, *, name=None, description=None, parameters=None, handler=None, system_note=None, **exports))]
    fn register(
        &mut self,
        py: Python<'_>,
        declaration: Option<&Bound<'_, PyAny>>,
        name: Option<String>,
        description: Option<String>,
        parameters: Option<&Bound<'_, PyAny>>,
        handler: Option<Py<PyAny>>,
        system_note: Option<Py<PyAny>>,
        exports: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<()> {
        let module = py.import("pie._op")?;
        let mut options = tools::Exports::new();
        let mut merge = |values: &Bound<'_, PyDict>| -> PyResult<()> {
            for (k, v) in values.iter() {
                let k = k.extract::<String>()?;
                if !matches!(k.as_str(), "tool" | "mcp" | "command") {
                    return Err(PyValueError::new_err(format!("未知出口: {k}")));
                }
                let e = match crate::py_to_json(&v)? {
                    Value::Bool(false) => {
                        options.remove(&k);
                        continue;
                    }
                    Value::Bool(true) => tools::Export::Default,
                    Value::String(a) if !a.trim().is_empty() => tools::Export::Alias(a),
                    _ => return Err(PyValueError::new_err(format!("无效出口: {k}"))),
                };
                options.insert(k, e);
            }
            Ok(())
        };
        let declaration = if let Some(d) = declaration {
            if handler.is_some() {
                return Err(PyValueError::new_err("重复 handler"));
            }
            d.clone()
        } else {
            let h = handler.ok_or_else(|| PyValueError::new_err("缺少 handler"))?;
            let n = name
                .as_deref()
                .ok_or_else(|| PyValueError::new_err("缺少 name"))?;
            module
                .getattr("_validate_handler")?
                .call1((n, h.bind(py)))?;
            module.getattr("op")?.call1((n,))?.call1((h,))?
        };
        merge(declaration.getattr("exports")?.cast::<PyDict>()?)?;
        if let Some(values) = exports {
            merge(values)?;
        }
        let name = name.unwrap_or(declaration.getattr("name")?.extract()?);
        let description = description.unwrap_or(declaration.getattr("description")?.extract()?);
        let parameters = parameters
            .cloned()
            .unwrap_or(declaration.getattr("parameters")?);
        let handler = declaration.getattr("handler")?.unbind();
        check_tool_name(&name)?;
        if self.inner.operation(&name).is_some() {
            return Err(PyValueError::new_err(format!("工具已存在: {name}")));
        }
        let inject_ctx = py
            .import("pie._op")?
            .getattr("_validate_handler")?
            .call1((&name, handler.bind(py)))?
            .extract::<bool>()?;
        let system_note = system_note
            .or(declaration.getattr("system_note")?.extract()?)
            .map(|n| python_note(py, n))
            .transpose()?;
        let parameters_json = crate::py_to_json(&parameters)?;

        // ③ 调用体：tokio 线程上 attach 回 GIL 调 Python（handler 按**关键字**传参）
        let handler_for_call = handler.clone_ref(py);

        let call: CallFn = Arc::new(move |args: Value, ctx: tools::Ctx| {
            let handler = Python::attach(|py| handler_for_call.clone_ref(py));
            let tool_name = ctx.call.name.clone();
            Box::pin(async move {
                let error = |e: PyErr| OpError(e.to_string());
                let (raw, awaitable) = Python::attach(|py| -> PyResult<_> {
                    let kwargs = PyDict::new(py);
                    let map = args
                        .as_object()
                        .ok_or_else(|| PyValueError::new_err("工具参数必须是 JSON 对象"))?;
                    for (key, value) in map {
                        kwargs.set_item(key, crate::json_to_py(py, value)?)?;
                    }
                    let raw = if inject_ctx {
                        handler
                            .bind(py)
                            .call((crate::event::PyCtx(ctx.clone()),), Some(&kwargs))?
                    } else {
                        handler.bind(py).call((), Some(&kwargs))?
                    };
                    // 按实际返回值判断，兼容异步 __call__ 和返回协程的普通包装函数。
                    let awaitable = !raw.is_instance_of::<pyo3::types::PyString>()
                        && !raw.is_instance_of::<PyDict>()
                        && py
                            .import("inspect")?
                            .call_method1("isawaitable", (&raw,))?
                            .is_truthy()?;
                    Ok((raw.unbind(), awaitable))
                })
                .map_err(error)?;
                let value = if awaitable {
                    let run = await_python(raw);
                    let value = if let Some(cancel) = &ctx.cancel {
                        tokio::select! {
                            // 先提交协程，即使取消已就绪也由 PendingOp 通知任务清理。
                            biased;
                            result = run => result?,
                            _ = cancel.cancelled() => {
                                return Ok(tools::Output::text(pie::cancel::CANCEL_TEXT).cancelled());
                            }
                        }
                    } else {
                        run.await?
                    };

                    value
                } else {
                    raw
                };
                Python::attach(|py| result_of(value.bind(py), &tool_name, &ctx)).map_err(error)
            })
        });

        let mut reg = self.inner.clone();
        let canonical = reg
            .define(&name, &description, parameters_json, call, options)
            .map_err(PyValueError::new_err)?;
        self.inner = if let Some(note) = system_note {
            reg.note(&canonical, note)
        } else {
            reg
        };
        Ok(())
    }

    fn register_extension_note(
        &mut self,
        py: Python<'_>,
        name: &str,
        system_note: Py<PyAny>,
    ) -> PyResult<()> {
        if name.trim().is_empty() {
            return Err(PyValueError::new_err("extension name cannot be empty"));
        }
        self.inner = self
            .inner
            .clone()
            .extension_note(name, python_note(py, system_note)?);
        Ok(())
    }

    fn __repr__(&self) -> String {
        format!("<pie.Registry {:?}>", self.inner.names())
    }
}

fn python_note(py: Python<'_>, note: Py<PyAny>) -> PyResult<tools::SystemNote> {
    if let Ok(text) = note.extract::<String>(py) {
        return Ok(Arc::new(move |_| Some(text.clone())));
    }
    let module = py.import("pie._op")?;
    module.call_method1("_validate_system_note", (note.bind(py),))?;
    let render = module.getattr("_render_system_note")?.unbind();
    Ok(Arc::new(move |ctx| {
        Python::attach(|py| {
            let result = (|| -> PyResult<Option<String>> {
                let d = PyDict::new(py);
                d.set_item("name", ctx.name)?;
                d.set_item("cwd", ctx.cwd.to_string_lossy().as_ref())?;
                render.bind(py).call1((note.bind(py), d))?.extract()
            })();
            result.unwrap_or_else(|e| {
                e.print(py);
                None
            })
        })
    }))
}

fn decorator(
    py: Python<'_>,
    registry: Py<PyRegistry>,
    name: &str,
    arg: Option<&str>,
) -> PyResult<Py<PyAny>> {
    let f = py.import("pie._op")?.getattr(name)?;
    let partial = py.import("functools")?.getattr("partial")?;
    Ok(match arg {
        None => partial.call1((f, registry))?,
        Some(topic) => partial.call1((f, registry, topic))?,
    }
    .unbind())
}
pub(crate) async fn await_python(raw: Py<PyAny>) -> Result<Py<PyAny>, OpError> {
    let error = |e: PyErr| OpError(e.to_string());
    let (pending, coro) = Python::attach(|py| -> PyResult<_> {
        let call = py.import("pie._op")?.getattr("_OpCall")?.call1((raw,))?;
        let coro = call.call_method0("run")?.unbind();
        Ok((PendingOp(call.unbind()), coro))
    })
    .map_err(error)?;
    let run = async move {
        #[cfg(feature = "asyncio")]
        if let Ok(locals) = Python::attach(pyo3_async_runtimes::tokio::get_current_locals) {
            let fut = Python::attach(|py| {
                pyo3_async_runtimes::into_future_with_locals(&locals, coro.into_bound(py))
            })
            .map_err(error)?;
            return fut.await.map_err(error);
        }
        // turn() 没有调用方循环。不能在 Tokio 的工作线程上阻塞跑 asyncio。
        tokio::task::spawn_blocking(move || {
            Python::attach(|py| {
                py.import("asyncio")?
                    .call_method1("run", (coro,))
                    .map(Bound::unbind)
            })
        })
        .await
        .map_err(|e| OpError(e.to_string()))?
        .map_err(error)
    };

    let value = run.await;
    drop(pending);
    value
}
