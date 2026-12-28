"""A window that changes asynchronously and reissues tokens on every capture."""
from pathlib import Path
from time import monotonic
from types import SimpleNamespace as Record
import base64
import os

ListWindowsInput = GetWindowStateInput = ClickInput = Record
ClickPosition = Record(ELEMENT=Record)
InputDeliveryMode = Record(BACKGROUND="background")
ActionTarget = Record(WINDOW=Record)
home = Path(os.environ["PIE_HOME"])


class CuaDriver:
    clicked = None
    serial = 0

    @classmethod
    def create(cls):
        return cls()

    async def list_windows(self, request):
        return Record(windows=[Record(pid=17, window_id=42, app_name="TestApp", title="Demo",
                                      layer=0, minimized=False, on_current_space=True)])

    async def get_window_state(self, request):
        assert request.window_id == 42 and request.pid == 17
        self.serial += 1
        label = "before"
        if (home / "changed").exists():
            label = "different"
        if self.clicked and (home / "closed").exists():
            raise RuntimeError("window was closed")
        if self.clicked:
            elapsed = monotonic() - self.clicked
            if elapsed > 0.4:
                label = "loading" if elapsed < 0.85 else "after"
        element = Record(role="AXProgressIndicator" if label == "loading" else "AXButton",
                         label=label, element_index=3, element_token=str(self.serial),
                         enabled=True, frame=None, parent_index=None, value=None, automation_id=None)
        images = []
        if request.include_screenshot:
            images.append(Record(mime_type="image/png", data_base64=base64.b64encode(label.encode()).decode()))
        return Record(pid=17, window_id=42, window_title="Demo", tree_markdown="[3] " + label,
                      elements=[element], images=images, truncated=False, degraded_reason=None,
                      screenshot_frame_valid=True)

    async def click(self, request):
        assert request.delivery_mode == "background"
        assert request.position.element_token == str(self.serial)
        with (home / "actions").open("a") as actions:
            actions.write("click\n")
        self.clicked = monotonic()
