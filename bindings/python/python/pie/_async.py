"""asyncio 那一层胶水（M5）：`await session.aturn(...)` + `async for ev in session.events()`。

为什么胶水在 Python 侧（规划 §5.2 的三个坑）：

1. **事件怎么给**：Rust 侧从 tokio 线程回调，只能经 `loop.call_soon_threadsafe(queue.put_nowait, ev)`
   ——`asyncio.Queue` 不是线程安全的。用户代码仍然不在 tokio 线程上跑。
2. **取消语义**：用 `shield` 保护 Rust 回合，收到取消后调 `session.stop()`，
   让 Rust 中断请求、回填工具结果并发完结束事件，再向调用方抛出 `CancelledError`。
3. **loop / runtime 生命周期**：Rust 侧用的是**进程级** runtime（`pyo3_async_runtimes::tokio`），
   不随 asyncio loop 生死；但事件队列是按 loop 的 —— **一个进程一个 loop 最稳**
   （`asyncio.run()` 跑两次：第二次的事件队列是新 loop 的，没问题；跨线程同时用两个 loop 才要小心）。
"""

from __future__ import annotations

import asyncio
from typing import Any

__all__ = ["aturn"]

# 哨兵：Rust 侧回合结束时推 `None`，这里换成它；用户看不到（迭代器见到就停）
_DONE = object()


class _Events:
    """`async for ev in session.events()` 的迭代器：从队列取事件，见到哨兵就结束。"""

    __slots__ = ("_queue",)

    def __init__(self, queue: "asyncio.Queue[Any]") -> None:
        self._queue = queue

    def __aiter__(self) -> "_Events":
        return self

    async def __anext__(self) -> Any:
        item = await self._queue.get()
        if item is _DONE:
            # 同一个队列可能再次经 events() 取迭代器，也要立即结束。
            self._queue.put_nowait(_DONE)
            self._queue.task_done()
            raise StopAsyncIteration
        return item


async def aturn(
    session: Any,
    input: str,
    *,
    queue: "asyncio.Queue[Any]",
    max_steps: int | None = None,
    stream: bool | None = None,
    parallel_tools: bool | None = None,
    reasoning_effort: str | None = None,
    response_format: str | None = None,
) -> str:
    """`Session.aturn` 的实现体（Rust 侧只负责建队列 + 转交到这儿）。"""
    loop = asyncio.get_running_loop()

    ended = False

    def publish(payload: Any) -> None:
        nonlocal ended
        if not ended:
            ended = payload is None
            queue.put_nowait(_DONE if ended else payload)

    def sink(payload: Any) -> None:
        loop.call_soon_threadsafe(publish, payload)

    try:
        fut = session.turn_future(
            input,
            sink,
            max_steps,
            stream,
            parallel_tools,
            reasoning_effort,
            response_format,
        )
        try:
            return await asyncio.shield(fut)
        except asyncio.CancelledError:
            if not fut.done():
                session.stop()
            # 不能直接取消底层 future，否则 Rust 没机会写完历史或发 turn/completed。
            # 收尾期间再次 cancel 也不能打断它，调用者仍然收到最初的取消。
            while not fut.done():
                try:
                    await asyncio.shield(fut)
                except asyncio.CancelledError:
                    continue
                except Exception:
                    break
            if not fut.cancelled():
                fut.exception()
            raise
    finally:
        # 参数校验失败或 future 被取消时，Rust 可能没机会发结束事件。
        # 与已排队的事件保持顺序，正常完成时重复关闭也安全。
        loop.call_soon(publish, None)
