"""批处理：**编排在 Python 侧**（asyncio），Rust 只出原语（`pie.Pie` / 去重器 / jsonl 小工具）。

为什么编排放在 Python：Rust 的 `Batch` 阶段是 `async` 闭包，而 Python 回调是普通函数 / coroutine。
让 tokio 任务去 await 一个 Python coroutine 要跨语言传 waker、跨 FFI 传播取消、还要处理 loop 归属 ——
同一件事在 asyncio 里写一遍只要几百行，而且栈是纯 Python 的（好调试、好打断）。

用法::

    import pie

    rows = await (
        pie.batch("prompts.jsonl", id="id")
           .concurrency(8)
           .map(lambda llm, it: llm.text(f"用一句话概括：{it.data['text']}"))
           .dedup(pie.SimhashDeduper(hamming=10))
           .progress(pie.ProgressBar.basic())
           .collect()
    )
"""

from __future__ import annotations

import asyncio
import hashlib
import inspect
import json
import os
import sys
import time
from typing import Any, AsyncIterator, Callable, Iterable

from . import _pie_rs as _rs

__all__ = ["Batch", "Ctx", "Item", "ProgressBar", "ProgressState", "Stats", "batch"]

DEFAULT_CONCURRENCY = 4
"""默认并发度（`:concurrency(n)` 可改）。"""

_PROGRESS_INTERVAL = 0.1
"""进度最多 10 Hz（回调跑在 pipeline 里，太密会拖吞吐）。"""


# ---------------------------------------------------------------- 数据


class Item:
    """一条样本：`id`（去重/续跑的锚）、`data`、`meta`（来源行号 / 会话目录）、`error`。"""

    __slots__ = ("id", "data", "meta", "error")

    def __init__(
        self,
        id: str,
        data: Any,
        meta: dict | None = None,
        error: BaseException | None = None,
    ):
        self.id = id
        self.data = data
        self.meta = meta if meta is not None else {}
        self.error = error

    def __repr__(self) -> str:  # pragma: no cover - 只为可读性
        flags = f" error={self.error!r}" if self.error is not None else ""
        return f"<Item id={self.id} data={self.data!r}{flags}>"


class Stats:
    """一批跑完的汇总。"""

    __slots__ = ("items", "kept", "dropped", "failed", "elapsed", "failures")

    def __init__(self) -> None:
        self.items = 0
        self.kept = 0
        self.dropped = 0
        self.failed = 0
        self.elapsed = 0.0
        self.failures: list[tuple[str, BaseException]] = []

    def as_dict(self) -> dict:
        return {
            "items": self.items,
            "kept": self.kept,
            "dropped": self.dropped,
            "failed": self.failed,
            "elapsed": round(self.elapsed, 3),
            "failures": [(i, repr(e)) for i, e in self.failures[:20]],
        }

    def __repr__(self) -> str:
        return (
            f"<Stats kept={self.kept} dropped={self.dropped} failed={self.failed}"
            f" elapsed={self.elapsed:.1f}s>"
        )


class Ctx:
    """**一条样本**的上下文（每条一个，不跨条复用）。

    - `cx.llm`：这条 batch 的模型句柄（`await llm.text(..)`）——判分 / 抽取 / 分类用它；
    - **其余属性转发给 `llm`**：所以 `lambda llm, item: llm.text(..)` 也能直接写（省一层）。

    要“每条样本一条会话（带工具、多轮）”用 `p.spawn(..)` ——
    **别塞进 batch**：batch 负责纯数据变换（确定、可复现、便宜）。
    """

    __slots__ = ("llm", "item")

    def __init__(self, llm: Any, item: "Item"):
        self.llm = llm
        self.item = item

    def __getattr__(self, name: str) -> Any:
        # 只转发 `llm` 上没有 `Ctx` 自己的名字（`__slots__` 里的不会走到这里）
        return getattr(self.llm, name)

    def __repr__(self) -> str:  # pragma: no cover
        return "<Ctx>"


