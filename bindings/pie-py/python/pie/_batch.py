"""`Batch` 的胶水层：阶段 / 旋钮 / 终端全在 Rust 侧（`pybatch.rs`），这里只留两件 Python 才做的事。

这里曾经是一整套 asyncio 编排（并发窗口、保序缓冲、`resume`、进度、`Stats` 各写一遍）——
两份实现会各自漂移（2026-11-23 就把进度条漂成了两套渲染）。现在只剩这一层壳：

- `Batch` / `Stats` / `Sample` / `ProgressBar` / `ProgressState` 全是 Rust 的类；
- 开批：**`p.batch(src, id=…)`**（= Rust `Pie::batch`）或 `pie.Batch(src, pie=p)`；
  本模块只剩 `async for` 与“在事件循环外求值”的两块胶水。

用法::

    import pie

    rows = await (
        pie.Pie().batch("prompts.jsonl", id="id")
           .concurrency(8)
           .map(lambda p, s: p.llm().text(f"用一句话概括：{s.data['text']}"))
           .dedup(pie.SimhashDeduper(hamming=10))
           .progress(pie.ProgressBar.basic())
           .collect()
    )

    async for sample in p.batch("units.jsonl", id="id").map(fn):
        ...                                   # 逐条到、不攒（O(并发)）
"""

from __future__ import annotations

from typing import Any

from ._pie_rs import Batch, ProgressBar, ProgressState, Sample, Stats

__all__ = ["Batch", "ProgressBar", "ProgressState", "Sample", "Stats"]


async def _defer(batch: Batch, name: str, extra: Any = None):
    """兜底：`collect()` 这类终端如果在**事件循环外**被求值（`asyncio.run(b.collect())`），
    Rust 那边拿不到 loop —— 先返回一个协程，进 loop 之后再调真正的实现。"""
    fn = getattr(batch, "_" + name)
    return await (fn(extra) if extra is not None else fn())


async def _anext_helper(batch: Batch) -> Sample:
    """`async for` 的实现细节：`None` → `StopAsyncIteration`（Python 侧协议，一行的事）。"""
    got = await batch.next()
    if got is None:
        raise StopAsyncIteration
    return got
