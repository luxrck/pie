//! `Session` / `Cancel`：会话与回合循环。
//!
//! # 回合怎么跑（这是整个绑定最要紧的一段）
//!
//! `Session::aturn` 是 async 且要推事件。为了**不在 tokio 线程里跑 Python 代码**（那需要跨线程
//! attach GIL、回调抛异常还要跨 FFI 边界处理），这里：
//!
//! 1. 把整个回合 `spawn` 到进程级 runtime 上，`on_event` 只往 `mpsc` 推 `TurnEvent`；
//! 2. **调用线程**（持有 GIL）循环 `py.detach(|| rx.recv())` —— 等事件时释放 GIL，
//!    拿到事件后回 GIL 调用户回调；
//! 3. 所有 sender drop（回合结束）→ `recv` 返回 `Err` → 收尾 `block_on(handle)` 取最终答复。
//!
//! 代价与约定：
//!   - 会话被回合**独占**（`tokio::sync::Mutex`）：回合期间别的调用拿到 `RuntimeError("session 正忙")`，
//!     而不是排队等死锁 —— 尤其**回调里不要碰同一个 Session**。
//!   - 回调抛异常 → 记下来，等回合跑完再抛回去（不会把回合打断在半路，历史也不会写坏）。
//!   - 想中途停：别的线程调 `s.stop()`，或外部持一个 `Cancel` 传进来。

use std::path::Path;
use std::sync::Mutex as StdMutex;
use std::sync::mpsc;

use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::PyDict;
use serde_json::Value;
use tokio::sync::Mutex as TokioMutex;

use pie::cancel::Cancel;
use pie::context::CompactMode;
use pie::event::{Event, EventBus, Subscription};
use pie::session::Session as CoreSession;

use crate::config::PyConfig;
use crate::llm::PyLlmClient;
use crate::tools::PyRegistry;
use crate::{busy_error, llm_error, pie_error};

/// 一个回合的输入：一句话，或一批现成消息（`str | [{role, content}, …]`）。
///
/// 对应核心的两个入口：`Session::aturn(text)` / `Session::aturn_messages(msgs)`
/// （后者才吃开头的 `system` → 换 system prompt）。
pub(crate) enum TurnIn {
    Text(String),
    Messages(Vec<pie::llm::Message>),
}

fn turn_in_from_py(value: &Bound<'_, PyAny>) -> PyResult<TurnIn> {
    if let Ok(text) = value.extract::<String>() {
        return Ok(TurnIn::Text(text));
    }
    Ok(TurnIn::Messages(crate::batch::messages_from_py(value)?))
}

// ---------------------------------------------------------------- Cancel

/// 取消信号（独立的东西，不绑定任何会话）：可从别的线程发信号。
///
/// 注意：`Session` 自己有取消信号（`Session.stop()` 就够用），**这个类不需要传给它**。
#[pyclass(name = "Cancel", module = "pie")]
pub struct PyCancel(pub(crate) Cancel);

#[pymethods]
impl PyCancel {
    #[new]
    fn new() -> Self {
        Self(Cancel::new())
    }

    /// 请求停止（幂等）：模型请求会断开、shell 会杀掉整个进程组。
    fn cancel(&self) {
        self.0.cancel();
    }

    /// 取消信号是否已触发（**查询**；`cancelled` 在 Rust 侧专指「等到取消为止」）。
    #[getter]
    fn is_cancelled(&self) -> bool {
        self.0.is_cancelled()
    }

    fn __repr__(&self) -> String {
        format!("<pie.Cancel cancelled={}>", self.0.is_cancelled())
    }
}

/// `Session.on(..)` 的返回值：**退订凭据**。
///
/// ⚠ **要留着它**：一被回收（或 `.close()`）就自动退订，之后就再也收不到事件了。
#[pyclass(name = "Subscription", module = "pie")]
pub struct PySubscription {
    pub(crate) inner: StdMutex<Option<Subscription>>,
}

#[pymethods]
impl PySubscription {
    /// 退订（幂等）。之后不再收到任何事件。
    fn close(&self) {
        // Pie.on 返回非拥有句柄，单独 drop 它不会解绑。
        let sub = self.inner.lock().ok().and_then(|mut slot| slot.take());
        if let Some(sub) = sub {
            sub.close();
        }
    }

    /// 已经退订了吗？
    #[getter]
    fn closed(&self) -> bool {
        self.inner.lock().map(|s| s.is_none()).unwrap_or(true)
    }

