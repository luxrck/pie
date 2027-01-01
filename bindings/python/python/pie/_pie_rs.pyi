"""`pie._pie_rs`（PyO3 扩展）的类型存根。

手写、与 Rust 侧一一对应；dict 的形状按事件 dict 的口径写成
`TypedDict`。改了 Rust 的公开面记得同步这里（`pytest` 里有一条对拍键名的用例）。
"""

from __future__ import annotations

from collections.abc import (
    AsyncIterator,
    Awaitable,
    Callable,
    Coroutine,
    Generator,
    Iterator,
    Mapping,
    Sequence,
)

from ._tool import Tool, _Handler, SessionView, CallInfo
from collections.abc import MutableMapping
from pathlib import Path
from typing import Any, Literal, TypedDict

__all__ = [
    "Cancel",
    "Config",
    "ConfigError",
    "Event",
    "LlmClient",
    "LlmError",
    "PieError",
    "Session",
    "OpError",
    "Output",
    "Receipt",
    "Registry",
    "Chat",
    "Completion",
    "Ledger",
    "Llm",
    "Pie",
    "arun",
    "event_names",
    "Ctx",
    "list_sessions",
    "session_dir",
    "run",
    "version",
]

# ---------------------------------------------------------------- 事件 / 数据形状

class Event:
    """扩展通过 on 改写允许的字段。turn(on_event=...) 和 events() 只读。

    三个面的语义一致（改的都是宿主那份），形状按语言最顺手的来：Rust 是 `&mut Event`、
    wasm 是 `current_event::set_data(json)`、**Python 就是改这个 dict**。

    ⚠ **一次性**：回调返回后宿主取走改动，之后再改它不再生效。
    可写输入、工具请求、工具结果正文和本步临时消息。规则见 docs/events.md。
    """

    @property
    def kind(self) -> str:
        """事件名（= dict 里的 `type`；清单见 `pie.event_names()`）。"""

    @property
    def data(self) -> dict[str, Any]:
        """事件的 **dict 本体**。在扩展回调中按白名单应用改动，等同 `ev["x"] = …`。"""

    def set_data(self, data: Mapping[str, Any] | str) -> None:
        """整体改写（dict 或 JSON 文本）。白名单见类文档。"""

    def __getitem__(self, key: str) -> Any:
        """读糖：`ev["arguments"]["command"]`（不存在 → `KeyError`）。"""

    def __setitem__(self, key: str, value: Any) -> None:
        """读糖：与 `ev.data[key] = value` 等价。"""

    def __delitem__(self, key: str) -> None:
        """读糖：与 `del ev.data[key]` 等价（是否生效仍由白名单决定）。"""

    def get(self, key: str, default: Any = ...) -> Any:
        """读糖：`ev.get("x")` / `ev.get("x", None)`。"""

    def __contains__(self, key: str) -> bool: ...
    def __iter__(self) -> Iterator[str]: ...
    def __len__(self) -> int: ...

# 常用公开事件的字段。扩展在 tool/requested 里另可编辑已解析的参数。
class MessageDelta(TypedDict):
    type: Literal["message/delta"]
    message_id: str
    attempt: int
    delta: str

class ReasoningDelta(TypedDict):
    type: Literal["reasoning/delta"]
    message_id: str
    attempt: int
    delta: str

class MessageStarted(TypedDict):
    type: Literal["message/started"]
    message_id: str
    attempt: int
    role: str

class MessageCompleted(TypedDict, total=False):
    type: Literal["message/completed"]
    message_id: str
    entry_id: str | None
    attempt: int
    status: str
    message: dict[str, Any] | None

class ToolRequested(TypedDict):
    type: Literal["tool/requested"]
    call_id: str
    name: str
    origin: str
    arguments: str | dict[str, Any]

class ToolStarted(TypedDict):
    type: Literal["tool/started"]
    call_id: str
    name: str
    origin: str
    arguments: dict[str, Any]

class ToolDelta(TypedDict):
    type: Literal["tool/delta"]
    call_id: str
    delta: str

class ToolCompleted(TypedDict):
    type: Literal["tool/completed"]
    call_id: str
    name: str
    origin: str
    text: str
    status: str

class TurnStarted(TypedDict):
    type: Literal["turn/started"]
    turn_id: str
    retry: bool

class TurnCompleted(TypedDict):
    type: Literal["turn/completed"]
    turn_id: str
    steps: int
    status: str
    elapsed_ms: int
    error: str | None

class StepStarted(TypedDict):
    type: Literal["step/started"]
    turn_id: str
    step: int

class StepCompleted(TypedDict):
    type: Literal["step/completed"]
    turn_id: str
    step: int
    status: str
    elapsed_ms: int

class UsageUpdated(TypedDict):
    type: Literal["usage/updated"]
    context_tokens: int | None
    usage: Usage

class SessionRenamed(TypedDict):
    type: Literal["session/renamed"]
    title: str
    auto: bool

class Usage(TypedDict):
    """最近一次模型请求上报的 token 用量。"""

    prompt_tokens: int | None
    completion_tokens: int | None
    total_tokens: int | None
    prompt_cache_hit_tokens: int | None
    prompt_cache_miss_tokens: int | None
    reasoning_tokens: int | None

