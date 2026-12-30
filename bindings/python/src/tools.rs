//! `Registry`：发给模型的工具集 —— 内置工具 + **从 Python 注册的工具**（M3）。
//!
//! 注册进来的工具走核心的 `Registry::with_dynamic`：名字/描述/schema 由 Python 侧给
//!（`@pie.tool` 从函数签名 + 类型注解生成），调用体就是下面这段「往 Python 里再叫一次」。
//! 两条路（内置 / Python）在核心那边是同一条分发链，模型看不出区别。

use std::collections::HashMap;
use std::sync::Arc;

use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::PyDict;
use serde_json::Value;

use pie::tools::{self, CallFn, Registry, ToolError};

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
struct PendingTool(Py<PyAny>);

impl Drop for PendingTool {
    fn drop(&mut self) {
        Python::attach(|py| {
            let _ = self.0.call_method0(py, "cancel");
        });
    }
}

/// Python 工具返回值 → `ToolOutput`。
///
/// 与 `pyplugin` 宿主**同一套契约**（`docs/extension.md`「工具返回值」）：
///
/// - `str`：原样当正文（作者自己排 `header!` 块）；
/// - `dict`：`{"body": str, "header": {…}, "state": {…}}`，键都可选。头区由 Rust 渲染
///   （`header::render` 是唯一一份），`state` 落进会话槽（`meta["state"][<工具名>]`）。
///
/// 不认识的键直接报错 —— `{"bdy": …}` 静默忽略只会让人查半天。
fn result_of(raw: &Bound<'_, PyAny>, tool: &str, ctx: &tools::Ctx) -> PyResult<tools::ToolOutput> {
    if let Ok(text) = raw.extract::<String>() {
        return Ok(tools::ToolOutput::text(text));
    }
    let dict = raw.cast::<PyDict>().map_err(|_| {
        PyValueError::new_err(format!(
            "工具 {tool} 必须返回 str 或 dict（{{'body','header','state'}}），拿到 {}",
            raw.get_type()
                .name()
                .map(|n| n.to_string())
                .unwrap_or_default()
        ))
    })?;
    for key in dict.keys() {
        let key: String = key.extract()?;
        if !matches!(key.as_str(), "body" | "header" | "state") {
            return Err(PyValueError::new_err(format!(
                "工具 {tool} 返回 dict 里有不认识的键：{key:?}（只认 body / header / state）"
            )));
        }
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
        ctx.state.set(tool, value);
    }
    let mut headers = tools::Header::new();
    if let Some(Value::Object(map)) = header {
        headers.extend(map);
    }
    Ok(tools::ToolOutput {
        headers,
        body: tools::ToolBody {
            content: body,
            spill: None,
        },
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
    config: &pie::config::Config,
    value: Option<&Bound<'_, PyAny>>,
) -> PyResult<Registry> {
    let Some(value) = value else {
        return Ok(Registry::empty(config.tool_defaults()));
    };
    if let Ok(spec) = value.extract::<String>() {
        return Ok(pie_cu::tool::from_spec(
            Some(&spec),
            Registry::new(config.tool_defaults()),
        ));
    }
    if let Ok(reg) = value.cast::<PyRegistry>() {
        return Ok(reg.borrow().inner.clone());
    }
    Err(pyo3::exceptions::PyTypeError::new_err(
        "tools 收 None（无工具）/ 字符串（--tools 说明：\"\"=无、\"core\"=全量）/ pie.Registry",
    ))
}

pub(crate) fn configured_tools(config: &pie::config::Config) -> Registry {
    pie_cu::tool::from_spec(
        config.tools.spec_joined().as_deref(),
        Registry::new(config.tool_defaults()),
    )
}

#[pyclass(name = "Registry", module = "pie")]
pub struct PyRegistry {
    pub inner: Registry,
}

#[pymethods]
impl PyRegistry {
    /// 空注册表（自己往里 `register(...)`）。内置工具用 `builtins()`。
    #[new]
    fn new() -> Self {
        Self {
            inner: Registry::empty(HashMap::new()),
        }
    }

    /// 内置工具集（**默认四件**：read / edit / writ / bash），私有参数从配置的 `[tools.<名字>]` 段注入。
    ///
    /// 可选的 Python 工具需显式启用，如 `from_spec("core,exec,cu")`。
    #[staticmethod]
    fn builtins(config: &PyConfig) -> Self {
        Self {
            inner: Registry::new(config.inner.tool_defaults()),
        }
    }

    /// 按 `--tools` 那套说明裁剪：内置名启用该工具，其它名字当 shell 子命令白名单
    /// （`"read,ls,grep"` = read + 只允许 ls/grep 的 shell）。
    /// Python 工具由你自己 `register(...)` 加进来，所以这里只能裁内置那几件。
    #[staticmethod]
    #[pyo3(signature = (spec, config=None))]
    fn from_spec(spec: &str, config: Option<&PyConfig>) -> Self {
        let defaults = config.map(|c| c.inner.tool_defaults()).unwrap_or_default();
        Self {
            inner: pie_cu::tool::from_spec(Some(spec), Registry::new(defaults)),
        }
    }

    fn names(&self) -> Vec<String> {
        self.inner.names().iter().map(|n| n.to_string()).collect()
    }

    /// 发给模型的 `tools` 数组（OpenAI 线上形状），可直接拿去自查工具 schema。
    fn tool_specs(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        crate::to_py(py, &self.inner.tool_specs())
    }

    /// 注册一个 **Python 函数**当工具。
    ///
    /// 两种用法（都行）：
    ///   - `reg.register(pie.tool()(fn))`：传 `@pie.tool` 生成的封装（读它的
    ///     `.name` / `.description` / `.parameters` / `.handler`）；
    ///   - `reg.register(name="x", handler=fn, description="…", parameters={...})`：直接给零件。
    ///
    /// handler 可以是同步或异步的可调用对象，按关键字传参，最终返回 str 或 dict。
    /// 异步回合复用调用方的 asyncio 循环，同步回合为每次异步调用单独运行循环。
    /// 重名报 ValueError。工具异常以 [工具错误] 回给模型，回合继续。
    /// handler 里访问正在执行的同一个 Session 会报「session 正忙」。
    #[pyo3(signature = (tool=None, *, name=None, description=None, parameters=None, handler=None, system_note=None))]
    fn register(
        &mut self,
        py: Python<'_>,
        tool: Option<&Bound<'_, PyAny>>,
        name: Option<String>,
        description: Option<String>,
        parameters: Option<&Bound<'_, PyAny>>,
        handler: Option<Py<PyAny>>,
        system_note: Option<Py<PyAny>>,
    ) -> PyResult<()> {
        // ① 解析出四个零件（两种用法都收敛到这儿）
        let (name, description, parameters, handler) = match tool {
            Some(t) => (
                t.getattr("name")?.extract::<String>()?,
                t.getattr("description")?.extract::<String>()?,
                t.getattr("parameters")?,
                t.getattr("handler")?.unbind(),
            ),
            None => {
                let name = name.ok_or_else(|| {
                    PyValueError::new_err("register() 要么给 tool=，要么给 name= 与 handler=")
                })?;
                let handler = handler.ok_or_else(|| {
                    PyValueError::new_err("register() 要么给 tool=，也要么给 name= 与 handler=")
                })?;
                let parameters = match parameters {
                    Some(p) => p.clone(),
                    // 没给 schema 就按「无参数对象」发（模型至少知道有这么个工具）
                    None => PyDict::new(py).into_any(),
                };
                (name, description.unwrap_or_default(), parameters, handler)
            }
        };
        check_tool_name(&name)?;
        if self.inner.names().contains(&name.as_str()) {
            return Err(PyValueError::new_err(format!("工具已存在: {name}")));
        }
        // ② 两种注册方式最终都按 handler(**kwargs) 调用。
        let inject_ctx = py
            .import("pie._tool")?
            .getattr("_validate_handler")?
            .call1((&name, handler.bind(py)))?
            .extract::<bool>()?;
        let system_note = match (system_note, tool) {
            (None, Some(t)) if t.hasattr("system_note")? => t.getattr("system_note")?.extract()?,
            (note, _) => note,
        }
        .map(|n| python_note(py, n))
        .transpose()?;
        let parameters_json = crate::py_to_json(&parameters)?;

        // ③ 调用体：tokio 线程上 attach 回 GIL 调 Python（handler 按**关键字**传参）
        let handler_for_call = handler.clone_ref(py);
        let tool_name = name.clone();
        let call: CallFn = Arc::new(move |args: Value, ctx: tools::Ctx| {
            let handler = Python::attach(|py| handler_for_call.clone_ref(py));
            let tool_name = tool_name.clone();
            Box::pin(async move {
                let error = |e: PyErr| ToolError(e.to_string());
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
                    let (pending, coro) = Python::attach(|py| -> PyResult<_> {
                        let call = py
                            .import("pie._tool")?
                            .getattr("_ToolCall")?
                            .call1((raw,))?;
                        let coro = call.call_method0("run")?.unbind();
                        Ok((PendingTool(call.unbind()), coro))
                    })
                    .map_err(error)?;
                    let run = async move {
                        #[cfg(feature = "asyncio")]
                        if let Ok(locals) =
                            Python::attach(pyo3_async_runtimes::tokio::get_current_locals)
                        {
                            let fut = Python::attach(|py| {
                                pyo3_async_runtimes::into_future_with_locals(
                                    &locals,
                                    coro.into_bound(py),
                                )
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
                        .map_err(|e| ToolError(e.to_string()))?
                        .map_err(error)
                    };
                    let value = if let Some(cancel) = &ctx.cancel {
                        tokio::select! {
                            // 先提交协程，即使取消已就绪也由 PendingTool 通知任务清理。
                            biased;
                            result = run => result?,
                            _ = cancel.cancelled() => {
                                return Ok(tools::ToolOutput::text(pie::cancel::CANCEL_TEXT).cancelled());
                            }
                        }
                    } else {
                        run.await?
                    };
                    drop(pending);
                    value
                } else {
                    raw
                };
                Python::attach(|py| result_of(value.bind(py), &tool_name, &ctx)).map_err(error)
            })
        });

        // ④ 注册进核心（`with_dynamic` 要 self，所以先 clone 再换回）
        let reg = self
            .inner
            .clone()
            .with_dynamic(&name, &description, parameters_json, call);
        self.inner = match system_note {
            Some(note) => reg.with_system_note(&name, note),
            None => reg,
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
            .with_extension_note(name, python_note(py, system_note)?);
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
    let module = py.import("pie._tool")?;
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
