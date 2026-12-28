"""Loaded after pie-cu's cu.py in a dedicated IPython process."""
import re as _re
from pathlib import Path as _Path
import sys as _sys
from collections import deque as _deque
import threading as _threading


# Sending input to the terminal running Dive can inject shell commands or
# interrupt Dive itself. Never use window order or a terminal title as a hint.
_TERMINALS = {"kaku", "terminal", "终端", "iterm", "iterm2", "ghostty", "warp", "kitty",
              "alacritty", "wezterm", "windows terminal", "windowsterminal", "powershell"}


def _unique(matches):
    if len(matches) != 1:
        raise ValueError(f"匹配到 {len(matches)} 个窗口，请用 --list-windows 查看，再用 --window 指定 ID")
    return matches[0]


def _mentioned(name, task):
    # Permit Chinese next to Latin names ("用blender做"), but not Code in Xcode.
    return bool(name and _re.search(r"(?<![a-z0-9])" + _re.escape(name) + r"(?![a-z0-9])", task))


class _Frame(_NamedTuple):
    started: float
    title: str
    rows: list
    truncated: bool
    image: dict
    fingerprint: tuple
    busy: bool


def _installed():
    if _sys.platform != "darwin":
        return set()
    roots = ["/Applications", "/System/Applications", "/System/Applications/Utilities",
             _Path.home() / "Applications"]
    return {path.stem.casefold() for root in roots for path in _Path(root).glob("*.app")}


