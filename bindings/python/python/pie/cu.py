"""Local, synchronous desktop API backed by pie-cu. Window and node IDs are opaque."""
from __future__ import annotations

from typing import Any, NamedTuple
from . import _pie_rs as _rs

status = _rs._cu_status
windows = _rs._cu_windows
refresh_keyboard_layout = _rs._cu_refresh_layout
input_focus = getattr(_rs, "_cu_input_focus", None)
input_stamp = getattr(_rs, "_cu_input_stamp", None)
window_class = getattr(_rs, "_cu_window_class", None)
activate_window = getattr(_rs, "_cu_activate_window", None)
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


def extension():
    """Build a named Registry with the cu tool and six structured MCP exports."""
    return _rs._cu_extension()


def installed() -> list[str]:
    """Discover applications in the platform catalog without launching them."""
    return _rs._cu_installed()


def apps() -> list[str]:
    """Applications with visible windows, in stacking order."""
    return list(dict.fromkeys(w["app"] for w in windows()))


def displays() -> list[dict]:
    """Display capture sources currently supported by the backend (primary only)."""
    return [desktop_layout()["surface"]]


def tree(window: str, depth: int = 32) -> dict[str, Any]:
    return _rs._cu_tree(window, depth)


def screenshot(window: str, width: int | None = None) -> dict[str, Any]:
    """Return PNG bytes, width, height, window and a frame token for act()."""
    return _rs._cu_screenshot(window, width)


def secure_fields(snapshot: dict) -> list[dict]:
    """Check live focus independently of the bounded list of AX/UIA controls."""
    fields = [n.get("bounds") for n in snapshot["nodes"] if n.get("protected")
              or "AXSecureTextField" in (n.get("role"), n.get("subrole"))]
    if any(not r or r["width"] <= 0 or r["height"] <= 0 for r in fields):
        raise RuntimeError("protected_bounds_unavailable")
    window = snapshot["window"]
    if not window.get("id") or not window.get("pid"):
        raise RuntimeError("privacy_window_unavailable")
    for r in _rs._cu_secure_fields(window, snapshot.get("truncated", False)):
        if r not in fields:
            fields.append(r)
    return fields


def mask(image: dict, fields: list[dict]) -> dict:
    """Apply already verified desktop-space masks to an image or composite."""
    if not fields:
        return image
    png = _rs._cu_mask_png(image["png"], image["window"]["bounds"], fields)
    return dict(image, png=png)


def mask_protected(snapshot: dict, image: dict) -> dict:
    """Withhold the frame if the live focus or redaction scan is ambiguous."""
    if image["window"] != snapshot["window"]:
        raise RuntimeError("frame_window_mismatch")
    return mask(image, secure_fields(snapshot))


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

    def act(self, window: str | dict | Capture | None, action: dict | list[dict], *,
            frame: str | None = None, private: bool = False) -> dict | list[dict]:
        """A window ID uses desktop units, a Capture uses pixels, a layout row checks occlusion."""
        single = isinstance(action, dict)
        target = window._stream if isinstance(window, Capture) else window
        receipts = self._control.act(target, [action] if single else action, frame, private)
        return receipts[0] if single else receipts

    def move(self, window, x: int, y: int) -> dict:
        return self.act(window, dict(action="move", x=x, y=y))

    def click(self, window, x=None, y=None, *, element: Element | None = None,
              button="left", count=1, modifiers=()) -> dict:
        action = dict(action="click", button=button, count=count, modifiers=modifiers)
        if element is not None:
            if x is not None or y is not None:
                raise ValueError("ambiguous_target")
            window = element.target(window)
            x, y = element.center(desktop=True)
            action["node"] = element.node
        return self.act(window, dict(action, x=x, y=y))

    def type(self, window, text: str, *, element: Element | None = None, x=None, y=None) -> dict:
        """Optionally select a field. A targeted write requires confirmed focus."""
        if not text or "\0" in text or len(text.encode("utf-8")) > 4096:
            raise ValueError("invalid_text")
        write = dict(action="type", text=text)
        if element is not None:
            if x is not None or y is not None:
                raise ValueError("ambiguous_target")
            window = element.target(window)
            if not element.editable:
                raise ValueError("not_editable")
            write["node"] = element.node
            if element.focused:
                return self.act(window, write)
            x, y = element.center(desktop=True)
        if x is None and y is None:
            return self.act(window, write)
        if type(x) is not int or type(y) is not int:
            raise ValueError("invalid_point")
        click = dict(action="click", x=x, y=y)
        if element:
            click["node"] = element.node
        return self.act(window, [click, write])[-1]

    def key(self, window, key: str) -> dict:
        return self.act(window, dict(action="key", key=key))

    def drag(self, window, x1, y1, x2, y2, *, modifiers=()) -> dict:
        return self.act(window, dict(action="drag", x1=x1, y1=y1, x2=x2, y2=y2, modifiers=modifiers))

    def scroll(self, window, x, y, *, dx=0, dy=0) -> dict:
        return self.act(window, dict(action="scroll", x=x, y=y, dx=dx, dy=dy))


