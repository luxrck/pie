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


@pytest.mark.parametrize("role", ["AXSheet", "AXTextField"])
def test_compact_tree_keeps_modal_root(role):
    snapshot = dict(window=dict(bounds=dict(x=0, y=0, width=200, height=100)),
                    truncated=False, nodes=[dict(role=role, id="overlay", depth=0)])
    assert cu.compact_tree(snapshot)["nodes"][0]["id"] == "overlay"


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


def test_live_cursor():
    import os
    import time
    if os.environ.get("PIE_TEST_DESKTOP") != "1":
        pytest.skip("set PIE_TEST_DESKTOP=1 to test the native overlay")
    with cu.Cursor() as cursor:
        x, y = cursor.position
        for shape in ("text", "hand", "busy", "arrow"):
            cursor.show(x, y, shape, "click")
            time.sleep(.06)
        assert cursor._worker.poll() is None
    assert cursor._worker.returncode == 0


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


def test_missing_secure_bounds_withholds_screenshot():
    snapshot = dict(window={}, nodes=[dict(protected=True, bounds=None)])
    with pytest.raises(RuntimeError, match="protected_bounds_unavailable"):
        cu.mask_protected(snapshot, dict(window={}, png=b"private"))


@pytest.fixture
def tool_namespace():
    from pathlib import Path

    path = Path(__file__).resolve().parents[3] / "crates/cu/src/tool/cu.py"
    namespace = {"emit_image": lambda png: None}
    exec(compile(path.read_text(encoding="utf-8"), str(path), "exec"), namespace)
    return namespace


def test_type_limit_counts_utf8_bytes_before_dispatch(tool_namespace):
    import asyncio

    with pytest.raises(ValueError, match="4096.*4098"):
        asyncio.run(tool_namespace["cu"].type(None, "冰" * 1366))


def test_standalone_tool_requires_fresh_move(monkeypatch, tool_namespace):
    import asyncio

    tool = tool_namespace["cu"]
    w = tool_namespace["_Window"](1, "1:5", "TestApp", "Window")
    window = dict(w._asdict(), bounds=dict(x=10, y=20, width=400, height=200))
    node = dict(id="label", role="AXStaticText", name="Projects", bounds=dict(x=20, y=35, width=80, height=20))
    nodes = [node]
    events = []
    shot = dict(window=window, width=400, height=200, frame="token", png=b"fixture")
    monkeypatch.setattr(cu, "screenshot", lambda _: shot)
    monkeypatch.setattr(cu, "windows", lambda: [window])
    monkeypatch.setattr(cu, "tree", lambda _: dict(window=window, nodes=nodes, truncated=False))

    def send(window_id, action, frame):
        assert frame == "token"
        events.append(action)
        return dict(via="fake")

    monkeypatch.setattr(tool._control, "act", send)

    async def exercise():
        await tool.observe(w)
        assert not hasattr(tool, "click_at")
        with pytest.raises(ValueError):
            await tool.click(w)
        await tool.move(w, 50, 25)
        await tool.click(w)
        assert events == [dict(action="move", x=50, y=25), dict(action="click", x=50, y=25)]
        with pytest.raises(ValueError):
            await tool.click(w)
        assert not hasattr(tool, "press")
        assert not hasattr(tool, "focus")

    asyncio.run(exercise())


def test_finder_keyboard_followups_require_the_intended_surface(tool_namespace):
    ns = tool_namespace
    w = ns["_Window"](1, "1:5", "Finder", "Demo", 123)
    window = dict(w._asdict(), bounds=dict(x=10, y=20, width=400, height=200))
    def observe(*nodes):
        tree = dict(window=window, nodes=nodes, truncated=False)
        return ns["_observation"](w, tree, None, 0)

    field = dict(role="AXTextField", id="field", depth=0, focused=True)
    parent = observe(dict(role="AXWindow", id="parent", depth=0))
    sheet = observe(dict(role="AXSheet", id="panel", depth=0), dict(field, depth=1))
    editor = observe(field)
    check = ns["_check_input"]
    opening = dict(action="key", key="cmd+shift+g")
    typing = dict(action="type", text="demo")
    with pytest.raises(ValueError, match="尚未确认"):
        check(parent, parent, opening, typing)
    check(sheet, parent, opening, typing)
    check(editor, parent, dict(action="key", key="cmd+shift+n"), typing)
    check(observe(dict(field, id="resized")), editor, typing, dict(action="key", key="enter"))
    with pytest.raises(ValueError, match="受保护"):
        check(observe(dict(field, protected=True)), editor, typing, typing)
    with pytest.raises(RuntimeError, match="失效"):
        ns["_observation"](w, dict(window=dict(window, process_start=456), nodes=[]), None, 0)


def test_canvas_focus_survives_title_changes(tool_namespace):
    ns = tool_namespace
    w = ns["_Window"](1, "1:5", "Blender", "Ice", 123)

    def observe(title, width=400):
        bounds = dict(x=0, y=0, width=width, height=300)
        window = dict(w._asdict(), title=title, bounds=bounds)
        root = dict(id="root-" + title, name=title, role="AXWindow", depth=0,
                    bounds=bounds, focused=True)
        tree = dict(window=window, nodes=[root], truncated=False)
        return ns["_observation"](w, tree, None, 0)

    check = ns["_check_input"]
    args = observe("Ice"), dict(action="key", key="enter"), dict(action="type", text="test")
    check(observe("* Ice"), *args)
    check(observe("Another"), *args)
    with pytest.raises(ValueError, match="目标窗口已变化"):
        check(observe("* Ice", 500), *args)


def test_capture_settling_ignores_png_metadata_only(tool_namespace):
    import zlib

    ns = tool_namespace

    def chunk(kind, data):
        return (len(data).to_bytes(4, "big") + kind + data
                + zlib.crc32(kind + data).to_bytes(4, "big"))

    def fingerprint(meta, pixel):
        header = chunk(b"IHDR", bytes.fromhex("00000001000000010802000000"))
        png = (b"\x89PNG\r\n\x1a\n" + header + meta
               + chunk(b"IDAT", zlib.compress(bytes([0, pixel, 0, 0]))) + chunk(b"IEND", b""))
        return ns["_image_fingerprint"](png)

    stream = fingerprint(chunk(b"sRGB", b"\x00"), 0)
    assert stream == fingerprint(chunk(b"tEXt", b"Comment\0capture"), 0)
    assert stream != fingerprint(b"", 1)
