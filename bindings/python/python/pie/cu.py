"""Local, synchronous desktop API backed by pie-cu. Window and node IDs are opaque."""
from __future__ import annotations

from typing import Any
from . import _pie_rs as _rs

status = _rs._cu_status
windows = _rs._cu_windows
refresh_keyboard_layout = _rs._cu_refresh_layout
input_focus = getattr(_rs, "_cu_input_focus", None)
input_stamp = getattr(_rs, "_cu_input_stamp", None)
window_class = getattr(_rs, "_cu_window_class", None)
activate_window = getattr(_rs, "_cu_activate_window", None)
foreground_act = getattr(_rs, "_cu_foreground_act", None)
privacy_masks = getattr(_rs, "_cu_privacy_masks", None)


class Cursor:
    """Display-only cursor in desktop coordinates. Never sends input."""

    def __init__(self):
        from concurrent.futures import ThreadPoolExecutor
        import subprocess
        import sys

        if not hasattr(_rs, "_cu_cursor_run"):
            raise NotImplementedError("cursor_unavailable")
        # AppKit needs a main thread. Both platforms use the same helper
        # with a private pipe, so closing the host also removes the overlay.
        self._worker = subprocess.Popen(
            [sys.executable, "-c", "from pie import _pie_rs; _pie_rs._cu_cursor_run()"],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
            creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
            text=True, bufsize=1)
        with ThreadPoolExecutor(max_workers=1) as pool:
            try:
                line = pool.submit(self._worker.stdout.readline).result(timeout=3)
                wid, x, y = map(int, line.split())
                if hasattr(_rs, "_cu_cursor_window"):
                    _rs._cu_cursor_window(wid)
                self.position = x, y
            except BaseException:
                self.close()
                raise

    def show(self, x: int, y: int, shape="arrow", action="observe") -> None:
        if shape not in ("arrow", "hand", "text", "busy") or action not in (
                "move", "drag", "click", "scroll", "observe"):
            raise ValueError("invalid_cursor_update")
        self._worker.stdin.write(f"{int(x)} {int(y)} {shape} {action}\n")
        self.position = x, y

    def close(self) -> None:
        import subprocess
        self._worker.stdin.close()
        try:
            self._worker.wait(timeout=.5)
        except subprocess.TimeoutExpired:
            self._worker.kill()
            self._worker.wait()
        self._worker.stdout.close()
        if hasattr(_rs, "_cu_cursor_window"):
            _rs._cu_cursor_window(0)

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.close()


def desktop_layout(binding: tuple[int, int] | None = None, *, app: str | None = None) -> dict:
    """Primary display or private (pid, process_start) crop, with front-to-back windows."""
    return _rs._cu_layout(binding, app) if app is not None else _rs._cu_layout(binding)


def application(name: str) -> dict | None:
    """Resolve an application name to native identity and open windows."""
    resolve = getattr(_rs, "_cu_application", None)
    return resolve(name) if resolve else None


def launch(name: str) -> None:
    """Request background launch of an application by name."""
    _rs._cu_launch(name)


def compose_windows(bounds: dict, layers: list[tuple[dict, bytes]], width: int):
    """Composite only the supplied window images on black in desktop coordinates."""
    return _rs._cu_compose(bounds, layers, width)


def map_pointer(image: dict, action: dict) -> dict:
    """Map screenshot coordinates to desktop units."""
    return _rs._cu_map(image["window"]["bounds"], [image["width"], image["height"]], action)


def editor_focus_at(window: dict, x: int, y: int) -> bool | None:
    """Check native editor focus at a desktop point. None requires a full tree check."""
    check = getattr(_rs, "_cu_editor_focus_at", None)
    return check(window, x, y) if check else None


def desktop_act(window: dict, action: dict, *, private: bool = False) -> dict:
    """Recheck a layout window and post a background action in desktop units."""
    return Control().desktop_act(window, action, private=private)


def tree(window: str, depth: int = 32) -> dict[str, Any]:
    return _rs._cu_tree(window, depth)


