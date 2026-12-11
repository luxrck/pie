//! Batch SDK 的 Python 绑定：**只出原语**，编排在 Python 侧（`python/pie/_batch.py`）。
//!
//! 为什么不把 Rust 的 `Batch` 直接搬过来：它的阶段是 `async` 闭包，而 Python 回调要么是普通函数、
//! 要么是 coroutine —— 让 tokio 的任务去 await 一个 Python coroutine，要跨语言传 waker、跨 FFI 传播
//! `CancelledError`、还要处理「loop 归谁」的问题。同一件事在 Python 侧用 asyncio 写一遍只要百来行，
//! 而且栈是纯 Python 的（好调试）。所以这里只出：
//!
//!   - [`PyPie`]   ：配置 + 共享资源（模型/思考深度/缓存/tape/取消/记账）
//!   - [`PyLlm`]   ：一次模型调用（返回 Python 可 await 的对象）
//!   - [`PyExactDeduper`] / [`PySimhashDeduper`] / [`PyMinhashDeduper`]：去重器（`add(value) -> bool`）
//!
//! 去重器接收的是**任意 Python 对象**（转成 JSON 再走核心的 `Key`），所以 `key=` 的默认值
//! （JSON 的 `text` 字段）与 Rust 侧完全一致。

use std::sync::Mutex;

use pyo3::prelude::*;
use pyo3::types::PyDict;
use serde_json::Value;

use pie::{Attach, Error as PieErrorCore, Evidence, JudgeOptions, LlmOptions, Pie, Rubric};


use crate::chat::PyChat;
use crate::pie_error;

// ---------------------------------------------------------------- Pie

/// 「一套配置 + 共享资源」的根：建一次，反复派生 `llm()` / `batch()`。
///
/// ```python
/// import pie
/// p = pie.Pie()                       # 读 ~/.pie/config.toml
/// p = pie.Pie(config=pie.Config.load("/proj"))   # 用某个目录的 config.toml
/// p = pie.Pie().model("deepseek-chat").cache("storage")
/// ```
#[pyclass(name = "Pie", module = "pie", skip_from_py_object)]
#[derive(Clone)]
pub struct PyPie {
    pub inner: Pie,
}

impl PyPie {
    /// crate 内构造（`PyBatch` 用）：不给 config 时读默认配置。
    pub(crate) fn new_public(config: Option<&crate::PyConfig>) -> PyResult<Self> {
        let inner = match config {
            Some(c) => Pie::from_config(c.inner.clone()),
            None => Pie::new(),
        }
        .map_err(pie_error)?;
        Ok(Self { inner })
    }

    /// `tools(None | "read,ls" | pie.Registry)` → 一张 `Registry`（`PyPie.tools` 与 `child` 共用）。
    fn tools_of(&self, tools: Option<&Bound<'_, PyAny>>) -> PyResult<pie::tools::Registry> {
        crate::tools::registry_from_py(self.inner.config(), tools)
    }

    pub(crate) fn wrap(inner: Pie) -> Self {
        Self { inner }
    }
}

#[pymethods]
impl PyPie {
    /// `Pie(config=None)`：不给 config 就读默认配置（`PIE_CONFIG_FILE` → `<数据根>/config.toml` → 默认值）。
    #[new]
    #[pyo3(signature = (config=None))]
    fn new(config: Option<&crate::PyConfig>) -> PyResult<Self> {
        let inner = match config {
            Some(c) => Pie::from_config(c.inner.clone()),
            None => Pie::new(),
        }
        .map_err(|e| pie_error(e))?;
        Ok(Self { inner })
    }

