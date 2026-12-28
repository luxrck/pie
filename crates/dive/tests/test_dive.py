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
        if len(self.server.requests) == 1:
            if self.server.stale:
                (self.server.home / "changed").touch()
            msg = dict(role="assistant", content="old assistant text", tool_calls=[
                dict(id=str(i), type="function", function=dict(name="cu", arguments=json.dumps(
                    dict(code="await cu.click(w, 3)")))) for i in range(2)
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
    def invoke(self, *args, stale=False, closed=False):
        with tempfile.TemporaryDirectory() as tmp, HTTPServer(("127.0.0.1", 0), Model) as server:
            home = server.home = Path(tmp)
            server.requests, server.stale = [], stale
            if closed:
                (home / "closed").touch()
            (home / "config.toml").write_text(
                f'base_url = "http://127.0.0.1:{server.server_port}/v1/"\napi_key = "local"\nmodel = "test"\n')
            threading.Thread(target=server.serve_forever, daemon=True).start()
            try:
                p = subprocess.run([PIE, "dive", "--python", sys.executable, *args, "TestApp task"],
                                   cwd=home, capture_output=True, text=True, timeout=20,
                                   env=dict(os.environ, PIE_HOME=tmp, PYTHONPATH=str(HERE / "fake"),
                                            PYTHONDONTWRITEBYTECODE="1", OPENAI_API_KEY="local"))
            finally:
                server.shutdown()
            self.requests = server.requests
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
            self.assertIn("[3] " + expected, text["text"])
            self.assertIn("TestApp task", text["text"])
            self.assertEqual(base64.b64decode(image["image_url"]["url"].split(",")[1]), expected.encode())
        self.assertNotIn("old assistant text", str(self.requests[1]))
        self.assertNotIn("[3] before", str(self.requests[1]))
        self.assertIn("cu.click", str(self.requests[1]))

    def test_stale_index(self):
        p = self.invoke("--tree-only", stale=True)
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.actions, "")
        text = self.requests[1]["messages"][1]["content"]
        self.assertIsInstance(text, str)
        self.assertIn("[3] different", text)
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

    def test_limit(self):
        p = self.invoke("--max-steps", "1")
        self.assertNotEqual(p.returncode, 0)
        self.assertIn("步上限", p.stderr)
        self.assertEqual(len(self.requests), 1)


if __name__ == "__main__":
    unittest.main()
