"""pie —— pie（Rust 版 agent harness）的 Python 绑定。

核心层（config / llm / tools / session / context）的原生扩展；与 CLI 共用同一份 ``~/.pie/``
（配置文件、会话 JSONL、压缩记录、图片副本）。

最小用法：

.. code-block:: python

    import pie

    cfg = pie.Config.load()                 # ~/.pie/config.toml
    cfg.model = "deepseek-flash"
    llm = pie.LlmClient(cfg)
    tools = pie.Registry.builtins(cfg)
    session = pie.Session.ephemeral(cfg, llm, tools)   # 不落盘

    answer = session.turn("看看当前目录", on_event=lambda ev: print(ev["type"]))
    print(answer)

一次性用法（无会话、不落盘）：``print(pie.run("总结这个仓库"))``；
异步版是 ``await pie.arun(...)`` / ``await session.aturn(...)``。

工具里想随手问一次模型：``pie.llm("…", config=cfg)`` —— 就是 ``pie.LlmClient.complete`` 那条路
（同步、有重试、期间释放 GIL）的最短写法；异步版是 ``await pie.allm(...)``（跑在进程级 runtime 上，不占线程）。
要 ``usage`` / ``tool_calls`` 等原始字段用 ``pie.LlmClient.complete``，要工具循环 / 流式用 ``pie.Session``。

约定（详见仓内 ``docs/python-bindings.md``）：
  - **同步 / 异步两套名字**：``turn`` / ``run`` 阻塞到回合结束（期间**释放 GIL**，别的 Python
    线程照常跑）；``aturn`` / ``arun`` 返回可 await 的对象（真异步：回合跑在进程级 runtime 上，
    不绕线程）。
    ⚠ 语义在 2026-10-04 调过：``aturn`` 过去是**同步**的那个 —— 旧代码 ``session.aturn("…")``
    现在会拿到一个没被 await 的 coroutine（同步版改名成了 ``turn``；旧的 ``aturn_async`` 已删）。
  - ``pie.event_names()`` 列出跨回合事件路径。支持精确路径、``tool/*`` 和 ``*``。
  - **消息是 dict**：``session.messages`` 返回 dict 列表，字段名与 JSONL 文件一致
    （含压缩元数据），与 CLI 写下的会话可互读。
  - **一个 Session 同一时刻只跑一个回合**：回合进行中再调 ``aturn`` / 读属性会抛
    ``RuntimeError("session 正忙")``；**事件回调里不要碰同一个 Session**。
  - ``session.on(kind, cb)`` 订阅跨回合事件，回调签名为 ``cb(event, ctx)``。
    通过 ``event.data`` 修改允许的字段，通过 ``ctx.submit(method, **params)`` 提交操作。
    保留返回的 ``Subscription``，丢弃凭据或调用 ``close()`` 即可退订。
    回调中不要重入当前会话。``turn(on_event=cb)`` 继续提供单轮只读输出帧。
"""

from typing import TYPE_CHECKING

from . import _pie_rs

from ._pie_rs import (
    Cancel,
    Config,
    ConfigError,
    Event,
    Ctx,
    LlmClient,
    LlmError,
    PieError,
    Session,
    Subscription,
    OpError,
    Output,
    Registry,
    Receipt,
    event_names,
    list_sessions,
    llm,
    session_dir,
    run,
    version,
)

from ._pie_rs import (
    Completion,
    Judgement,
    Ledger,
    LlmOptions,
    Pie,
)
from . import cu
from ._tool import SessionProxy, Tool, op, tool

__all__ = [
    "Cancel",
    "Config",
    "ConfigError",
    "Event",
    "Ctx",
    "LlmClient",
    "LlmOptions",
    "LlmError",
    "PieError",
    "Session",
    "Subscription",
    "OpError",
    "Output",
    "Registry",
    "Receipt",
    "Tool",
    "Completion",
    "Judgement",
    "Ledger",
    "Pie",
    "event_names",
    "list_sessions",
    "session_dir",
    "llm",
    "run",
    "cu",
    "op",
    "tool",
    "version",
]

# 禁用 asyncio 的精简构建只导出同步接口。
if TYPE_CHECKING or hasattr(_pie_rs, "arun"):
    from ._pie_rs import Chat, allm, arun

    __all__ += ["Chat", "allm", "arun"]

# 类型专用的名字（只在 `.pyi` 里存在，运行时没有）——放进 `__all__` 会让 `import *` 炸，
# 所以只给类型检查器看：`if TYPE_CHECKING` 块里头导进来即可。
if TYPE_CHECKING:
    # ⚠ 必须写成 `X as X`（显式再导出）：`--strict` 下 mypy 不认隐式再导出，
    # 写成普通 import 的话 `pie.TurnCompleted` 在外面就「未定义」。
    from ._pie_rs import MessageCompleted as MessageCompleted
    from ._pie_rs import Balance as Balance
    from ._pie_rs import BalanceInfo as BalanceInfo
    from ._pie_rs import MessageDelta as MessageDelta
    from ._pie_rs import Message as Message
    from ._pie_rs import ReasoningDelta as ReasoningDelta
    from ._pie_rs import SessionRow as SessionRow
    from ._pie_rs import ToolRequested as ToolRequested
    from ._pie_rs import ToolStarted as ToolStarted
    from ._pie_rs import ToolCompleted as ToolCompleted
    from ._pie_rs import TurnCompleted as TurnCompleted
    from ._pie_rs import Usage as Usage

__version__ = version()
