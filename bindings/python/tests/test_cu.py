"""The public pie.cu API, with no OS input or capture in the test suite."""
import pytest
from pie import cu


def test_native_backend_and_batch_validation():
    assert "supported" in cu.status()
    assert cu.wait(0) == {"via": "wait"}
    assert cu.act(None, [{"action": "wait", "ms": 0}] * 2, background=False) == [
        {"via": "wait"}, {"via": "wait"}
    ]
    with pytest.raises(ValueError, match="unknown field"):
        cu.act(None, {"action": "wait", "ms": 0, "typo": True})
    with pytest.raises(RuntimeError, match="invalid_wait"):
        cu.wait(10001)
    with pytest.raises(RuntimeError, match="background_open_unsupported"):
        cu.act(None, {"action": "open", "target": "NoSuchApplication"})
    with pytest.raises(ValueError):
        cu.act("fake", {"action": "move", "x": 0, "y": 0}, frame="invalid")


def test_compact_tree_filters_maps_and_redacts():
    def box(x, width=40):
        return dict(x=x, y=60, width=width, height=20)

    snapshot = dict(window=dict(bounds=dict(x=-10, y=50, width=200, height=100)),
                    truncated=False, nodes=[
        dict(role="AXWindow", id="0", name="Title"),
        dict(role="AXGroup", id="1"),
        dict(role="AXButton", id="chrome", subrole="AXCloseButton"),
        dict(role="AXButton", id="2", name="  Save\n as ", bounds=box(-20)),
        dict(role="AXButton", id="3", name="off screen", bounds=box(200)),
        dict(role="AXTextField", id="4", protected=True, name="secret", value="secret"),
        dict(role="AXTextArea", id="5", focused=True, value="a" * 400, bounds=box(10)),
    ])
    table = cu.compact_tree(snapshot, 100, 50)
    assert not table["truncated"]
    assert [r["id"] for r in table["nodes"]] == ["2", "4", "5"]
    assert table["nodes"][0]["label"] == "Save as"
    assert table["nodes"][0]["rect"] == [0, 5, 15, 10]
    assert table["nodes"][1]["disabled"] and "secret" not in str(table)
    assert cu.compact_tree(snapshot, query="secret")["nodes"] == []
    small = cu.compact_tree(snapshot, limit=1)
    assert small["truncated"] and small["nodes"][0]["id"] == "5"
    assert len(small["nodes"][0]["label"]) == 200


def test_attached_session(monkeypatch):
    calls = []

    class Stream:
        def __init__(self, window, width):
            assert (window, width) == ("w", 800)

        def screenshot(self, after, wait_ms):
            return {"seq": after + 1, "png": b"png"}

        def act(self, batch):
            calls.extend(batch)
            return [{"via": "fake"} for _ in batch]

        def close(self):
            calls.append("close")

    monkeypatch.setattr(cu._rs, "_CuSession", Stream)
    with cu.attach("w", width=800) as session:
        assert session.screenshot(after=5)["seq"] == 6
        assert session.click(30, 12, count=2) == {"via": "fake"}
        session.key("cmd+a")
        session.type_text("ice")
        session.drag(1, 2, 3, 4, modifiers=["shift"])
        session.scroll(10, 20, dy=-2)
        session.press("opaque")
        session.focus("opaque")
        session.move(5, 6)
        session.wait(10)
    assert calls[-1] == "close"
    assert [c["action"] for c in calls[:-1]] == [
        "click", "key", "type", "drag", "scroll", "press", "focus", "move", "wait"
    ]


def test_live_capture_keeps_updating_past_queue_depth():
    """Opt-in test. A retained macOS surface used to stall frame five."""
    import os
    import subprocess
    import sys
    import time
    if os.environ.get("PIE_TEST_DESKTOP") != "1":
        pytest.skip("set PIE_TEST_DESKTOP=1 with tkinter and screen capture access")
    proc = subprocess.Popen([sys.executable, "-c", """
import tkinter as tk
root = tk.Tk()
root.title("Pie live capture test")
root.geometry("420x180")
label = tk.Label(root, font=("Courier", 32))
label.pack()
def tick(n):
    label.config(text=f"Frame {n}")
    root.after(125, tick, n + 1)
tick(0)
root.after(20000, root.destroy)
root.mainloop()
"""])
    try:
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            windows = [w for w in cu.windows() if w["pid"] == proc.pid
                       and w["title"] == "Pie live capture test"]
            if len(windows) == 1 and windows[0]["bounds"]["width"] >= 420:
                break
            time.sleep(.1)
        window, = windows
        # Tk briefly exposes its window at the default size before layout.
        time.sleep(.5)
        with cu.attach(window["id"]) as stream:
            seq = 0
            images = set()
            for _ in range(14):
                shot = stream.screenshot(after=seq, wait_ms=1500)
                assert shot["seq"] > seq
                seq = shot["seq"]
                images.add(shot["png"])
            assert len(images) > 6
            assert cu.same_target({"action": "move", "x": 0, "y": 0}, shot["png"], shot["png"])
    finally:
        proc.terminate()
        proc.wait()
