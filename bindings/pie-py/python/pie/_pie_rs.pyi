"""`pie._pie_rs`（PyO3 扩展）的类型存根。

手写、与 Rust 侧一一对应；dict 的形状按事件 dict 的口径写成
`TypedDict`。改了 Rust 的公开面记得同步这里（`pytest` 里有一条对拍键名的用例）。
"""

from __future__ import annotations

from collections.abc import AsyncIterator, Callable, Coroutine, Iterator, Mapping, Sequence

from ._tool import Tool
from pathlib import Path
from typing import Any, Literal, TypedDict

__all__ = [
    "Cancel",
    "Config",
    "ConfigError",
    "LlmClient",
    "LlmError",
    "PieError",
    "Session",
    "ToolError",
    "Registry",
    "Chat",
    "Completion",
    "Sample",
    "Ledger",
    "ExactDeduper",
    "Llm",
    "MinhashDeduper",
    "Pie",
    "SimhashDeduper",
    "arun",
    "list_sessions",
    "session_dir",
    "run",
    "version",
]

# ---------------------------------------------------------------- 事件 / 数据形状

class ContentDelta(TypedDict):
    type: Literal["content_delta"]
    text: str

class ReasoningDelta(TypedDict):
    type: Literal["reasoning_delta"]
    text: str

class ToolCallEvent(TypedDict):
    type: Literal["tool_call"]
    name: str
    arguments: dict[str, Any]
    arguments_raw: str

class ToolResultEvent(TypedDict):
    type: Literal["tool_result"]
    name: str
    text: str
    arguments: dict[str, Any]
    # 工具产出的图像（本地文件路径）——模型看不到，只有界面用（现在只有 `repl` 给）
    images: list[str]
    # 这次调用的结局：`"success"` / `"failed"` / `"cancelled"` / `{"timeout": {"secs": N}}`
    status: str | dict[str, Any]

class MessageEvent(TypedDict):
    type: Literal["message"]
    # 刚组装好、写进历史的那条消息（形状与 `session.messages` 里那条一致）
    message: Message

class AnswerEvent(TypedDict):
    type: Literal["answer"]
    text: str

# ———— 会话生命周期（`SessionEvent`）————

class TurnStartEvent(TypedDict):
    type: Literal["turn_start"]
    input: str

class TurnDoneEvent(TypedDict):
    type: Literal["turn_done"]
    answer: str
    error: str | None
    elapsed_ms: int

class CompactedEvent(TypedDict):
    type: Literal["compacted"]
    level: int
    path: str
    hash: str

class ClearedEvent(TypedDict):
    type: Literal["cleared"]
    archived: str
    count: int

class ModelChangedEvent(TypedDict):
    type: Literal["model_changed"]
    # 不叫 `from`：那是 Python 关键字（Rust 侧原就叫 `from`，已特意避开）
    previous: str
    current: str

class CwdChangedEvent(TypedDict):
    type: Literal["cwd_changed"]
    to: str

class StartEvent(TypedDict):
    type: Literal["start"]
    id: str
    # `True` = 从磁盘恢复的会话（`Session.load`），`False` = 新建的
    resume: bool

class CloseEvent(TypedDict):
    type: Literal["close"]
    id: str

TurnEvent = ContentDelta | ReasoningDelta | ToolCallEvent | ToolResultEvent | MessageEvent | AnswerEvent
"""回合内事件（模型说话 / 工具活动）。"""

SessionEvent = (
    TurnStartEvent
    | TurnDoneEvent
    | CompactedEvent
    | ClearedEvent
    | ModelChangedEvent
    | CwdChangedEvent
    | StartEvent
    | CloseEvent
)
"""会话生命周期事件。"""

PieEvent = TurnEvent | SessionEvent
"""`on_event` / `session.events()` 收到的**统一信封**（回合 + 会话）。"""