def _controls_at(rows, x, y):
    hits = []
    for row in rows:
        if row["rect"]:
            left, top, width, height = row["rect"]
            if left <= x < left + width and top <= y < top + height:
                hits.append(row)
    return hits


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
            if not any(v["id"] == self.window.id and v["pid"] == self.window.pid
                       and v["app"] == self.window.app for v in _native.windows()):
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
            # Idle and stalled sources both report frame_timeout. Recheck
            # periodically and before using an old frame to direct input.
            age = _now() - self.verified
            if age < (0.25 if verify else 1.0):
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
        return [w for w in await self.base.windows() if w.app.casefold() not in _TERMINALS]

    async def resolve(self, query, task):
        windows = await self.windows()
        if query:
            if ":" in query and query.split(":")[0].isdecimal():
                return _unique([w for w in windows if w.id == query])
            if query.isdecimal():
                return _unique([w for w in windows if w.id.split(":")[-1] == query])
            exact = [w for w in windows if query.casefold() == w.app.casefold()]
            return _unique(exact or [w for w in windows
                                     if query.casefold() in f"{w.app} {w.title}".casefold()])

        task = task.casefold()
        names = _installed() | {w.app.casefold() for w in windows}
        names = {name for name in names if _mentioned(name, task)}
        if len(names) != 1 or names & _TERMINALS:
            raise ValueError("无法唯一确定目标应用，请用 --list-windows 查看，再用 --window 指定目标")
        name = names.pop()
        matches = [w for w in windows if w.app.casefold() == name]
        if matches:
            return _unique(matches)

        opened = await self.base.open(name)
        return _unique([w for w in await self.windows() if (w.pid, w.id) == (opened.pid, opened.id)])

    async def start(self, query, task, tree_only):
        self.window = await self.resolve(query, task)
        self.tree_only = tree_only
        self.source = None
        if not tree_only:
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
        started = _now()
        # The tree can change sooner than an idle stream publishes its
        # first post-action image. Verify before the 300 ms settle cutoff.
        image = self.source.read(verify or self.completed > 0) if self.source else None
        snapshot = self.source.stream.tree() if self.source else _native.tree(self.window.id)
        window = snapshot["window"]
        if window["id"] != self.window.id:
            raise RuntimeError("目标窗口已失效")
        rows, truncated = _table(snapshot, image)
        busy = any(e["role"].casefold() in ("axprogressindicator", "progressbar", "axbusyindicator")
                   for e in snapshot["nodes"])
        fingerprint = (window["title"], rows, image and hash(image["png"]))
        return _Frame(started, window["title"], rows, truncated, image, fingerprint, busy)

    async def sample(self):
        while True:
            try:
                async with self.lock:
                    self.frames.append(self.capture())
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
                if before is None or (self.source and self.source.failed):
                    raise RuntimeError(self.error)
                continue
            frame = self.frames[-1]
            if frame.started < start:
                continue
            if before is None:
                last = frame
                stable = not frame.busy
                break
            if last is None or last.fingerprint != frame.fingerprint:
                quiet_since = frame.started
            changed |= frame.fingerprint != before.fingerprint
            last = frame
            if not frame.busy and frame.started - quiet_since >= 0.30 and (
                    changed or frame.started - start >= 1.5):
                stable = True
                break
        if self.error is not None or last is None:
            raise RuntimeError(self.error or "未能在 2.5 秒内取得新的窗口状态")
        self.presented = last
        cu._tables = {self.window: last.rows}
        result = dict(app=self.window.app, window_id=self.window.id, title=last.title,
                      tree=_format_table(last.rows), truncated=last.truncated,
                      settled=stable, completed_calls=self.completed, notes=list(self.notes))
        self.completed = 0
        if last.image:
            result["screenshot_width"] = last.image["width"]
            result["screenshot_height"] = last.image["height"]
            result["image"] = "data:image/png;base64," + _base64.b64encode(last.image["png"]).decode()
        return result

    async def act(self, w, action):
        async with self.lock:
            if w != self.window or not self.presented:
                raise ValueError("目标窗口或帧已失效")
            method = action["action"]
            if self.error or (self.source and self.source.failed):
                raise RuntimeError(self.error or self.source.failed)
            if self.completed and method in ("type", "key"):
                # A shortcut may have changed focus or edited the document.
                title = self.presented.title.lstrip("* ")
                if not any(v.id == w.id and v.title.lstrip("* ") == title for v in await self.windows()):
                    raise ValueError("目标窗口已变化，已停止后续输入")
            else:
                self.check(action)
            result = self.source.stream.act(action) if self.source else _native.act(w.id, action)
            self.completed += 1
            return result["via"]

    def check(self, action):
        current = self.capture(verify=True)
        method = action["action"]
        if method in ("click", "move", "drag", "scroll"):
            if self.tree_only:
                raise ValueError("纯控件树模式不能使用截图坐标")
            old = self.presented
            if current.title != old.title or current.image["frame"] != old.image["frame"]:
                raise ValueError("窗口已变化，已跳过坐标操作")
            for suffix in ("1", "2") if method == "drag" else ("",):
                x, y = action["x" + suffix], action["y" + suffix]
                if not (0 <= x < old.image["width"] and 0 <= y < old.image["height"]):
                    raise ValueError("坐标不在截图范围内")
                if _controls_at(old.rows, x, y) != _controls_at(current.rows, x, y):
                    raise ValueError("目标控件已变化，已跳过坐标操作")
            before, after = old.image["png"], current.image["png"]
            if before != after and not _native.same_target(action, before, after):
                raise ValueError("目标区域已变化，已跳过坐标操作，请根据新画面重新决定")
        elif current.fingerprint[:2] != self.presented.fingerprint[:2]:
            if method in ("press", "focus"):
                raise ValueError("控件已经变化，已跳过点击，请根据新画面重新决定")
            raise ValueError("窗口内容已变化，已跳过输入，请根据新画面重新决定")


_dive = _Dive(cu)


class _Actions(_Controls):
    async def _send(self, w, action):
        via = await _dive.run(_dive.act(w, action))
        print(f"{action['action']}: posted via {via}")

    def note(self, text):
        if not isinstance(text, str) or not text.strip():
            raise ValueError("笔记不能为空")
        _dive.notes.append(text.strip()[:500])


cu = _Actions()
