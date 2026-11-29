"""Batch SDK 的 Python 侧测试（**不联网**：只跑编排/去重/续跑，不碰模型）。

跑法：`cd pie/bindings/pie-py && python -m pytest tests/test_batch.py -q`
"""

from __future__ import annotations

import asyncio
import json

import pytest

import pie


def _P() -> "pie.Pie":
    """默认配置的 `Pie`（测试里不关心配置，只要个句柄）。"""
    return pie.Pie()


def test_chain_skip_map_filter() -> None:
    async def run():
        return await (
            _P().batch([1, 2, 3, 4, 5])
            .skip(1)
            .map(lambda p, s: s.data * 10)
            .filter(lambda p, s: s.data != 30)
            .collect()
        )

    rows = asyncio.run(run())
    assert [i.data for i in rows] == [20, 40, 50]
    assert [i.id for i in rows] == ["#1", "#3", "#4"]


def test_flat_map_keeps_id_and_meta() -> None:
    async def run():
        return await _P().batch(["a,b", "c"]).flat_map(lambda p, s: s.data.split(",")).collect()

    rows = asyncio.run(run())
    assert [(i.id, i.data) for i in rows] == [("#0", "a"), ("#0", "b"), ("#1", "c")]


def test_dedup_exact_by_text_field() -> None:
    async def run():
        return await (
            _P().batch(
                [{"text": "x", "n": 1}, {"text": "x", "n": 2}, {"text": "y", "n": 3}]
            )
            .dedup(pie.ExactDeduper())
            .collect()
        )

    rows = asyncio.run(run())
    assert [i.data["n"] for i in rows] == [1, 3], "保留第一条"


def test_dedup_simhash_catches_near_duplicates() -> None:
    a = "今天天气很好，我们一起去公园散步吧。"
    b = "今天天气很好，我们一起去公园走走吧。"
    c = "这份数据库迁移脚本需要先在预发环境跑一遍。"
    d = pie.SimhashDeduper(hamming=10)
    assert d.add({"text": a}) is True
    assert d.add({"text": b}) is False, "改几个字算重复"
    assert d.add({"text": c}) is True


def test_stats_and_progress() -> None:
    seen: list[tuple[int, int | None]] = []

    async def run():
        return await (
            _P().batch([1, 2, 3])
            .progress(lambda s: seen.append((s.done, s.total)))
            .run()
        )

    stats = asyncio.run(run())
    assert stats.kept == 3
    assert seen, "进度回调至少被调一次"
    assert seen[-1] == (3, 3), "收尾时 done == total"


def test_on_error_keep_records_failures() -> None:
    async def run():
        return await _P().batch([1, 2]).on_error("keep").map(lambda p, s: 1 / 0).run()

    stats = asyncio.run(run())
    assert stats.failed == 2
    assert stats.kept == 0
    assert len(stats.failures) == 2


def test_on_error_fail_fast_raises() -> None:
    async def run():
        await _P().batch([1, 2]).on_error("fail_fast").map(lambda p, s: 1 / 0).collect()

    # 异常类型跟着 Rust 走：核心库把 Python 异常包成 `pie::Error` → `PieError`，正文里保留原异常
    with pytest.raises(pie.PieError, match="ZeroDivisionError"):
        asyncio.run(run())


def test_concurrency_keeps_input_order() -> None:
    async def slow(p, sample):
        await asyncio.sleep(0.05 - sample.data * 0.01)  # 越靠前越慢
        return sample.data

    async def run():
        return await _P().batch([1, 2, 3]).concurrency(3).map(slow).collect()

    rows = asyncio.run(run())
    assert [i.data for i in rows] == [1, 2, 3], "窗口内保序"


def test_jsonl_source_resume_and_append(tmp_path) -> None:
    src = tmp_path / "in.jsonl"
    out = tmp_path / "out.jsonl"
    src.write_text(
        "\n".join(json.dumps({"id": f"id{i}", "text": t}) for i, t in enumerate(["A", "B", "C"]))
        + "\n",
        encoding="utf-8",
    )

    async def first():
        return await (
            _P().batch(str(src), id="id")
            .take(2)
            .map(lambda p, s: s.data["text"])
            .write_jsonl(str(out))
        )

    async def second():
        return await (
            _P().batch(str(src), id="id")
            .resume(str(out))
            .map(lambda p, s: s.data["text"])
            .write_jsonl(str(out))
        )

    s1 = asyncio.run(first())
    s2 = asyncio.run(second())
    assert (s1.kept, s2.kept) == (2, 1), "第二轮只补了第三条"

    lines = out.read_text(encoding="utf-8").strip().split("\n")
    assert len(lines) == 3, "追加而不是覆盖"
    assert json.loads(lines[0]) == {"id": "id0", "data": "A"}
    assert json.loads(lines[2]) == {"id": "id2", "data": "C"}


def test_jsonl_bad_line_skip_and_fail(tmp_path) -> None:
    src = tmp_path / "dirty.jsonl"
    src.write_text('{"text":"a"}\nnot json\n{"text":"b"}\n', encoding="utf-8")

    async def skip():
        return await _P().batch(str(src)).collect()

    async def fail():
        return await _P().batch(str(src), bad_line="fail").collect()

    assert len(asyncio.run(skip())) == 2, "坏行被跳过"
    # `bad_line="fail"` ⇒ 等价 `fail_fast`：脏行必须让调用方看见（Rust 把那条 failure 抬成错误）
    with pytest.raises(pie.PieError):
        asyncio.run(fail())


