"""`@pie.tool`：把普通函数变成工具（类型注解 → JSON schema）。

规则与 schema 形状：
`str` / `int` / `float` / `bool` / `list[...]` / `dict` / `Optional[...]` 认，其余注解直接报错；
下划线开头的参数（注入项）不进 schema；描述取 `description` → docstring 首行 → 函数名。
三种写法都行：`@tool`（裸用）/ `@tool()` / `@tool(name="…", description="…")`。

注入项都**不**进 schema：下划线开头的普通参数（`_hdc` / `_instance` …，由宿主或
`[tools.<名字>]` 配置塞进来），以及标注成 [`SessionProxy`] 的**第一个位置参数** `S`（会话代理）。
标注本身就是判据 —— 没有另外的开关字段（曾有 `Tool.wants_s`，2026-11-30 删）。

绑定支持同步函数、异步函数和可调用对象。协程执行完后按普通工具结果处理。
"""

from __future__ import annotations

from collections.abc import MutableMapping
from pathlib import Path
from typing import NamedTuple
import asyncio
import inspect
import types
from dataclasses import dataclass, field
from typing import Any, Awaitable, Callable, Union, get_args, get_origin, get_type_hints

__all__ = ["SessionProxy", "Tool", "tool", "op"]


_Result = Any
_SystemNote = Union[str, Callable[[dict[str, str]], Union[str, None]]]


def _validate_system_note(note: Any) -> None:
    if isinstance(note, str):
        return
    if not callable(note) or any(
        inspect.iscoroutinefunction(f) or inspect.isasyncgenfunction(f)
        for f in (note, getattr(note, "__call__", None))
    ):
        raise TypeError("system_note must be a string or a synchronous callback")
    try:
        sig = inspect.signature(note)
    except (TypeError, ValueError):
        return
    try:
        sig.bind({})
    except TypeError as exc:
        raise TypeError("system_note must accept a context argument") from exc


def _render_system_note(note: Callable[..., Any], ctx: dict[str, str]) -> str | None:
    value = note(ctx)
    if value is not None and not isinstance(value, str):
        if inspect.iscoroutine(value):
            value.close()
        raise TypeError("system_note must return str or None")
    return value


_Handler = Callable[..., Union[_Result, Awaitable[_Result]]]


class SessionView(NamedTuple):
    id: str
    title: str
    path: Path
    cwd: Path
    model: str
    reasoning_effort: str


class CallInfo(NamedTuple):
    id: str
    name: str
    origin: str
    depth: int


class _State(MutableMapping):
    """Session-local JSON values. Reassign a modified list or dict to save it."""

    def __init__(self, data):
        self._data = data

    def __getitem__(self, key):
        return self._data[key]

    def __setitem__(self, key, value):
        self._data[key] = value

    def __delitem__(self, key):
        del self._data[key]

    def __iter__(self):
        return iter(self._data.keys())

    def __len__(self):
        return len(self._data.keys())

    def clear(self):
        self._data.clear()


class SessionProxy:
    """**标记类型**：工具函数把第一个位置参数标注成它，宿主就会把「当前会话的 `S`」递进来。

    用法（插件里）：

    ```python
    from pie import SessionProxy, tool

    @tool(description="…")
    def remember(S: SessionProxy, text: str) -> str:
        S.state.setdefault("items", []).append(text)   # 本会话 + 本工具的一份 dict
        return "ok"
    ```

    ⚠ 它只用来**标注**（同时让这个参数不进 schema）：真正传进来的是宿主那边的代理对象
    （带 `state` / `cancel()` 等方法），这个类本身不会被实例化。

    ⚠ `import` 期（模块加载时）拿不到会话 —— 只有一次工具调用的**期间** `S` 才有内容。
    """


def _handler_hints(fn: Callable[..., Any]) -> dict[str, Any]:
    # get_type_hints 不接受普通可调用实例，注解在其绑定方法上。
    try:
        return get_type_hints(fn if inspect.isroutine(fn) or inspect.isclass(fn) else fn.__call__)
    except Exception:
        return {}


