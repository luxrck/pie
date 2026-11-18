"""Batch SDK 的 Python 侧测试（**不联网**：只跑编排/去重/续跑，不碰模型）。

跑法：`cd pie/bindings/pie-py && python -m pytest tests/test_batch.py -q`
"""

from __future__ import annotations

import asyncio
import json

import pytest

import pie


def test_chain_skip_map_filter() -> None:
    async def run():
        return await (
            pie.batch([1, 2, 3, 4, 5])
            .skip(1)
            .map(lambda llm, it: it.data * 10)
            .filter(lambda llm, it: it.data != 30)
            .collect()
        )

    rows = asyncio.run(run())
    assert [i.data for i in rows] == [20, 40, 50]
    assert [i.id for i in rows] == ["#1", "#3", "#4"]


def test_flat_map_keeps_id_and_meta() -> None:
    async def run():
        return await pie.batch(["a,b", "c"]).flat_map(lambda llm, it: it.data.split(",")).collect()

    rows = asyncio.run(run())
    assert [(i.id, i.data) for i in rows] == [("#0", "a"), ("#0", "b"), ("#1", "c")]


def test_dedup_exact_by_text_field() -> None:
    async def run():
        return await (
            pie.batch(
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
            pie.batch([1, 2, 3])
            .progress(lambda s: seen.append((s.done, s.total)))
            .run()
        )

    stats = asyncio.run(run())
    assert stats.kept == 3
    assert seen, "进度回调至少被调一次"
    assert seen[-1] == (3, 3), "收尾时 done == total"


def test_on_error_keep_records_failures() -> None:
    async def run():
        return await pie.batch([1, 2]).on_error("keep").map(lambda llm, it: 1 / 0).run()

    stats = asyncio.run(run())
    assert stats.failed == 2
    assert stats.kept == 0
    assert len(stats.failures) == 2


def test_on_error_fail_fast_raises() -> None:
    async def run():
        await pie.batch([1, 2]).on_error("fail_fast").map(lambda llm, it: 1 / 0).collect()

    with pytest.raises(ZeroDivisionError):
        asyncio.run(run())


def test_concurrency_keeps_input_order() -> None:
    async def slow(llm, it):
        await asyncio.sleep(0.05 - it.data * 0.01)  # 越靠前越慢
        return it.data

    async def run():
        return await pie.batch([1, 2, 3]).concurrency(3).map(slow).collect()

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
            pie.batch(str(src), id="id")
            .take(2)
            .map(lambda llm, it: it.data["text"])
            .write_jsonl(str(out))
        )

    async def second():
        return await (
            pie.batch(str(src), id="id")
            .resume(str(out))
            .map(lambda llm, it: it.data["text"])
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
        return await pie.batch(str(src)).collect()

    async def fail():
        return await pie.batch(str(src), bad_line="fail").collect()

    assert len(asyncio.run(skip())) == 2, "坏行被跳过"
    with pytest.raises(ValueError):
        asyncio.run(fail())


def test_a_batch_runs_only_once() -> None:
    async def run():
        b = pie.batch([1])
        await b.collect()
        await b.collect()

    with pytest.raises(RuntimeError):
        asyncio.run(run())


def test_read_jsonl_helper(tmp_path) -> None:
    p = tmp_path / "x.jsonl"
    p.write_text('{"a":1}\n\n{"a":2}\n', encoding="utf-8")
    assert pie.read_jsonl(str(p)) == [{"a": 1}, {"a": 2}]
    assert pie.read_ids(str(p)) == [], "没有 id 字段"


# ---------------------------------------------------------------- agent（每条一条会话）

def test_agents_factory_builds_one_agent_per_item_with_session_dir(tmp_path) -> None:
    """不跑模型也能验：`cx.agent()` 拿到的 agent 已按工厂配置落盘，`meta["session"]` 指向那个目录。"""

    async def run():
        p = pie.Pie()
        return await (
            pie.batch([{"text": "a"}, {"text": "b"}], pie=p)
            .agents(lambda it: p.agent(persist=f"runs/{it.id}"))
            .map(lambda cx, it: cx.agent().persist_dir())
            .collect()
        )

    rows = asyncio.run(run())
    assert len(rows) == 2
    assert all(r.data and "runs/" in r.data for r in rows), rows
    assert rows[0].meta["session"] == rows[0].data, "meta['session'] = agent 的落盘目录"


def test_ctx_agent_without_factory_fails_per_item() -> None:
    async def run():
        return await pie.batch([1]).map(lambda cx, it: cx.agent()).run()

    stats = asyncio.run(run())
    assert stats.failed == 1
    assert "agents" in str(stats.failures[0][1])


def test_ctx_agent_twice_is_an_error() -> None:
    async def boom(cx, it):
        p = pie.Pie()
        cx.agent()
        cx.agent()
        return it.data

    async def run():
        p = pie.Pie()
        return await (
            pie.batch([1], pie=p)
            .agents(lambda it: p.agent())
            .on_error("fail_fast")
            .map(boom)
            .collect()
        )

    with pytest.raises(RuntimeError, match="只能取一个 agent"):
        asyncio.run(run())
