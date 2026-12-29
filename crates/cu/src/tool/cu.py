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
    process_start: int = None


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


class _Frame(_NamedTuple):
    started: float
    title: str
    rows: list
    truncated: bool
    image: dict
    fingerprint: tuple
    busy: bool
    sheet: bool
    focus: tuple
    parents: dict
    editor: bool
    protected: bool
    app_is_finder: bool
    scene: object = None


def _controls_at(rows, x, y):
    hits = []
    for row in rows:
        if row["rect"]:
            left, top, width, height = row["rect"]
            if left <= x < left + width and top <= y < top + height:
                hits.append(row)
    return hits


_POINTER = ("click", "move", "drag", "scroll")
_EDITABLE = ("TextField", "TextArea", "SearchField", "ComboBox")


def _image_fingerprint(png):
    # ScreenCaptureKit's stream and one-shot paths label the same pixels
    # with different color profiles and EXIF. Ignore those for settling only.
    if not png.startswith(b"\x89PNG\r\n\x1a\n"):
        return hash(png)
    data = memoryview(png)
    parts = []
    pos = 8
    while pos + 12 <= len(data):
        end = pos + 12 + int.from_bytes(data[pos:pos + 4], "big")
        if end > len(data):
            return hash(png)
        if data[pos + 4:pos + 8] in (b"IHDR", b"PLTE", b"tRNS", b"IDAT"):
            parts.append(data[pos + 4:end])
        pos = end
    return hash(tuple(parts)) if parts else hash(png)


def _observation(w, snapshot, image, started, query="", limit=150, *, surface=None, image_hash=None):
    window = snapshot["window"]
    if (window["id"] != w.id or window["pid"] != w.pid or window["app"] != w.app
            or window.get("process_start") != w.process_start):
        raise RuntimeError("目标窗口已失效")
    if image and surface is None:
        image = _native.mask_protected(snapshot, image)
        image_hash = _image_fingerprint(image["png"])
    nodes = snapshot["nodes"]
    # A desktop image has already been masked across all windows. Its rows
    # use the display or the private crop as their coordinate system.
    table = snapshot if surface is None else dict(snapshot, window=surface)
    rows, truncated = _table(table, image, query, limit)
    busy = any(n["role"].casefold() in ("axprogressindicator", "progressbar", "axbusyindicator")
               for n in nodes)
    sheet = bool(nodes and nodes[0]["role"] == "AXSheet")
    # Keep focus from the full snapshot even if a query or the table cap hid it.
    focused = [n for n in nodes if n.get("focused")]
    fields = [n for n in focused if n["role"].removeprefix("AX") in _EDITABLE]
    protected = any(n.get("protected") for n in focused)
    focus = tuple(n["id"] for n in fields or focused)
    # Canvas apps can expose only the window itself as focused. Its AX ID
    # includes the title, which changes on the very first edit. Compare the
    # title separately in _check_input and retain exact IDs for all children.
    if (len(focused) == 1 and focused[0] is nodes[0] and nodes[0]["role"] == "AXWindow"
            and nodes[0].get("depth") == 0 and nodes[0].get("name") == window["title"]):
        root = nodes[0]
        focus = ((w.id, w.process_start, root.get("subrole"), root.get("bounds")),)
    parents = {n["id"]: n.get("parent") for n in nodes}
    editor = bool(nodes and nodes[0]["role"] == "AXTextField" and nodes[0].get("depth") == 0)
    fingerprint = (window["title"], rows, image_hash)
    return _Frame(started, window["title"], rows, truncated, image, fingerprint,
                  busy, sheet, focus, parents, editor, protected, w.app in ("Finder", "访达", "訪達"))


def _same_control(row, other):
    return (row["id"] == other["id"] and row["role"] == other["role"]
            and row["rect"] == other["rect"] and not other["disabled"]
            and (row["role"] in _EDITABLE or row["label"] == other["label"]))


