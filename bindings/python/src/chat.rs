//! `PyChat`：Python 侧的可链式对话流（`await p.chat("a").chat("b")`）。
//!
//! 与 Rust 的 `pie::Chat` 一一对应，只多一层“攒步骤、跑的时候再拼”的壳：Python 里没法把闭包
//! 存进一个惰性 builder 的泛型生命周期里，所以这里存 `Step` 列表，`run()` 时才把这些步骤
//! 折叠成真正的 `pie::Chat`（闭包在这一刻现造，正好满足它的 `'a`）。

use pyo3::prelude::*;
use pyo3::types::PyDict;

use crate::batch::PyPie;

/// 一步（`chat` / `then` / `until` / `max_turns` / `tools` / `on_turn`）。
enum Step {
    /// 一条或多条消息（`chat("…")` 或 `chat([{role, content}, …])`）。
    Messages(Vec<pie::llm::Message>),
    Then(Py<PyAny>),
    MaxTurns(usize),
    OnTurn(Py<PyAny>),
    MaxSteps(usize),
    ParallelTools(bool),
    Tools(pie::tools::Registry),
}

impl Step {
    /// 复制一步（`Py<PyAny>` 要显式 `clone_ref`，所以得拿着 GIL）。
    fn dup(&self, py: Python<'_>) -> Self {
        match self {
            Step::Messages(msgs) => Step::Messages(msgs.clone()),
            Step::MaxTurns(n) => Step::MaxTurns(*n),
            Step::MaxSteps(n) => Step::MaxSteps(*n),
            Step::ParallelTools(on) => Step::ParallelTools(*on),
            Step::Tools(reg) => Step::Tools(reg.clone()),
            Step::Then(cb) => Step::Then(cb.clone_ref(py)),
            Step::OnTurn(cb) => Step::OnTurn(cb.clone_ref(py)),
        }
    }
}

/// `tools()` 的入参：`None` / `""`（无工具）、`"core"`（全量）、`"read,ls"`（说明）、
/// 或一张 `pie.Registry` —— 与 `Pie.tools` / `Batch.tools` 同一个口子。
fn registry_of(pie: &PyPie, tools: Option<&Bound<'_, PyAny>>) -> PyResult<pie::tools::Registry> {
    crate::tools::registry_from_py(pie.read()?.config(), tools)
}

/// 一条对话流：惰性，`await`（或 `.run()`）才真跑。
///
/// ```python
/// out = await p.chat("先读 seeds.jsonl").chat("再扩 3 个场景")
/// out = await p.chat("再扩 3 个场景").until(lambda t: "已无新增" in t).max_turns(6)
/// ```
#[pyclass(module = "pie", name = "Chat")]
pub struct PyChat {
    pie: PyPie,
    steps: Vec<Step>,
}

impl PyChat {
    pub fn new(pie: PyPie) -> Self {
        Self {
            pie,
            steps: Vec::new(),
        }
    }

    /// 追加一句（给 `PyPie.chat(..)` 用：那里拿不到 `PyRefMut`）。
    pub fn chain_messages(mut self, messages: Vec<pie::llm::Message>) -> Self {
        self.steps.push(Step::Messages(messages));
        self
    }

    /// 把攒好的步骤折叠成 `pie::Chat` 并跑完。
    async fn run_inner(self) -> PyResult<Py<PyAny>> {
        let mut steps = self.steps.into_iter();
        let Some(first) = steps.next() else {
            return Err(pyo3::exceptions::PyValueError::new_err(
                "Chat 队列为空：至少要说一句（chat）",
            ));
        };
        let mut pie = self.pie.write()?;
        let mut chat = match first {
            Step::Messages(msgs) => pie.chat(msgs),
            _ => {
                return Err(pyo3::exceptions::PyValueError::new_err(
                    "第一步必须是 chat(..)",
                ));
            }
        };
        for step in steps {
            chat = match step {
                Step::Messages(msgs) => chat.chat(msgs),
                Step::MaxTurns(n) => chat.max_turns(n),
                Step::MaxSteps(n) => chat.max_steps(n),
                Step::ParallelTools(on) => chat.parallel_tools(on),
                Step::Tools(reg) => chat.tools(reg),
                // 回调 `(index, stage_index, answer, messages) -> str | None`；
                // 返回 None = 这一段结束（Rust 的 `then` 语义）
                // 回调可以是**同步函数，也可以是 `async def`**：是协程就在 asyncio loop 上 await
                // 完再取返回值。这样策略里能 await 模型/判分/外部命令，而不只是拼字符串。
                Step::Then(cb) => {
                    let owner = self.pie.clone();
                    chat.then(move |pie: &pie::Pie, r: pie::Round| {
                        let scope = owner.callback_scope(pie);
                        let cb = Python::attach(|py| cb.clone_ref(py));
                        async move {
                            let _scope = scope;
                            // 在 tokio 任务里：先从 task-local 拿 loop，拿不到再问当前线程
                            let locals =
                                Python::attach(pyo3_async_runtimes::tokio::get_current_locals)
                                    .ok()?;
                            pyo3_async_runtimes::tokio::scope(locals, async move {
                                let got = Python::attach(|py| -> Option<Py<PyAny>> {
                                    let msgs = match crate::to_py(py, &r.messages) {
                                        Ok(m) => m,
                                        Err(e) => {
                                            e.print(py); // 参数转不过去也不该静默结束
                                            return None;
                                        }
                                    };
                                    match cb
                                        .call1(py, (r.index, r.stage_index, r.answer.clone(), msgs))
                                    {
                                        Ok(v) => Some(v),
                                        Err(e) => {
                                            // 策略抛异常 = 这一段结束。**打 traceback**：静默停链最难查
                                            e.print(py);
                                            None
                                        }
                                    }
                                })?;
                                let (is_none, is_awaitable) = Python::attach(|py| {
                                    (
                                        got.is_none(py),
                                        got.bind(py).hasattr("__await__").unwrap_or(false),
                                    )
                                });
                                if is_none {
                                    return None; // None = 这一段结束（与同步回调同义）
                                }
                                let value = if is_awaitable {
                                    let fut = Python::attach(|py| {
                                        pyo3_async_runtimes::tokio::into_future(got.into_bound(py))
                                    })
                                    .ok()?;
                                    match fut.await {
                                        Ok(v) => v,
                                        Err(e) => {
                                            Python::attach(|py| e.print(py)); // 同上：别静默
                                            return None;
                                        }
                                    }
                                } else {
                                    got
                                };
                                Python::attach(|py| value.extract::<String>(py).ok())
                            })
                            .await
                        }
                    })
                }
                // `on_turn(index, stage_index, answer)`
                Step::OnTurn(cb) => chat.on_turn(move |r: &pie::Round| {
                    Python::attach(|py| {
                        if let Err(e) = cb.call1(py, (r.index, r.stage_index, r.answer.clone())) {
                            e.print(py);
                        }
                    });
                }),
            };
        }
        let out = chat
            .run()
            .await
            .map_err(|e| Python::attach(|_| crate::pie_error(e)))?;
        Python::attach(|py| {
            let d = PyDict::new(py);
            d.set_item("text", &out.text)?;
            d.set_item("texts", out.texts.clone())?;
            d.set_item("steps", out.steps)?;
            Ok(d.into_any().unbind())
        })
    }
}

