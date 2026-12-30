"""`Llm.judge` / `Llm.judge_sync` 的绑定层测试。

判分的**打分逻辑**在 Rust 侧单测（`src/judge.rs`），这里只验：
  * 方法挂上了、签名能吃 `dict` / `list` / 文件路径 / 纯字符串证据；
  * 不合法的评分表 → `Judgement.error` 非空（**不抛异常**，也不联网）；
  * `to_dict()` / getter 的形状。
真打模型的用例留给集成测试（要 key 与网络）。
"""

from __future__ import annotations

import asyncio
import json
from pathlib import Path

import pie
import pytest


@pytest.fixture()
def llm(monkeypatch, tmp_path):
    """一个不会联网的 `Pie`：评分表非法时 judge 在发请求前就返回。"""
    monkeypatch.setenv("PIE_HOME", str(tmp_path / "pie"))
    cfg = pie.Config()
    # 合法评分表也只能走本地失败路径，不依赖真实端点或网络退避。
    cfg.base_url = "invalid-url"
    cfg.max_retries = 0
    return pie.Pie(config=cfg)


def test_judge_is_attached_to_pie() -> None:
    assert hasattr(pie.Pie, "judge")
    assert hasattr(pie.Pie, "judge_sync")
    assert hasattr(pie, "Judgement")


def test_bad_rubric_reports_error_instead_of_raising(llm) -> None:
    judged = llm.judge_sync([], "已生成 PDF")

    assert isinstance(judged, pie.Judgement)
    assert not judged.passed()
    assert judged.error, "空评分表要给出原因"
    assert judged.score == 0.0
    assert judged.criteria == []


def test_bad_rubric_through_async_api(llm) -> None:
    async def run():
        # `Llm` 的异步方法要求"调用时处于运行中的 loop"（同 pie 其余异步 API）
        return await llm.judge([], "已生成 PDF")

    judged = asyncio.run(run())
    assert judged.error
    assert judged.passed() is False


def test_rubric_accepts_a_path(tmp_path, llm) -> None:
    path = tmp_path / "rubric.json"
    path.write_text(json.dumps([{"id": "a", "criterion": "做到了"}]), encoding="utf-8")
    # 合法评分表 → 会真发请求；这里只验「读文件 + 校验」没抛，而且失败被记进 error
    judged = llm.judge_sync(str(path), "x", threshold=0.9)
    assert isinstance(judged, pie.Judgement)
    assert judged.threshold == 0.9


def test_harbor_judge_toml_parses(tmp_path, llm) -> None:
    path = tmp_path / "judge.toml"
    path.write_text(
        "\n".join(
            [
                "[judge]",
                'judge = "openai/deepseek-flash"',
                "[[criterion]]",
                'description = "回复说明了产物落在两处"',
                'type = "binary"',
            ]
        ),
        encoding="utf-8",
    )
    judged = llm.judge_sync(path, {"answer": "两处都放了"})
    assert isinstance(judged, pie.Judgement)
    # 非法/不可达时也是 error，而不是抛异常
    assert judged.error or judged.criteria


def test_duplicate_ids_are_rejected(llm) -> None:
    judged = llm.judge_sync(
        [{"id": "a", "criterion": "x"}, {"id": "a", "criterion": "y"}], "answer"
    )
    assert "重复" in judged.error


def test_to_dict_shape(llm) -> None:
    judged = llm.judge_sync([], "answer")
    data = judged.to_dict()
    assert set(data) >= {"score", "threshold", "criteria", "unjudged", "extra", "error"}
    assert data["unjudged"] == []
    assert data["extra"] == []


def test_evidence_accepts_string_and_mapping(llm) -> None:
    # 两种证据形态都不该在参数转换处炸
    assert llm.judge_sync([], "纯字符串证据").error
    assert llm.judge_sync(
        [], {"task": "整理桌面", "answer": "做完了", "artifacts": ["desktop/a.pdf (1 KB)"]}
    ).error


def test_missing_file_path_is_reported(llm, tmp_path) -> None:
    judged = llm.judge_sync(tmp_path / "nope.json", "answer")
    assert "读不到评分表" in judged.error