def _verify_pointer(action, old, current):
    if not old.image or not current.image:
        raise ValueError("纯控件树模式不能使用截图坐标")
    if current.sheet or old.sheet:
        raise ValueError("附属面板已打开，请使用键盘或面板控件")
    if current.title != old.title or current.image["frame"] != old.image["frame"]:
        raise ValueError("窗口已变化，已跳过坐标操作")
    for suffix in ("1", "2") if action["action"] == "drag" else ("",):
        x, y = action["x" + suffix], action["y" + suffix]
        if not (0 <= x < old.image["width"] and 0 <= y < old.image["height"]):
            raise ValueError("坐标不在截图范围内")
        if _controls_at(old.rows, x, y) != _controls_at(current.rows, x, y):
            raise ValueError("目标控件已变化，已跳过坐标操作")
    before, after = old.image["png"], current.image["png"]
    if before != after and not _native.same_target(action, before, after):
        raise ValueError("目标区域已变化，已跳过坐标操作，请根据新画面重新决定")


def _check_input(current, previous, last, action):
    if current.protected:
        raise ValueError("焦点位于受保护控件，已跳过输入")
    if previous.title.removeprefix("* ") != current.title.removeprefix("* "):
        raise ValueError("目标窗口已变化，已停止后续输入")
    # Finder resizes the standalone rename editor as its value grows.
    # Native routing independently verifies its identity and owning window.
    if last and last["action"] == "type" and previous.editor and current.editor and current.focus:
        return
    if last and last["action"] == "focus":
        if last["node"] not in current.focus:
            raise ValueError("目标输入框未获得焦点，已跳过输入")
        return
    if last and last["action"] == "click":
        x, y = last["x"], last["y"]
        before = _controls_at(previous.rows, x, y)
        after = _controls_at(current.rows, x, y)
        # A click can be delivered without moving focus. Never let that
        # redirect a draft from an AXWebArea into the previous subject field.
        # A nested native editor takes precedence over its web container.
        native = any(r["role"] in _EDITABLE for r in before + after)
        web = any(r["role"] == "WebArea" for r in before + after)
        if native or web:
            roles = _EDITABLE if native else ("WebArea",)
            for row in after:
                if (not current.sheet and last.get("button", "left") == "left"
                        and row["role"] in roles and row["focused"] and row["id"] in current.focus
                        and any(_same_control(old, row) for old in before)):
                    return
            if native or action["action"] == "type":
                raise ValueError("目标输入框未获得焦点，已跳过输入")
    if last and last["action"] == "key":
        # Explicit focus navigation, including Finder's sheet and inline editor.
        key = last["key"]
        if key in ("tab", "shift+tab") and previous.sheet == current.sheet and current.focus:
            return
        if previous.app_is_finder and key in ("cmd+shift+g", "shift+cmd+g", "cmd+shift+n", "shift+cmd+n"):
            if (current.sheet or current.editor) and current.focus:
                return
            if action["action"] == "type":
                raise ValueError("尚未确认面板或编辑框已打开，已跳过输入")
    if previous.sheet != current.sheet or previous.focus != current.focus:
        raise ValueError("输入焦点已变化，已跳过输入，请重新观察")
    if not last and not current.focus and (
            current.rows != previous.rows or (action.get("key") in ("enter", "space")
                                              and current.fingerprint != previous.fingerprint)):
        raise ValueError("窗口内容已变化，已跳过输入，请根据新画面重新决定")


def _activation(row, presented, current):
    # A label or icon can be the visible child of a native button. Match
    # only a verified, enabled ancestor from the same displayed table.
    if row["role"] in ("StaticText", "Image"):
        parent = row["id"]
        for _ in range(4):
            parent = presented.parents.get(parent)
            if not parent:
                break
            candidate = next((r for r in presented.rows if r["id"] == parent), None)
            if candidate and candidate["role"] in ("Button", "Link", "CheckBox", "RadioButton", "MenuItem"):
                if candidate["disabled"] or not any(_same_control(candidate, r) for r in current.rows):
                    raise ValueError("父控件已变化或不可用，已跳过点击")
                return dict(action="press", node=parent)
    return dict(action="focus" if row["role"] in _EDITABLE else "press", node=row["id"])