def test_a_batch_runs_only_once() -> None:
    async def run():
        b = _P().batch([1])
        await b.collect()
        await b.collect()

    with pytest.raises(pie.PieError, match="跑过"):
        asyncio.run(run())


# ---------------------------------------------------------------- 老接口已退场

def test_ctx_and_agents_are_gone() -> None:
    """`Ctx` / `cx.agent()` / `Batch.agents(..)` 都已删除：回调第一个参数是**临时 Pie**。"""
    assert not hasattr(pie, "Ctx")
    assert not hasattr(pie.Batch, "agents")
    # 回调拿到的是 Pie（有 llm() / chat()），不是老的 `Ctx`
    assert hasattr(pie.Pie, "ephemeral")


# ---------------------------------------------------------------- 1.5.0+ 新增：流式 / 临时 Pie


def test_aiter_is_a_stream() -> None:
    """`async for sample in batch(...)` —— Python 侧的 `Stream`，逐条到、不攒。"""

    async def run():
        seen = []
        async for sample in _P().batch([1, 2, 3]).map(lambda p, s: s.data * 2):
            seen.append(sample.data)
        return seen

    assert asyncio.run(run()) == [2, 4, 6]


def test_callback_gets_an_ephemeral_pie() -> None:
    """回调第一个参数是**临时 Pie**（`_P().batch(..)` 的每条）：同配置、空会话槽、无落点。

    （这里不真的 `chat`：那要打模型。落盘/回执那套在 Rust 侧的单测里钉住了。）
    """
    seen: list[object] = []

    def once(p, sample):
        assert isinstance(p, pie.Pie)
        assert p.session_id() is None and p.session_dir() is None, "batch 的每条不该有会话"
        assert hasattr(p, "chat") and hasattr(p, "llm"), "临时 Pie 能聊也能发纯调用"
        seen.append(p)
        return sample.data

    rows = asyncio.run(_P().batch([1, 2]).map(once).collect())
    assert [r.data for r in rows] == [1, 2]
    assert len(seen) == 2


def test_cache_session_lands_under_the_session_dir(tmp_path) -> None:
    """`p.cache("session")`：缓存落在 `<会话目录>/cache/llm`，数据根下什么都不多。"""
    import pie as _pie

    root = tmp_path / "data"
    p = _pie.Pie().at(tmp_path / "ws").cache("session")
    assert p.session_dir(), "有落点"
    # 没有会话的纯调用、临时会话：都没有可写的目录（看一眼不报错即可，真实落点由 Rust 单测钉住）
    assert p.ephemeral().session_dir() is None
    assert p.cache("storage").cache("off") is not None
    assert not (root / "cache").exists()


def test_progress_gets_a_total_and_paints_a_first_frame(tmp_path) -> None:
    """jsonl 源也给分母（路径源数一遍行数），而且**开跑就画一帧**（`0/N 0%`）。

    否则大批跑的前几分钟屏幕上啥都没有（一条 unit 可能要好几分钟才完成）。
    """
    src = tmp_path / "in.jsonl"
    src.write_text("".join(json.dumps({"id": f"u{i}", "n": i}) + "\n" for i in range(3)),
                   encoding="utf-8")
    seen: list[tuple[int, int | None]] = []

    class Sink:
        def update(self, state) -> None:
            seen.append((state.done, state.total))

        def finish(self, state) -> None:
            seen.append((state.done, state.total))

    asyncio.run(_P().batch(str(src), id="id").progress(Sink()).map(lambda p, s: s.data["n"]).run())
    assert seen[0] == (0, 3), f"第一帧是 0/3：{seen[:2]}"
    assert seen[-1][0] == 3, f"收尾是 3/3：{seen[-3:]}"
    assert all(total == 3 for _, total in seen), f"分母一直是 3（jsonl 源也数了行数）：{seen}"


def test_stage_shapes_match_rust(tmp_path) -> None:
    """`sequential` / `concurrent(n, f)` / `unordered` 与 Rust 同名同义（每阶段自己的并发）。"""
    import time

    async def slow(_p, s):
        await asyncio.sleep(0.05 * (3 - s.data))       # 越靠后越快：unordered 会乱序
        return s.data

    async def run_seq():
        return await _P().batch([1, 2]).sequential(slow).collect()

    async def run_conc():
        return await _P().batch([1, 2]).concurrent(2, slow).collect()

    async def run_unord():
        return await _P().batch([1, 2, 3]).unordered(slow).collect()

    assert [r.data for r in asyncio.run(run_seq())] == [1, 2]
    assert [r.data for r in asyncio.run(run_conc())] == [1, 2]
    # 不保序：最快完成的先出（这里 3 最快）
    assert [r.data for r in asyncio.run(run_unord())][0] == 3


def test_session_knobs_fill_receipts(tmp_path) -> None:
    """`.sessions()/.brief()/.max_steps()`：每条一条受管子会话，回执里有目录/步数（= Rust `Policy`）。"""
    p = pie.Pie().at(tmp_path / "ws")
    seen: list[str] = []

    def one(child, sample):
        seen.append(child.session_id() or "")
        child.history()                 # 读历史就会把这条（懒建的）会话建出来（不联网）
        return sample.data

    rows = asyncio.run((p.batch([{"id": "a"}], id="id").sessions().brief("经验包").max_steps(5)
                        .map(one).collect()))
    row = rows[0]
    assert row.session_dir and row.session_dir.endswith("children/a"), row.session_dir
    assert row.steps == 0             # 没真调模型
    assert seen == ["a"]
