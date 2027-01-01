"""Desktop observation and input shared by Dive and the structured CU operations."""
from collections import deque as _deque
import os as _os
import threading as _threading
from concurrent.futures import ThreadPoolExecutor as _Pool, wait as _wait


# Sending input to the terminal running Dive can inject shell commands or
# interrupt Dive itself. A terminal must never become a keyboard target.
_TERMINALS = {"kaku", "terminal", "终端", "iterm", "iterm2", "ghostty", "warp", "kitty",
              "alacritty", "wezterm", "windows terminal", "windowsterminal", "powershell",
              "cmd", "pwsh", "conhost", "openconsole", "wt", "mintty", "wezterm-gui",
              "windowsterminalpreview", "powershell_ise", "wsl", "git-bash"}


def _unique(matches):
    if len(matches) != 1:
        raise ValueError(f"匹配到 {len(matches)} 个窗口，请用 --list-windows 查看，再用 --window 指定 ID")
    return matches[0]


class _Capture:
    """Own one stream. Only observation is retried, never input delivery."""

    def __init__(self, window, width):
        self.window = window
        self.width = width
        self.stream = _native.capture(window.id, width)
        self.delivery = _threading.Lock()
        self.image = None
        self.seq = 0
        self.verified = 0
        self.frame = None
        self.failed = None

    def read(self, verify=False):
        if self.failed:
            raise RuntimeError(self.failed)
        try:
            return self._read(verify)
        except RuntimeError as exc:
            if str(exc) == "window_minimized":
                self.image = None
                raise
            if str(exc) not in ("stream_suspended", "stream_unavailable"):
                raise
        # Give the original stream a chance to recover. A missing surface
        # invalidates the cached image even if the window is otherwise idle.
        self.image = None
        try:
            return self._read(False, wait_ms=400)
        except RuntimeError as exc:
            if str(exc) not in ("stream_suspended", "stream_unavailable", "frame_timeout"):
                raise
        # A fixed-window action may still be borrowing the stream on the
        # action thread. Never close it underneath an outstanding delivery.
        with self.delivery:
            return self._reopen()

    def act(self, control, action):
        with self.delivery:
            if self.failed:
                raise RuntimeError(self.failed)
            return control.act(self.stream, action)

    def _reopen(self):
        # Reopen once, only on the original window. A user stop, permission
        # failure, resize or closed window must not trigger another capture.
        try:
            self.stream.close()
            if not self.window.id.startswith("display:") and not any(v["id"] == self.window.id and v["pid"] == self.window.pid
                       and v["app"] == self.window.app and v.get("process_start") == self.window.process_start for v in _native.windows()):
                raise RuntimeError("window_not_found")
            self.stream = _native.capture(self.window.id, self.width)
            self.seq = 0
            return self._read(False, wait_ms=1000)
        except RuntimeError as exc:
            self.failed = f"无法恢复窗口采集 ({self.window.id})，{exc}"
            raise RuntimeError(self.failed) from exc

    def _read(self, verify, wait_ms=0):
        try:
            image = self.stream.read(after=self.seq, wait_ms=wait_ms)
            self.seq = image["seq"]
        except RuntimeError as exc:
            if str(exc) != "frame_timeout" or self.image is None:
                raise
            # Only idle sampling may reuse a cached image. A post-cell
            # observation needs fresh pixels even after a recent read.
            age = _now() - self.verified
            if not verify and age < 1.0:
                return self.image
            image = _native.screenshot(self.window.id, self.width)
        if image["window"]["id"] != self.window.id:
            raise RuntimeError("frame_window_mismatch")
        if self.frame is not None and image["frame"] != self.frame:
            raise RuntimeError("stale_frame")
        self.frame = image["frame"]
        self.image = image
        self.verified = _now()
        return image


def _owner(w):
    return w.pid, w.process_start, w.app


def _layout_matches(before, after, active):
    if before == after:
        return True
    # A terminal or browser can change its title on every sample. Keep
    # identity, z-order, geometry, privacy masks and all target titles exact.
    def normalized(layout):
        return dict(layout, windows=[
            v if active and _owner(_ref(v)) == _owner(active) else dict(v, title="")
            for v in layout["windows"]])
    return normalized(before) == normalized(after)


def _mismatch(error):
    # A sample reads the window stack more than once. While a window opens or
    # moves those reads disagree with each other, so the sample is retryable.
    # Keep that apart from other observation errors and record which read lost.
    return bool(error) and (error == "frame_window_mismatch"
                            or error.startswith("frame_window_mismatch:"))


_panel_pid = _os.getenv("PIE_DIVE_PANEL_PID")


def _blocked(name, window_id=None):
    if _panel_pid and window_id and window_id.startswith(_panel_pid + ":"):
        return True
    app = _app_name(name)
    if app.startswith(("microsoft.windowsterminal", "microsoft.powershell")):
        return True
    if app in ("pwsh", "powershell") and window_id:
        # PowerShell can also host standalone GUI dialogs. Only admit a
        # verified GUI HWND, never a console or an unqualified launch.
        try:
            query = getattr(_native, "window_class", None)
            return not query or not query(window_id).startswith(("windowsforms10.window.", "hwndwrapper["))
        except RuntimeError:
            return True
    return app in _TERMINALS or not app


def _activate(target):
    window = _unique([v for v in _native.windows()
                      if v["id"] == target.id and _owner(_ref(v)) == _owner(target)])
    if _blocked(window["app"], window["id"]):
        raise ValueError("禁止操作终端窗口")
    _native.activate_window(window)