class Message(TypedDict, total=False):
    """一条消息（字段与 JSONL 文件一致，含压缩元数据 `compaction`）。"""

    role: str
    content: Any
    tool_calls: list[dict[str, Any]]
    tool_call_id: str
    tool_name: str
    reasoning_content: str
    spill: str
    compaction: dict[str, Any]
    synthetic: bool
    # 这条 tool 消息的结局（旧会话没有这个字段；界面回放判 ✓/✗/⏹/⏱ 用）
    status: str | dict[str, Any]
    # 这条 assistant 回复前「思考」了多久（毫秒，只在量到时出现）
    thought_ms: int

class BalanceInfo(TypedDict):
    currency: str
    total_balance: str
    granted_balance: str
    topped_up_balance: str

class Balance(TypedDict):
    """`GET /user/balance` 的原样响应（金额是**字符串**）。"""

    is_available: bool
    balance_infos: list[BalanceInfo]

class SessionRow(TypedDict):
    """`list_sessions()` 的一行（键名同 CLI `sessions --json`）。"""

    id: str
    file: str
    """会话**目录**的路径（旧版本这里是 `.jsonl` 文件）。"""
    mtime: int
    size: int
    first_query: str

# ---------------------------------------------------------------- 异常

class PieError(Exception): ...
class ConfigError(PieError): ...
class LlmError(PieError):
    """模型请求失败；服务端报错时实例上带 `status`。"""

    status: int | None

class Output:
    @property
    def status(self) -> Literal["success", "failed", "cancelled", "timeout"]: ...
    @property
    def timeout_secs(self) -> int | None: ...
    @property
    def content(self) -> Any: ...
    @property
    def headers(self) -> list[list[Any]]: ...
    @property
    def spill(self) -> Path | None: ...
    @property
    def attachments(self) -> list[dict[str, Any]]: ...
    @property
    def previews(self) -> list[dict[str, Any]]: ...

_OpValue = Output | dict[str, Any] | list[Any] | str | bool | int | float | None

class OpError(PieError):
    status: Literal["failed", "cancelled", "timeout"] | None
    output: Output | None

# ---------------------------------------------------------------- 配置

class Config:
    def __init__(self) -> None: ...

    @staticmethod
    def load(path: str | None = ...) -> Config:
        """读配置文件（不给路径就用 `~/.pie/config.toml`；文件不在 → 默认值）。"""

    # 常用项（其余走 to_dict / update）
    model: str
    base_url: str
    api_key: str
    reasoning_effort: str
    context_window: int | None
    """上下文窗口（输入 + 输出一起算）。`None` = auto：问服务端（`GET /models`），拿不到用内置默认。"""
    reserved_tokens: int | None
    """`None` = 不发 `max_tokens`（配置文件里写 `"auto"`）。"""
    max_retries: int
    auto_compact_threshold: int | None
    timeout_seconds: float
    compaction: bool
    """自动语义摘要开关，默认关闭。通过 update 配置 compaction.keep_last_turns。"""
    config_file: str | None
    append_system_prompt: list[str]
    system_prompt: str | None
    """替换基础 system prompt（运行时属性、不落盘）；`None` = 用内置/仓库那份。"""
    parallel_tools: bool
    """同一批 tool_calls 是否并发（工具共享可变状态时必须 False）。"""
    memory: bool
    """是否把全局 `memory.md` + 项目 `MEMORY.md` 拼进 system prompt（默认 True；False = 那节整跳）。"""

    def context_budget(self) -> int:
        """可用输入预算 = `context_window - reserved_tokens`。"""

    def soft_limit(self) -> int:
        """触发自动压缩的水位。"""

    def tool_defaults(self) -> dict[str, Any]:
        """按工具名给的私有默认参数（dispatch 时注入）。"""

    def to_dict(self) -> dict[str, Any]:
        """整个配置 → dict（**只含持久字段**，键名同 TOML）。"""

    def update(self, data: Mapping[str, Any]) -> None:
        """用 dict 覆盖配置：只覆盖给出的键，键名写错直接报错。"""

    def save(self) -> str:
        """写回配置文件，返回路径。"""

# ---------------------------------------------------------------- 模型客户端

class LlmClient:
    def __init__(self, config: Config) -> None: ...

    model: str
    """当前模型 id（`Session.model()` 会同步它）。"""

    def list_models(self) -> list[str]:
        """端点可用模型 id（已排序）。"""

    def fetch_balance(self) -> Balance:
        """查询账号余额（`GET /user/balance`，DeepSeek 扩展）。"""

    def set_reasoning_effort(self, level: str | None = ...) -> None:
        """切换思考深度；`None` / `"none"` = 关闭思考。"""

    def complete(
        self,
        messages: Sequence[Mapping[str, Any]],
        tools: Sequence[Mapping[str, Any]] | None = ...,
        reasoning_effort: str | None = ...,
        response_format: Literal["text", "json_object"] | None = ...,
    ) -> dict[str, Any]:
        """同步调**一次**模型（不吃工具循环）：返回 `content` / `reasoning_content` /
        `tool_calls` / `usage`。跑回合请用 `Session.aturn`。

        `reasoning_effort`（`None` = 用客户端的思考深度；`"none"` = 关闭思考）与
        `response_format`（`None` / `"text"` = 不发该字段；`"json_object"` = 要求合法 JSON）
        是**按次**覆盖（口径同 `Session.aturn`）。"""

# ---------------------------------------------------------------- 工具