class Usage(TypedDict):
    """token 是**最近一次** provider 上报值（不求和），只有 `calls` 累计。"""

    prompt_tokens: int | None
    completion_tokens: int | None
    total_tokens: int | None
    prompt_cache_hit_tokens: int | None
    prompt_cache_miss_tokens: int | None
    reasoning_tokens: int | None
    calls: int

class CompactStats(TypedDict):
    """一次压缩的产出（`Session.compact()` / `/compact`）。"""

    tools: int
    turns: int
    skipped: str | None

class Message(TypedDict, total=False):
    """一条消息（字段与 JSONL 文件一致，含压缩元数据 `compaction`）。"""

    role: str
    content: Any
    tool_calls: list[dict[str, Any]]
    tool_call_id: str
    tool_name: str
    reasoning_content: str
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
    turns: int
    api_calls: int
    first_query: str

# ---------------------------------------------------------------- 异常

class PieError(Exception): ...
class ConfigError(PieError): ...
class LlmError(PieError):
    """模型请求失败；服务端报错时实例上带 `status`。"""

    status: int | None

class ToolError(PieError): ...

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
    context_window: int
    reserved_tokens: int | None
    """`None` = 不发 `max_tokens`（配置文件里写 `"auto"`）。"""
    max_retries: int
    auto_compact_threshold: int | None
    timeout_seconds: float
    compaction: bool
    """`False` = 不做任何压缩；`True` = 三级全开（要细调就改配置文件）。"""
    config_file: str | None
    append_system_prompt: list[str]
    system_prompt: str | None
    """替换基础 system prompt（运行时属性、不落盘）；`None` = 用内置/仓库那份。"""
    vision: bool
    """是否把图送给模型（`read` 读到的、插件截图）；关掉只留正文那行文本描述。默认开。"""
    parallel_tools: bool
    """同一批 tool_calls 是否并发（工具共享可变状态时必须 False）。"""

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

    @staticmethod
    def model_supports_files(model: str) -> bool:
        """这个模型支不支持 Files API（图片走 `file` 块）。"""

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

    def __init__(self) -> None: ...

    @staticmethod
    def builtins(config: Config) -> Registry:
        """内置工具（read / edit / writ / bash / repl）。"""

    @staticmethod
    def from_spec(spec: str, config: Config | None = ...) -> Registry:
        """按 `--tools` 那套 spec 裁剪（非内置名 → 受限 bash 的子命令白名单）。"""

    def names(self) -> list[str]: ...
    def tool_specs(self) -> list[dict[str, Any]]:
        """OpenAI 形状的工具定义（可直接塞进请求体）。"""

    def register(
        self,
        tool: Tool | None = ...,
        *,
        name: str | None = ...,
        description: str | None = ...,
        parameters: Mapping[str, Any] | None = ...,
        handler: Callable[..., str] | None = ...,
    ) -> None:
        """注册一个 Python 函数当工具（`@pie.tool` 的封装，或直接给零件）。

        handler 返回值当工具结果文本；抛异常会被文本化回给模型；**必须是同步函数**。
        """

# ---------------------------------------------------------------- 会话