def _wants_proxy(fn) -> bool:
    """第一个位置参数标注成 `SessionProxy` 吗（宿主 / 绑定据此决定要不要递 `S`）。

    判据只有注解这一条：`@tool` 靠它把参数挡在 schema 外，宿主靠它决定调用约定 ——
    `Tool` 上没有开关字段（曾有 `wants_s`，2026-11-30 删）。

    不缓存：单次算下来约 13µs，而一次工具调用本身就是毫秒级（多一层缓存不如少一层状态）。
    """
    try:
        params = list(inspect.signature(fn).parameters.values())
    except (TypeError, ValueError):  # 拿不到签名（C 实现 / 内建）→ 就当不要
        return False
    if not params or params[0].kind not in (
        inspect.Parameter.POSITIONAL_ONLY,
        inspect.Parameter.POSITIONAL_OR_KEYWORD,
    ):
        return False
    first = params[0]
    anno = _handler_hints(fn).get(first.name, first.annotation)
    # 三种都算：同一个类 / `from __future__ import annotations` 下没解开的字符串 /
    # **另一份实现**的 `SessionProxy`（插件 `from pie import SessionProxy` 拿到的是绑定包里那个
    # 类，而宿主可能用的是内嵌那份 —— 两个类不是同一个对象）。按名字认就够了：它本来就是个
    # 空标记类，没有行为可区分。
    return (
        anno is SessionProxy
        or anno == "SessionProxy"
        or getattr(anno, "__name__", None) == "SessionProxy"
    )


def _is_ctx(annotation: Any) -> bool:
    from ._pie_rs import Ctx
    return annotation is Ctx or annotation in ("Ctx", "pie.Ctx")


def _validate_handler(name: str, handler: Any) -> bool:
    """绑定按关键字调用，装饰器和直接注册共用这套检查。"""
    if not callable(handler):
        raise TypeError(f"工具 {name!r} 的 handler 必须可调用")
    if _wants_proxy(handler):
        raise ValueError(f"工具 {name!r} 需要 SessionProxy，只有 pyplugin 宿主能提供会话代理")
    for fn in (handler, getattr(handler, "__call__", None)):
        if inspect.isasyncgenfunction(fn):
            raise ValueError(f"工具 {name!r} 是异步生成器，请直接返回 str 或 dict")
    try:
        sig = inspect.signature(handler)
    except (TypeError, ValueError):
        return False  # 部分内建函数没有可检查的签名
    hints = _handler_hints(handler)
    inject = False
    for index, arg in enumerate(sig.parameters.values()):
        if _is_ctx(hints.get(arg.name, arg.annotation)):
            if index or arg.kind not in (arg.POSITIONAL_ONLY, arg.POSITIONAL_OR_KEYWORD):
                raise TypeError(f"{name}: Ctx 必须是第一个位置参数")
            inject = True
            continue
        if arg.kind == inspect.Parameter.POSITIONAL_ONLY and arg.default is inspect.Parameter.empty:
            raise ValueError(f"工具 {name!r} 的必填参数 {arg.name!r} 只能按位置传入，绑定按关键字调用")
    return inject


class _ToolCall:
    """一次异步调用。Rust 放弃等待时，从工作线程取消对应的 asyncio 任务。"""

    def __init__(self, value: Awaitable[_Result]) -> None:
        self.value = value
        self.task: asyncio.Task[Any] | None = None
        self.cancelled = False

    async def run(self) -> _Result:
        self.task = asyncio.current_task()
        try:
            if self.cancelled:
                if inspect.iscoroutine(self.value):
                    self.value.close()
                raise asyncio.CancelledError
            return await self.value
        finally:
            self.task = None

    def cancel(self) -> None:
        self.cancelled = True
        task = self.task
        if task is not None:
            task.get_loop().call_soon_threadsafe(task.cancel)


@dataclass
class Tool:
    """一个可注册的工具（`@pie.tool` 的产物；`Registry.register(tool)` 消费它）。"""

    name: str
    description: str
    parameters: dict[str, Any]
    #: 返回 `str`（原样当工具输出）或 `dict`（`{"body", "header", "state"}` —— 结构化结果，
    #: 头区由宿主渲染）。见 `docs/extension.md`「工具返回值」。
    handler: _Handler
    system_note: _SystemNote | None = None

    exports: dict[str, bool | str] = field(default_factory=lambda: {"tool": True})

    def definition(self) -> dict[str, Any]:
        """OpenAI 线上形状的工具定义（与 `Registry.specs()` 里那条同形）。"""
        return {
            "type": "function",
            "function": {
                "name": self.name,
                "description": self.description,
                "parameters": self.parameters,
            },
        }


def _type_to_schema(annotation: Any) -> dict[str, Any]:
    """Python 类型注解 → JSON schema 片段（支持 str/int/float/bool/list/dict/Optional）。"""
    if annotation is str:
        return {"type": "string"}
    if annotation is int:
        return {"type": "integer"}
    if annotation is float:
        return {"type": "number"}
    if annotation is bool:
        return {"type": "boolean"}
    origin = get_origin(annotation)
    args = get_args(annotation)
    if annotation is list or origin is list:
        return {"type": "array", "items": _type_to_schema(args[0] if args else str)}
    if annotation is dict or origin is dict:
        return {"type": "object"}
    if origin is Union or (origin is not None and origin is getattr(types, "UnionType", None)):
        non_none = [a for a in args if a is not type(None)]
        if len(non_none) == 1:
            return _type_to_schema(non_none[0])
    raise ValueError(
        f"不支持的参数类型注解: {annotation!r}（支持 str/int/float/bool/list/dict/Optional）"
    )


