"""Load the real Python facade against an isolated in-memory native backend."""
import os
from pathlib import Path

__path__.append(str(Path(__file__).resolve().parents[5] / "bindings/python/python/pie"))

if os.environ.get("DIVE_FIXTURE_FAULT") == "desktop_legacy_mac":
    from . import cu

    # The macOS wheel shipped before Windows package resolution.
    del cu.application
    cu.desktop_layout = cu._rs._cu_layout

if os.environ.get("DIVE_FIXTURE_FAULT") == "cursor":
    from . import cu

    class TestCursor:
        def __init__(self):
            self.position = (0, 0)
            self.events = []

        def show(self, x, y, shape, action="observe"):
            self.position = (x, y)
            self.events.append((x, y, shape, action))

    cu.Cursor = TestCursor
