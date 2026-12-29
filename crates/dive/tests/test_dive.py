"""Run with an IPython-enabled interpreter after cargo build -p pie -p pie-dive."""
import base64
import json
import os
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import unittest

HERE = Path(__file__).resolve().parent
PIE = Path(os.environ.get("PIE_BIN", HERE.parents[2] / "target/debug/pie")).resolve()


class Model(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        self.server.requests.append(json.loads(self.rfile.read(int(self.headers["Content-Length"]))))
        step = len(self.server.requests)
        if step <= len(self.server.cells):
            if self.server.stale:
                (self.server.home / "changed").touch()
            msg = dict(role="assistant", content="old assistant text", tool_calls=[
                dict(id=str(i), type="function", function=dict(name="cu", arguments=json.dumps(
                    dict(code=self.server.cells[step - 1])))) for i in range(2)
            ])
            reason = "tool_calls"
        else:
            msg = dict(role="assistant", content="done")
            reason = "stop"
        data = json.dumps(dict(choices=[dict(index=0, message=msg, finish_reason=reason)])).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


class Terminal(unittest.TestCase):
    def invoke(self, *args, stale=False, closed=False, fault="", task="TestApp task", code="await cu.click(0)"):
        if not fault.startswith("desktop") and "--window" not in args:
            args = ("--window", "42", *args)
        with tempfile.TemporaryDirectory() as tmp, HTTPServer(("127.0.0.1", 0), Model) as server:
            home = server.home = Path(tmp)
            server.requests, server.stale = [], stale
            server.cells = [code] if isinstance(code, str) else code
            (home / "Applications" / "Blender.app").mkdir(parents=True)
            if closed:
                (home / "closed").touch()
            (home / "config.toml").write_text(
                f'base_url = "http://127.0.0.1:{server.server_port}/v1/"\napi_key = "local"\nmodel = "test"\n')
            threading.Thread(target=server.serve_forever, daemon=True).start()
            try:
                p = subprocess.run([PIE, "dive", "--python", sys.executable, *args, task],
                                   cwd=home, capture_output=True, text=True, timeout=20,
                                   env=dict(os.environ, DIVE_FIXTURE_FAULT=fault, HOME=tmp, OPENAI_BASE_URL="", PIE_HOME=tmp, PYTHONPATH=str(HERE / "fake"),
                                            PYTHONDONTWRITEBYTECODE="1", OPENAI_API_KEY="local"))
            finally:
                server.shutdown()
            self.requests = server.requests
            self.detached = (home / "detached").exists()
            log = home / "actions"
            self.actions = log.read_text() if log.exists() else ""
            return p

    def test_latest_only(self):
        p = self.invoke("--window", "42")
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(p.stdout.strip(), "done")
        self.assertEqual(self.actions, "click\n")
        self.assertEqual(len(self.requests), 2)
        for r, expected in zip(self.requests, ("before", "after")):
            self.assertEqual([t["function"]["name"] for t in r["tools"]], ["cu"])
            self.assertEqual([m["role"] for m in r["messages"]], ["system", "user"])
            text, image = r["messages"][1]["content"]
            self.assertIn("[0] Button " + expected, text["text"])
            self.assertIn("TestApp task", text["text"])
            self.assertEqual(base64.b64decode(image["image_url"]["url"].split(",")[1]), expected.encode())
        self.assertNotIn("old assistant text", str(self.requests[1]))
        self.assertNotIn("[0] Button before", str(self.requests[1]))
        self.assertIn("cu.click", str(self.requests[1]))

    def test_stale_index(self):
        p = self.invoke("--tree-only", stale=True)
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.actions, "")
        text = self.requests[1]["messages"][1]["content"]
        self.assertIsInstance(text, str)
        self.assertIn("[0] Button different", text)
        self.assertIn("已跳过点击", text)

    def test_window_closed_does_not_replay_a_stale_frame(self):
        p = self.invoke(closed=True)
        self.assertNotEqual(p.returncode, 0)
        self.assertIn("window was closed", p.stderr)
        self.assertEqual(self.actions, "click\n")
        self.assertEqual(len(self.requests), 1)

    def test_missing_window_does_not_fall_back(self):
        p = self.invoke("--window", "99")
        self.assertNotEqual(p.returncode, 0)
        self.assertIn("--list-windows", p.stderr)
        self.assertEqual(self.requests, [])

    def test_desktop_routes_click_then_keys_and_switches_by_name(self):
        p = self.invoke(fault="desktop", task="Browser 和 Editor", code=[
            'await cu.click_at(260, 90); await cu.type("abc")',
            'await cu.open("Browser")',
            'await cu.key("cmd+l")',
        ])
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.actions, "20:22 click\n20:22 type\n10:11 key\n", p.stderr)
        for req, app in zip(self.requests, ["Browser", "Editor", "Browser", "Browser"], strict=True):
            text, image = req["messages"][1]["content"]
            self.assertIn('"scope":"screen"', text["text"])
            self.assertIn('"app":"' + app + '"', text["text"])
            self.assertEqual(base64.b64decode(image["image_url"]["url"].split(",")[1]), b"safe-screen")
            self.assertNotIn("Kaku", text["text"])

    def test_app_crop_routes_sibling_and_refuses_other_apps(self):
        p = self.invoke("--app", "Editor", fault="desktop", code=[
            'await cu.click_at(250, 90); await cu.key("a")', 'await cu.open("Browser")'])
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.actions, "20:23 click\n20:23 key\n", p.stderr)
        self.assertIn("禁止切换应用", p.stderr)
        for req in self.requests:
            text, image = req["messages"][1]["content"]
            self.assertIn('"scope":"app"', text["text"])
            self.assertIn("Editor22", text["text"])
            self.assertIn("Editor23", text["text"])
            self.assertEqual(base64.b64decode(image["image_url"]["url"].split(",")[1]),
                             b"private:Editor22|Editor23")

    def test_desktop_controls_can_target_sibling(self):
        p = self.invoke("--tree-only", fault="desktop", code=[
            'await cu.open("Editor")', 'await cu.click(1)', 'await cu.type("hello")'])
        self.assertEqual(self.actions, "20:23 press\n20:23 type\n", p.stderr)
        self.assertTrue(all(isinstance(r["messages"][1]["content"], str) for r in self.requests))

    def test_large_window_leaves_room_for_sibling_and_keeps_focus(self):
        p = self.invoke("--app", "Editor", "--tree-only", fault="desktop_full", code="await cu.click(149)")
        self.assertEqual(p.returncode, 0, p.stderr)
        state = json.loads(self.requests[0]["messages"][1]["content"].split("Current observation: ")[1])
        self.assertTrue(state["truncated"])
        self.assertIn("Action149 focused", state["tree"])
        self.assertIn("[149] Button Editor23", state["tree"])
        self.assertEqual(self.actions, "20:23 press\n")

    def test_open_localized_mail_by_name(self):
        p = self.invoke("--tree-only", fault="desktop_mail", code='await cu.open("Mail")')
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertIn("open: 邮件", p.stderr)

    def test_first_request_waits_for_the_control_tree(self):
        p = self.invoke(fault="loading", code="await cu.click(0)")
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertIn("[0] Button before", self.requests[0]["messages"][1]["content"][0]["text"])
        self.assertEqual(self.actions, "click\n")

    def test_click_web_editor_then_type_requires_the_clicked_focus(self):
        for fault in ("compose", "other_editor", "missed_click"):
            with self.subTest(fault=fault):
                p = self.invoke(fault=fault, code='await cu.click_at(140, 190); await cu.type("draft")')
                self.assertEqual(p.returncode, 0, p.stderr)
                expected = "click\ntype draft\n" if fault == "compose" else "click\n"
                self.assertEqual(self.actions, expected, p.stderr)

    def test_stale_desktop_click_does_not_land_in_new_app(self):
        p = self.invoke(fault="desktop_swap", stale=True, code="await cu.click_at(20, 90)")
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.actions, "", p.stderr)
        self.assertIn("目标窗口已变化", p.stderr)

    def test_idle_screen_never_reuses_unmasked_pixels_after_secure_field_disappears(self):
        p = self.invoke(fault="desktop_unmask", stale=True, code="pass")
        self.assertEqual(p.returncode, 0, p.stderr)
        images = [r["messages"][1]["content"][1]["image_url"]["url"] for r in self.requests]
        self.assertEqual([base64.b64decode(s.split(",")[1]) for s in images],
                         [b"redacted", b"current"])

    def test_unrelated_layout_change_rechecks_before_input_without_replaying_click(self):
        p = self.invoke(fault="desktop_churn", code='await cu.click_at(50, 90); await cu.key("a")')
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.actions, "10:11 click\n10:11 key\n", p.stderr)

    def test_new_target_invalidates_previous_indices(self):
        p = self.invoke(fault="desktop", code="await cu.click_at(240, 10); await cu.click(0)")
        self.assertEqual(self.actions, "20:22 click\n", p.stderr)
        self.assertIn("等待新的控件树", p.stderr)

    def test_pinned_window_refuses_open(self):
        p = self.invoke("--window", "42", code='await cu.open("Editor")')
        self.assertEqual(self.actions, "", p.stderr)
        self.assertIn("禁止切换应用", p.stderr)

    def test_launch_and_wait_for_correct_window(self):
        p = self.invoke(fault="desktop", code=['await cu.open("Blender")', 'await cu.key("a")'])
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.actions, "40:44 key\n", p.stderr)
        self.assertIn("Blender", self.requests[1]["messages"][1]["content"][0]["text"])

    def test_desktop_blocks_terminal_and_rejects_scope_widening(self):
        for code in ['await cu.open("Kaku")','await cu.click_at(650, 40)']:
            p = self.invoke(fault="desktop", code=code)
            self.assertEqual(self.actions, "", p.stderr)
            self.assertIn("ValueError", p.stderr)
        for args in [("--window", "42", "--app", "Editor"), ("--app", " "), ("--window", "")]:
            p = self.invoke(*args, fault="desktop")
            self.assertNotEqual(p.returncode, 0)
            self.assertEqual(self.requests, [])

    def test_loop_and_persistent_variables(self):
        p = self.invoke(code=["""keys = ["a", "b", "c"]
for key in keys:
    await cu.key(key)
await cu.type("".join(keys))
await cu.key("return")""", "print(keys[-1])"])
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.actions, "key a\nkey b\nkey c\ntype abc\nkey enter\n")
        self.assertEqual(len(self.requests), 3)
        text = self.requests[1]["messages"][1]["content"][0]["text"]
        self.assertIn('"completed_calls":5', text)
        self.assertIn("[0] Button different", text)
        self.assertIn("Success: c", str(self.requests[2]))

    def test_action_error_stops_remaining_calls_and_refreshes(self):
        p = self.invoke(code='await cu.key("a"); await cu.key("fail"); await cu.key("b")')
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.actions, "key a\n")
        text = self.requests[1]["messages"][1]["content"][0]["text"]
        self.assertIn("key refused", text)
        self.assertIn('"completed_calls":1', text)
        self.assertIn("[0] Button different", text)

    def test_stale_mid_cell_click_is_rejected(self):
        p = self.invoke(code='await cu.key("a"); await cu.click(0)')
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertIn("已跳过点击", p.stderr)
        self.assertEqual(self.actions, "key a\n")

    def test_coordinates_notes_and_wait(self):
        p = self.invoke(code=[
            'cu.note("object selected"); await cu.wait(10); await cu.move(120, 90)',
            'await cu.drag(10, 20, 130, 40, modifiers=["shift"])',
            'await cu.scroll(10, 20, "down", 4)',
            'await cu.press(0)',
        ])
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.actions, "move\ndrag\nscroll\nclick\n")
        for request in self.requests[1:]:
            text = request["messages"][1]["content"][0]["text"]
            frame = json.loads(text.split("Current observation: ")[1])
            self.assertEqual(frame["notes"], ["object selected"])
            self.assertEqual(frame["completed_calls"], 1)

    def test_invalid_drag_and_tree_only_coordinates(self):
        p = self.invoke(code='await cu.drag(0, 0, 800, 2)')
        self.assertIn("坐标不在截图范围内", p.stderr)
        self.assertEqual(self.actions, "")
        p = self.invoke("--tree-only", code='await cu.scroll(10, 20, "down", 4)')
        self.assertIn("纯控件树模式", p.stderr)
        self.assertEqual(self.actions, "")

    def test_suspension_recovers_without_replaying_input(self):
        for fault in ("paused", "suspended"):
            with self.subTest(fault=fault):
                p = self.invoke(fault=fault)
                self.assertEqual(p.returncode, 0, p.stderr)
                self.assertEqual(self.actions, "click\n")
                self.assertEqual(self.detached, fault == "suspended")
                self.assertIn("Button after", str(self.requests[-1]))

    def test_unrecoverable_capture_is_not_a_model_protocol_error(self):
        for fault, reason in (("broken", "stream_suspended"), ("resized", "stale_frame"),
                              ("stopped", "stream_stopped")):
            with self.subTest(fault=fault):
                p = self.invoke(fault=fault)
                self.assertNotEqual(p.returncode, 0)
                self.assertEqual(len(self.requests), 1)
                self.assertEqual(self.actions, "click\n")
                self.assertIn(reason, p.stderr)
                self.assertNotIn("协议错误", p.stderr)
                self.assertEqual(self.detached, fault != "stopped")

    def test_stalled_stream_checks_independent_screenshot(self):
        p = self.invoke(fault="stalled")
        self.assertEqual(p.returncode, 0, p.stderr)
        image = self.requests[1]["messages"][-1]["content"][1]["image_url"]["url"]
        self.assertEqual(base64.b64decode(image.split(",")[1]), b"fresh")

    def test_click_fallback_only_for_verified_unsupported_press(self):
        for fault, args, code, expected in [
            ("no_press", [], "click", "click\n"),
            ("no_press", ["--tree-only"], "click", ""),
            ("no_press", [], "press", ""),
            ("stale_center", [], "click", ""),
            ("press_timeout", [], "click", ""),
        ]:
            with self.subTest(fault=fault, args=args, code=code):
                p = self.invoke(*args, fault=fault, code=f"await cu.{code}(0)")
                self.assertEqual(p.returncode, 0, p.stderr)
                self.assertEqual(self.actions, expected, p.stderr)

    def test_focus_switch_after_move_blocks_typing(self):
        p = self.invoke(fault="focus_change", code='await cu.move(600, 100); await cu.type("test")')
        self.assertEqual(self.actions, "move\n", p.stderr)
        self.assertIn("输入焦点已变化", p.stderr)

    def test_clock_does_not_invalidate_unrelated_control(self):
        p = self.invoke(fault="noise", stale=True, code="await cu.click(0)")
        self.assertEqual(self.actions, "focus\n", p.stderr)

    def test_idle_stream_never_approves_a_cached_click(self):
        p = self.invoke(fault="idle_change", stale=True, code="await cu.click_at(120, 90)")
        self.assertEqual(self.actions, "", p.stderr)
        self.assertIn("目标区域已变化", p.stderr)

    def test_momentary_mismatch_is_rechecked(self):
        p = self.invoke(fault="mixed_once", stale=True)
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertNotIn("earlier", str(self.requests))
        self.assertEqual(self.actions, "")

    def test_inconsistent_screenshot_and_tree_cannot_be_sent(self):
        p = self.invoke(fault="mixed", stale=True)
        self.assertNotEqual(p.returncode, 0)
        self.assertEqual(self.actions, "")
        self.assertEqual(len(self.requests), 1)
        self.assertIn("frame_window_mismatch", p.stderr)

    def test_only_target_changes_block_click(self):
        for fault in ("inside", "outside"):
            with self.subTest(fault=fault):
                p = self.invoke(fault=fault, stale=True, code="await cu.click_at(120, 90)")
                self.assertEqual(p.returncode, 0, p.stderr)
                self.assertEqual(self.actions, "click\n" if fault == "outside" else "")
                if fault == "inside":
                    self.assertIn("目标区域已变化", p.stderr)

    def test_limit(self):
        p = self.invoke("--max-steps", "1")
        self.assertNotEqual(p.returncode, 0)
        self.assertIn("步上限", p.stderr)
        self.assertEqual(len(self.requests), 1)


if __name__ == "__main__":
    unittest.main()