    /// 按评分表给证据打分（返回可 await 的 `pie.Judgement`）。
    ///
    /// `spec` 吃 `dict` / `list`（评分项）或文件路径（`.json` / Harbor `judge.toml`）；
    /// `evidence` 吃 `str`（= 回答）或 `{"task","answer","artifacts","excerpts","trace"}`。
    ///
    /// 判分失败（上游报错 / JSON 两次都不合法）**不抛异常**，结果里 `error` 非空。
    #[pyo3(signature = (spec, evidence, *, threshold=0.5, samples=1, max_evidence_chars=12_000, temperature=0.0, model=None))]
    fn judge(
        &self,
        py: Python<'_>,
        spec: &Bound<'_, PyAny>,
        evidence: &Bound<'_, PyAny>,
        threshold: f64,
        samples: usize,
        max_evidence_chars: usize,
        temperature: f32,
        model: Option<String>,
    ) -> PyResult<Py<PyAny>> {
        let parsed = rubric_from_py(spec);
        let ev = evidence_from_py(evidence)?;
        let opts = JudgeOptions {
            threshold,
            samples,
            max_evidence_chars,
            temperature,
            model,
        };
        let pie = self.inner.clone();
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let judged = match parsed {
                Err(reason) => pie::Judgement::failed(reason, opts.threshold),
                Ok(rubric) => pie.judge(&rubric, &ev, opts).await,
            };
            Python::attach(|py| {
                let obj = Py::new(py, PyJudgement { inner: judged })?;
                Ok(obj.into_any())
            })
        })
        .map(|obj| obj.unbind())
    }

    /// `judge` 的**同步**版（给 rewardkit criterion / 脚本）：内部 block_on，期间释放 GIL。
    #[pyo3(signature = (spec, evidence, *, threshold=0.5, samples=1, max_evidence_chars=12_000, temperature=0.0, model=None))]
    fn judge_sync(
        &self,
        py: Python<'_>,
        spec: &Bound<'_, PyAny>,
        evidence: &Bound<'_, PyAny>,
        threshold: f64,
        samples: usize,
        max_evidence_chars: usize,
        temperature: f32,
        model: Option<String>,
    ) -> PyResult<PyJudgement> {
        let rubric = match rubric_from_py(spec) {
            Ok(rubric) => rubric,
            Err(reason) => {
                return Ok(PyJudgement {
                    inner: pie::Judgement::failed(reason, threshold),
                });
            }
        };
        let ev = evidence_from_py(evidence)?;
        let opts = JudgeOptions {
            threshold,
            samples,
            max_evidence_chars,
            temperature,
            model,
        };
        let pie = self.inner.clone();
        let judged = py.detach(|| crate::runtime().block_on(pie.judge(&rubric, &ev, opts)));
        Ok(PyJudgement { inner: judged })
    }

    /// 换默认模型（返回**新** `Pie`；原来那个不变）。
    fn model(&self, id: &str) -> Self {
        Self::wrap(self.inner.clone().model(id))
    }

    /// 换默认思考深度（`"none"` / `"off"` = 关掉）。
    fn reasoning_effort(&self, level: &str) -> Self {
        Self::wrap(self.inner.clone().reasoning_effort(level))
    }

    /// 采样温度（`p.temperature(0.2)`；**按次**发给服务端，`None` = 用后端默认）。
    ///
    /// ⚠ 与 `max_tokens` 一样是**这个 `Pie` 之后的每次请求**都用（会话与 `llm()` 两条路都吃）；
    /// 输入预算仍按 `reserved_tokens` 算，所以 `max_tokens` 调小只是更保守，不会放宽预算。
    fn temperature(&self, value: f32) -> Self {
        Self::wrap(self.inner.clone().temperature(value))
    }

    /// 输出上限（= 请求体的 `max_tokens`；按次覆盖配置里的 `reserved_tokens`）。
    fn max_tokens(&self, n: i64) -> Self {
        Self::wrap(self.inner.clone().max_tokens(n))
    }

    /// **给同一棵树里的另一条 agent 递话**（父→子 / 子→父 / 兄弟）：返回收件箱 id。
    ///
    /// `messages` 收 `str` 或 `[{role, content}, …]`（只认 `system` / `user`，**最后一条必须是 user**；
    /// 一次最多 8 条 / 32 KiB）。
    ///
    /// **受理 ≠ 已生效**：目标在它下一个 apply point（每步开头）才会看到。
    /// 现在 `await` 立刻返回（纯内存投递）；留成 async 是为了跨进程那层接上来时调用形状不变。
    #[cfg(feature = "asyncio")]
    fn send(&self, py: Python<'_>, to: String, messages: &Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
        let prompt = messages_from_py(messages)?;
        let inner = self.inner.clone();
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            inner
                .send(&to, prompt)
                .await
                .map_err(|e| Python::attach(|_| pie_error(e)))
        })
        .map(|obj| obj.unbind())
    }

    /// **一次对话**（可链）：`await p.chat("…")` → `{text, texts, steps}`。
    ///
    /// 会话住在 `Pie` 里面：连着调就是**多轮**（历史累积），`p.clone()` 是同一段对话的另一个入口。
    /// 想串成一条链：`await p.chat("a").chat("b")`；要循环用
    /// `await p.chat("…").then(lambda …).max_turns(6)`（`then` 返回 `None` = 收工）。
    ///
    /// `messages` 也收一批消息：**开头的 `system` 就是发出去那条**（照抄，不拼记忆 / 运行时状态）
    /// —— 改提示词就靠它；不给就是默认那套分层拼装。
    fn chat(&self, messages: &Bound<'_, PyAny>) -> PyResult<PyChat> {
        let msgs = messages_from_py(messages)?;
        Ok(PyChat::new(self.inner.clone()).chain_messages(msgs))
    }

    /// **注入一条上下文**（= Rust `Session::inject_context`，对齐 pi 的 `custom_message`）。
    ///
    /// 模型看得到、用户没说过：投影成一条 `synthetic` user 消息（**不计轮数、不当标题**），
    /// `-r` 之后还在。`display=False` → 界面不画（请求里照样带着）。
    ///
    /// ⚠ 只在**回合边界**用（别在工具执行中间插，会打断 `tool_calls` 的配对）。
    #[pyo3(signature = (custom_type, text, display=true))]
    fn inject_context(&self, custom_type: &str, text: &str, display: bool) -> PyResult<()> {
        self.inner
            .inject_context(custom_type, text, display)
            .map_err(pie_error)?;
        Ok(())
    }

    /// 当前 system prompt（渲染后，= 发出去的 `messages[0]`）；还没会话 → `""`。
    ///
    /// 确认"模型到底看到了什么"就看它（`p.system_prompt()`），不用翻历史。
    fn system_prompt(&self) -> String {
        self.inner.system_prompt()
    }

    /// 当前 system prompt 的**分节**（`[{name, text}, …]`，顺序即渲染顺序）。
    fn system_sections(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let rows: Vec<serde_json::Value> = self
            .inner
            .system_sections()
            .into_iter()
            .map(|(name, text)| serde_json::json!({"name": name, "text": text}))
            .collect();
        crate::to_py(py, &rows)
    }

    /// 这条会话一共问了几次模型（= `Session.usage.calls`）。
    fn steps(&self) -> usize {
        self.inner.steps()
    }

    /// 会话历史（dict 列表，字段与 JSONL 一致）；还没会话 → 空列表。
    fn history(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        crate::to_py(py, &self.inner.history())
    }

    /// 会话 id（还没会话 → `None`）。
    fn session_id(&self) -> Option<String> {
        self.inner.session_id()
    }

    /// 会话目录（还没会话 / 临时会话 → `None`）。
    fn session_dir(&self) -> Option<String> {
        self.inner.session_dir().map(|p| p.display().to_string())
    }

    /// `p.batch(src, id=…)`（= Rust `Pie::batch`）：一个批，阶段/终端与 Rust 同名。
    ///
    /// `src` 是 `list` 或 jsonl 路径；`id=` 指定哪个字段当 `Sample.id`（不给 = `#i` / 行哈希）；
    /// `on_error=` 与 `Batch.on_error(..)` 同一个语义：源里读不出来的记录 / 阶段里失败的样本
    /// 怎么办 — `"keep"`（默认，跳过继续）/ `"fail_fast"`（第一条就停）。
    #[pyo3(signature = (source, id=None, on_error=None, bad_line=None))]
    fn batch(
        &self,
        py: Python<'_>,
        source: &Bound<'_, PyAny>,
        id: Option<&str>,
        on_error: Option<&str>,
        bad_line: Option<&str>,
    ) -> PyResult<Py<PyAny>> {
        // 直接调 `pie.Batch(src, pie=self, …)` 这个 pyclass 构造器 —— **不再**转一手
        // `pie._batch.batch`（那会变成 Rust → Python → Rust 的往返，且模块里已经没有那个函数了）。
        let kwargs = PyDict::new(py);
        kwargs.set_item("pie", Py::new(py, Self::wrap(self.inner.clone()))?)?;
        if let Some(id) = id {
            kwargs.set_item("id", id)?;
        }
        // `bad_line=` 是旧名（语义相同），两个都给以 `on_error=` 为准
        if let Some(p) = on_error.or(bad_line) {
            kwargs.set_item("on_error", p)?;
        }
        py.import("pie")?
            .getattr("Batch")?
            .call((source,), Some(&kwargs))
            .map(|obj| obj.unbind())
    }

    /// 手动压缩（= Rust `Pie::compact`）：`mode` = `"auto"` / `"tools"` / `"turns"`，不看水位。
    #[pyo3(signature = (mode=None))]
    fn compact(&self, py: Python<'_>, mode: Option<&str>) -> PyResult<Py<PyAny>> {
        let got = self
            .inner
            .compact(match mode.unwrap_or("auto") {
                "auto" => pie::context::CompactMode::Auto,
                "tools" => pie::context::CompactMode::Tools,
                "turns" => pie::context::CompactMode::Turns,
                other => {
                    return Err(crate::pie_error(format!(
                        "未知的压缩模式 {other:?}（auto / tools / turns）"
                    )));
                }
            })
            .map_err(pie_error)?;
        let d = PyDict::new(py);
        d.set_item("tools", got.tools)?;
        d.set_item("turns", got.turns)?;
        d.set_item("skipped", got.skipped.clone())?;
        Ok(d.into_any().unbind())
    }

    /// `/clear`（= Rust `Pie::clear`）：整窗口归档，开新窗口。返回归档掉的消息条数。
    fn clear(&self) -> PyResult<usize> {
        self.inner.clear().map_err(pie_error)
    }

    /// 每条 item 的步数上限（= Rust `Pie::max_steps`）：对派生句柄上的每次 `chat` 都成立。
    fn max_steps(&self, n: usize) -> Self {
        Self::wrap(self.inner.clone().max_steps(n))
    }

    /// 工具并行（= Rust `Pie::parallel_tools`）。
    fn parallel_tools(&self, on: bool) -> Self {
        Self::wrap(self.inner.clone().parallel_tools(on))
    }

    /// 是否把记忆拼进 system prompt（= Rust `Pie::memory`）：`False` = 全局 `memory.md`
    /// 与项目 `MEMORY.md` 那节整跳（`AGENTS.md` / `SYSTEM.md` 不受影响）。
    ///
    /// ⚠ 提示词在建会话 / 重建时才重拼：已有会话不会跑到一半换掉提示词。
    fn memory(&self, on: bool) -> Self {
        Self::wrap(self.inner.clone().memory(on))
    }

    /// 本会话的用量（= Rust `Pie::session_usage`）；还没会话 → `None`。
    fn session_usage(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        match self.inner.session_usage() {
            Some(u) => crate::to_py(py, &u),
            None => Ok(py.None()),
        }
    }

    /// 严格版历史（= Rust `Pie::try_history`）：没会话 → 抛错；正忙 → 抛错。
    fn try_history(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let got = self.inner.try_history().map_err(pie_error)?;
        crate::to_py(py, &got)
    }

    /// 订阅事件（= Rust `Pie::on`）：`kind` = `"*"` 或具体事件名（`message` / `tool_call` / `turn_done`…）。
    ///
    /// 回调收一个 dict；返回 `None` = 通过，返回 `str` = 否决（只对 `tool_call` 这类“动作前”的事件有含义）。
    fn on(&self, kind: &str, callback: Py<PyAny>) -> PyResult<crate::session::PySubscription> {
        let sub = self.inner.on(kind, move |event: &pie::event::Event| {
            let outcome = Python::attach(|py| -> PyResult<Option<String>> {
                let dict = crate::session::event_to_py(py, event)?;
                let reply = callback.call1(py, (dict,))?;
                if reply.is_none(py) {
                    return Ok(None);
                }
                match reply.extract::<String>(py) {
                    Ok(reason) => Ok(Some(reason)),
                    Err(_) => Err(pyo3::exceptions::PyTypeError::new_err(
                        "on(...) 的回调只能返回 None（通过）或 str（否决理由）",
                    )),
                }
            });
            match outcome {
                Ok(None) => Ok(()),
                Ok(Some(reason)) => Err(reason),
                Err(e) => {
                    Python::attach(|py| {
                        let _ = py
                            .import("traceback")
                            .and_then(|tb| tb.call_method1("print_exception", (e,)));
                    });
                    Ok(())
                }
            }
        });
        let sub = sub.map_err(pie_error).ok();
        Ok(crate::session::PySubscription {
            inner: std::sync::Mutex::new(sub),
        })
    }

    /// 配置快照（= Rust `Pie::config`）。
    fn config(&self) -> crate::config::PyConfig {
        crate::config::PyConfig {
            inner: self.inner.config().clone(),
        }
    }

    /// 一套内置工具集（按当前配置派生；= Rust `Pie::builtin_tools`）。
    fn builtin_tools(&self) -> crate::PyRegistry {
        crate::PyRegistry {
            inner: self.inner.builtin_tools(),
        }
    }

    /// **宣告“这条会话正在跑”**（= Rust `Pie::announce`）：写 `custom{runtime}`
    /// （`inline: true`）+ 持 `.running` 租约，让 TUI 的 `/task` / `/tab` / `/info` 看得见它。
    ///
    /// 不是自动的 —— `at` / `load` / `open` 要保持“懒建”（没写过就一个目录都不建）。
    /// `exec` 内核用它把自己挂成当前会话的子会话（`<宿主会话>/children/exec`）。
    fn announce(&self) -> bool {
        self.inner.announce()
    }

    /// 一条**临时副本**（= Rust `Pie::ephemeral`）：同配置、空会话槽。
    ///
    /// 在上面 `chat(..)` 能跑（多轮也行），但会话是**临时**的 —— 不落盘、无回执、
    /// 不进 `children/`。`pie.batch(..)` 的每条 item 拿到的就是它。
    /// 要可复盘的子会话用 `p.spawn(..)`。
    fn ephemeral(&self) -> PyPie {
        PyPie::wrap(self.inner.ephemeral())
    }

    /// **在 workspace `ws` 里开一条新会话**（= Rust `Pie::attach(ws, Attach::New)`）：
    /// workspace = `ws`（`MEMORY.md` / `AGENTS.md` / `SYSTEM.md` 从这儿取），
    /// 会话落 `<ws>/.pie/sessions/chat-<戳>/`，用当前 `Pie` 的配置。
    fn at(&self, dir: std::path::PathBuf) -> PyResult<Self> {
        self.inner
            .clone()
            .attach(dir.as_path(), Attach::New)
            .map(Self::wrap)
            .map_err(pie_error)
    }

    /// **接上 `ws` 里最近一条会话**（= Rust `Pie::attach(ws, Attach::Latest)`）= CLI 的 `-r`。
    ///
    /// ⚠ 旧版本这里是“从 `ws/.pie_session/` 恢复”：那个固定目录已经取消，
    /// 会话一律在 `<ws>/.pie/sessions/<id>/` 下。
    fn load(&self, ws: std::path::PathBuf) -> PyResult<Self> {
        self.inner
            .clone()
            .attach(ws.as_path(), Attach::Latest)
            .map(Self::wrap)
            .map_err(pie_error)
    }

    /// **在 `cwd` 里打开一条会话**（= CLI 的 `-r`）：同 workspace 下最近一条；没有就新开。
    ///
    /// `cwd` 是**工具的工作目录**（`bash` / `read` / `writ` / `edit` / `exec` 全按它走）；
    /// 项目根（workspace）**从它推导**（按 `project_root_markers`，默认 `.git` 往上找，找不到 = dir）。
    /// 配置按推导出的 workspace 从磁盘读（与 CLI 一致）；想沿用当前 `Pie` 的配置用 `at(cwd)`。
    ///
    /// `dir=…` = **挂到那个会话目录**（`Attach::Dir`：有就载入、没有就新建）—— 与 CLI 的
    /// `-s <路径>` 同一个形态。典型用法：`exec` 内核把自己挂成当前会话的一个子会话
    /// （`<宿主会话>/children/exec`），于是它起的子 agent 都落在那棵树下、TUI 里 `/tab` 看得见。
    #[pyo3(signature = (cwd, dir=None))]
    fn open(&self, cwd: std::path::PathBuf, dir: Option<&str>) -> PyResult<Self> {
        let attach = match dir {
            Some(d) => Attach::Dir(std::path::Path::new(d)),
            None => Attach::Latest,
        };
        Pie::open(cwd.as_path(), attach)
            .map(Self::wrap)
            .map_err(pie_error)
    }

    /// 换**这条会话的工作目录**（工具目录 + 提示词最深一层）；会话的家（workspace）**不动**。
    ///
    /// 跨项目请另开一条：`Pie.open(repo, Attach::New)` —— 改 ws 只会让「会话在 ws1、行为按 ws2」。
    fn cwd(&self, dir: std::path::PathBuf) -> PyResult<()> {
        self.inner.cwd(dir.as_path()).map_err(pie_error)
    }

    /// 派生**一条独立对话**（子任务用）：`mode="none"`（默认，空上下文）/ `"forked"`（带父历史）/
    /// `"brief"`（把 `brief=` 的经验包拼进 system prompt）。`"isolated"` 是 `"none"` 的旧名。
    /// `name=` 给子会话起名字（`children/<name>`），团队里按名字寻址（`send("writer", ..)`）。
    #[pyo3(signature = (mode=None, brief=None, name=None))]
    fn fork(
        &self,
        mode: Option<&str>,
        brief: Option<String>,
        name: Option<&str>,
    ) -> PyResult<Self> {
        let how = match mode.unwrap_or("none") {
            "none" | "isolated" => pie::Inherit::None,
            "forked" => pie::Inherit::Forked,
            "brief" => {
                let text =
                    brief.ok_or_else(|| pie_error("mode=\"brief\" 需要 brief=…（经验包正文）"))?;
                // 生命周期：Brief 得活到 fork 调用结束，所以先落到局部
                let b = pie::Brief::new(text);
                return fork_with(&self.inner, name, pie::Inherit::Brief(&b))
                    .map(Self::wrap)
                    .map_err(pie_error);
            }
            other => {
                return Err(pie_error(format!(
                    "未知的 inherit 模式 {other:?}（isolated / forked / brief）"
                )));
            }
        };
        fork_with(&self.inner, name, how)
            .map(Self::wrap)
            .map_err(pie_error)
    }

    /// 收一条发给本会话的消息（没有就等到 `timeout`），返回 `{id, from: {session, name}, messages}`；
    /// 超时 → `None`。
    ///
    /// **取走后不在历史里** —— 常驻成员把它交给 `chat(..)` 当作这一轮的提问。
    /// ⚠ 必须 `await`（返回 future；和 `aturn` 一样要求处于运行中的 asyncio loop）。
    #[cfg(feature = "asyncio")]
    #[pyo3(signature = (timeout=120.0))]
    fn recv(&self, py: Python<'_>, timeout: f64) -> PyResult<Py<PyAny>> {
        let inner = self.inner.clone();
        let secs = timeout.max(0.0);
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let got = inner.recv(std::time::Duration::from_secs_f64(secs)).await;
            Python::attach(|py| match got {
                None => Ok(py.None()),
                Some(msg) => {
                    let dict = pyo3::types::PyDict::new(py);
                    dict.set_item("id", msg.id)?;
                    let from = pyo3::types::PyDict::new(py);
                    from.set_item("session", msg.from.session.clone())?;
                    from.set_item("name", msg.from.name.clone())?;
                    dict.set_item("from", from)?;
                    dict.set_item("messages", crate::to_py(py, &msg.messages)?)?;
                    Ok(dict.into())
                }
            })
        })
        .map(|obj| obj.unbind())
    }

    /// 从当前对话**蒸馏经验包**（`await p.brief(3000)` → `str`）。空对话 → 抛错。
    fn brief(&self, py: Python<'_>, max_chars: usize) -> PyResult<Py<PyAny>> {
        let pie = self.inner.clone();
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let b = pie
                .brief(max_chars)
                .await
                .map_err(|e| Python::attach(|_| pie_error(e)))?;
            Ok::<String, pyo3::PyErr>(b.text().to_string())
        })
        .map(|obj| obj.unbind())
    }

    /// **设定**这个 `Pie` 的工具集（之后的 `chat` / `spawn` 都用它）。
    ///
    /// - `p.tools()` / `p.tools(None)` / `p.tools("")` → **一个工具都没有**；
    /// - `p.tools("core")` → 内置全量（`read/edit/writ/bash` + 已加载的插件工具；**不含 `repl`**）；
    ///   要 `repl` 就写全：`p.tools("read,edit,writ,bash,repl")`；
    /// - `p.tools("read,ls,grep")` → 按 `--tools` 说明裁（`ls`/`grep` 当 shell 白名单）；
    /// - `p.tools(registry)` → 整张表（唯一能带自定义 Python 工具的入口）。
    #[pyo3(signature = (tools=None))]
    fn tools(&self, tools: Option<&Bound<'_, PyAny>>) -> PyResult<Self> {
        let reg = self.tools_of(tools)?;
        Ok(Self::wrap(self.inner.clone().tools(reg)))
    }

    /// **扇出一批子任务**（= 核心库 `Pie::spawn`）：每条一条**受管子会话**，返回的就是 `Batch`。
    ///
    /// 等价于 `p.batch(items, id=…).sessions().concurrency(8)` —— 阶段/旋钮/终端与 `Batch`
    /// 完全一致（`filter` / `flat_map` / `write_jsonl` / `resume` / `async for` … 都能用）。
    ///
    /// 参数只有两个绑定层的东西：`items`（Python 的 `list`）和 `id`（用哪个字段当 `Sample.id`，
    /// 不给就是序号 `#0` / `#1`…，与核心库的 `Vec` 源一致）。
    #[pyo3(signature = (items, id=None))]
    fn spawn(
        &self,
        py: Python<'_>,
        items: &Bound<'_, PyAny>,
        id: Option<&str>,
    ) -> PyResult<Py<PyAny>> {
        // 走 `pie.Batch(src, pie=…)` 这条路（与 `p.batch` 同一份构造），再就地改成会话型。
        let kwargs = PyDict::new(py);
        kwargs.set_item("pie", Py::new(py, Self::wrap(self.inner.clone()))?)?;
        if let Some(id) = id {
            kwargs.set_item("id", id)?;
        }
        let built = py
            .import("pie")?
            .getattr("Batch")?
            .call((items,), Some(&kwargs))?;
        let batch: Py<crate::pybatch::PyBatch> = built.extract()?;
        Python::attach(|py| {
            let borrowed = batch.borrow(py);
            crate::pybatch::PyBatch::into_spawn_ref(&borrowed)
        })?;
        Ok(batch.into_any())
    }

    /// 一句任务 → 正文（= Rust `Pie::run`）：`await p.run("总结这个仓库")`。
    ///
    /// 它就是 `p.chat(task)` 拿 `.text`；模块级 `pie.run(..)` 是「建一个默认 `Pie` 再调它」的糖。
    /// 要 `texts` / `steps` 就用 `await p.chat(..)`。
    fn run(&self, py: Python<'_>, task: String) -> PyResult<Py<PyAny>> {
        let pie = self.inner.clone();
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let out = pie
                .run(&task)
                .await
                .map_err(|e| Python::attach(|_| pie_error(e)))?;
            Ok::<String, pyo3::PyErr>(out)
        })
        .map(|obj| obj.unbind())
    }

    /// **一次调用**（无会话、不发 system prompt、不跑工具循环）：`await p.llm("…")`。
    ///
    /// `messages` 吃 `str`（= 一条 user 消息）或 `[{role, content}, …]`；
    /// `options` 是 [`pie.LlmOptions`]（按次覆盖）。返回可 await 的 `pie.Completion`。
    #[pyo3(signature = (messages, options=None))]
    fn llm(
        &self,
        py: Python<'_>,
        messages: &Bound<'_, PyAny>,
        options: Option<&PyLlmOptions>,
    ) -> PyResult<Py<PyAny>> {
        let prompt = messages_from_py(messages)?;
        let opts = options.map(PyLlmOptions::to_options).unwrap_or_default();
        let pie = self.inner.clone();
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let got = pie
                .llm(prompt, opts)
                .await
                .map_err(|e| Python::attach(|_| pie_error(e)))?;
            Python::attach(|py| PyCompletion::wrap(py, got))
        })
        .map(|obj| obj.unbind())
    }

    /// **结构化输出**（要 `json_object`，解析失败重问一次）：`await p.json::<T>(…)` 的 Python 版。
    #[pyo3(signature = (messages, options=None))]
    fn json(
        &self,
        py: Python<'_>,
        messages: &Bound<'_, PyAny>,
        options: Option<&PyLlmOptions>,
    ) -> PyResult<Py<PyAny>> {
        let prompt = messages_from_py(messages)?;
        let opts = options.map(PyLlmOptions::to_options).unwrap_or_default();
        let pie = self.inner.clone();
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let v: serde_json::Value = pie
                .json(prompt, opts)
                .await
                .map_err(|e| Python::attach(|_| pie_error(e)))?;
            Python::attach(|py| crate::to_py(py, &v))
        })
        .map(|obj| obj.unbind())
    }

    /// **多选一**：给若干候选，返回选中的**下标**（0 起）。
    #[pyo3(signature = (messages, choices, options=None))]
    fn choose(
        &self,
        py: Python<'_>,
        messages: &Bound<'_, PyAny>,
        choices: Vec<String>,
        options: Option<&PyLlmOptions>,
    ) -> PyResult<Py<PyAny>> {
        let prompt = messages_from_py(messages)?;
        let opts = options.map(PyLlmOptions::to_options).unwrap_or_default();
        let pie = self.inner.clone();
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let list: Vec<&str> = choices.iter().map(String::as_str).collect();
            let idx = pie
                .choose(prompt, opts, &list)
                .await
                .map_err(|e| Python::attach(|_| pie_error(e)))?;
            Python::attach(|py| Ok(idx.into_pyobject(py)?.into_any().unbind()))
        })
        .map(|obj| obj.unbind())
    }

    /// 成话回合默认是否**流式**（核心库 `Pie::stream`；**SDK 默认 `true`**）。
    ///
    /// 流式下 `timeout_seconds` 按“等不到数据”计（每来一块就重置），非流式后端是“算完才发”，
    /// 高思考 + 长输出很容易撞满。要一次性拿全就 `p.stream(false)`。
    fn stream(&self, on: bool) -> Self {
        Self::wrap(self.inner.clone().stream(on))
    }

    /// 把当前会话写盘（没有会话 → 报 `NoConv`）。
    ///
    /// 为什么要手动调：`chat()` **不会**自动落盘（核心库只给 `Session::save`，
    /// 子任务那边是 `run_child` 自己调一次）。`persist(id)` 只给了目录，不写文件。
    fn save(&self) -> PyResult<()> {
        self.inner.save().map_err(pie_error)
    }

    /// 取消这个 `Pie` 下面的一切在飞调用（粘滞：之后的新调用立刻 `CancelledError`）。
    fn cancel(&self) {
        self.inner.cancel();
    }

    /// 这一支是否已被取消（自己或上游）——`while not p.is_cancelled():` 用。
    ///
    /// ⚠ 名字是 `is_cancelled`（不是 `cancelled`）：`cancelled()` 在 Rust 侧专指「等到取消为止」
    /// （`Cancel::cancelled().await`），一个名字只能有一个意思。
    fn is_cancelled(&self) -> bool {
        self.inner.is_cancelled()
    }

    /// 累计用量：`{calls, prompt_tokens, completion_tokens, ...}`。
    fn usage(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let u = self.inner.usage();
        let d = PyDict::new(py);
        d.set_item("calls", u.calls)?;
        d.set_item("prompt_tokens", u.prompt_tokens)?;
        d.set_item("completion_tokens", u.completion_tokens)?;
        d.set_item("total_tokens", u.total_tokens)?;
        Ok(d.into_any().unbind())
    }

    fn __repr__(&self) -> String {
        format!("<pie.Pie model={}>", self.inner.config().model)
    }
}

