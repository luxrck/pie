"""Shared IPython controls for the cu tool and Dive."""
import asyncio as _aio
import base64 as _base64
from time import monotonic as _now
from typing import NamedTuple as _NamedTuple
from pie import cu as _native


class _Window(_NamedTuple):
    pid: int
    id: str
    app: str
    title: str


def _table(snapshot, image, query="", limit=150):
    table = _native.compact_tree(snapshot, image and image["width"], image and image["height"],
                                 limit=limit, query=query or "")
    return table["nodes"], table["truncated"]


def _format_table(rows):
    lines = []
    for i, r in enumerate(rows):
        fields = [f"[{i}]", r["role"], r["label"]]
        if r["focused"]:
            fields.append("focused")
        if r["disabled"]:
            fields.append("disabled")
        if r["rect"]:
            fields.append(",".join(map(str, r["rect"])))
        lines.append(" ".join(filter(None, fields)))
    return "\n".join(lines)


class _Controls:
    def _node(self, w, index):
        rows = self._tables.get(w, ())
        if not isinstance(index, int) or not 0 <= index < len(rows) or rows[index]["disabled"]:
            raise ValueError("控件不存在或不可用，请重新观察")
        return rows[index]["id"]

    async def click(self, w, index):
        """Activate a control by its current index."""
        return await self.press(w, index)

    async def press(self, w, index):
        return await self._send(w, dict(action="press", node=self._node(w, index)))

    async def focus(self, w, index):
        return await self._send(w, dict(action="focus", node=self._node(w, index)))

    async def click_at(self, w, x, y, count=1, button="left", modifiers=None):
        """Click in screenshot pixels."""
        return await self._send(w, dict(action="click", x=x, y=y, count=count,
                                        button=button, modifiers=modifiers or []))

    async def move(self, w, x, y):
        return await self._send(w, dict(action="move", x=x, y=y))

    async def drag(self, w, x1, y1, x2, y2, modifiers=None):
        return await self._send(w, dict(action="drag", x1=x1, y1=y1, x2=x2, y2=y2,
                                        modifiers=modifiers or []))

    async def scroll(self, w, x, y, direction, amount=3):
        """Scroll up, down, left or right by 1–50 lines."""
        if not 1 <= amount <= 50:
            raise ValueError("滚动行数须在 1–50 之间")
        dx, dy = {"up": (0, amount), "down": (0, -amount),
                  "left": (-amount, 0), "right": (amount, 0)}[direction]
        return await self._send(w, dict(action="scroll", x=x, y=y, dx=dx, dy=dy))

    async def wait(self, ms):
        if not 0 <= ms <= 10000:
            raise ValueError("等待时间须在 0–10000 ms 之间")
        await _aio.sleep(ms / 1000)

    async def type(self, w, text):
        return await self._send(w, dict(action="type", text=text))

    async def key(self, w, key, modifiers=None):
        key = {"return": "enter", "esc": "escape"}.get(key.lower(), key.lower())
        return await self._send(w, dict(action="key", key="+".join([*(modifiers or []), key])))


class _Computer(_Controls):
    """Persistent desktop tool. Observe again after a UI change."""

    def __init__(self):
        self._tables = {}
        self._frames = {}

    async def windows(self, query=""):
        return [_Window(v["pid"], v["id"], v["app"], v["title"]) for v in _native.windows()
                if query.casefold() in (v["app"] + " " + v["title"]).casefold()]

    async def open(self, name):
        """Select the unique window of an app or launch it by name."""
        deadline = _now() + 12
        launched = False
        while _now() < deadline:
            matches = [v for v in await self.windows() if v.app.casefold() == name.casefold()]
            if len(matches) == 1:
                return matches[0]
            if matches:
                raise ValueError("匹配到多个窗口，请通过窗口列表选择具体窗口")
            if not launched:
                _native.open(name)
                launched = True
            await _aio.sleep(0.2)
        raise RuntimeError(f"等待 {name} 窗口超时，请检查应用后重试")

    async def observe(self, w, *, tree=True, screenshot=True, query=None, limit=150):
        """Print the indexed tree and/or emit a screenshot."""
        if not (tree or screenshot):
            raise ValueError("请选择控件树或截图")
        self._tables.pop(w, None)
        self._frames.pop(w, None)
        snapshot = _native.tree(w.id) if tree else None
        image = _native.screenshot(w.id) if screenshot else None
        if snapshot and image and snapshot["window"] != image["window"]:
            raise RuntimeError("窗口已变化，请重新观察")
        print((snapshot or image)["window"]["title"])
        if tree:
            rows, truncated = _table(snapshot, image, query, limit)
            print(_format_table(rows) or "(empty tree)")
            if truncated:
                print("(truncated)")
            self._tables[w] = rows
        if screenshot:
            emit_image(image["png"])
            self._frames[w] = image["frame"]

    async def tree(self, w, query=None, limit=150):
        await self.observe(w, query=query, limit=limit, screenshot=False)

    async def screenshot(self, w):
        await self.observe(w, tree=False)

    async def _send(self, w, action):
        frame = self._frames.get(w)
        if action["action"] in ("click", "move", "drag", "scroll") and not frame:
            raise ValueError("请先获取目标窗口截图")
        self._tables.pop(w, None)
        self._frames.pop(w, None)
        return _native.act(w.id, action, frame=frame)


cu = _Computer()
