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
    assert [r["id"] for r in table["nodes"]] == ["2", "5", "4"]
    assert table["nodes"][0]["label"] == "Save as"
    assert table["nodes"][0]["rect"] == [0, 5, 15, 10]
    assert table["nodes"][2]["disabled"] and "secret" not in str(table)
    assert cu.compact_tree(snapshot, query="secret")["nodes"] == []
    small = cu.compact_tree(snapshot, limit=1)
    assert small["truncated"] and small["nodes"][0]["id"] == "5"
    assert len(small["nodes"][0]["label"]) == 200


@pytest.mark.parametrize("role", ["AXSheet", "AXTextField"])
def test_compact_tree_keeps_modal_root(role):
    snapshot = dict(window=dict(bounds=dict(x=0, y=0, width=200, height=100)),
                    truncated=False, nodes=[dict(role=role, id="overlay", depth=0)])
    assert cu.compact_tree(snapshot)["nodes"][0]["id"] == "overlay"


def test_capture_and_control(monkeypatch):
    calls = []

    class Stream:
        def __init__(self, window, width):
            assert (window, width) == ("w", 800)

        def read(self, after, wait_ms):
            return {"seq": after + 1, "png": b"png"}

        def close(self):
            calls.append("close")

    class Controller:
        def __init__(self, background):
            assert background

        def act(self, target, batch, frame, private):
            assert isinstance(target, Stream) and frame is None and not private
            calls.extend(batch)
            return [{"via": "fake"} for _ in batch]

    monkeypatch.setattr(cu._rs, "_CuCapture", Stream)
    monkeypatch.setattr(cu._rs, "_CuControl", Controller)
    control = cu.Control()
    with cu.capture("w", width=800) as stream:
        assert stream.read(after=5)["seq"] == 6
        assert not hasattr(stream, "act")
        assert control.click(stream, 30, 12, count=2) == {"via": "fake"}
        control.key(stream, "cmd+a")
        control.type(stream, "ice")
        control.drag(stream, 1, 2, 3, 4, modifiers=["shift"])
        control.scroll(stream, 10, 20, dy=-2)
        control.move(stream, 5, 6)
    assert calls[-1] == "close"
    assert [c["action"] for c in calls[:-1]] == ["click", "key", "type", "drag", "scroll", "move"]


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
        with cu.capture(window["id"]) as stream:
            seq = 0
            images = set()
            for _ in range(14):
                shot = stream.read(after=seq, wait_ms=1500)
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
def tool_namespace(monkeypatch):
    monkeypatch.setattr(cu._rs, "_cu_secure_fields", lambda window, truncated: [], raising=False)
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


def test_capture_fingerprint_ignores_png_metadata_only(tool_namespace):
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

    # Broad +/-2 RGB fluctuations like the Blender viewport must not reset
    # settling. A local contrast change and resizing must still register.
    def grid(width, last):
        header = chunk(b"IHDR", width.to_bytes(4, "big") + bytes.fromhex("000000010802000000"))
        pixels = b"\0" + bytes([64] * 3 * (width - 1) + [last] * 3)
        png = b"\x89PNG\r\n\x1a\n" + header + chunk(b"IDAT", zlib.compress(pixels)) + chunk(b"IEND", b"")
        return cu._rs._CuLuma(png)

    base = grid(8, 64)
    assert grid(8, 66).changes(base) is None
    assert grid(8, 70).changes(base) is None
    assert grid(8, 71).changes(base) == [7, 0, 1, 1]
    assert grid(9, 64).changes(base) == [0, 0, 9, 1]


def test_snapshot_references_have_a_window_and_an_epoch(monkeypatch):
    import re
    window = dict(id="17:1", title="Demo", app="Editor", pid=17,
                  bounds=dict(x=-200, y=50, width=300, height=100))
    field = dict(id="0.1:native", role="AXTextField", name="Subject",
                 bounds=dict(x=-100, y=60, width=50, height=20))
    monkeypatch.setattr(cu, "tree", lambda _: dict(window=window, nodes=[field], truncated=False))
    snap = cu.observe(window["id"], image=False)
    entry, = snap.table()
    assert entry == snap[0] == snap[entry.id]
    assert re.fullmatch("s[0-9a-f]{8}:0", entry.id)
    assert entry.center() == (125, 20)
    with pytest.raises(ValueError, match="stale_element"):
        cu.observe(window["id"], image=False)[entry.id]
    for bad in (-1, 1, True, "0", snap.id + ":00", snap.id + ":-1", snap.id + ":0:0"):
        with pytest.raises(ValueError):
            snap[bad]
    ctl = cu.Control()
    events = []
    monkeypatch.setattr(ctl, "act", lambda target, batch: events.append((target, batch)) or [{}])
    with pytest.raises(ValueError, match="element_window_mismatch"):
        ctl.click("17:2", element=entry)
    with pytest.raises(ValueError, match="ambiguous_target"):
        ctl.type(window["id"], "draft", x=0, y=0, element=entry)
    with pytest.raises(ValueError, match="invalid_text"):
        ctl.type(window["id"], "", element=entry)
    assert not events
    ctl.type(window["id"], "draft", element=entry)
    assert events == [(window, [dict(action="click", x=-75, y=70, node=field["id"]),
                                dict(action="type", text="draft", node=field["id"])])]