    fn __repr__(&self) -> String {
        format!("<pie.Subscription closed={}>", self.closed())
    }
}

// ---------------------------------------------------------------- Session

#[pyclass(name = "Session", module = "pie")]
pub struct PySession {
    inner: std::sync::Arc<TokioMutex<CoreSession>>,
    /// 会话文件路径（构造后就固定；单拎出来是为了不为了读个路径去抢锁）。
    path: String,
    /// 当前回合的取消句柄（`CoreSession::cancel_handle`，回合外拿；`Cancel` 内部是 `Arc`，克隆即共享）——
    /// 回合跑着时 `inner` 被锁住，`stop()` 只能靠这份句柄去中断。
    cancel: Cancel,
    /// 事件出口句柄（`CoreSession::bus_handle`，构造时拿）——`on()` 靠它订阅，
    /// 于是**不必抢会话锁**（回合跑着时锁在任务手里）。
    bus: EventBus,
    /// `asyncio` 入口登记的事件队列（`aturn` 用；`events()` 读它）。
    #[cfg(feature = "asyncio")]
    events_queue: StdMutex<Option<Py<PyAny>>>,
}

impl PySession {
    pub(crate) fn wrap(session: CoreSession) -> Self {
        Self {
            path: session.path.display().to_string(),
            // 取消 / 事件出口句柄要在 `session` 被移进 `Arc` 之前取（字段按书写顺序求值）
            cancel: session.cancel_handle(),
            bus: session.bus_handle(),
            inner: std::sync::Arc::new(TokioMutex::new(session)),
            #[cfg(feature = "asyncio")]
            events_queue: StdMutex::new(None),
        }
    }

    /// 拿会话锁：**忙就报错，不排队**（排队会在「回调里调同一个 session」时死锁）。
    fn lock(&self) -> PyResult<tokio::sync::MutexGuard<'_, CoreSession>> {
        self.inner.try_lock().map_err(|_| busy_error())
    }

    fn build(
        config: &PyConfig,
        llm: &PyLlmClient,
        tools: &PyRegistry,
    ) -> (
        pie::config::Config,
        pie::llm::LlmClient,
        pie::tools::Registry,
    ) {
        (config.inner.clone(), llm.inner.clone(), tools.inner.clone())
    }
}

#[pymethods]
impl PySession {
    /// 新建会话：`dir` 给了就落在那儿（**原样**）；`None` → `<数据根>/sessions/chat-<时间戳>`。
    /// 想要 `<数据根>/sessions/<名字>` 就传 `pie.session_dir("名字")`。
    ///
    /// `parent` 给父会话 id → 写进 `header.parent`：`sessions -l` 与 `-r` 会跳过它
    /// （工具开的**子会话**与主会话平级，但不该抢 `-r`、也不该出现在列表里）。
    #[staticmethod]
    #[pyo3(signature = (config, llm, tools, dir=None, parent=None))]
    fn new(
        config: &PyConfig,
        llm: &PyLlmClient,
        tools: &PyRegistry,
        dir: Option<std::path::PathBuf>,
        parent: Option<&str>,
    ) -> Self {
        let (core_config, llm, tools) = Self::build(config, llm, tools);
        let mut session = CoreSession::new(&core_config, dir.as_deref(), llm, tools);
        // 父会话 id 的**真相是 header**（`-r` / `sessions -l` 都读它）
        session.journal.header.parent = parent.map(|p| pie::entry::Parent {
            session: p.to_string(),
        });
        Self::wrap(session)
    }

    /// 临时会话：**不落盘、不写压缩 manifest**（一次性任务 / notebook / 服务用）。
    #[staticmethod]
    fn ephemeral(config: &PyConfig, llm: &PyLlmClient, tools: &PyRegistry) -> Self {
        let (core_config, llm, tools) = Self::build(config, llm, tools);
        Self::wrap(CoreSession::staging(&core_config, llm, tools))
    }

    /// 从会话**目录**恢复（`path` = `<数据根>/sessions/<id>/`，必须有 `meta.json` + `messages.jsonl`）。
    #[staticmethod]
    fn load(
        path: &str,
        config: &PyConfig,
        llm: &PyLlmClient,
        tools: &PyRegistry,
    ) -> PyResult<Self> {
        let (core_config, llm, tools) = Self::build(config, llm, tools);
        CoreSession::load(Path::new(path), &core_config, llm, tools)
            .map(Self::wrap)
            .map_err(pie_error)
    }