def open(target: str) -> dict:
    """Launch an application or open an existing directory. May activate a window."""
    return act(None, {"action": "open", "target": target}, background=False)


def wait(ms: int) -> dict:
    return act(None, {"action": "wait", "ms": ms}, background=False)


class Capture:
    """Persistent, read-only window capture. Reopen after resizing."""

    def __init__(self, window: str, width: int | None = None):
        self._stream = _rs._CuCapture(window, width)

    def __enter__(self) -> Capture:
        return self

    def __exit__(self, *exc) -> None:
        self.close()

    def close(self) -> None:
        self._stream.close()

    def window(self) -> dict:
        return self._stream.window()

    def tree(self, depth: int = 32) -> dict:
        return self._stream.tree(depth)

    def read(self, after: int = 0, wait_ms: int = 0) -> dict:
        """Read a frame newer than after, or raise RuntimeError('frame_timeout')."""
        return self._stream.read(after, wait_ms)


def capture(window: str, width: int | None = None) -> Capture:
    return Capture(window, width)


def compact_tree(snapshot: dict, width: int | None = None, height: int | None = None,
                 *, limit: int = 150, query: str = "") -> dict[str, Any]:
    """Project visible controls into window-local units or screenshot pixels."""
    bounds = snapshot["window"]["bounds"]
    if limit < 1:
        raise ValueError("limit must be positive")
    pixels = width or bounds["width"], height or bounds["height"]
    return _rs._cu_compact(snapshot, pixels, limit, query)


class Element(NamedTuple):
    id: str
    window: dict
    node: str
    role: str
    label: str
    rect: tuple[int, int, int, int] | None
    focused: bool
    disabled: bool
    layer: str | None = None
    ancestor: str = ""
    dialog: str = ""
    value: str = ""
    placeholder: str = ""
    help: str = ""
    covered: bool = False

    def center(self, *, desktop=False):
        if not self.rect or min(self.rect[2:]) <= 0:
            raise ValueError("element_bounds_unavailable")
        x, y, w, h = self.rect
        if desktop:
            x += self.window["bounds"]["x"]
            y += self.window["bounds"]["y"]
        return x + w // 2, y + h // 2

    @property
    def editable(self):
        return self.role in ("TextField", "TextArea", "SearchField", "ComboBox", "WebArea", "Document")

    def target(self, window):
        if window != self.window["id"] and window != self.window:
            raise ValueError("element_window_mismatch")
        if self.disabled:
            raise ValueError("disabled_node")
        return self.window


class Snapshot:
    """One published table. Sampling alone does not issue or invalidate IDs."""

    def __init__(self, window, rows, *, image=None, truncated=False, owners=None):
        self.id = _rs._cu_snapshot()
        self.window = window
        self.image = image
        self.truncated = truncated
        self._elements = tuple(
            Element(f"{self.id}:{i}", owners[i] if owners is not None else window,
                    row["id"], row["role"], row["label"], tuple(row["rect"]) if row["rect"] else None,
                    row["focused"], row["disabled"], row.get("layer"), row.get("ancestor", ""),
                    row.get("dialog", ""), row.get("value", ""), row.get("placeholder", ""),
                    row.get("help", ""), row.get("covered", False)) for i, row in enumerate(rows))

    def table(self) -> tuple[Element, ...]:
        return self._elements

    def __getitem__(self, ref: int | str) -> Element:
        if isinstance(ref, str):
            prefix, sep, index = ref.partition(":")
            if not sep or not index.isascii() or not index.isdecimal() or (len(index)>1 and index[0]=="0"):
                raise ValueError("invalid_element")
            if prefix != self.id:
                raise ValueError("stale_element")
            ref = int(index)
        if type(ref) is not int or not 0 <= ref < len(self._elements):
            raise ValueError("unknown_element")
        return self._elements[ref]


def observe(window: str, *, image: bool = True, query: str = "", limit: int = 150) -> Snapshot:
    """Read one window. Element rectangles and screenshot pixels share a local origin."""
    shot = screenshot(window) if image else None
    raw = tree(window)
    if shot:
        shot = mask_protected(raw, shot)
    table = compact_tree(raw, limit=limit, query=query)
    return Snapshot(raw["window"], table["nodes"], image=shot, truncated=table["truncated"])
