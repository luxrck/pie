"""Fake pie-cu. No access to the actual desktop."""
from pathlib import Path
from time import monotonic
import os
from importlib.machinery import PathFinder
from importlib.util import module_from_spec

# Exercise the same pure table projection and ID allocation as the SDK.
# The native desktop/capture entry points remain replaced by this fixture.
spec = PathFinder.find_spec("_pie_rs", [str(Path(__file__).resolve().parents[5] / "bindings/python/python/pie")])
if not spec:
    raise ImportError("Build the local Python bindings with maturin develop before running Dive tests")
_native = module_from_spec(spec)
spec.loader.exec_module(_native)
_cu_compact = _native._cu_compact
_cu_snapshot = _native._cu_snapshot

home = Path(os.environ["PIE_HOME"])
bounds = dict(x=60, y=100, width=800, height=600)
launched = False
clicked = None
polls = 0
desktop_reads = 0
fault = os.environ.get("DIVE_FIXTURE_FAULT")



def _cu_refresh_layout():
    pass


def _cu_status():
    return dict(supported=True)


def _cu_windows():
    global polls
    if fault.startswith("desktop"):
        return _desktop_windows()

    def window(pid, name, title):
        return dict(pid=pid, id=f"{pid}:{pid+25}", app=name, title=title, bounds=bounds)

    ws = [window(4, "Kaku", "pie dive Blender"), window(5, "Editor", "Demo")]
    if launched:
        polls += 1
        if polls > 1:
            ws.append(window(17, "Blender", "Untitled"))
    else:
        ws.append(window(17, "TestApp", "Demo"))
    if fault == "dirty_blender":
        ws[-1]["app"] = "blender"
        if (home / "changed").exists():
            ws[-1]["title"] = "* Demo"
    if fault == "moved" and (home / "changed").exists():
        ws[-1]["bounds"] = dict(bounds, x=99)
    if fault == "fast_focus" and clicked:
        ws[-1]["title"] = "* Demo"
    if fault == "retitled" and (home / "changed").exists():
        ws[-1]["title"] = "new"
    return ws


if fault.startswith("desktop_privacy"):
    def _cu_privacy_masks(window):
        if fault == "desktop_privacy_error":
            raise RuntimeError("unavailable")
        assert window in ("20:22", "20:23", "10:11")
        return []


def _cu_secure_fields(window, truncated):
    if fault == "privacy_unknown":
        raise RuntimeError("incomplete_privacy_scan")
    return []


def _cu_tree(window, depth):
    tree = _fixture_tree(window, depth)
    if fault == "loading" and not (home / "loaded").exists():
        (home / "loaded").touch()
        tree["nodes"] = []
    return tree