    /// **打开一个会话目录**（= Rust `Session::open`）：已有会话就载入，没有就新建。
    #[staticmethod]
    fn open(
        path: &str,
        config: &PyConfig,
        llm: &PyLlmClient,
        tools: &PyRegistry,
    ) -> PyResult<Self> {
        let (core_config, llm, tools) = Self::build(config, llm, tools);
        CoreSession::open(Path::new(path), &core_config, llm, tools)
            .map(Self::wrap)
            .map_err(pie_error)
    }

    // ------------------------------------------------------------ 读

    #[getter]
    fn path(&self) -> &str {
        &self.path
    }

    /// 历史（**dict 列表**，字段名与 JSONL 落盘一致，含压缩元数据）。
    #[getter]
    fn messages(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let guard = self.lock()?;
        crate::to_py(py, &guard.messages)
    }

    /// 完整转录：把压缩指针（工具级落盘全文、轮次级/会话级摘要）展开成原始消息。
    #[getter]
    fn history(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let guard = self.lock()?;
        crate::to_py(py, &guard.history())
    }

    /// 用量（`prompt_tokens` / `completion_tokens` / `calls` …；token 是最近一次上报值，`calls` 累加）。
    #[getter]
    fn usage(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let guard = self.lock()?;
        crate::to_py(py, &guard.usage)
    }

    #[getter]
    fn title(&self) -> PyResult<Option<String>> {
        Ok(self.lock()?.title.clone())
    }

    #[getter]
    fn turn_count(&self) -> PyResult<usize> {
        Ok(self.lock()?.turn_count)
    }

    /// 一行摘要（`n 轮历史，m 次请求`）。
    fn summary(&self) -> PyResult<String> {
        Ok(self.lock()?.summary())
    }

    /// `/stat` 那段文本报告。
    fn usage_report(&self) -> PyResult<String> {
        Ok(self.lock()?.usage_report())
    }

    /// `/clear`：把当前窗口归档成**窗口块**（会话目录的 `windows/`）后开新窗口，
    /// 返回手上的窗口块总数。历史不丢——原文留在块里，可经指针回查（`history` 能展开）。
    fn clear_window(&self) -> PyResult<usize> {
        Ok(self.lock()?.clear_window()?)
    }

    /// 当前配置的**快照**（`pie.Config`）。
    ///
    /// ⚠ 是副本：改它**不影响**会话（会话持有自己那份）。要改会话的配置用
    /// `model()` / `reasoning_effort()`，或建会话时把配置传进去。
    #[getter]
    fn config(&self) -> PyResult<crate::config::PyConfig> {
        Ok(crate::config::PyConfig {
            inner: self.lock()?.config.clone(),
        })
    }

    /// 切模型：改这份会话的配置 + 同步客户端实例（**不写配置文件**）。
    fn model(&self, name: &str) -> PyResult<()> {
        self.lock()?.model(name);
        Ok(())
    }

    /// 切思考深度（`level` 与 `Config.reasoning_effort` 同口径：`none`/`low`/`high`/`max`…；**不写配置文件**）。
    fn reasoning_effort(&self, level: &str) -> PyResult<()> {
        self.lock()?.reasoning_effort(level);
        Ok(())
    }

    /// 换这条会话的工作目录（工具目录 + 提示词最深一层）；**不搬家**（会话目录不动）。
    ///
    /// 目录真变了会广播 ``cwd_changed``（``{"type": "cwd_changed", "to": …}``）——
    /// 与 CLI 的 ``/cd`` 不一样：这里**会重拼提示词**（``Pie.cwd`` 同一个口径）。
    fn cwd(&self, path: &str) -> PyResult<()> {
        self.lock()?.set_cwd(Path::new(path));
        Ok(())
    }

    /// 追加一条 **assistant** 消息（纯文本、无工具调用）——给嵌入方补历史用。
    ///
    /// 例：模型这一轮什么都没改，就在历史里补一条 assistant 再跑一个 `aturn`（user 提醒），
    /// 让对话读起来是一次真实往来。
    /// 补一条 **user** 消息（= Rust `Session::push_user`）：嵌入方拼历史用，不触发请求。
    fn push_user(&self, text: &str) -> PyResult<()> {
        let mut guard = self.lock()?;
        guard.push_user(text);
        Ok(())
    }

    /// 上一回合是不是「问了还没答」（= Rust `Session::has_pending_turn`）。
    fn has_pending_turn(&self) -> PyResult<bool> {
        Ok(self.lock()?.has_pending_turn())
    }

    /// 这条会话落不落盘（= Rust `Session::is_durable`）。
    fn is_durable(&self) -> PyResult<bool> {
        Ok(self.lock()?.is_durable())
    }