class ProgressState:
    """传给进度回调的快照：`done` = **处理完的输入条数**（含失败与被丢的）。"""

    __slots__ = ("done", "kept", "dropped", "failed", "total", "elapsed")

    def __init__(self, done, kept, dropped, failed, total, elapsed):
        self.done = done
        self.kept = kept
        self.dropped = dropped
        self.failed = failed
        self.total = total
        self.elapsed = elapsed

    def line(self) -> str:
        """一行文本形态（有 total 画条，没有只报计数）。"""
        if self.total:
            frac = min(self.done / self.total, 1.0)
            width = 10
            filled = round(frac * width)
            head = (
                f"[{'█' * filled}{'░' * (width - filled)}]"
                f" {self.done}/{self.total} {frac * 100:3.0f}%"
            )
        else:
            head = f"{self.done} 条"
        return (
            f"{head} · kept {self.kept} dropped {self.dropped} failed {self.failed}"
            f" · {self.elapsed:.0f}s"
        )

    def __repr__(self) -> str:  # pragma: no cover
        return f"<ProgressState {self.line()}>"


class ProgressBar:
    """内建的 stderr 进度条（默认关；`ProgressBar.basic()` 打开）。

    三条硬约束（与 Rust 侧一致）：只写 stderr、stderr 不是 tty 时自动什么都不写、
    没有 `total`（jsonl 流式源）时只报计数不画假条。
    """

    __slots__ = ("_enabled", "_last")

    def __init__(self, enabled: bool):
        self._enabled = enabled
        self._last = 0.0

    @staticmethod
    def basic() -> "ProgressBar":
        return ProgressBar(sys.stderr.isatty())

    @staticmethod
    def off() -> "ProgressBar":
        return ProgressBar(False)

    def update(self, state: ProgressState) -> None:
        if not self._enabled:
            return
        now = time.monotonic()
        if now - self._last < _PROGRESS_INTERVAL:
            return
        self._last = now
        sys.stderr.write("\r\x1b[K" + state.line())
        sys.stderr.flush()

    def finish(self, state: ProgressState) -> None:
        if not self._enabled:
            return
        sys.stderr.write("\r\x1b[K" + state.line() + "\n")
        sys.stderr.flush()


class _Dropped(Exception):
    """内部标记：被 `filter` / `dedup` 丢掉（不是错误）。"""


# ---------------------------------------------------------------- 源


def _line_id(line: str, doc: Any, id_field: str | None) -> str:
    if id_field is not None:
        value = doc.get(id_field) if isinstance(doc, dict) else None
        if not isinstance(value, str):
            raise ValueError(f"这条没有字符串字段 {id_field!r}（`id=` 指定用它的）：{line[:80]}")
        return value
    # 与 Rust 侧 `config::hash_id` 同口径：sha256 的前 16 个 hex 字符
    return hashlib.sha256(line.encode("utf-8")).hexdigest()[:16]


def _ids_of(path: str) -> list[str]:
    """读 jsonl 里已有的 `id`（`resume` 用；文件不在 → 空，坏行跳过）。"""
    ids: list[str] = []
    try:
        handle = open(path, "r", encoding="utf-8", errors="replace")
    except OSError:
        return ids
    with handle:
        for line in handle:
            try:
                row = json.loads(line)
            except ValueError:
                continue
            if isinstance(row, dict) and isinstance(row.get("id"), str):
                ids.append(row["id"])
    return ids


async def _items_from_path(path: str, id_field: str | None, bad_line: str) -> AsyncIterator[Item]:
    """逐行读 jsonl（IO 丢到线程里做，别阻塞事件循环）。"""
    handle = await asyncio.to_thread(open, path, "r", encoding="utf-8", errors="replace")
    try:
        lineno = 0
        while True:
            line = await asyncio.to_thread(handle.readline)
            if not line:
                break
            lineno += 1
            text = line.strip().lstrip("\ufeff")
            if not text:
                continue
            try:
                doc = json.loads(text)
            except json.JSONDecodeError as e:
                if str(bad_line).lower() == "fail":
                    raise ValueError(f"{path}:{lineno}: 坏行 {e}") from None
                continue
            yield Item(_line_id(text, doc, id_field), doc, {"source": path, "line": lineno})
    finally:
        await asyncio.to_thread(handle.close)


async def _items_from_iterable(source: Iterable[Any]) -> AsyncIterator[Item]:
    for n, value in enumerate(source):
        yield Item(f"#{n}", value)


# ---------------------------------------------------------------- 阶段执行


