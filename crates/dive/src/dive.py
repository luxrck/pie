"""Dive's implicit-target IPython API."""


class _Dive(_Runtime):
    def __init__(self, computer):
        super().__init__(computer)
        self.commands = _deque(maxlen=12)
        self.tasks = []
        self.typed = None
        self.attempts = _deque(maxlen=8)

    async def present(self):
        frame = await super().present()
        if self.correcting:
            self.typed = None
            self.attempts.clear()
        frame["commands"] = list(self.commands)
        frame["tasks"] = list(self.tasks)
        return frame

    def check(self):
        if _host_call("continue") is not True:
            raise RuntimeError("User correction pending. Skip remaining actions.")

    def describe(self, action):
        name = action["action"]
        if name == "type":
            return f"cu.type({len(action['text'])} chars)"
        if name == "key":
            return f"cu.key({action['key']})"
        if name == "scroll":
            return f"cu.wheel(dx={action['dx']}, dy={action['dy']})"
        if name == "move":
            return f"cu.move({action['x']}, {action['y']})"
        if name == "drag":
            return f"cu.drag({action['x2']}, {action['y2']})"
        if not self.presented:
            return "cu.click"
        point = None
        if "node" in action:
            point = (action["x"], action["y"])
        elif self.moved:
            point = self.moved[:2]
        method = {("left", 2): "double_click", ("right", 1): "right_click",
                  ("middle", 1): "middle_click"}.get((action.get("button", "left"), action.get("count", 1)), "click")
        label = ""
        if point:
            hits = _controls_at(self.presented.rows, *point)
            if hits:
                row = min(hits, key=lambda r: r["rect"][2] * r["rect"][3])
                label = f" on {row['role']} {row['label']}"[:110]
            if self.grid:
                image = self.presented.image
                point = tuple(round(v * 1000 / image[d]) for v, d in zip(point, ("width", "height")))
        return f"cu.{method}{point or '()'}{label}"

    def guard(self, command):
        self.check()
        if command.startswith(("cu.key(", "cu.type(", "cu.wheel(")):
            return
        if len(self.attempts) == 8 and _now() - self.attempts[0][0] >= 1:
            if all(c == command and view == self.recent_views[-1] for _, c, view in self.attempts):
                raise ValueError("Repeated command without progress. Change approach or report the blocker.")

    def posted(self, command):
        self.commands.append(command)
        self.attempts.append((_now(), command, self.recent_views[-1]))


_dive = _Dive(cu)


class _NoteSaved:
    """The note is already recorded. Awaiting this receipt has no side effects."""

    def __await__(self):
        return iter(())

    def __repr__(self):
        return "note saved"


class _Actions(_Controls):
    """Bind shared CU actions to the runtime's implicit target."""

    async def open(self, name):
        command = f"cu.open({str(name)[:80]})"
        _dive.guard(command)
        start = _now()
        try:
            app = await _dive.run(_dive.open(name))
        finally:
            _dive.timings.append(f"open={round((_now() - start) * 1000)}ms")
        _dive.posted(command)
        _dive.typed = None
        print(f"open: {app}")

    def _frame(self, w):
        return _dive.presented

    async def click(self, *, element=None):
        return await super().click(_dive.window, element=element)

    async def double_click(self):
        await self._send(_dive.window, dict(action="click", count=2))

    async def right_click(self):
        await self._send(_dive.window, dict(action="click", button="right"))

    async def middle_click(self):
        await self._send(_dive.window, dict(action="click", button="middle"))

    async def move(self, x, y):
        return await super().move(_dive.window, x, y)

    async def drag(self, x, y, modifiers=None):
        """Drag from the last move to the destination in the current coordinate space."""
        await self._send(_dive.window, dict(action="drag", x2=x, y2=y, modifiers=modifiers or []))

    async def wheel(self, direction, amount=3):
        await self._send(_dive.window, self._scroll(direction, amount))

    async def type(self, text, *, element=None, x=None, y=None):
        return await super().type(_dive.window, text, element=element, x=x, y=y)

    async def key(self, key, modifiers=None):
        return await super().key(_dive.window, key, modifiers)

    async def wait(self, ms):
        if not 0 <= ms <= 10000:
            raise ValueError("等待时间须在 0–10000 ms 之间")
        while ms > 0:
            _dive.check()
            await super().wait(min(ms, 100))
            ms -= 100

    async def _send(self, w, action):
        if action["action"] == "type" and w and _dive.presented:
            frame = _dive.previous
            target = frame.focus_key or frame.focus
            typed = (w.id, target, action["text"])
            if _dive.typed == typed:
                raise ValueError("Duplicate text at the same focus. Verify the field before continuing.")
        command = _dive.describe(action)
        _dive.guard(command)
        start = _now()
        try:
            method, via = await _dive.run(_dive.act(w, action))
        finally:
            name = "wheel" if action["action"] == "scroll" else action["action"]
            _dive.timings.append(f"{name}={round((_now() - start) * 1000)}ms")
        if method == "type":
            _dive.typed = (_dive.window.id, _dive.previous.focus_key or _dive.previous.focus, action["text"])
        elif method == "key":
            _dive.typed = None
        if method == "move":
            _dive.commands.append(command)
        else:
            _dive.posted(command)
        if method == "scroll":
            method = "wheel"
        print(f"{method}: posted via {via}")

    async def task(self, text):
        if not isinstance(text, str) or not text.strip() or len(_dive.tasks) >= 12:
            raise ValueError("Expected a nonempty subgoal (12 maximum)")
        _dive.tasks.append(dict(id=len(_dive.tasks) + 1, goal=text.strip()[:180], done=False))
        return len(_dive.tasks)

    async def done(self, task):
        if type(task) is not int or not 1 <= task <= len(_dive.tasks):
            raise ValueError("Unknown subgoal ID")
        _dive.tasks[task - 1]["done"] = True

    def note(self, text):
        if not isinstance(text, str) or not text.strip():
            raise ValueError("笔记不能为空")
        _dive.notes.append(text.strip()[:500])
        return _NoteSaved()


cu = _Actions()