    /// 换工具集（= Rust `Session::tools`）：之后的回合用这套。
    fn tools(&self, tools: &crate::PyRegistry) -> PyResult<()> {
        let mut guard = self.lock()?;
        guard.tools(tools.inner.clone());
        Ok(())
    }

    /// 旧名（= `tools(..)`）。
    fn set_tools(&self, tools: &crate::PyRegistry) -> PyResult<()> {
        self.tools(tools)
    }

    /// **API 形状**的消息（去掉压缩元数据）——存档 / 喂给别的模型用；
    /// `messages` 给的是原始 dict（含 `compaction` 那类压缩元数据）。
    #[getter]
    fn api_messages(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let guard = self.lock()?;
        let values: Vec<Value> = guard.messages.iter().map(|m| m.to_api()).collect();
        crate::json_to_py(py, &Value::Array(values))
    }

    /// 压缩历史（`meta.json` 里 `compaction_events` 的每条事件，dict 列表）。
    fn compaction_events(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let guard = self.lock()?;
        crate::to_py(py, &guard.compaction.events)
    }

    // ------------------------------------------------------------ 写

    /// 落盘（`~/.pie/sessions/<名字>/`：`meta.json` + `messages.jsonl`，与 CLI 同格式）。
    fn save(&self) -> PyResult<()> {
        self.lock()?.save().map_err(pie_error)
    }

    /// 手动压缩：`mode` ∈ `auto`（工具级+轮次级）/ `tools` / `turns`。返回统计 dict。
    #[pyo3(signature = (mode="auto"))]
    fn compact(&self, py: Python<'_>, mode: &str) -> PyResult<Py<PyAny>> {
        let mode = match mode {
            "auto" => CompactMode::Auto,
            "tools" => CompactMode::Tools,
            "turns" => CompactMode::Turns,
            other => {
                return Err(PyValueError::new_err(format!(
                    "未知压缩模式: {other}（可用 auto / tools / turns）"
                )));
            }
        };
        let mut guard = self.lock()?;
        let stats = guard.compact(mode);
        // `CompactStats` 没实现 Serialize（核心侧只内部用）→ 在这儿手工拼 dict。
        let dict = PyDict::new(py);
        dict.set_item("turns", stats.turns)?;
        dict.set_item("tools", stats.tools)?;
        dict.set_item("skipped", stats.skipped)?;
        Ok(dict.into_any().unbind())
    }

    /// 请求取消当前回合（= Rust `Session::cancel`；别的线程调也行）。返回是否真的发出了取消。
    fn cancel(&self) -> bool {
        // 空闲时（拿得到锁）别乱按 —— 没回合在跑就返回 false（Rust 的 `cancel()` 不看这个）
        if self.inner.try_lock().is_ok() {
            return false;
        }
        self.cancel.cancel();
        true
    }

    /// 旧名（= `cancel()`）。
    fn stop(&self) -> bool {
        self.cancel()
    }