def test_protected_descendants_cannot_reappear_in_filtered_tables():
    raw = dict(window=dict(bounds=dict(x=0, y=0, width=200, height=100)), truncated=False,
               nodes=[dict(id="a", role="AXTextField", protected=True),
                      dict(id="b", parent="a", role="AXGroup"),
                      dict(id="c", parent="b", role="AXStaticText", name="hidden")])
    assert cu.compact_tree(raw, query="hidden")["nodes"] == []


def test_standalone_element_must_belong_to_presented_table(monkeypatch, tool_namespace):
    import asyncio

    tool = tool_namespace["cu"]
    w = tool_namespace["_Window"](1, "1:5", "Editor", "Demo")
    window = dict(w._asdict(), bounds=dict(x=0, y=0, width=100, height=100))
    node = dict(id="local", role="AXTextField", name="A", bounds=window["bounds"], focused=False)
    events = []

    def send(target, action, frame):
        events.append(action)
        if action["action"] == "click":
            node["focused"] = True

    monkeypatch.setattr(tool._control, "act", send)
    monkeypatch.setattr(cu, "screenshot", lambda _: dict(window=window, width=100, height=100,
                                                        frame="f", png=b"mock"))
    monkeypatch.setattr(cu, "windows", lambda: [window])
    monkeypatch.setattr(cu, "tree", lambda _: dict(window=window, nodes=[node], truncated=False))

    async def exercise():
        await tool.observe(w)
        old = tool._frame(w).snapshot[0]
        await tool.observe(w)
        with pytest.raises(ValueError, match="stale_element"):
            await tool.click(w, element=old.id)
        await tool.type(w, "draft", element=0)
        assert events == [dict(action="click", x=50, y=50, node="local"),
                          dict(action="type", text="draft", node="local")]

    asyncio.run(exercise())


def test_overlay_budget_context_and_ownership(tool_namespace):
    bounds = dict(x=0, y=0, width=600, height=400)
    window = dict(id="1:7", bounds=bounds)
    box = dict(x=40, y=20, width=90, height=20)
    nodes = [dict(role="AXButton", id=str(i), name="Save", bounds=box) for i in range(150)]
    nodes += [
        dict(role="AXGroup", subrole="AXApplicationAlertDialog", id="dialog", name="Confirm"),
        dict(role="AXPopover", id="popup", parent="dialog", name="Options"),
        dict(role="AXButton", id="ok", name="Save", parent="popup", bounds=box),
        dict(role="AXStaticText", id="body", value="Overwrite file?", parent="dialog", bounds=box),
    ]
    raw = dict(window=window, nodes=nodes, truncated=False)
    table = cu.compact_tree(raw, limit=1)
    assert table["truncated"]
    row, = table["nodes"]
    assert row["id"] == "ok" and row["layer"] == "popover"
    assert row["dialog"] == "Confirm Overwrite file?"
    item = cu.Snapshot(window, [row])[0]
    assert item.node == "ok" and item.dialog == row["dialog"]
    assert "(in open popover)" in tool_namespace["_format_table"]([row])
    assert cu.compact_tree(raw, query="overwrite")["nodes"][0] == row