// ---------------------------------------------------------------- Llm

/// 一次模型调用句柄（`p.llm()`）。所有方法返回**可 await** 的对象。
///
/// ```python
/// llm = pie.Pie().llm()
/// await llm.text("用一句话解释 KV cache")
/// await llm.json("给这段打标：…")          # → dict / list / str（解析好的 JSON）
/// await llm.yes("这条与编程有关吗？", "…")  # → bool
/// await llm.choose("属于哪类？", ["代码", "散文"])  # → int（下标）
/// ```
/// 一次调用的按次参数（= 核心库的 `pie::LlmOptions`，**值类型**）。
///
/// 形状与 Rust 一致：**构造时一次给全**（Rust 是结构体字面量，Python 是关键字实参），
/// 之后只读 —— 不做链式 setter（那等于再造一个 builder）。
///
/// ```python
/// opts = pie.LlmOptions(temperature=0.2, max_tokens=64, response_format="json_object")
/// out = await p.llm("给这段打标", opts)
/// ```
#[pyclass(name = "LlmOptions", module = "pie", skip_from_py_object)]
#[derive(Clone, Default)]
pub struct PyLlmOptions {
    model: Option<String>,
    temperature: Option<f32>,
    max_tokens: Option<i64>,
    reasoning_effort: Option<String>,
    response_format: Option<pie::llm::ResponseFormat>,
}