class Registry:
    """工具集：`Registry()` 空表自己 register，或 `builtins()` / `from_spec()`。"""

    def __init__(self, name: str | None = ...) -> None: ...
    @property
    def name(self) -> str | None: ...
    def merge(self, other: Registry) -> None: ...
    def exports(self, kind: str) -> dict[str, str]: ...
    def on(self, topic: str) -> Callable[[Callable[..., Any]], Callable[..., Any]]: ...
    def op(self, name: str | _Handler | None = ..., *, description: str | None = ..., parameters: dict[str, Any] | None = ..., system_note: str | Callable[..., Any] | None = ..., tool: bool | str = ..., command: bool | str = ..., mcp: bool | str = ..., **exports: bool | str) -> Callable[..., Any]: ...
    def tool(self, name: str | _Handler | None = ..., *, description: str | None = ..., parameters: dict[str, Any] | None = ..., system_note: str | Callable[..., Any] | None = ..., tool: bool | str = ..., command: bool | str = ..., mcp: bool | str = ..., **exports: bool | str) -> Callable[..., Any]: ...


    @staticmethod
    def builtins(config: Config) -> Registry:
        """内置工具（read / edit / writ / bash / repl）。"""

    @staticmethod
    def from_spec(spec: str, config: Config | None = ...) -> Registry:
        """按 `--tools` 那套 spec 裁剪（非内置名 → 受限 bash 的子命令白名单）。

        **空串 = 一个工具都没有**；`"core"` = 内置全量（`read/edit/writ/bash`，不含 `repl`）。
        """

    def names(self) -> list[str]: ...
    def register_extension_note(
        self, name: str, system_note: str | Callable[[dict[str, str]], str | None]
    ) -> None: ...
    def specs(self, kind: Literal["tool", "mcp"] = "tool") -> list[dict[str, Any]]:
        """OpenAI 模型工具或 MCP tools/list 中的工具定义。"""

    def register(
        self,
        declaration: Tool | None = ...,
        *,
        name: str | None = ...,
        description: str | None = ...,
        parameters: Mapping[str, Any] | None = ...,
        handler: _Handler | None = ...,
        tool: bool | str = ...,
        command: bool | str = ...,
        mcp: bool | str = ...,
        system_note: str | Callable[[dict[str, str]], str | None] | None = ...,
    ) -> None:
        """注册一个 Python 函数当工具（`@pie.tool` 的封装，或直接给零件）。

        支持同步和异步 handler，返回 str 或 dict。抛异常会被文本化回给模型。
        """

# ---------------------------------------------------------------- 会话

class Cancel:
    """取消信号（独立对象，不绑定任何会话）。`Session` 自己有取消信号 —— `Session.stop()` 就够用。"""

    def __init__(self) -> None: ...
    def cancel(self) -> None: ...
    @property
    def is_cancelled(self) -> bool: ...

class Subscription:
    """`Session.on(..)` 的返回值：退订凭据。

    ⚠ **要留着它** —— 一被回收（或 `.close()`）就自动退订，之后就再也收不到事件。
    """

    def close(self) -> None:
        """退订（幂等）。之后不再收到任何事件。"""

    @property
    def closed(self) -> bool:
        """已经退订了吗？"""