def test_visibility_and_label_sources():
    bounds = dict(x=0, y=0, width=100, height=100)
    box = dict(x=10, y=10, width=40, height=18)
    raw = dict(window=dict(bounds=bounds), truncated=False, nodes=[
        dict(role="AXButton", id="no_box", name="Hidden"),
        dict(role="AXButton", id="sliver", name="Edge", bounds=dict(box, x=98)),
        dict(role="UIAButton", id="hidden", name="Gone", bounds=box, offscreen=True),
        dict(role="AXTextField", id="search", subrole="AXSearchField", placeholder="Search",
             value="Hello", bounds=box),
        dict(role="UIAWindow", id="d", subrole="UIADialog", name="Change"),
        dict(role="UIAGroup", id="parent", parent="d", name="Profile"),
        dict(role="UIAButton", id="anon", parent="parent", bounds=box),
        dict(role="UIAButton", id="tooltip", parent="parent", help="S\u200bend", bounds=box),
        dict(role="AXButton", id="behind", covered=True, name="Covered", bounds=box),
    ])
    rows = {r["id"]: r for r in cu.compact_tree(raw)["nodes"]}
    assert set(rows) == {"search", "anon", "tooltip", "behind"}
    assert rows["anon"]["ancestor"] == "Profile" and rows["anon"]["dialog"] == "Change"
    assert rows["tooltip"]["help"] == rows["tooltip"]["label"] == "Send"
    assert rows["behind"]["covered"] and rows["behind"]["disabled"]
    assert rows["search"]["role"] == "SearchField"
    assert rows["search"]["placeholder"] == "Search" and rows["search"]["value"] == "Hello"


def test_protected_subtree_metadata_never_reaches_table():
    bounds = dict(x=0, y=0, width=100, height=100)
    raw = dict(window=dict(bounds=bounds), truncated=False, nodes=[
        dict(role="AXStaticText", id="child", value="secret", parent="pw", bounds=bounds),
        dict(role="AXTextField", subrole="AXSecureTextField", id="pw", bounds=bounds,
             value="secret", name="secret", placeholder="secret", help="secret", parent="sheet"),
        dict(role="AXSheet", id="sheet", name="Alert", bounds=bounds),
    ])
    table = cu.compact_tree(raw)
    assert "secret" not in str(table)
    field = next(r for r in table["nodes"] if r["id"] == "pw")
    assert field["label"] == "[protected]" and field["disabled"] and "dialog" not in field
    assert not cu.compact_tree(raw, query="secret")["nodes"]


@pytest.mark.parametrize("partial", (True, False))
def test_screenshot_probes_focus_without_tree_match(monkeypatch, partial):
    window = dict(pid=9, id="9:5", bounds=dict(x=0, y=0, width=100, height=100))
    raw = dict(window=window, nodes=[], truncated=partial)
    image = dict(window=window, png=b"raw")
    masks = [dict(x=10, y=10, width=10, height=20)]
    probes = []
    def probe(w, truncated):
        probes.append((w, truncated))
        return masks
    monkeypatch.setattr(cu._rs, "_cu_secure_fields", probe, raising=False)
    monkeypatch.setattr(cu._rs, "_cu_mask_png", lambda png, bounds, fields: b"masked" if fields == masks else png)
    assert cu.mask_protected(raw, image)["png"] == b"masked"
    assert probes == [(window, partial)]

    def unknown(*_):
        raise RuntimeError("incomplete_privacy_scan")
    monkeypatch.setattr(cu._rs, "_cu_secure_fields", unknown)
    with pytest.raises(RuntimeError, match="incomplete_privacy_scan"):
        cu.mask_protected(raw, image)


def test_menu_change_rejects_keys_and_text(tool_namespace):
    w = tool_namespace["_Window"](1, "1:5", "Editor", "Demo")
    box = dict(x=0, y=0, width=60, height=20)
    def menu(name):
        snapshot = dict(window=dict(w._asdict(), bounds=box), truncated=False, nodes=[
            dict(id="m", role="AXMenu", bounds=box),
            dict(id="item", role="AXMenuItem", parent="m", name=name, bounds=box, focused=True)])
        return tool_namespace["_observation"](w, snapshot, None, 0)
    check = tool_namespace["_check_input"]
    before = menu("Save")
    check(before, before, None, dict(action="key", key="enter"))
    with pytest.raises(ValueError, match="菜单"):
        check(menu("Delete"), before, None, dict(action="key", key="enter"))
    with pytest.raises(ValueError, match="菜单"):
        check(before, before, None, dict(action="type", text="draft"))


def test_extension_exports():
    import pie

    extension = cu.extension()
    assert extension.name == "cu"
    assert extension.exports("tool") == {"cu": "cu/run"}
    assert extension.exports("command") == {}
    ops = ("status", "apps", "windows", "open", "observe", "act")
    expected = {f"cu__{name}": f"cu/{name}" for name in ops}
    assert extension.exports("mcp") == expected
    assert pie.Registry.from_spec("cu").exports("mcp") == expected
    assert pie.Registry.from_spec("cu/run as desktop").names() == ["desktop"]
    assert pie.Registry.from_spec("core").exports("mcp") == {}