#[pymethods]
impl PyLlmOptions {
    /// 全给或不给：`pie.LlmOptions(model=…, temperature=…, max_tokens=…,
    /// reasoning_effort=…, response_format="text"|"json_object")`。
    #[new]
    #[pyo3(signature = (*, model=None, temperature=None, max_tokens=None, reasoning_effort=None, response_format=None))]
    fn new(
        model: Option<String>,
        temperature: Option<f32>,
        max_tokens: Option<i64>,
        reasoning_effort: Option<String>,
        response_format: Option<String>,
    ) -> PyResult<Self> {
        let response_format = match response_format.as_deref() {
            None | Some("text") => None,
            Some("json") | Some("json_object") => Some(pie::llm::ResponseFormat::JsonObject),
            Some(other) => {
                return Err(pyo3::exceptions::PyValueError::new_err(format!(
                    "response_format 只收 \"text\" / \"json_object\"，收到 {other:?}"
                )));
            }
        };
        Ok(Self {
            model,
            temperature,
            max_tokens,
            reasoning_effort,
            response_format,
        })
    }

    /// 用哪个模型（`None` = 跟随 `Pie` / 配置）。
    #[getter]
    fn model(&self) -> Option<String> {
        self.model.clone()
    }

    #[getter]
    fn temperature(&self) -> Option<f32> {
        self.temperature
    }