def _fixture_tree(window, depth):
    if fault == "desktop_privacy" and not clicked and window != "10:11":
        import threading
        assert not threading.current_thread().name.startswith("asyncio")
    if fault.startswith("desktop"):
        if fault == "desktop_keyboard" and clicked and window != "10:11":
            raise AssertionError("keyboard dispatch read another app's UIA tree")
        w = next(w for w in _desktop_windows() if w["id"] == window)
        assert w["app"] != "Kaku"
        node = dict(id=window+"-control", role="AXButton", name=w["title"], bounds=w["bounds"])
        if fault == "desktop_wrong_focus" and window == "10:11":
            node.update(role="UIATextField", name="subject", focused=True,
                        bounds=dict(x=0, y=0, width=200, height=30))
        if fault == "desktop_slow_enter" and window == "10:11":
            node.update(role="UIATextField", focused=True)
            if (home / "slow").exists():
                (home / "slow").unlink()
                import time
                time.sleep(6)
        if fault.startswith("desktop_cover") and window == "20:22":
            node.update(role="UIATextField")
        if fault == "desktop_unmask" and window == "10:11":
            node["protected"] = not (home / "changed").exists()
        if fault.startswith("desktop_compose") and window == "20:24":
            node.update(role="UIATextField" if fault == "desktop_compose" else "AXTextField",
                        focused=fault != "desktop_compose_unfocused",
                        protected=fault == "desktop_compose_protected")
        if fault == "desktop_dialog" and window == "20:23":
            return dict(window=w, nodes=[
                dict(role="UIAWindow", id="modal", subrole="UIADialog", name="Confirm", depth=0),
                dict(node, name="Save", parent="modal"),
                dict(node, role="UIAStaticText", id="text", name="Replace existing file?", parent="modal"),
            ], truncated=False)
        if fault == "desktop_full" and window == "20:22":
            rows = [dict(node, id=f"button{i}", name=f"Action{i}", focused=i == 149)
                    for i in range(150)]
            return dict(window=w, nodes=rows, truncated=False)
        return dict(window=w,nodes=[node],truncated=False)
    assert window == "17:42"
    label = "different" if (home / "changed").exists() else "before"
    if clicked:
        if (home / "closed").exists():
            raise RuntimeError("window was closed")
        if monotonic() - clicked >= .2:
            label = "after"
    if fault in ("outside", "inside", "idle_change", "silent"):
        label = "before"
    node = dict(role="AXButton", id="opaque-" + label, name=label, bounds=bounds)
    nodes = [node]
    if fault.startswith("fast_focus"):
        node.update(role="UIAWindow", focused=True, focus_key="canvas")
    if fault == "pinned_modal":
        nodes = [dict(role="UIAWindow", id="owner", name=label, enabled=False)]
    if fault in ("uia_field", "uia_missed"):
        switched = fault == "uia_field" and bool(clicked)
        nodes = [dict(role="UIATitleBar", id="title", name=label),
                 dict(role="UIAButton", id="close", parent="title", name="Close"),
                 dict(role="UIATextField", id="field", name="field", focused=switched,
                      bounds=dict(x=85, y=110, width=80, height=22)),
                 dict(role="UIATextField", id="previous", name="previous", focused=not switched,
                      bounds=dict(x=85, y=180, width=80, height=22)),
                 dict(role="UIAStaticText", id="status", name=label)]
    if fault in ("pixel_editor", "pixel_missed"):
        nodes = [dict(role="UIAWindow", id="root", depth=0, name=label),
                 dict(role="UIADocument", id="body", name="body", bounds=bounds),
                 dict(role="UIAStaticText", id="status", name=label)]
    if fault in ("word_body", "word_missed", "editor_deactivated"):
        body = dict(x=60, y=160, width=600, height=300)
        focused = bool(clicked) and fault == "word_body"
        nodes = [dict(role="UIAWindow", id="root", depth=0, name=label),
                 dict(role="UIATextArea", id="body", subrole="WordDocument",
                      name="message body", focused=focused, bounds=body),
                 dict(role="UIATextField", id="alias", parent="body", bounds=body),
                 dict(role="UIATextField", id="subject", name="subject", focused=not focused and fault != "editor_deactivated",
                      bounds=dict(x=60, y=100, width=600, height=30)),
                 dict(role="UIAStaticText", id="status", name=label)]
    if fault in ("compose", "other_editor", "missed_click", "uia_document"):
        in_body = bool(clicked) and fault not in ("missed_click", "uia_document")
        nodes = [dict(role="AXTextField", id="subject", name="before", focused=not in_body,
                      bounds=dict(x=60, y=100, width=600, height=30)),
                 dict(role="AXScrollArea", id="scroll", focused=in_body, bounds=bounds),
                 dict(role="UIADocument" if fault == "uia_document" else "AXWebArea", id="body", name="message body",
                      focused=in_body, bounds=dict(x=60, y=160, width=600, height=300)),
                 dict(role="AXStaticText", id="status", name=label)]
        if fault == "other_editor" and clicked:
            nodes.insert(-1, dict(role="AXTextField", id="other", focused=True, bounds=None))
    if fault in ("focus_change", "noise"):
        switched = fault == "focus_change" and clicked
        nodes = [dict(role="AXTextField", id=key, name=key, focused=(i == int(bool(switched))),
                      bounds=dict(x=80 + i * 150, y=110, width=100, height=30))
                 for i, key in enumerate(("A", "B"))] + [dict(role="AXStaticText", id="clock", name=label)]
    return dict(window=_cu_windows()[-1], nodes=nodes, truncated=False)


def _cu_act(window, batch, background, frame):
    global clicked, launched
    action, = batch
    method = action["action"]
    if fault == "mouse":
        if method == "click":
            assert (action["x"], action["y"]) == (23, 42)
            method += " " + action.get("button", "left") + " " + str(action.get("count", 1))
        if method == "scroll":
            after_drag = (home / "actions").read_text().endswith("drag\n")
            assert (action["x"], action["y"]) == ((60, 80) if after_drag else (23, 42))
        if method == "drag":
            assert (action["x1"], action["y1"], action["x2"], action["y2"]) == (23, 42, 60, 80)
    if method == "open":
        assert window is None and action["target"] == "blender" and not background
        launched = True
        return [dict(via="open")]
    assert window == "17:42" and background
    if fault in ("uia_field", "uia_missed") and method == "click":
        assert (action["x"], action["y"]) == (65, 21)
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
        if (method != "move" or fault == "focus_change") and fault != "mouse":
            clicked = monotonic()
    with (home / "actions").open("a") as log:
        print(method, file=log)
    return [dict(window=window, via="fixture")]


