"""Loaded after pie-cu's cu.py in a dedicated IPython process."""
from collections import deque as _deque
import threading as _threading


# Sending input to the terminal running Dive can inject shell commands or
# interrupt Dive itself. A terminal must never become a keyboard target.
_TERMINALS = {"kaku", "terminal", "终端", "iterm", "iterm2", "ghostty", "warp", "kitty",
              "alacritty", "wezterm", "windows terminal", "windowsterminal", "powershell"}


def _unique(matches):
    if len(matches) != 1:
        raise ValueError(f"匹配到 {len(matches)} 个窗口，请用 --list-windows 查看，再用 --window 指定 ID")
    return matches[0]


class _Capture:
    """Own one stream. Only observation is retried, never input delivery."""

    def __init__(self, window, width):
        self.window = window
        self.width = width
        self.stream = _native.attach(window.id, width)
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
        # Reopen once, only on the original window. A user stop, permission
        # failure, resize or closed window must not trigger another capture.
        try:
            self.stream.close()
            if not self.window.id.startswith("display:") and not any(v["id"] == self.window.id and v["pid"] == self.window.pid
                       and v["app"] == self.window.app and v.get("process_start") == self.window.process_start for v in _native.windows()):
                raise RuntimeError("window_not_found")
            self.stream = _native.attach(self.window.id, self.width)
            self.seq = 0
            return self._read(False, wait_ms=1000)
        except RuntimeError as exc:
            self.failed = f"无法恢复窗口采集 ({self.window.id})，{exc}"
            raise RuntimeError(self.failed) from exc

    def _read(self, verify, wait_ms=0):
        try:
            image = self.stream.screenshot(after=self.seq, wait_ms=wait_ms)
            self.seq = image["seq"]
        except RuntimeError as exc:
            if str(exc) != "frame_timeout" or self.image is None:
                raise
            # Only idle sampling may reuse a cached image. Input verification
            # always needs fresh pixels, even right after a previous read.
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


def _ref(window):
    return _Window(window["pid"], window["id"], window["app"], window["title"], window.get("process_start"))


def _owner(w):
    return w.pid, w.process_start


def _app_name(name):
    name = name.strip().casefold().removesuffix(".app").removesuffix(".exe")
    return {"访达": "finder", "訪達": "finder", "文本编辑": "textedit",
            "邮件": "mail", "郵件": "mail",
            "计算器": "calculator", "計算機": "calculator", "备忘录": "notes",
            "预览": "preview", "预覽": "preview"}.get(name, name)


def _blocked(name):
    return _app_name(name) in _TERMINALS or not name.strip()


async def _open_app(name):
    if not isinstance(name, str) or _blocked(name) or any(c in name for c in "/\\:"):
        raise ValueError("请提供非终端应用名称")
    wanted = _app_name(name)
    deadline = _now() + 12
    launched = False
    while True:
        matches = [_ref(v) for v in _native.windows() if _app_name(v["app"]) == wanted]
        if matches:
            if len({_owner(w) for w in matches}) != 1:
                raise ValueError("应用有多个进程，请用 --window 指定窗口")
            return matches[0]
        if not launched:
            _native.launch(name.strip())
            launched = True
        if _now() >= deadline:
            raise RuntimeError(f"等待 {name} 窗口超时")
        await _aio.sleep(.2)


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
    owners: dict

    def target(self, action, image):
        if action["action"] in _POINTER:
            if image is None:
                raise ValueError("纯控件树模式不能使用截图坐标")
            mapped = _native.map_pointer(image, action)
            key = "1" if action["action"] == "drag" else ""
            return _hit(self.stack, (mapped["x" + key], mapped["y" + key]))
        if "node" in action:
            return self.owners.get(action["node"])
        return self.active.id if self.active else None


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