    #[getter]
    fn max_tokens(&self) -> Option<i64> {
        self.max_tokens
    }

    #[getter]
    fn reasoning_effort(&self) -> Option<String> {
        self.reasoning_effort.clone()
    }

    /// `"text"` / `"json_object"`（没给 → `None` = 默认 `text`）。
    #[getter]
    fn response_format(&self) -> Option<&'static str> {
        self.response_format
            .map(|f| match f {
                pie::llm::ResponseFormat::JsonObject => "json_object",
                pie::llm::ResponseFormat::Text => "text",
            })
    }

    fn __repr__(&self) -> String {
        format!(
            "<pie.LlmOptions model={:?} temperature={:?} max_tokens={:?} effort={:?} format={:?}>",
            self.model, self.temperature, self.max_tokens, self.reasoning_effort, self.response_format
        )
    }
}

impl PyLlmOptions {
    /// Python 的 `pie.LlmOptions` → 核心库的 `pie::LlmOptions`（按次参数）。
    fn to_options(&self) -> LlmOptions {
        LlmOptions {
            model: self.model.clone(),
            temperature: self.temperature,
            max_tokens: self.max_tokens,
            reasoning_effort: self.reasoning_effort.clone(),
            response_format: self.response_format.unwrap_or_default(),
            ..Default::default()
        }
    }
}