async def _call(fn: Callable, make_ctx: Callable[[Item], Ctx], item: Item) -> Any:
    """调用户回调：返回 awaitable 就 await（`def` / `async def` 都支持）。

    每条样本一个 `Ctx`（只带这条样本的 `llm` 与 `item`）；要“每条一条会话”用 `p.spawn(..)`。
    """
    ctx = make_ctx(item)
    got = fn(ctx, item)
    if inspect.isawaitable(got):
        got = await got
    return got


async def _bounded(
    items: AsyncIterator[Item],
    fn: Callable,
    make_ctx: Callable[[Item], Ctx],
    n: int,
    ordered: bool,
) -> AsyncIterator[tuple[Item, Any, BaseException | None]]:
    """有界并发地跑 `fn(ctx, item)`，产出 `(item, 结果, 异常)`。

    **滚动池**：一有槽位就拉下一条，不等同批的其它任务（旧版是“凑满 n 条
    再一起等”，一条慢任务会把整个窗口卡住 —— 尾部只剩几条时表现为“被饿死”）。

    `ordered=True` 保输入顺序（用一个小重排缓冲）：**拉取与启动是滚动的，
    只是产出按序**；宁可多缓几条也不把并发量降到 1。
    """
    done: asyncio.Queue = asyncio.Queue()
    pending: dict[int, asyncio.Task] = {}
    buffer: dict[int, tuple[Item, Any, BaseException | None]] = {}
    next_out = 0          # 下一条应该产出的序号
    next_in = 0           # 下一条要拉进来的序号
    exhausted = False

    def start(item: Item) -> None:
        nonlocal next_in
        task = asyncio.create_task(_one(item))
        pending[next_in] = task
        task.add_done_callback(lambda t, key=next_in: done.put_nowait((key, t)))  # noqa: B023
        next_in += 1

    async def _one(item: Item):
        try:
            return item, await _call(fn, make_ctx, item), None
        except BaseException as e:  # noqa: BLE001 - 交给上层按 on_error 处理
            return item, None, e

    # 先把池灌满
    while not exhausted and len(pending) < max(1, n):
        item = await _next(items)
        if item is None:
            exhausted = True
            break
        start(item)

    while pending or buffer:
        if not pending and not buffer:
            break
        if not pending:
            # 只剩缓存的乱序结果（不应发生，保险）
            key = min(buffer)
            yield buffer.pop(key)
            continue
        key, task = await done.get()
        pending.pop(key, None)
        buffer[key] = task.result()
        # 补位：腾出一个槽位就拉下一条（不等其它任务）
        if not exhausted:
            item = await _next(items)
            if item is None:
                exhausted = True
            else:
                start(item)
        if ordered:
            while next_out in buffer:
                yield buffer.pop(next_out)
                next_out += 1
        else:
            # 完成序：谁到谁出
            while buffer:
                yield buffer.pop(next(iter(buffer)))
    if ordered:
        while next_out in buffer:
            yield buffer.pop(next_out)
            next_out += 1


async def _next(items: AsyncIterator[Item]) -> Item | None:
    try:
        return await items.__anext__()
    except StopAsyncIteration:
        return None


# ---------------------------------------------------------------- Batch


