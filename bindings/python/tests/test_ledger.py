"""`pie.Ledger`：append-only 的 jsonl 数据集（主键去重 + provenance + 幂等重跑）。"""

from __future__ import annotations

import json

import pie


def test_upsert_is_idempotent_and_last_wins(tmp_path) -> None:
    db = pie.Ledger(tmp_path / "scenes.jsonl", key="id")
    assert db.upsert({"id": "s01", "title": "一"}) is True
    assert db.upsert({"id": "s02", "title": "二"}) is True
    assert db.upsert({"id": "s01", "title": "一（合并后）"}) is False
    db.flush()

    assert len(db) == 2
    row = db.get("s01")
    assert row is not None
    assert row["title"] == "一（合并后）"
    assert [r["id"] for r in db] == ["s01", "s02"], "更新不挪位置"

    # 重开：同一份视图；文件是 append-only（三行）
    back = pie.Ledger(tmp_path / "scenes.jsonl", key="id")
    assert len(back) == 2
    row = back.get("s01")
    assert row is not None
    assert row["title"] == "一（合并后）"
    assert len((tmp_path / "scenes.jsonl").read_text().splitlines()) == 3


def test_provenance_and_tolerance(tmp_path) -> None:
    path = tmp_path / "d.jsonl"
    db = pie.Ledger(path, key="id")
    db.upsert({"id": "a"}, prov={"round": 3, "by": "main"})
    db.upsert({"id": "b", "_prov": {"by": "child"}}, prov={"round": 9})
    a = db.get("a")
    b = db.get("b")
    assert a is not None and b is not None
    assert a["_prov"]["round"] == 3
    assert b["_prov"]["by"] == "child", "自己的 _prov 不覆盖"

    # 缺主键要吵；半截末行要能读
    try:
        db.upsert({"t": 1})
    except pie.PieError as e:
        assert "id" in str(e)
    else:  # pragma: no cover
        raise AssertionError("缺主键应当报错")
    db.flush()  # 报错那条不该进待落盘队列
    assert len(pie.Ledger(path, key="id")) == 2

    path.write_text('{"id":"x"}\n{"id":"y"}\n{"id":"z","oops":\n', encoding="utf-8")
    back = pie.Ledger(path, key="id")
    assert len(back) == 2, "半截末行丢掉，其余照读"


def test_line_breaks_are_escaped(tmp_path) -> None:
    """U+0085 / U+2028 会让 splitlines 类读者把一行劈成两行 → 落盘前转义。"""
    path = tmp_path / "e.jsonl"
    db = pie.Ledger(path, key="id")
    db.upsert({"id": "a", "text": "前\u0085后\u2028尾"})
    db.flush()
    raw = path.read_text(encoding="utf-8")
    assert "\\u0085" in raw and "\\u2028" in raw
    assert len(raw.splitlines()) == 1
    assert json.loads(raw)["text"] == "前\u0085后\u2028尾", "转义对语义透明"