class Session:
    @staticmethod
    def new(
        config: Config,
        llm: LlmClient,
        tools: Registry,
        dir: Path | str | None = ...,
        parent: str | None = ...,
    ) -> Session:
        """新建会话（落盘，`save()` 时写文件）。

        `dir` 给了就**原样**用那个目录；`None` → `<数据根>/sessions/chat-<时间戳>`。
        要 `<数据根>/sessions/<名字>` 就传 `pie.session_dir("名字")`。
        指定目录已有会话日志时抛出 PieError。要接续已有会话用 `Session.open`。

        `parent` 给父会话 id → 写进 `header.parent`：`sessions -l` 与 `-r` 会跳过它
        （工具开的**子会话**与主会话平级，但不抢 `-r`、不进列表）。
        """

    @staticmethod
    def ephemeral(config: Config, llm: LlmClient, tools: Registry) -> Session:
        """临时会话：不落盘、不写 manifest（服务 / notebook 用）。"""

    @staticmethod
    def load(path: str, config: Config, llm: LlmClient, tools: Registry) -> Session:
        """从会话**目录**恢复（`<数据根>/sessions/<id>/`）。"""

    @staticmethod
    def open(path: str, config: Config, llm: LlmClient, tools: Registry) -> Session:
        """打开一个会话目录（= Rust `Session::open`）：已有会话就载入，没有就新建。"""

    path: str
    """会话**目录**（`<数据根>/sessions/<id>/`）；首次 `save()` 之前不一定存在。"""
    messages: list[Message]
    history: list[Message]
    """把压缩指针展开成完整转录（调试视图）。"""
    api_messages: list[Message]
    """**API 形状**的消息（去掉压缩元数据）——存档 / 喂给别的模型用。"""
    usage: Usage
    title: str | None
    config: Config
    """当前配置的**快照**（改它不影响会话）。"""

    def usage_report(self) -> str:
        """`/stat` 那份报告文本。"""

    def compaction_events(self) -> list[dict[str, Any]]:
        """语义摘要和本地归档记录，按发生顺序返回。"""
        ...
    def save(self) -> None: ...

    def push_user(self, text: str) -> None:
        """补一条 user 消息（= Rust `Session::push_user`），不触发请求。"""

    def has_pending_turn(self) -> bool:
        """上一回合是不是「问了还没答」（= Rust `Context::needs_reply`）。"""

    def is_durable(self) -> bool:
        """这条会话落不落盘（= Rust `Session::is_durable`）。"""

    def tools(self, tools: Registry) -> None:
        """换工具集（= Rust `Session::tools`）：之后的回合用这套（`pie.Registry()` = 无工具）。"""
    def set_tools(self, tools: Registry) -> None:
        """旧名（= `tools(..)`）。"""


    def clear_window(self) -> int:
        """归档较早的消息并向模型查询用量，返回累计归档块数。"""

    def compact(self) -> int:
        """调用模型生成语义摘要，另发一次请求测量用量，返回折叠的消息数。"""

    def model(self, name: str) -> None:
        """改这份会话的模型 + 同步客户端（**不写配置文件**）。"""

    def reasoning_effort(self, level: str) -> None:
        """改这份会话的思考深度（**不写配置文件**）。"""

    def cwd(self, path: str) -> None:
        """换工作目录（工具目录 + 提示词）；
        真变了会广播 ``cwd/changed``。"""

    def cancel(self) -> bool:
        """取消正在跑的回合（= Rust `Session::cancel`）；返回是否确实发过信号。"""
    def apply(self, method: str, **params: Any) -> _OpValue: ...
    def stop(self) -> bool:
        """旧名（= `cancel()`）。"""

    def on(self, kind: str, callback: Callable[[Event, Ctx], str | None]) -> Subscription:
        """**跨回合订阅**本会话的事件：`callback(event: Event, ctx: Ctx)`。

        回调能三件事：**观察**（`ev.kind` / `ev.data` / `ev["..."]`）、
        **修改**（`ev.data["arguments"]["command"] = …` 或 `ev.set_data({...})`）、
        **否决**（返回 `str` 理由；对 input/submitted、step/started 和 tool/requested 有效，此时改动丢弃）。

        与 `turn(on_event=…)` 的区别：那个只管**这一次**回合、且是**纯观察**（`set_data` 无效）；
        `on` 一直有效，直到丢掉返回的 `Subscription`（或 `.close()`）—— 所以 `model()` /
        `clear_window()` 这些**回合之外**的动作也能收到。

        ⚠ 回调跑在**发事件那条线程**上（回合期间是 Rust 侧的 worker 线程）：回调里别阻塞、
        别碰同一个 Session；回调抛异常会打到 stderr（不会传回调用方）。
        """

    def turn(
        self,
        input: str | Sequence[Mapping[str, Any]],
        on_event: Callable[[Event], None] | None = ...,
        max_steps: int | None = ...,
        stream: bool | None = ...,
        parallel_tools: bool | None = ...,
        reasoning_effort: str | None = ...,
        response_format: Literal["text", "json_object"] | None = ...,
    ) -> str:
        """跑一个完整回合，返回最终答复（**同步**版：阻塞；期间释放 GIL）。

        要 await 用 `aturn`。后五个都是**按次**的执行旋钮（不写回配置）：`reasoning_effort`
        = 本回合的思考深度（`None` = 用配置里的；`"none"` = 关闭思考），`response_format` =
        `None` / `"text"`（不发该字段）或 `"json_object"`（要求合法 JSON 输出——⚠ 还得自己在
        prompt 里交代）。

        `input` 也收一批消息（`[{role, content}, …]`）：**开头的 `system` 就是发出去那条**
        （照抄，不拼记忆 / 运行时状态）= 改提示词。"""

    def aturn(
        self,
        input: str | Sequence[Mapping[str, Any]],
        max_steps: int | None = ...,
        stream: bool | None = ...,
        parallel_tools: bool | None = ...,
        reasoning_effort: str | None = ...,
        response_format: Literal["text", "json_object"] | None = ...,
    ) -> Coroutine[Any, Any, str]:
        """`await` 版回合（M5）：返回可 await 的对象，返回值同 `turn`。

        事件走 `async for ev in session.events()`；按次旋钮同 `turn`。
        `task.cancel()` / `session.stop()` 都能真停住（前者靠 Python 侧 glue 桥到 `stop()`）。
        """

    def retry(self) -> str:
        """重试**上一回合**（上一轮以错误收场时用）：不新增提问，拿同一份历史再问一次。

        历史里没有用户输入 → 返回空串（什么也没做）。**阻塞**（同 `turn`）。
        """

    def thinking_levels(self) -> list[str]:
        """`/thinking` 的候选档位：服务端给了 `effort.supported_levels` 用它，
        否则回退本地四档（`none` / `low` / `high` / `max`）。**只是候选**，不做校验。
        """

    def events(self) -> AsyncIterator[Event]:
        """本回合的事件流（按回合：先 `aturn` 再 `async for`）。"""

    def turn_future(
        self,
        input: str | Sequence[Mapping[str, Any]],
        sink: Callable[[Event | None], None],
        max_steps: int | None = ...,
        stream: bool | None = ...,
        parallel_tools: bool | None = ...,
        reasoning_effort: str | None = ...,
        response_format: Literal["text", "json_object"] | None = ...,
    ) -> Coroutine[Any, Any, str]:
        """底层口：回合 + 事件经 `sink` 推送（`pie._async` 用它，一般不用手动调）。"""

# ---------------------------------------------------------------- 模块级

def run(
    task: str,
    config: Config | None = ...,
    llm: LlmClient | None = ...,
    tools: Registry | None = ...,
    max_steps: int | None = ...,
    stream: bool | None = ...,
    parallel_tools: bool | None = ...,
    reasoning_effort: str | None = ...,
    response_format: Literal["text", "json_object"] | None = ...,
) -> str:
    """一次性任务（无会话、不落盘），返回最终答复。**同步**版；按次旋钮同 `Session.turn`。"""

