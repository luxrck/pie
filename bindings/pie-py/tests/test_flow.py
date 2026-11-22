"""`p.spawn(..)`：**薄封装 Rust `Pie::spawn`** 的 Python 侧测试（**不联网**）。

子任务的“模型”不参与：一律走 `.each(..)` 自己写回调。

跑法：`cd pie/bindings/pie-py && python -m pytest tests/test_flow.py -q`
"""

from __future__ import annotations

import asyncio

import pie


def test_each_gets_its_own_session_and_unique_dir(tmp_path) -> None:
    """每条子任务一条**独立**会话；目录 key 来自 `Item.id`（不是时间戳）。"""

    async def each(child, item):
        return f"{item['id']}:{child.session_id()}"

    async def run():
        p = pie.Pie().at(str(tmp_path / "main"))
        return await p.spawn([{"id": "a"}, {"id": "b"}, {"id": "c"}], id="id").each(each).concurrency(3).collect()

    rows = asyncio.run(run())
    assert [r.key for r in rows] == ["a", "b", "c"], "返回按输入顺序"
    assert len({r.text.split(":")[1] for r in rows}) == 3, "每条一个会话"
    dirs = [r.session_dir for r in rows]
    assert all(dirs), dirs
    assert len(set(dirs)) == 3, f"子会话目录必须唯一（曾经用毫秒 key → 撞目录）：{dirs}"
    assert dirs[0].endswith("/children/a"), dirs[0]


def test_item_id_defaults_to_index_and_can_come_from_a_field(tmp_path) -> None:
    async def each(_child, item):
        return item["id"]

    async def run():
        p = pie.Pie().at(str(tmp_path / "main"))
        by_index = await p.spawn(["x", "y"]).each(each).collect()
        by_field = await p.spawn([{"k": "s1"}, {"k": "s2"}], id="k").each(each).collect()
        return by_index, by_field

    by_index, by_field = asyncio.run(run())
    assert [r.key for r in by_index] == ["#0", "#1"], "不给 id= 就是序号（与 Rust 的 Vec 源一致）"
    assert [r.key for r in by_field] == ["s1", "s2"]


def test_inherit_brief_reaches_children_and_reports_its_sha(tmp_path) -> None:
    brief = "## 规则\n每条 task 必须有失败模式"

    async def each(child, _item):
        return child.history()[0]["content"]

    async def run():
        p = pie.Pie().at(str(tmp_path / "main"))
        return await p.spawn([{"id": "a"}], id="id").each(each).inherit("brief", brief).collect()

    rows = asyncio.run(run())
    assert "失败模式" in rows[0].text, "brief 进 system prompt"
    assert rows[0].brief, "ChildOutcome.brief 报出经验包版本（Rust 侧字段，以前 Python 那套没有）"
    assert len(rows[0].brief) == 8, rows[0].brief


def test_on_error_keep_swallows_failures_and_unknown_policy_is_rejected(tmp_path) -> None:
    async def boom(_child, _item):
        raise RuntimeError("炸了")

    async def run():
        p = pie.Pie().at(str(tmp_path / "main"))
        return await p.spawn([{"id": "a"}, {"id": "b"}], id="id").each(boom).on_error("keep").collect()

    assert asyncio.run(run()) == [], "keep：失败的那条不进结果"

    with_error = pie.Pie().spawn([{"id": "a"}], id="id")
    try:
        with_error.on_error("skip")
    except pie.PieError as e:  # `skip` 不是核心库的档位（没有近义名）
        assert "keep" in str(e) and "fail_fast" in str(e)
    else:  # pragma: no cover
        raise AssertionError("on_error('skip') 应当报错")


def test_budget_and_missing_spec_are_checked_before_running() -> None:
    """预算 / “没说每条跑什么”都在**开跑前**报错（一条模型调用都不花）。"""
    p = pie.Pie()

    async def too_many():
        await p.spawn([{"id": "a"}, {"id": "b"}], id="id").each(lambda _c, _i: None).budget(children=1).collect()

    async def no_spec():
        await p.spawn([{"id": "a"}], id="id").collect()

    try:
        asyncio.run(too_many())
    except pie.PieError as e:
        assert "预算" in str(e), e
    else:  # pragma: no cover
        raise AssertionError("超出 budget(children=1) 应当报错")

    try:
        asyncio.run(no_spec())
    except pie.PieError as e:
        assert "prompt" in str(e) and "each" in str(e), e
    else:  # pragma: no cover
        raise AssertionError("没有 spec 应当报错")


def test_child_outcome_as_dict_has_the_rust_fields() -> None:
    async def each(_child, _item):
        return "ok"

    async def run():
        return await pie.Pie().spawn([{"id": "a"}], id="id").each(each).collect()

    rows = asyncio.run(run())
    d = rows[0].as_dict()
    assert set(d) == {"key", "text", "session_dir", "steps", "brief", "usage"}, d
    assert d["key"] == "a" and d["text"] == "ok"
