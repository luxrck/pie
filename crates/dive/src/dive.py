"""Dive's implicit-target IPython API."""
import re as _re


_sensitive = _re.compile(
    r"password|passwd|secret|token|api[_ -]?key|authorization|bearer |private key|密码|验证码|"
    r"\b\d{4,8}\b|(?:\d[ -]?){13,}|[\w.-]+@[\w.-]+|[A-Za-z0-9_-]{28,}", _re.I)


class _Dive(_Runtime):
    def __init__(self, computer):
        super().__init__(computer)
        self.commands = _deque(maxlen=12)
        self.tasks = []
        self.typed = None
        self.attempts = _deque(maxlen=8)
        self.batch = []
        self.batches = _deque(maxlen=3)
        self.avoid = None
        self.finished = False
        self.failed = False
        self.blocked = False

    async def present(self):
        frame = await super().present()
        if self.correcting:
            self.typed = None
            self.attempts.clear()
            self.batches.clear()
            self.avoid = None
            self.finished = False
        elif self.batch:
            self.review(frame)
        elif len(self.recent_views) > 1 and self.recent_views[-1] is not self.recent_views[-2]:
            self.avoid = None
        self.batch.clear()
        self.failed = False
        if self.blocked:
            frame["blocked"] = True
            self.blocked = False
        frame["commands"] = list(self.commands)
        frame["tasks"] = list(self.tasks)
        if self.finished:
            frame["finished"] = True
        return frame

    def review(self, frame):
        # Compare actual operations, ignoring moves, waits and Python syntax.
        # A repeated sequence may still be scrolling through different pages.
        batch = tuple(self.batch)
        history = self.batches
        view = self.recent_views[-1]
        unchanged = len(self.recent_views) > 1 and view is self.recent_views[-2]
        repeated = history and history[-1][0] == batch
        self.avoid = None
        if self.failed:
            self.avoid = batch[0]
            hint = "Partial delivery. Do not replay the delivered prefix."
        elif (len(history) >= 3 and batch == history[-2][0] and history[-1][0] == history[-3][0]
              and view is history[-2][1] and history[-1][1] is history[-3][1]):
            self.avoid = history[-1][0][0]
            hint = "The same sequence returned to the same views twice."
        elif repeated and unchanged:
            self.avoid = batch[0]
            hint = "Repeated actions without visible progress."
        elif repeated:
            hint = "Same actions again. Verify actual progress before repeating."
        elif len(history) >= 2 and any(k[0] == "type" for k in batch):
            # Different input can mean real progress (e.g. filling a form).
            # Flag repeated probes without forbidding the next distinct value.
            def pattern(actions):
                return [k[:-1] if k[0] == "type" else k for k in actions]
            hint = ("Repeated input pattern. Use the results you have; avoid redundant checks."
                    if pattern(batch) == pattern(history[-1][0]) == pattern(history[-2][0]) else "")
        else:
            hint = ""
        history.append((batch, view))
        if self.avoid:
            hint += " The same starting action will be blocked. Change approach or report the blocker."
        if hint:
            frame["feedback"] = (frame.get("feedback", "") + " " + hint).strip()

    def check(self):
        if _host_call("continue") is not True:
            raise RuntimeError("User correction pending. Skip remaining actions.")
        if self.finished:
            raise ValueError("Task finished. Answer directly without calling cu.")

    def describe(self, action):
        name = action["action"]
        if name == "type":
            text = action["text"]
            if self.previous.protected or _sensitive.search(text):
                return "cu.type([redacted])"
            preview = text if len(text) <= 160 else text[:100] + "…" + text[-55:]
            return f"cu.type({preview!r})"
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

    def guard(self, command, key):
        self.check()
        if key and not self.batch and key == self.avoid:
            self.blocked = True
            raise ValueError("Repeated action sequence blocked. Inspect the current result or change approach.")
        if command.startswith(("cu.key(", "cu.type(", "cu.wheel(")):
            return
        if len(self.attempts) == 8 and _now() - self.attempts[0][0] >= 1:
            if all(c == command and view == self.recent_views[-1] for _, c, view in self.attempts):
                raise ValueError("Repeated command without progress. Change approach or report the blocker.")

    def posted(self, command, key):
        self.commands.append(command)
        self.batch.append(key)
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
        key = ("open", command)
        _dive.guard(command, key)
        start = _now()
        try:
            app = await _dive.run(_dive.open(name))
        finally:
            _dive.timings.append(f"open={round((_now() - start) * 1000)}ms")
        _dive.posted(command, key)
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
        if action["action"] == "type":
            if not w or not _dive.presented:
                raise ValueError("Observe the target window before typing.")
            frame = _dive.previous
            target = frame.focus_key or frame.focus
            typed = (w.id, target, hash(action["text"]))
            if _dive.typed == typed:
                raise ValueError("Duplicate text at the same focus. Verify the field before continuing.")
        command = _dive.describe(action)
        key = (action["action"], w.id if w else None, command)
        if action["action"] == "type":
            key = ("type", *typed)
        elif action["action"] in ("drag", "scroll"):
            key += ((_dive.moved or _dive.position or ())[:2], tuple(action.get("modifiers", ())))
        elif action["action"] == "move":
            key = None
        _dive.guard(command, key)
        start = _now()
        try:
            method, via = await _dive.run(_dive.act(w, action))
        finally:
            name = "wheel" if action["action"] == "scroll" else action["action"]
            _dive.timings.append(f"{name}={round((_now() - start) * 1000)}ms")
        if method == "type":
            _dive.typed = (_dive.window.id, _dive.previous.focus_key or _dive.previous.focus, hash(action["text"]))
        elif method == "key":
            _dive.typed = None
        if method == "move":
            _dive.commands.append(command)
        else:
            _dive.posted(command, key)
        if method == "scroll":
            method = "wheel"
        print(f"{method}: posted via {via}")

    async def task(self, text):
        if not isinstance(text, str) or not text.strip():
            raise ValueError("Expected a nonempty subgoal (12 maximum)")
        goal = text.strip()[:180]
        for task in _dive.tasks:
            if task["goal"] == goal:
                return task["id"]
        if len(_dive.tasks) >= 12:
            raise ValueError("Too many subgoals (12 maximum)")
        _dive.tasks.append(dict(id=len(_dive.tasks) + 1, goal=goal, done=False))
        return len(_dive.tasks)

    async def done(self, task=None):
        if task is None:
            _dive.check()
            if _dive.completed:
                raise ValueError("Wait for the next observation before finishing.")
            _dive.finished = True
            return
        if type(task) is not int or not 1 <= task <= len(_dive.tasks):
            raise ValueError("Unknown subgoal ID")
        _dive.tasks[task - 1]["done"] = True

    def note(self, text):
        if not isinstance(text, str) or not text.strip():
            raise ValueError("笔记不能为空")
        _dive.notes.append(text.strip()[:500])
        return _NoteSaved()


cu = _Actions()
