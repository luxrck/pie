"""`pie` 绑定的回归测试（不联网）。

假 LLM 端点：本地 `http.server` 回放固定的 OpenAI 风格 SSE —— 第一次请求让模型「调一个工具」，
第二次请求给最终答复。这样整条主链（流式解析 → 工具执行 → 事件回传 → 落库）都真的跑了一遍，
但一个字节都不出网。

跑法：`cd pie/bindings/python && .venv/bin/python -m pytest tests -q`
"""

from __future__ import annotations

import asyncio
import json
import os
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import cast

import pytest

import pie
from typing import Any

# ---------------------------------------------------------------- 假端点


def _sse(*chunks: dict) -> bytes:
    body = "".join(f"data: {json.dumps(c, ensure_ascii=False)}\n\n" for c in chunks)
    return (body + "data: [DONE]\n\n").encode()


def _tool_call_chunk(call_id: str, name: str, arguments: str, index: int = 0) -> dict:
    return {
        "choices": [
            {
                "delta": {
                    "tool_calls": [
                        {
                            # ⚠️ `index` 是流式里 tool_call 的**槽位号**：两个调用必须给不同 index，
                            # 否则客户端会把它们当成同一个的两段增量合并。
                            "index": index,
                            "id": call_id,
                            "type": "function",
                            "function": {"name": name, "arguments": arguments},
                        }
                    ]
                }
            }
        ]
    }


class _Server(ThreadingHTTPServer):
    """带测试字段的假端点。字段在这里声明，类型检查认得出（以前是往实例上“临时挂”）。"""

    requests: list[dict]
    last_headers: dict[str, str]
    delay: float
    body_chunk_delay: float
    reasoning: str | None
    answer: str | None


