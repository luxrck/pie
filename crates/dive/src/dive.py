"""Dive's implicit-target IPython API."""
_dive = _Runtime(cu)


class _NoteSaved:
    """The note is already recorded. Awaiting this receipt has no side effects."""

    def __await__(self):
        return iter(())

    def __repr__(self):
        return "note saved"


class _Actions(_Controls):
    """Bind shared CU actions to the runtime's implicit target."""

    async def open(self, name):
        start = _now()
        try:
            app = await _dive.run(_dive.open(name))
        finally:
            _dive.timings.append(f"open={round((_now() - start) * 1000)}ms")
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

    async def _send(self, w, action):
        start = _now()
        try:
            method, via = await _dive.run(_dive.act(w, action))
        finally:
            name = "wheel" if action["action"] == "scroll" else action["action"]
            _dive.timings.append(f"{name}={round((_now() - start) * 1000)}ms")
        if method == "scroll":
            method = "wheel"
        print(f"{method}: posted via {via}")

    def note(self, text):
        if not isinstance(text, str) or not text.strip():
            raise ValueError("笔记不能为空")
        _dive.notes.append(text.strip()[:500])
        return _NoteSaved()


cu = _Actions()