class _Desktop:
    """One display stream, or a private composite of only the pinned process's windows."""
    def __init__(self, app, tree_only):
        if app and app.process_start is None:
            raise ValueError("无法验证应用进程，未开始采集")
        self.binding = _owner(app) if app else None
        self.tree_only = tree_only
        self.target = app
        self.streams = {}
        self.failed = None
        self.cache_context = None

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
                        raise RuntimeError("frame_window_mismatch") from exc
                    raise
            stream = self.streams[key]
            try:
                shot = stream.read(verify)
            except RuntimeError as exc:
                if str(exc) == "stale_frame" and self.binding:
                    stream.stream.close()
                    del self.streams[key]
                    raise RuntimeError("frame_window_mismatch") from exc
                self.failed = stream.failed
                raise
            if shot["window"] != item:
                raise RuntimeError("frame_window_mismatch")
            if not self.binding:
                return shot
            layers.append((item["bounds"], shot["png"]))
        width, height, png = _native.compose_windows(surface["bounds"], layers, width)
        return dict(window=surface, frame=(surface["id"], surface["bounds"], width, height),
                    width=width, height=height, png=png)

    def capture(self, verify=False):
        started = _now()
        layout = _native.desktop_layout(self.binding)
        surface, stack = layout["surface"], layout["windows"]
        hidden, visible = set(layout["hidden"]), layout["visible"]
        eligible = [v for v in stack if v["id"] not in hidden and not _blocked(v["app"])]
        # A vanished target must never turn a pending key into input for another app.
        if self.target:
            candidates = [v for v in eligible if _owner(_ref(v)) == _owner(self.target)]
        else:
            front = next((v for v in stack if visible[v["id"]]), None)
            candidates = [v for v in eligible if front and _owner(_ref(v)) == _owner(_ref(front))]
        active = _ref(candidates[0]) if candidates else None
        if active and self.target:
            for v in candidates:
                if v["id"] == self.target.id and visible[v["id"]]:
                    active = _ref(v)
                    break

        trees, masks = {}, []
        for v in stack:
            key = v["id"]
            selected = active and _owner(_ref(v)) == _owner(active)
            if key in hidden or _blocked(v["app"]):
                masks.extend(visible[key])
                continue
            if (self.tree_only or not visible[key]) and not selected:
                continue
            try:
                tree = _native.tree(key)
            except RuntimeError:
                # An unreadable unrelated window contributes neither labels nor pixels.
                masks.extend(visible[key])
                continue
            if tree["window"] != v:
                raise RuntimeError("frame_window_mismatch")
            # macOS lists its recording badge as a layer-zero AXDialog owned
            # by the shared application. Capturing that window never yields a frame.
            if any(n.get("name") == "WindowSharingSessionButton"
                   and n["role"] == "AXButton" for n in tree["nodes"]):
                continue
            trees[key] = tree
            masks.extend(n.get("bounds") or v["bounds"] for n in tree["nodes"] if n.get("protected"))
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
        if _native.desktop_layout(self.binding) != layout:
            raise RuntimeError("frame_window_mismatch")
        if image and masks:
            image = _native.mask_protected(dict(window=surface, nodes=[
                dict(protected=True, bounds=r) for r in masks]), image)
        if image:
            self.cache_context = context
        image_hash = image and _image_fingerprint(image["png"])
        frames = {}
        for key, tree in trees.items():
            w = _ref(tree["window"])
            frames[key] = _observation(w, tree, image, started, surface=surface, image_hash=image_hash)
        if active and active.id not in frames:
            active = next((_ref(v) for v in candidates if v["id"] in frames), None)
        rows, owners = [], {}
        truncated = False
        if active:
            keys = [v["id"] for v in candidates if v["id"] in frames]
            keys.sort(key=lambda key: key != active.id)
            for key, limit in _window_limits(keys, frames).items():
                frame = frames[key]
                truncated |= frame.truncated or limit < len(frame.rows)
                if not limit:
                    continue
                selected = frame.rows
                if limit < len(selected):
                    # Keep focused and interactive controls even near the end.
                    selected, _ = _table(dict(trees[key], window=surface), image, limit=limit)
                for row in selected:
                    owners[row["id"]] = key
                    rows.append(row)
        scene = _Scene(stack, frames, active, owners)
        base = frames[active.id] if active else _observation(_ref(surface),
            dict(window=surface, nodes=[], truncated=False), None, started)
        fp = (active, rows, image_hash)
        return base._replace(rows=rows, truncated=truncated, image=image, fingerprint=fp, scene=scene)

    def dispatch(self, action, presented, previous, last):
        if "node" in action and self.target != presented.scene.active:
            raise ValueError("操作目标已切换，请等待新的控件树")
        key = (self.target.id if self.target and action["action"] in ("key", "type")
               else presented.scene.target(action, presented.image))
        if key not in presented.scene.frames:
            raise ValueError("没有可操作的目标窗口，请先打开应用或定位可见窗口")
        expected = next(w for w in presented.scene.stack if w["id"] == key)
        old = presented.scene.frames[key]
        if action["action"] in ("key", "type"):
            if not self.target or self.target.id != key:
                raise ValueError("输入目标已变化，请重新观察")
        else:
            previous, last = old, None

        def capture():
            nonlocal current
            # The compositor may update the window stack during AX traversal.
            # Discard the inconsistent observation and recheck before sending.
            # Input delivery is deliberately outside this retry.
            for attempt in range(3):
                try:
                    current = self.capture(True)
                    break
                except RuntimeError as exc:
                    if str(exc) != "frame_window_mismatch" or attempt == 2:
                        raise
            frame = current.scene.frames.get(key)
            now = next((w for w in current.scene.stack if w["id"] == key), None)
            if (not frame or not now or _owner(_ref(now)) != _owner(_ref(expected))
                    or now["bounds"] != expected["bounds"]
                    or current.scene.target(action, current.image) != key):
                raise ValueError("目标窗口已变化，请重新观察")
            return frame

        def send(a):
            if a["action"] in _POINTER:
                if current.scene.target(a, current.image) != key:
                    raise ValueError("目标已被遮挡，已跳过操作")
                a = _native.map_pointer(current.image, a)
            window = next(v for v in current.scene.stack if v["id"] == key)
            return _native.desktop_act(window, a, private=bool(self.binding))

        current = None
        result, frame, sent = _dispatch(action, old, previous, last, capture, send)
        self.target = _ref(next(v for v in current.scene.stack if v["id"] == key))
        return result, frame, sent