def op(name: str | _Handler | None = None, description: str | None = None,
       parameters: dict[str, dict[str, Any]] | None = None, *,
       system_note: _SystemNote | None = None, tool: bool | str = False,
       command: bool | str = False, mcp: bool | str = False, **exports: bool | str):
    """Declare an operation. Only explicitly requested exports are enabled."""
    exports.update(tool=tool, command=command, mcp=mcp)
    for key, value in exports.items():
        if not (isinstance(value, bool) or isinstance(value, str) and value.strip()):
            raise ValueError(f"Invalid export {key}: {value!r}")
    direct = name if name is not None and not isinstance(name, str) else None
    tool_name = name if isinstance(name, str) else None

    def decorate(fn: _Handler) -> Tool:
        # `__name__` 不是所有 callable 都有（`functools.partial` / 自定义对象）——
        # 以前直接 `fn.__name__` 会在那种写法上 AttributeError（静默丢掉那个工具），
        # 而且它也是类型上的错（`Callable` 不保证这个属性）。
        fname = getattr(fn, "__name__", "tool")
        sig = inspect.signature(fn)
        hints = _handler_hints(fn)
        props: dict[str, Any] = {}
        required: list[str] = []
        for index, (pname, param) in enumerate(sig.parameters.items(), 1):
            if _is_ctx(hints.get(pname, param.annotation)):
                if index != 1 or param.kind not in (param.POSITIONAL_ONLY, param.POSITIONAL_OR_KEYWORD):
                    raise TypeError(f"{fname}: Ctx 必须是第一个位置参数")
                continue
            if hints.get(pname, param.annotation) is SessionProxy:
                # 宿主是**按位置**递代理的（`handler(proxy, **kwargs)`，与事件回调 `fn(S, event)` 同形）
                # → 它必须就是签名的第一个参数。写错位置在这里就报，别拖到第一次调用。
                positional = param.kind in (
                    inspect.Parameter.POSITIONAL_ONLY,
                    inspect.Parameter.POSITIONAL_OR_KEYWORD,
                )
                if index != 1 or not positional:
                    raise TypeError(
                        f"{fname}: 会话代理（`S: SessionProxy`）必须是第一个位置参数"
                        f"（现在它在第 {index} 位）"
                    )
                continue  # 不进 schema：它由宿主注入，不是模型给的
            if pname in ("self", "cls") or pname.startswith("_"):
                continue  # 下划线开头的参数是注入项，不进 schema
            if pname == "S":
                raise TypeError(
                    f"{fname}: 参数 S 要标注成 `S: SessionProxy`（它由宿主注入，不是模型给的）"
                )
            if parameters and pname in parameters:
                schema = parameters[pname]
            else:
                anno = hints.get(pname, param.annotation)
                if anno is inspect.Parameter.empty:
                    anno = str
                schema = _type_to_schema(anno)
                if param.default is not inspect.Parameter.empty and param.default is not None:
                    schema = {**schema, "default": param.default}
            props[pname] = schema
            if param.default is inspect.Parameter.empty:
                required.append(pname)
        desc = description or ((fn.__doc__ or "").strip() or fname).splitlines()[0]
        return Tool(
            name=tool_name or fname,
            description=desc,
            parameters={"type": "object", "properties": props, "required": required},
            handler=fn,
            system_note=system_note, exports=exports,
        )

    return decorate(direct) if direct is not None else decorate

def tool(name: str | _Handler | None = None, description: str | None = None,
         parameters: dict[str, dict[str, Any]] | None = None, *,
         system_note: _SystemNote | None = None, tool: bool | str = True,
         command: bool | str = False, mcp: bool | str = False, **exports: bool | str):
    return op(name, description, parameters, system_note=system_note, tool=tool,
              command=command, mcp=mcp, **exports)


def _bound(registry, kind, *args, **options):
    def install(fn):
        registry.register(fn)
        return fn.handler

    declaration = (tool if kind == "tool" else op)(*args, **options)
    if isinstance(declaration, Tool):
        return install(declaration)
    return lambda fn: install(declaration(fn))


def _listen(registry, topic, handler):
    registry._listen(topic, handler)
    return handler