#[pymethods]
impl PyChat {
    /// 再说一句（或一批消息）。返回自身 → 可链。
    ///
    /// `chat("…")`、`chat([{"role": "user", "content": "…"}, …])`；
    /// **开头的 `system` 消息换掉 system prompt 的基础层**（= 改提示词的唯一入口），
    /// 其余层（AGENTS.md / 记忆 / 运行时状态）照旧拼。
    fn chat<'py>(
        mut slf: PyRefMut<'py, Self>,
        value: &Bound<'py, PyAny>,
    ) -> PyResult<PyRefMut<'py, Self>> {
        let msgs = crate::batch::messages_from_py(value)?;
        slf.steps.push(Step::Messages(msgs));
        Ok(slf)
    }

    /// 入队**一段策略**（= Rust `Chat::then`）：回调 `(index, stage_index, answer, messages)`，
    /// 返回一句 `str` 就注入成下一条 user 消息继续跑，返回 `None` = 这一段结束。
    ///
    /// 这一段是**循环体** → 必须配 `max_turns(n)`（否则报 `Args`）。
    fn then(mut slf: PyRefMut<'_, Self>, f: Py<PyAny>) -> PyRefMut<'_, Self> {
        slf.steps.push(Step::Then(f));
        slf
    }

    /// 最多跑几个回合。
    fn max_turns(mut slf: PyRefMut<'_, Self>, n: usize) -> PyRefMut<'_, Self> {
        slf.steps.push(Step::MaxTurns(n));
        slf
    }

    /// 每步的步数上限（= Rust `Chat::max_steps`）。
    fn max_steps(mut slf: PyRefMut<'_, Self>, n: usize) -> PyRefMut<'_, Self> {
        slf.steps.push(Step::MaxSteps(n));
        slf
    }

    /// **从这一步起**换工具集（= Rust `Chat::tools`）：`str`（`--tools` 说明）或 `pie.Registry`。
    ///
    /// 不消耗回合：`p.chat(a).tools("read").chat(b)` —— `a` 用 `Pie` 的默认，`b` 用 `read`。
    /// 想整条链都换就直接 `p.tools(..).chat(..)`（不用这一步）。
    #[pyo3(signature = (tools=None))]
    fn tools<'py>(
        mut slf: PyRefMut<'py, Self>,
        tools: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<PyRefMut<'py, Self>> {
        let reg = registry_of(&slf.pie, tools)?;
        slf.steps.push(Step::Tools(reg));
        Ok(slf)
    }

    /// 工具并行（= Rust `Chat::parallel_tools`）。
    fn parallel_tools(mut slf: PyRefMut<'_, Self>, on: bool) -> PyRefMut<'_, Self> {
        slf.steps.push(Step::ParallelTools(on));
        slf
    }

    /// 每轮钩子：`lambda index, stage_index, answer: None`（副作用用）。
    fn on_turn(mut slf: PyRefMut<'_, Self>, f: Py<PyAny>) -> PyRefMut<'_, Self> {
        slf.steps.push(Step::OnTurn(f));
        slf
    }

    /// 显式终止符：`out = await chain.run()`（可以重复调用：步骤只读复制）。
    fn run(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let steps = self.steps.iter().map(|s| s.dup(py)).collect();
        let chat = PyChat {
            pie: self.pie.clone(),
            steps,
        };
        pyo3_async_runtimes::tokio::future_into_py(py, async move { chat.run_inner().await })
            .map(|o| o.unbind())
    }

    /// 让 `await chain` 也能直接用（`__await__` 必须交回一个**迭代器**，所以取它的
    /// `__await__` 再返回）。
    fn __await__(slf: PyRef<'_, Self>, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let coro = slf.run(py)?;
        Ok(coro.bind(py).call_method0("__await__")?.unbind())
    }
}