class _Dive:
    """The sampler and input delivery share one event loop and serialize native calls."""

    def __init__(self, computer):
        self.base = computer
        self.loop = _aio.new_event_loop()
        self.lock = _aio.Lock()
        self.frames = _deque(maxlen=8)
        self.notes = _deque(maxlen=5)
        self.presented = None
        self.completed = 0
        self.error = None
        self.window = None
        self.updated = _aio.Event()
        _threading.Thread(target=self.loop.run_forever, daemon=True).start()

    async def run(self, coro):
        return await _aio.wrap_future(_aio.run_coroutine_threadsafe(coro, self.loop))

    async def windows(self):
        return [w for w in await self.base.windows() if not _blocked(w.app)]

    async def resolve(self, query):
        windows = await self.windows()
        if ":" in query and query.split(":")[0].isdecimal():
            return _unique([w for w in windows if w.id == query])
        if query.isdecimal():
            return _unique([w for w in windows if w.id.split(":")[-1] == query])
        exact = [w for w in windows if _app_name(query) == _app_name(w.app)]
        return _unique(exact or [w for w in windows
                                 if query.casefold() in f"{w.app} {w.title}".casefold()])

    async def start(self, query, app, tree_only):
        self.tree_only = tree_only
        self.scope = "window" if query else "app" if app else "screen"
        self.source = None
        self.desktop = None
        if not query:
            self.desktop = _Desktop(await _open_app(app) if app else None, tree_only)
            self.source = self.desktop
        else:
            self.window = await self.resolve(query)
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
        self.worker = _aio.create_task(self.sample())
        return await self.present()

    def capture(self, verify=False):
        if self.desktop:
            return self.desktop.capture(verify)
        started = _now()
        image = self.source.read(verify) if self.source else None
        snapshot = self.source.stream.tree() if self.source else _native.tree(self.window.id)
        if image and snapshot["window"] != image["window"]:
            image = self.source.read(True)
            snapshot = self.source.stream.tree()
        frame = _observation(self.window, snapshot, image, started)
        if image and frame.image is not image:
            # Never pair unmasked cached pixels with a later tree after a
            # protected field disappears.
            self.source.image = frame.image
        return frame

    async def sample(self):
        while True:
            try:
                async with self.lock:
                    self.frames.append(self.capture(self.completed > 0))
                    self.error = None
            except Exception as exc:
                self.error = str(exc)
            self.updated.set()
            await _aio.sleep(0.15)

    async def present(self):
        # Ignore even a successful read if it started before the cell returned.
        before = self.presented
        start = _now()
        last = None
        changed = False
        stable = False
        while True:
            self.updated.clear()
            try:
                await _aio.wait_for(self.updated.wait(), start + 2.5 - _now())
            except _aio.TimeoutError:
                break
            if self.error is not None:
                last = None
                if (before is None and self.error != "frame_window_mismatch") or (self.source and self.source.failed):
                    raise RuntimeError(self.error)
                continue
            frame = self.frames[-1]
            if frame.started < start:
                continue
            if last is None or last.fingerprint != frame.fingerprint:
                quiet_since = frame.started
            # The first AX query can itself start WebKit accessibility.
            # Wait for a quiet sample pair on startup and after cu.open too.
            changed |= before is None or frame.fingerprint != before.fingerprint
            last = frame
            if not frame.busy and frame.started - quiet_since >= 0.30 and (
                    changed or frame.started - start >= 1.5):
                stable = True
                break
        if self.error is not None or last is None:
            raise RuntimeError(self.error or "未能在 2.5 秒内取得新的窗口状态")
        self.presented = last
        self.previous = last
        self.last_action = None
        if self.desktop:
            self.window = last.scene.active
            if self.window:
                self.desktop.target = self.window
                self.previous = last.scene.frames[self.window.id]
        cu._tables = {self.window: last.rows}
        result = dict(scope=self.scope, app=self.window.app if self.window else None,
                      window_id=self.window.id if self.window else None, title=last.title,
                      tree=_format_table(last.rows), truncated=last.truncated,
                      settled=stable, completed_calls=self.completed, notes=list(self.notes))
        self.completed = 0
        if self.desktop and self.window:
            # Only name windows of the target process. Never serialize the
            # global window list, AX IDs, or the previous application's tree.
            result["windows"] = [
                dict(title=v["title"], active=v["id"] == self.window.id,
                     indices=[i for i, row in enumerate(last.rows)
                              if last.scene.owners[row["id"]] == v["id"]])
                for v in last.scene.stack
                if _owner(_ref(v)) == _owner(self.window) and v["id"] in last.scene.frames]
        if last.image:
            result["screenshot_width"] = last.image["width"]
            result["screenshot_height"] = last.image["height"]
            result["image"] = "data:image/png;base64," + _base64.b64encode(last.image["png"]).decode()
        return result

    async def open(self, name):
        async with self.lock:
            if self.scope != "screen":
                raise ValueError("当前采集范围禁止切换应用")
            if self.desktop.failed:
                raise RuntimeError(self.desktop.failed)
            target = await _open_app(name)
            self.desktop.target = target
            self.frames.clear()
            self.presented = None
            self.window = target
            self.completed += 1
            cu._tables = {}
            return target.app

    async def act(self, w, action):
        async with self.lock:
            if w != self.window or not self.presented:
                raise ValueError("请在打开应用后结束当前代码块，等待新观察")
            if self.source and self.source.failed:
                raise RuntimeError(self.source.failed)
            # A transient sampler mismatch still requires a successful fresh
            # check in desktop.dispatch before any action may be posted.
            if self.error and not (self.desktop and self.error == "frame_window_mismatch"):
                raise RuntimeError(self.error)
            if self.desktop:
                result, self.previous, self.last_action = self.desktop.dispatch(
                    action, self.presented, self.previous, self.last_action)
            else:
                send = self.source.stream.act if self.source else lambda a: _native.act(w.id, a)
                result, self.previous, self.last_action = _dispatch(
                    action, self.presented, self.previous, self.last_action,
                    lambda: self.capture(verify=True), send)
            self.completed += 1
            self.frames.clear()
            return self.last_action["action"], result["via"]