def _cu_screenshot(window, width):
    if fault == "desktop_unmask":
        assert window == "display:1"
        return dict(window=_cu_layout(None)["surface"], frame=window, width=width, height=300,
                    png=b"current" if (home / "changed").exists() else b"sensitive")
    assert window == "17:42" and width == 800
    state = _fixture_tree(window, 32)
    label = state["nodes"][0]["name"]
    if fault == "mixed" and (home / "changed").exists():
        state["window"]["title"] = "different"
    if fault == "stalled" and clicked:
        label = "fresh"
    if fault == "idle_change" and (home / "changed").exists():
        label = "changed pixels"
    if fault == "wide":
        return dict(width=1280, height=1004, window=state["window"], frame="frame", png=label.encode())
    return dict(width=800, height=600, window=state["window"], frame="frame", png=label.encode())


def _cu_input_focus(window):
    if fault == "editor_deactivated":
        raise RuntimeError("focus_unavailable")
    if fault == "fast_focus_password":
        raise RuntimeError("protected_node")
    if fault == "fast_focus_changed":
        return "other"
    if fault == "fast_focus":
        return "canvas"


def _cu_input_stamp():
    changed = fault == "desktop_takeover" and (home / "takeover").exists()
    return (2 if changed else 1, 10, 20)


def _cu_same_target(action, before, after):
    raise AssertionError("pointer delivery must not compare pixels")


class _CuControl:
    editor_window = None
    pointer = None

    def __init__(self, background):
        self.background = background

    def act(self, window, batch, frame, private):
        if isinstance(window, dict):
            return [_cu_desktop_act(window, a, private) if self.background else _cu_foreground_act(window, a)
                    for a in batch]
        if isinstance(window, _CuCapture):
            if fault == "editor_deactivated" and batch[0]["action"] == "click":
                self.editor_window = window.id
            return _cu_act(window.id, batch, True, "frame")
        return _cu_act(window, batch, self.background, frame)


class _CuCapture:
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

    def read(self, after, wait_ms):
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
        if fault == "idle_change" and after:
            raise RuntimeError("frame_timeout")
        if fault == "mixed_once" and (home / "changed").exists():
            shot["window"]["title"] = "earlier"
        label = _fixture_tree(self.id, 32)["nodes"][-1]["name"]
        seq = ["before", "different", "after"].index(label) + 1
        if shot["png"] == b"changed pixels":
            seq = 2
        if self.resumed:
            seq += 1
        if after >= seq:
            raise RuntimeError("frame_timeout")
        return dict(shot, seq=seq)


def _desktop_windows():
    def win(pid, app, wid, x):
        return dict(pid=pid, process_start=pid+100, app=app, title=app + str(wid),
                    id=f"{pid}:{wid}", bounds=dict(x=x, y=0, width=200, height=300))
    stack = [win(10, "Browser", 11, 0), win(20, "Editor", 22, 200),
             win(20, "Editor", 23, 400), win(30, "Kaku", 33, 600)]
    if fault.startswith("desktop_compose") and (home / "compose").exists():
        stack.insert(0, win(20, "Editor", 24, 0))
    if fault == "desktop_cover":
        stack[0]["bounds"]["x"] = 200
    if fault == "desktop_mail":
        stack[0]["app"] = "邮件"
    if fault == "desktop_unmask":
        stack.pop()  # No terminal to mask in this fixture.
    if launched:
        stack.insert(0, win(40, "Blender", 44, 0))
    if (home / "changed").exists() and fault == "desktop_swap":
        stack[0] = win(55, "Other", 66, 0)
    return stack