def arun(
    task: str,
    config: Config | None = ...,
    llm: LlmClient | None = ...,
    tools: Registry | None = ...,
    max_steps: int | None = ...,
    stream: bool | None = ...,
    parallel_tools: bool | None = ...,
    reasoning_effort: str | None = ...,
    response_format: Literal["text", "json_object"] | None = ...,
) -> Coroutine[Any, Any, str]:
    """`run` 的**异步**版：语义一样（一次性、无会话、不落盘），返回可 await 的对象。

    不绕线程（回合跑在进程级 runtime 上）；⚠ 要求调用时处于运行中的 asyncio loop。"""

def session_dir(id: str) -> str:
    """一个会话 id 对应的**目录**（`<数据根>/sessions/<id>/`；不一定存在，首次 save 才建）。"""

def list_sessions(limit: int | None = ...) -> list[SessionRow]:
    """历史会话（按 mtime 降序；`limit=None` = 全部）。"""

def llm(
    prompt: str,
    *,
    system: str | None = ...,
    model: str | None = ...,
    config: Config | None = ...,
    max_tokens: int | None = ...,
    reasoning_effort: str | None = ...,
    response_format: Literal["text", "json_object"] | None = ...,
) -> str:
    """一次性问一句，返回 assistant 正文（内部就是 `LlmClient.complete`：有重试、期间释放 GIL）。

    `config=None` → 读 `~/.pie/config.toml`；`model` / `max_tokens` 是按次覆盖。
    要 `usage` / `tool_calls` 用 `LlmClient.complete`；要工具循环 / 事件 / 流式用 `Session`。"""

def allm(
    prompt: str,
    *,
    system: str | None = ...,
    model: str | None = ...,
    config: Config | None = ...,
    max_tokens: int | None = ...,
    reasoning_effort: str | None = ...,
    response_format: Literal["text", "json_object"] | None = ...,
) -> Coroutine[Any, Any, str]:
    """`llm` 的**异步**版：跑在进程级 runtime 上（不占线程）；⚠ 要求运行中的 asyncio loop。"""

def version() -> str: ...

def event_names() -> list[str]:
    """事件名清单（= ``Session.on(kind, cb)`` 的 ``kind``；``"*"`` 之外的值都来自这里）。"""

# ---------------------------------------------------------------- Chat（对话流）

class Chat:
    """一条对话流：惰性，`await`（或 `.run()`）才真跑。

    ```python
    out = await p.chat("a").chat("b")                      # 两个回合
    out = await p.chat("扩场景").then(                     # then = 一段策略（返回 str 继续 / None 收工）
        lambda i, si, answer, msgs: None if "已无新增" in answer else "再扩一轮"
    ).max_turns(6)
    ```
    """

    def chat(self, text: str | Sequence[Mapping[str, Any]]) -> Chat:
        """再说一句（`str`）或一批消息（`[{role, content}, …]`）。

        列表**开头**的 `system` 消息**就是**发出去那条 system（照抄，不拼记忆 / 运行时状态）——
        改提示词就靠它；不给就是默认那套分层拼装。
        """
    def then(
        self,
        f: Callable[
            [int, int, str, list[dict[str, Any]]],
            str | None | Awaitable[str | None],
        ],
    ) -> Chat:
        """入队**一段策略**：`f(index, stage_index, answer, messages)` 返回一句 `str` 就注入成下一条
        user 消息继续跑，返回 `None` = 这一段结束。

        `f` 可以是**同步函数，也可以是 `async def`**（协程会在 asyncio loop 上 await 完再取返回值）：
        所以策略里能 `await p.judge(..)` / `await p.llm(..)` / 跑外部命令 —— 这也是
        「user_agent」那种自动续跑的写法。

        ⚠ 这一段是**循环体** → 必须配 `max_turns(n)`。
        ⚠ 回调抛异常 = 打 traceback + 这一段结束（链不回滚，已跑过的回合都在历史里）。
        `index` = **刚跑完那一轮**的编号（0 起，与 `on_turn` 同口径；第一个 `then` 调用拿到 0）；
        `stage_index` = 本段第几轮（0 起）；`messages` = **上一轮新增**的消息（这一轮还没跑）。
        """
    def max_steps(self, n: int) -> Chat:
        """每步的步数上限（= Rust `Chat::max_steps`）。"""
        ...
    def tools(self, tools: str | Registry | None = ...) -> Chat:
        """**从这一步起**换工具集（= Rust `Chat::tools`）：`"core"` = 内置全量、
        `"read,ls"` = 按 `--tools` 说明、`None` / `""` = 无工具、`pie.Registry` = 整张表。

        不消耗回合：`p.chat(a).tools("read").chat(b)` —— `a` 用 `Pie` 的默认，`b` 用 `read`。
        """
        ...
    def parallel_tools(self, on: bool) -> Chat:
        """工具并行（= Rust `Chat::parallel_tools`）。"""
        ...
    def max_turns(self, n: int) -> Chat:
        """最多跑几个回合（全局上限；含 `then` 的链**必须**配它）。"""
        ...
    def on_turn(self, f: Callable[[int, int, str], Any]) -> Chat:
        """每轮钩子：`f(index, stage_index, answer)`（两个 index 都 0 起）。"""
        ...
    def run(self) -> Coroutine[Any, Any, dict[str, Any]]: ...
    def __await__(self) -> Any: ...

# ---------------------------------------------------------------- Pie（会话 + 共享资源）