def _dispatch(action, presented, previous, last, capture, send):
    """Validate against the displayed target. Only unsupported AXPress can fall back."""
    method = action["action"]
    current = capture()
    if method in _POINTER:
        _verify_pointer(action, presented, current)
    elif method in ("key", "type"):
        _check_input(current, previous, last, action)
    else:
        row = next((r for r in presented.rows if r["id"] == action["node"]), None)
        if (not row or current.title != presented.title or current.sheet != presented.sheet
                or not any(_same_control(row, r) for r in current.rows)):
            raise ValueError("控件已经变化，已跳过点击，请根据新画面重新决定")
        if method == "activate":
            action = _activation(row, presented, current)
    try:
        return send(action), current, action
    except RuntimeError as exc:
        if (method != "activate" or action["action"] != "press"
                or str(exc) not in ("action[0]: ax_press_unsupported", "ax_press_unsupported") or not presented.image
                or not row["rect"] or row["role"] not in (
                    "StaticText", "Cell", "Row", "Button", "Link", "Image", "MenuItem")):
            raise
    x, y, width, height = row["rect"]
    if width <= 0 or height <= 0:
        raise ValueError("控件没有可点击区域")
    click = dict(action="click", x=x + width // 2, y=y + height // 2)
    current = capture()
    _verify_pointer(click, presented, current)
    return send(click), current, click


class _Controls:
    def _node(self, w, index):
        rows = self._tables.get(w, ())
        if not isinstance(index, int) or not 0 <= index < len(rows) or rows[index]["disabled"]:
            raise ValueError("控件不存在或不可用，请重新观察")
        return rows[index]["id"]

    async def click(self, w, index):
        """Activate a control by its current index."""
        return await self._send(w, dict(action="activate", node=self._node(w, index)))

    async def press(self, w, index):
        return await self._send(w, dict(action="press", node=self._node(w, index)))

    async def focus(self, w, index):
        return await self._send(w, dict(action="focus", node=self._node(w, index)))

    async def click_at(self, w, x, y, count=1, button="left", modifiers=None):
        """Click in screenshot pixels."""
        return await self._send(w, dict(action="click", x=x, y=y, count=count,
                                        button=button, modifiers=modifiers or []))

    async def move(self, w, x, y):
        """For hover-routed editors like Blender, move into the intended area before typing."""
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
        _native.refresh_keyboard_layout()
        key = {"return": "enter", "esc": "escape"}.get(key.lower(), key.lower())
        return await self._send(w, dict(action="key", key="+".join([*(modifiers or []), key])))


class _Computer(_Controls):
    """Persistent desktop tool. Observe again after a UI change."""

    def __init__(self):
        self._tables = {}
        self._observations = {}
        self._inputs = {}

    async def windows(self, query=""):
        return [_Window(v["pid"], v["id"], v["app"], v["title"], v.get("process_start")) for v in _native.windows()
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
        self._observations.pop(w, None)
        self._inputs.pop(w, None)
        obs = self._capture(w, screenshot, query, limit)
        print(obs.title)
        if tree:
            print(_format_table(obs.rows) or "(empty tree)")
            if obs.truncated:
                print("(truncated)")
            self._tables[w] = obs.rows
        if screenshot:
            emit_image(obs.image["png"])
        self._observations[w] = (obs, query, limit)

    def _capture(self, w, screenshot, query, limit):
        started = _now()
        image = _native.screenshot(w.id) if screenshot else None
        return _observation(w, _native.tree(w.id), image, started, query, limit)

    async def tree(self, w, query=None, limit=150):
        await self.observe(w, query=query, limit=limit, screenshot=False)

    async def screenshot(self, w):
        await self.observe(w, tree=False)

    async def _send(self, w, action):
        obs, query, limit = self._observations.pop(w, (None, "", 150))
        self._tables.pop(w, None)
        if action["action"] in _POINTER and not (obs and obs.image):
            raise ValueError("请先获取目标窗口截图")
        previous, last = self._inputs.pop(w, (obs, None))
        if previous is None:
            previous = self._capture(w, False, query, limit)
        frame = obs.image["frame"] if obs and obs.image else None
        result, current, sent = _dispatch(
            action, obs, previous, last,
            lambda: self._capture(w, bool(frame), query, limit),
            lambda a: _native.act(w.id, a, frame=frame))
        # Never retain the previously typed text for follow-up focus checks.
        self._inputs[w] = (current._replace(image=None), {k: v for k, v in sent.items() if k != "text"})
        return result


cu = _Computer()
