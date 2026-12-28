"""Fake pie-cu. No access to the actual desktop."""
from pathlib import Path
from time import monotonic
import os

home = Path(os.environ["PIE_HOME"])
bounds = dict(x=60, y=100, width=800, height=600)
launched = False
clicked = None
polls = 0
fault = os.environ.get("DIVE_FIXTURE_FAULT")



def _cu_status():
    return dict(supported=True)


def _cu_windows():
    global polls

    def window(pid, name, title):
        return dict(pid=pid, id=f"{pid}:{pid+25}", app=name, title=title, bounds=bounds)

    ws = [window(4, "Kaku", "pie dive Blender"), window(5, "Editor", "Demo")]
    if launched:
        polls += 1
        if polls > 1:
            ws.append(window(17, "Blender", "Untitled"))
    else:
        ws.append(window(17, "TestApp", "Demo"))
    return ws


def _cu_tree(window, depth):
    assert window == "17:42"
    label = "different" if (home / "changed").exists() else "before"
    if clicked:
        if (home / "closed").exists():
            raise RuntimeError("window was closed")
        if monotonic() - clicked >= .2:
            label = "after"
    if fault in ("outside", "inside"):
        label = "before"
    node = dict(role="AXButton", id="opaque-" + label, name=label, bounds=bounds)
    return dict(window=_cu_windows()[-1], nodes=[node], truncated=False)


def _cu_act(window, batch, background, frame):
    global clicked, launched
    action, = batch
    method = action["action"]
    if method == "open":
        assert window is None and action["target"] == "blender" and not background
        launched = True
        return [dict(via="open")]
    assert window == "17:42" and background
    if method == "press":
        assert action["node"] == _cu_tree(window, 32)["nodes"][0]["id"]
        method = "click"
    if method in ("key", "type"):
        arg = action.get("key", action.get("text"))
        if arg == "fail":
            raise RuntimeError("key refused")
        method += " " + arg
        (home / "changed").touch()
    else:
        if method == "scroll":
            assert action["dy"] == -4
        if method == "drag":
            assert action["modifiers"] == ["shift"]
        clicked = monotonic()
    with (home / "actions").open("a") as log:
        print(method, file=log)
    return [dict(window=window, via="fixture")]


def _cu_screenshot(window, width):
    assert window == "17:42" and width == 800
    state = _cu_tree(window, 32)
    label = state["nodes"][0]["name"]
    if fault == "stalled" and clicked:
        label = "fresh"
    return dict(width=800, height=600, window=state["window"], frame="frame", png=label.encode())


def _cu_same_target(action, before, after):
    assert before == b"before" and after == b"changed pixels"
    return fault == "outside"


class _CuSession:
    def __init__(self, window, width):
        assert window == "17:42" and width == 800
        if launched and not (home / "resized").exists():
            (home / "resized").touch()
            raise RuntimeError("stale_frame")
        self.id = window
        self.reopened = (home / "detached").exists()
        self.resumed = False
        if self.reopened:
            assert fault in ("suspended", "broken", "resized")
            if fault == "broken":
                raise RuntimeError("stream_suspended")

    def close(self):
        (home / "detached").touch()

    def tree(self, depth):
        return _cu_tree(self.id, depth)

    def screenshot(self, after, wait_ms):
        if clicked and not self.reopened and not self.resumed:
            if fault == "paused" and wait_ms > 0:
                self.resumed = True
            elif fault in ("paused", "suspended", "broken", "resized"):
                raise RuntimeError("stream_suspended")
            elif fault == "stopped":
                raise RuntimeError("stream_stopped")
            elif fault == "stalled":
                raise RuntimeError("frame_timeout")
        shot = _cu_screenshot(self.id, 800)
        if self.reopened and fault == "resized":
            shot["frame"] = "changed-size"
        if fault in ("outside", "inside") and (home / "changed").exists():
            shot["png"] = b"changed pixels"
        label = self.tree(32)["nodes"][0]["name"]
        seq = ["before", "different", "after"].index(label) + 1
        if shot["png"] == b"changed pixels":
            seq = 2
        if self.resumed:
            seq += 1
        if after >= seq:
            raise RuntimeError("frame_timeout")
        return dict(shot, seq=seq)

    def act(self, batch):
        return _cu_act(self.id, batch, True, "frame")