    fn observe(&self, kind: &str, callback: Py<PyAny>) -> PyResult<crate::session::PySubscription> {
        let sub = self
            .bus
            .observe(kind, crate::event::observer(callback))
            .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))?;
        Ok(crate::session::PySubscription {
            inner: std::sync::Mutex::new(Some(sub)),
        })
    }

    fn hook(&self, kind: &str, callback: Py<PyAny>) -> PyResult<crate::session::PySubscription> {
        let sub = self
            .bus
            .hook(kind, crate::event::hook(callback))
            .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))?;
        Ok(crate::session::PySubscription {
            inner: std::sync::Mutex::new(Some(sub)),
        })
    }

    /// **跨回合订阅本会话的事件**：`on(kind, callback)`，回调收到 [`crate::event::PyEvent`]。
    ///
    /// `kind` = **事件名**（清单见 `pie.event_names()`，别在这里手抄），`"*"` = 全部。
    ///
    /// **回调能三件事**（白名单只在 `tool_call` 上）：
    ///   - **观察**：`ev.kind` / `ev.data`（dict）/ `ev["arguments"]` …；
    ///   - **修改**：`ev.data["arguments"]["command"] = …` 或 `ev.set_data({...})`（执行的就是改后的）；
    ///   - **否决**：返回一个字符串（理由）—— 只对 `tool_call` 有含义，改动会被丢弃（拒绝优先）。
    ///
    /// 回调抛异常 / 返回别的东西 = 当通过（打 traceback）。与 `turn(on_event=…)` 的区别：
    /// 那个只在**这一次回合**有效，且是**纯观察**（`set_data` 无效）；`on` 一直有效，直到你把
    /// 返回的 [`PySubscription`] 丢掉（或 `.close()`）。
    ///
    /// ⚠ **必须留着返回值**：`session.on(cb)` 的返回值被回收 = 自动退订（`session.on(cb);` 这种
    /// 丢掉写法只能收到零个事件）。
    ///
    /// ⚠ 回调跑在**发事件那条线程**上（回合期间是 Rust 侧的 worker 线程）⇒
    /// ① 回调里**别阻塞**（会拖慢回合）；② 回调里**别碰同一个 Session**（回合正占着它）；
    /// ③ 回调抛异常**不会**传回调用方（`send` 无返回值），会打到 stderr——事件是旁路，不该带崩回合。
    fn on(&self, kind: &str, callback: Py<PyAny>) -> PySubscription {
        let sub = self.bus.on(kind, move |event: &mut Event| {
            // 监听者是「发事件方」调用的，所以得现取 GIL（回到 Python 才能调回调）。
            let outcome = Python::attach(|py| -> PyResult<Option<String>> {
                let handle = crate::event::PyEvent::new(py, event, false)?;
                let state = handle.state();
                let obj = Py::new(py, handle)?;
                let reply = callback.call1(py, (obj,))?;
                // 回话：`None` = 通过（把 dict 里改的写回去）；`str` = 否决（改动丢弃，拒绝优先）。
                if reply.is_none(py) {
                    crate::event::apply(py, &state, event)?;
                    return Ok(None);
                }
                match reply.extract::<String>(py) {
                    Ok(reason) => Ok(Some(reason)),
                    Err(_) => Err(pyo3::exceptions::PyTypeError::new_err(
                        "on(...) 的回调只能返回 None（通过）或 str（否决理由）；改写请改 ev.data / 调 ev.set_data(...)",
                    )),
                }
            });
            match outcome {
                Ok(None) => Ok(()),
                Ok(Some(reason)) => Err(reason),
                Err(e) => {
                    // 回调抛异常 / 返回了不认识的东西：打到 stderr，**当通过**（fail-open，
                    // 与「宿主挂了 → 放行」同口径）。
                    Python::attach(|py| {
                        let _ = py
                            .import("traceback")
                            .and_then(|tb| tb.call_method1("print_exception", (e,)));
                    });
                    Ok(())
                }
            }
        });
        PySubscription {
            inner: StdMutex::new(Some(sub)),
        }
    }

    /// 跑一个完整回合，返回最终答复。**阻塞**到回合结束（模型请求期间不持 GIL）。
    ///
    /// 这是**同步**版（名字不带 `a`）；要 `await` 用 [`PySession::aturn`]。
    ///
    /// `on_event(event: dict)` 边跑边收事件（`content_delta` / `reasoning_delta` / `tool_call` /
    /// `tool_result` / `message` / `answer`，形状见 `docs/python-bindings.md`）；
    /// 事件在**调用线程**上回调（所以回调里能安全地 print / 更新自己的状态）。
    ///
    /// `max_steps=None` = 不限步数；`stream=None` = 默认流式（`False` 则一次性 complete，
    /// 只推一次 `answer`）；`parallel_tools=None` = 跟随 `Config.parallel_tools`（同一批
    /// tool_calls 是否并发执行）；`reasoning_effort=None` = 用配置里的思考深度（`"none"` =
    /// 本回合关闭思考）；`response_format=None` = `text`（`"json_object"` = 要求合法 JSON 输出）。
    /// 五个都是**按次**的执行旋钮（**不是**配置项，也不写回文件）。
    ///
    /// 模型请求失败（外部原因）抛 `pie.LlmError`，但**历史里已经补了一条 `[请求失败] <错误>` 的
    /// assistant 消息**（不让那条 user 成为没人应答的提问）；取消则返回 `用户手动终止`。
    // ⚠ 参数 10 个（clippy 会念）是故意的：五个按次旋钮 + `on_event` / `cancel`，与 `turn_future` / `aturn` 对齐。
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (input, on_event=None, max_steps=None, stream=None, parallel_tools=None, reasoning_effort=None, response_format=None))]
    pub(crate) fn turn(
        &self,
        py: Python<'_>,
        input: &Bound<'_, PyAny>,
        on_event: Option<Py<PyAny>>,
        max_steps: Option<usize>,
        stream: Option<bool>,
        parallel_tools: Option<bool>,
        reasoning_effort: Option<String>,
        response_format: Option<String>,
    ) -> PyResult<String> {
        let input = turn_in_from_py(input)?;
        self.turn_in(
            py,
            input,
            on_event,
            max_steps,
            stream,
            parallel_tools,
            reasoning_effort,
            response_format,
        )
    }

    /// 重试**上一回合**（上一轮以错误收场时用）：不新增提问，拿同一份历史再问一次。
    ///
    /// 与 `turn` 一样是阻塞的；历史里没有用户输入 → 返回空串（什么也没做）。
    fn retry(&self, py: Python<'_>) -> PyResult<String> {
        let mut session = self.lock()?;
        py.detach(|| {
            crate::runtime().block_on(session.retry(
                None,
                None,
                pie::llm::RequestOptions::default(),
            ))
        })
        .map_err(|e| llm_error(py, e))
    }

    /// `/thinking` 的候选档位：服务端给了 `effort.supported_levels` 就用它，
    /// 否则回退本地四档（`none` / `low` / `high` / `max`）。**只是候选**，不做校验。
    fn thinking_levels(&self) -> PyResult<Vec<String>> {
        Ok(self.lock()?.thinking_levels())
    }

    // ------------------------------------------------------------ asyncio（M5）
    //
    // 形状：`aturn()` 返回一个**可 await** 的对象，事件走 `async for ev in s.events()`。
    // 三处与同步版不同（规划 §5.2 的三个坑），都由下面这套接口兜住：
    //   ① 事件 → `asyncio.Queue`（从 tokio 线程 `loop.call_soon_threadsafe(queue.put_nowait, ev)`
    //      —— 这一步由 Python 侧组的 `sink` 干，本模块只负责「在 tokio 线程上叫它」）；
    //   ② `task.cancel()` → Python 侧那层 glue 捕获 `CancelledError` 后调 `s.stop()`
    //      （见 `pie/_async.py`；shield 让 Rust 有机会写完历史并发出结束事件）；
    //   ③ runtime 用 `pyo3_async_runtimes::tokio` 的**进程级** runtime，不随 loop 生死。

    /// 异步回合的底层口：把回合扔到 runtime 上跑，返回可 await 的对象。
    ///
    /// `sink(payload)` 在 **tokio 线程**上被调用（持 GIL）：事件是 dict，回合结束收到 `None`。
    /// ⚠ 它必须只做「把东西丢给 asyncio」（`pie/_async.py` 里就是 `call_soon_threadsafe` +
    /// `queue.put_nowait`）—— **别碰 Session**（回合正占着锁）。
    #[cfg(feature = "asyncio")]
    // ⚠ 参数 9 个（clippy 会念）是故意的：与 `turn` 同形（`on_event` 换成 `sink`）。
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (input, sink, max_steps=None, stream=None, parallel_tools=None, reasoning_effort=None, response_format=None))]
    fn turn_future(
        &self,
        py: Python<'_>,
        input: &Bound<'_, PyAny>,
        sink: Py<PyAny>,
        max_steps: Option<usize>,
        stream: Option<bool>,
        parallel_tools: Option<bool>,
        reasoning_effort: Option<String>,
        response_format: Option<String>,
    ) -> PyResult<Py<PyAny>> {
        // ① 独占会话（取消信号住在 `CoreSession` 里，`stop()` 拿句柄直接发）
        let guard = self
            .inner
            .clone()
            .try_lock_owned()
            .map_err(|_| busy_error())?;
        // `response_format` 先解析：PyErr 只能在持 GIL 的这层抛（回合块返回的是 `LlmError`）
        let response_format = crate::parse_response_format(response_format.as_deref())?;
        let input = turn_in_from_py(input)?;
        let sink_for_events = sink.clone_ref(py);
        let sink_end = sink;
        // 订阅本会话的事件（凭据随回合一起 drop）
        let subscription = guard.on("*", move |event: &mut Event| {
            // 事件：只会「往 asyncio 队列里丢」，失败就当没发生（别把回合弄崩）
            let _ = Python::attach(|py| -> PyResult<()> {
                // **纯观察**：`readonly = true`（`set_data` 在这条路上无效，只 warn），
                // 与 `on` 同一个对象形状（用户不用学两套）。
                let obj = Py::new(py, crate::event::PyEvent::new(py, event, true)?)?;
                sink_for_events.bind(py).call1((obj,))?;
                Ok(())
            });
            Ok(()) // 这一路（`aturn` 的事件队列）只观察，不参与否决
        });
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let mut session = guard;
            // 按次覆盖的两个值在这里拼成 [`RequestOptions`]（`response_format` 已是解析好的枚举）
            let request_options = pie::llm::RequestOptions::ChatCompletions {
                model: None,
                max_tokens: None,
                temperature: None,
                reasoning_effort: reasoning_effort.as_deref(),
                response_format,
                // 流式是**请求的属性**（`aturn` 不再单收一个 `stream`）
                stream,
            };
            let result = match input {
                TurnIn::Text(text) => {
                    session
                        .aturn(&text, max_steps, parallel_tools, request_options)
                        .await
                }
                TurnIn::Messages(msgs) => {
                    session
                        .aturn_messages(msgs, max_steps, parallel_tools, request_options)
                        .await
                }
            };
            drop(subscription);
            // 收尾：告诉 Python 侧「事件到头了」——`events()` 的迭代器据此 StopAsyncIteration
            let _ = Python::attach(|py| -> PyResult<()> {
                sink_end.bind(py).call1((py.None(),))?;
                Ok(())
            });
            result.map_err(|e| Python::attach(|py| llm_error(py, e)))
        })
        .map(|obj| obj.unbind())
    }

    /// 登记事件队列（`aturn` 自己调；`events()` 读它）。
    #[cfg(feature = "asyncio")]
    fn _set_events_queue(&self, queue: Py<PyAny>) {
        self.store_events_queue(queue);
    }

    /// `async for ev in session.events()` 用的（内部就是 `pie._async._Events(queue)`）。
    ///
    /// 没跑过 `aturn` 就报错——事件流是**按回合**的，没有常驻队列。
    #[cfg(feature = "asyncio")]
    fn events(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let queue = self
            .events_queue
            .lock()
            .ok()
            .and_then(|slot| slot.as_ref().map(|q| q.clone_ref(py)))
            .ok_or_else(|| {
                busy_error_or("还没有事件队列：先调 session.aturn(...)（事件流是按回合的）")
            })?;
        let helper = py.import("pie._async")?.getattr("_Events")?;
        Ok(helper.call1((queue,))?.unbind())
    }

    /// `await` 版回合（M5）：返回一个可 await 的对象，返回值同 [`PySession::turn`]。
    ///
    /// 事件走 `async for ev in session.events()`；`task.cancel()` / `session.stop()` 都能真停住
    /// （前者靠 Python 侧的 glue 把 `CancelledError` 桥到 `stop()`）。
    #[cfg(feature = "asyncio")]
    // ⚠ 参数 8 个（clippy 会念）是故意的：与 `turn` 同一套按次旋钮。
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (input, max_steps=None, stream=None, parallel_tools=None, reasoning_effort=None, response_format=None))]
    fn aturn(
        slf: PyRef<'_, Self>,
        py: Python<'_>,
        input: &Bound<'_, PyAny>,
        max_steps: Option<usize>,
        stream: Option<bool>,
        parallel_tools: Option<bool>,
        reasoning_effort: Option<String>,
        response_format: Option<String>,
    ) -> PyResult<Py<PyAny>> {
        // 队列**在这里就建好并登记**：这样 `s.aturn(...)` 返回后 `s.events()` 立刻能用
        //（不用先 await 一下让协程跑起来）。胶水（哨兵 / CancelledError → stop）在 Python 侧。
        let asyncio = py.import("asyncio")?;
        let queue = asyncio.getattr("Queue")?.call0()?;
        slf.store_events_queue(queue.clone().unbind());

        let helper = py.import("pie._async")?.getattr("aturn")?;
        let kwargs = pyo3::types::PyDict::new(py);
        kwargs.set_item("queue", queue)?;
        kwargs.set_item("max_steps", max_steps)?;
        kwargs.set_item("stream", stream)?;
        kwargs.set_item("parallel_tools", parallel_tools)?;
        kwargs.set_item("reasoning_effort", reasoning_effort)?;
        kwargs.set_item("response_format", response_format)?;
        Ok(helper.call((slf, input), Some(&kwargs))?.unbind())
    }

    fn __repr__(&self) -> String {
        format!(
            "<pie.Session path={} busy={}>",
            self.path,
            self.inner.try_lock().is_err()
        )
    }
}

