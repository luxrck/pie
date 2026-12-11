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
  - **事件是 dict**：键名见 ``docs/python-bindings.md``
    （``content_delta`` / ``reasoning_delta`` / ``tool_call`` / ``tool_result`` / ``message`` /
    ``answer`` + 会话生命周期的 ``turn_start`` / ``turn_done`` / ``compacted`` / ``cleared`` /
    ``model_changed`` / ``cwd_changed`` / ``start`` / ``close``）。
    ⚠ ``tool_result.text`` **不截断**——
    要少显示自己截；同理，一批多个 tool_call 时事件顺序是「先全部 tool_call、再按完成顺序
    tool_result」（``parallel_tools`` 只在并发度上有区别）。
  - **消息是 dict**：``session.messages`` 返回 dict 列表，字段名与 JSONL 文件一致
    （含压缩元数据），与 CLI 写下的会话可互读。
  - **一个 Session 同一时刻只跑一个回合**：回合进行中再调 ``aturn`` / 读属性会抛
    ``RuntimeError("session 正忙")``；**事件回调里不要碰同一个 Session**。
  - **订阅事件有两种**：``turn(on_event=cb)`` 只管这一次回合（收全部）；``session.on(kind, cb)``
    **跨回合**、且**按事件名订**（``kind`` 就是 dict 里的 ``type``，``"*"`` = 全部）——
    Rust 侧**不会为没订的事件建 dict**，所以只要某一两类时就分开订（尤其两个增量）。
    回调可以**否决**：返回 ``None``（默认）= 通过，返回一个字符串 = 否决（理由），**只对
    ``tool_call`` 有含义** —— 那次调用不执行，模型收到 ``[策略拒绝] <理由>``。
    返回的 ``Subscription`` 要留着 —— 丢掉或 ``.close()`` 就退订），于是 ``set_model()`` /
    ``clear_window()`` 这些回合之外的动作也收得到。两种的回调都跑在**发事件那条线程**上
    （回合期间是 Rust 侧的 worker），所以**别阻塞、别碰同一个 Session**。
"""

from typing import TYPE_CHECKING

from ._pie_rs import (
    Cancel,
    Config,
    ConfigError,
    LlmClient,
    LlmError,
    PieError,
    Session,
    Subscription,
    ToolError,
    Registry,
    allm,
    arun,
    Suspend,
    list_sessions,
    llm,
    session_dir,
    run,
    suspend_progress,
    version,
)

from ._batch import Batch, Stats
from ._pie_rs import ProgressBar, ProgressState
from ._pie_rs import (
    Chat,
    Completion,
    ExactDeduper,
    Judgement,
    Ledger,
    LlmOptions,
    MinhashDeduper,
    Pie,
    Sample,
    SimhashDeduper,
)
from ._tool import SessionProxy, Tool, tool

__all__ = [
    "Cancel",
    "Config",
    "ConfigError",
    "LlmClient",
    "LlmOptions",
    "LlmError",
    "PieError",
    "Session",
    "Subscription",
    "ToolError",
    "Registry",
    "Tool",
    "Sample",
    "Chat",
    "Completion",
    "Batch",
    "ExactDeduper",
    "Judgement",
    "Ledger",
    "MinhashDeduper",
    "Pie",
    "ProgressBar",
    "ProgressState",
    "SimhashDeduper",
    "Stats",
    "Suspend",
    "allm",
    "arun",
    "list_sessions",
    "session_dir",
    "llm",
    "suspend_progress",
    "run",
    "tool",
    "version",
]

# 类型专用的名字（只在 `.pyi` 里存在，运行时没有）——放进 `__all__` 会让 `import *` 炸，
# 所以只给类型检查器看：`if TYPE_CHECKING` 块里头导进来即可。
if TYPE_CHECKING:
    # ⚠ 必须写成 `X as X`（显式再导出）：`--strict` 下 mypy 不认隐式再导出，
    # 写成普通 import 的话 `pie.TurnEvent` 在外面就「未定义」。
    from ._pie_rs import AnswerEvent as AnswerEvent
    from ._pie_rs import Balance as Balance
    from ._pie_rs import BalanceInfo as BalanceInfo
    from ._pie_rs import CompactStats as CompactStats
    from ._pie_rs import ContentDelta as ContentDelta
    from ._pie_rs import Message as Message
    from ._pie_rs import ReasoningDelta as ReasoningDelta
    from ._pie_rs import SessionRow as SessionRow
    from ._pie_rs import ToolCallEvent as ToolCallEvent
    from ._pie_rs import ToolResultEvent as ToolResultEvent
    from ._pie_rs import TurnEvent as TurnEvent
    from ._pie_rs import Usage as Usage

__version__ = version()
