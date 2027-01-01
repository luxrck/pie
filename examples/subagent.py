"""Python SDK 扩展示例。按父会话和实例名恢复独立子会话，只给子会话内置工具。"""

from __future__ import annotations

from pathlib import Path

import pie
from pie import op

DEFAULT_INSTANCE = "default"

SYSTEM = """你是主 agent 派出来的子代理，只负责把交给你的那一件事做完。

- 你有自己的上下文，看不到父对话；需要的信息要么在任务里，要么自己用工具查。
- 少说废话：最后一段就是你的交付物，主 agent 会原样读它。
- 别改与本任务无关的文件。"""


def _child_session(ctx: pie.Ctx, instance: str) -> pie.Session:
    """子会话：存在就 load（记忆延续），否则新建并登记 `parent`。"""
    # 配置从磁盘来（父的运行时覆盖 —— `/model`、`/thinking` —— 带不过来；要一致就写进 config.toml）
    config = pie.Config.load()
    config.append_system_prompt = [SYSTEM]
    llm = pie.LlmClient(config)
    # **白名单**：只有内置工具。插件工具（含 subagent 自己）都不给 → 结构上不可能递归。
    tools = pie.Registry.builtins(config)

    child_id = f"{ctx.session.id}-{instance}"
    path = pie.session_dir(child_id)
    # V4 日志存在时恢复子会话。
    if Path(path, "session.jsonl").exists():
        return pie.Session.load(path, config, llm, tools)
    return pie.Session.new(config, llm, tools, dir=path, parent=ctx.session.id)


@op(tool="subagent",
    description="派一个带自己记忆的子代理去干活：它有独立上下文（不占你的），多次调用接着聊"
)
def subagent(
    ctx: pie.Ctx,
    task: str,
    _instance: str = DEFAULT_INSTANCE,
) -> str:
    """`task` 要自包含（子代理看不到这段对话）；`_instance` 换一条独立记忆（默认 `default`）。"""
    child = _child_session(ctx, str(_instance))
    try:
        answer = child.turn(task)
    finally:
        # 跑挂了也存：已经发生的工具调用 / 中间结论不该丢
        child.save()
    return f"[子会话 {child.path}]\n{answer}"


def extension() -> pie.Registry:
    registry = pie.Registry("agents")
    registry.register(subagent)
    return registry