def _cu_layout(binding):
    global clicked, desktop_reads
    stack = _desktop_windows()
    if fault == "desktop_churn":
        stack[-1]["title"] = str(monotonic())
    region = dict(x=0, y=0, width=800, height=300)
    surface = dict(pid=0, id="display:1", bounds=region, app="", title="")
    if binding:
        stack = [w for w in stack if (w["pid"], w["process_start"]) == binding]
        assert stack
        surface = dict(stack[0], id="app:crop", bounds=dict(region, x=stack[0]["bounds"]["x"],
                                                          width=200*len(stack)))
    # A window that is still opening invalidates the samples that read it.
    if fault in ("desktop_settle", "desktop_unstable") and clicked and binding:
        desktop_reads += 1
        if fault == "desktop_unstable" or desktop_reads <= 4:
            stack[-1]["title"] += "."
    modal = {"20:22": "20:23"} if fault == "desktop_modal" else {}
    if fault == "desktop_keyboard_modal" and clicked:
        modal = {"20:22": "20:23"}
    visible = {w["id"]: [w["bounds"]] for w in stack}
    if fault == "desktop_cover" and not binding:
        visible["20:22"] = []
    return dict(surface=surface, windows=stack, hidden=[], modal=modal, visible=visible)


def _cu_application(name):
    global polls
    if fault != "desktop_launcher":
        return None
    assert name.casefold() == "blender"
    matches = []
    if launched:
        polls += 1
        window = _desktop_windows()[0]
        if polls == 1:
            window = dict(window, id="41:45", pid=41, process_start=141)
        matches.append(window)
    return dict(executable="blender", app_id=None, windows=matches)


def _cu_launch(name):
    global launched
    assert name == "Blender"
    launched = True


def _cu_mask_png(png, bounds, fields):
    if fault == "desktop_compose_protected":
        assert fields == [dict(x=0, y=0, width=200, height=300)]
        return b"redacted"
    if fault == "desktop_unmask":
        assert fields[0]["x"] == 0
        return b"redacted"
    if fault == "desktop_privacy_error":
        assert {r["x"] for r in fields} == {200, 400, 600}
    else:
        assert fields and fields[0]["x"] == 600
    return b"safe-screen"


def _cu_compose(bounds, layers, width):
    assert all(b"Editor" in pixels or b"Blender" in pixels for _, pixels in layers)
    return width, 300, b"private:" + b"|".join(p for _, p in layers)


def _cu_map(bounds, frame, action):
    return dict(action, x=action["x"]+bounds["x"], y=action["y"]+bounds["y"])


def _cu_editor_focus_at(window, x, y):
    if fault == "desktop_wrong_focus":
        assert window["id"] == "10:11"
        return y < 30
    if fault in ("pixel_editor", "pixel_missed"):
        assert window["id"] == "17:42" and (x, y) == (200, 290)
        return fault == "pixel_editor"
    return None


def _cu_desktop_act(window, action, private):
    global clicked
    assert window["app"] != "Kaku"
    if fault.startswith("desktop_cover") and window["id"] == "20:22":
        assert private
        assert action["x"] == 300
    clicked = action["action"] == "click"
    if fault == "desktop_slow_enter" and action["action"] == "key":
        (home / "slow").touch()
    if fault.startswith("desktop_compose") and action["action"] == "click":
        (home / "compose").touch()
    with (home / "actions").open("a") as log:
        print(window["id"], action["action"], file=log)
    return dict(via="fixture")


class _DesktopStream:
    def __init__(self, window, width):
        self.window = window
        self.width = width

    def read(self, after, wait_ms):
        if fault == "desktop_keyboard" and clicked:
            raise AssertionError("keyboard dispatch captured the display")
        if fault == "desktop_unmask":
            if after:
                raise RuntimeError("frame_timeout")
            return dict(_cu_screenshot(self.window, self.width), seq=1)
        w = (_cu_layout(None)["surface"] if self.window == "display:1" else
             next(w for w in _desktop_windows() if w["id"] == self.window))
        return dict(window=w, frame=w["id"], width=self.width, height=300, seq=after+1, png=w["title"].encode())

    def close(self):
        pass


if fault.startswith("desktop"):
    _CuCapture = _DesktopStream


def _cu_activate_window(window):
    assert window in _cu_windows()
    (home / "activated").write_text(window["id"])


def _cu_foreground_act(window, action):
    assert (home / "activated").read_text() == window["id"]
    if fault == "desktop_lost":
        raise RuntimeError("not_foreground")
    method = action["action"]
    if method in ("click", "move"):
        assert (action["x"], action["y"]) == ((320,90) if window["id"]=="20:22" else (180,190))
    if method == "key":
        assert action["key"] == "ctrl+a"
    with (home / "actions").open("a") as log:
        print(method, file=log)
    return dict(via="send_input")


def _cu_installed():
    return ["Editor", "Blender", "Terminal"]