/// 一次调用的**原始结果**（= Rust `pie::Completion`；`Llm.complete(..)` 回它）。
///
/// 与 `text` / `json` 那些便捷方法的区别：这里能看到 `reasoning`（思考原文）、
/// `tool_calls`（模型请求的工具调用，**未执行**）和 `usage`（这次到底花了多少）。
#[pyclass(name = "Completion", module = "pie")]
pub struct PyCompletion {
    /// 正文（可能为空字符串：例如只回了工具调用时）。
    #[pyo3(get)]
    content: String,
    /// 思考过程原文（模型/端点不返回就是 `None`）。
    #[pyo3(get)]
    reasoning: Option<String>,
    /// 模型请求的工具调用（OpenAI 形状；`Llm` **不**执行它们 —— 那是 `Pie::chat`）。
    #[pyo3(get)]
    tool_calls: Py<PyAny>,
    /// 这次的用量：`{calls, prompt_tokens, completion_tokens, total_tokens}`。
    #[pyo3(get)]
    usage: Py<PyAny>,
}

#[pymethods]
impl PyCompletion {
    fn as_dict(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let d = PyDict::new(py);
        d.set_item("content", self.content.clone())?;
        d.set_item("reasoning", self.reasoning.clone())?;
        d.set_item("tool_calls", self.tool_calls.clone_ref(py))?;
        d.set_item("usage", self.usage.clone_ref(py))?;
        Ok(d.into_any().unbind())
    }