class Pie:
    """独占一个会话。model、reasoning_effort 和 tools 原地修改并返回自身。"""

    def __init__(self, config: Config | None = ...) -> None: ...
    def model(self, id: str) -> Pie: ...
    def reasoning_effort(self, level: str) -> Pie: ...
    def tools(self, tools: str | Registry | None = ...) -> Pie: ...
    def temperature(self, value: float) -> Pie:
        """采样温度（这个 `Pie` 之后的每次请求都用；`None` = 后端默认）。"""
    def max_tokens(self, n: int) -> Pie:
        """输出上限（= 请求体的 `max_tokens`，按次覆盖 `reserved_tokens`）。"""

    def send(
        self, to: str, messages: str | Sequence[Mapping[str, Any]]
    ) -> Awaitable[int]:
        """**给同一棵树里的另一条 agent 递话**（父→子 / 子→父 / 兄弟）：返回收件箱 id。

        `to` 解析顺序：`<树根>/children/<to>` → 自身 `children/<to>` → 根的目录名或 `"lead"` →
        `<数据根>/sessions/<to>` → 当路径。

        `messages` 只认 `system` / `user`，**最后一条必须是 user**；一次最多 8 条 / 32 KiB。

        **受理 ≠ 已生效**：目标在它下一个 apply point（每步开头）才会看到。
        """
    def cwd(self, cwd: Path | str) -> None:
        """换**这条会话的工作目录**（工具目录 + 提示词最深一层）；会话的家（workspace）**不动**。

        - 立即生效（回合边界；回合跑着 → `Busy`）；
        - **不搬家**：`session_dir()` / 数据根 / `Attach::Latest` 的匹配范围都留在 attach 时那个 ws；
        - 跨项目请另开一条（`Pie.open(repo, Attach::New)`）—— 改 ws 会让「会话在 ws1、行为按 ws2」；
        - 当前配置的 cwd 同步更新，之后 fork 的子会话继承该配置。
        """

    def fork(
        self,
        mode: str | None = ...,
        brief: str | None = ...,
        name: str | None = ...,
    ) -> Pie:
        """派生一条独立对话。

        `mode`：`"none"`（默认，空上下文）/ `"forked"`（带父历史）/ `"brief"`（拼 `brief=` 经验包）。
        `name`：给子会话起名字（`children/<name>`），团队里按名字寻址（`send("writer", ..)`）。
        """

    def recv(self, timeout: float = 120.0) -> Awaitable[dict[str, Any] | None]:
        """收一条发给本会话的消息（没有就等到 `timeout`），返回 `{"id", "from": {"session", "name"}, "messages"}`。

        **取走后不在你的历史里** —— 常驻成员把它交给 `chat(..)` 当作这一轮的提问。
        `None` = 超时（没人给你发东西）。
        """
    def inject(self, custom_type: str, text: str, display: bool = True) -> None:
        """**注入一条上下文**（落盘为 `message/context`）：模型看得到、用户没说过。

        投影成一条 `synthetic` user 消息（不计轮数、不当标题），`-r` 之后还在；
        `display=False` → 界面不画（请求里照样带着）。只在**回合边界**用。
        """

    def system_prompt(self) -> str:
        """当前 system prompt（渲染后，= 发出去的 `messages[0]`）；还没会话 → `""`。"""

    def system_sections(self) -> list[dict[str, str]]:
        """当前 system prompt 的分节（`[{"name", "text"}, …]`，顺序即渲染顺序）。

        正常路径是 `preamble` / (`project_context` / `memory` / `addendum`) / `runtime`；
        `chat([{role: "system"}, …])` 给过覆盖之后就只剩 `preamble`（整份照抄）。
        """

    def apply(self, method: str, **params: Any) -> Awaitable[_OpValue]: ...
    def run(self, task: str) -> Coroutine[Any, Any, str]:
        """一句任务 → 正文（= Rust `Pie::run`）：`await p.run("总结这个仓库")`。

        = `p.chat(task)` 取 `.text`；要 `texts` / `steps` 就用 `await p.chat(..)`。
        ⚠ 要在事件循环里创建（`asyncio.run(p.run(..))` 会在**创建时**报 no running event loop
        —— 同 `p.brief(..)`；同步场景用模块级 `pie.run(..)`）。
        """
    def brief(self, max_chars: int) -> Coroutine[Any, Any, str]: ...
    def chat(self, text: str | Sequence[Mapping[str, Any]]) -> "Chat":
        """开一条对话（`str` 或一批消息，见 `Chat.chat`；开头的 `system` 换基础提示）。"""
    def history(self) -> list[dict[str, Any]]: ...
    def session_id(self) -> str | None: ...
    def session_dir(self) -> str | None:
        """会话**目录**；**没有落点 → `None`**（还没会话，或者是临时会话）。"""

    def compact(self) -> int:
        """调用模型生成语义摘要，另发一次请求测量用量，返回折叠的消息数。"""

    def clear(self) -> int:
        """`/clear`（= Rust `Pie::clear`）：归档较早的消息并向模型查询用量，返回累计归档块数。"""

    def max_steps(self, n: int) -> Pie:
        """派生句柄的步数上限（= Rust `Pie::max_steps`）。"""

    def parallel_tools(self, on: bool) -> Pie:
        """工具并行（= Rust `Pie::parallel_tools`）。"""

    def memory(self, on: bool) -> Pie:
        """是否把记忆拼进 system prompt（= Rust `Pie::memory`）：False = `memory.md` / `MEMORY.md`
        那节整跳（`AGENTS.md` / `SYSTEM.md` 不受影响）。提示词在建会话 / 重建时才重拼。"""

    def on(self, kind: str, callback: Callable[[Event, Ctx], str | None]) -> Subscription:
        """订阅当前会话事件。尚无会话时抛出 PieError。调用返回句柄的 close() 退订。

        回调收到 Event 和 Ctx，可观察、改写或返回 str 否决。
        """

    def config(self) -> Config:
        """返回当前配置的快照。"""

    def builtin_tools(self) -> Registry:
        """按当前配置派生一套内置工具（= Rust `Pie::builtin_tools`）。"""

    def try_history(self) -> list[dict[str, Any]]:
        """严格版历史：没会话 / 正忙 → 抛错。"""

    def ephemeral(self) -> Pie:
        """同配置、独立的空会话。首次 save 时持久化。"""

    def at(self, cwd: Path | str) -> Pie:
        """在 `cwd` 里**开一条新会话**（= Rust `Pie::attach(cwd, Attach::New)`）。

        - `cwd` = **工具的工作目录**（`bash` / `read` / `writ` / `edit` / `exec` 全按它走）；
        - 尚未设置 workspace 时从 `cwd` 推导（按 `project_root_markers`，默认 `.git` 往上找；找不到 = `cwd`）：
          `MEMORY.md` / `AGENTS.md` / `SYSTEM.md` 从那层取；
        - 沿用当前 `Pie` 的配置和数据根，会话落在 `<数据根>/sessions/chat-<戳>/`。
        """
    def load(self, ws: Path | str) -> Pie:
        """接上 `ws` 里**最近一条**会话（= Rust `Pie::attach(ws, Attach::Latest)`）= CLI 的 `-r`。"""
    def open(self, ws: Path | str, dir: str | None = ...) -> Pie:
        """打开 `ws` 的会话（= Rust `Pie::open`）：同 workspace 最近一条，没有就新开一条。

        配置按 `ws` 从磁盘读（与 CLI 一致）；想沿用当前 `Pie` 的配置用 `at(ws)` / `load(ws)`。

        `dir=…` = **挂到那个会话目录**（`Attach::Dir`：有就载入、没有就新建），与 CLI 的
        `-s <路径>` 同一个形态。打开后自动登记运行状态，释放返回的对象时解锁。
        """
    def save(self) -> None:
        """保存待写内容。临时会话首次保存时转为持久会话。"""
    def stream(self, on: bool) -> Pie:
        """成话回合默认是否流式（**SDK 默认 `true`**）。

        流式下 `timeout_seconds` 按“等不到数据”计（每来一块就重置），非流式后端是“算完才发”，
        高思考 + 长输出很容易撞满。要一次性拿全就 `p.stream(False)`。
        """
    def llm(
        self,
        messages: str | Sequence[Mapping[str, Any]],
        options: LlmOptions | None = ...,
    ) -> Coroutine[Any, Any, Completion]:
        """**一次调用**（无会话、不发 system prompt、不跑工具循环）。

        `messages` 吃 `str`（一条 user 消息）或 `[{role, content}, …]`；
        `options` 是 `pie.LlmOptions`（按次覆盖）。返回 `pie.Completion`。
        """

    def json(
        self,
        messages: str | Sequence[Mapping[str, Any]],
        options: LlmOptions | None = ...,
    ) -> Coroutine[Any, Any, Any]:
        """结构化输出：要 `json_object`，解析失败**重问一次**。"""

    def choose(
        self,
        messages: str | Sequence[Mapping[str, Any]],
        choices: Sequence[str],
        options: LlmOptions | None = ...,
    ) -> Coroutine[Any, Any, int]:
        """多选一：返回选中项的下标（0 起）。"""

    def judge(
        self,
        spec: str | Path | Mapping[str, Any] | Sequence[Mapping[str, Any]],
        evidence: str | Mapping[str, Any],
        *,
        threshold: float = 0.5,
        samples: int = 1,
        max_evidence_chars: int = 12_000,
        temperature: float = 0.0,
        model: str | None = None,
    ) -> Coroutine[Any, Any, Judgement]:
        """按评分表给证据打分（异步）。判分失败不抛异常，结果里 `error` 非空。"""

    def judge_sync(
        self,
        spec: str | Path | Mapping[str, Any] | Sequence[Mapping[str, Any]],
        evidence: str | Mapping[str, Any],
        *,
        threshold: float = 0.5,
        samples: int = 1,
        max_evidence_chars: int = 12_000,
        temperature: float = 0.0,
        model: str | None = None,
    ) -> Judgement:
        """`judge` 的同步版（内部 block_on）。"""
    def cancel(self) -> None: ...

    def is_cancelled(self) -> bool:
        """这一支是否已被取消（自己或上游的）——`while not p.is_cancelled():` 用。"""

    def usage(self) -> Usage: ...

