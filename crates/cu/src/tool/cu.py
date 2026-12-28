"""Startup code loaded into the dedicated computer-use IPython namespace."""
import base64 as _base64
from typing import NamedTuple as _NamedTuple

try:
    import cua_driver as sdk
except ImportError as exc:
    raise ImportError("Install in the configured interpreter: python -m pip install ipython cua-driver==0.79.3") from exc

driver = sdk.CuaDriver.create()


class _Window(_NamedTuple):
    pid: int
    id: int
    app: str
    title: str


class _Computer:
    """Use await on all methods. See sdk and driver for the full Cua Driver API."""

    def __init__(self):
        self._tokens = {}

    async def windows(self, query=""):
        """List visible windows, optionally filtering by app or title."""
        result = await driver.list_windows(sdk.ListWindowsInput(pid=None, on_screen_only=True))
        return [
            _Window(w.pid, w.window_id, w.app_name, w.title)
            for w in result.windows
            if w.pid and query.casefold() in f"{w.app_name} {w.title}".casefold()
        ]

    async def observe(self, w, *, tree=True, screenshot=True, query=None, limit=150):
        """Print the indexed tree and/or emit a screenshot. Refresh before reusing indices."""
        self._tokens.pop(w, None)
        state = await driver.get_window_state(sdk.GetWindowStateInput(
            pid=w.pid, window_id=w.id, session=None, query=query,
            include_accessibility_tree=tree, include_screenshot=screenshot,
            screenshot_out_file=None, max_elements=limit, max_depth=None,
            max_dimension=None, max_image_dimension=None,
        ))
        if tree:
            print(state.tree_markdown or "(empty tree)")
            if state.truncated:
                print(state.truncation_hint or "(truncated)")
            self._tokens[w] = {
                e.element_index: e.element_token for e in state.elements or [] if e.element_token
            }
        if screenshot:
            if not state.images or state.screenshot_frame_valid is False:
                raise RuntimeError(state.degraded_reason or "No valid screenshot")
            for image in state.images:
                emit_image(_base64.b64decode(image.data_base64, validate=True))

    async def tree(self, w, query=None, limit=150):
        """Print only the indexed tree, optionally filtered by query."""
        await self.observe(w, query=query, limit=limit, screenshot=False)

    async def screenshot(self, w):
        """Emit only a screenshot. This invalidates previous element indices."""
        await self.observe(w, tree=False)

    def _target(self, w):
        self._tokens.pop(w, None)
        return sdk.ActionTarget.WINDOW(pid=w.pid, window_id=w.id)

    async def click(self, w, index, count=1):
        """Click a numbered element from the last tree or observe call in the background."""
        token = self._tokens.get(w, {}).get(index)
        if not token:
            raise ValueError("Unknown or stale index. Run await cu.tree(w) first.")
        return await driver.click(sdk.ClickInput(
            target=self._target(w), position=sdk.ClickPosition.ELEMENT(element_token=token),
            delivery_mode=sdk.InputDeliveryMode.BACKGROUND, session=None, button=None, count=count,
        ))

    async def type(self, w, text):
        """Send text to the target window."""
        return await driver.type_text(sdk.TypeTextInput(
            text=text, target=self._target(w), scope=None, session=None,
        ))

    async def key(self, w, key, modifiers=None):
        """Send a key with optional modifiers to the target window."""
        return await driver.press_key(sdk.PressKeyInput(
            key=key, modifiers=modifiers, target=self._target(w), scope=None, session=None,
        ))


cu = _Computer()