def screenshot(window: str, width: int | None = None) -> dict[str, Any]:
    """Return PNG bytes, width, height, window and a frame token for act()."""
    return _rs._cu_screenshot(window, width)


def mask_protected(snapshot: dict, image: dict) -> dict:
    """Return a shareable copy without pixels belonging to known secure fields."""
    if image["window"] != snapshot["window"]:
        raise RuntimeError("frame_window_mismatch")
    fields = [n.get("bounds") for n in snapshot["nodes"] if n.get("protected")]
    if not fields:
        return image
    if not all(fields):
        raise RuntimeError("protected_bounds_unavailable")
    png = _rs._cu_mask_png(image["png"], snapshot["window"]["bounds"], fields)
    return dict(image, png=png)


def same_target(action: dict, before: bytes, after: bytes) -> bool:
    """Compare the local PNG pixels along a pointer action's path."""
    return _rs._cu_same_target(action, before, after)


def act(window: str | None, action: dict | list[dict], *, background: bool = True,
        frame: str | None = None) -> dict | list[dict]:
    """Use desktop units unless frame is supplied. A batch stops on the first error."""
    return Control(background=background).act(window, action, frame=frame)


class Control:
    """Independent input state. No capture worker or global cursor required."""

    def __init__(self, *, background: bool = True):
        self._control = _rs._CuControl(background)

    @property
    def pointer(self) -> tuple[int, int] | None:
        """Last successfully posted pointer position in desktop units."""
        return self._control.pointer

    @property
    def editor_window(self) -> str | None:
        """Window of the last native editor click, rechecked before delivery."""
        return self._control.editor_window

    def act(self, window: str | None, action: dict | list[dict], *,
            frame: str | None = None) -> dict | list[dict]:
        single = isinstance(action, dict)
        receipts = self._control.act(window, [action] if single else action, frame)
        return receipts[0] if single else receipts

    def desktop_act(self, window: dict, action: dict, *, private: bool = False) -> dict:
        return self._control.desktop_act(window, action, private)


def open(target: str) -> dict:
    """Launch an application or open an existing directory. May activate a window."""
    return act(None, {"action": "open", "target": target}, background=False)


def wait(ms: int) -> dict:
    return act(None, {"action": "wait", "ms": ms}, background=False)


class Session:
    """Persistent window capture. Pointer coordinates are screenshot pixels.

    Input is background-only. Reattach after resizing the window.
    """
    def __init__(self, window: str, width: int | None = None):
        self._stream = _rs._CuSession(window, width)

    def __enter__(self) -> Session:
        return self

    def __exit__(self, *exc) -> None:
        self.close()

    def close(self) -> None:
        self._stream.close()

    @property
    def pointer(self) -> tuple[int, int] | None:
        """Last posted position in desktop units, like Control.pointer."""
        return self._stream.pointer

    @property
    def editor_window(self) -> str | None:
        return self._stream.editor_window

    def window(self) -> dict:
        return self._stream.window()

    def tree(self, depth: int = 32) -> dict:
        return self._stream.tree(depth)

    def screenshot(self, after: int = 0, wait_ms: int = 0) -> dict:
        """Read the latest frame, raising RuntimeError('frame_timeout') if seq <= after."""
        return self._stream.screenshot(after, wait_ms)

    def act(self, action: dict | list[dict]) -> dict | list[dict]:
        if isinstance(action, dict):
            return self._stream.act([action])[0]
        return self._stream.act(action)

    def press(self, node: str) -> dict:
        return self.act(dict(action="press", node=node))

    def focus(self, node: str) -> dict:
        return self.act(dict(action="focus", node=node))

    def move(self, x: int, y: int) -> dict:
        return self.act(dict(action="move", x=x, y=y))

    def click(self, x: int, y: int, *, button: str = "left", count: int = 1, modifiers=()) -> dict:
        return self.act(dict(action="click", x=x, y=y, button=button, count=count, modifiers=modifiers))

    def drag(self, x1: int, y1: int, x2: int, y2: int, *, modifiers=()) -> dict:
        return self.act(dict(action="drag", x1=x1, y1=y1, x2=x2, y2=y2, modifiers=modifiers))

    def scroll(self, x: int, y: int, *, dx: int = 0, dy: int = 0) -> dict:
        return self.act(dict(action="scroll", x=x, y=y, dx=dx, dy=dy))

    def key(self, key: str) -> dict:
        return self.act(dict(action="key", key=key))

    def type_text(self, text: str) -> dict:
        return self.act(dict(action="type", text=text))

    def wait(self, ms: int) -> dict:
        return self.act(dict(action="wait", ms=ms))


