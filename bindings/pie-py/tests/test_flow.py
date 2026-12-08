"""`p.spawn(..)`：**薄封装 Rust `Pie::spawn`** 的 Python 侧测试（**不联网**）。

子任务的“模型”不参与：一律走 `.map(..)` 自己写回调。

跑法：`cd pie/bindings/pie-py && python -m pytest tests/test_flow.py -q`
"""

from __future__ import annotations

import asyncio

import pie


def test_map_gets_its_own_planned_session_per_item(tmp_path) -> None:
    """每条子任务一条**独立**会话；会话是**懒建**的（没 chat 就还不存在，也不落盘）。"""

    async def run_one(child, sample):
        return f"{sample.id}:{child.session_id()}"

    async def run():
        p = pie.Pie().at(str(tmp_path / "main"))
        return await p.spawn([{"id": "a"}, {"id": "b"}, {"id": "c"}], id="id").map(run_one).concurrency(3).collect()

    rows = asyncio.run(run())
    assert [r.id for r in rows] == ["a", "b", "c"], "返回按输入顺序"
    ids = {r.data.split(":")[1] for r in rows}
    assert ids == {"a", "b", "c"}, f"每条一个（计划里的）会话 id：{ids}"
    # 懒建：一条都没 chat 过 → 没有会话、也不该在盘上留目录
    assert all(r.session_dir is None for r in rows), [r.session_dir for r in rows]
    assert all(r.steps == 0 for r in rows)
    assert not (tmp_path / "main" / ".pie" / "sessions").exists(), "懒建：没 chat 过就不建会话目录"


def test_sample_id_defaults_to_index_and_can_come_from_a_field(tmp_path) -> None:
    async def run_one(_child, sample):
        return sample.id

    async def run():
        p = pie.Pie().at(str(tmp_path / "main"))
        by_index = await p.spawn(["x", "y"]).map(run_one).collect()
        by_field = await p.spawn([{"k": "s1"}, {"k": "s2"}], id="k").map(run_one).collect()
        return by_index, by_field

    by_index, by_field = asyncio.run(run())
    assert [r.id for r in by_index] == ["#0", "#1"], "不给 id= 就是序号（与 Rust 的 Vec 源一致）"
    assert [r.id for r in by_field] == ["s1", "s2"]


def test_inherit_brief_reaches_children_and_reports_its_sha(tmp_path) -> None:
    brief = "## 规则\n每条 task 必须有失败模式"

    async def run_one(child, _sample):
        return child.history()[0]["content"]

    async def run():
        p = pie.Pie().at(str(tmp_path / "main"))
        return await p.spawn([{"id": "a"}], id="id").map(run_one).brief(brief).collect()

    rows = asyncio.run(run())
    assert "失败模式" in rows[0].data, "brief 进 system prompt"
    assert rows[0].brief, "Sample.brief 报出经验包版本（Rust 侧字段，以前 Python 那套没有）"
    assert len(rows[0].brief) == 8, rows[0].brief


def test_on_error_keep_swallows_failures_and_unknown_policy_is_rejected(tmp_path) -> None:
    async def boom(_child, _item):
        raise RuntimeError("炸了")

    async def run():
        p = pie.Pie().at(str(tmp_path / "main"))
        return await p.spawn([{"id": "a"}, {"id": "b"}], id="id").map(boom).on_error("keep").collect()

    assert asyncio.run(run()) == [], "keep：失败的那条不进结果"

    with_error = pie.Pie().spawn([{"id": "a"}], id="id")
    try:
        with_error.on_error("nope")
    except pie.PieError as e:
        assert "keep" in str(e) and "fail_fast" in str(e)
    else:  # pragma: no cover
        raise AssertionError("on_error('nope') 应当报错")
    # 旧名（曾经叫 `bad_line=`）的两档仍认：`skip` = keep、`fail` = fail_fast
    assert with_error.on_error("skip").on_error("fail_fast") is not None


def test_spawn_returns_a_plain_batch_with_sessions_on() -> None:
    """`p.spawn(items, id=…)` 就是 `p.batch(...).sessions().concurrency(8)` —— 同一个类。"""
    import pie as _pie

    batch = _pie.Pie().spawn([{"id": "a"}, {"id": "b"}], id="id")
    assert isinstance(batch, _pie.Batch), "返回的必须是 `Batch`（Python 侧不再有第二个 builder）"
    assert not hasattr(_pie, "Spawn"), "`pie.Spawn` 这个类已经删掉"


def test_sample_as_dict_has_every_field() -> None:
    async def run_one(_child, _sample):
        return "ok"

    async def run():
        return await pie.Pie().spawn([{"id": "a"}], id="id").map(run_one).collect()

    rows = asyncio.run(run())
    d = rows[0].as_dict()
    assert set(d) == {
        "id", "data", "meta", "session_dir", "steps", "brief", "usage"
    }, d
    assert d["id"] == "a" and d["data"] == "ok"


def test_map_accepts_a_plain_sync_callback(tmp_path) -> None:
    """回调可以是**同步**函数 / `lambda`（返回的不是 awaitable 就直接当结果）。

    （曾经这里只认协程：同步回调会以 `an awaitable is required` 挂住整批。）
    """

    async def run():
        p = pie.Pie().at(str(tmp_path / "main"))
        return await p.spawn([{"id": "a", "n": 2}], id="id").map(lambda _c, s: s.data["n"] * 10).collect()

    rows = asyncio.run(run())
    assert [r.data for r in rows] == [20]