class Ledger:
    """append-only 的 jsonl 数据集（= Rust `pie::ledger::Ledger`）。

    `db = pie.Ledger("scenes.jsonl", key="id")`；`upsert(row, prov={...})` 同主键 = 更新；
    `flush()` 才落盘；载入时“后者胜出”，重跑幂等。
    """

    def __init__(self, path: str | Path, key: str = ...) -> None: ...
    def upsert(self, row: Mapping[str, Any], prov: Mapping[str, Any] | None = ...) -> bool:
        """写一条；同主键 = 更新。返回 `True`（新插入）/ `False`（更新了已有行）。"""
    def get(self, key: str) -> dict[str, Any] | None: ...
    def all(self) -> list[dict[str, Any]]: ...
    def flush(self) -> None: ...
    def key(self) -> str: ...
    def path(self) -> str: ...
    def __len__(self) -> int: ...
    def __contains__(self, key: str) -> bool: ...
    def __iter__(self) -> Iterator[dict[str, Any]]: ...

class Judgement:
    """一次判分的结果（`await llm.judge(...)` / `llm.judge_sync(...)` 的返回值）。"""

    score: float
    """`Σ(weight × score) / Σweight`（0~1）。"""
    threshold: float
    error: str
    """非空 = 没判成（上游报错 / JSON 不合法）。**≠ 判了不过**。"""
    cached: bool
    """这次是否命中了 `Pie` 的 prompt 缓存 / tape。"""
    unjudged: list[str]
    """rubric 里有、模型没判的 id（非空时 `passed()` 一律 False）。"""
    extra: list[str]
    """模型多给的 id（已忽略，只为排查留痕）。"""
    criteria: list[dict[str, Any]]
    """逐条结果：`[{"id","weight","type","met","value","score","quote"}]`。"""

    def passed(self) -> bool:
        """判成 + 每条都判了 + 分数达标。"""

    def to_dict(self) -> dict[str, Any]: ...

