//! 进度：**薄封装核心库的 [`pie::ProgressState`] / [`pie::ProgressBar`]**。
//!
//! 这里一行渲染逻辑都没有 —— 条怎么画、什么时候节流、非 tty 怎么退化、没有 `total` 时怎么只报计数，
//! 全在核心库（`indicatif` + `render_bar`）里。Python 侧只负责「谁来喂数」（`_batch.py` 的编排循环）。
//!
//! 为什么要有这一层：Python 的 `pie.batch` 是 asyncio 编排（回调是 Python 函数/coroutine），
//! 但**呈现**不该跟着分裂成第二套 —— 两套进度条会各自漂移（宽度、节流、收尾、颜色判定），
//! 实测已经漂过一次。所以：**编排在 Python，渲染在 Rust**。

use pyo3::prelude::*;

use pie::{ProgressBar, ProgressState};

/// 进度快照（= 核心库 [`pie::ProgressState`]，字段一一对应）。
///
/// 口径（与 Rust 完全一致）：
/// - `done` = **处理完的输入条数**（含失败与被 `filter`/`dedup` 丢掉的）；
/// - `total` = 源里的条数（`list` 源有；jsonl 流式源没有 → `None`）；
/// - `elapsed` 在 Python 侧是**秒**（`float`），核心库是 `Duration`。
#[pyclass(name = "ProgressState", module = "pie", skip_from_py_object)]
#[derive(Clone, Copy)]
pub struct PyProgressState {
    pub(crate) inner: ProgressState,
}

#[pymethods]
impl PyProgressState {
    #[new]
    #[pyo3(signature = (done=0, kept=0, dropped=0, failed=0, total=None, elapsed=0.0))]
    fn new(
        done: u64,
        kept: u64,
        dropped: u64,
        failed: u64,
        total: Option<u64>,
        elapsed: f64,
    ) -> Self {
        Self {
            inner: ProgressState {
                done,
                kept,
                dropped,
                failed,
                total,
                elapsed: std::time::Duration::from_secs_f64(elapsed.max(0.0)),
            },
        }
    }

    #[getter]
    fn done(&self) -> u64 {
        self.inner.done
    }
    #[getter]
    fn kept(&self) -> u64 {
        self.inner.kept
    }
    #[getter]
    fn dropped(&self) -> u64 {
        self.inner.dropped
    }
    #[getter]
    fn failed(&self) -> u64 {
        self.inner.failed
    }
    /// 总条数（源能预先给出时才有；jsonl 流式源 / `flat_map` 之后是 `None`）。
    #[getter]
    fn total(&self) -> Option<u64> {
        self.inner.total
    }
    /// 已跑秒数。
    #[getter]
    fn elapsed(&self) -> f64 {
        self.inner.elapsed.as_secs_f64()
    }

    /// 一行文本形态（纯函数，不碰终端）：有 `total` 是 `[████░░░░] 3/8 38% · ✓ 3`，否则 `3 条 · ✓ 3`。
    ///
    /// 给「自己接 sink、想写日志」的场景用；内建进度条不用它。
    fn line(&self) -> String {
        self.inner.line()
    }

    /// 完成比例（`total` 未知 → `None`）。
    fn fraction(&self) -> Option<f64> {
        self.inner.fraction()
    }

    fn __repr__(&self) -> String {
        format!("<ProgressState {}>", self.inner.line())
    }
}

/// 内建进度条（= 核心库 [`pie::ProgressBar`]）：stderr 上一行，`indicatif` 画。
///
/// 三条硬约束由核心库自己守（Python 侧不用再判）：只写 stderr、**stderr 不是 tty 时自动关**、
/// 没有 `total` 时只报计数不画假条。
#[pyclass(name = "ProgressBar", module = "pie")]
pub struct PyProgressBar {
    inner: ProgressBar,
}

#[pymethods]
impl PyProgressBar {
    /// stderr 上一行刷新（非 tty / CI 里自动什么都不画）。
    #[staticmethod]
    fn basic() -> Self {
        Self {
            inner: ProgressBar::basic(),
        }
    }

    /// 什么都不画。
    #[staticmethod]
    fn off() -> Self {
        Self {
            inner: ProgressBar::off(),
        }
    }

    /// 进度条**上面那行**的状态文字（随 `update` 一起就地刷新，不打日志）。
    fn note(&self, text: &str) {
        ProgressBar::note(&self.inner, text);
    }

    /// 进度条开着吗（非 tty / `off()` → False）。不开时调用方该退回打日志。
    fn is_on(&self) -> bool {
        self.inner.is_on()
    }

    /// 喂一次读数（`Batch` 每处理完一条调一次）。
    fn update(&self, state: &PyProgressState) {
        pie::Progress::update(&self.inner, &state.inner);
    }

    /// 收尾：定格最后一行 + 换行（不调的话最后一行会连在日志里）。
    fn finish(&self, state: &PyProgressState) {
        pie::Progress::finish(&self.inner, &state.inner);
    }

    fn __repr__(&self) -> String {
        "<ProgressBar>".to_string()
    }
}

pub fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PyProgressState>()?;
    m.add_class::<PyProgressBar>()?;
    Ok(())
}