    fn __repr__(&self) -> String {
        format!(
            "<pie.Completion content={} chars, reasoning={}, tool_calls=? >",
            self.content.chars().count(),
            self.reasoning
                .as_ref()
                .map(|r| r.chars().count())
                .unwrap_or(0)
        )
    }
}

impl PyCompletion {
    fn wrap(py: Python<'_>, got: pie::Completion) -> PyResult<Self> {
        let calls = crate::to_py(
            py,
            &serde_json::to_value(&got.tool_calls).unwrap_or_default(),
        )?;
        let u = got.usage;
        let usage = PyDict::new(py);
        usage.set_item("calls", 1)?;
        usage.set_item("prompt_tokens", u.prompt_tokens)?;
        usage.set_item("completion_tokens", u.completion_tokens)?;
        usage.set_item("total_tokens", u.total_tokens)?;
        Ok(Self {
            content: got.content,
            reasoning: got.reasoning,
            tool_calls: calls,
            usage: usage.into_any().unbind(),
        })
    }
}

// ---------------------------------------------------------------- Judgement

/// 一次判分的结果（`await llm.judge(...)` 的返回值）。
///
/// ```python
/// j = await pie.Pie().llm().judge(rubric, evidence)
/// j.score, j.passed(), j.error, j.unjudged, j.criteria[0]["quote"]
/// j.to_dict()          # 直接 json.dump / 落 reward-details.json
/// ```
#[pyclass(name = "Judgement", module = "pie", skip_from_py_object)]
#[derive(Clone)]
pub struct PyJudgement {
    pub inner: pie::Judgement,
}

#[pymethods]
impl PyJudgement {
    /// `Σ(weight × score) / Σweight`（0..1）
    #[getter]
    fn score(&self) -> f64 {
        self.inner.score
    }

    #[getter]
    fn threshold(&self) -> f64 {
        self.inner.threshold
    }

    /// 非空 = 没判成（基础设施问题，≠ 判了不过）
    #[getter]
    fn error(&self) -> &str {
        &self.inner.error
    }

    /// 这次是否命中了 `Pie` 的 prompt 缓存 / tape
    #[getter]
    fn cached(&self) -> bool {
        false
    }

    /// rubric 里有、模型没判的 id（非空时 `passed()` 一律 False）
    #[getter]
    fn unjudged(&self) -> Vec<String> {
        self.inner.unjudged.clone()
    }

    /// 模型多给的 id（已忽略，只为排查留痕）
    #[getter]
    fn extra(&self) -> Vec<String> {
        self.inner.extra.clone()
    }

    /// 逐条结果：`[{"id","weight","type","met","value","score","quote"}]`
    #[getter]
    fn criteria(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        crate::to_py(py, &self.inner.criteria)
    }

    /// 判成 + 每条都判了 + 分数达标。
    fn passed(&self) -> bool {
        self.inner.passed()
    }

    fn to_dict(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        crate::to_py(py, &self.inner)
    }

    fn __repr__(&self) -> String {
        format!(
            "<pie.Judgement score={:.2} threshold={:.2} criteria={} error={:?}>",
            self.inner.score,
            self.inner.threshold,
            self.inner.criteria.len(),
            self.inner.error
        )
    }
}

// ---------------------------------------------------------------- 参数转换

/// `spec`：字符串 / `os.PathLike` → 当文件路径读（`.json` / `.toml`）；其余 → 当 JSON 值。
///
/// 返回 `Err(String)` 而不是 `PyErr`：“评分表不合法”是**调用方的输入问题**，按契约要进
/// `Judgement.error`（不抛异常），否则 rewardkit criterion 会因一条错 rubric 整份崩掉。
/// `llm(messages, ..)` / `chat(..)` 的入参：`str`（一条 user 消息）或 `[{role, content}, …]`。
pub(crate) fn messages_from_py(value: &Bound<'_, PyAny>) -> PyResult<Vec<pie::llm::Message>> {
    if let Ok(text) = value.extract::<String>() {
        return Ok(vec![pie::llm::Message::user(text)]);
    }
    let json = crate::py_to_json(value)?;
    serde_json::from_value(json).map_err(|e| {
        pyo3::exceptions::PyTypeError::new_err(format!(
            "messages 收 str 或 [{{role, content}}, …]：{e}"
        ))
    })
}

fn rubric_from_py(spec: &Bound<'_, PyAny>) -> std::result::Result<Rubric, String> {
    if let Some(path) = spec_path(spec) {
        return Rubric::load(std::path::Path::new(&path)).map_err(|e| e.to_string());
    }
    let json = crate::py_to_json(spec).map_err(|e| e.to_string())?;
    Rubric::from_json(&json).map_err(|e| e.to_string())
}