class Batch:
    """一条批：`pie.batch(源)` → 阶段 → 终端（`collect` / `for_each` / `write_jsonl`）。

    惰性：阶段只登记，`await ....collect()` 才开跑，且**只能跑一次**（流是单次消费的）。
    """

    def __init__(self, pie: Any, source: Any):
        self._pie = pie
        self._source = source
        self._stages: list[tuple[str, Any]] = []
        self._concurrency = DEFAULT_CONCURRENCY
        self._on_error = "keep"
        self._take: int | None = None
        self._skip_n = 0
        self._id_field: str | None = None
        self._bad_line = "skip"
        self._resume_path: str | None = None
        self._resume_ids: set[str] = set()
        self._progress: Any = None
        self._consumed = False

    # ---- 旋钮 ----

    def concurrency(self, n: int) -> "Batch":
        """同时在飞几条（默认 4）；只作用于会 await 的阶段。"""
        self._concurrency = max(1, int(n))
        return self

    def on_error(self, policy: str) -> "Batch":
        """`"keep"`（默认：失败记进 `Stats.failures`，继续跑）或 `"fail_fast"`（第一条失败就抛）。"""
        policy = str(policy).lower()
        if policy not in ("keep", "fail_fast"):
            raise ValueError(f"on_error 只认 keep / fail_fast：{policy!r}")
        self._on_error = policy
        return self

    def progress(self, sink: Any) -> "Batch":
        """`ProgressBar.basic()` / `ProgressBar.off()` / 任意 `callable(state)`。"""
        self._progress = sink
        return self

    def take(self, n: int) -> "Batch":
        """只取前 n 条（惰性：上游不会多跑）。"""
        self._take = int(n)
        return self

    def skip(self, n: int) -> "Batch":
        """跳过源里的前 n 条。"""
        self._skip_n = int(n)
        return self

    def resume(self, path: str) -> "Batch":
        """断点续跑：跳过 `path` 里已有的 `id`；`write_jsonl`(同路径) 时是**追加**。"""
        self._resume_path = path
        self._resume_ids = set(_ids_of(path))
        return self

    # ---- 阶段（都返回 self，链式）----

    def map(self, fn: Callable) -> "Batch":
        """一条进一条出。`fn(llm, item)` → 新数据（可以是 coroutine）。"""
        self._stages.append(("map", fn))
        return self

    def filter(self, fn: Callable) -> "Batch":
        """`fn(llm, item)` 返回真值就保留。"""
        self._stages.append(("filter", fn))
        return self

    def flat_map(self, fn: Callable) -> "Batch":
        """`fn(llm, item)` 返回一批（list / 可迭代），每条各出一条（`id`/`meta` 沿用输入）。"""
        self._stages.append(("flat_map", fn))
        return self

    def dedup(self, deduper: Any) -> "Batch":
        """按 deduper 去重：`ExactDeduper(...)` / `SimhashDeduper(...)` / `MinhashDeduper(...)`。"""
        self._stages.append(("dedup", deduper))
        return self

    # ---- 执行 ----

    def _make_ctx(self, item: Item) -> Ctx:
        return Ctx(self._pie.llm(), item)

    def _total(self) -> int | None:
        if isinstance(self._source, (str, os.PathLike)):
            return None
        try:
            n = max(0, len(self._source) - self._skip_n)  # type: ignore[arg-type]
        except TypeError:
            return None
        if self._resume_ids:
            n = max(0, n - len(self._resume_ids))
        return n if self._take is None else min(n, self._take)

    async def _source_items(self) -> AsyncIterator[Item]:
        if isinstance(self._source, (str, os.PathLike)):
            inner = _items_from_path(os.fspath(self._source), self._id_field, self._bad_line)
        else:
            inner = _items_from_iterable(self._source)
        seen = 0
        async for item in inner:
            seen += 1
            if seen <= self._skip_n:
                continue
            if item.id in self._resume_ids:
                continue
            yield item

    async def _pipeline(self) -> AsyncIterator[Item]:
        """源 → 各阶段（逐条流过）。失败/丢弃都以 `item.error` 的形式往下走。"""
        items: AsyncIterator[Item] = self._source_items()
        for kind, fn in self._stages:
            if kind == "dedup":
                items = self._stage_dedup(items, fn)
            else:
                items = self._stage_transform(items, kind, fn)
        async for item in items:
            yield item

    async def _stage_transform(
        self,
        items: AsyncIterator[Item],
        kind: str,
        fn: Callable,
    ) -> AsyncIterator[Item]:
        async for item, value, err in _bounded(
            items, fn, self._make_ctx, self._concurrency, ordered=True
        ):
            if err is not None:
                yield Item(item.id, item.data, item.meta, error=err)
            elif kind == "map":
                yield Item(item.id, value, item.meta)
            elif kind == "filter":
                if value:
                    yield item
                else:
                    yield Item(item.id, item.data, item.meta, error=_Dropped())
            else:  # flat_map
                for piece in value:
                    yield Item(item.id, piece, dict(item.meta))

    async def _stage_dedup(
        self,
        items: AsyncIterator[Item],
        deduper: Any,
    ) -> AsyncIterator[Item]:
        async for item in items:
            if item.error is not None:  # 已经失败的样本不参与去重
                yield item
                continue
            try:
                keep = deduper.add(item.data)
            except BaseException as e:  # noqa: BLE001
                yield Item(item.id, item.data, item.meta, error=e)
                continue
            if keep:
                yield item
            else:
                yield Item(item.id, item.data, item.meta, error=_Dropped())

    async def _iterate(self, stats: Stats) -> AsyncIterator[Item]:
        """真正跑：逐条穿过所有阶段，按 `on_error` 处理失败，顺手更新进度。"""
        if self._consumed:
            raise RuntimeError("这条 batch 已经跑过了（流是单次消费的）")
        self._consumed = True

        started = time.monotonic()
        total = self._total()
        kept_after_take = 0

        def snapshot() -> ProgressState:
            return ProgressState(
                stats.items,
                stats.kept,
                stats.dropped,
                stats.failed,
                total,
                time.monotonic() - started,
            )

        async for item in self._pipeline():
            stats.items += 1
            if isinstance(item.error, _Dropped):
                stats.dropped += 1
            elif item.error is not None:
                stats.failed += 1
                stats.failures.append((item.id, item.error))
                if self._on_error == "fail_fast":
                    stats.elapsed = time.monotonic() - started
                    self._finish(snapshot())
                    raise item.error
            else:
                kept_after_take += 1
                if self._take is not None and kept_after_take > self._take:
                    break
                stats.kept += 1
                self._report(snapshot())
                yield item
                continue
            self._report(snapshot())

        stats.elapsed = time.monotonic() - started
        self._finish(snapshot())

    def _report(self, state: ProgressState) -> None:
        sink = self._progress
        if sink is None:
            return
        if hasattr(sink, "update"):
            sink.update(state)
        elif callable(sink):
            sink(state)

    def _finish(self, state: ProgressState) -> None:
        sink = self._progress
        if sink is not None and hasattr(sink, "finish"):
            sink.finish(state)

    # ---- 终端 ----

    async def collect(self) -> list[Item]:
        """收走整批（失败的样本不进来；统计看返回前的 `Stats`，或用 `run()`）。"""
        stats = Stats()
        return [item async for item in self._iterate(stats)]

    async def run(self) -> Stats:
        """只跑不收集，返回汇总。"""
        stats = Stats()
        async for _ in self._iterate(stats):
            pass
        return stats

    async def for_each(self, fn: Callable) -> Stats:
        """逐条消费（`fn(item)`，可以是 coroutine），返回汇总。"""
        stats = Stats()
        async for item in self._iterate(stats):
            got = fn(item)
            if inspect.isawaitable(got):
                await got
        return stats

    async def write_jsonl(self, path: str) -> Stats:
        """写 jsonl：每行 `{"id": …, "data": …}`（给 `resume(path)` 当锚）。

        与 `resume(同一个 path)` 同时用时是**追加**，否则覆盖写。
        """
        stats = Stats()
        append = self._resume_path is not None and os.path.abspath(
            self._resume_path
        ) == os.path.abspath(path)
        with open(path, "a" if append else "w", encoding="utf-8") as fh:
            async for item in self._iterate(stats):
                fh.write(json.dumps({"id": item.id, "data": item.data}, ensure_ascii=False) + "\n")
                fh.flush()  # 逐行落盘：Ctrl-C / 被杀也不丢已完成的那几条（resume 靠它）
        return stats

    def __repr__(self) -> str:  # pragma: no cover
        return f"<Batch stages={len(self._stages)} concurrency={self._concurrency}>"


_DEFAULT_PIE = None


def default_pie():
    """`pie.batch(..)` 用的默认 `Pie`（懒建，只读一次配置）。"""
    global _DEFAULT_PIE
    if _DEFAULT_PIE is None:
        _DEFAULT_PIE = _rs.Pie()
    return _DEFAULT_PIE


def batch(
    source: Any,
    *,
    pie: Any = None,
    id: str | None = None,
    bad_line: str = "skip",
) -> Batch:
    """开一条批。

    - `source`：`list` / 任意可迭代对象 / jsonl 路径（流式读）。
    - `pie`：用哪个 `pie.Pie`（默认懒建一个，读 `~/.pie/config.toml`）。
    - `id="字段名"`：用 JSON 字段当 `Item.id`（默认 = 该行原文的短哈希）。
    - `bad_line="fail"`：坏行直接报错（默认跳过）。
    """
    if isinstance(source, str) and not os.path.exists(source):
        raise ValueError(
            f"字符串源被当成**路径**了，但 {source!r} 不存在："
            "jsonl 就传存在的文件；要跑内存里的值请传 list（一条字符串是 list 里的元素）"
        )
    b = Batch(pie if pie is not None else default_pie(), source)
    b._id_field = id
    b._bad_line = bad_line
    return b
