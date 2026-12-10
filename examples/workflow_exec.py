"""**在 `exec` 里跑的最小 workflow**：用注入的 `p` 扇出一批子 agent，收回来一个 JSON。

它不是“框架”，就是一段普通 Python —— 展示 `exec` 和 SDK 怎么对接：

| 谁 | 提供什么 |
| --- | --- |
| `pie` 的 `exec` 工具 | 一台**会话内持久**的解释器；里面注入 `p`（= 当前会话的 `children/exec`，一个已初始化的 `pie.Pie`）和 `progress()` |
| 这个脚本 | `async def main(args)`：`p.fork(...)` 派生、`progress(...)` 报进度、`return` 一个 JSON 可序列化的 dict |
| 你（或模型） | `%run examples/workflow_exec.py` 然后 `await main({...})` |

跑完的样子（都在同一条会话树里，`/tab` 看得见）：

```
<当前会话>/children/exec                      ← p 在这里
        └── children/wf-<戳>-0                ← main() 派生的子 agent
        └── children/wf-<戳>-1
```

## 怎么跑

在 pie 的 **exec** 工具里（也就是模型那侧，或你自己 `/tab exec` 进去）：

```python
%run examples/workflow_exec.py          # 定义进内核（变量留在内核里，可以边看边改）

# ① 干跑：只派生会话、不调模型（零 token，用来确认接线）
await main({"dry": True})

# ② 真跑：每个 target 一个子 agent（会真花 token）
await main({"targets": ["README.md"], "dry": False})
```

> `%run` **只把 `main()` 定义进内核**，不会跑它下面的 CLI（脚本里判了 `get_ipython()`；
> 否则 `%run` 会直接把 workflow 真跑一遍）。

独立跑（不走 exec、不需要 `p` 注入）：

```bash
python examples/workflow_exec.py --ws runs/wf --dry
python examples/workflow_exec.py --ws runs/wf --target README.md
```

> 独立跑时它会自己 `pie.Pie().open(ws)` 建一条会话（`p` 只是没法“挂到别人的 children 下”）。
"""

from __future__ import annotations

import asyncio
import json
import os
import time

DEFAULT_TARGETS = ["README.md", "Cargo.toml"]

PROMPT = (
    "用**一句话**说明 `{target}` 是干什么的（不超过 40 字）。"
    "只回答那一句话，不要寒暄、不要列清单。"
)


def _lookup(name):
    """在内核里找 `name`：`exec` 注入的 `p` / `progress` 在哪一层命名空间里。

    顺序：① 本脚本的 `globals()`（独立跑；`%run` 时脚本也是自己的命名空间）② IPython 的
    **交互式命名空间** —— `%run` 把脚本放进一个独立命名空间再 `exec`，而 `p` / `progress`
    是注入到 `shell.user_ns` 的，脚本的 `globals()` 里**看不到**（这一步就是为它）。
    """
    ns = globals()
    if name in ns:
        return ns[name]
    try:
        shell_ns = get_ipython().user_ns  # noqa: F821  （只有 IPython 里有）
    except Exception:
        shell_ns = None
    if shell_ns is not None and name in shell_ns:
        return shell_ns[name]
    return None


def _pie():
    """拿到那个 `Pie`：优先用 `exec` 注入的 `p`，否则自己开一条会话（独立跑）。"""
    injected = _lookup("p")
    if injected is not None:
        # 要么是真 `Pie`，要么是没装绑定时代替它的**会说话的**占位对象（那就让它自己报错，
        # 比默默退化成“另开一条会话”清楚）
        return injected
    import pie

    ws = os.environ.get("PIE_WORKSPACE") or os.getcwd()
    return pie.Pie().open(ws, dir=os.path.join(ws, ".pie", "sessions", "wf-standalone"))


def _report(text):
    """有 `progress()`（exec 注入）就报进度，独立跑就打到 stderr。"""
    fn = _lookup("progress")
    if callable(fn):
        fn(text)
    else:
        print(f"[wf] {text}", file=os.sys.stderr, flush=True)


async def main(args=None):
    """扇出一批子 agent，把它们的答复收回来。

    `args`：
    - `targets`：要问的东西（默认 `["README.md", "Cargo.toml"]`）
    - `dry`：`True` = **只派生会话、不调模型**（零 token；默认 `True`，先确认接线再花 token）
    - `concurrency`：同时跑几个（默认 2）
    """
    args = dict(args or {})
    targets = list(args.get("targets") or DEFAULT_TARGETS)
    dry = bool(args.get("dry", True))
    limit = max(1, int(args.get("concurrency", 2)))

    p = _pie()
    stamp = time.strftime("%H%M%S")
    _report(f"{'干跑' if dry else '真跑'}：{len(targets)} 个 target")

    sem = asyncio.Semaphore(limit)

    async def one(i, target):
        # `name` 是身份（`[A-Za-z0-9._-]`、不覆盖）→ 带时间戳，跑几次都不撞
        child = p.fork(mode="none", name=f"wf-{stamp}-{i}")
        if dry:
            return {"target": target, "session": child.session_dir(), "answer": None}
        async with sem:
            _report(f"{i + 1}/{len(targets)} 问 {target}")
            got = await child.chat(PROMPT.format(target=target))
        return {"target": target, "session": child.session_dir(), "answer": got["text"].strip()}

    results = await asyncio.gather(*(one(i, t) for i, t in enumerate(targets)))
    _report("完成")
    return {
        "dry": dry,
        "root": p.session_dir(),
        "count": len(results),
        "results": results,
    }


# ---------------------------------------------------------------- 独立跑（不走 exec）

def _cli(argv):
    import argparse

    ap = argparse.ArgumentParser(description="最小 workflow 示例（在 exec 里跑就 `%run` 它）")
    ap.add_argument("--ws", default=os.getcwd(), help="独立跑时用哪个 workspace")
    ap.add_argument("--target", action="append", help="要问的东西（可重复；默认 README/Cargo）")
    ap.add_argument("--dry", action="store_true", help="只派生会话、不调模型")
    a = ap.parse_args(argv)
    os.environ.setdefault("PIE_WORKSPACE", a.ws)
    out = asyncio.run(main({"targets": a.target, "dry": a.dry}))
    print(json.dumps(out, ensure_ascii=False, indent=1))


def _in_ipython():
    """`%run` 时 `__name__` 也是 `"__main__"` —— 只靠它判断会把「导入脚本」当成「跑 CLI」。"""
    try:
        return get_ipython() is not None  # noqa: F821  （IPython 往 builtins 里塞的）
    except NameError:
        return False


# `%run`（IPython 也把 `__name__` 设成 "__main__"、还把 argv 换成本文件）里**不要**跑 CLI，
# 否则 `%run examples/workflow_exec.py` 会立刻真跑一遍 workflow（花 token）。
if __name__ == "__main__" and not _in_ipython():
    import sys

    _cli(sys.argv[1:])
