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
    def invoke(self, *args, stale=False, closed=False, fault="", task="TestApp task", code="await cu.click(w, 0)"):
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

    @unittest.skipUnless(sys.platform == "darwin", "app bundle discovery")
    def test_launch_and_wait_for_correct_window(self):
        p = self.invoke(task="用blender做一个3d冰块模型", code="await cu.click_at(w, 120, 90)")
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertIn("Blender #17:42", p.stderr)
        self.assertIn("posted via fixture", p.stderr)
        self.assertEqual(self.actions, "click\n")

    def test_unknown_ambiguous_and_terminal_targets_stop_before_sampling(self):
        for task in ("用NotInstalled做模型", "TestApp 和 Editor", "Kaku", "OpenTestAppDemo"):
            with self.subTest(task=task):
                p = self.invoke(task=task)
                self.assertNotEqual(p.returncode, 0)
                self.assertIn("--window", p.stderr)
                self.assertEqual(self.requests, [])
                self.assertEqual(self.actions, "")

    def test_loop_and_persistent_variables(self):
        p = self.invoke(code=["""keys = ["a", "b", "c"]
for key in keys:
    await cu.key(w, key)
await cu.type(w, "".join(keys))
await cu.key(w, "return")""", "print(keys[-1])"])
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.actions, "key a\nkey b\nkey c\ntype abc\nkey enter\n")
        self.assertEqual(len(self.requests), 3)
        text = self.requests[1]["messages"][1]["content"][0]["text"]
        self.assertIn('"completed_calls":5', text)
        self.assertIn("[0] Button different", text)
        self.assertIn("Success: c", str(self.requests[2]))

    def test_action_error_stops_remaining_calls_and_refreshes(self):
        p = self.invoke(code='await cu.key(w, "a"); await cu.key(w, "fail"); await cu.key(w, "b")')
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.actions, "key a\n")
        text = self.requests[1]["messages"][1]["content"][0]["text"]
        self.assertIn("key refused", text)
        self.assertIn('"completed_calls":1', text)
        self.assertIn("[0] Button different", text)

    def test_stale_mid_cell_click_is_rejected(self):
        p = self.invoke(code='await cu.key(w, "a"); await cu.click(w, 0)')
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertIn("已跳过点击", p.stderr)
        self.assertEqual(self.actions, "key a\n")

    def test_coordinates_notes_and_wait(self):
        p = self.invoke(code=[
            'cu.note("object selected"); await cu.wait(10); await cu.move(w, 120, 90)',
            'await cu.drag(w, 10, 20, 130, 40, modifiers=["shift"])',
            'await cu.scroll(w, 10, 20, "down", 4)',
            'await cu.press(w, 0)',
        ])
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.actions, "move\ndrag\nscroll\nclick\n")
        for request in self.requests[1:]:
            text = request["messages"][1]["content"][0]["text"]
            frame = json.loads(text.split("Current window: ")[1])
            self.assertEqual(frame["notes"], ["object selected"])
            self.assertEqual(frame["completed_calls"], 1)

    def test_invalid_drag_and_tree_only_coordinates(self):
        p = self.invoke(code='await cu.drag(w, 0, 0, 800, 2)')
        self.assertIn("坐标不在截图范围内", p.stderr)
        self.assertEqual(self.actions, "")
        p = self.invoke("--tree-only", code='await cu.scroll(w, 10, 20, "down", 4)')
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

    def test_only_target_changes_block_click(self):
        for fault in ("inside", "outside"):
            with self.subTest(fault=fault):
                p = self.invoke(fault=fault, stale=True, code="await cu.click_at(w, 120, 90)")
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