async def _open_app(name, *, launch=True):
    if not isinstance(name, str) or _blocked(name) or any(c in name for c in "/\\:"):
        raise ValueError("请提供非终端应用名称")
    wanted = _app_name(name)

    def find(info):
        if info is None:
            matches = [_ref(v) for v in _native.windows() if _app_name(v["app"]) == wanted and not _blocked(v["app"], v["id"])]
        else:
            # Localized names and Shell aliases must pass the terminal check too.
            package = (info["app_id"] or "").casefold()
            if ((info["executable"] and _blocked(info["executable"]))
                    or package.startswith(("microsoft.windowsterminal", "microsoft.powershell"))
                    or any(_blocked(v["app"], v["id"]) for v in info["windows"])):
                raise ValueError("请提供非终端应用名称")
            matches = [_ref(v) for v in info["windows"]]
        if matches:
            if len({_owner(w) for w in matches}) != 1:
                raise ValueError("应用有多个进程，请用 --window 指定窗口")
            return matches[0]
        return None

    if not launch:
        window = find(_native.application(name))
        if not window:
            raise ValueError("app_not_running")
        return window
    return await _find_or_launch(name.strip(), find, _native.launch)


def _hit(stack, point):
    for v in stack:
        b = v["bounds"]
        if (b["x"] <= point[0] < b["x"] + b["width"]
                and b["y"] <= point[1] < b["y"] + b["height"]):
            return v["id"]
    return None


class _Scene(_NamedTuple):
    stack: list
    frames: dict
    active: object
    owners: list

    def target(self, action, image):
        if action["action"] in _POINTER:
            if image is None:
                raise ValueError("纯控件树模式不能使用截图坐标")
            mapped = _native.map_pointer(image, action)
            key = "1" if action["action"] == "drag" else ""
            return _hit(self.stack, (mapped["x" + key], mapped["y" + key]))
        return self.active.id if self.active else None


