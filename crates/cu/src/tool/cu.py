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


def _ref(window):
    return _Window(window["pid"], window["id"], window["app"], window["title"], window.get("process_start"))


def _app_name(name):
    name = name.strip().casefold().removesuffix(".app").removesuffix(".exe")
    return {"访达": "finder", "訪達": "finder", "文本编辑": "textedit",
            "邮件": "mail", "郵件": "mail",
            "计算器": "calculator", "計算機": "calculator", "备忘录": "notes",
            "预览": "preview", "预覽": "preview"}.get(name, name)


async def _find_or_launch(name, find, launch):
    # A Windows starter may show a temporary window before handing off.
    # See Freefall's clients/windows/src/launch.rs, find_or_open.
    # Older bindings may only support enumeration by process name.
    resolve = getattr(_native, "application", None)
    info = resolve(name) if resolve else None
    window = find(info)
    if window:
        return window
    launch(name)
    deadline = _now() + (20 if info is not None else 12)
    previous = None
    while _now() < deadline:
        await _aio.sleep(.2)
        window = find(resolve(name) if resolve else None)
        identity = (window.id, window.process_start) if window else None
        if window and (info is None or identity == previous):
            return window
        previous = identity
    raise RuntimeError(f"等待 {name} 窗口超时，请检查应用后重试")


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
        if r.get("layer"):
            fields.append(f'(in open {r["layer"]})')
        if r.get("covered"):
            fields.append("covered")
        for key in ("ancestor", "dialog", "help"):
            if r.get(key) and r[key] != r["label"]:
                fields.append(f'{key}={r[key][:120]!r}')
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
    editor: bool
    protected: bool
    app_is_finder: bool
    scene: object = None
    uia: bool = False
    window: dict = None
    cursor_regions: tuple = ()
    focus_key: str = None
    snapshot: object = None
    menu: tuple = ()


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


def _menu(nodes):
    menu = tuple((n["id"], n.get("name"), n.get("bounds"), n.get("focused"))
                 for n in nodes if n["role"] in ("AXMenu", "AXMenuItem", "UIAMenu", "UIAMenuItem")
                 and not n.get("offscreen") and not n.get("protected"))
    if not any(n["role"] in ("AXMenu", "UIAMenu") and not n.get("offscreen") for n in nodes):
        menu = ()
    return menu


def _observation(w, snapshot, image, started, query="", limit=150, *, surface=None, image_hash=None,
                 table_image=None):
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
    rows, truncated = _table(table, table_image or image, query, limit)
    busy = any(n["role"].casefold() in ("axprogressindicator", "uiaprogressindicator", "progressbar", "axbusyindicator")
               for n in nodes)
    sheet = bool(nodes and nodes[0]["role"] == "AXSheet")
    # Keep focus from the full snapshot even if a query or the table cap hid it.
    menu = _menu(nodes)
    focused = [n for n in nodes if n.get("focused")]
    fields = [n for n in focused if n["role"].removeprefix("AX").removeprefix("UIA") in _EDITABLE]
    protected = any(n.get("protected") for n in focused)
    selected = [n for n in focused if n["role"] in ("AXMenuItem", "UIAMenuItem")]
    owners = (selected if menu else fields) or focused
    focus = tuple(n["id"] for n in owners)
    focus_key = owners[0].get("focus_key") if len(owners) == 1 else None
    # Canvas apps may expose only the window as focused. Its tree path can
    # change on every title update. Retain exact IDs for child controls.
    if (len(focused) == 1 and focused[0] is nodes[0] and nodes[0]["role"] in ("AXWindow", "UIAWindow")
            and nodes[0].get("depth") == 0 and nodes[0].get("name") == window["title"]):
        root = nodes[0]
        focus = ((w.id, w.process_start, root.get("subrole"), root.get("bounds")),)
    editor = bool(nodes and nodes[0]["role"] == "AXTextField" and nodes[0].get("depth") == 0)
    fingerprint = (window["title"], window["bounds"], rows, sheet, menu, focus_key or focus, protected, image_hash)
    # Keep desktop-space geometry even for editors omitted from the model's
    # compact table. Do not retain their text or send it to the overlay.
    regions = tuple((n["bounds"], role) for n in nodes
                    if n.get("bounds") and n.get("enabled") is not False
                    and (role := n["role"].removeprefix("UIA").removeprefix("AX")) in
                    (*_EDITABLE, "Link", "Button", "ProgressBar", "ProgressIndicator"))
    return _Frame(started, window["title"], rows, truncated, image, fingerprint,
                  busy, sheet, focus, editor, protected, w.app in ("Finder", "访达", "訪達"),
                  uia=bool(nodes and nodes[0]["role"].startswith("UIA")), window=window,
                  cursor_regions=regions, focus_key=focus_key, menu=menu)