@pytest.fixture
def cu_session(tmp_path, monkeypatch):
    import pie
    from pathlib import Path

    fake = Path(__file__).resolve().parents[3] / "crates/dive/tests/fake"
    monkeypatch.setenv("PIE_HOME", str(tmp_path))
    monkeypatch.setenv("PYTHONPATH", str(fake))
    monkeypatch.setenv("DIVE_FIXTURE_FAULT", "desktop")
    config = pie.Config()
    config.model = "offline"
    config.api_key = "test"
    registry = pie.Registry()
    registry.merge(cu.extension())
    return lambda: pie.Session.ephemeral(config, pie.LlmClient(config), registry)


def test_structured_desktop(cu_session, tmp_path):
    import pie

    session = cu_session()
    assert "press" in session.apply("cu/status")["actions"]
    assert session.apply("cu/apps", query="ble") == {"apps": ["Blender"]}
    assert len(session.apply("cu/windows", query="editor")["windows"]) == 2
    with pytest.raises(pie.OpError):
        session.apply("cu/observe", app="Blender", image=False)
    with pytest.raises(pie.OpError):
        session.apply("cu/observe", window="30:33")
    first = session.apply("cu/open", name="Editor")
    assert first.attachments and first.content["scope"] == "app"
    old = first.content["snapshot"]
    view = session.apply("cu/observe", app="Editor", image=False, query="23", limit=1)
    assert view["settled"] and len(view["elements"]) == 1
    target = view["elements"][0]
    assert target["window"] == "20:23" and target["id"] == view["snapshot"] + ":0"
    assert "node" not in target
    for other, token in [(session, old), (cu_session(), view["snapshot"])]:
        with pytest.raises(pie.OpError, match="stale_snapshot"):
            other.apply("cu/act", snapshot=token, actions=[dict(action="wait", ms=0)])
    with pytest.raises(pie.OpError):
        session.apply("cu/act", snapshot=view["snapshot"], actions=[dict(action="press", node="raw")])
    with pytest.raises(pie.OpError):
        session.apply("cu/act", snapshot=view["snapshot"], actions=[dict(action="open", target="Editor")])
    result = session.apply("cu/act", snapshot=view["snapshot"],
                           actions=[dict(action="press", element=target["id"])])
    assert result["completed"] == 1 and result["snapshot"] != view["snapshot"]
    assert (tmp_path / "actions").read_text() == "20:23 press\n"
    screen = session.apply("cu/observe", image=False)
    assert screen["scope"] == "screen"
    assert screen["elements"][0]["window"] == "10:11"


def test_structured_batch(cu_session, monkeypatch, tmp_path):
    import pie

    monkeypatch.setenv("DIVE_FIXTURE_FAULT", "mouse")
    session = cu_session()
    result = session.apply("cu/observe", window="17:42", tree=False)
    assert result.attachments and "elements" not in result.content
    token = result.content["snapshot"]
    actions = [dict(action="click", x=23, y=42, button="right"),
               dict(action="drag", x1=23, y1=42, x2=60, y2=80, modifiers=["shift"]),
               dict(action="scroll", x=23, y=42, dy=-4),
               dict(action="wait", ms=1), dict(action="key", key="fail"),
               dict(action="type", text="do not send")]
    with pytest.raises(pie.OpError) as caught:
        session.apply("cu/act", snapshot=token, actions=actions)
    output = caught.value.output
    assert output.content["failed_index"] == output.content["completed"] == 4, output.content
    assert output.content["error"] == "key refused" and output.attachments
    assert (tmp_path / "actions").read_text().splitlines() == [
        "move", "click right 1", "move", "drag", "move", "scroll"]
    token = output.content["snapshot"]
    result = session.apply("cu/act", snapshot=token, observe=False,
                           actions=[dict(action="type", text="hello")])
    assert result == {"completed": 1}
    with pytest.raises(pie.OpError, match="stale_snapshot"):
        session.apply("cu/act", snapshot=token, actions=[dict(action="wait", ms=1)])


def test_mcp_only_and_aliases():
    import pie

    config = pie.Config()
    config.update({"mcp": {"spec": ["cu/windows as list_windows", "cu/act"]}})
    assert config.to_dict()["mcp"]["spec"] == ["cu/windows as list_windows", "cu/act"]
    registry = pie.Registry.from_spec("", config)
    assert registry.names() == []
    assert registry.exports("mcp") == {"list_windows": "cu/windows", "cu__act": "cu/act"}
    schemas = {r["name"]: r["inputSchema"] for r in registry.specs("mcp")}
    assert schemas.keys() == registry.exports("mcp").keys()
    assert set(schemas["cu__act"]["required"]) == {"snapshot", "actions"}
    assert "code" not in schemas["cu__act"]["properties"]
    assert set(schemas["list_windows"]["properties"]) == {"query"}
    assert len(cu.extension().specs()) == 1