/// `turn` 的内核（**不是** Python 方法）：Rust 侧（`pie.run`）也走这条，不必伪造一个 Python 字符串。
impl PySession {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn turn_in(
        &self,
        py: Python<'_>,
        input: TurnIn,
        on_event: Option<Py<PyAny>>,
        max_steps: Option<usize>,
        stream: Option<bool>,
        parallel_tools: Option<bool>,
        reasoning_effort: Option<String>,
        response_format: Option<String>,
    ) -> PyResult<String> {
        // ① 独占会话：拿不到锁立刻报错（别排队等）
        let guard = self
            .inner
            .clone()
            .try_lock_owned()
            .map_err(|_| busy_error())?;

        // ③ `response_format` 先在这里解析：PyErr 只能在持 GIL 的这层抛
        //（回合块里返回的是 `LlmError`，`?` 二者不通用）
        let response_format = crate::parse_response_format(response_format.as_deref())?;

        // ④ 回合扔到 runtime 上跑，事件只进 channel（tokio 线程里不碰 Python）
        let (tx, rx) = mpsc::channel::<Event>();
        // 订阅本会话的事件：监听者只往 std channel 一丢（`std::sync::mpsc::Sender::send` 是同步的，
        // 不会阻塞回合）。⚠ 凭据交给下面那个任务持有 —— 回合一结束它就 drop → `tx` 随之 drop →
        // 调用线程那侧的 `rx.recv()` 才会断开（否则这里会一直挂着等事件）。
        let subscription = guard.on("*", move |event: &mut Event| {
            let _ = tx.send(event.clone());
            Ok(()) // `turn(on_event=…)` 这一路只观察，不参与否决
        });
        let handle = crate::runtime().spawn(async move {
            let mut session = guard;
            // 按次覆盖的两个值在这里拼成 [`RequestOptions`]（`response_format` 已是解析好的枚举）
            let request_options = pie::llm::RequestOptions::ChatCompletions {
                model: None,
                max_tokens: None,
                temperature: None,
                reasoning_effort: reasoning_effort.as_deref(),
                response_format,
                // 流式是**请求的属性**（`aturn` 不再单收一个 `stream`）
                stream,
            };
            let result = match input {
                TurnIn::Text(text) => {
                    session
                        .aturn(&text, max_steps, parallel_tools, request_options)
                        .await
                }
                TurnIn::Messages(msgs) => {
                    session
                        .aturn_messages(msgs, max_steps, parallel_tools, request_options)
                        .await
                }
            };
            drop(subscription);
            result
        });

        // ⑤ 调用线程 pump：等事件时释放 GIL，拿到事件回 GIL 调回调
        //
        // ⚠ `rx` 只能**按值**进闭包再带出来：`py.detach` 的闭包要 `Send`，而
        // `mpsc::Receiver` 是 `Send + !Sync` —— 按引用捕获就需要 `Sync`，编译不过。
        let mut rx = rx;
        let mut callback_error: Option<PyErr> = None;
        loop {
            let (next_rx, event) = py.detach(move || {
                let event = rx.recv();
                (rx, event)
            });
            rx = next_rx;
            let Ok(event) = event else {
                break; // 所有 sender 已 drop = 回合结束
            };
            let Some(callback) = &on_event else { continue };
            let obj = crate::event::PyEvent::new(py, &event, true).and_then(|h| Py::new(py, h));
            match obj.and_then(|obj| callback.call1(py, (obj,))) {
                Ok(_) => {}
                Err(e) => {
                    // 回调自己抛了：记账后继续把回合收完（半路丢掉会写坏历史），最后再抛
                    callback_error = Some(e);
                    break;
                }
            }
        }
        let outcome = py.detach(|| crate::runtime().block_on(handle));

        if let Some(e) = callback_error {
            return Err(e);
        }
        match outcome {
            Ok(Ok(answer)) => Ok(answer),
            Ok(Err(e)) => Err(llm_error(py, e)),
            Err(join) => Err(pie_error(format!("回合任务异常退出: {join}"))),
        }
    }
}

/// Rust 侧内部：把事件队列塞进槽位（`_set_events_queue` 与 `aturn` 共用）。
///
/// ⚠ 放在 `#[pymethods]` **外面**：它不该是 Python 方法（暴露出去只会污染接口面，
/// 存根对拍用例也会红）。
#[cfg(feature = "asyncio")]
impl PySession {
    fn store_events_queue(&self, queue: Py<PyAny>) {
        if let Ok(mut slot) = self.events_queue.lock() {
            *slot = Some(queue);
        }
    }
}

/// 通用一点的报错（`events()` 之类「接口用错」的场景）。
#[cfg(feature = "asyncio")]
fn busy_error_or(msg: &str) -> PyErr {
    pyo3::exceptions::PyRuntimeError::new_err(msg.to_string())
}