class LlmOptions:
    """一次调用的按次参数（= Rust `pie::RequestOptions`，**值类型**）。

    **构造时一次给全**（Rust 那边是结构体字面量，这里是关键字实参），之后只读 ——
    不做链式 setter（那等于再造一个 builder）。`None` = 跟随 `Pie` / 配置。

    ```python
    opts = pie.LlmOptions(temperature=0.2, max_tokens=64, response_format="json_object")
    out = await p.llm("给这段打标", opts)
    ```
    """

    def __init__(
        self,
        *,
        model: str | None = ...,
        temperature: float | None = ...,
        max_tokens: int | None = ...,
        reasoning_effort: str | None = ...,
        response_format: Literal["text", "json_object"] | None = ...,
    ) -> None: ...
    @property
    def model(self) -> str | None: ...
    @property
    def temperature(self) -> float | None: ...
    @property
    def max_tokens(self) -> int | None: ...
    @property
    def reasoning_effort(self) -> str | None: ...
    @property
    def response_format(self) -> Literal["text", "json_object"] | None: ...


class Completion:
    """一次调用的**原始结果**（= Rust `pie::Completion`；`Llm.complete(..)` 回它）。

    - `content`：正文（只回了工具调用时可能是空串）；
    - `reasoning`：思考原文（端点不返回就是 `None`）；
    - `tool_calls`：模型请求的工具调用（OpenAI 形状，**未执行**）；
    - `usage`：本次模型请求的用量。
    """

    content: str
    reasoning: str | None
    tool_calls: list[dict[str, Any]]
    usage: Usage

    def as_dict(self) -> dict[str, Any]: ...


class Receipt:
    id: int
    state: Literal["queued", "pending", "applied"]
    def result(self) -> _OpValue: ...
    def __await__(self) -> Generator[Any, None, _OpValue]: ...

class _StateMap:
    def __getitem__(self, key: str) -> Any: ...
    def __setitem__(self, key: str, value: Any) -> None: ...
    def __delitem__(self, key: str) -> None: ...
    def keys(self) -> list[str]: ...
    def clear(self) -> None: ...

class Ctx:
    @property
    def session(self) -> SessionView: ...
    @property
    def call(self) -> CallInfo: ...
    @property
    def owner(self) -> str: ...
    @property
    def state(self) -> MutableMapping[str, Any]: ...
    def is_cancelled(self) -> bool: ...
    async def cancelled(self) -> None: ...
    def submit(self, method: str, **params: Any) -> Receipt: ...
    def emit(self, topic: str, data: dict[str, Any]) -> None: ...

def _cu_refresh_layout() -> None: ...
def _cu_launch(name: str) -> None: ...
def _cu_layout(binding: tuple[int, int] | None) -> dict: ...
def _cu_map(bounds: dict, frame: list[int], action: dict) -> dict: ...
def _cu_compose(bounds: dict, layers: list[tuple[dict, bytes]], width: int) -> tuple[int, int, bytes]: ...
def _cu_secure_fields(window: dict, truncated: bool) -> list[dict]: ...
def _cu_mask_png(png: bytes, window: dict, fields: list[dict]) -> bytes: ...
def _cu_extension() -> Registry: ...
def _cu_installed() -> list[str]: ...
def _cu_status() -> dict[str, Any]: ...
def _cu_windows() -> list[dict[str, Any]]: ...
def _cu_tree(window: str, depth: int) -> dict[str, Any]: ...
def _cu_screenshot(window: str, width: int | None) -> dict[str, Any]: ...
def _cu_same_target(action: dict, before: bytes, after: bytes) -> bool: ...
def _cu_snapshot() -> str: ...
def _cu_compact(snapshot: dict, pixels: tuple[int, int], limit: int, query: str) -> dict: ...
class _CuLuma:
    def __init__(self, png: bytes) -> None: ...
    def changes(self, previous: _CuLuma) -> list[int] | None: ...

class _CuControl:
    def __init__(self, background: bool) -> None: ...
    @property
    def pointer(self) -> tuple[int, int] | None: ...
    @property
    def editor_window(self) -> str | None: ...
    def act(self, target: str | dict | _CuCapture | None, batch: list[dict], frame: str | None = None, private: bool = False) -> list[dict]: ...


class _CuCapture:
    def __init__(self, window: str, width: int | None) -> None: ...
    def window(self) -> dict[str, Any]: ...
    def tree(self, depth: int) -> dict[str, Any]: ...
    def read(self, after: int, wait_ms: int) -> dict[str, Any]: ...
    def close(self) -> None: ...