_dive = _Dive(cu)


class _Actions(_Controls):
    """Bind shared CU actions to the runtime's implicit target."""

    async def open(self, name):
        app = await _dive.run(_dive.open(name))
        print(f"open: {app}")

    async def click(self, index):
        return await super().click(_dive.window, index)

    async def press(self, index):
        return await super().press(_dive.window, index)

    async def focus(self, index):
        return await super().focus(_dive.window, index)

    async def click_at(self, x, y, count=1, button="left", modifiers=None):
        return await super().click_at(_dive.window, x, y, count, button, modifiers)

    async def move(self, x, y):
        return await super().move(_dive.window, x, y)

    async def drag(self, x1, y1, x2, y2, modifiers=None):
        return await super().drag(_dive.window, x1, y1, x2, y2, modifiers)

    async def scroll(self, x, y, direction, amount=3):
        return await super().scroll(_dive.window, x, y, direction, amount)

    async def type(self, text):
        return await super().type(_dive.window, text)

    async def key(self, key, modifiers=None):
        return await super().key(_dive.window, key, modifiers)

    async def _send(self, w, action):
        method, via = await _dive.run(_dive.act(w, action))
        print(f"{method}: posted via {via}")

    def note(self, text):
        if not isinstance(text, str) or not text.strip():
            raise ValueError("笔记不能为空")
        _dive.notes.append(text.strip()[:500])


cu = _Actions()