def _same_control(row, other):
    return (row["id"] == other["id"] and row["role"] == other["role"]
            and row["rect"] == other["rect"] and not other["disabled"]
            and (row["role"] in _EDITABLE or row["label"] == other["label"]))


def _same_window(before, after):
    # Titles are presentation state. Keep owner, HWND and geometry exact.
    return before == after or dict(before, title=after["title"]) == after


def _pointer_window(before, windows):
    for window in windows:
        if _same_window(before, window):
            return window
    raise ValueError("目标窗口已变化，请重新观察")


def _verify_pointer(action, old):
    if not old.image:
        raise ValueError("纯控件树模式不能使用截图坐标")
    if old.sheet:
        raise ValueError("附属面板已打开，请使用键盘或面板控件")
    if old.menu and action["action"] == "click":
        # Hover can change the highlighted row. Recheck identities, text and geometry.
        current = _native.tree(old.window["id"])
        if (not _same_window(old.window, current["window"])
                or [r[:3] for r in old.menu] != [r[:3] for r in _menu(current["nodes"])]):
            raise ValueError("菜单内容已变化，请重新观察")
    for suffix in ("1", "2") if action["action"] == "drag" else ("",):
        x, y = action["x" + suffix], action["y" + suffix]
        if not (0 <= x < old.image["width"] and 0 <= y < old.image["height"]):
            raise ValueError("坐标不在截图范围内")


def _check_input(current, previous, last, action, control=None):
    if previous.menu != current.menu:
        raise ValueError("菜单或选中项已变化，请重新观察")
    if current.menu and action["action"] == "type":
        raise ValueError("菜单已打开，已跳过文本输入")
    if action.get("node") and action["node"] not in current.focus:
        raise ValueError("input_target_changed")
    if current.protected:
        raise ValueError("焦点位于受保护控件，已跳过输入")
    if previous.window and current.window and not _same_window(previous.window, current.window):
        raise ValueError("目标窗口已变化，已停止后续输入")
    # The native controller pins a direct editor, re-hit-tests the click and
    # rejects a conflicting focus. Virtual fields still need the tree checks.
    if (control and action["action"] == "type" and current.window and not current.sheet
            and control.editor_window == current.window["id"]):
        return
    # Finder resizes the standalone rename editor as its value grows.
    # Native routing independently verifies its identity and owning window.
    if last and last["action"] == "type" and previous.editor and current.editor and current.focus:
        return
    if last and last["action"] == "click":
        if (last.get("button", "left") == "left"
                and previous.image and previous.window and current.window and not current.sheet
                and hasattr(_native, "editor_focus_at") and (current.uia or not current.rows)):
            # Use the original screenshot mapping even if a popup has moved
            # the app crop. Only a native editor can confirm a missing UIA hit.
            point = _native.map_pointer(previous.image, dict(action="move", x=last["x"], y=last["y"]))
            matched = _native.editor_focus_at(current.window, point["x"], point["y"])
            if matched is False:
                raise ValueError("点击位置与实际输入焦点不符，已跳过输入")
            if matched and not current.focus:
                return
        x, y = last["x"], last["y"]
        before = _controls_at(previous.rows, x, y)
        after = _controls_at(current.rows, x, y)
        # A click can be delivered without moving focus. Never let that
        # redirect a draft from an AXWebArea into the previous subject field.
        # A nested native editor takes precedence over its web container.
        native = any(r["role"] in _EDITABLE for r in before + after)
        web = any(r["role"] in ("WebArea", "Document") for r in before + after)
        if native or web:
            roles = _EDITABLE if native else ("WebArea", "Document")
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
    same_focus = (previous.focus_key == current.focus_key if previous.focus_key and current.focus_key
                  else previous.focus == current.focus)
    if previous.sheet != current.sheet or not same_focus:
        raise ValueError("输入焦点已变化，已跳过输入，请重新观察")


