//! `PyChat`：Python 侧的可链式对话流（`await p.chat("a").chat("b")`）。
//!
//! 与 Rust 的 `pie::Chat` 一一对应，只多一层“攒步骤、跑的时候再拼”的壳：Python 里没法把闭包
//! 存进一个惰性 builder 的泛型生命周期里，所以这里存 `Step` 列表，`run()` 时才把这些步骤
//! 折叠成真正的 `pie::Chat`（闭包在这一刻现造，正好满足它的 `'a`）。

use pyo3::prelude::*;
use pyo3::types::PyDict;

use pie::Pie;

/// 一步（`chat` / `then` / `until` / `max_turns` / `tools` / `on_turn`）。
enum Step {
    Text(String),
    Then(Py<PyAny>),
    Until(Py<PyAny>),
    MaxTurns(usize),
    OnTurn(Py<PyAny>),
    MaxSteps(usize),
    ParallelTools(bool),
    Json(bool),
    Tools(pie::tools::Registry),
}

impl Step {
    /// 复制一步（`Py<PyAny>` 要显式 `clone_ref`，所以得拿着 GIL）。
    fn dup(&self, py: Python<'_>) -> Self {
        match self {
            Step::Text(t) => Step::Text(t.clone()),
            Step::MaxTurns(n) => Step::MaxTurns(*n),
            Step::MaxSteps(n) => Step::MaxSteps(*n),
            Step::ParallelTools(on) => Step::ParallelTools(*on),
            Step::Json(on) => Step::Json(*on),
            Step::Tools(reg) => Step::Tools(reg.clone()),
            Step::Then(cb) => Step::Then(cb.clone_ref(py)),
            Step::Until(cb) => Step::Until(cb.clone_ref(py)),
            Step::OnTurn(cb) => Step::OnTurn(cb.clone_ref(py)),
        }
    }
}

/// `tools()` 的入参：`"read,ls"`（按 `--tools` 说明裁内置）或一张 `pie.Registry`。
fn registry_of(pie: &Pie, tools: &Bound<'_, PyAny>) -> PyResult<pie::tools::Registry> {
    if let Ok(spec) = tools.extract::<String>() {
        Ok(pie::IntoTools::into_tools(
            spec.as_str(),
            pie.config().tool_defaults(),
        ))
    } else if let Ok(reg) = tools.cast::<crate::PyRegistry>() {
        Ok(reg.borrow().inner.clone())
    } else {
        Err(pyo3::exceptions::PyTypeError::new_err(
            "tools() 收字符串（--tools 说明）或 pie.Registry",
        ))
    }
}

/// 一条对话流：惰性，`await`（或 `.run()`）才真跑。
///
/// ```python
/// out = await p.chat("先读 seeds.jsonl").chat("再扩 3 个场景")
/// out = await p.chat("再扩 3 个场景").until(lambda t: "已无新增" in t).max_turns(6)
/// ```
#[pyclass(module = "pie", name = "Chat")]
pub struct PyChat {
    pie: Pie,
    steps: Vec<Step>,
}

impl PyChat {
    pub fn new(pie: Pie) -> Self {
        Self {
            pie,
            steps: Vec::new(),
        }
    }

    /// 追加一句（给 `PyPie.chat(..)` 用：那里拿不到 `PyRefMut`）。
    pub fn chain_chat(mut self, text: String) -> Self {
        self.steps.push(Step::Text(text));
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
        let mut chat = match first {
            Step::Text(t) => self.pie.chat(t),
            _ => {
                return Err(pyo3::exceptions::PyValueError::new_err(
                    "第一步必须是 chat(..)",
                ));
            }
        };
        for step in steps {
            chat = match step {
                Step::Text(t) => chat.chat(t),
                Step::MaxTurns(n) => chat.max_turns(n),
                Step::MaxSteps(n) => chat.max_steps(n),
                Step::ParallelTools(on) => chat.parallel_tools(on),
                Step::Json(on) => chat.json(on),
                Step::Tools(reg) => chat.tools(reg),
                Step::Then(cb) => chat.then(move |prev: &str| {
                    Python::attach(|py| {
                        cb.call1(py, (prev,))
                            .ok()
                            .and_then(|v| v.extract::<String>(py).ok())
                            .unwrap_or_default()
                    })
                }),
                // Python 侧仍只给“本轮答复”（`Round` 是 Rust 的视图，不透到 Python）。
                // `until("子串")` 也支持：传 `str` 就是子串匹配，传 callable 就调用。
                Step::Until(cb) => {
                    let needle = Python::attach(|py| cb.extract::<String>(py).ok());
                    match needle {
                        Some(needle) => chat.until(needle),
                        None => chat.until(move |r: pie::Round| {
                            Python::attach(|py| {
                                cb.call1(py, (r.last,))
                                    .ok()
                                    .and_then(|v| v.extract::<bool>(py).ok())
                                    .unwrap_or(false)
                            })
                        }),
                    }
                }
                Step::OnTurn(cb) => chat.on_turn(move |r: &pie::Round| {
                    Python::attach(|py| {
                        let _ = cb.call1(py, (r.round, r.last.clone()));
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
    /// 再说一句（静态文本）。返回自身 → 可链。
    fn chat(mut slf: PyRefMut<'_, Self>, text: String) -> PyRefMut<'_, Self> {
        slf.steps.push(Step::Text(text));
        slf
    }

    /// 下一句由上一轮答复算出来（`lambda prev: str`）。
    fn then(mut slf: PyRefMut<'_, Self>, f: Py<PyAny>) -> PyRefMut<'_, Self> {
        slf.steps.push(Step::Then(f));
        slf
    }

    /// 每轮后判定：真 → 提前结束整条链。
    fn until(mut slf: PyRefMut<'_, Self>, f: Py<PyAny>) -> PyRefMut<'_, Self> {
        slf.steps.push(Step::Until(f));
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
    fn tools<'py>(
        mut slf: PyRefMut<'py, Self>,
        tools: &Bound<'_, PyAny>,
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

    /// 这条链**每一回合**都要合法 JSON（`response_format: json_object`）。
    ///
    /// 只**要求**不**解析**：答复仍是 `str`（要 `T` 用 `llm.json(..)` 或自己 `json.loads`）。
    #[pyo3(signature = (on=true))]
    fn json(mut slf: PyRefMut<'_, Self>, on: bool) -> PyRefMut<'_, Self> {
        slf.steps.push(Step::Json(on));
        slf
    }

    /// 每轮钩子（`lambda i, text: None`），副作用用。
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