/// 取 `str` / `pathlib.Path` 里的路径（判分侧经常直接传 `Path`）。
fn spec_path(spec: &Bound<'_, PyAny>) -> Option<String> {
    if let Ok(text) = spec.extract::<String>() {
        return Some(text);
    }
    if spec.hasattr("__fspath__").unwrap_or(false) {
        if let Ok(value) = spec.call_method0("__fspath__") {
            if let Ok(text) = value.extract::<String>() {
                return Some(text);
            }
        }
    }
    None
}

/// `evidence`：字符串 → 回答正文；对象 → 按字段解析。
fn evidence_from_py(evidence: &Bound<'_, PyAny>) -> PyResult<Evidence> {
    let json = crate::py_to_json(evidence)?;
    Ok(Evidence::from_value(&json))
}

// ---------------------------------------------------------------- Chat 的产物
// （`Outcome` → dict 在 `chat.rs` 里，那边是唯一的消费方）

// ---------------------------------------------------------------- 去重器

/// 把 Python 对象包成 `Sample<Value>`（`id` 用 JSON 的短哈希，`meta` 空）。
fn as_item(value: &Bound<'_, PyAny>) -> PyResult<pie::Sample<Value>> {
    let data = crate::py_to_json(value)?;
    Ok(pie::Sample::with_meta(
        String::new(),
        data,
        pie::Meta::default(),
    ))
}

fn dedup_err(e: PieErrorCore) -> PyErr {
    pie_error(e)
}

/// 严格相等去重：指纹完全一样才算重复。key 默认取 JSON 的 `text` 字段。
///
/// ```python
/// d = pie.ExactDeduper()                  # 默认 text
/// d = pie.ExactDeduper(key="id")          # 指定字段
/// d = pie.ExactDeduper(whole=True)        # 整条记录相等才算重
/// d.add({"text": "x"})                    # True = 第一次见到
/// ```
#[pyclass(name = "ExactDeduper", module = "pie")]
pub struct PyExactDeduper {
    pub inner: Mutex<pie::ExactDeduper>,
}

#[pymethods]
impl PyExactDeduper {
    #[new]
    #[pyo3(signature = (*, key=None, whole=false))]
    fn new(key: Option<&str>, whole: bool) -> Self {
        let mut d = pie::ExactDeduper::new();
        if whole {
            d = d.whole();
        } else if let Some(k) = key {
            d = d.field(Box::leak(k.to_string().into_boxed_str()));
        }
        Self {
            inner: Mutex::new(d),
        }
    }

    /// 这条见过没？`True` = 第一次见到（并已记下）。
    fn add(&self, value: &Bound<'_, PyAny>) -> PyResult<bool> {
        let item = as_item(value)?;
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        pie::Deduper::accept(&mut *guard, &item).map_err(dedup_err)
    }
}

/// **Simhash**：64 bit 指纹，汉明距离 ≤ 阈值算重复（默认 10）。
///
/// ```python
/// d = pie.SimhashDeduper(hamming=10, key="text")
/// ```
#[pyclass(name = "SimhashDeduper", module = "pie")]
pub struct PySimhashDeduper {
    pub inner: Mutex<pie::SimhashDeduper>,
}

#[pymethods]
impl PySimhashDeduper {
    #[new]
    #[pyo3(signature = (hamming=10, *, key=None, whole=false))]
    fn new(hamming: u32, key: Option<&str>, whole: bool) -> Self {
        let mut d = pie::SimhashDeduper::new().hamming(hamming);
        if whole {
            d = d.whole();
        } else if let Some(k) = key {
            d = d.field(Box::leak(k.to_string().into_boxed_str()));
        }
        Self {
            inner: Mutex::new(d),
        }
    }

    /// 这段文本的 64 bit 指纹（调试/测试用）。
    fn hash(&self, text: &str) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .hash(text)
    }

    fn add(&self, value: &Bound<'_, PyAny>) -> PyResult<bool> {
        let item = as_item(value)?;
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        pie::Deduper::accept(&mut *guard, &item).map_err(dedup_err)
    }
}

/// **Minhash**：Jaccard 相似度 ≥ 阈值算重复（默认 0.85）。
///
/// ```python
/// d = pie.MinhashDeduper(jaccard=0.85, shingle=5, key="text")
/// ```
#[pyclass(name = "MinhashDeduper", module = "pie")]
pub struct PyMinhashDeduper {
    pub inner: Mutex<pie::MinhashDeduper>,
}

#[pymethods]
impl PyMinhashDeduper {
    #[new]
    #[pyo3(signature = (jaccard=0.85, shingle=5, k=64, *, key=None, whole=false))]
    fn new(jaccard: f32, shingle: usize, k: usize, key: Option<&str>, whole: bool) -> Self {
        let mut d = pie::MinhashDeduper::new()
            .jaccard(jaccard)
            .shingle(shingle)
            .k(k);
        if whole {
            d = d.whole();
        } else if let Some(k) = key {
            d = d.field(Box::leak(k.to_string().into_boxed_str()));
        }
        Self {
            inner: Mutex::new(d),
        }
    }

    fn add(&self, value: &Bound<'_, PyAny>) -> PyResult<bool> {
        let item = as_item(value)?;
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        pie::Deduper::accept(&mut *guard, &item).map_err(dedup_err)
    }
}

// ---------------------------------------------------------------- 注册

pub fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PyPie>()?;
    m.add_class::<crate::chat::PyChat>()?;
    m.add_class::<PyLlmOptions>()?;
    m.add_class::<PyCompletion>()?;
    m.add_class::<PyJudgement>()?;
    m.add_class::<PyExactDeduper>()?;
    m.add_class::<PySimhashDeduper>()?;
    m.add_class::<PyMinhashDeduper>()?;
    Ok(())
}

/// `fork` 的共用实现：`name` 给了就当子会话的名字（团队里按名字寻址）。
fn fork_with(
    pie: &pie::Pie,
    name: Option<&str>,
    how: pie::Inherit<'_>,
) -> Result<pie::Pie, pie::Error> {
    match name {
        Some(n) => pie.fork(how, pie::Name::Id(n)),
        None => pie.fork(how, pie::Name::Auto),
    }
}