class Cancel:
    """取消信号（独立对象，不绑定任何会话）。`Session` 自己有取消信号 —— `Session.stop()` 就够用。"""

    def __init__(self) -> None: ...
    def cancel(self) -> None: ...
    @property
    def cancelled(self) -> bool: ...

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
    turn_count: int
    config: Config
    """当前配置的**快照**（改它不影响会话）。"""

    def summary(self) -> str: ...
    def usage_report(self) -> str:
        """`/stat` 那份报告文本。"""

    def compaction_events(self) -> list[dict[str, Any]]:
        """本会话的压缩事件流水（= Rust `Session::compaction_events`）。"""
        ...
    def save(self) -> None: ...
    def reset(self) -> None:
        """清历史（保留 system prompt 与记忆）。"""

    def push_user(self, text: str) -> None:
        """补一条 user 消息（= Rust `Session::push_user`），不触发请求。"""

    def has_pending_turn(self) -> bool:
        """上一回合是不是「问了还没答」（= Rust `Session::has_pending_turn`）。"""

    def is_durable(self) -> bool:
        """这条会话落不落盘（= Rust `Session::is_durable`）。"""

    def tools(self, tools: Registry) -> None:
        """换工具集（= Rust `Session::tools`）：之后的回合用这套。"""
    def set_tools(self, tools: Registry) -> None:
        """旧名（= `tools(..)`）。"""

    def push_assistant(self, text: str) -> None:
        """补一条 assistant 消息（纯文本、无工具调用）——嵌入方补历史用。"""

    def clear_window(self) -> int:
        """把当前窗口归档成窗口块后开新窗口；返回手上的窗口块总数。"""

    def compact(self, mode: str) -> CompactStats: ...
    def model(self, name: str) -> None:
        """改这份会话的模型 + 同步客户端（**不写配置文件**）。"""

    def reasoning_effort(self, level: str) -> None:
        """改这份会话的思考深度（**不写配置文件**）。"""

    def cancel(self) -> bool:
        """取消正在跑的回合（= Rust `Session::cancel`）；返回是否确实发过信号。"""
    def stop(self) -> bool:
        """旧名（= `cancel()`）。"""

    def on(self, kind: str, callback: Callable[[dict[str, Any]], str | None]) -> Subscription:
        """**跨回合订阅**本会话的事件：`callback(event: dict)`，形状与 `turn(on_event=…)` 同一套。

        与 `turn(on_event=…)` 的区别：那个只管**这一次**回合；`on` 一直有效，直到丢掉返回的
        `Subscription`（或 `.close()`）—— 所以 `model()` / `clear_window()` 这些**回合之外**
        的动作也能收到。

        ⚠ 回调跑在**发事件那条线程**上（回合期间是 Rust 侧的 worker 线程）：回调里别阻塞、
        别碰同一个 Session；回调抛异常会打到 stderr（不会传回调用方）。
        """

    def turn(
        self,
        input: str,
        on_event: Callable[[TurnEvent | SessionEvent], None] | None = ...,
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
        prompt 里交代）。"""

    def aturn(
        self,
        input: str,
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

    def events(self) -> AsyncIterator[TurnEvent | SessionEvent]:
        """本回合的事件流（按回合：先 `aturn` 再 `async for`）。"""

    def turn_future(
        self,
        input: str,
        sink: Callable[[dict[str, Any] | None], None],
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

# ---------------------------------------------------------------- Chat（对话流）

class Chat:
    """一条对话流：惰性，`await`（或 `.run()`）才真跑。

    ```python
    out = await p.chat("a").chat("b")                      # 两个回合
    out = await p.chat("扩场景").until(lambda t: "已无新增" in t).max_turns(6)   # until = 重复最后一步
    ```
    """

    def chat(self, text: str) -> Chat: ...
    def then(self, f: Callable[[str], str]) -> Chat: ...
    def max_steps(self, n: int) -> Chat:
        """每步的步数上限（= Rust `Chat::max_steps`）。"""
    def tools(self, tools: str | Registry) -> Chat:
        """**从这一步起**换工具集（= Rust `Chat::tools`）：`"read,ls"` 或一张 `pie.Registry`。

        不消耗回合：`p.chat(a).tools("read").chat(b)` —— `a` 用 `Pie` 的默认，`b` 用 `read`。
        """
    def parallel_tools(self, on: bool) -> Chat:
        """工具并行（= Rust `Chat::parallel_tools`）。"""
    def json(self, on: bool = ...) -> Chat:
        """这条链**每一回合**都要合法 JSON（`response_format: json_object`）。

        只**要求**不**解析**：答复仍是 `str`（要 `T` 用 `llm.json(..)` 或自己 `json.loads`）。
        """
    def until(self, cond: str | Callable[[str], bool]) -> Chat:
        """重复最后一步，直到命中。`str` = **子串匹配**本轮答复；`callable(last) -> bool` = 自定义。

        必须配 `.max_turns(n)`（否则一定死循环）。判据跑在 Rust 的循环里，但执行的是 Python 代码
        ——所以照样能读盘（jsonl / 计数）。
        """
    def max_turns(self, n: int) -> Chat: ...
    def on_turn(self, f: Callable[[int, str], Any]) -> Chat: ...
    def run(self) -> Coroutine[Any, Any, dict[str, Any]]: ...
    def __await__(self) -> Any: ...

# ---------------------------------------------------------------- Batch SDK

class Pie:
    """一套配置 + 共享资源的根（`llm()` / 取消 / 记账都从它派生）。"""

    def __init__(self, config: Config | None = ...) -> None: ...
    def model(self, id: str) -> Pie: ...
    def reasoning_effort(self, level: str) -> Pie: ...
    def cache(self, kind: Literal["off", "storage", "session"] | str) -> Pie:
        """本地缓存（同一请求第二次起直接读盘，不发请求）。

        - `"off"`（默认）：不读不写；
        - `"storage"`：`<数据根>/cache/llm/`，**跨会话共享**（重跑同一批最省钱）；
        - `"session"`：`<会话目录>/cache/llm/`，**会话自包含**（删会话即清理）；没有会话的
          `llm()` 调用与临时会话**不缓存**（它们没有可写的目录）；
        - 其它字符串 = 目录路径（按批次隔离、或放内存盘）。
        """

    def tools(self, tools: str | Registry) -> Pie: ...
    def fork(self, mode: str | None = ..., brief: str | None = ...) -> Pie: ...
    def steps(self) -> int: ...
    def run(self, task: str) -> Coroutine[Any, Any, str]:
        """一句任务 → 正文（= Rust `Pie::run`）：`await p.run("总结这个仓库")`。

        = `p.chat(task)` 取 `.text`；要 `texts` / `steps` 就用 `await p.chat(..)`。
        ⚠ 要在事件循环里创建（`asyncio.run(p.run(..))` 会在**创建时**报 no running event loop
        —— 同 `p.brief(..)`；同步场景用模块级 `pie.run(..)`）。
        """
    def brief(self, max_chars: int) -> Coroutine[Any, Any, str]: ...
    def chat(self, text: str) -> "Chat": ...
    def spawn(self, items: Sequence[Any], id: str | None = ...) -> "Batch":
        """扇出一批子任务（= Rust `Pie::spawn`）：每条一条**受管子会话**，返回的**就是 `Batch`**。

        等价于 `p.batch(items, id=…).sessions().concurrency(8)` —— 阶段/旋钮/终端与 `Batch` 完全一致
        （`filter` / `flat_map` / `write_jsonl` / `resume` / `sessions()` … 都能用）。

        `items` 是 `list`（每条一个 JSON 值）；`id` 指定哪个字段当 `Sample.id`（不给 = 序号 `#i`）。
        """
    def history(self) -> list[dict[str, Any]]: ...
    def session_id(self) -> str | None: ...
    def session_dir(self) -> str | None:
        """会话**目录**；**没有落点 → `None`**（还没会话，或者是临时会话）。"""

    def batch(
        self,
        source: Sequence[Any] | str,
        *,
        id: str | None = ...,
        on_error: Literal["keep", "fail_fast"] | None = ...,
        bad_line: Literal["skip", "fail"] | None = ...,
    ) -> Any:
        """`p.batch(src)`（= Rust `Pie::batch`）：阶段/终端与 Rust 同名。

        `on_error=` 与 `Batch.on_error(..)` 同一语义（源里读不出来的记录 / 阶段里失败的样本）；
        `bad_line=` 是旧名，仍认。
        """

    def compact(self, mode: str | None = ...) -> dict[str, Any]:
        """手动压缩（= Rust `Pie::compact`）：`"auto"` / `"tools"` / `"turns"`，不看水位。"""

    def clear(self) -> int:
        """`/clear`（= Rust `Pie::clear`）：整窗口归档，开新窗口；返回归档的消息条数。"""

    def max_steps(self, n: int) -> Pie:
        """派生句柄的步数上限（= Rust `Pie::max_steps`）。"""

    def parallel_tools(self, on: bool) -> Pie:
        """工具并行（= Rust `Pie::parallel_tools`）。"""

    def on(self, kind: str, callback: Callable[[dict[str, Any]], str | None]) -> Subscription:
        """订阅事件（= Rust `Pie::on`）：回调返回 `None` 通过 / `str` 否决（只对 `tool_call` 有含义）。"""

    def config(self) -> Config:
        """配置快照（= Rust `Pie::config`）。"""

    def builtin_tools(self) -> Registry:
        """按当前配置派生一套内置工具（= Rust `Pie::builtin_tools`）。"""

    def session_usage(self) -> dict[str, Any] | None:
        """本会话用量（= Rust `Pie::session_usage`）；还没会话 → `None`。"""

    def try_history(self) -> list[dict[str, Any]]:
        """严格版历史（= Rust `Pie::try_history`）：没会话 / 正忙 → 抛错。"""

    def ephemeral(self) -> Pie:
        """一条**临时副本**（= Rust `Pie::ephemeral`）：同配置、空会话槽。

        在上面 `chat(..)` 能跑（多轮也行），但会话是**临时**的 —— 不落盘、无回执。
        `p.batch(..)` 的每条 item 拿到的就是它；要可复盘的子会话用 `p.spawn(..)`。
        """
    def at(self, ws: Path | str) -> Pie:
        """在 workspace `ws` 里开一条新会话（= Rust `Pie::at`）。

        - workspace = `ws`：`MEMORY.md` / `AGENTS.md` / `SYSTEM.md` 从这儿取（不往上找）；
        - 会话落 `ws/.pie_session/`；那里已经有一条 → 报错（要接着跑用 `load(ws)`）。
        """
    def load(self, ws: Path | str) -> Pie:
        """接上 `ws` 里那条会话（= Rust `Pie::load`）：从 `ws/.pie_session/` 恢复，workspace = `ws`。"""
    def open(self, ws: Path | str) -> Pie:
        """打开 `ws` 的会话（= Rust `Pie::open`）：**有就接上、没有就开一条**。

        日常入口（不关心是不是第一次）；要断言状态用 `load`（必须已有）/ `at`（必须没有）。
        """
    def save(self) -> None:
        """把当前会话写盘（`chat()` **不会**自动落盘：`at(ws)` 只给了目录）。"""
    def stream(self, on: bool) -> Pie:
        """成话回合默认是否流式（**SDK 默认 `true`**）。

        流式下 `timeout_seconds` 按“等不到数据”计（每来一块就重置），非流式后端是“算完才发”，
        高思考 + 长输出很容易撞满。要一次性拿全就 `p.stream(False)`。
        """
    def tape(self, path: str) -> Pie: ...
    def recording(self, path: str) -> Pie: ...
    def llm(self) -> Llm: ...
    def cancel(self) -> None: ...

    def cancelled(self) -> bool:
        """这一支是否已被取消（自己或上游的）——`while not p.cancelled():` 用。"""

    def usage(self) -> dict[str, Any]: ...
    def hits(self) -> dict[str, int]: ...

class Sample:
    """管线/扇出里的一行（= Rust `pie::Sample`，两边**同一个类型**）。

    - `p.batch(...).collect()` / `p.spawn(...).collect()` 都回它；
    - 前四样两边都有；`session_dir` / `steps` / `usage()` / `brief` 只有 `spawn` 那侧才有值。
    """

    def __init__(
        self,
        id: str,
        data: Any,
        meta: Mapping[str, Any] | None = ...,
    ) -> None:
        """造一行（`data` 任意类型；`spawn` 那侧的行由库自己造）。"""

    id: str
    """稳定标识（去重/断点续跑的锚；`p.batch(.., id=…)` 决定的那个字段）。"""
    data: Any
    """这一行装的东西：管线里是上一个阶段的返回值；`spawn` 里是子任务交回的正文。"""
    meta: dict[str, Any]
    """来源（`{"source", "line", "extra"}`）。"""
    session_dir: str | None
    """子会话落在哪儿（仅 `spawn`；父会话有 id 时是 `<主会话>/children/<id>/`）。"""
    steps: int
    """子任务一共问了几次模型（仅 `spawn`）。"""
    brief: str | None
    """用的是哪版经验包（仅 `spawn` + `inherit("brief")`）。"""

    def usage(self) -> dict[str, Any] | None:
        """这条子任务的用量（仅 `spawn`；管线行回 `None`）。"""
    def as_dict(self) -> dict[str, Any]: ...

class ProgressState:
    """进度快照（= Rust `pie::ProgressState`，字段一一对应）。

    - `done` = **处理完的输入条数**（含失败与被 `filter`/`dedup` 丢掉的）；
    - `total` = 源里的条数（`list` 源有；jsonl 流式源 / `flat_map` 之后是 `None`）；
    - `elapsed` 是**秒**。
    """

    def __init__(
        self,
        done: int = ...,
        kept: int = ...,
        dropped: int = ...,
        failed: int = ...,
        total: int | None = ...,
        elapsed: float = ...,
    ) -> None: ...
    done: int
    kept: int
    dropped: int
    failed: int
    total: int | None
    elapsed: float
    def line(self) -> str:
        """一行文本形态（有 `total` 画条，没有只报计数）。"""
    def fraction(self) -> float | None:
        """完成比例（`total` 未知 → `None`）。"""

class ProgressBar:
    """内建进度条（= Rust `pie::ProgressBar`，`indicatif` 画；**不是** Python 自己渲染）。

    只写 stderr、**stderr 不是 tty 时自动关**、没有 `total` 时只报计数不画假条 —— 三条都由核心库守。
    """

    @staticmethod
    def basic() -> "ProgressBar":
        """stderr 上一行刷新（非 tty / CI 里自动什么都不画）。"""
    @staticmethod
    def off() -> "ProgressBar": ...
    def note(self, text: str) -> None:
        """进度条**上面那行**的状态文字（就地刷新，不打日志）。"""
    def is_on(self) -> bool:
        """进度条开着吗（非 tty / `off()` → False；不开时该退回打日志）。"""
    def update(self, state: ProgressState) -> None: ...
    def finish(self, state: ProgressState) -> None: ...

class Stats:
    """一批跑完的汇总（= Rust `pie::Stats`，字段一一对应）。"""

    items: int
    kept: int
    dropped: int
    failed: int
    calls: int
    tokens_prompt: int
    tokens_completion: int
    cache_hits: int
    tape_hits: int
    elapsed: float
    failures: list[tuple[str, str]]
    """失败清单 `[(id, 说明)]`（最多 20 条，与核心库同口径）。"""
    def as_dict(self) -> dict[str, Any]: ...

class Batch:
    """一条批（= Rust `pie::Batch`）：阶段 / 旋钮 / 终端一一对应。

    ```python
    rows = await (
        pie.Pie().batch("units.jsonl", id="id").concurrency(8)
         .map(lambda p, s: p.llm().json(prompt(s)))
         .write_jsonl("tasks.jsonl")
    )
    async for sample in p.batch("units.jsonl", id="id").map(fn):
        ...
    ```

    链式方法**就地改自己并返回同一个对象**；阶段只登记，终端才开跑，且**只能跑一次**。
    """

    def __init__(
        self,
        source: Sequence[Any] | str,
        *,
        pie: Pie | None = ...,
        id: str | None = ...,
        on_error: Literal["keep", "fail_fast"] = ...,
        bad_line: Literal["skip", "fail"] | None = ...,
    ) -> None: ...

    # ---- 旋钮 ----
    def concurrency(self, n: int) -> Batch: ...
    def on_error(self, policy: Literal["keep", "fail_fast"]) -> Batch: ...
    def progress(self, sink: ProgressBar | Callable[[ProgressState], None]) -> Batch: ...
    def take(self, n: int) -> Batch: ...
    def skip(self, n: int) -> Batch: ...
    def resume(self, path: str) -> Batch:
        """跳过这份 jsonl 里写过的 id（与 `write_jsonl(同一个 path)` 搭配 = 追加）。"""
    def sessions(self) -> Batch:
        """每条一条受管子会话（落 `<父>/children/<id>/`；懒建）。"""
    def inherit(self) -> Batch: ...
    def brief(self, text: str) -> Batch: ...
    def tools(self, tools: str | Registry) -> Batch: ...
    def max_steps(self, n: int) -> Batch: ...

    # ---- 阶段 ----
    def map(self, f: Callable[[Pie, Sample], Any]) -> Batch: ...
    def sequential(self, f: Callable[[Pie, Sample], Any]) -> Batch:
        """这个阶段串行（= Rust `Batch::sequential`）。"""
    def concurrent(self, n: int, f: Callable[[Pie, Sample], Any]) -> Batch:
        """这个阶段用 n 并发（= Rust `Batch::concurrent`）。"""
    def unordered(self, f: Callable[[Pie, Sample], Any]) -> Batch:
        """这个阶段不保序（= Rust `Batch::unordered`）。"""
    def filter(self, f: Callable[[Pie, Sample], Any]) -> Batch: ...
    def flat_map(self, f: Callable[[Pie, Sample], Any]) -> Batch: ...
    def dedup(self, deduper: ExactDeduper | SimhashDeduper | MinhashDeduper) -> Batch: ...

    # ---- 终端 ----
    def collect(self) -> Coroutine[Any, Any, list[Sample]]: ...
    def collect_samples(self) -> Coroutine[Any, Any, list[Sample]]: ...
    def run(self) -> Coroutine[Any, Any, Stats]: ...
    def for_each(self, f: Callable[[Sample], Any]) -> Coroutine[Any, Any, Stats]: ...
    def write_jsonl(self, path: str) -> Coroutine[Any, Any, Stats]: ...
    def next(self) -> Coroutine[Any, Any, Sample | None]:
        """逐条取（`async for` 的底座）：取完 → `None`。"""
    def __aiter__(self) -> Batch: ...
    def __anext__(self) -> Coroutine[Any, Any, Sample]: ...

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
    """一次调用的参数**袋**（给 `llm.options(..)` 用；链式 setter 返回新对象）。

    Rust 侧没有对应类型 —— `Llm` 的旋钮就是它自己的字段；这个类只是把“攒一袋再一起套上去”
    写得短一点，最终逐个落到 `Llm` 的 setter 上。
    """

    def __init__(self) -> None: ...
    def model(self, id: str) -> "LlmOptions": ...
    def temperature(self, value: float) -> "LlmOptions": ...
    def max_tokens(self, n: int) -> "LlmOptions": ...
    def reasoning_effort(self, level: str) -> "LlmOptions": ...
    def cache(self, kind: Literal["off", "storage", "session"] | str) -> "LlmOptions": ...

class Completion:
    """一次调用的**原始结果**（= Rust `pie::Completion`；`Llm.complete(..)` 回它）。

    - `content`：正文（只回了工具调用时可能是空串）；
    - `reasoning`：思考原文（端点不返回就是 `None`）；
    - `tool_calls`：模型请求的工具调用（OpenAI 形状，**未执行**）；
    - `usage`：`{calls, prompt_tokens, completion_tokens, total_tokens}`。
    """

    content: str
    reasoning: str | None
    tool_calls: list[dict[str, Any]]
    usage: dict[str, Any]

    def as_dict(self) -> dict[str, Any]: ...

class Llm:
    """一次模型调用句柄；方法都返回**可 await** 的对象。"""

    def model_id(self) -> str:
        """这一句柄生效的模型 id（= Rust `Llm::model_id`）。"""
    def options(self, opts: LlmOptions) -> Llm:
        """把一袋参数套到句柄上（只覆盖 `LlmOptions` 里设过的字段）。"""
    def model(self, id: str) -> Llm:
        """换模型（= Rust `Llm::model`）：派生新句柄，可继续链。"""
    def temperature(self, value: float) -> Llm:
        """采样温度（= Rust `Llm::temperature`）。"""
    def max_tokens(self, n: int) -> Llm:
        """输出上限（= Rust `Llm::max_tokens`）。"""
    def cache(self, kind: str) -> Llm:
        """这一次的缓存策略（= Rust `Llm::cache`：`"off"` / `"storage"` / `"session"` / 目录）。"""
    def reasoning_effort(self, level: str) -> Llm:
        """改思考深度（= Rust `Llm::reasoning_effort`）。"""
    def complete(
        self,
        messages: Sequence[Mapping[str, Any]],
        tools: Sequence[Mapping[str, Any]] | None = ...,
        response_format: Literal["text", "json_object"] = ...,
    ) -> Coroutine[Any, Any, Completion]:
        """完整控制的一次调用（= Rust `Llm::complete` / `complete_with`）：messages + OpenAI 形状的 tools。

        旋钮（模型/温度/上限/缓存）都在句柄上：`await p.llm().temperature(0.0).max_tokens(64).complete(msgs)`；
        `response_format="json_object"`（或 `"json"`）要 JSON **格式**但不解析 —— 要解析成 `T` 用 `llm.json(..)`。
        **不跑工具循环**（拿到 `tool_calls` 后执行与否由你决定）；要工具循环用 `p.chat(..)`。
        """
    def text(self, prompt: str) -> Coroutine[Any, Any, str]: ...
    def chat(self, messages: Sequence[Mapping[str, Any]]) -> Coroutine[Any, Any, str]: ...
    def json(self, prompt: str) -> Coroutine[Any, Any, Any]: ...
    def yes(self, question: str, context: str) -> Coroutine[Any, Any, bool]: ...
    def choose(self, prompt: str, options: Sequence[str]) -> Coroutine[Any, Any, int]: ...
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
        """按评分表给证据打分（异步）。

        `spec` 吃三种：评分项 `dict`/`list`、文件路径（`.json`，或 Harbor 的 `judge.toml`）。
        `evidence` 吃 `str`（= 回答）或 `{"task","answer","artifacts","excerpts","trace"}`。
        判分失败不抛异常，结果里 `error` 非空。
        """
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
        """`judge` 的同步版（给 rewardkit criterion / 普通脚本）：内部 block_on，期间释放 GIL。"""

class ExactDeduper:
    """严格相等去重（key 默认取 JSON 的 `text` 字段）。"""

    def __init__(self, *, key: str | None = ..., whole: bool = ...) -> None: ...
    def add(self, value: Any) -> bool:
        """`True` = 第一次见到（并已记下）。"""

class SimhashDeduper:
    """Simhash 近似去重（64 bit，汉明距离 ≤ `hamming` 算重复）。"""

    def __init__(
        self, hamming: int = ..., *, key: str | None = ..., whole: bool = ...
    ) -> None: ...
    def hash(self, text: str) -> int: ...
    def add(self, value: Any) -> bool: ...

class MinhashDeduper:
    """Minhash 近似去重（Jaccard ≥ `jaccard` 算重复）。"""

    def __init__(
        self,
        jaccard: float = ...,
        shingle: int = ...,
        k: int = ...,
        *,
        key: str | None = ...,
        whole: bool = ...,
    ) -> None: ...
    def add(self, value: Any) -> bool: ...