def _pointer_frame(action, presented):
    _verify_pointer(action, presented)
    window = _pointer_window(presented.window, _native.windows())
    return presented._replace(window=window, title=window["title"])


class _Controls:
    async def click(self, w, *, element=None):
        if element is None:
            return await self._send(w, dict(action="click"))
        item = self._element(w, element)
        x, y = item.center()
        return await self._send(w, dict(action="click", x=x, y=y, node=item.node))

    def _element(self, w, ref):
        frame = self._frame(w)
        if not frame or not frame.snapshot:
            raise ValueError("observe_required")
        item = frame.snapshot[ref]
        if item.disabled:
            raise ValueError("disabled_node")
        if not frame.image:
            raise ValueError("纯控件树模式不能使用截图坐标")
        if frame.scene:
            x, y = item.center()
            hit = frame.scene.target(dict(action="click", x=x, y=y), frame.image)
            if hit != item.window["id"]:
                raise ValueError("point_obscured")
        elif item.window["id"] != w.id:
            raise ValueError("element_window_mismatch")
        return item

    async def move(self, w, x, y):
        """For hover-routed editors like Blender, move into the intended area before typing."""
        return await self._send(w, dict(action="move", x=x, y=y))

    @staticmethod
    def _scroll(direction, amount):
        """Scroll up, down, left or right by 1–50 lines."""
        if not 1 <= amount <= 50:
            raise ValueError("滚动行数须在 1–50 之间")
        dx, dy = {"up": (0, amount), "down": (0, -amount),
                  "left": (-amount, 0), "right": (amount, 0)}[direction]
        return dict(action="scroll", dx=dx, dy=dy)

    async def wait(self, ms):
        if not 0 <= ms <= 10000:
            raise ValueError("等待时间须在 0–10000 ms 之间")
        await _aio.sleep(ms / 1000)

    async def type(self, w, text, *, element=None, x=None, y=None):
        size = len(text.encode("utf-8"))
        if size > 4096:
            raise ValueError(f"cu.type 单次上限为 4096 个 UTF-8 字节，本次 {size} 字节，未投递")
        if not text or "\0" in text:
            raise ValueError("invalid_text")
        action = dict(action="type", text=text)
        if element is not None:
            if x is not None or y is not None:
                raise ValueError("ambiguous_target")
            item = self._element(w, element)
            if not item.editable:
                raise ValueError("not_editable")
            action["node"] = item.node
            if not item.focused or not w or item.window["id"] != w.id:
                await _Controls.click(self, w, element=element)
        elif x is not None or y is not None:
            if type(x) is not int or type(y) is not int:
                raise ValueError("invalid_point")
            await _Controls.move(self, w, x, y)
            await _Controls.click(self, w)
        return await self._send(w, action)

    async def key(self, w, key, modifiers=None):
        _native.refresh_keyboard_layout()
        key = {"return": "enter", "esc": "escape"}.get(key.lower(), key.lower())
        return await self._send(w, dict(action="key", key="+".join([*(modifiers or []), key])))