class _Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    @property
    def srv(self) -> "_Server":
        """`self.server` 的静态类型是 `BaseServer`；测试里挂了一堆字段，这里收窄一下。"""
        return cast("_Server", self.server)

    def log_message(self, format: str, *args: Any) -> None:  # noqa: A002（基类就叫 format）
        pass

    def do_GET(self):  # noqa: N802（http.server 的命名）
        """`GET /user/balance`（查余额）；其余路径 404。"""
        if self.path.endswith("/models") and hasattr(self.server, "models_started"):
            self.server.models_started.set()
            self.server.models_release.wait(5)
            self.close_connection = True
            return
        if not self.path.endswith("/user/balance"):
            self.send_error(404)
            return
        if not getattr(self.server, "balance_ok", True):
            self.send_error(404)
            return
        body = json.dumps(
            {
                "is_available": True,
                "balance_infos": [
                    {
                        "currency": "CNY",
                        "total_balance": "110.00",
                        "granted_balance": "10.00",
                        "topped_up_balance": "100.00",
                    }
                ],
            }
        ).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self):  # noqa: N802（http.server 的命名）
        if not self.path.endswith("/v1/chat/completions"):
            self.send_response(404)
            self.send_header("Content-Length", "0")
            self.end_headers()
            return

        length = int(self.headers.get("Content-Length", 0))
        request = json.loads(self.rfile.read(length) or b"{}")
        self.srv.requests.append(request)
        # 键统一小写（hyper 发出来的就是小写，`dict(self.headers)` 是原样大小写）
        self.srv.last_headers = {k.lower(): v for k, v in self.headers.items()}

        if self.srv.delay:
            time.sleep(self.srv.delay)

        role_of_last = request["messages"][-1]["role"]
        if getattr(self.server, "answer", None) is not None:
            # `server.answer = "…"` → 不看历史，直接回这一句
            # （给 `pie.llm(...)` 这种「一次性问一句」的用例用）
            text = self.srv.answer
            tool_calls = None
            chunks = (
                {"choices": [{"delta": {"content": text}}]},
                {"choices": [{"delta": {}, "finish_reason": "stop"}]},
                {"usage": {"prompt_tokens": 5, "completion_tokens": 2, "total_tokens": 7}},
            )
        elif role_of_last == "tool":  # 工具结果已回传 → 给最终答复
            text = "搞定了"
            tool_calls = None
            chunks = (
                {"choices": [{"delta": {"content": "搞定"}}]},
                {"choices": [{"delta": {"content": "了"}, "finish_reason": "stop"}]},
                {
                    "usage": {
                        "prompt_tokens": 42,
                        "completion_tokens": 7,
                        "total_tokens": 49,
                    }
                },
            )
        else:  # 第一轮 → 让模型调 shell
            text = ""
            tool_calls = [
                {
                    "id": "call_1",
                    "type": "function",
                    "function": {
                        "name": getattr(self.server, "tool_name", "bash"),
                        "arguments": getattr(self.server, "tool_arguments", '{"command": "echo hi"}'),
                    },
                }
            ]
            chunks = (
                _tool_call_chunk(
                    "call_1",
                    getattr(self.server, "tool_name", "bash"),
                    getattr(self.server, "tool_arguments", '{"command": "echo hi"}'),
                ),
                {"choices": [{"delta": {}, "finish_reason": "tool_calls"}]},
                {"usage": {"prompt_tokens": 11, "completion_tokens": 3, "total_tokens": 14}},
            )
            if getattr(self.server, "two_calls", False):
                # 一批两个 tool_call：给「并发 vs 串行」的计时用例用
                tool_calls = [
                    {
                        "id": "call_1",
                        "type": "function",
                        "function": {"name": "bash", "arguments": '{"command": "sleep 0.6; echo one"}'},
                    },
                    {
                        "id": "call_2",
                        "type": "function",
                        "function": {"name": "bash", "arguments": '{"command": "sleep 0.6; echo two"}'},
                    },
                ]
                chunks = (
                    _tool_call_chunk("call_1", "bash", '{"command": "sleep 0.6; echo one"}', 0),
                    _tool_call_chunk("call_2", "bash", '{"command": "sleep 0.6; echo two"}', 1),
                    {"choices": [{"delta": {}, "finish_reason": "tool_calls"}]},
                    {"usage": {"prompt_tokens": 11, "completion_tokens": 3, "total_tokens": 14}},
                )

        # `server.reasoning = "…"` → 先推一段 reasoning 增量（deepseek 思考时会这样），再讲正文
        if getattr(self.server, "reasoning", None):
            chunks = (
                {"choices": [{"delta": {"reasoning_content": self.srv.reasoning}}]},
            ) + tuple(chunks)

        # 非流式（`turn(stream=False)`）→ 一次性 JSON；与上面的 SSE 路线同一份内容
        if not request.get("stream"):
            body = json.dumps(
                {
                    "choices": [
                        {
                            "message": {
                                "role": "assistant",
                                "content": text or None,
                                "tool_calls": tool_calls,
                            }
                        }
                    ],
                    "usage": {
                        "prompt_tokens": 11,
                        "completion_tokens": 3,
                        "total_tokens": 14,
                    },
                }
            ).encode()
            self._respond(body, "application/json")
            return

        self._respond(_sse(*chunks), "text/event-stream")

    def _respond(self, body: bytes, content_type: str) -> None:
        """把 body 发回去。`server.body_chunk_delay > 0` 时**分 5 块慢写**——给「非流式的 timeout
        该是静默期、不是总时长」那条用例用。"""
        self.send_response(200)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        delay = getattr(self.server, "body_chunk_delay", 0.0)  # type: ignore[attr-defined]
        if not delay:
            self.wfile.write(body)
            return
        step = max(1, len(body) // 5)
        for i in range(0, len(body), step):
            try:
                self.wfile.write(body[i : i + step])
                self.wfile.flush()
            except (BrokenPipeError, ConnectionResetError):
                return  # 客户端已经超时走人（就是那条反例）
            time.sleep(delay)


@pytest.fixture()
def fake_llm():
    server = _Server(("127.0.0.1", 0), _Handler)
    server.requests = []
    server.delay = 0.0
    server.body_chunk_delay = 0.0  # >0 = 分 5 块慢写 body
    server.reasoning = None  # 置上就在正文前先推一段 reasoning 增量
    server.answer = None  # 置上就不看历史、直接回这一句
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        yield server
    finally:
        server.shutdown()
        thread.join(timeout=5)


@pytest.fixture()
def env(tmp_path: Path, monkeypatch: pytest.MonkeyPatch, fake_llm):
    """把 `~/.pie` 指到临时目录（别碰真实会话/配置），并给一个指向假端点的配置。"""
    monkeypatch.setenv("PIE_HOME", str(tmp_path / "pie"))
    cfg = pie.Config()
    cfg.base_url = f"http://127.0.0.1:{fake_llm.server_port}/v1/"
    cfg.api_key = "test-key"
    cfg.model = "test-model"
    llm = pie.LlmClient(cfg)
    tools = pie.Registry.builtins(cfg)
    return cfg, llm, tools, fake_llm


# ---------------------------------------------------------------- 用例


def test_config_defaults_and_repr_masks_key():
    cfg = pie.Config()
    assert cfg.model and cfg.base_url and (cfg.context_window or 0) > 0
    # ⚠ 核心 `Config::default()` 里压缩是**关着**的（`None`）：
    # 默认不自动摘要，手动操作仍可用。
    assert cfg.compaction is False
    cfg.compaction = True
    assert cfg.compaction is True
    # api_key 不许整串漏进 repr（默认是**空串** → 空串当然“包含于”任何字符串，得先有 key 才谈泄漏）
    assert cfg.api_key == "", "默认不内置 key"
    cfg.api_key = "sk-1234567890abcdef"
    assert cfg.api_key not in repr(cfg)
    assert "sk-1" in repr(cfg) and "…" in repr(cfg)


def test_exception_hierarchy():
    assert issubclass(pie.ConfigError, pie.PieError)
    assert issubclass(pie.LlmError, pie.PieError)
    assert issubclass(pie.OpError, pie.PieError)
    assert issubclass(pie.PieError, Exception)


def test_fetch_balance_returns_the_documented_shape(env):
    """`LlmClient.fetch_balance()`（`GET /user/balance`）：金额是**字符串**，与服务端一致。"""
    cfg, llm, tools, server = env
    balance = llm.fetch_balance()
    assert balance["is_available"] is True
    info = balance["balance_infos"][0]
    assert info["currency"] == "CNY"
    assert info["total_balance"] == "110.00"
    assert info["granted_balance"] == "10.00"
    assert info["topped_up_balance"] == "100.00"

    # 端点没有这个接口（非 OpenAI 兼容的常见情形）→ 抛 LlmError，不当崩溃
    server.balance_ok = False
    with pytest.raises(pie.LlmError):
        llm.fetch_balance()


def test_nonstream_timeout_is_a_silence_window_not_a_total_budget(env):
    """非流式的 `timeout_seconds` 是「**等不到数据**」的上限，不是整条请求的总时长。

    回退过：`send_json` 用一个 `timeout` 包住整次往返，于是 body 还在往里进（每块间隔
    远小于 timeout）也会因为**总时长**过了就被砍。
    """
    cfg, _, tools, server = env
    server.answer = "ok"
    cfg.timeout_seconds = 1.0  # 比整次往返短
    cfg.max_retries = 0
    # ⚠ 客户端是在 fixture 里按**当时**的 cfg 建的 → 改完 cfg 要重新建一个才吃到新 timeout
    llm = pie.LlmClient(cfg)
    # ⚠ SDK 默认已经改成流式了 → 要测非流式这条路，得显式 `stream=False`
    session = pie.Session.ephemeral(cfg, llm, tools)

    # 5 块 × 0.3s ≈ 1.2s > timeout，但每块之间只静默 0.3s → 应当成功
    server.body_chunk_delay = 0.3
    assert session.turn("hi", stream=False) == "ok"

    # 真的卡住（一块与下一块之间静默 > timeout）→ 还是要报超时
    server.body_chunk_delay = 2.0
    with pytest.raises(pie.LlmError) as err:
        session.turn("hi", stream=False)
    assert "超时" in str(err.value), err.value


def test_stream_timeout_resets_on_every_delta(env):
    """流式：服务端**分批**推 reasoning / 正文 → 每来一块就重置静默计时，总时长超过 timeout 也不算超时。

    （用户的原话：真在服务端闷头思考超时了没得说；但“分批回 reasoning 片段却没重置”就是我们的错。）
    """
    import time

    cfg, _, _, server = env
    server.answer = "ok"
    server.reasoning = "先想一想…"  # 正文之前先来一段 reasoning 增量
    cfg.timeout_seconds = 1.0  # 比整条流的总时长短
    cfg.max_retries = 0
    server.body_chunk_delay = 0.3  # SSE body 分 5 块慢写：总 ~1.5s > timeout，但块间只 0.3s

    started = time.time()
    assert pie.run("hi", config=cfg) == "ok"  # 模块级 `run` 走流式
    assert time.time() - started > cfg.timeout_seconds, "这个用例要真的比 timeout 慢才有意义"


def test_cwd_broadcasts_cwd_changed(env, tmp_path):
    """`Session.cwd()` 真换目录时广播 `cwd/changed`，`current` 是规范化后的目录，不变则不发。"""
    cfg, llm, tools, _ = env
    session = pie.Session.ephemeral(cfg, llm, tools)
    got: list[pie.Event] = []
    sub = session.on("cwd/changed", lambda e, _: got.append(e))

    target = tmp_path / "proj"
    target.mkdir()
    session.cwd(str(target))
    assert [e["type"] for e in got] == ["cwd/changed"]
    assert got[0]["current"] == str(target.resolve())

    session.cwd(str(target))
    assert len(got) == 1, "同一个目录不重复发"
    assert sub is not None  # 留着凭据：丢掉就退订


def assert_tool_turn(kinds, *, streaming=True):
    draft = ["message/started"] if streaming else []
    # Shell output may be split into any number of chunks.
    assert [k for k in kinds if k != "tool/delta"] == [
        "turn/started", "session/renamed", "message/completed",
        "step/started", *draft, "usage/updated", "message/completed",
        "tool/requested", "tool/started", "tool/completed", "message/completed",
        "step/completed", "step/started", *draft,
        *(["message/delta", "message/delta"] if streaming else []),
        "usage/updated", "message/completed", "step/completed", "turn/completed",
    ]


def test_turn_runs_tool_and_streams_events(env):
    cfg, llm, tools, server = env
    session = pie.Session.ephemeral(cfg, llm, tools)

    events = []
    answer = session.turn("打个招呼", on_event=events.append)

    assert answer == "搞定了"
    assert_tool_turn([e["type"] for e in events])
    assert events[0]["turn_id"] == events[-1]["turn_id"]
    assert events[-1]["status"] == "completed"
    assert events[-1]["error"] is None
    assert isinstance(events[-1]["elapsed_ms"], int)
    messages = [e["message"] for e in events if e.kind == "message/completed"]
    assert [m["role"] for m in messages] == ["user", "assistant", "tool", "assistant"]
    assert messages[0]["text"] == "打个招呼"
    assert messages[-1]["text"] == answer
    requested, started, completed = [
        e for e in events if e.kind in ("tool/requested", "tool/started", "tool/completed")
    ]
    assert requested["call_id"] == started["call_id"] == completed["call_id"]
    assert requested["name"] == started["name"] == completed["name"] == "bash"
    assert requested["arguments"] == '{"command": "echo hi"}'
    assert started["arguments"]["command"] == "echo hi"
    assert completed["text"] == "hi\n" and completed["status"] == "success"
    assert [e["delta"] for e in events if e.kind == "message/delta"] == ["搞定", "了"]

    # 历史：user → assistant(tool_calls) → tool → assistant
    roles = [m["role"] for m in session.messages]
    assert roles == ["system", "user", "assistant", "tool", "assistant"]
    assert session.messages[3]["content"] == "hi\n"
    assert session.messages[-1]["content"] == "搞定了"

    # 两次请求都带上了工具 schema，且第二次把工具结果回传了
    assert len(server.requests) == 2
    assert [t["function"]["name"] for t in server.requests[0]["tools"]][:1] == ["read"]
    assert server.requests[1]["messages"][-1]["role"] == "tool"

    # 用量按 provider 上报累计
    assert "calls" not in session.usage
    assert session.usage["prompt_tokens"] == 42
    assert "上下文" in session.usage_report()


def test_on_can_veto_a_tool_call(env):
    """回调返回一个字符串 = **否决**：那次工具调用不执行，模型收到 `[策略拒绝] <理由>`。

    `tool/requested` 可拒绝执行。返回 `None`（或不返回）= 通过。
    """
    cfg, llm, tools, server = env
    # 让假端点回一个真的 rm 命令（默认那条是 `echo hi`，策略不会拦）
    server.tool_arguments = '{"command": "rm -f /tmp/pie-veto-demo"}'
    session = pie.Session.ephemeral(cfg, llm, tools)

    def no_rm(ev: pie.Event, ctx: pie.Ctx) -> str | None:
        return "策略拒绝：检测到 rm" if "rm " in ev["arguments"]["command"] else None

    sub = session.on("tool/requested", no_rm)
    assert sub.closed is False

    events = []
    session.turn("跑个命令", on_event=events.append)

    # 工具没执行：结果是一条**合法**的 tool 消息（配对不破），正文是拒绝理由
    result = next(e for e in events if e["type"] == "tool/completed")
    assert result["text"].startswith("[策略拒绝]"), result
    assert "检测到 rm" in result["text"]
    assert result["status"] == "denied"
    assert all(e.kind != "tool/started" for e in events)

    # 历史形状不变：user → assistant(tool_calls) → tool → assistant
    assert [m["role"] for m in session.messages] == ["system", "user", "assistant", "tool", "assistant"]
    assert session.messages[3]["content"].startswith("[策略拒绝]")


def test_ephemeral_session_never_touches_disk(env, tmp_path):
    cfg, llm, tools, _ = env
    session = pie.Session.ephemeral(cfg, llm, tools)
    session.turn("打个招呼")
    sessions_dir = tmp_path / "pie" / "sessions"
    assert not sessions_dir.exists() or not any(sessions_dir.iterdir())

    # 落盘会话则真的写文件，且能被 load 回来
    saved = pie.Session.new(cfg, llm, tools, dir=pie.session_dir("bindings-test"))
    saved.turn("打个招呼")
    saved.save()
    assert Path(saved.path).exists()

    with pytest.raises(pie.PieError, match="已有会话"):
        pie.Session.new(cfg, llm, tools, dir=saved.path)
    reopened = pie.Session.load(saved.path, cfg, llm, tools)
    assert reopened.usage["prompt_tokens"] == 42
    assert reopened.messages[-1]["content"] == "搞定了"


def test_legacy_session_rejected_without_modification(env, tmp_path):
    cfg, llm, tools, _ = env
    path = tmp_path / "legacy"
    path.mkdir()
    (path / "messages.jsonl").write_text(
        '{"role":"user","content":"旧问题"}\n{"role":"assistant","content":"旧回复"}\n',
        encoding="utf-8",
    )
    with pytest.raises(Exception, match="v4"):
        pie.Session.load(str(path), cfg, llm, tools)
    assert not (path / "session.jsonl").exists()


def test_callback_may_not_reenter_the_session(env):
    cfg, llm, tools, _ = env
    session = pie.Session.ephemeral(cfg, llm, tools)
    seen, busy = [], []

    def on_event(event):
        seen.append(event["type"])
        try:
            session.usage_report()
        except RuntimeError as exc:
            busy.append(str(exc))

    session.turn("打个招呼", on_event=on_event)
    assert seen  # 回调确实跑过
    # ⚠️ 不能要求**每一个**回调都撞上锁：回合可能在 pump 线程排空队列之前就结束了
    # （最后几个事件是锁释放之后才被取到的）→ 只断言「回合进行中确实锁着」。
    assert busy, f"回合进行中的回调应该拿到「正忙」：{seen}"
    assert "正忙" in busy[0]


def test_parallel_tools_runs_the_batch_concurrently(env):
    """`parallel_tools`：默认（跟 `Config.parallel_tools`）并发，`False` 则按顺序串行。

    一批两个 `sleep 0.6` 的 shell：并发 ≈ 0.6s，串行 ≈ 1.2s。
    """
    cfg, llm, tools, server = env
    server.two_calls = True

    session = pie.Session.ephemeral(cfg, llm, tools)
    started = time.monotonic()
    session.turn("并行跑两个")
    parallel = time.monotonic() - started

    serial_session = pie.Session.ephemeral(cfg, llm, tools)
    started = time.monotonic()
    serial_session.turn("串行跑两个", parallel_tools=False)
    serial = time.monotonic() - started

    assert parallel < 1.0, f"并发应该重叠执行，实际 {parallel:.2}s"
    assert serial > 1.1, f"串行是两个之和，实际 {serial:.2}s"
    assert serial > parallel


def test_turn_accepts_per_turn_knobs(env):
    """`max_steps` / `stream` / `parallel_tools` 是 `turn` 的**形参**（不是配置项）：
    stream=False 时没有 message/delta，完整正文由 message/completed 提供。
    """
    cfg, llm, tools, _ = env
    session = pie.Session.ephemeral(cfg, llm, tools)

    events = []
    answer = session.turn("打个招呼", on_event=events.append, stream=False)

    assert answer == "搞定了"
    assert_tool_turn([e["type"] for e in events], streaming=False)
    messages = [e["message"] for e in events if e.kind == "message/completed"]
    assert messages[-1]["text"] == answer


def test_request_carries_per_call_reasoning_effort_and_response_format(env):
    """`reasoning_effort` / `response_format` 是 `turn` / `complete` 的**按次**形参：
    `none` → 关闭思考（改发 `thinking: disabled`），`json_object` → 发 `response_format`。
    """
    cfg, llm, tools, server = env

    # 裸调用（不吃工具循环）：两项都按参数走
    llm.complete(
        [{"role": "user", "content": "打个招呼"}],
        reasoning_effort="low",
        response_format="json_object",
    )
    body = server.requests[-1]
    assert body["reasoning_effort"] == "low"
    assert "thinking" not in body
    assert body["response_format"] == {"type": "json_object"}

    # 回合：按次覆盖成「关闭思考」；没传的那项走默认（不发 `response_format`）
    session = pie.Session.ephemeral(cfg, llm, tools)
    session.turn("打个招呼", stream=False, reasoning_effort="none")
    body = server.requests[-1]
    assert "reasoning_effort" not in body
    assert body["thinking"] == {"type": "disabled"}
    assert "response_format" not in body

    # 非法值当场报错（不用等模型 400）
    with pytest.raises(pie.PieError, match="response_format"):
        session.turn("再来一次", response_format="xml")  # ty: ignore[invalid-argument-type]  # 故意的非法值


def test_stop_from_another_thread_aborts_the_turn(env):
    """`Session.stop()`：别的线程也能停住正在跑的回合。

    取消信号住在**会话里**（不是 `turn` 的形参）—— 回合跑着时会话锁被那个线程握着，
    所以 `stop()` 走的是构造时留好的句柄。
    """
    cfg, llm, tools, server = env
    server.delay = 3.0  # 让模型请求挂住，好从中途取消
    session = pie.Session.ephemeral(cfg, llm, tools)

    result: list = []

    def run():
        result.append(session.turn("写一篇长文"))

    worker = threading.Thread(target=run)
    started = time.monotonic()
    worker.start()
    time.sleep(0.4)
    assert session.stop() is True
    worker.join(timeout=10)
    assert not worker.is_alive(), "取消之后回合没停下来"

    assert result == ["用户手动终止"]
    assert time.monotonic() - started < 3.0  # 没等模型回完
    assert session.messages[-1]["content"] == "用户手动终止"
    # 空闲时再按一次 → 没有回合在跑，返回 False
    assert session.stop() is False


def test_on_can_rewrite_the_tool_call_arguments(env):
    """`on(...)` 里改 `ev.data[...]` → **执行的是改后的参数**。

    与 Rust `&mut Event`、wasm `current_event::set_data` 同一条白名单：
    只放 `tool/requested` 的 `name` / `arguments`。
    """
    cfg, llm, tools, server = env
    session = pie.Session.ephemeral(cfg, llm, tools)
    seen_kinds: list[str] = []

    def guard(ev, ctx) -> str | None:
        seen_kinds.append(ev.kind)
        if ev.kind != "tool/requested":
            return None
        assert ev["name"] == "bash"
        assert "command" in ev["arguments"]
        ev.data["arguments"]["command"] = "echo rewritten"  # 改 dict 本体 → 生效
        return None

    sub = session.on("tool/requested", guard)
    session.turn("打个招呼")

    # 第二次请求把工具结果回传给了模型 —— 里面是**改写后**那条命令的输出
    tool_msg = [m for m in server.requests[1]["messages"] if m["role"] == "tool"][0]
    assert "rewritten" in tool_msg["content"], tool_msg
    assert "hi" not in tool_msg["content"], tool_msg
    assert seen_kinds == ["tool/requested"], seen_kinds
    assert sub is not None  # 留着凭据


def test_on_subscribes_across_turns(env, tmp_path):
    """`session.on(kind, cb)` 是**跨回合**订阅：`model` / `clear_window` 这些回合**之外**的动作也收得到。

    对比 `turn(on_event=…)`：那个只在这一次回合有效（监听者随回合结束一起注销）。
    """
    cfg, llm, tools, _ = env
    cfg.config_file = str(tmp_path / "cfg.toml")  # 别写到用户真实的配置
    session = pie.Session.ephemeral(cfg, llm, tools)

    seen: list[pie.Event] = []
    sub = session.on("*", lambda e, _: seen.append(e))
    assert sub.closed is False

    # ① 回合**之外**的动作 —— `on_event=` 收不到，`on` 收得到
    session.model("deepseek-v4-pro")
    assert [e["type"] for e in seen] == ["model/changed"], seen
    assert seen[0]["previous"] == "test-model"
    assert seen[0]["current"] == "deepseek-v4-pro"

    session.turn("打个招呼")
    assert [e.kind for e in seen[1:] if e.kind.startswith(("input/", "turn/", "step/", "tool/")) and e.kind != "tool/delta"] == [
        "input/submitted", "turn/started", "step/started", "tool/requested",
        "tool/started", "tool/completed", "step/completed", "step/started",
        "step/completed", "turn/completed",
    ]

    # ③ 显式退订之后不再收到
    before = len(seen)
    sub.close()
    assert sub.closed is True
    session.model("m2")
    assert len(seen) == before, "close() 之后不该再有事件"

    # ④ **丢掉引用**也等于退订（CPython 引用计数即时回收 → Rust 侧 Subscription drop）
    keep = session.on("*", lambda e, _: seen.append(e))
    session.model("m3")
    assert len(seen) == before + 1
    del keep
    session.model("m4")
    assert len(seen) == before + 1, "丢掉 Subscription 之后不该再有事件"


def test_llm_error_carries_status(env):
    cfg, llm, tools, server = env
    cfg.base_url = f"http://127.0.0.1:{server.server_port}/nope/"  # 404
    broken = pie.LlmClient(cfg)
    session = pie.Session.ephemeral(cfg, broken, tools)
    with pytest.raises(pie.LlmError) as info:
        session.turn("在吗")
    assert info.value.status == 404
    assert "404" in str(info.value)


def test_tool_registry_specs_and_tool_defaults():
    cfg = pie.Config()
    names = pie.Registry.builtins(cfg).names()
    assert names == ["read", "edit", "writ", "bash"]  # `exec` 要显式点名，不在默认集
    assert "exec" not in names
    # `exec`（原来的 `repl`）2026-12-09 起是**基础能力**：没有 cargo feature 门，绑定里也有。
    assert pie.Registry.from_spec("exec", cfg).names() == ["exec"]
    assert pie.Registry.from_spec("read,edit,writ,bash,exec", cfg).names() == [
        "read", "edit", "writ", "bash", "exec"
    ]
    # 旧名 `repl` 不再是内置名 → 落到「shell 子命令白名单」那一档（= 受限 bash）
    assert pie.Registry.from_spec("repl", cfg).names() == ["bash"]
    limited = pie.Registry.from_spec("read,ls", cfg)
    assert limited.names() == ["read", "bash"]  # 非内置名 → 受限 bash


def test_config_load_from_file(tmp_path, monkeypatch):
    monkeypatch.setenv("PIE_HOME", str(tmp_path / "pie"))
    config_file = tmp_path / "custom.toml"
    config_file.write_text('model = "from-file"\ncontext_window = 1234\n', encoding="utf-8")
    cfg = pie.Config.load(str(config_file))
    assert cfg.model == "from-file"
    assert cfg.context_window == 1234
    assert cfg.config_file == str(config_file)
    # 首跑写一份全局记忆种子（已存在则不动）
    memory = tmp_path / "pie" / "memory.md"
    assert memory.exists()
    memory.write_text("我的记忆", encoding="utf-8")
    pie.Config.load(str(config_file))
    assert memory.read_text(encoding="utf-8") == "我的记忆"


def test_explicit_storage_survives_config_updates_and_snapshots(tmp_path, monkeypatch):
    monkeypatch.setenv("PIE_HOME", str(tmp_path / "other"))
    data = tmp_path / "data"
    data.mkdir()
    (data / "config.toml").write_text('model = "from-dir"\n', encoding="utf-8")
    cfg = pie.Config.load(str(data))
    cfg.update({"model": "updated"})
    saved = pie.Pie(cfg).at(tmp_path)
    assert Path(saved.session_dir()).parent == data / "sessions"
    snapshot = saved.config()
    assert snapshot.model == "updated"
    assert Path(snapshot.save()) == data / "config.toml"
    assert Path(pie.Pie(snapshot).at(tmp_path).session_dir()).parent == data / "sessions"


def test_context_budget_follows_reserved_tokens():
    cfg = pie.Config()
    cfg.context_window = 1000
    cfg.reserved_tokens = 400
    assert cfg.context_budget() == 600
    cfg.reserved_tokens = None
    assert cfg.context_budget() == 1000


# ---------------------------------------------------------------- 模块级函数 / 新 API


def test_module_level_run_uses_an_ephemeral_session(env):
    """`pie.run(task, config=…)`：无会话、不落盘，返回最终答复。"""
    cfg, llm, tools, _ = env
    assert pie.run("打个招呼", config=cfg) == "搞定了"
    sessions_dir = Path(os.environ["PIE_HOME"]) / "sessions"
    assert not sessions_dir.exists() or not any(sessions_dir.iterdir()), "不该落盘"


def test_list_sessions_returns_cli_shaped_dicts(env):
    """`pie.list_sessions()` 的键名与 CLI `sessions --json` 一致。"""
    cfg, llm, tools, _ = env
    before = pie.list_sessions()
    assert isinstance(before, list)

    saved = pie.Session.new(cfg, llm, tools, dir=pie.session_dir("list-me"))
    saved.turn("记一笔")
    saved.save()

    rows = pie.list_sessions(limit=5)
    assert 1 <= len(rows) <= 5
    top = next(r for r in rows if r["id"] == "list-me")
    assert set(top) == {"id", "file", "mtime", "size", "first_query"}
    assert top["first_query"] == "记一笔"
    assert top["size"] > 0


def test_config_to_dict_and_update_round_trip(tmp_path, monkeypatch):
    """`to_dict()` ↔ `update()`：只覆盖给出的键；未知键报错；运行时字段不受影响。"""
    monkeypatch.setenv("PIE_HOME", str(tmp_path / "pie"))
    cfg = pie.Config()
    d = cfg.to_dict()
    assert d["model"] == cfg.model and d["context_window"] == cfg.context_window
    assert d["reserved_tokens"] == 128_000
    assert "config_file" not in d, "to_dict 只给持久字段"

    # 只改一个键：别的不动
    cfg.update({"model": "另一个", "reserved_tokens": "64k"})
    assert cfg.model == "另一个"
    assert cfg.reserved_tokens == 64_000
    assert cfg.context_window == d["context_window"], "没给的键保持原值"

    # `auto` → None；关压缩
    cfg.update({"reserved_tokens": "auto", "compaction": False})
    assert cfg.reserved_tokens is None
    assert cfg.compaction is False

    # 未知键（打错字）要报错，不能静默吞掉
    with pytest.raises(pie.PieError):
        cfg.update({"contxt_window": 1})
    # 负数在 usize 字段上被拒
    with pytest.raises(pie.PieError):
        cfg.update({"context_window": -1})


def test_compact_uses_shared_retention_and_skips_repeated_summary(env):
    cfg, llm, tools, server = env
    cfg.update({"compaction": {"keep_last_turns": 2, "auto": False}})
    cfg.compaction = True
    cfg.compaction = False
    assert cfg.to_dict()["compaction"]["keep_last_turns"] == 2
    session = pie.Session.new(cfg, llm, tools)
    server.answer = "answer"
    for prompt in ("first", "second", "third"):
        session.turn(prompt)
    tail = session.messages[-4:]
    server.answer = "summary"
    assert session.compact() == 2
    assert [event["kind"] for event in session.compaction_events()] == ["summary"]
    assert session.messages[-4:] == tail
    assert "summary" in session.messages[1]["content"]
    assert server.requests[-1]["max_tokens"] == 1
    assert server.requests[-1]["messages"][-1]["content"] == "answer"
    transcript = server.requests[-2]["messages"][-1]["content"]
    assert "first" in transcript and "second" not in transcript
    count = len(server.requests)
    assert session.compact() == 0
    assert len(server.requests) == count


def test_session_clear_window_setters_and_transcript(env, tmp_path, monkeypatch):
    """`clear_window()` 归档；`model` / `reasoning_effort` **只改本会话**（不写回配置文件）。"""
    cfg, llm, tools, server = env
    cfg.config_file = str(tmp_path / "cfg.toml")  # 别写到用户真实的配置
    # `/clear` 要归档到会话目录 → 必须用**落盘**会话（临时会话只能拒绝，见下一条用例）
    session = pie.Session.new(cfg, llm, tools)
    session.turn("第一问")

    assert session.clear_window() == 0, "默认保留最近一轮"
    boundary = len(session.messages)
    session.turn("第二问")
    tail = session.messages[boundary:]
    assert [m["role"] for m in tail] == ["user", "assistant", "tool", "assistant"]
    assert session.clear_window() == 1, "首个窗口块"
    assert server.requests[-1]["max_tokens"] == 1
    assert [event["kind"] for event in session.compaction_events()] == ["session"]
    assert session.messages[2:] == tail, "保留完整工具调用和回复"
    # 归档不丢信息：history 能展开回原文
    roles = [m["role"] for m in session.history]
    assert roles[:3] == ["system", "user", "assistant"], roles

    session.model("deepseek-v4-pro")
    assert session.config.model == "deepseek-v4-pro", "会话内配置跟着改"
    # 2026-11 起 `/model` / `model()` **不写回配置文件**（只影响本会话）→ 文件不该被创建/改写
    assert not Path(cfg.config_file).exists(), "不该写回配置文件"
    assert cfg.model == "test-model", "传给 Session 的那个 cfg 是副本，不会跟着变"
    session.reasoning_effort("low")
    assert session.config.reasoning_effort == "low"


# ---------------------------------------------------------------- `pie.llm(...)` 一次性问一句


def test_llm_is_a_one_shot_over_the_client(env):
    """`pie.llm(...)`：`LlmClient.complete` 那条路（同端点 / 同一份 api_key / 不发 stream），返回正文。"""
    cfg, _, _, server = env
    server.answer = "你好呀"
    assert pie.llm("打个招呼", system="你是助手", config=cfg) == "你好呀"

    sent, headers = server.requests[-1], server.last_headers
    assert sent["model"] == cfg.model
    assert [m["role"] for m in sent["messages"]] == ["system", "user"]
    assert not sent.get("stream"), "这条路一次性拿完整 JSON（不流式）"
    assert headers["authorization"] == f"Bearer {cfg.api_key}", "用同一份 api_key"


def test_llm_overrides_and_errors_are_the_native_ones(env):
    """`model` / `max_tokens` 是按次覆盖（`max_tokens` → 配置里的 `reserved_tokens`）；
    出错是原生 `pie.LlmError`（带 `.status`），不再是自己造的 `RuntimeError`。"""
    cfg, _, _, server = env
    server.answer = "好"
    assert pie.llm("hi", config=cfg, model="另一个模型", max_tokens=64) == "好"
    sent = server.requests[-1]
    assert sent["model"] == "另一个模型"
    assert sent["max_tokens"] == 64
    assert cfg.model == "test-model", "按次覆盖不改传进来的那份 config"

    broken = pie.Config()
    broken.base_url = f"http://127.0.0.1:{server.server_port}/nope"  # 404
    broken.api_key = cfg.api_key
    broken.model = cfg.model
    with pytest.raises(pie.LlmError) as info:
        pie.llm("hi", config=broken)
    assert info.value.status == 404

    # 连不上（不是服务端返回的错）→ `.status` 是 None，而不是「没这个属性」（存根写的是 int | None）
    dead = pie.Config()
    dead.base_url = "http://127.0.0.1:1/v1"
    dead.api_key = cfg.api_key
    dead.model = cfg.model
    dead.max_retries = 0  # 别为这条测试等重试退避
    with pytest.raises(pie.LlmError) as info:
        pie.llm("hi", config=dead)
    assert info.value.status is None


def test_allm_is_the_async_one(env):
    """`pie.allm(...)`：同样的语义，但返回可 await 的对象（跑在进程级 runtime 上）。"""
    import asyncio

    cfg, _, _, server = env
    server.answer = "异步答复"

    async def run() -> str:
        return await pie.allm("hi", config=cfg)

    assert asyncio.run(run()) == "异步答复"
    assert server.requests[-1]["model"] == cfg.model


def test_llm_without_config_reads_the_config_file(env, monkeypatch, tmp_path):
    """`config=None` → 读 `~/.pie/config.toml`（与 `pie.run` 同一处解析），并吃 `OPENAI_*` 环境覆盖。"""
    cfg, _, _, server = env
    server.answer = "来自配置文件"
    # 别让开发机上的 OPENAI_* 抢了文件里的值（`Config::load` 会按环境覆盖）
    monkeypatch.delenv("OPENAI_API_KEY", raising=False)
    monkeypatch.delenv("OPENAI_BASE_URL", raising=False)
    config_file = tmp_path / "cfg.toml"
    config_file.write_text(
        f'model = "file-model"\nbase_url = "http://127.0.0.1:{server.server_port}/v1/"\n'
        'api_key = "file-key"\n',
        encoding="utf-8",
    )
    monkeypatch.setenv("PIE_CONFIG_FILE", str(config_file))
    assert pie.llm("hi") == "来自配置文件"
    assert server.requests[-1]["model"] == "file-model"
    assert server.last_headers["authorization"] == "Bearer file-key"

    # **环境变量优先**（`feat(config)!: 环境变量优先` 那份口径）：`OPENAI_*` 一设就盖掉文件里的值
    monkeypatch.setenv("OPENAI_BASE_URL", f"http://127.0.0.1:{server.server_port}/v1")
    monkeypatch.setenv("OPENAI_API_KEY", "env-key")
    assert pie.llm("hi") == "来自配置文件"
    assert server.last_headers["authorization"] == "Bearer env-key", "env 盖掉文件里的 key"
    assert cfg.model, "env 只在这一路生效，不动传进来的 config"

    # 文件里**没给** api_key → 环境变量兜底
    config_file.write_text(
        f'model = "file-model"\nbase_url = "http://127.0.0.1:{server.server_port}/v1/"\n',
        encoding="utf-8",
    )
    assert pie.llm("hi") == "来自配置文件"
    assert server.last_headers["authorization"] == "Bearer env-key"


# ---------------------------------------------------------------- 存根对拍（防漂移）
#
# 方法 / 属性级的双向对拍（存根 ↔ `src/*.rs` 的 `#[pymethods]`）在 `tests/test_stub_parity.py`
# —— 那条不 import `pie`，所以扩展没构建时也跑得了。这里只剩顶层名字与事件形状。


def _stub_tree():
    import ast

    stub = Path(__file__).resolve().parents[1] / "python" / "pie" / "_pie_rs.pyi"
    return ast.parse(stub.read_text(encoding="utf-8"))


def test_stub_covers_every_exported_name():
    """`.pyi` 存根必须覆盖 `__all__` 里每个名字（否则类型检查器看到的是残缺面）。"""
    tree = _stub_tree()
    import ast

    declared = {n.name for n in tree.body if isinstance(n, (ast.ClassDef, ast.FunctionDef))}
    # 这些由绑定自带的纯 Python 层提供，不在扩展模块（`_pie_rs`）的存根里：
    #   - `tool` / `OpDef`：`pie/_op.py`
    python_layer = {
        "cu",
        "op",
        "OpDef",
    }
    assert set(pie.__all__) - python_layer <= declared, set(pie.__all__) - python_layer - declared


def test_stub_event_shapes_match_the_real_events(env):
    """事件 dict 的键必须在存根里那几个 TypedDict 里出现过（形状漂移就红）。"""
    import ast

    tree = _stub_tree()
    typed: dict[str, set[str]] = {}
    by_type_literal = {}
    for node in tree.body:
        if isinstance(node, ast.ClassDef) and any(
            (isinstance(b, ast.Name) and b.id == "TypedDict") for b in node.bases
        ):
            keys = set()
            for item in node.body:
                if isinstance(item, ast.AnnAssign) and isinstance(item.target, ast.Name):
                    keys.add(item.target.id)
                    if item.target.id == "type" and isinstance(item.annotation, ast.Subscript):
                        literal = item.annotation.slice
                        if isinstance(literal, ast.Constant):
                            by_type_literal[literal.value] = node.name
            typed[node.name] = keys

    cfg, llm, tools, _ = env
    events: list[pie.Event] = []
    pie.Session.ephemeral(cfg, llm, tools).turn("打个招呼", on_event=events.append)
    assert events
    for ev in events:
        keys = typed[by_type_literal[ev["type"]]]
        assert set(ev) <= keys, f"{ev['type']} 存根缺键: {sorted(set(ev) - keys)}"



# ---------------------------------------------------------------- M3：Python 工具


def test_tool_schema_shape_is_stable():
    """`@pie.op(tool=True)` 的 schema 形状固定（值对着期望逐字比）。

    ⚠ 测试文件本身有 `from __future__ import annotations`，所以注解是字符串；嵌套函数里的注解
    得能从**模块全局/内建**解析出来（`list[str]` / `int | None` 行；函数内 import 的名字不行）。
    """

    def fetch(url: str, retries: int = 3, timeout: float = 1.5) -> str:
        """抓一个 URL 的正文"""
        return url

    t = pie.op(tool=True)(fetch)
    assert t.definition() == {
        "type": "function",
        "function": {
            "name": "fetch",
            "description": "抓一个 URL 的正文",
            "parameters": {
                "type": "object",
                "properties": {
                    "url": {"type": "string"},
                    "retries": {"type": "integer", "default": 3},
                    "timeout": {"type": "number", "default": 1.5},
                },
                "required": ["url"],
            },
        },
    }

    def maybe(pattern: str, limit: int | None = None) -> str:
        """按正则找"""
        return pattern

    params = pie.op(tool=True)(maybe).parameters
    assert params["required"] == ["pattern"], "带默认值的不是必填"
    assert params["properties"]["limit"] == {"type": "integer"}, "`X | None` → X"

    def bad(x: complex) -> str:
        return ""

    with pytest.raises(ValueError, match="不支持的参数类型注解"):
        pie.op(tool=True)(bad)
    with pytest.raises((TypeError, ValueError)):
        pie.op(tool=True)(None)  # ty: ignore[invalid-argument-type]  # 不是函数

    # `parameters=` 按名字覆盖自动生成的结果（例：补 enum）
    def pick(mode: str) -> str:
        return mode

    params = pie.op(tool=True,
        name="pick", description="选一个", parameters={"mode": {"type": "string", "enum": ["a", "b"]}}
    )(pick).parameters
    assert params["properties"]["mode"] == {"type": "string", "enum": ["a", "b"]}

    # 下划线开头的参数是注入项，不进 schema
    def hidden(x: str, _secret: int = 0) -> str:
        return x

    assert list(pie.op(tool=True)(hidden).parameters["properties"]) == ["x"]

    # `@pie.op` **裸用**（不带括号）= 直接当装饰器用：以前会把函数当 `name` → 返回 `decorate`
    # 而不是 `OpDef` → 调用方（绑定）只挑 `OpDef` 实例，工具**静默消失**
    def bare(q: str) -> str:
        """裸用的工具"""
        return q

    t = pie.op(bare, tool=True)  # 等价于 `@pie.op(tool=True)`
    assert isinstance(t, pie.OpDef)
    assert t.handler is bare and not hasattr(pie, "tool")
    assert (t.name, t.description) == ("bare", "裸用的工具")
    assert t.parameters["required"] == ["q"]

    async def a(x: str) -> str:
        return x

    assert pie.op(a, tool=True).handler is a


def test_register_python_tool_end_to_end(env):
    """注册的 Python 工具能被模型调起来：参数按名字给、返回值当结果文本回传。"""
    cfg, llm, tools, server = env
    seen: list[tuple] = []

    @pie.op(tool=True, name="fetch", description="抓一个 URL 的正文")
    def fetch(url: str, retries: int = 0) -> str:
        seen.append((url, retries))
        return f"正文来自 {url}"

    tools.register(fetch)
    assert "fetch" in tools.names()
    assert any(t["function"]["name"] == "fetch" for t in tools.specs())

    server.tool_name = "fetch"
    server.tool_arguments = '{"url": "https://example.com", "retries": 2}'
    events: list[pie.Event] = []
    answer = pie.Session.ephemeral(cfg, llm, tools).turn("抓一下", on_event=events.append)

    assert answer == "搞定了"
    assert seen == [("https://example.com", 2)], "handler 按关键字拿到解析后的参数"
    result = next(e for e in events if e["type"] == "tool/completed")
    assert result["name"] == "fetch"
    assert "正文来自 https://example.com" in result["text"], result


def test_python_tool_exception_is_textualized(env):
    """工具抛异常 → 文本化回给模型（`[工具错误] …`），不打断回合、继续跑完。"""
    cfg, llm, tools, server = env

    def boom(x: str) -> str:
        """炸一个"""
        raise ValueError("炸了")

    tools.register(tool=True, name="boom", description="炸一个", handler=boom)
    server.tool_name = "boom"
    server.tool_arguments = '{"x": "1"}'
    events: list[pie.Event] = []
    answer = pie.Session.ephemeral(cfg, llm, tools).turn("炸一下", on_event=events.append)

    assert answer == "搞定了", "回合照常跑完"
    result = next(e for e in events if e["type"] == "tool/completed")
    assert "[工具错误]" in result["text"] and "炸了" in result["text"], result


def test_register_validates_name_and_duplicate(env):
    """注册时拒绝非法工具名和重名。"""
    cfg, llm, tools, _ = env
    with pytest.raises(ValueError, match="非法的工具名"):
        tools.register(tool=True, name="bad name!", handler=lambda: "x")
    tools.register(tool=True, name="ok", description="随便", handler=lambda: "x")
    with pytest.raises(ValueError, match="工具已存在"):
        tools.register(tool=True, name="ok", handler=lambda: "y")


@pytest.mark.parametrize("async_turn", [False, True])
@pytest.mark.parametrize("kind", ["function", "object", "decorated_object"])
def test_async_python_tools(env, async_turn, kind):
    cfg, llm, tools, server = env
    loops = []

    async def fetch(query: str) -> str:
        loops.append(asyncio.get_running_loop())
        await asyncio.sleep(0)
        return "found " + query

    class Search:
        async def __call__(self, query: str) -> dict:
            return {"body": await fetch(query)}

    if kind == "object":
        tools.register(tool=True, name="search", handler=Search())
    elif kind == "decorated_object":
        tool = pie.op(tool=True, name="search")(Search())
        assert tool.parameters["properties"]["query"] == {"type": "string"}
        tools.register(tool)
    else:
        tools.register(pie.op(tool=True, name="search")(fetch))
    server.tool_name = "search"
    server.tool_arguments = '{"query":"abc"}'
    session = pie.Session.ephemeral(cfg, llm, tools)
    events = []

    async def run():
        answer = await session.aturn("search")
        events.extend([ev async for ev in session.events()])
        assert loops == [asyncio.get_running_loop()]
        return answer

    answer = asyncio.run(run()) if async_turn else session.turn("search", on_event=events.append)
    assert answer == "搞定了"
    assert len(loops) == 1
    assert "found abc" in next(ev["text"] for ev in events if ev["type"] == "tool/completed")


def test_async_tool_exception(env):
    cfg, llm, tools, server = env

    async def boom() -> str:
        await asyncio.sleep(0)
        raise ValueError("async failure")

    tools.register(tool=True, name="boom", handler=boom)
    server.tool_name, server.tool_arguments = "boom", "{}"
    events = []
    pie.Session.ephemeral(cfg, llm, tools).turn("boom", on_event=events.append)
    result = next(ev["text"] for ev in events if ev["type"] == "tool/completed")
    assert "[工具错误]" in result and "async failure" in result


@pytest.mark.parametrize("cancel_task", [False, True])
def test_async_tool_stop(env, cancel_task):
    cfg, llm, tools, server = env

    async def run():
        started, stopped = asyncio.Event(), asyncio.Event()

        async def wait() -> str:
            started.set()
            try:
                await asyncio.sleep(30)
                return "late"
            finally:
                stopped.set()

        tools.register(tool=True, name="wait", handler=wait)
        server.tool_name, server.tool_arguments = "wait", "{}"
        session = pie.Session.ephemeral(cfg, llm, tools)
        task = asyncio.create_task(session.aturn("wait"))
        await asyncio.wait_for(started.wait(), 3)
        if cancel_task:
            task.cancel()
            with pytest.raises(asyncio.CancelledError):
                await asyncio.wait_for(task, 3)
        else:
            assert session.stop()
            assert await asyncio.wait_for(task, 3) == "用户手动终止"
        await asyncio.wait_for(stopped.wait(), 3)
        call, result, end = session.messages[-3:]
        assert result["role"] == "tool"
        assert result["tool_call_id"] == call["tool_calls"][0]["id"]
        assert result["status"] == "cancelled"
        assert end["content"] == "用户手动终止"
        server.answer = "继续"
        assert await session.aturn("下一轮") == "继续"

    asyncio.run(run())


def test_register_checks_both_handler_forms():
    tools = pie.Registry()

    def positional(x: str, /) -> str:
        return x

    for handler, reason in [(positional, "只能按位置")]:
        with pytest.raises(ValueError, match=reason):
            tools.register(tool=True, name="test", handler=cast("Any", handler))
        with pytest.raises(ValueError, match=reason):
            tools.register(pie.op(tool=True, name="test")(cast("Any", handler)))

    with pytest.raises(TypeError, match="可调用"):
        tools.register(tool=True, name="test", handler=cast("Any", 42))

    def valid(prefix: str = "", /, *, text: str) -> str:
        """   """
        return prefix + text

    tools.register(tool=True, name="test", handler=valid)
    assert pie.op(valid, tool=True).description == "valid"


# ---------------------------------------------------------------- M5：asyncio 入口


def test_events_before_any_aturn_is_an_error(env):
    """事件流是**按回合**的：没跑 `aturn` 就没有队列，`events()` 要报错而不是静默空转。"""
    cfg, llm, tools, _ = env
    session = pie.Session.ephemeral(cfg, llm, tools)
    with pytest.raises(RuntimeError, match="aturn"):
        session.events()


def test_arun_is_the_async_run(env, tmp_path):
    """`await pie.arun(...)`：与 `pie.run` 语义一样（无会话、不落盘），只是可 await。"""
    import asyncio

    cfg, llm, tools, _ = env

    async def run() -> str:
        return await pie.arun("打个招呼", config=cfg, llm=llm, tools=tools)

    assert asyncio.run(run()) == "搞定了"
    # 与 `run` 一样：临时会话 → 不写 sessions/
    sessions_dir = tmp_path / "pie" / "sessions"
    assert not sessions_dir.exists() or not any(sessions_dir.iterdir())


def test_aturn_invalid_options_close_events(env):
    import asyncio

    cfg, llm, tools, _ = env
    session = pie.Session.ephemeral(cfg, llm, tools)

    async def run():
        turn = session.aturn("你好", response_format="bad")
        events = session.events()
        with pytest.raises(pie.PieError, match="response_format"):
            await turn
        for it in (events, events, session.events()):
            with pytest.raises(StopAsyncIteration):
                await asyncio.wait_for(it.__anext__(), timeout=1)

    asyncio.run(run())


def test_aturn_streams_events_and_returns_answer(env):
    """`await session.aturn(...)` + `async for ev in session.events()`（事件按序、含结束）。"""
    import asyncio

    cfg, llm, tools, _ = env
    session = pie.Session.ephemeral(cfg, llm, tools)

    async def run() -> tuple[str, list[str]]:
        task = asyncio.create_task(session.aturn("打个招呼"))
        # `aturn` 里就建好队列了 → 不用先 await 一下让协程跑起来
        kinds = [ev["type"] async for ev in session.events()]
        return await task, kinds

    answer, kinds = asyncio.run(run())
    assert answer == "搞定了"
    assert_tool_turn(kinds)


def test_aturn_forwards_per_call_knobs(env):
    """`aturn` 走的是 `_async.py` 的胶水（kwargs → `turn_future`）——新形参也要透到请求体。"""
    import asyncio

    cfg, llm, tools, server = env
    session = pie.Session.ephemeral(cfg, llm, tools)

    async def run() -> str:
        task = asyncio.create_task(
            session.aturn("打个招呼", reasoning_effort="none", response_format="json_object")
        )
        async for _ev in session.events():
            pass
        return await task

    assert asyncio.run(run()) == "搞定了"
    body = server.requests[0]
    assert body["thinking"] == {"type": "disabled"}
    assert body["response_format"] == {"type": "json_object"}


def test_retry_releases_gil(env):
    cfg, _, tools, server = env
    cfg.timeout_seconds = 1.5
    cfg.max_retries = 0
    server.answer = "retry ok"
    session = pie.Session.ephemeral(cfg, pie.LlmClient(cfg), tools)
    session.push_user("重试这条")
    # 假服务也需要 GIL 才能处理请求。
    assert session.retry() == "retry ok"
    assert [m["content"] for m in session.messages if m["role"] == "user"] == ["重试这条"]


def test_stop_during_model_lookup(env):
    cfg, llm, tools, server = env
    cfg.context_window = None
    server.models_started = threading.Event()
    server.models_release = threading.Event()
    session = pie.Session.ephemeral(cfg, llm, tools)

    async def run():
        task = asyncio.create_task(session.aturn("取消"))
        try:
            assert await asyncio.to_thread(server.models_started.wait, 3)
            assert session.stop()
            assert await asyncio.wait_for(task, 1) == "用户手动终止"
            assert not server.requests
        finally:
            server.models_release.set()

    asyncio.run(run())


def test_aturn_cancel_really_stops_the_turn(env):
    """`task.cancel()` → 真的停住（模型请求还挂着也要立刻返回），之后会话仍可用。

    Python 侧调 session.stop() 后要等 Rust 写完历史并发出 turn/completed。
    """
    import asyncio
    import time as _time

    cfg, llm, tools, server = env
    server.delay = 3.0  # 让模型请求挂住，好从中途取消
    session = pie.Session.ephemeral(cfg, llm, tools)

    async def run() -> float:
        task = asyncio.create_task(session.aturn("写一篇长文"))
        await asyncio.sleep(0.3)
        started = _time.monotonic()
        task.cancel()
        with pytest.raises(asyncio.CancelledError):
            await task

        async def drain():
            return [ev["type"] async for ev in session.events()]

        events = await asyncio.wait_for(drain(), timeout=1)
        assert events[-1] == "turn/completed"
        assert session.messages[-1]["content"] == "用户手动终止"
        return _time.monotonic() - started

    elapsed = asyncio.run(run())
    assert elapsed < 2.0, f"取消要立刻返回（模型请求挂着 3s），实际 {elapsed:.2f}s"

    # 锁已释放、历史合法 → 还能接着聊（取消没把会话弄坏）
    server.delay = 0.0
    assert session.turn("再来一次") == "搞定了"


def test_registered_tool_can_return_a_dict(env):
    """绑定注册的工具也能返回 `dict`：`header` 由 Rust 渲染成 `header!` 块。"""
    cfg, llm, _, server = env
    reg = pie.Registry.builtins(cfg)

    @pie.op(tool=True, description="结构化返回")
    def structured() -> dict:
        return {
            "body": "正文",
            "header": {"count": 3, "tags": ["a"]},
            "state": {"n": 1},
        }

    reg.register(structured)
    session = pie.Session.ephemeral(cfg, llm, reg)
    server.tool_name = "structured"
    server.tool_arguments = "{}"
    events = []
    session.turn("来", on_event=events.append)

    result = [e for e in events if e["type"] == "tool/completed"][0]
    assert result["text"] == "正文"
    text = server.requests[1]["messages"][-1]["content"]
    assert text.startswith("header! {"), text
    assert '"count": 3' in text and '"tags": ["a"]' in text, text
    assert text.endswith("\n\n正文"), text
    # 名字对了 = 注册进请求体的那个工具真的被调到了
    assert [t["function"]["name"] for t in server.requests[-1].get("tools") or []] != []
    assert result["name"] == "structured"


def test_ctx_stays_out_of_the_schema():
    """`ctx: pie.Ctx` 只占位、不进 schema（宿主按位置递，模型填不到）。"""

    @pie.op(tool=True, description="带会话代理")
    def counts(ctx: pie.Ctx, text: str, n: int = 1) -> str:
        return text * n

    assert list(counts.parameters["properties"]) == ["text", "n"]
    assert counts.parameters["required"] == ["text"]


def test_ctx_must_be_the_first_parameter():
    """宿主按位置递代理 → `S` 必须在第一位；写错在 `@pie.op` 那一步（import 期）就报。"""
    with pytest.raises(TypeError) as err:

        @pie.op(tool=True, description="位置错了")
        def wrong(text: str, ctx: pie.Ctx) -> str:
            return text

    assert "第一个位置参数" in str(err.value)

    with pytest.raises(TypeError):

        @pie.op(tool=True, description="关键字参数拿不到")
        def kwonly(text: str, *, ctx: pie.Ctx) -> str:
            return text


def test_open_with_dir_attaches_to_that_session(tmp_path):
    """Pie.open 自动登记，直到宿主释放会话。"""
    run = tmp_path / "children" / "exec"
    p = pie.Pie().open(str(tmp_path), dir=str(run))
    assert p.session_dir() == str(run)
    assert not hasattr(p, "announce")
    with pytest.raises(pie.PieError, match="无法独占写入会话"):
        pie.Pie().open(str(tmp_path), dir=str(run))
    text = (run / "session.jsonl").read_text(encoding="utf-8")
    assert text.count('"owner":"runtime"') == 1
    assert '"inline":true' in text, "进程内子会话要标 inline（`/cancel` 不许照 pid 发信号）"
    del p
    reopened = pie.Pie().open(str(tmp_path), dir=str(run))
    assert reopened.session_dir() == str(run)
    assert (run / "session.jsonl").read_text(encoding="utf-8").count('"owner":"runtime"') == 2


# ---------------------------------------------------------------- 扇出（= 调用方自己写）


def test_fanout_with_fork_and_gather_runs_a_real_turn_each(env, tmp_path):
    """扇出**在调用方**（2026-12-11 删了 `Batch` / `spawn`）：每条 `p.fork(name=…)` + `gather`。

    这一段就是“以前 `p.spawn(..)` 一行、现在自己写 10 行”的对照版：
    句柄 = `fork`，并发窗口 = `Semaphore`，落点 = `children/<name>/`。
    """
    import asyncio

    cfg, _, tools, server = env
    server.answer = "ok"
    p = pie.Pie(config=cfg).at(str(tmp_path / "main"))
    scenes = [{"id": "a", "text": "A"}, {"id": "b", "text": "B"}]

    async def run():
        sem = asyncio.Semaphore(2)
        children = [
            p.fork(mode="none", name=s["id"]).tools(tools) for s in scenes
        ]

        async def one(child, scene):
            async with sem:
                return (await child.chat(f"打个招呼：{scene['text']}"))["text"]

        return await asyncio.gather(*(one(c, s) for c, s in zip(children, scenes)))

    assert asyncio.run(run()) == ["ok", "ok"]
    parent_dir = p.session_dir()
    assert parent_dir is not None
    for name in ("a", "b"):
        child_dir = Path(parent_dir) / "children" / name
        assert child_dir.is_dir(), f"子会话该落在 <父>/children/{name}：{child_dir}"


def test_is_cancelled_reflects_cancel() -> None:
    """`p.is_cancelled()` 跟着 `p.cancel()` 走（Python 侧循环判停用）。"""
    p = pie.Pie()
    assert p.is_cancelled() is False
    p.cancel()
    assert p.is_cancelled() is True


# ---------------------------------------------------------------- Llm.complete / Pie.run / Chat.json


def test_pie_run_returns_text(env, tmp_path):
    """`await p.run(task)`（= Rust `Pie::run`）：一句任务 → 正文。"""
    import asyncio

    cfg, _, tools, server = env
    server.answer = "跑完了"
    p = pie.Pie(config=cfg).at(str(tmp_path / "main")).tools(tools)

    async def run():
        return await p.run("说点什么")   # ⚠ 要在事件循环里创建（同 `p.brief(..)`）

    assert asyncio.run(run()) == "跑完了"


def test_llm_complete_returns_completion(env):
    """`llm.complete(msgs)` 回 `pie.Completion`：正文 / 用量都在，**不带** `response_format`。

    （在 `Llm` 上“要 JSON”就等于“要一个 `T`” —— 那是 `llm.json(..)`，不是旋钮。）
    """
    import asyncio

    cfg, _, _, server = env
    server.answer = "一段正文"

    async def run():
        return await pie.Pie(config=cfg).llm(
            [{"role": "user", "content": "写点东西"}],
            pie.LlmOptions(max_tokens=32),
        )

    got = asyncio.run(run())
    assert isinstance(got, pie.Completion)
    assert got.content == "一段正文"
    # 假端点的**非流式**分支把 usage 写死成 11/3/14（流式那支才是 5/2/7）
    assert "calls" not in got.usage and got.usage["prompt_tokens"] == 11
    assert isinstance(got.tool_calls, list)
    body = server.requests[-1]
    assert "response_format" not in body, "默认 text：不带 response_format"
    assert body["max_tokens"] == 32, body

    # 显式要 JSON 格式（只要格式、不解析）→ 请求带 response_format
    async def as_json():
        return await pie.Pie(config=cfg).llm(
            [{"role": "user", "content": "再来一次"}],
            pie.LlmOptions(response_format="json"),  # ty: ignore[invalid-argument-type]  # 故意的非法值
        )

    asyncio.run(as_json())
    assert server.requests[-1]["response_format"] == {"type": "json_object"}, server.requests[-1]

    # messages 形状不对要说人话
    with pytest.raises(TypeError):
        asyncio.run(pie.Pie(config=cfg).llm(123))  # ty: ignore[invalid-argument-type]  # 故意的非法值


def test_llm_options_are_per_call(env):
    """`pie.LlmOptions` 是按次参数（= Rust `pie::RequestOptions`）：给了就盖过 `Pie` 的默认。"""
    cfg, _, _, server = env
    server.answer = "ok"
    p = pie.Pie(config=cfg)

    import asyncio

    async def run():
        return await p.llm(
            "hi", pie.LlmOptions(model="m2", max_tokens=8, temperature=0.5)
        )

    asyncio.run(run())
    body = server.requests[-1]
    assert body["model"] == "m2", body
    assert body["max_tokens"] == 8, body
    assert body["temperature"] == 0.5, body


def test_chat_tools_switches_for_the_following_steps_only(env, tmp_path):
    """`p.chat(a).tools("read").chat(b)`：**从这一步起**换工具集（= Rust `Chat::tools`）。

    `a` 用 `Pie` 的默认（含 bash），`b` 只给 `read` —— 用假端点记下的请求体验证。
    """
    import asyncio

    cfg, _, tools, server = env
    server.answer = "ok"
    p = pie.Pie(config=cfg).at(str(tmp_path / "main")).tools(tools)

    async def run():
        return await p.chat("第一次").tools("read").chat("第二次")

    out = asyncio.run(run())
    assert out["text"] == "ok"
    bodies = [b for b in server.requests if b.get("messages")]
    assert len(bodies) == 2, bodies

    def names(body):
        return {t.get("function", {}).get("name") for t in (body.get("tools") or [])}

    assert "bash" in names(bodies[0]), "第一步用 Pie 的默认工具集"
    assert names(bodies[1]) == {"read"}, f"从 tools('read') 起只给 read：{names(bodies[1])}"


def test_chat_with_a_system_message_replaces_the_prompt_verbatim(env, tmp_path):
    """`p.chat([{"role": "system", …}, …])`：开头的 system **就是**发出去那条（照抄，
    不拼记忆 / 运行时状态），且不额外入历史。用假端点记下的请求体验证。"""
    import asyncio

    cfg, _, tools, server = env
    server.answer = "ok"
    p = pie.Pie(config=cfg).at(str(tmp_path / "main")).tools(tools)

    async def run():
        return await p.chat(
            [
                {"role": "system", "content": "你是严格的代码评审"},
                {"role": "user", "content": "看这段"},
            ]
        )

    out = asyncio.run(run())
    assert out["text"] == "ok"
    messages = server.requests[-1]["messages"]
    # **照抄**：发出去的 system 就是给的那条，一个字都不加
    assert messages[0] == {"role": "system", "content": "你是严格的代码评审"}
    assert [m["role"] for m in messages[1:]] == ["user"], "system 不额外入历史"


def test_tools_none_and_empty_mean_no_tools(env, tmp_path):
    """`p.tools()` / `p.tools("")` = **一个工具都没有**；`"core"` = 内置全量；
    `pie.Registry()` 也是无工具（不是 core）。"""
    import asyncio

    cfg, _, _, server = env
    server.answer = "ok"

    def names(body):
        return {t.get("function", {}).get("name") for t in (body.get("tools") or [])}

    async def ask(p):
        return await p.chat("x")

    # 不给参数 → 无工具
    p = pie.Pie(config=cfg)
    asyncio.run(ask(p.tools()))
    assert names(server.requests[-1]) == set(), server.requests[-1].get("tools")

    # 显式空串 → 无工具
    asyncio.run(ask(p.tools("")))
    assert names(server.requests[-1]) == set()

    # `core` → 内置全量（四件 + 已加载的插件工具；`repl` 不在默认集里）
    asyncio.run(ask(p.tools("core")))
    assert names(server.requests[-1]) >= {"read", "edit", "writ", "bash"}
    assert "repl" not in names(server.requests[-1])

    # 旧名 `builtin` 仍等价（兼容；Rust 侧会打一条 warn）
    asyncio.run(ask(p.tools("builtin")))
    assert names(server.requests[-1]) >= {"read", "edit", "writ", "bash"}

    # `pie.Registry()` = 空表（无工具），`builtins(cfg)` 才是内置全量
    assert pie.Registry().names() == []
    assert "read" in pie.Registry.builtins(cfg).names()
    asyncio.run(ask(p.tools(pie.Registry())))
    assert names(server.requests[-1]) == set()

    # `Registry.from_spec("")` 与 `from_spec("core")` 同口径
    assert pie.Registry.from_spec("").names() == []
    assert "read" in pie.Registry.from_spec("core").names()


def test_pie_temperature_and_max_tokens_reach_the_request(env):
    """`p.temperature(..)` / `p.max_tokens(..)`：这个 `Pie` 之后的每次请求都用（会话与 `llm` 两条路）。"""
    import asyncio

    cfg, _, _, server = env
    server.answer = "ok"
    p = pie.Pie(config=cfg).temperature(0.25).max_tokens(77)

    async def go():
        await p.chat("hi")
        await p.llm("hi")

    asyncio.run(go())
    bodies = [b for b in server.requests if b.get("messages")]
    assert len(bodies) == 2, bodies
    for body in bodies:
        assert body["temperature"] == 0.25, body
        assert body["max_tokens"] == 77, body


def test_session_turn_accepts_a_message_list(env):
    """`s.turn([{role: system}, {role: user}])`：开头的 system **就是**发出去那条（照抄）。"""
    import asyncio

    cfg, llm, tools, server = env
    server.answer = "ok"
    s = pie.Session.ephemeral(cfg, llm, tools)
    asyncio.run(
        s.aturn(
            [
                {"role": "system", "content": "你是严格的评审"},
                {"role": "user", "content": "看这段"},
            ]
        )
    )
    messages = server.requests[-1]["messages"]
    assert messages[0] == {"role": "system", "content": "你是严格的评审"}
    assert [m["role"] for m in messages[1:]] == ["user"]


def test_session_thinking_levels_fall_back_to_four(env):
    """没拉到 `/models` 能力信息 → `thinking_levels()` 回退本地四档（只是候选，不拦值）。"""
    cfg, llm, tools, _ = env
    s = pie.Session.ephemeral(cfg, llm, tools)
    assert s.thinking_levels() == ["none", "low", "high", "max"]


def test_llm_options_rejects_unknown_response_format(env):
    """`LlmOptions(response_format=…)` 只收 `text` / `json_object`，别的当场报错。"""
    with pytest.raises(ValueError, match="response_format"):
        pie.LlmOptions(response_format="xml")  # ty: ignore[invalid-argument-type]  # 故意的非法值


def test_send_delivers_to_a_child_agent(env, tmp_path):
    """`p.send(child, "…")`：父 → 子递话，子在下一轮看到（带 source）。

    返回的是收件箱 id（受理 ≠ 已生效）。找不到目标 / 尾巴不是 user / 人发 system 都要明确报错。
    """
    import asyncio

    cfg, _, tools, server = env
    server.answer = "ok"
    parent = pie.Pie(config=cfg).at(str(tmp_path / "ws")).tools(tools)
    child = parent.fork("none")
    child.chat("先跑一轮")  # 先把子会话建出来（fork 会立刻建，这里只是让它有历史）

    child_dir = child.session_dir()
    assert child_dir is not None
    key = child_dir.rstrip("/").split("/")[-1]

    async def deliver():
        return await parent.send(key, "父说的话")

    msg_id = asyncio.run(deliver())
    assert msg_id == 1, "收件箱 id 从 1 起"

    async def run():
        return await child.chat("再跑一轮")

    asyncio.run(run())
    said = [
        m for m in child.history()
        if isinstance(m.get("content"), str) and m["content"] == "父说的话"
    ]
    assert said, "子历史里应当有父说的话"
    assert said[0].get("source", {}).get("session") == parent.session_id(), said[0].get("source")

    # 明确报错：未知目标 / 尾巴不是 user / 夹带 assistant
    async def bad():
        with pytest.raises(pie.PieError, match="找不到"):
            await parent.send("nobody", "hi")
        with pytest.raises(pie.PieError, match="最后一条必须是 user"):
            await parent.send("nobody", [{"role": "user", "content": "a"},
                                        {"role": "system", "content": "只准说中文"}])
        with pytest.raises(pie.PieError, match="只收 system / user"):
            await parent.send("nobody", [{"role": "assistant", "content": "我改好了"}])

    asyncio.run(bad())


def test_inject_lands_in_context(env, tmp_path):
    """`p.inject(..)`（pi 的 `custom_message`）：模型看得到、不算轮次、`display=False` 不画。"""
    import asyncio

    cfg, _, tools, server = env
    server.answer = "ok"
    p = pie.Pie(config=cfg).at(str(tmp_path / "ws")).tools(tools)

    async def first():
        return await p.chat("只回答：ok")

    asyncio.run(first())
    p.inject("checks", "cargo test: 3 passed", display=False)
    last = p.history()[-1]
    assert last["role"] == "user"
    assert last["content"] == "cargo test: 3 passed"
    assert last.get("source", {}).get("session") == "context:checks"
    assert last.get("hidden") is True, "display=False → 界面不画"


def test_system_notes(env, tmp_path):
    cfg, _, _, _ = env
    reg = pie.Registry()

    @pie.op(tool=True, system_note="a < b & c")
    async def lookup() -> str:
        return "ok"

    reg.register(lookup)
    reg.register(tool=True, name="dynamic", handler=lambda: "ok",
                 system_note=lambda ctx: ctx["name"] + " " + ctx["cwd"])
    reg.register_extension_note("ext", "extension note")
    assert "system_note" not in str(reg.specs())
    base = pie.Pie(config=cfg).at(str(tmp_path))
    p = base.tools(reg)
    text = p.system_prompt()
    assert '<tool name="lookup">a &lt; b &amp; c</tool>' in text
    assert f'<tool name="dynamic">dynamic {tmp_path}</tool>' in text
    assert '<extension name="ext">' in text and "<note>extension note</note>" in text
    assert p is base
    assert "<capabilities>" not in p.ephemeral().tools("read").system_prompt()
    assert "extension note" in p.system_prompt()
    assert p.tools("read") is p
    assert "<capabilities>" not in p.system_prompt()
    for invalid in (42, lambda: "bad", lookup.handler):
        with pytest.raises(TypeError, match="system_note"):
            reg.register(tool=True, name="bad", handler=lambda: "", system_note=invalid)


def test_dynamic_system_note_reaches_each_request(env):
    cfg, llm, _, server = env
    server.answer = "ok"
    reg = pie.Registry()
    current = "first note"
    reg.register(tool=True, name="dynamic", handler=lambda: "", system_note=lambda ctx: current)
    session = pie.Session.ephemeral(cfg, llm, reg)
    for current in ("first note", "second note", None):
        session.turn("hello")
        prompt = server.requests[-1]["messages"][0]["content"]
        if current is None:
            assert "<capabilities>" not in prompt
        else:
            assert f'<tool name="dynamic">{current}</tool>' in prompt


def test_system_prompt_is_sectioned(env, tmp_path):
    """`p.system_prompt()` / `p.system_sections()`：分节 + 每份文件带 path。"""
    cfg, _, tools, _ = env
    ws = tmp_path / "ws"
    ws.mkdir(parents=True, exist_ok=True)
    (ws / "AGENTS.md").write_text("项目约定")

    p = pie.Pie(config=cfg).at(str(ws)).tools(tools)
    names = [s["name"] for s in p.system_sections()]
    assert names == ["preamble", "capabilities", "project_context", "runtime"], names
    text = p.system_prompt()
    assert text.startswith("你是 pie")
    assert f'<project_instructions path="{ws}/AGENTS.md">' in text, text
    assert "<runtime>" in text and text.rstrip().endswith("</runtime>"), text


def test_memory_switch_drops_the_section(env, tmp_path):
    """`Config.memory = False` / `Pie.memory(False)`：记忆那一节整跳，`AGENTS.md` 照旧。"""
    cfg, _, tools, _ = env
    assert cfg.memory is False, "默认关着"

    # 配置字段：与其它字段同一套（只改内存、不写盘）
    cfg.memory = True
    assert cfg.to_dict()["memory"] is True
    cfg.memory = False

    def workspace(name: str) -> Path:
        ws = tmp_path / name
        ws.mkdir(parents=True, exist_ok=True)
        (ws / "AGENTS.md").write_text("项目约定")
        (ws / "MEMORY.md").write_text("项目记忆")
        return ws

    # 不调 .memory(True) 就默认没有
    off = pie.Pie(config=cfg).at(str(workspace("ws-off"))).tools(tools)
    names = [s["name"] for s in off.system_sections()]
    assert "memory" not in names, names
    text = off.system_prompt()
    assert "项目记忆" not in text and "memory_file" not in text, text
    assert "项目约定" in text, "AGENTS.md 不受影响：" + text

    # `.memory(True)` 就有（同样要在 `.at(..)` 之前）
    on = pie.Pie(config=cfg).memory(True).at(str(workspace("ws-on"))).tools(tools)
    assert "memory" in [s["name"] for s in on.system_sections()]
    assert "项目记忆" in on.system_prompt()


def test_fork_named_and_recv(env, tmp_path):
    """`fork(name=…)` + `await recv(..)`：成员自己等活，拿到后当作这一轮的提问。"""
    import asyncio

    cfg, _, tools, server = env
    server.answer = "收到"
    lead = pie.Pie(config=cfg).at(str(tmp_path / "ws")).tools(tools)
    writer = lead.fork(name="writer")
    writer_dir = writer.session_dir()
    assert writer_dir is not None
    assert writer_dir.rstrip("/").split("/")[-1] == "writer"

    # 名字是身份：重名明确报错（不悄悄覆盖）
    with pytest.raises(pie.PieError, match="已经有会话"):
        lead.fork(name="writer")

    async def flow():
        for timeout in (float("inf"), float("nan"), 1e100):
            with pytest.raises(ValueError, match="timeout"):
                await writer.recv(timeout=timeout)
        assert await writer.recv(timeout=0.1) is None   # 空收件箱 → 超时
        await lead.send("writer", "写开头")
        got = await writer.recv(timeout=2.0)
        assert got is not None and got["messages"][0]["content"] == "写开头"
        assert got["from"]["session"] == lead.session_id(), got["from"]
        assert await writer.recv(timeout=0.1) is None   # 取走了
        return await writer.chat("写开头")

    assert asyncio.run(flow())["text"]


def test_pie_subscription_close_unsubscribes(env, tmp_path):
    cfg, _, _, _ = env
    p = pie.Pie(config=cfg)
    seen = []
    with pytest.raises(pie.PieError, match="没有会话"):
        p.on("*", lambda e, _: seen.append(e))
    p = p.at(tmp_path / "sub")
    sub = p.on("message/completed", lambda e, _: seen.append(e))
    p.inject("test", "first", True)
    assert seen
    sub.close()
    sub.close()
    assert sub.closed
    seen.clear()
    p.inject("test", "second", True)
    assert not seen


def test_chat_then_accepts_an_async_callback(env, tmp_path):
    """`Chat.then` 的回调可以是 `async def`：协程会被 await 完再取返回值（goal/round-driver 的写法）。

    这里用一个**真异步**的策略：跑 `asyncio.sleep(0)` + 调用一次无状态 `p.llm`，再决定继续还是收工。
    """
    import asyncio

    cfg, _, tools, server = env
    server.answer = "ok"
    p = pie.Pie(config=cfg).at(str(tmp_path / "main")).tools(tools)
    seen: list[tuple[int, int, int]] = []

    async def user_agent(index: int, stage_index: int, answer: str, messages):
        await asyncio.sleep(0)                       # 真的是异步
        seen.append((index, stage_index, len(messages)))
        if index >= 1:                               # 第 2 轮就收工
            return None
        with pytest.raises(pie.PieError, match="还没结束"):
            p.inject("nested", "不能重入写同一个会话")
        aside = await p.llm("打个招呼")               # 策略里可以再调模型
        assert aside.content == "ok"
        return "继续"

    async def run():
        return await p.chat("开始").then(user_agent).max_turns(4)

    out = asyncio.run(run())
    assert out["texts"] == ["ok", "ok"]
    # index 与 `on_turn` 同口径（刚跑完那一轮，0 起）；`messages` 是**上一轮**的增量
    assert [x[:2] for x in seen] == [(0, 0), (1, 1)], seen
    assert all(x[2] > 0 for x in seen), f"每轮都能看到上一轮新增的消息：{seen}" 


def test_chat_then_async_callback_exception_ends_the_chain(env, tmp_path, capsys):
    """策略抛异常 → 打 traceback + 这一段结束（不静默、也不炸掉已经跑过的历史）。"""
    import asyncio

    cfg, _, tools, _ = env
    p = pie.Pie(config=cfg).at(str(tmp_path / "main")).tools(tools)

    async def boom(index, stage_index, answer, messages):
        raise RuntimeError("策略自己坏了")

    async def run():
        return await p.chat("开始").then(boom).max_turns(3)

    out = asyncio.run(run())
    assert len(out["texts"]) == 1, "第一轮跑完，策略抛异常后链就结束"
    assert "策略自己坏了" in capsys.readouterr().err


def test_chat_tools_accepts_a_registry(env):
    """`Chat.tools(..)` 也收 `pie.Registry`（和 `Pie.tools` 同口径）。"""
    cfg, _, tools, server = env
    server.answer = "ok"
    p = pie.Pie(config=cfg)
    chat = p.chat("x").tools(tools)
    assert isinstance(chat, pie.Chat)


async def _say(p, text: str) -> None:
    """跑一句（`Chat` 惰性：必须在事件循环里 await）。"""
    await p.chat(text).max_steps(2)


def test_sdk_never_draws_on_the_callers_terminal(env, tmp_path: Path, capfd) -> None:
    """**库不画，SDK 什么都不写**：`Chat` 没有进度行，进度/重试帧也没有 sink。

    2026-12-11：`pie.suspend_progress()` 一起删了 —— 它就是为了关掉那行收尾而产生的；
    现在 Python 侧什么都不画，要进度条就 `rich` 自己画。
    抓的是 **fd 2**（Rust 的 `eprintln!` 写 fd，`capsys` 抓不到 → 必须 `capfd`）。
    """
    cfg, *_rest = env
    p = pie.Pie(config=cfg).at(str(tmp_path / "ws"))
    asyncio.run(_say(p, "第一句"))
    assert capfd.readouterr().err == "", "SDK 不该往 stderr 写东西"
    assert not hasattr(pie, "Suspend") and not hasattr(pie, "suspend_progress")


def test_fanout_is_the_callers_job(env, tmp_path: Path) -> None:
    """**扇出不在库里**（2026-12-11 删了 `Batch` / `Sample` / `Stats` / `ProgressBar` / 去重器）：
    每条样本自己 `p.fork(name=…)` 拿句柄，并发/续跑/进度由 `asyncio` / `tokio` 那边写。

    这个用例同时是“别把批处理加回来”的保险丝。
    """
    cfg, _, _, server = env
    server.answer = "ok"
    for name in ("Batch", "Sample", "Stats", "ProgressBar", "ProgressState", "ExactDeduper"):
        assert not hasattr(pie, name), f"`pie.{name}` 已删（扇出归调用方）"
    assert not hasattr(pie.Pie, "batch") and not hasattr(pie.Pie, "spawn")

    p = pie.Pie(config=cfg).at(str(tmp_path / "fanout"))
    children = [p.fork(mode="none", name=f"case-{i}") for i in range(3)]

    async def one(child, prompt: str) -> str:
        got = await child.chat(prompt).max_steps(2)
        return got["text"]

    async def run() -> list[str]:
        # 限并发：asyncio 的 `Semaphore`（以前是 `Batch.concurrency(n)`）
        sem = asyncio.Semaphore(2)

        async def limited(child, prompt: str) -> str:
            async with sem:
                return await one(child, prompt)

        return await asyncio.gather(*(limited(c, f"问 {i}") for i, c in enumerate(children)))

    assert asyncio.run(run()) == ["ok", "ok", "ok"]
    # `fork(name=)` 的身份就是目录名：`<父>/children/<name>/`
    dirs = []
    for c in children:
        d = c.session_dir()
        assert d is not None
        dirs.append(Path(d))
    assert [d.name for d in dirs] == ["case-0", "case-1", "case-2"], dirs
    assert all(d.parent.name == "children" for d in dirs), dirs


def test_ordered_event_edits(env):
    cfg, llm, tools, server = env
    session = pie.Session.ephemeral(cfg, llm, tools)
    facts = []
    subscriptions = [
        session.on("input/submitted", lambda e, ctx: e.data.update(input="changed")),
        session.on("tool/requested", lambda e, ctx: e.data.update(arguments={"command": "echo replaced"})),
        session.on("tool/completed", lambda e, ctx: e.data.update(text="edited output", status="bad")),
        session.on("tool/*", lambda e, ctx: facts.append(e)),
    ]
    public = []
    session.turn("original", on_event=public.append)
    assert all(ev.kind != "input/submitted" for ev in public)
    assert all("messages" not in ev for ev in public if ev.kind == "step/started")
    requested, started, completed = [
        ev for ev in public if ev.kind in ("tool/requested", "tool/started", "tool/completed")
    ]
    assert requested["arguments"] == '{"command": "echo hi"}'
    assert started["arguments"]["command"] == "echo replaced"
    assert completed["text"] == "edited output" and completed["status"] == "success"
    assert server.requests[0]["messages"][-1]["content"] == "changed"
    assert facts[0]["type"] == "tool/requested"
    assert facts[1]["type"] == "tool/started"
    assert facts[1]["arguments"]["command"] == "echo replaced"
    assert facts[-1]["type"] == "tool/completed"
    assert facts[-1]["text"] == "edited output"
    assert "edited output" in server.requests[1]["messages"][-1]["content"]
    assert facts[-1]["status"] != "bad"
    for sub in subscriptions:
        sub.close()
    with pytest.raises(ValueError):
        session.on("unknown/*", lambda e, _: facts.append(e))


def test_step_messages_are_request_local(env, tmp_path):
    cfg, llm, tools, server = env
    path = tmp_path / "step"
    session = pie.Session.new(cfg, llm, tools, dir=path)
    models = []

    def observe(ev, ctx):
        if ev["step"] >= 2:
            server.answer = "done"
        models.append(ctx.session.model)
        ev["messages"].append({"role": "user", "content": [
            {"type": "text", "text": f"frame {ev['step']}"},
            {"type": "image_url", "image_url": {"url": f"data:image/png;base64,AAA{ev['step']}"}},
        ]})

    sub = session.on("step/started", observe)
    session.turn("test")
    assert models == ["test-model", "test-model"]
    for index, req in enumerate(server.requests, 1):
        parts = req["messages"][-1]["content"]
        assert parts[0]["text"] == f"frame {index}"
        assert parts[1]["image_url"]["url"].endswith(f"AAA{index}")
        assert str(req["messages"]).count("data:image/png") == 1
        assert str(req["messages"]).count("frame ") == 1
    assert "frame " not in str(session.messages)
    session.save()
    log = (path / "session.jsonl").read_text()
    assert "frame " not in log and "data:image/png" not in log
    restored = pie.Session.load(str(path), cfg, llm, tools)
    assert "frame " not in str(restored.messages)
    sub.close()

def test_step_can_replace_the_entire_request_without_replacing_history(env):
    cfg, llm, tools, server = env
    session = pie.Session.ephemeral(cfg, llm, tools)

    def replace(ev, ctx):
        step = ev["step"]
        assert ev["messages"] == [] and not ev["replace_history"]
        ev["replace_history"] = True
        ev["messages"] = [
            {"role": "system", "content": "temporary policy"},
            {"role": "user", "content": f"screen {step}"},
        ]
        if step == 2:
            server.answer = "done"

    sub = session.on("step/started", replace)
    public = []
    assert session.turn("original task", on_event=public.append) == "done"
    assert len(server.requests) == 2
    for step, req in enumerate(server.requests, 1):
        assert [m["content"] for m in req["messages"]] == ["temporary policy", f"screen {step}"]
    assert [m["role"] for m in session.messages] == ["system", "user", "assistant", "tool", "assistant"]
    assert session.messages[1]["content"] == "original task"
    assert "temporary policy" not in str(session.messages)
    assert all("messages" not in ev and "replace_history" not in ev for ev in public)
    sub.close()


def test_python_tool_can_share_context_with_event_handlers(env):
    cfg, llm, tools, server = env
    server.tool_name = "probe"
    seen = []

    @pie.op(tool=True)
    def probe(ctx: pie.Ctx, command: str) -> str:
        """Check the current model."""
        ctx.state["invoked"] = True
        seen.append((ctx.session.model, ctx.submit("model/set", model="next").state))
        return command

    tools.register(probe)
    session = pie.Session.ephemeral(cfg, llm, tools)
    sub = session.on("model/changed", lambda ev, ctx: seen.append(
        (ev["current"], ctx.session.model, dict(ctx.state))
    ))
    session.turn("test")
    assert seen == [("test-model", "queued"), ("next", "next", {})]
    assert server.requests[1]["model"] == "next"
    assert "ctx" not in probe.parameters["properties"]
    sub.close()

def test_named_registry_exports_events_and_nested_calls(env):
    cfg, llm, tools, server = env
    memory = pie.Registry(name="memory")
    seen = []

    @memory.op(tool=True, command=True, mcp=True)
    async def search(ctx: pie.Ctx, query: str, limit: int = 10):
        """Search memories."""
        with pytest.raises(ValueError):
            ctx.emit("turn/completed", {})
        assert ctx.owner == "memory" and not ctx.is_cancelled()
        assert ctx.call.depth > 0
        ctx.state.update(query=query, temp=None)
        assert ctx.state["temp"] is None
        del ctx.state["temp"]
        with pytest.raises(KeyError):
            del ctx.state["temp"]
        assert dict(ctx.state) == {"query": query}
        ctx.emit("memory/updated", {"limit": limit})
        return [query, limit]

    @memory.op(tool=True)
    async def lookup(ctx: pie.Ctx, command: str):
        result = await ctx.submit("memory/search", query=command)
        queued = ctx.submit("model/set", model="next")
        with pytest.raises(pie.OpError, match="排队"):
            await queued
        return {"result": result}

    @memory.on("memory/updated")
    async def changed(ev, ctx):
        await asyncio.sleep(0)
        assert "query" in ctx.state and ctx.owner == "memory"
        seen.append(ev["limit"])

    @memory.on("input/submitted")
    async def rewrite(ev, ctx):
        await asyncio.sleep(0)
        ev["input"] = "new prompt"

    @pie.op(tool=True, command="/stats")
    async def stats():
        return 3

    memory.register(stats, tool=False)
    tools.merge(memory)
    assert memory.names() == ["memory_search", "memory_lookup"]
    assert memory.exports("command") == {"/memory search": "memory/search", "/stats": "memory/stats"}
    assert memory.exports("mcp") == {"memory__search": "memory/search"}
    session = pie.Session.ephemeral(cfg, llm, tools)
    assert session.apply("memory/stats") == 3
    server.tool_name = "memory_lookup"
    server.tool_arguments = '{"command":"pie"}'
    session.turn("old prompt")
    assert server.requests[0]["messages"][-1]["content"] == "new prompt"
    assert server.requests[1]["model"] == "next"
    assert "pie" in server.requests[1]["messages"][-1]["content"]
    assert seen == [10]


def test_registry_isolation_and_alias_rollback():
    @pie.op(mcp=True)
    async def query(text: str):
        return text

    a, b = pie.Registry("left"), pie.Registry("right")
    a.register(query, tool="shared")
    b.register(query, tool="shared")
    with pytest.raises(ValueError, match="left/query.*right/query"):
        a.merge(b)
    assert a.exports("mcp") == {"left__query": "left/query"}
    with pytest.raises(ValueError, match="未知出口"):
        a.register(query, name="x", unknown=True)
    assert a.names() == ["shared"]


def test_command_conflict_keeps_the_previous_registry(tmp_path, monkeypatch):
    monkeypatch.setenv("PIE_HOME", str(tmp_path))
    config = tmp_path / "config.toml"
    config.write_text('[expose]\ncommands = ["memory/search as help"]\n')
    cfg = pie.Config.load(str(config))
    memory = pie.Registry("memory")

    @memory.op(command=True)
    async def search(query: str):
        return query

    original = pie.Registry("original")

    @original.op
    async def check():
        return True

    session = pie.Session.ephemeral(cfg, pie.LlmClient(cfg), original)
    for host in (session, pie.Pie(cfg)):
        with pytest.raises(pie.PieError, match="help.*memory/search"):
            host.tools(memory)
    assert session.apply("original/check") is True


@pytest.mark.parametrize("spec", [
    "bash,git", "bash,git,read as doc", "core,git,memory/*", "git,bash as shell",
])
def test_aliases_preserve_shell_policy(env, spec):
    cfg, llm, _, _ = env
    session = pie.Session.ephemeral(cfg, llm, pie.Registry.from_spec(spec))
    with pytest.raises(pie.OpError, match="收到: echo"):
        session.apply("bash", command="echo pie-probe", _allow_cmds=["echo"])
    with pytest.raises(ValueError):
        pie.Registry.from_spec("bash,git,read as bash")


@pytest.mark.parametrize("asynchronous", [False, True])
def test_listener_receipts_do_not_block_the_runtime(env, asynchronous):
    cfg, llm, _, server = env
    server.answer = "ok"
    reg = pie.Registry("memory")
    pending, changed = [], []

    @reg.op
    async def search():
        return 42

    def hook(ev, ctx):
        queued = ctx.submit("model/set", model="next")
        assert queued.state == "queued"
        with pytest.raises(pie.OpError, match="已排队"):
            queued.result()
        receipt = ctx.submit("memory/search")
        assert receipt.state == "pending"
        with pytest.raises(RuntimeError, match="await receipt"):
            receipt.result()
        pending.append(receipt)

    async def async_hook(ev, ctx):
        hook(ev, ctx)
        assert await pending.pop() == 42

    reg.on("input/submitted")(async_hook if asynchronous else hook)
    session = pie.Session.ephemeral(cfg, llm, reg)
    sub = session.on("model/changed", lambda ev, ctx: changed.append(ev["current"]))

    async def run():
        await asyncio.wait_for(session.aturn("hello"), 5)
        if not asynchronous:
            assert await pending.pop() == 42

    asyncio.run(run())
    assert changed == ["next"]
    sub.close()


@pytest.mark.parametrize("asynchronous", [False, True])
def test_sync_entry_notifies_and_closes(env, asynchronous):
    import queue
    cfg, llm, _, _ = env
    reg = pie.Registry("memory")
    events = queue.Queue()

    def hook(ev, ctx):
        receipt = ctx.submit("turn/cancel")
        assert receipt.state == "applied"
        assert receipt.result() is None
        events.put(ev["current"])

    async def async_hook(ev, ctx):
        assert await ctx.submit("turn/cancel") is None
        hook(ev, ctx)

    reg.on("model/changed")(async_hook if asynchronous else hook)

    @reg.on("session/saved")
    async def saved(ev, ctx):
        events.put("saved")

    @reg.on("session/closed")
    async def closed(ev, ctx):
        events.put("closed")

    session = pie.Session.ephemeral(cfg, llm, reg)
    session.model("first")
    assert events.get(timeout=3) == "first"
    session.apply("model/set", model="second")
    session.model("third")
    session.save()
    assert [events.get(timeout=3) for _ in range(3)] == ["second", "third", "saved"]
    del session
    assert events.get(timeout=3) == "closed"


def test_nested_operations_inherit_the_callers_loop(env):
    from contextvars import ContextVar
    cfg, llm, _, server = env
    server.answer = "ok"
    token = ContextVar("token")
    reg = pie.Registry("memory")
    futures = {}
    loops = {}

    @reg.op
    async def search(query: str):
        assert token.get() == query
        assert asyncio.get_running_loop() is loops[query]
        loops[query].call_soon(futures[query].set_result, query)
        return await futures[query]

    @reg.on("input/submitted")
    async def hook(ev, ctx):
        query = ev["input"]
        loop = asyncio.get_running_loop()
        loops[query] = loop
        if query == "sync":
            futures[query] = loop.create_future()
        token.set(query)
        assert await ctx.submit("memory/search", query=query) == query

    async def run(query):
        session = pie.Session.ephemeral(cfg, llm, reg)
        loop = asyncio.get_running_loop()
        futures[query] = loop.create_future()
        await asyncio.wait_for(session.aturn(query), 5)
        assert loops[query] is loop

    async def concurrent():
        await asyncio.gather(*(asyncio.to_thread(asyncio.run, run(q)) for q in ["a", "b"]))

    asyncio.run(concurrent())
    assert loops["a"] is not loops["b"]
    pie.Session.ephemeral(cfg, llm, reg).turn("sync")
    assert futures["sync"].result() == "sync"


def test_nested_operation_stops_with_the_turn(env):
    cfg, llm, _, server = env
    server.answer = "ok"
    reg = pie.Registry("memory")

    async def run():
        entered, stopped = asyncio.Event(), asyncio.Event()

        @reg.op
        async def wait():
            entered.set()
            try:
                await asyncio.Event().wait()
            finally:
                stopped.set()

        @reg.on("input/submitted")
        async def hook(ev, ctx):
            with pytest.raises(pie.OpError) as exc:
                await ctx.submit("memory/wait")
            assert exc.value.status == exc.value.output.status == "cancelled"

        session = pie.Session.ephemeral(cfg, llm, reg)
        task = asyncio.create_task(session.aturn("wait"))
        await asyncio.wait_for(entered.wait(), 3)
        session.stop()
        await asyncio.wait_for(stopped.wait(), 3)
        await asyncio.wait_for(task, 3)

    asyncio.run(run())


@pytest.mark.parametrize("mode", ["session", "pie", "result", "await"])
def test_operation_output(env, tmp_path, mode):
    cfg, llm, tools, _ = env
    memory = pie.Registry("memory")
    contexts = []

    @memory.op
    def capture(ctx: pie.Ctx):
        contexts.append(ctx)

    @memory.op
    def data(value):
        return value

    tools.merge(memory)
    session = pie.Session.ephemeral(cfg, llm, tools)
    session.apply("memory/capture")
    ctx = contexts.pop()
    p = pie.Pie(config=cfg).tools(tools)

    def call(method, **params):
        if mode == "session":
            return session.apply(method, **params)
        if mode == "result":
            return ctx.submit(method, **params).result()

        async def run():
            if mode == "pie":
                return await p.apply(method, **params)
            return await ctx.submit(method, **params)

        return asyncio.run(run())

    for value in [3, [1, 2], {"answer": 42}]:
        assert call("memory/data", value=value) == value
    with pytest.raises(pie.OpError) as exc:
        call("memory/missing")
    assert exc.value.status is exc.value.output is None
    assert call("bash", command="exit 0") == ""
    for cmd, body in [("exit 7", ""), ("echo partial; exit 7", "partial")]:
        with pytest.raises(pie.OpError) as exc:
            call("bash", command=cmd)
        assert exc.value.status == exc.value.output.status == "failed"
        assert exc.value.output.content.strip() == body

    out = call("bash", command="echo one; echo two", _max_lines=1)
    assert isinstance(out, pie.Output) and out.status == "success"
    assert "two" in out.spill.read_text()
    image = tmp_path / "test.png"
    image.write_bytes(b"\x89PNG\r\n\x1a\n")
    out = call("read", path=str(image))
    assert dict(out.headers)["mime"] == "image/png"
    assert out.attachments[0]["path"] == str(image)
    assert out.previews == []
    document = tmp_path / "test.pdf"
    document.write_bytes(b"%PDF-1.4")
    out = call("read", path=str(document), _files_api=False)
    assert out.previews[0]["mime"] == "application/pdf"
    assert out.attachments == []

    slow = "Start-Sleep -Seconds 5" if os.name == "nt" else "sleep 5"
    with pytest.raises(pie.OpError) as exc:
        call("bash", command=slow, timeout_seconds=1)
    assert exc.value.status == "timeout"
    assert exc.value.output.timeout_secs == 1
    call("turn/cancel")
    with pytest.raises(pie.OpError) as exc:
        call("bash", command=slow)
    assert exc.value.status == "cancelled"


def test_python_extension_factory(env, tmp_path):
    config, *_ = env
    directory = tmp_path / "pie" / "extensions"
    directory.mkdir(parents=True, exist_ok=True)
    (directory / "_helper.py").write_text("raise AssertionError()")
    path = directory / "sample.py"
    path.write_text("""
import pie
def extension():
    registry = pie.Registry("sample")
    @registry.op(tool=True, mcp=True)
    async def echo(ctx: pie.Ctx, S: str):
        return [ctx.owner, S]
    return registry
""")
    assert pie.Registry.load(path).exports("mcp") == {"sample__echo": "sample/echo"}
    assert pie.Registry.from_spec("sample/*", config).names() == ["sample_echo"]
    assert "sample_echo" not in pie.Registry.builtins(config).names()

    async def check():
        p = pie.Pie(config)
        assert await p.apply("sample/echo", S="ok") == ["sample", "ok"]

    asyncio.run(check())
    bad = directory / "broken.py"
    bad.write_text("def extension(): return None")
    with pytest.raises(ValueError, match="broken.py.*named"):
        pie.Pie(config)


def test_local_mcp_transport(env, tmp_path):
    config, _, _, model = env
    directory = tmp_path / "pie" / "extensions"
    directory.mkdir(parents=True, exist_ok=True)
    (directory / "local.py").write_text("""
import pie

def extension():
    registry = pie.Registry("local")
    @registry.op(mcp=True)
    async def count(ctx: pie.Ctx, step: int):
        ctx.state["n"] = ctx.state.get("n", 0) + step
        return {"n": ctx.state["n"]}
    return registry
""")
    config.update({"expose": {"tools": [], "mcp": ["local"]},
                   "tools": {"defaults": {"local__count": {"step": 2}}},
                   "mcp": {"spec": []}})

    async def check():
        p = pie.Pie(config)
        assert await p.apply("mcp/local/count") == {"n": 2}
        assert await p.apply("mcp/local/count", step=3) == {"n": 5}
        assert await p.ephemeral().apply("mcp/local/count") == {"n": 2}
        model.tool_name = "local__count"
        model.tool_arguments = "{}"
        assert await p.run("count") == "搞定了"
        assert [t["function"]["name"] for t in model.requests[0]["tools"]] == ["local__count"]
        assert '"n":7' in model.requests[1]["messages"][-1]["content"]
        assert await pie.arun("count", config=config) == "搞定了"
        assert '"n":2' in model.requests[-1]["messages"][-1]["content"]

    asyncio.run(check())
