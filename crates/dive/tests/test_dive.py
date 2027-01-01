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
        if step == 1 and self.server.correction and not self.server.mid_cell:
            import time
            os.write(self.server.writer, self.server.correction.encode() + b"\n")
            time.sleep(.2)
        if step == 1 and self.server.mid_cell:
            def steer():
                import time
                for _ in range(500):
                    if (self.server.home / "actions").exists():
                        os.write(self.server.writer, self.server.correction.encode() + b"\n")
                        return
                    time.sleep(.01)
            threading.Thread(target=steer, daemon=True).start()
        if step <= len(self.server.cells):
            if self.server.stale:
                (self.server.home / "changed").touch()
            msg = dict(role="assistant", reasoning_content="fixture thought", content="old assistant text", tool_calls=[
                dict(id=str(i), type="function", function=dict(name="cu", arguments=json.dumps(
                    dict(code=self.server.cells[step - 1], progress=self.server.progress.get(step, ""))))) for i in range(2)
            ])
            reason = "tool_calls"
        else:
            msg = dict(role="assistant", reasoning_content="final thought", content="done")
            reason = "stop"
        data = json.dumps(dict(choices=[dict(index=0, message=msg, finish_reason=reason)])).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


class Terminal(unittest.TestCase):
    def invoke(self, *args, progress=None, stale=False, closed=False, correction=None, mid_cell=False, panel=None, fault="", task="TestApp task", code="await cu.move(120, 90); await cu.click()"):
        if not fault.startswith("desktop") and "--window" not in args:
            args = ("--window", "42", *args)
        with tempfile.TemporaryDirectory() as tmp, HTTPServer(("127.0.0.1", 0), Model) as server:
            home = server.home = Path(tmp)
            server.requests, server.stale = [], stale
            server.progress = progress or {}
            server.cells = [code] if isinstance(code, str) else code
            (home / "Applications" / "Blender.app").mkdir(parents=True)
            if closed:
                (home / "closed").touch()
            (home / "config.toml").write_text(
                f'base_url = "http://127.0.0.1:{server.server_port}/v1/"\napi_key = "local"\nmodel = "test"\n')
            (home / "custom.toml").write_text((home / "config.toml").read_text().replace(
                'model = "test"', 'model = "from-config"'))
            threading.Thread(target=server.serve_forever, daemon=True).start()
            server.correction = json.dumps(correction) if panel and correction else correction
            server.mid_cell = mid_cell
            reader, server.writer = os.pipe()
            try:
                cmd = [PIE, "dive", "--python", sys.executable, *args]
                env = os.environ.copy()
                if panel:
                    env["PIE_DIVE_PANEL_PID"] = str(panel)
                    os.write(server.writer, json.dumps(task).encode() + b"\n")
                else:
                    cmd.append(task)
                p = subprocess.run(cmd, stdin=reader,
                                   cwd=home, capture_output=True, text=True, timeout=30,
                                   env=dict(env, DIVE_FIXTURE_FAULT=fault, HOME=tmp, OPENAI_BASE_URL="", PIE_HOME=tmp, PYTHONPATH=str(HERE / "fake"),
                                            PYTHONDONTWRITEBYTECODE="1", OPENAI_API_KEY="local"))
            finally:
                server.shutdown()
                os.close(reader)
                os.close(server.writer)
            self.saved = {str(f.relative_to(home)).replace(chr(92), "/"): f.read_bytes()
                          for f in home.rglob("*") if f.is_file() and "sessions" in f.parts}
            self.requests = server.requests
            self.detached = (home / "detached").exists()
            log = home / "actions"
            self.actions = log.read_text() if log.exists() else ""
            return p

    def test_background_cursor_uses_cu_and_maps_desktop_coordinates(self):
        p = self.invoke(fault="cursor", code="""
await cu.move(120, 90)
await cu.click()
assert _dive.cursor.overlay.events == [
    (180, 190, "arrow", "move"), (180, 190, "arrow", "click")
]
""")
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.actions, "move\nclick\n")
        self.assertIn("[tool] cu · 0 · success", p.stderr)

    @unittest.skipUnless(sys.platform in ("darwin", "win32"), "virtual cursor")
    def test_no_cursor(self):
        p = self.invoke("--no-cursor", fault="cursor", code="assert _dive.cursor is None\nawait cu.move(120, 90); await cu.click()")
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.actions, "move\nclick\n")

    @unittest.skipUnless(sys.platform in ("darwin", "win32"), "foreground")
    def test_foreground_routes_screen_app_and_window(self):
        for args, fault, prefix in [
            ([], "", ""),
            (["--app","Editor"], "desktop", ""),
            ([], "desktop", 'await cu.open("Editor")'),
        ]:
            with self.subTest(args=args, fault=fault):
                code = ['assert _dive.cursor is None\nawait cu.move(120,90); await cu.click(); await cu.key("ctrl+a")']
                if prefix:
                    code = [prefix, code[0].replace("move(120", "move(320")]
                p = self.invoke("--foreground", *args, fault=fault, code=code)
                self.assertEqual(p.returncode, 0, p.stderr)
                self.assertEqual(self.actions, "move\nclick\nkey\n", p.stderr)
                prompt = self.requests[0]["messages"][0]["content"]
                self.assertIn("foreground desktop agent", prompt)
                if sys.platform == "win32":
                    self.assertIn('cu.key("a", modifiers=["ctrl"])', prompt)
                    self.assertIn("ctrl, shift, alt, win", prompt)
                else:
                    self.assertIn('cu.key("cmd+shift+p")', prompt)
                    self.assertNotIn("ctrl, shift, alt, win", prompt)
                self.assertNotIn("Never attempt keyboard shortcuts", prompt)
                self.assertIn("posted via send_input",p.stderr)

    @unittest.skipUnless(sys.platform in ("darwin", "win32"), "foreground")
    def test_foreground_does_not_fall_back_after_focus_loss(self):
        p = self.invoke("--foreground","--app","Editor",fault="desktop_lost")
        self.assertEqual(self.actions, "", p.stderr)
        self.assertIn("not_foreground", p.stderr)

    @unittest.skipUnless(sys.platform in ("darwin", "win32"), "foreground")
    def test_unrelated_input_does_not_end_the_task(self):
        p = self.invoke("--foreground", "--app", "Editor", fault="desktop_takeover", code="""
await cu.move(120,90)
from pie import _pie_rs
(_pie_rs.home / "takeover").touch()
await cu.click()
await cu.key("ctrl+a")
""")
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.actions, "move\nclick\nkey\n", p.stderr)
        self.assertEqual(len(self.requests), 2)

    def test_correction_skips_stale_action_and_survives_context_replacement(self):
        p = self.invoke(correction="only move", stale=True, fault="idle_change",
                        code=["await cu.move(120,90); await cu.click()", "await cu.move(120,90)"])
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.actions, "move\n", p.stderr)
        self.assertEqual(len(self.requests), 3)
        for i, request in enumerate(self.requests):
            text = request["messages"][-1]["content"][1]["text"]
            self.assertEqual("only move" in text, i > 0)
            image = request["messages"][-1]["content"][0]["image_url"]["url"]
            self.assertEqual(base64.b64decode(image.split(",")[1]) == b"changed pixels", i > 0)
        self.assertTrue(any(b"only move" in v for k, v in self.saved.items() if k.endswith("session.jsonl")))

    def test_panel_steers_same_task_without_sending_raw_output(self):
        p = self.invoke(panel=999, task="--test", correction="use c\nplease", mid_cell=True, code=[
            'await cu.key("a"); await cu.wait(2000); await cu.key("b")',
            'await cu.key("c")'])
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.actions, "key a\nkey c\n")
        self.assertIn("--test", str(self.requests[0]))
        self.assertIn("please", str(self.requests[1]))
        events = list(map(json.loads, p.stdout.splitlines()))
        self.assertEqual([e["state"] for e in events], ["step", "steered", "step", "step", "done"])
        self.assertEqual(events[-1]["text"], "done")

    @unittest.skipUnless(sys.platform in ("darwin", "win32"), "foreground")
    def test_foreground_panel_restores_input_to_the_target(self):
        p = self.invoke("--foreground", fault="desktop", panel=999, code='await cu.key("ctrl+a")')
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.actions, "key\n", p.stderr)

    def test_panel_is_never_a_target(self):
        p = self.invoke(panel=17, code=[])
        self.assertNotEqual(p.returncode, 0)
        self.assertEqual(json.loads(p.stdout)["state"], "error")
        self.assertEqual(self.requests, [])

    def test_correction_between_actions(self):
        p = self.invoke(mid_cell=True, correction="use c", code=[
            'await cu.key("a"); await cu.wait(2000); await cu.key("b")',
            'await cu.key("c")'])
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.actions, "key a\nkey c\n")
        self.assertIn("use c", str(self.requests[1]))

    def test_progress_only_tracks_delivered_commands(self):
        p = self.invoke(code=[
            'n = await cu.task("edit"); await cu.key("a"); await cu.key("fail"); await cu.type("never_sent")',
            'await cu.done(n); await cu.note("first field verified")'])
        self.assertEqual(p.returncode, 0, p.stderr)
        for r in self.requests[1:]:
            text = r["messages"][-1]["content"][1]["text"]
            self.assertNotIn("never_sent", text)
            frame = json.loads(text.split("Current observation: ")[1])
            self.assertEqual(frame["commands"], ["cu.key('a')"])
            self.assertEqual(frame["tasks"], [dict(id=1, goal="edit", done=r is self.requests[-1])])

    def test_refused_limit(self):
        p = self.invoke(code=['await cu.key("fail")'] * 4)
        self.assertNotEqual(p.returncode, 0)
        self.assertEqual(len(self.requests), 3)
        self.assertIn("连续 3 轮执行失败", p.stderr)

    def test_completion_locks_actions_and_preserves_subgoals(self):
        p = self.invoke(code=[
            'n = await cu.task("bevel"); await cu.task("bevel"); await cu.type("Add Bevel Modifier")',
            'await cu.done(n); await cu.done()',
            'await cu.key("a")',
        ])
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.actions, "type Add Bevel Modifier\n")
        text = self.requests[2]["messages"][-1]["content"][1]["text"]
        frame = json.loads(text.split("Current observation: ")[1])
        self.assertEqual(frame["tasks"], [dict(id=1, goal="bevel", done=True)])
        self.assertTrue(frame["finished"])
        self.assertIn("Answer now", text)
        self.assertIn("Add Bevel Modifier", text.split("Current observation: ")[0])
        self.assertNotIn("posted via", text)

    def test_history_redacts_sensitive_input(self):
        p = self.invoke(code='await cu.type("api_key=private-value")')
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertNotIn("private-value", str(self.requests[1]))
        self.assertIn("cu.type('[redacted]')", self.requests[1]["messages"][-1]["content"][1]["text"])

    def test_repeat_sequence_uses_actions_and_allows_recovery(self):
        keys = 'await cu.key("shift+f5"); await cu.key("home"); await cu.key("z"); await cu.key("m")'
        p = self.invoke(code=[keys, 'for k in ["shift+f5","home","z","m"]:\n    await cu.key(k)',
                              keys, 'await cu.key("escape")'])
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.actions, "key shift+f5\nkey home\nkey z\nkey m\n" * 2 + "key escape\n")
        self.assertIn("Repeated actions without visible progress", str(self.requests[2]))
        self.assertIn("Repeated action sequence blocked", str(self.requests[3]))

    def test_failed_prefix_and_alternating_sequences(self):
        p = self.invoke(code=['await cu.key("a"); await cu.key("fail")', 'await cu.key("a")']
                        + [f'await cu.key("{k}")' for k in "bcbcb"])
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.actions, "key a\n" + "key b\nkey c\n" * 2)
        self.assertIn("Partial delivery", str(self.requests[1]))
        self.assertIn("same views twice", str(self.requests[-2]))

    def test_distinct_queries_warn_without_suppressing_input(self):
        p = self.invoke(code=[f'await cu.type("query {i}"); await cu.key("enter")' for i in range(4)])
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.actions.count("key enter"), 4)
        self.assertIn("Repeated input pattern", str(self.requests[3]))

    def test_command_examples_follow_the_python_api(self):
        p = self.invoke("-m", "deepseek-flash", code=[
            "await cu.move(300,720); await cu.click()",
            "await cu.move(300,720); await cu.click(300,719)",
            "await cu.move(320,750); await cu.wheel('down', 4); await cu.key('enter')",
        ])
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertIn("Use await cu.move(x, y); await cu.click()", p.stderr)
        text = self.requests[-1]["messages"][-1]["content"][1]["text"]
        commands = json.loads(text.split("Current observation: ")[1])["commands"]
        self.assertEqual([c.split("  #")[0] for c in commands],
                         ["cu.move(300, 720)", "cu.click()", "cu.move(300, 720)",
                          "cu.move(320, 750)", "cu.wheel('down', 4)", "cu.key('enter')"])
        self.assertNotIn("cu.click(300,", text)

    def test_observed_progress_outlives_recent_steps(self):
        fact = 'Mesh "Ice" has 18818 vertices'
        p = self.invoke(progress={2: fact, 3: fact},
                        code=['await cu.type("x" * 600)'] + [f'await cu.key("{k}")' for k in 'abcdefgh'])
        self.assertEqual(p.returncode, 0, p.stderr)
        req = self.requests[-1]
        self.assertIn("progress", req["tools"][0]["function"]["parameters"]["required"])
        text = req["messages"][-1]["content"][1]["text"]
        self.assertNotIn("Step 1 Posted", text)
        progress = json.loads(text.split("Current observation: ")[1])["progress"]
        self.assertEqual(progress["observed"], [fact])
        self.assertEqual(progress["large_inputs_posted"][0]["step"], 1)
        self.assertEqual(progress["large_inputs_posted"][0]["bytes"], 600)
        self.assertNotIn(fact, str(self.requests[1]))

    def test_new_evidence_and_navigation_reset_query_warnings(self):
        p = self.invoke(progress={2: "First field verified", 3: "Second field verified"}, code=[
            'await cu.type("alpha"); await cu.key("enter")',
            'await cu.type("beta"); await cu.key("tab")',
            'await cu.type("gamma"); await cu.key("enter")'])
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertNotIn("Repeated input pattern", str(self.requests[-1]))
        self.assertIn("Second field verified", str(self.requests[-1]))

    def test_silent_submissions_guard_only_large_input_at_same_target(self):
        p = self.invoke(fault="silent", code=[
            f'await cu.move({x},90); await cu.click(); await cu.type("query {x}"); await cu.key("enter")'
            for x in (120, 121)
        ] + ['await cu.move(122,90); await cu.click(); await cu.type("x" * 3000)',
             'await cu.move(210,90); await cu.click(); await cu.type("y" * 600)'])
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertIn('"unconfirmed":', str(self.requests[2]["messages"][-1]))
        self.assertIn("Large input withheld", p.stderr)
        self.assertNotIn("x" * 50, self.actions)
        self.assertIn("y" * 600, self.actions)

    def test_repeated_text_requires_navigation(self):
        p = self.invoke(code=['await cu.type("same")'] * 2 + ['await cu.key("enter"); await cu.type("same")'])
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertIn("Duplicate text", str(self.requests[2]))
        self.assertEqual(self.actions, "type same\nkey enter\ntype same\n")

    def test_latest_only(self):
        p = self.invoke("--window", "42")
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(p.stdout.strip(), "done")
        self.assertEqual(self.actions, "move\nclick\n")
        self.assertEqual(len(self.requests), 2)
        for r, expected in zip(self.requests, ("before", "after")):
            self.assertEqual([t["function"]["name"] for t in r["tools"]], ["cu"])
            self.assertEqual([m["role"] for m in r["messages"]], ["system", "user"])
            image, text = r["messages"][1]["content"]
            self.assertIn("[0] Button " + expected, text["text"])
            self.assertIn("TestApp task", text["text"])
            self.assertEqual(base64.b64decode(image["image_url"]["url"].split(",")[1]), expected.encode())
        self.assertNotIn("old assistant text", str(self.requests[1]))
        self.assertNotIn("[0] Button before", str(self.requests[1]))
        self.assertIn("cu.click", str(self.requests[1]))

    def test_default_durable_session_and_local_observations(self):
        p = self.invoke()
        self.assertEqual(p.returncode, 0, p.stderr)
        journal, = [k for k in self.saved if k.endswith("/session.jsonl")]
        self.assertIn("/dive-", journal)
        self.assertIn(journal.split("/")[-2], p.stderr)
        for text in (b"fixture thought", b"old assistant text", b"cu.click", b"posted via", b"done"):
            self.assertIn(text, self.saved[journal])
        self.assertNotIn(b"data:image", self.saved[journal])
        base = journal.removesuffix("session.jsonl") + "dive/"
        trace = list(map(json.loads, self.saved[base + "trace.jsonl"].splitlines()))
        frames = [event["observation"] for event in trace if "observation" in event]
        self.assertEqual([self.saved[base + f["image"]] for f in frames], [b"before", b"after"])
        self.assertIn("Button after", frames[1]["tree"])
        self.assertIn("cell_ms", next(e for e in trace if e["event"] == "cell"))
        self.assertEqual(len([e for e in trace if "model_ms" in e]), 2)
        self.assertNotIn("_changes", str(self.requests))

    def test_no_save_discards_session_and_trace(self):
        p = self.invoke("--no-save")
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertFalse(self.saved)

    def test_prompt_limits_actions_to_the_capture_scope(self):
        for args, fault, screen, mouse in [
            ([], "desktop", True, True),
            (["--app", "Editor"], "desktop", False, True),
            (["--tree-only"], "", False, False),
        ]:
            with self.subTest(args=args):
                p = self.invoke(*args, fault=fault, code=[])
                self.assertEqual(p.returncode, 0, p.stderr)
                req = self.requests[0]
                prompt = req["messages"][0]["content"]
                self.assertIn("no cu.observe method", " ".join(prompt.split()))
                self.assertIn("one field per cell", prompt)
                self.assertIn("a-z, 0-9, enter, tab, space, escape, backspace, delete", prompt)
                self.assertIn("left, right, up, down, home, end, pageup, pagedown", prompt)
                self.assertIn(", ".join(f"f{i}" for i in range(1, 13)), prompt)
                self.assertIn("4096 UTF-8 bytes", prompt)
                self.assertIn("0-10000 ms", prompt)
                self.assertEqual("cu.wheel(" in prompt, mouse)
                self.assertEqual("cu.drag(x, y, modifiers=[])" in prompt, mouse)
                self.assertNotIn("cu.scroll(", prompt)
                self.assertNotIn("DRAG_MODIFIERS", prompt)
                if mouse and sys.platform == "win32":
                    self.assertIn("names from ctrl, shift,", prompt)
                    self.assertNotIn("ctrl, shift, alt, win", prompt)
                self.assertIn("including failed cells", prompt)
                self.assertIn("automatically", req["tools"][0]["function"]["description"])
                if sys.platform == "win32":
                    self.assertIn("Never attempt keyboard shortcuts", prompt)
                    self.assertIn("Ctrl+N", prompt)
                    self.assertIn("one unmodified key", req["tools"][0]["function"]["parameters"]["properties"]["code"]["description"])
                    self.assertEqual("visible menu or toolbar" in prompt, mouse)
                else:
                    self.assertNotIn("Ctrl+N", prompt)
                self.assertEqual("await cu.open(" in prompt, screen)
                self.assertEqual("await cu.move(" in prompt, mouse)
                self.assertEqual("await cu.click()" in prompt, mouse)
                if screen:
                    self.assertIn("first call only await cu.open(name)", prompt)

    def test_transcript_uses_session_events(self):
        p = self.invoke(code='print("x" * 520 + "tail")\nawait cu.move(120, 90); await cu.click()')
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(p.stdout.strip(), "done")
        self.assertNotIn("正在判断下一步", p.stderr)
        self.assertNotIn("data:image", p.stderr)
        self.assertNotIn("fixture thought", str(self.requests[1]))
        expected = ["[reasoning_content]", "fixture thought", "[content]", "old assistant text",
                    "[tool_call] cu · 0", "await cu.move(120, 90); await cu.click()", "[tool_call] cu · 1",
                    "[tool] cu · 0 · success", "xtail", "[tool] cu · 1 · denied",
                    "Skipped:", "[reasoning_content]", "final thought"]
        offset = 0
        for item in expected:
            self.assertIn(item, p.stderr[offset:], p.stderr)
            offset = p.stderr.index(item, offset) + len(item)
        self.assertNotIn("xtail", str(self.requests[1]))

    def test_tree_only_rejects_mouse(self):
        p = self.invoke("--tree-only", stale=True)
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.actions, "")
        text = self.requests[1]["messages"][1]["content"]
        self.assertIsInstance(text, str)
        self.assertIn("[0] Button different", text)
        self.assertIn("截图", text)

    def test_window_closed_does_not_replay_a_stale_frame(self):
        p = self.invoke(closed=True)
        self.assertNotEqual(p.returncode, 0)
        self.assertIn("window was closed", p.stderr)
        self.assertEqual(self.actions, "move\nclick\n")
        self.assertEqual(len(self.requests), 1)

    def test_missing_window_does_not_fall_back(self):
        p = self.invoke("--window", "99")
        self.assertNotEqual(p.returncode, 0)
        self.assertIn("--list-windows", p.stderr)
        self.assertEqual(self.requests, [])

    def test_desktop_routes_click_then_keys_and_switches_by_name(self):
        p = self.invoke(fault="desktop", task="Browser 和 Editor", code=[
            'await cu.move(260, 90); await cu.click(); await cu.type("abc")',
            'await cu.open("Browser")',
            'await cu.key("cmd+l")',
        ])
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.actions, "20:22 move\n20:22 click\n20:22 type\n10:11 key\n", p.stderr)
        for req, app in zip(self.requests, ["Browser", "Editor", "Browser", "Browser"], strict=True):
            image, text = req["messages"][1]["content"]
            self.assertIn('"scope":"screen"', text["text"])
            self.assertIn('"app":"' + app + '"', text["text"])
            self.assertEqual(base64.b64decode(image["image_url"]["url"].split(",")[1]), b"safe-screen")
            self.assertNotIn("Kaku", text["text"])

    def test_app_crop_routes_sibling_and_refuses_other_apps(self):
        p = self.invoke("--app", "Editor", fault="desktop", code=[
            'await cu.move(250, 90); await cu.click(); await cu.key("a")', 'await cu.open("Browser")'])
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.actions, "20:23 move\n20:23 click\n20:23 key\n", p.stderr)
        self.assertIn("禁止切换应用", p.stderr)
        for req in self.requests:
            image, text = req["messages"][1]["content"]
            self.assertIn('"scope":"app"', text["text"])
            self.assertIn("Editor22", text["text"])
            self.assertIn("Editor23", text["text"])
            self.assertEqual(base64.b64decode(image["image_url"]["url"].split(",")[1]),
                             b"private:Editor22|Editor23")

    def test_modal_is_selected_only_within_app_scope(self):
        p = self.invoke("--app", "Editor", fault="desktop_modal", code="await cu.move(250, 90); await cu.click()")
        self.assertEqual(self.actions, "20:23 move\n20:23 click\n", p.stderr)
        text = self.requests[0]["messages"][1]["content"][1]["text"]
        self.assertIn('"window_id":"20:23"', text)
        self.assertNotIn("Button Editor22", text)
        p = self.invoke("--tree-only", fault="pinned_modal")
        self.assertNotEqual(p.returncode, 0)
        self.assertIn("模态对话框", p.stderr)
        self.assertEqual(self.requests, [])

    def test_new_focused_composer_becomes_target_after_observation(self):
        for fault in ("desktop_compose", "desktop_compose_ax"):
            with self.subTest(fault=fault):
                p = self.invoke("--app", "Editor", fault=fault,
                                code=["await cu.move(120, 90); await cu.click()", 'await cu.type("draft")'])
                self.assertEqual(p.returncode, 0, p.stderr)
                self.assertEqual(self.actions, "20:22 move\n20:22 click\n20:24 type\n", p.stderr)
                self.assertIn('"window_id":"20:24"', self.requests[1]["messages"][1]["content"][1]["text"])

    def test_new_ax_window_needs_a_focused_unprotected_editor(self):
        for fault in ("desktop_compose_unfocused", "desktop_compose_protected"):
            with self.subTest(fault=fault):
                p = self.invoke("--app", "Editor", fault=fault)
                self.assertEqual(p.returncode, 0, p.stderr)
                self.assertIn('"window_id":"20:22"', self.requests[1]["messages"][1]["content"][1]["text"])

    def test_mac_binding_without_windows_package_resolution(self):
        p = self.invoke("--app", "Editor", fault="desktop_legacy_mac",
                        code='await cu.move(120, 90); await cu.click(); await cu.type("draft")')
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.actions, "20:22 move\n20:22 click\n20:22 type\n", p.stderr)

    def test_tree_only_uses_keyboard_without_index_actions(self):
        p = self.invoke("--tree-only", fault="desktop", code=[
            'await cu.open("Editor")', 'await cu.key("tab")'])
        self.assertEqual(self.actions, "20:22 key\n", p.stderr)
        self.assertTrue(all(isinstance(r["messages"][1]["content"], str) for r in self.requests))

    def test_large_window_leaves_room_for_sibling_and_keeps_focus(self):
        p = self.invoke("--app", "Editor", "--tree-only", fault="desktop_full", code="pass")
        self.assertEqual(p.returncode, 0, p.stderr)
        state = json.loads(self.requests[0]["messages"][1]["content"].split("Current observation: ")[1])
        self.assertTrue(state["truncated"])
        self.assertIn("Action149 focused", state["tree"])
        self.assertIn("[149] Button Editor23", state["tree"])
        self.assertEqual(self.actions, "")

    def test_sibling_overlay_retains_owner_and_dialog_text(self):
        p = self.invoke("--app", "Editor", fault="desktop_dialog", code="await cu.click(element=0)")
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.actions, "20:23 click\n")
        text = self.requests[0]["messages"][1]["content"][1]["text"]
        state = json.loads(text.split("Current observation: ")[1])
        self.assertIn("[0] Button Save (in open dialog)", state["tree"])
        self.assertIn("Replace existing file?", state["tree"])
        self.assertIn(0, next(w for w in state["windows"] if w["title"] == "Editor23")["indices"])

    def test_unknown_secure_focus_holds_frame(self):
        p = self.invoke(fault="privacy_unknown", code="pass")
        self.assertNotEqual(p.returncode, 0)
        self.assertIn("incomplete_privacy_scan", p.stderr)
        self.assertEqual(self.requests, [])
        self.assertEqual(self.actions, "")

    def test_open_localized_mail_by_name(self):
        p = self.invoke("--tree-only", fault="desktop_mail", code='await cu.open("Mail")')
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertIn("open: 邮件", p.stderr)

    def test_snapshot_id_belongs_to_published_table_not_the_sampling_loop(self):
        p = self.invoke("-m", "deepseek-flash", fault="uia_field", code=[
            'token = _dive.presented.snapshot[0].id\nawait cu.wait(350)\nawait cu.type("draft", element=token)',
            'await cu.click(element=token)'])
        self.assertEqual(self.actions, "click\ntype draft\n", p.stderr)
        self.assertIn("stale_element", p.stderr)
        self.assertNotIn("opaque-", str(self.requests))

    def test_targeted_type_checks_exact_editor_and_rejects_bad_refs(self):
        p = self.invoke(fault="uia_missed", code=[
            'await cu.type("draft", element=0)', 'await cu.click(element=-1)'])
        self.assertEqual(self.actions, "click\n", p.stderr)
        self.assertIn("input_target_changed", p.stderr)
        self.assertIn("unknown_element", p.stderr)

    def test_snapshot_indices_bind_to_the_right_sibling_window(self):
        p = self.invoke("--app", "Editor", fault="desktop", code="await cu.click(element=1)")
        self.assertEqual(self.actions, "20:23 click\n", p.stderr)

    def test_late_redraw_after_click_must_reach_the_next_observation(self):
        p = self.invoke(code="""
original_capture = _dive.capture
def delayed(verify=False):
    frame = original_capture(verify)
    if verify and frame.started - clicked_at < .72:
        return _dive.presented._replace(started=frame.started)
    return frame
_dive.capture = delayed
await cu.click(element=0)
clicked_at = _now()""")
        self.assertEqual(self.actions, "click\n", p.stderr)
        self.assertIn("Button after", str(self.requests[1]))

    def test_first_request_waits_for_the_control_tree(self):
        p = self.invoke(fault="loading", code="await cu.move(120, 90); await cu.click()")
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertIn("[0] Button before", self.requests[0]["messages"][1]["content"][1]["text"])
        self.assertEqual(self.actions, "move\nclick\n")

    def test_uia_pointer_click_requires_screenshot_and_exact_editor_focus(self):
        for fault, args, expected in [
            ("uia_field", [], "move\nclick\ntype draft\n"),
            ("uia_field", ["--tree-only"], ""),
            ("uia_missed", [], "move\nclick\n"),
        ]:
            with self.subTest(fault=fault, args=args):
                p = self.invoke(*args, fault=fault, code='await cu.move(65, 21); await cu.click(); await cu.type("draft")')
                self.assertEqual(p.returncode, 0, p.stderr)
                self.assertEqual(self.actions, expected, p.stderr)
                self.assertIn("[0] TextField field", str(self.requests[0]))
                self.assertNotIn("Button Close", str(self.requests[0]))

    def test_screenshot_click_can_verify_native_focus_without_a_field_in_the_tree(self):
        for fault in ("pixel_editor", "pixel_missed"):
            with self.subTest(fault=fault):
                p = self.invoke(fault=fault, code='await cu.move(140, 190); await cu.click(); await cu.type("draft")')
                self.assertEqual(p.returncode, 0, p.stderr)
                self.assertEqual(self.actions, "move\nclick\ntype draft\n" if fault == "pixel_editor" else "move\nclick\n")

    def test_desktop_body_click_cannot_redirect_text_to_subject_next_cell(self):
        p = self.invoke(fault="desktop_wrong_focus", code=[
            'await cu.move(80, 130); await cu.click(); await cu.type("body")',
            'await cu.move(70, 150); await cu.click()',
            'await cu.type("body")',
            'await cu.key("backspace")'])
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.actions, "10:11 move\n10:11 click\n" * 2, p.stderr)
        self.assertGreaterEqual(p.stderr.count("点击位置与实际输入焦点不符"), 3)

    def test_click_focus_survives_observation_and_rejected_input(self):
        for fault in ("pixel_missed", "word_missed", "word_body"):
            with self.subTest(fault=fault):
                p = self.invoke(fault=fault, code=[
                    "await cu.move(140, 190); await cu.click()", 'await cu.type("draft")',
                    'await cu.key("backspace")' if fault != "word_body" else "pass"])
                self.assertEqual(p.returncode, 0, p.stderr)
                expected = "move\nclick\n" + ("type draft\n" if fault == "word_body" else "")
                self.assertEqual(self.actions, expected, p.stderr)
                if fault == "pixel_missed":
                    self.assertIn("点击位置与实际输入焦点不符", p.stderr)

    def test_deactivated_native_editor_is_revalidated_by_the_same_session(self):
        p = self.invoke(fault="editor_deactivated", code=[
            "await cu.move(140, 190); await cu.click()", 'await cu.type("draft")'])
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.actions, "move\nclick\ntype draft\n", p.stderr)

    def test_word_document_focus_belongs_to_the_native_editor(self):
        for fault in ("word_body", "word_missed"):
            with self.subTest(fault=fault):
                p = self.invoke(fault=fault, code='await cu.move(140, 190); await cu.click(); await cu.type("draft")')
                self.assertEqual(p.returncode, 0, p.stderr)
                self.assertIn("[1] TextArea message body", str(self.requests[0]))
                self.assertIn("[0] TextField subject", str(self.requests[0]))
                self.assertEqual(self.actions, "move\nclick\ntype draft\n" if fault == "word_body" else "move\nclick\n")

    def test_click_web_editor_then_type_requires_the_clicked_focus(self):
        for fault in ("compose", "other_editor", "missed_click", "uia_document"):
            with self.subTest(fault=fault):
                p = self.invoke(fault=fault, code='await cu.move(140, 190); await cu.click(); await cu.type("draft")')
                self.assertEqual(p.returncode, 0, p.stderr)
                expected = "move\nclick\ntype draft\n" if fault == "compose" else "move\nclick\n"
                self.assertEqual(self.actions, expected, p.stderr)

    def test_app_move_and_click_ignore_covering_app(self):
        p = self.invoke("--app", "Editor", fault="desktop_cover",
                        code="await cu.move(100, 150); await cu.click()")
        self.assertEqual(self.actions, "20:22 move\n20:22 click\n", p.stderr)

    def test_stale_desktop_click_does_not_land_in_new_app(self):
        p = self.invoke(fault="desktop_swap", stale=True, code="await cu.move(20, 90); await cu.click()")
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.actions, "", p.stderr)
        self.assertIn("目标窗口已变化", p.stderr)

    def test_idle_screen_never_reuses_unmasked_pixels_after_secure_field_disappears(self):
        p = self.invoke(fault="desktop_unmask", stale=True, code="pass")
        self.assertEqual(p.returncode, 0, p.stderr)
        images = [r["messages"][1]["content"][0]["image_url"]["url"] for r in self.requests]
        self.assertEqual([base64.b64decode(s.split(",")[1]) for s in images],
                         [b"redacted", b"current"])

    def test_pointer_does_not_wait_for_desktop_tree_scan(self):
        p = self.invoke("--timings", fault="desktop", code="""
import threading
started, release = threading.Event(), threading.Event()
original = _native.tree
calls = []
def delayed(key):
    if threading.current_thread().name.startswith("asyncio"):
        started.set()
        assert release.wait(3), "sampler blocked pointer delivery"
    else:
        calls.append(key)
    return original(key)
_native.tree = delayed
try:
    assert started.wait(2)
    await cu.move(50, 90)
    assert calls == []
    await cu.click()
    assert calls == []
finally:
    release.set()
    _native.tree = original
""")
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.actions, "10:11 move\n10:11 click\n", p.stderr)
        self.assertNotIn("AssertionError", p.stderr)
        self.assertRegex(p.stderr, r"model=\d+ms")
        self.assertRegex(p.stderr, r"cell=\d+ms observe=\d+ms move=\d+ms click=\d+ms")
        self.assertNotIn("_timings", str(self.requests))

    def test_windows_redaction_uses_only_geometry_outside_target(self):
        p = self.invoke(fault="desktop_privacy", code="await cu.move(250, 90); await cu.click()")
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.actions, "20:22 move\n20:22 click\n", p.stderr)

    def test_unreadable_window_is_masked_and_cannot_be_clicked(self):
        p = self.invoke(fault="desktop_privacy_error", code="await cu.move(250, 90); await cu.click()")
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.actions, "", p.stderr)
        self.assertIn("没有可操作的目标窗口", p.stderr)

    def test_background_typing_does_not_recapture_other_windows(self):
        p = self.invoke(fault="desktop_keyboard",
                        code='await cu.move(50, 90); await cu.click(); await cu.type("draft")')
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.actions, "10:11 move\n10:11 click\n10:11 type\n", p.stderr)

    def test_keyboard_still_rejects_a_new_modal(self):
        p = self.invoke(fault="desktop_keyboard_modal",
                        code='await cu.move(260, 90); await cu.click(); await cu.type("draft")')
        self.assertEqual(self.actions, "20:22 move\n20:22 click\n", p.stderr)
        self.assertIn("输入目标窗口已变化", p.stderr)

    def test_unrelated_title_churn_does_not_block_input(self):
        p = self.invoke(fault="desktop_churn", code='await cu.move(50, 90); await cu.click(); await cu.key("a")')
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.actions, "10:11 move\n10:11 click\n10:11 key\n", p.stderr)

    def test_open_invalidates_move(self):
        p = self.invoke(fault="desktop", code=["await cu.move(240, 10)", 'await cu.open("Browser")', "await cu.click()"])
        self.assertEqual(self.actions, "20:22 move\n", p.stderr)
        self.assertIn("请先执行", p.stderr)

    def test_pinned_window_refuses_open(self):
        p = self.invoke("--window", "42", code='await cu.open("Editor")')
        self.assertEqual(self.actions, "", p.stderr)
        self.assertIn("禁止切换应用", p.stderr)

    def test_launch_and_wait_for_correct_window(self):
        p = self.invoke(fault="desktop", code=['await cu.open("Blender")', 'await cu.key("a")'])
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.actions, "40:44 key\n", p.stderr)
        self.assertIn("Blender", self.requests[1]["messages"][1]["content"][1]["text"])

    def test_windows_launcher_handoff(self):
        p = self.invoke(fault="desktop_launcher", code=['await cu.open("Blender")', 'await cu.key("a")'])
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.actions, "40:44 key\n", p.stderr)
        self.assertIn('"window_id":"40:44"', self.requests[1]["messages"][1]["content"][1]["text"])

    def test_desktop_blocks_terminal_and_rejects_scope_widening(self):
        for code in ['await cu.open("Kaku")', 'await cu.open("pwsh.exe")',
                     'await cu.open("cmd")', 'await cu.move(650, 40); await cu.click()']:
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
        text = self.requests[1]["messages"][1]["content"][1]["text"]
        self.assertIn('"completed_calls":5', text)
        self.assertIn("[0] Button different", text)
        self.assertIn("Success: c", str(self.requests[2]))

    def test_action_error_stops_remaining_calls_and_refreshes(self):
        p = self.invoke(code='await cu.key("a"); await cu.key("fail"); await cu.key("b")')
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.actions, "key a\n")
        text = self.requests[1]["messages"][1]["content"][1]["text"]
        self.assertIn("key refused", text)
        self.assertIn('"completed_calls":1', text)
        self.assertIn("[0] Button different", text)

    def test_blender_dirty_marker_does_not_invalidate_pointer(self):
        p = self.invoke(fault="dirty_blender", code='await cu.key("a"); await cu.move(120, 90); await cu.click()')
        self.assertEqual(self.actions, "key a\nmove\nclick\n", p.stderr)

    def test_title_change_during_cell_is_not_a_new_window(self):
        p = self.invoke(fault="retitled", code='await cu.key("a"); await cu.move(120, 90); await cu.click(); await cu.key("b")')
        self.assertEqual(self.actions, "key a\nmove\nclick\nkey b\n", p.stderr)

    def test_cell_ignores_transient_sampler_error_and_skips_keyboard_tree(self):
        p = self.invoke(fault="fast_focus", code="""
original = _native.tree
def unexpected(*args):
    raise AssertionError("keyboard action scanned the tree")
_native.tree = unexpected
try:
    _dive.error = 'uia_timeout'
    await cu.move(120, 90)
    await cu.key("a")
    await cu.type("draft")
finally:
    _native.tree = original
""")
        self.assertEqual(self.actions, "move\nkey a\ntype draft\n", p.stderr)
        self.assertEqual(p.returncode, 0, p.stderr)

    def test_double_click_then_rename_survives_title_and_tree_id_change(self):
        p = self.invoke(fault="fast_focus", code=[
            "await cu.move(120, 90); await cu.double_click()",
            "await cu.type('MyCube'); await cu.key('return')",
        ])
        self.assertEqual(self.actions, "move\nclick\ntype MyCube\nkey enter\n", p.stderr)

    def test_fast_focus_still_rejects_changed_and_protected_controls(self):
        for fault, reason in (("fast_focus_changed", "输入焦点已变化"), ("fast_focus_password", "protected_node")):
            p = self.invoke(fault=fault, code='await cu.type("draft")')
            self.assertEqual(self.actions, "", p.stderr)
            self.assertIn(reason, p.stderr)

    def test_stale_mid_cell_click_is_rejected(self):
        p = self.invoke(fault="moved", code='await cu.key("a"); await cu.move(120, 90); await cu.click()')
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertIn("目标窗口已变化", p.stderr)
        self.assertEqual(self.actions, "key a\n")

    def test_coordinates_notes_and_wait(self):
        p = self.invoke(code=[
            'cu.note("object selected"); await cu.wait(10); await cu.note("ready"); await cu.move(120, 90)',
            'await cu.drag(130, 40, modifiers=["shift"])',
            'await cu.wheel("down", 4)',
            'await cu.move(120, 90); await cu.click()',
        ])
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.actions, "move\ndrag\nscroll\nmove\nclick\n")
        self.assertIn("wheel: posted via", p.stderr)
        self.assertNotIn("scroll: posted via", p.stderr)
        for request in self.requests[1:]:
            text = request["messages"][1]["content"][1]["text"]
            frame = json.loads(text.split("Current observation: ")[1])
            self.assertEqual(frame["notes"], ["object selected", "ready"])
            self.assertEqual(frame["completed_calls"], 2 if request is self.requests[-1] else 1)

    def test_invalid_drag_and_tree_only_coordinates(self):
        p = self.invoke(code='await cu.move(0, 0); await cu.drag(800, 2)')
        self.assertIn("坐标不在截图范围内", p.stderr)
        self.assertEqual(self.actions, "move\n")
        p = self.invoke("--tree-only", code='await cu.move(10, 20); await cu.wheel("down", 4)')
        self.assertIn("纯控件树模式", p.stderr)
        self.assertEqual(self.actions, "")

    def test_suspension_recovers_without_replaying_input(self):
        for fault in ("paused", "suspended"):
            with self.subTest(fault=fault):
                p = self.invoke(fault=fault)
                self.assertEqual(p.returncode, 0, p.stderr)
                self.assertEqual(self.actions, "move\nclick\n")
                self.assertEqual(self.detached, fault == "suspended")
                self.assertIn("Button after", str(self.requests[-1]))

    def test_unrecoverable_capture_is_not_a_model_protocol_error(self):
        for fault, reason in (("broken", "stream_suspended"), ("resized", "stale_frame"),
                              ("stopped", "stream_stopped")):
            with self.subTest(fault=fault):
                p = self.invoke(fault=fault)
                self.assertNotEqual(p.returncode, 0)
                self.assertEqual(len(self.requests), 1)
                self.assertEqual(self.actions, "move\nclick\n")
                self.assertIn(reason, p.stderr)
                self.assertNotIn("协议错误", p.stderr)
                self.assertEqual(self.detached, fault != "stopped")

    def test_stalled_stream_checks_independent_screenshot(self):
        p = self.invoke(fault="stalled")
        self.assertEqual(p.returncode, 0, p.stderr)
        image = self.requests[1]["messages"][-1]["content"][0]["image_url"]["url"]
        self.assertEqual(base64.b64decode(image.split(",")[1]), b"fresh")

    def test_click_requires_fresh_move(self):
        p = self.invoke(code="""assert not hasattr(cu, 'click_at')
try:
    await cu.click(0)
except TypeError:
    pass
else:
    raise AssertionError("index accepted")
await cu.move(23, 42)
await cu.click()
await cu.click()""")
        self.assertEqual(self.actions, "move\nclick\n", p.stderr)
        self.assertIn("每次移动只能点击一次", p.stderr)

    def test_mouse_buttons_wheel_and_drag_use_the_moved_position(self):
        p = self.invoke(fault="mouse", code="""
assert not hasattr(cu, "scroll") and not hasattr(cu, "drag_to")
try:
    await cu.drag(1, 2, 3, 4)
except TypeError:
    pass
else:
    raise AssertionError("explicit drag origin accepted")
for button in (cu.click, cu.double_click, cu.right_click, cu.middle_click):
    await cu.move(23, 42)
    await button()
await cu.wheel("down", 4)
await cu.move(23, 42)
await cu.drag(60, 80, modifiers=["shift"])
await cu.wheel("down", 4)
""")
        self.assertEqual(self.actions, "move\nclick left 1\nmove\nclick left 2\n"
                         "move\nclick right 1\nmove\nclick middle 1\nscroll\nmove\ndrag\nscroll\n", p.stderr)

    def test_no_index_actions(self):
        p = self.invoke(code="assert not hasattr(cu, 'press') and not hasattr(cu, 'focus')")
        self.assertIn("· success", p.stderr)
        self.assertNotIn("cu.press(", self.requests[0]["messages"][0]["content"])
        self.assertNotIn("cu.focus(", self.requests[0]["messages"][0]["content"])

    def test_focus_switch_after_move_blocks_typing(self):
        p = self.invoke(fault="focus_change", code='await cu.move(600, 100); await cu.type("test")')
        self.assertEqual(self.actions, "move\n", p.stderr)
        self.assertIn("输入焦点已变化", p.stderr)

    def test_clock_does_not_invalidate_unrelated_control(self):
        p = self.invoke(fault="noise", stale=True, code="await cu.move(50, 20)")
        self.assertEqual(self.actions, "move\n", p.stderr)

    def test_idle_stream_does_not_block_click(self):
        p = self.invoke(fault="idle_change", stale=True, code="await cu.move(120, 90); await cu.click()")
        self.assertEqual(self.actions, "move\nclick\n", p.stderr)

    def test_momentary_mismatch_is_rechecked(self):
        p = self.invoke(fault="mixed_once", stale=True, code="pass")
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertNotIn("earlier", str(self.requests))
        self.assertEqual(self.actions, "")

    def test_inconsistent_screenshot_and_tree_cannot_be_sent(self):
        p = self.invoke(fault="mixed", stale=True, code="pass")
        self.assertNotEqual(p.returncode, 0)
        self.assertEqual(self.actions, "")
        self.assertEqual(len(self.requests), 1)
        self.assertIn("frame_window_mismatch", p.stderr)

    def test_enter_waits_for_slow_observer_without_replaying_input(self):
        p = self.invoke("--timings", fault="desktop_slow_enter",
                        code='await cu.key("enter"); await cu.wait(500)')
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.actions, "10:11 key\n", p.stderr)
        self.assertEqual(len(self.requests), 2)
        self.assertNotIn("Traceback", p.stderr)

    def test_desktop_mismatch_waits_while_a_new_window_settles(self):
        p = self.invoke("--app", "Editor", "--timings", fault="desktop_settle")
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.actions, "20:22 move\n20:22 click\n", p.stderr)
        self.assertIn("mismatch=tree", p.stderr)
        self.assertEqual(len(self.requests), 2)

    def test_desktop_mismatch_that_never_settles_reports_the_reason(self):
        p = self.invoke("--app", "Editor", fault="desktop_unstable")
        self.assertNotEqual(p.returncode, 0)
        self.assertEqual(self.actions, "20:22 move\n20:22 click\n", p.stderr)
        self.assertEqual(len(self.requests), 1)
        self.assertIn("frame_window_mismatch:tree", p.stderr)
        self.assertIn("次采样不一致", p.stderr)

    def test_pointer_skips_recapture_when_pixels_change(self):
        p = self.invoke(fault="inside", stale=True, code="""
original = _dive.capture
def fail_on_verify(verify=False):
    assert not verify, "unexpected pointer capture"
    return original()
_dive.capture = fail_on_verify
try:
    await cu.move(120, 90)
    await cu.click()
finally:
    _dive.capture = original
""")
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.actions, "move\nclick\n", p.stderr)
        self.assertFalse(any("-diff-" in k for k in self.saved))

    def test_model_and_thinking_overrides(self):
        p = self.invoke("-c", "custom.toml", "-t", "high", code=[])
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.requests[0]["model"], "from-config")
        self.assertEqual(self.requests[0]["reasoning_effort"], "high")

        p = self.invoke("--config", "custom.toml", "-m", "override", "--thinking", "off",
                        "--max-steps", "1", code=[])
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.requests[0]["model"], "override")
        self.assertEqual(self.requests[0]["thinking"], {"type": "disabled"})
        self.assertNotIn("reasoning_effort", self.requests[0])

    def test_flash_coordinates_and_request_budget(self):
        p = self.invoke("-m", "deepseek-flash", "--max-steps", "5", fault="mouse", code=[
            "await cu.move(29, 70); await cu.click()",
            "await cu.move(29, 70); await cu.drag(75, 134, modifiers=['shift']); await cu.wheel('down', 4)",
        ])
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.actions, "move\nclick left 1\nmove\ndrag\nscroll\n")
        for step, req in enumerate(self.requests, 1):
            self.assertEqual(req["thinking"], {"type": "disabled"})
            self.assertEqual(req["max_tokens"], 600)
            self.assertAlmostEqual(req["temperature"], 0.2)
            self.assertIn("0–1000 grid", req["messages"][0]["content"])
            image, text = req["messages"][1]["content"]
            self.assertEqual(image["type"], "image_url")
            self.assertIn(f"Step {step} of 5", text["text"])
            self.assertIn("Button before 0,0,1000,1000", text["text"])
            if step == 2:
                self.assertIn('"cursor":[29,70]', text["text"])
                self.assertIn("Posted (effect unverified)", text["text"])
            if step >= 3:
                self.assertIn('"cursor":[75,134]', text["text"])

    def test_slow_first_scan_cannot_hide_a_redraw(self):
        p = self.invoke(code="""
original_capture = _dive.capture
calls = 0
def queued_frame(verify=False):
    import time
    global calls
    frame = original_capture(verify)
    if verify:
        calls += 1
        if calls == 1:
            time.sleep(.36)
            return _dive.presented._replace(started=frame.started)
    return frame
_dive.capture = queued_frame
await cu.move(120, 90)
await cu.click()""")
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertIn("Button after", str(self.requests[1]))
        self.assertIn("View changed", str(self.requests[1]))

    def test_flash_tree_scales_each_axis(self):
        p = self.invoke("-m", "deepseek-flash", fault="uia_field",
                        code="await cu.move(82, 35); await cu.click()")
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.actions, "move\nclick\n")
        self.assertIn("field 31,16,101,38", str(self.requests[0]))

    def test_flash_pixel_mixup_suggests_grid_without_clicking(self):
        p = self.invoke("-m", "deepseek-flash", fault="wide", code=[
            "await cu.move(1065,490); await cu.click()",
            "await cu.move(832,489); await cu.click()",
            "await cu.move(500,500); await cu.drag(1065,490)",
        ])
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.actions, "move\nclick\nmove\n", p.stderr)
        for req in self.requests:
            text = req["messages"][1]["content"][1]["text"]
            self.assertIn("0–1000 for BOTH x and y", text)
            self.assertNotIn("screenshot_width", text)
            self.assertNotIn("screenshot_height", text)
        self.assertIn("(832, 489)", str(self.requests[1]))
        self.assertIn('"cursor":[832,489]', str(self.requests[2]))
        self.assertEqual(p.stderr.count("对应网格坐标约为 (832, 489)"), 2)
        trace = next(v for k, v in self.saved.items() if k.endswith("/trace.jsonl"))
        initial = json.loads(trace.splitlines()[1])["observation"]
        self.assertEqual((initial["screenshot_width"], initial["screenshot_height"]), (1280, 1004))

    def test_flash_thinking_override_and_bounds(self):
        p = self.invoke("-m", "deepseek/deepseek-flash", "-t", "high",
                        code="await cu.move(1000, 1000); await cu.move(1001, 0)")
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.actions, "move\n")
        self.assertIn("0–1000", p.stderr)
        self.assertNotIn("对应网格坐标", p.stderr)
        req = self.requests[0]
        self.assertEqual(req["reasoning_effort"], "high")
        self.assertNotIn("temperature", req)
        self.assertNotEqual(req.get("max_tokens"), 600)

    def test_unchanged_pointer_attempts_stop_without_replaying(self):
        click = "await cu.move(23, 42); await cu.click()"
        p = self.invoke(fault="mouse", code=[click, "pass"] + [click] * 4)
        self.assertNotEqual(p.returncode, 0)
        self.assertIn("重复操作被拦截", p.stderr)
        self.assertEqual(self.actions, "move\nclick left 1\n" * 2 + "move\n" * 3)
        self.assertIn("Same pointer actions repeated", str(self.requests[-1]))
        self.assertIn("Repeated action sequence blocked", str(self.requests[-1]))

    def test_different_ineffective_pointer_attempts_still_stop(self):
        p = self.invoke(fault="mouse", code=[
            "await cu.move(23, 42); await cu." + kind + "()"
            for kind in ("click", "double_click", "right_click")])
        self.assertNotEqual(p.returncode, 0)
        self.assertIn("连续 3 轮", p.stderr)

    def test_change_resets_stall_counter(self):
        click = "await cu.move(23, 42); await cu.click()"
        p = self.invoke(fault="mouse", code=[click, click, "await cu.key('a')", click])
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertIn("View changed", str(self.requests[3]))
        self.assertIn("No visible change after 1", str(self.requests[4]))

    @unittest.skipUnless(sys.platform == "win32", "Windows GHOST")
    def test_blender_background_prompt(self):
        p = self.invoke(fault="dirty_blender", code=[])
        self.assertEqual(p.returncode, 0, p.stderr)
        prompt = self.requests[0]["messages"][0]["content"]
        self.assertIn("pointer input only", prompt)
        self.assertNotIn("await cu.key", prompt)
        self.assertNotIn("await cu.type", prompt)
        self.assertIn("await cu.click()", prompt)

    def test_limit(self):
        p = self.invoke("--max-steps", "1")
        self.assertNotEqual(p.returncode, 0)
        self.assertIn("步上限", p.stderr)
        self.assertEqual(len(self.requests), 1)


if __name__ == "__main__":
    unittest.main()