class _Computer(_Controls):
    """Persistent desktop tool. Observe again after a UI change."""

    def __init__(self):
        self._control = _native.Control()
        self._observations = {}
        self._inputs = {}
        self._moved = None

    async def drag(self, w, x1, y1, x2, y2, modifiers=None):
        return await self._send(w, dict(action="drag", x1=x1, y1=y1, x2=x2, y2=y2,
                                        modifiers=modifiers or []))

    async def scroll(self, w, x, y, direction, amount=3):
        return await self._send(w, dict(self._scroll(direction, amount), x=x, y=y))

    async def windows(self, query=""):
        return [_Window(v["pid"], v["id"], v["app"], v["title"], v.get("process_start")) for v in _native.windows()
                if query.casefold() in (v["app"] + " " + v["title"]).casefold()]

    async def open(self, name):
        """Select the unique window of an app or launch it by name."""
        self._control = _native.Control()
        self._observations.clear()
        self._inputs.clear()
        self._moved = None

        def find(info):
            rows = info["windows"] if info is not None else [
                v for v in _native.windows() if _app_name(v["app"]) == _app_name(name)]
            if len(rows) > 1:
                raise ValueError("匹配到多个窗口，请通过窗口列表选择具体窗口")
            return _ref(rows[0]) if rows else None

        return await _find_or_launch(name, find, _native.open)

    async def observe(self, w, *, tree=True, screenshot=True, query=None, limit=150):
        """Print the indexed tree and/or emit a screenshot."""
        if not (tree or screenshot):
            raise ValueError("请选择控件树或截图")
        self._moved = None
        self._observations.pop(w, None)
        self._inputs.pop(w, None)
        obs = self._capture(w, screenshot, query, limit)
        print(obs.title)
        if tree:
            obs = obs._replace(snapshot=_native.Snapshot(obs.window, obs.rows, truncated=obs.truncated))
            print("snapshot", obs.snapshot.id)
            print(_format_table(obs.rows) or "(empty tree)")
            if obs.truncated:
                print("(truncated)")
        if screenshot:
            emit_image(obs.image["png"])
        self._observations[w] = (obs, query, limit)

    def _frame(self, w):
        return self._observations.get(w, (None,))[0]

    def _capture(self, w, screenshot, query, limit):
        started = _now()
        image = _native.screenshot(w.id) if screenshot else None
        return _observation(w, _native.tree(w.id), image, started, query, limit)

    async def tree(self, w, query=None, limit=150):
        await self.observe(w, query=query, limit=limit, screenshot=False)

    async def screenshot(self, w):
        await self.observe(w, tree=False)

    async def _send(self, w, action):
        moved, self._moved = self._moved, None
        if action["action"] == "click" and "node" not in action:
            if not moved or moved[0] != w:
                raise ValueError("请先在目标窗口执行 await cu.move(w, x, y)")
            _, x, y, obs, query, limit = moved
            action = dict(action="click", x=x, y=y)
        else:
            obs, query, limit = self._observations.pop(w, (None, "", 150))
        if action["action"] in _POINTER and not (obs and obs.image):
            raise ValueError("请先获取目标窗口截图")
        previous, last = self._inputs.pop(w, (obs, None))
        if previous is None:
            previous = self._capture(w, False, query, limit)
        frame = obs.image["frame"] if obs and obs.image else None
        if action["action"] in _POINTER:
            current = _pointer_frame(action, obs)
        else:
            current = self._capture(w, False, query, limit)
            _check_input(current, previous, last, action, self._control)
        result = self._control.act(w.id, action, frame=frame)
        if action["action"] == "move":
            self._moved = (w, action["x"], action["y"], current, query, limit)
        # Never retain the previously typed text for follow-up focus checks.
        self._inputs[w] = (current._replace(image=None), {k: v for k, v in action.items() if k != "text"})
        return result


cu = _Computer()
