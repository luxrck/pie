"""Loaded after pie-cu's cu.py in a dedicated IPython process."""
import asyncio as _aio
from collections import deque as _deque
import threading as _threading
from time import monotonic as _now


def _choose(windows, query, task):
    if query:
        if query.isdecimal():
            matches = [w for w in windows if w.id == int(query)]
        else:
            matches = [w for w in windows if query.casefold() in f"{w.app} {w.title}".casefold()]
        if len(matches) != 1:
            raise ValueError(f"窗口 {query!r} 匹配到 {len(matches)} 个结果，请用 --list-windows 查看并指定 ID")
        return matches[0]
    if not windows:
        raise RuntimeError("没有可用窗口")
    # Prefer an application explicitly named in the task to the launching terminal.
    return next((w for w in windows if w.app and w.app.casefold() in task.casefold()), windows[0])


class _Frame(_NamedTuple):
    started: float
    state: object
    fingerprint: tuple
    busy: bool


def _identity(e):
    return (e.role, e.label, e.automation_id, e.parent_index, e.frame, e.enabled, e.value)


class _Dive:
    """The sampler and input delivery share one event loop and serialize native calls."""

    def __init__(self, computer):
        self.base = computer
        self.loop = _aio.new_event_loop()
        self.lock = _aio.Lock()
        self.frames = _deque(maxlen=8)
        self.presented = None
        self.error = None
        self.window = None
        self.updated = _aio.Event()
        _threading.Thread(target=self.loop.run_forever, daemon=True).start()

    async def run(self, coro):
        return await _aio.wrap_future(_aio.run_coroutine_threadsafe(coro, self.loop))

    async def windows(self):
        result = await driver.list_windows(sdk.ListWindowsInput(pid=None, on_screen_only=True))
        return [_Window(v.pid, v.window_id, v.app_name, v.title) for v in result.windows
                if v.pid and not v.minimized and v.layer in (None, 0) and v.on_current_space is not False]

    async def start(self, query, task, tree_only):
        self.window = _choose(await self.windows(), query, task)
        self.tree_only = tree_only
        self.worker = _aio.create_task(self.sample())
        return await self.present()

    async def capture(self):
        w = self.window
        started = _now()
        s = await driver.get_window_state(sdk.GetWindowStateInput(
            pid=w.pid, window_id=w.id, session=None, query=None,
            include_accessibility_tree=True, include_screenshot=not self.tree_only,
            screenshot_out_file=None, max_elements=150, max_depth=None,
            max_dimension=None, max_image_dimension=1280, timeout_ms=2000,
        ))
        if (s.pid, s.window_id) != (w.pid, w.id):
            raise RuntimeError("目标窗口已失效")
        if "screen_locked" in (s.degraded_reason or ""):
            raise RuntimeError("屏幕已锁定，请解锁后重试")
        if self.tree_only and not s.tree_markdown:
            raise RuntimeError(s.degraded_reason or "无法获取控件树，请检查辅助功能权限")
        if not self.tree_only and (not s.images or s.screenshot_frame_valid is False):
            raise RuntimeError(s.degraded_reason or "无法截图，请检查屏幕录制权限")
        pixels = None if self.tree_only else hash(s.images[0].data_base64)
        busy = any(e.role.lower() in ("axprogressindicator", "progressbar", "axbusyindicator")
                   for e in (s.elements or []))
        return _Frame(started, s, (s.window_title, s.tree_markdown, pixels), busy)

    async def sample(self):
        while True:
            try:
                async with self.lock:
                    self.frames.append(await self.capture())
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
                if before is None:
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
        self.used = False
        s = last.state
        result = dict(app=self.window.app, window_id=self.window.id, title=s.window_title,
                      tree=s.tree_markdown or "", truncated=s.truncated,
                      warning=s.degraded_reason, settled=stable)
        if not self.tree_only:
            image = s.images[0]
            result["image"] = f"data:{image.mime_type};base64,{image.data_base64}"
        return result

    async def act(self, w, method, *args):
        async with self.lock:
            if w != self.window or not self.presented or self.used:
                raise ValueError("窗口或帧已失效，每步只允许一个动作")
            self.used = True
            current = await self.capture()
            if method == "click":
                index = args[0]
                def find(frame):
                    return next((e for e in frame.state.elements or [] if e.element_index == index), None)
                old, new = find(self.presented), find(current)
                if (not old or not old.element_token or not new or not new.element_token
                        or new.enabled is False or _identity(old) != _identity(new)
                        or current.fingerprint[:2] != self.presented.fingerprint[:2]):
                    raise ValueError("控件不存在或已经变化，已跳过点击，请根据新画面重新决定")
                # The native token can be snapshot-bound. Bind the refreshed token
                # only after checking it against the exact frame the model saw.
                self.base._tokens[w] = {index: new.element_token}
            elif current.fingerprint[:2] != self.presented.fingerprint[:2]:
                raise ValueError("窗口内容已变化，已跳过输入，请根据新画面重新决定")
            return await getattr(self.base, method)(w, *args)


_dive = _Dive(cu)


class _Actions:
    async def click(self, w, index, count=1):
        return await _dive.run(_dive.act(w, "click", index, count))

    async def type(self, w, text):
        return await _dive.run(_dive.act(w, "type", text))

    async def key(self, w, key, modifiers=None):
        return await _dive.run(_dive.act(w, "key", key, modifiers))


cu = _Actions()