def _mark_covered(tree, visible):
    """Visible regions are disjoint. Do not offer a row under another window."""
    window = tree["window"]["bounds"]
    for node in tree["nodes"]:
        rect = node.get("bounds")
        if not rect:
            continue
        # Test only the part inside the owning window. The desktop crop may
        # otherwise reveal off-window controls from the accessibility tree.
        x, y = rect["x"], rect["y"]
        w, h = rect["width"], rect["height"]
        if not (window["x"] <= x+w//2 < window["x"]+window["width"]
                and window["y"] <= y+h//2 < window["y"]+window["height"]):
            node["offscreen"] = True
            continue
        right = min(x+w, window["x"]+window["width"])
        bottom = min(y+h, window["y"]+window["height"])
        x, y = max(x, window["x"]), max(y, window["y"])
        area = sum(max(0, min(right, r["x"]+r["width"]) - max(x, r["x"])) *
                   max(0, min(bottom, r["y"]+r["height"]) - max(y, r["y"])) for r in visible)
        if area < (right-x)*(bottom-y):
            node["covered"] = True


def _window_limits(keys, frames, budget=150):
    """Share the table across windows, redistributing unused slots."""
    limits = dict.fromkeys(keys, 0)
    pending = [k for k in keys if frames[k].rows]
    while budget and pending:
        share = max(1, budget // len(pending))
        for key in pending:
            count = min(share, budget, len(frames[key].rows) - limits[key])
            limits[key] += count
            budget -= count
        pending = [k for k in pending if limits[k] < len(frames[k].rows)]
    return limits


def _input_frame(window, old, previous, last, action, surface, control=None):
    """Check only the destination of this key. Never sample the screen here."""
    if not _same_window(previous.window, window):
        raise ValueError("输入目标窗口已变化，已跳过输入")
    # Rust validates the specific native editor again inside the same control.
    # No UIA focus is required when the GUI thread lost focus to another app.
    if (control and not action.get("node") and action["action"] == "type" and not previous.menu and not previous.sheet
            and not previous.protected and control.editor_window == window["id"]):
        return previous._replace(window=window, title=window["title"], image=None)
    query = getattr(_native, "input_focus", None)
    clicked = last and last["action"] == "click"
    navigate = last and last["action"] == "key" and last["key"] in ("tab", "shift+tab")
    if query and not action.get("node") and not previous.menu and not previous.sheet and (previous.focus_key or navigate or clicked):
        key = query(window)
        if key:
            # A native editor can prove focus directly. Virtual controls sharing
            # an HWND still need a scoped lookup after clicking into a field.
            matched = None
            if clicked and last.get("button", "left") == "left" and previous.image:
                point = _native.map_pointer(previous.image, dict(action="move", x=last["x"], y=last["y"]))
                matched = _native.editor_focus_at(window, point["x"], point["y"])
                if matched is False:
                    raise ValueError("点击位置与实际输入焦点不符，已跳过输入")
            virtual = clicked and any(r["role"] in _EDITABLE or r["role"] in ("WebArea", "Document")
                                      for r in _controls_at(previous.rows, last["x"], last["y"]))
            if matched or navigate or (not virtual and key == previous.focus_key):
                return previous._replace(window=window, title=window["title"], image=None,
                                         focus_key=key, focus=previous.focus if key == previous.focus_key else (key,), protected=False)
            if not clicked:
                raise ValueError("输入焦点已变化，已跳过输入，请重新观察")
    # Older bindings or ambiguous editors need a tree, but no screenshot.
    started = _now()
    tree = _native.tree(window["id"])
    if not _same_window(window, tree["window"]):
        raise ValueError("输入目标窗口已变化，已跳过输入")
    nodes = tree["nodes"]
    if nodes and nodes[0]["role"] == "UIAWindow" and nodes[0].get("enabled") is False:
        raise ValueError("输入窗口已禁用，请先检查弹窗")
    frame = _observation(_ref(window), tree, None, started, surface=surface, table_image=old.image)
    _check_input(frame, previous, last, action)
    return frame


class _Desktop:
    """One display stream, or a private composite of only the pinned process's windows."""
    def __init__(self, app, tree_only, foreground=False):
        self.foreground = foreground
        self.control = _native.Control(background=not foreground)
        if app and app.process_start is None:
            raise ValueError("无法验证应用进程，未开始采集")
        self.binding = (app.pid, app.process_start) if app else None
        self.package = app.app if app and "!" in app.app else None
        self.tree_only = tree_only
        self.target = app
        self.before_click = None
        self.streams = {}
        self.privacy_pool = _Pool(max_workers=2)
        self.inflight = {}
        self.failed = None
        self.cache_context = None
        self.query = ""

    def _layout(self):
        # Only a packaged Windows app needs the extra host filter. Never
        # retry a failed package lookup with a wider capture scope.
        if self.package:
            return _native.desktop_layout(self.binding, app=self.package)
        return _native.desktop_layout(self.binding)

    def _pixels(self, layout, trees, verify):
        surface = layout["surface"]
        width = min(1280, surface["bounds"]["width"])
        # WindowServer also lists the system capture indicator. A private
        # capture must not try to start a stream on that non-AX surface.
        sources = [v for v in layout["windows"] if v["id"] in trees] if self.binding else [surface]
        wanted = {w["id"]: w for w in sources}
        for key, stream in list(self.streams.items()):
            item = wanted.get(key)
            if (not item or (self.binding and item["bounds"]["width"] != stream.width)
                    or _owner(stream.window) != _owner(_ref(item))):
                stream.stream.close()
                del self.streams[key]
        layers = []
        for item in sources:
            key = item["id"]
            size = item["bounds"]["width"] if self.binding else width
            if key not in self.streams:
                try:
                    self.streams[key] = _Capture(_ref(item), size)
                except RuntimeError as exc:
                    if self.binding and str(exc) in ("stale_frame", "window_not_found"):
                        raise RuntimeError("frame_window_mismatch:capture") from exc
                    raise
            stream = self.streams[key]
            try:
                shot = stream.read(verify)
            except RuntimeError as exc:
                if str(exc) == "stale_frame" and self.binding:
                    stream.stream.close()
                    del self.streams[key]
                    raise RuntimeError("frame_window_mismatch:capture") from exc
                self.failed = stream.failed
                raise
            if shot["window"] != item:
                raise RuntimeError("frame_window_mismatch:capture")
            if not self.binding:
                return shot
            layers.append((item["bounds"], shot["png"]))
        width, height, png = _native.compose_windows(surface["bounds"], layers, width)
        return dict(window=surface, frame=(surface["id"], surface["bounds"], width, height),
                    width=width, height=height, png=png)

    def capture(self, verify=False):
        started = _now()
        layout = self._layout()
        surface, stack = layout["surface"], layout["windows"]
        hidden, visible = set(layout["hidden"]), layout["visible"]
        eligible = [v for v in stack if v["id"] not in hidden and not _blocked(v["app"], v["id"])]
        # A vanished target must never turn a pending key into input for another app.
        target, before_click = self.target, self.before_click
        if target:
            candidates = [v for v in eligible if _owner(_ref(v)) == _owner(target)]
        else:
            front = next((v for v in stack if v["app"] and visible[v["id"]] and str(v["pid"]) != _panel_pid), None)
            candidates = [v for v in eligible if front and _owner(_ref(v)) == _owner(_ref(front))]
        modal = layout.get("modal", {})
        active = _ref(candidates[0]) if candidates else None
        if active and target and not self.foreground:
            for v in candidates:
                if v["id"] == target.id and (visible[v["id"]] or v["id"] in modal):
                    active = _ref(v)
                    break

        # Follow only verified disabled-owner edges. A palette or a
        # different process must not take over the active window.
        if active:
            by_id = {v["id"]: v for v in candidates}
            key = active.id
            seen = set()
            while key in modal:
                if key in seen or modal[key] not in by_id:
                    raise RuntimeError("modal_window_unavailable")
                seen.add(key)
                key = modal[key]
            active = _ref(by_id[key])

        trees, masks = {}, []
        # Start redaction queries independently. Never reuse an old result,
        # nor queue another scan behind a hung provider for the same HWND.
        privacy = getattr(_native, "privacy_masks", None)
        scans = {}
        self.inflight = {k: f for k, f in self.inflight.items() if not f.done()}
        # Initialize UIA for the target before starting concurrent queries
        # against other providers. Preserve the original stack for hit tests.
        order = sorted(stack, key=lambda v: _owner(_ref(v)) != _owner(active)) if active and privacy else stack
        for v in order:
            key = v["id"]
            selected = active and _owner(_ref(v)) == _owner(active)
            if key in hidden or _blocked(v["app"], v["id"]):
                masks.extend(visible[key])
                continue
            if (self.tree_only or not visible[key]) and not selected:
                continue
            if not selected and privacy:
                if key in self.inflight:
                    masks.extend(visible[key])
                else:
                    scans[key] = self.inflight[key] = self.privacy_pool.submit(privacy, key)
                continue
            try:
                tree = _native.tree(key)
            except RuntimeError as exc:
                if active and key == active.id and "0x80004005" in str(exc):
                    # A transient UIA E_FAIL on first attach must not silently
                    # turn a pinned application into an untargeted observation.
                    raise RuntimeError("frame_window_mismatch:uia") from exc
                # An unreadable unrelated window contributes neither labels nor pixels.
                masks.extend(visible[key])
                continue
            if tree["window"] != v:
                if not selected:
                    # A changing unrelated tree cannot provide trusted masks.
                    masks.extend(visible[key])
                    continue
                raise RuntimeError("frame_window_mismatch:tree")
            # macOS lists its recording badge as a layer-zero AXDialog owned
            # by the shared application. Capturing that window never yields a frame.
            if any(n.get("name") == "WindowSharingSessionButton"
                   and n["role"] == "AXButton" for n in tree["nodes"]):
                continue
            if not self.tree_only:
                try:
                    masks.extend(_native.secure_fields(tree))
                except RuntimeError:
                    # Never reuse a raw cached frame after an uncertain probe.
                    self.cache_context = None
                    if selected:
                        raise
                    masks.extend(visible[key])
                    continue
            if selected:
                _mark_covered(tree, visible[key])
            trees[key] = tree
        if scans:
            done, pending = _wait(scans.values(), timeout=.18)
            for future in pending:
                future.cancel()
            for v in stack:
                key = v["id"]
                if key not in scans:
                    continue
                future = scans[key]
                if future not in done or future.exception():
                    masks.extend(visible[key])
                    continue
                masks.extend(future.result())
                trees[key] = dict(window=v, nodes=[], truncated=False)
        if self.binding and not trees:
            raise RuntimeError("app_controls_unavailable")
        image = None
        if not self.tree_only:
            # The stream caches unmasked pixels. Reuse them only with the
            # same validated stack and masks. A failed read invalidates reuse.
            context = (layout, masks)
            refresh = verify or context != self.cache_context
            self.cache_context = None
            image = self._pixels(layout, trees, refresh)
        # Do not export a frame with a changed window stack, even if the display
        # stream itself has not advanced. Never use a whole-screen fallback for --app.
        if not _layout_matches(layout, self._layout(), active):
            raise RuntimeError("frame_window_mismatch:layout")
        if image and masks:
            image = _native.mask(image, masks)
        if image:
            self.cache_context = context
        image_hash = image and _image_fingerprint(image["png"])
        frames = {}
        for key, tree in trees.items():
            if key in modal:
                continue  # Keep the owner's masked pixels but no action targets.
            w = _ref(tree["window"])
            frames[key] = _observation(w, tree, image, started, surface=surface, image_hash=image_hash)
        if active and active.id not in frames:
            if active.id in modal.values():
                raise RuntimeError("modal_window_unavailable")
            active = next((_ref(v) for v in candidates if v["id"] in frames), None)
        # A non-modal composer can take focus while the inbox remains visible.
        # Only advertise a newly opened, focused editor in the same process.
        # Pending keys stay pinned until the next observation is presented.
        if (before_click is not None and active and target
                and active.id == target.id and active.id not in modal.values()
                and target.process_start is not None):
            front = candidates[0]
            frame = frames.get(front["id"])
            if (front["id"] not in before_click and visible[front["id"]]
                    and frame and not frame.protected and not frame.sheet
                    and any(r["focused"] and r["role"] in _EDITABLE and not r["disabled"]
                            for r in frame.rows)):
                active = _ref(front)
        rows, owners = [], []
        truncated = False
        if active:
            keys = [v["id"] for v in candidates if v["id"] in frames]
            keys.sort(key=lambda key: key != active.id)
            tables = frames
            if self.query:
                tables = {}
                for key in keys:
                    selected, cut = _table(dict(trees[key], window=surface), image, self.query)
                    tables[key] = frames[key]._replace(rows=selected, truncated=cut)
            for key, limit in _window_limits(keys, tables).items():
                frame = tables[key]
                truncated |= frame.truncated or limit < len(frame.rows)
                if not limit:
                    continue
                selected = frame.rows
                if limit < len(selected):
                    selected, _ = _table(dict(trees[key], window=surface), image, self.query, limit)
                for row in selected:
                    owners.append(key)
                    rows.append(row)
        # Keep row indices and dispatch windows paired after global layer ordering.
        if any(row.get("layer") for row in rows):
            ranked = sorted(zip(rows, owners), key=lambda pair: not pair[0].get("layer"))
            rows, owners = map(list, zip(*ranked))
        scene = _Scene(stack, frames, active, owners)
        base = frames[active.id] if active else _observation(_ref(surface),
            dict(window=surface, nodes=[], truncated=False), None, started)
        # An owner change or modal transition can leave the visible rows identical.
        state = [(v["id"], v["bounds"], f.sheet, f.focus_key or f.focus, f.protected)
                 for v in candidates if (f := frames.get(v["id"])) is not None]
        fp = (active, rows, state, surface["bounds"], image_hash)
        return base._replace(rows=rows, truncated=truncated, image=image, fingerprint=fp, scene=scene,
                             busy=any(frames[v["id"]].busy for v in candidates if v["id"] in frames))

    def _post(self, window, action):
        return self.control.act(window, action, private=bool(self.binding) and not self.foreground)

    def _keyboard(self, action, old, previous, last):
        # Keyboard input is bound to one window. A monitor capture and other
        # applications' trees have no bearing on its keyboard focus.
        target = self.target
        layout = self._layout()
        window = _pointer_window(old.window, layout["windows"])
        if (_owner(_ref(window)) != _owner(target) or target.id in layout["hidden"]
                or target.id in layout.get("modal", {}) or _blocked(window["app"], target.id)):
            raise ValueError("输入目标窗口已变化，已跳过输入")
        surface = old.image["window"] if old.image else layout["surface"]
        frame = _input_frame(window, old, previous, last, action, surface, self.control)
        result = self._post(window, action)
        self.target = _ref(window)
        return result, frame, action

    def dispatch(self, action, presented, previous, last):
        key = (self.target.id if self.target and action["action"] in ("key", "type")
               else presented.scene.target(action, presented.image))
        if key not in presented.scene.frames:
            raise ValueError("没有可操作的目标窗口，请先打开应用或定位可见窗口")
        old = presented.scene.frames[key]
        if action["action"] in ("key", "type"):
            if not self.target or self.target.id != key:
                raise ValueError("输入目标已变化，请重新观察")
            return self._keyboard(action, old, previous, last)
        _verify_pointer(action, old)
        layout = self._layout()
        stack, surface = layout["windows"], layout["surface"]
        window = _pointer_window(old.window, stack)
        mapped = _native.map_pointer(old.image, action)
        suffix = "1" if action["action"] == "drag" else ""
        if (key in layout["hidden"] or key in layout.get("modal", {})
                or surface != old.image["window"] or _blocked(window["app"], key)
                or _hit(stack, (mapped["x" + suffix], mapped["y" + suffix])) != key):
            raise ValueError("目标窗口已变化，请重新观察")

        # Native dispatch checks the live window stack again at delivery.
        result = self._post(window, mapped)
        if action["action"] == "click":
            self.before_click = {v["id"] for v in stack}
        self.target = _ref(window)
        return result, old, action


class _Cursor:
    def __init__(self):
        self.overlay = _native.Cursor()
        self.shape = "arrow"

    @staticmethod
    def _shape(frame, position):
        if frame.scene:
            key = _hit(frame.scene.stack, position)
            frame = frame.scene.frames.get(key)
        if frame:
            x, y = position
            for box, role in reversed(frame.cursor_regions):
                if (box["x"] <= x < box["x"] + box["width"]
                        and box["y"] <= y < box["y"] + box["height"]):
                    if role == "Link":
                        return "hand"
                    if role == "Button":
                        return "arrow"
                    if role in ("ProgressBar", "ProgressIndicator"):
                        return "busy"
                    return "text"
        return "arrow"

    def observe(self, frame):
        shape = self._shape(frame, self.overlay.position)
        if shape != self.shape:
            self.overlay.show(*self.overlay.position, shape)
            self.shape = shape

    def post(self, frame, action):
        kind = action["action"]
        if kind not in _POINTER:
            return
        point = _native.map_pointer(frame.image, action)
        suffix = "2" if kind == "drag" else ""
        position = point["x" + suffix], point["y" + suffix]
        self.shape = self._shape(frame, position)
        self.overlay.show(*position, self.shape, kind)


def _grid_rect(rect, width, height):
    if not rect:
        return None
    x, y, w, h = rect
    left, top = x * 1000 // width, y * 1000 // height
    right = min(1000, ((x + w) * 1000 + width - 1) // width)
    bottom = min(1000, ((y + h) * 1000 + height - 1) // height)
    return [left, top, right - left, bottom - top]


def _difference(current, previous):
    if current is previous:
        return None
    if hasattr(current, "changes") and hasattr(previous, "changes"):
        return current.changes(previous)
    # Tree-only observations and older native bindings.
    return True if current != previous else None


class _Runtime:
    """Serialize actions independently of desktop observation."""

    def __init__(self, computer, *, continuous=True):
        self.base = computer
        self.cursor = None
        self.foreground = False
        self.correcting = False
        self.moved = None
        self.position = None
        self.continuous = continuous
        self.query = ""
        self.loop = _aio.new_event_loop() if continuous else _aio.get_running_loop()
        self.lock = _aio.Lock()
        self.frames = _deque(maxlen=8)
        self.notes = _deque(maxlen=5)
        self.presented = None
        self.last_action = None
        self.completed = 0
        self.error = None
        self.window = None
        self.updated = _aio.Event()
        self.wake = _aio.Event()
        self.generation = 0
        self.timings = []
        self.mismatches = []
        self.sampling_since = None
        self.pending_click = None
        self.recent_views = _deque(maxlen=6)
        self.picture = None
        self.picture_key = None
        self.pointer_actions = []
        self.keyboard_sent = False
        self.last_attempt = None
        self.still = 0
        if continuous:
            _threading.Thread(target=self.loop.run_forever, daemon=True).start()

    async def run(self, coro):
        return await _aio.wrap_future(_aio.run_coroutine_threadsafe(coro, self.loop))

    async def windows(self):
        return [w for w in await self.base.windows() if not _blocked(w.app, w.id)]

    async def resolve(self, query):
        windows = await self.windows()
        if ":" in query and query.split(":")[0].isdecimal():
            return _unique([w for w in windows if w.id == query])
        if query.isdecimal():
            return _unique([w for w in windows if w.id.split(":")[-1] == query])
        exact = [w for w in windows if _app_name(query) == _app_name(w.app)]
        return _unique(exact or [w for w in windows
                                 if query.casefold() in f"{w.app} {w.title}".casefold()])

    async def start(self, query, app, tree_only, foreground=False, cursor=True, grid=False):
        self.foreground = foreground
        self.grid = grid
        self.control = _native.Control(background=not foreground) if query else None
        if foreground and not getattr(_native, "activate_window", None):
            raise RuntimeError("前台模式需要更新 pie Python 绑定，请运行 make install 或 Windows 的 install.ps1")
        if cursor and not foreground and not tree_only:
            try:
                self.cursor = _Cursor()
            except Exception:
                self.cursor = None
        self.tree_only = tree_only
        self.scope = "window" if query else "app" if app else "screen"
        self.source = None
        self.desktop = None
        if not query:
            target = await _open_app(app) if isinstance(app, str) and app else app
            self.desktop = _Desktop(target or None, tree_only, self.foreground)
            self.desktop.query = self.query
            self.source = self.desktop
        else:
            self.window = await self.resolve(query)
        if foreground and (query or app):
            _activate(self.window if query else self.desktop.target)
        if query and not tree_only:
            # A launching window can resize while the OS starts capture.
            # Retry only before exposing the first frame, on exactly the same ID.
            for attempt in range(3):
                target = _unique([v for v in _native.windows() if v["id"] == self.window.id])
                try:
                    self.source = _Capture(self.window, min(1280, target["bounds"]["width"]))
                    break
                except RuntimeError as exc:
                    if str(exc) not in ("stale_frame", "stream_suspended") or attempt == 2:
                        raise
                    await _aio.sleep(.2)
        if self.continuous:
            self.worker = _aio.create_task(self.sample())
        initial = await self.present()
        if _panel_pid and foreground and self.scope == "screen" and self.window:
            # The prompt field still owns keyboard focus. Revalidate the target
            # below the panel and observe again after bringing it forward.
            _activate(self.window)
            return await self.present()
        return initial

    def capture(self, verify=False):
        if self.desktop:
            return self.desktop.capture(verify)
        started = _now()
        image = self.source.read(verify) if self.source else None

        def read_tree():
            if self.source:
                return self.source.stream.tree()
            return _native.tree(self.window.id)

        try:
            snapshot = read_tree()
            if image and snapshot["window"] != image["window"]:
                image = self.source.read(True)
                snapshot = read_tree()
            # --window never samples a second HWND, including owned dialogs.
            roots = snapshot["nodes"]
            if roots and roots[0]["role"] == "UIAWindow" and roots[0].get("enabled") is False:
                raise RuntimeError("固定窗口已禁用，可能有模态对话框。请关闭对话框或使用 --app")
            frame = _observation(self.window, snapshot, image, started)
            if self.query:
                rows, cut = _table(snapshot, image, self.query)
                frame = frame._replace(rows=rows, truncated=cut)
        except Exception:
            # A later observation must refresh the pixels if this frame's
            # tree or privacy probe failed. Never renew an idle frame's age.
            if self.source:
                self.source.verified = 0
            raise
        if image:
            self.source.image = frame.image
        return frame

    async def sample(self):
        while self.continuous or self.sampling:
            generation = self.generation
            self.sampling_since = _now()
            self.wake.clear()
            try:
                frame = await _aio.to_thread(self.capture, self.correcting or self.completed > 0)
                if generation != self.generation:
                    continue
                self.frames.append(frame)
                self.error = None
                if self.cursor:
                    try:
                        self.cursor.observe(frame)
                    except Exception:
                        self.cursor = None
            except Exception as exc:
                if generation != self.generation:
                    continue
                self.error = str(exc)
            finally:
                self.sampling_since = None
            self.updated.set()
            try:
                await _aio.wait_for(self.wake.wait(), .15)
            except _aio.TimeoutError:
                pass

    async def correct(self):
        async with self.lock:
            self.moved = self.position = None
            error = None
            if self.foreground and self.window:
                try:
                    _activate(self.window)
                except (ValueError, RuntimeError) as exc:
                    error = str(exc)
            # Even a skipped cell needs fresh pixels after a correction.
            self.correcting = True
            try:
                snapshot = await self.present()
            finally:
                self.correcting = False
            snapshot.pop("_timings", None)
            if error:
                snapshot["activation_error"] = error
            return snapshot

    async def observe_cell(self):
        try:
            snapshot = await self.present()
        except Exception as exc:
            snapshot = {"_error": f"{type(exc).__name__}: {exc}", "_timings": self.timings}
            self.timings = []
        return snapshot

    def visual(self, frame):
        key = frame.fingerprint[-1]
        if self.picture_key != key:
            sample = getattr(_native._rs, "_CuLuma", None)
            self.picture = sample(frame.image["png"]) if frame.image and sample else key
            self.picture_key = key
        return self.picture

    def feedback(self, before, last, tree):
        # Only compare completed observations. Ignore transient node IDs, notes
        # and cursor positions. A changed frame alone cannot certify success.
        actions, self.pointer_actions = self.pointer_actions, []
        keyboard, self.keyboard_sent = self.keyboard_sent, False
        identity = (self.window, last.title, tree)
        picture = self.visual(last)
        if before is None or self.correcting:
            self.recent_views.clear()
        previous = self.recent_views[-1] if self.recent_views else None
        # Reuse the last significant baseline so a slow fade can accumulate.
        match = next((v for v in reversed(self.recent_views)
                      if v[0] == identity and _difference(picture, v[1]) is None), None)
        view = match or (identity, picture)
        self.recent_views.append(view)
        if view is not previous or keyboard:
            self.still, self.last_attempt = 0, None
            if previous is None:
                return {}
            if view is previous:
                return {"feedback": "No visible change after keyboard input. Verify focus and value; do not retype blindly."}
            hint = "View changed; verify the intended effect."
            if match:
                hint += " This view appeared recently. Check for a loop before repeating earlier actions."
            result = {"feedback": hint}
            rect = _difference(picture, previous[1])
            if isinstance(rect, list):
                result["changed_rect"] = (_grid_rect(rect, last.image["width"], last.image["height"])
                                          if self.grid else rect)
            return result
        if actions:
            self.still += 1
        if not self.still:
            return {"feedback": "No visible change."}
        repeated = actions and actions == self.last_attempt
        if actions:
            self.last_attempt = actions
        hint = "Same pointer actions repeated. " if repeated else ""
        hint += f"No visible change after {self.still} pointer attempts. Check the target or use a different approach."
        if self.still == 2:
            hint += " Another ineffective pointer attempt will stop the task."
        return {"feedback": hint, "stalled": self.still >= 3}

    async def present(self):
        if self.continuous:
            return await self._settle()
        # Structured requests never keep polling the desktop between calls.
        self.sampling = True
        self.correcting = True
        worker = _aio.create_task(self.sample())
        try:
            return await self._settle()
        finally:
            self.sampling = False
            self.wake.set()
            await worker
            self.correcting = False

    async def _settle(self):
        # Ignore even a successful read if it started before the cell returned.
        self.generation += 1
        self.wake.set()
        before = self.presented
        start = _now()
        self.mismatches.clear()
        # A previous scan may still be in flight. Slow scans and inconsistent
        # scans share one hard limit, below the host's 30s control request.
        fresh_deadline = start + (15 if self.desktop else 7.5)
        # A click or Enter can start a delayed navigation. Other gestures need
        # only a short quiet pair. Never use an earlier, in-flight sample.
        reaction = 1.5 if (any(a["action"] == "click" for a in self.pointer_actions)
                           or (self.last_action or {}).get("key") == "enter") else .45
        opening = 0
        deadline = fresh_deadline
        observation_error = None
        last = None
        baseline = self.visual(before) if before else None
        quiet_picture = None
        changed = False
        stable = False
        while True:
            self.updated.clear()
            try:
                await _aio.wait_for(self.updated.wait(), deadline - _now())
            except _aio.TimeoutError:
                break
            observation_error = self.error
            if observation_error is not None:
                last = None
                deadline = fresh_deadline
                if _mismatch(self.error):
                    # Opening a popup can invalidate a sample. Never replay input.
                    self.mismatches.append(self.error.partition(":")[2] or "unknown")
                    continue
                if before is None or (self.source and self.source.failed):
                    raise RuntimeError(self.error)
                continue
            frame = self.frames[-1]
            if frame.started < start:
                continue
            prior = last or before
            if prior and (frame.sheet != prior.sheet or
                          (frame.scene and prior.scene and frame.scene.frames.keys() != prior.scene.frames.keys())):
                opening = frame.started + .35
            picture = self.visual(frame)
            if (last is None or last.fingerprint[:-1] != frame.fingerprint[:-1]
                    or last.busy != frame.busy or _difference(picture, quiet_picture)):
                quiet_since = frame.started
                quiet_picture = picture
            # The first AX query can itself start WebKit accessibility.
            # Wait for a quiet sample pair on startup and after cu.open too.
            changed |= (before is None or frame.fingerprint[:-1] != before.fingerprint[:-1]
                        or _difference(picture, baseline) is not None)
            last = frame
            # Capture can copy queued pixels before a slow UIA scan. After
            # input, don't accept that first early sample just because scanning
            # the tree took longer than a redraw.
            if (not frame.busy and frame.started >= opening and frame.started - quiet_since >= .30
                    and (changed or frame.started - start >= reaction)):
                stable = True
                break
            if _now() - start >= 2.5:
                break
            deadline = min(deadline, start + 2.5)
        if last is None:
            now = _now()
            error = observation_error or "未能在时限内取得新的窗口状态"
            error += f" (已等待 {now - start:.1f} 秒"
            if self.sampling_since is not None:
                error += f"，当前采样已用 {now - self.sampling_since:.1f} 秒"
            error += ")"
            if self.mismatches:
                error += f" ({len(self.mismatches)} 次采样不一致)"
            raise RuntimeError(error)
        # Publish once, after filtering, budgeting and merging all windows.
        # The sampler cannot rotate a table that the model is still using.
        owners = ([last.scene.frames[key].window for key in last.scene.owners]
                  if last.scene else None)
        last = last._replace(snapshot=_native.Snapshot(last.window, last.rows, owners=owners,
                                                       truncated=last.truncated))
        self.presented = last
        self.previous = last
        self.last_action = None
        if self.desktop:
            self.desktop.before_click = None
            self.window = last.scene.active
            if self.window:
                self.desktop.target = self.window
                self.previous = last.scene.frames[self.window.id]
        if self.pending_click:
            clicked = _ref(self.pending_click[0].window)
            if self.window and (clicked.id != self.window.id or _owner(clicked) != _owner(self.window)):
                # A click can open a different window, e.g. a new composer.
                self.pending_click = None
        rows = last.rows
        if self.grid and last.image:
            rows = [dict(r, rect=_grid_rect(r["rect"], last.image["width"], last.image["height"])) for r in rows]
        result = dict(scope=self.scope, foreground=self.foreground, app=self.window.app if self.window else None,
                      window_id=self.window.id if self.window else None, title=last.title,
                      snapshot=last.snapshot.id, tree=_format_table(rows), truncated=last.truncated,
                      settled=stable, completed_calls=self.completed, notes=list(self.notes))
        result.update(self.feedback(before, last, result["tree"]))
        if self.mismatches:
            counts = {}
            for reason in self.mismatches:
                counts[reason] = counts.get(reason, 0) + 1
            self.timings.append("mismatch=" + ",".join(f"{k}:{v}" for k, v in counts.items()))
        result["_timings"], self.timings = self.timings, []
        self.completed = 0
        if self.desktop and self.window:
            # Only name windows of the target process. Never serialize the
            # global window list, AX IDs, or the previous application's tree.
            result["windows"] = [
                dict(title=v["title"], active=v["id"] == self.window.id,
                     indices=[i for i, owner in enumerate(last.scene.owners) if owner == v["id"]])
                for v in last.scene.stack
                if _owner(_ref(v)) == _owner(self.window) and v["id"] in last.scene.frames]
        if last.image:
            result["coordinates"] = "norm1000" if self.grid else "pixels"
            if self.position and self.position[3] == last.image["frame"]:
                result["cursor"] = self.grid_position if self.grid else self.position[:2]
            result["screenshot_width"] = last.image["width"]
            result["screenshot_height"] = last.image["height"]
            result["image"] = "data:image/png;base64," + _base64.b64encode(last.image["png"]).decode()
        return result

    async def open(self, name):
        async with self.lock:
            self.moved = None
            self.position = None
            if self.scope != "screen":
                raise ValueError("当前采集范围禁止切换应用")
            if self.desktop.failed:
                raise RuntimeError(self.desktop.failed)
            target = await _open_app(name)
            if self.foreground:
                _activate(target)
            self.desktop.before_click = None
            self.desktop.control = _native.Control(background=not self.foreground)
            self.pending_click = self.moved = self.position = None
            self.desktop.target = target
            self.generation += 1
            self.frames.clear()
            self.presented = None
            self.window = target
            self.completed += 1
            return target.app

    async def act(self, w, action):
        async with self.lock:
            moved, self.moved = self.moved, None
            if w != self.window or not self.presented:
                raise ValueError("请在打开应用后结束当前代码块，等待新观察")
            # Only the model speaks grid coordinates. Keep the saved move,
            # hit tests, overlay and native input in the original pixel space.
            if self.grid and action["action"] in ("move", "drag"):
                action = dict(action)
                suffix = "2" if action["action"] == "drag" else ""
                x, y = grid_point = (action["x" + suffix], action["y" + suffix])
                width, height = self.presented.image["width"], self.presented.image["height"]
                if type(x) is not int or type(y) is not int or min(x, y) < 0:
                    raise ValueError("横纵坐标都必须是 0–1000 的整数")
                if max(x, y) > 1000:
                    # Suggest a correction without silently changing the target of a click or drag.
                    hint = "横纵坐标都必须是 0–1000 的整数，本次动作未执行。"
                    if x < width and y < height:
                        point = (round((x + .5) * 1000 / width), round((y + .5) * 1000 / height))
                        hint += f"如果你用的是截图像素，对应网格坐标约为 {point}，请对照最新画面确认目标。"
                    raise ValueError(hint)
                action["x" + suffix] = min(width - 1, x * width // 1000)
                action["y" + suffix] = min(height - 1, y * height // 1000)
            if action["action"] in ("click", "drag", "scroll") and "node" not in action:
                if action["action"] == "scroll":
                    moved = self.position
                if not moved:
                    raise ValueError("请先执行 await cu.move(x, y)，每次移动只能点击一次或拖动一次")
                x, y, target, frame = moved
                action = dict(action)
                if action["action"] == "drag":
                    action.update(x1=x, y1=y)
                else:
                    action.update(x=x, y=y)
                image = self.presented.image
                if (not image or image["frame"] != frame or (self.desktop and (
                        self.presented.scene.target(action, image) != target["id"]
                        or not any(_same_window(target, w) for w in self.presented.scene.stack)))):
                    raise ValueError("移动后目标窗口已变化，请重新移动")
            if self.source and self.source.failed:
                raise RuntimeError(self.source.failed)
            # A temporary observer error belongs to the next observation.
            # A dead stream or a stopped share must still stop delivery.
            if self.error in ("stream_stopped", "stale_frame", "window_not_found"):
                raise RuntimeError(self.error)
            # A new observation is not proof that PostMessage moved focus.
            # Preserve the intended editor across cells, waits and failed input.
            previous, last = self.previous, self.last_action
            keyboard = action["action"] in ("type", "key")
            if keyboard and self.pending_click:
                previous, last = self.pending_click
            if self.desktop:
                result, self.previous, self.last_action = self.desktop.dispatch(
                    action, self.presented, previous, last)
            else:
                old = self.presented
                if keyboard:
                    window = _pointer_window(old.window, _native.windows())
                    control = None if self.foreground else self.control
                    current = _input_frame(window, old, previous, last, action, window, control)
                else:
                    current = _pointer_frame(action, old)
                if self.foreground:
                    mapped = action if keyboard else _native.map_pointer(old.image, action)
                    result = self.control.act(current.window, mapped)
                else:
                    result = self.source.act(self.control, action) if self.source else self.control.act(w.id, action)
                self.previous, self.last_action = current, action
            if action["action"] == "click":
                # Only the coordinate mapping is needed, never retain old PNGs.
                mapping = {k: v for k, v in self.previous.image.items() if k != "png"}
                self.pending_click = (self.previous._replace(image=mapping), self.last_action)
            elif keyboard:
                self.pending_click = None
            if keyboard:
                self.keyboard_sent = True
            elif action["action"] in ("click", "drag", "scroll"):
                self.pointer_actions.append(action)
            self.completed += 1
            self.generation += 1
            self.frames.clear()
            if action["action"] in _POINTER:
                suffix = "2" if action["action"] == "drag" else ""
                self.position = (action["x" + suffix], action["y" + suffix],
                                 self.previous.window, self.previous.image["frame"])
                if self.grid and action.get("node"):
                    self.grid_position = tuple(round((action[k] + .5) * 1000 / self.previous.image[d])
                                               for k, d in (("x", "width"), ("y", "height")))
                if self.grid and action["action"] in ("move", "drag"):
                    self.grid_position = grid_point
                if action["action"] == "move":
                    self.moved = self.position
            if self.cursor and self.previous.image:
                try:
                    self.cursor.post(self.previous, self.last_action)
                except Exception:
                    # Visual feedback must never cause a delivered action to be retried.
                    pass  # An off-screen node must not disable later cursor updates.
            via = result["via"]
            control = (self.desktop.control if self.desktop else
                       self.control if not self.foreground else None)
            if (action["action"] == "click" and control and control.editor_window == self.previous.window["id"]):
                via += " (native editor targeted)"
            elif (action["action"] == "click" and action.get("button","left") == "left"
                    and hasattr(_native, "editor_focus_at")
                    and any(r["role"] in _EDITABLE for r in
                            _controls_at(self.previous.rows, action["x"], action["y"]))):
                point = _native.map_pointer(self.previous.image, action)
                try:
                    match = _native.editor_focus_at(self.previous.window, point["x"], point["y"])
                except RuntimeError:
                    match = None
                if match is not None:
                    status = "editor focus confirmed" if match else "editor focus mismatch; do not type"
                    self.timings.append(status)
                    via += " (" + status + ")"
            return self.last_action["action"], via