def attach(window: str, width: int | None = None) -> Session:
    return Session(window, width)


def compact_tree(snapshot: dict, width: int | None = None, height: int | None = None,
                 *, limit: int = 150, query: str = "") -> dict[str, Any]:
    """Select visible controls, retaining their IDs and window-local [x,y,w,h].

    Pass screenshot dimensions for pixel coordinates. Prioritize focus and
    interactive controls on overflow, preserving tree order in the final list.
    """
    if limit < 1:
        raise ValueError("limit must be positive")
    bounds = snapshot["window"]["bounds"]
    bw, bh = bounds["width"], bounds["height"]
    sx, sy = (width or bw) / bw, (height or bh) / bh
    candidates = []
    chrome = set()
    word_editors = {}
    for node in snapshot["nodes"]:
        # Outlook exposes a second, non-focusable Edit covering the Word
        # document. The document HWND owns the actual keyboard focus.
        if node.get("subrole") == "WordDocument":
            word_editors[node["id"]] = node.get("bounds")
        if (node["role"] == "UIATextField" and node.get("bounds")
                and node["bounds"] == word_editors.get(node.get("parent"))
                and not node.get("focused") and not node.get("protected")):
            continue
        # Native snapshots are in parent-first order. Keep app menus, omit
        # only the system title bar and its descendants from the model table.
        if node["role"] == "UIATitleBar" or node.get("parent") in chrome:
            chrome.add(node["id"])
            continue
        if (node.get("depth") == 0 and node["role"] not in ("AXSheet", "AXTextField")) or node.get("subrole") in (
            "AXCloseButton", "AXMinimizeButton", "AXZoomButton", "AXFullScreenButton",
        ):
            continue
        role = node["role"].removeprefix("AX").removeprefix("UIA")
        kind = role.casefold()
        if kind in ("application", "window"):
            continue
        focused = bool(node.get("focused"))
        protected = node.get("protected")
        parts = [] if protected else [node.get("name"), node.get("value")]
        label = " ".join(dict.fromkeys(" ".join(str(v).split()) for v in parts if v))[:200]
        if protected:
            label = "[protected]"
        if (kind == "statictext" and node.get("depth") == 1
                and label == snapshot["window"].get("title")):
            continue
        if query.casefold() not in f"{role} {label}".casefold():
            continue
        passive = kind in ("group", "pane", "scrollarea", "splitgroup", "layoutarea",
                           "statictext", "text", "generic", "unknown", "image")
        if passive and not (label or focused):
            continue
        rect = None
        box = node.get("bounds")
        if box:
            x, y = box["x"] - bounds["x"], box["y"] - bounds["y"]
            x2, y2 = min(bw, x + box["width"]), min(bh, y + box["height"])
            x, y = max(0, x), max(0, y)
            if x2 <= x or y2 <= y:
                continue
            rect = [round(x*sx), round(y*sy), round((x2-x)*sx), round((y2-y)*sy)]
        disabled = bool(protected) or node.get("enabled") is False
        rank = 0 if focused else 2 if passive or disabled else 1
        candidates.append((rank, dict(id=node["id"], role=role, label=label,
                                      rect=rect, focused=focused, disabled=disabled)))
    truncated = snapshot["truncated"] or len(candidates) > limit
    if len(candidates) > limit:
        keep = sorted(range(len(candidates)), key=lambda i: candidates[i][0])[:limit]
        candidates = [candidates[i] for i in sorted(keep)]
    return {"nodes": [row for _, row in candidates], "truncated": truncated}
