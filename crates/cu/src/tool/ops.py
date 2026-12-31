"""JSON-only worker for cu/* operations. No cell evaluator or IPython namespace."""
import json
import sys


class _Operations(_Controls):
    def __init__(self):
        self.runtime = None
        self.snapshot = None
        self.options = None

    def close(self):
        runtime, self.runtime = self.runtime, None
        self.snapshot = None
        if runtime and runtime.desktop:
            runtime.desktop.privacy_pool.shutdown(wait=False, cancel_futures=True)
            for stream in runtime.desktop.streams.values():
                stream.stream.close()
        elif runtime and runtime.source:
            runtime.source.stream.close()

    async def call(self, op, params):
        query = params.get("query", "").casefold()
        if op == "status":
            info = _native.status()
            try:
                info["displays"] = _native.displays() if info["supported"] else []
            except RuntimeError as exc:
                info.update(displays=[], display_error=str(exc))
            windows = sys.platform == "win32"
            info["actions"] = (["press", "move", "click", "drag", "scroll", "key", "type", "wait"]
                               + ([] if windows else ["focus"])) if info["supported"] else []
            info["shortcuts"] = info["supported"] and not windows
            return info
        if op == "apps":
            names = set(_native.installed()) | set(_native.apps())
            return {"apps": sorted((n for n in names if query in n.casefold() and not _blocked(n)),
                                   key=str.casefold)}
        if op == "windows":
            return {"windows": [v for v in _native.windows()
                                if not _blocked(v["app"], v["id"])
                                and query in (v["app"] + " " + v["title"]).casefold()]}
        if op == "act":
            return await self.batch(**params)
        if op not in ("open", "observe"):
            raise ValueError("unknown_operation")
        self.snapshot = None
        window, app = params.get("window"), params.get("app")
        if window is not None and app is not None:
            raise ValueError("ambiguous_scope")
        if window is not None and not any(w["id"] == window and not _blocked(w["app"], window)
                                          for w in _native.windows()):
            raise ValueError("window_not_found")
        if app is not None:
            app = await _open_app(app, launch=False)
        if op == "open":
            app = await _open_app(params["name"])
        image = params.get("image", True)
        tree = params.get("tree", True)
        limit = params.get("limit", 150)
        if not (image or tree) or not 1 <= limit <= 150:
            raise ValueError("invalid_observation")
        self.options = tree, limit
        scope = (window, app, image)
        if self.runtime and self.scope == scope and not self.runtime.error:
            self.runtime.query = query
            if self.runtime.desktop:
                self.runtime.desktop.query = query
            return self.publish(await self.runtime.present())
        self.close()
        self.scope = scope
        self.runtime = _Runtime(cu, continuous=False)
        self.runtime.query = query
        try:
            return self.publish(await self.runtime.start(window, app, not image, cursor=False))
        except Exception:
            self.close()
            raise

    def publish(self, observation):
        tree, limit = self.options
        frame = self.runtime.presented
        self.snapshot = frame.snapshot.id
        result = {k: v for k, v in observation.items()
                  if k in ("scope", "window_id", "app", "title", "snapshot", "settled", "cursor")}
        if frame.image:
            result.update(width=frame.image["width"], height=frame.image["height"],
                          image=observation["image"])
        if tree:
            result["truncated"] = frame.truncated or len(frame.rows) > limit
            result["elements"] = [
                dict({k: v for k, v in row.items() if k != "id"}, id=item.id, window=item.window["id"])
                for row, item in zip(frame.rows[:limit], frame.snapshot.table())
            ]
        return result

    def _frame(self, w):
        return self.runtime.presented

    async def _send(self, w, action):
        return await self.runtime.act(w, action)

    def prepare(self, action):
        a = {k: v for k, v in action.items() if v is not None}
        frame = self.runtime.presented
        kind = a["action"]
        item = None
        if "element" in a:
            item = frame.snapshot[a["element"]]
            tree, limit = self.options
            if not tree or item not in frame.snapshot.table()[:limit]:
                raise ValueError("unknown_element")
            if item.disabled or item.covered:
                raise ValueError("element_unavailable")
            if kind == "type" and not item.editable:
                raise ValueError("not_editable")
        if kind in ("click", "type"):
            if ("x" in a) != ("y" in a) or (item and "x" in a):
                raise ValueError("ambiguous_target")
            if kind == "click" and not item and "x" not in a:
                raise ValueError("missing_target")
        if "x" in a or "x1" in a:
            _verify_pointer(a, frame)
        if not 1 <= a.get("count", 1) <= 3:
            raise ValueError("invalid_click_count")
        if kind == "drag" and (a["x1"], a["y1"]) == (a["x2"], a["y2"]):
            raise ValueError("empty_drag")
        if kind == "click" and not frame.image:
            raise ValueError("image_required")
        if kind == "wait" and a["ms"] > 10000:
            raise ValueError("invalid_wait")
        if kind == "scroll" and not 1 <= max(abs(a["dx"]), abs(a["dy"])) <= 100:
            raise ValueError("invalid_scroll")
        if kind == "type" and (not a["text"] or "\0" in a["text"] or len(a["text"].encode()) > 4096):
            raise ValueError("invalid_text")
        return a, item

    async def perform(self, a, item):
        runtime = self.runtime
        w = runtime.window
        kind = a["action"]
        if kind == "wait":
            return await self.wait(a["ms"])
        if kind == "key":
            return await self.key(w, a["key"])
        if kind in ("press", "focus"):
            frame = runtime.presented
            window = item.window
            if runtime.desktop:
                layout = runtime.desktop._layout()
                _pointer_window(window, layout["windows"])
                if window["id"] in layout["hidden"] or window["id"] in layout.get("modal", {}):
                    raise ValueError("window_obscured")
                runtime.desktop._post(window, dict(action=kind, node=item.node))
                runtime.desktop.target = _ref(window)
            else:
                _pointer_window(window, _native.windows())
                runtime.control.act(window, dict(action=kind, node=item.node), private=True)
            runtime.pending_click = runtime.moved = None
            runtime.previous = frame.scene.frames[window["id"]] if frame.scene else frame
            runtime.last_action = a
            if kind == "focus":
                # Only continue this batch if the requested field actually gained focus.
                current = _observation(_ref(window), _native.tree(window["id"]), None, _now())
                if item.node not in current.focus or current.protected:
                    raise ValueError("focus_unconfirmed")
                runtime.previous = current
            runtime.completed += 1
            return
        if kind == "type":
            if item and not runtime.presented.image:
                if item.node not in runtime.previous.focus or not w or w.id != item.window["id"]:
                    raise ValueError("focus_required")
                return await runtime.act(w, dict(action="type", text=a["text"], node=item.node))
            return await self.type(w, a["text"], element=a.get("element"), x=a.get("x"), y=a.get("y"))
        if kind == "click" and item:
            self._element(w, a.pop("element"))
            x, y = item.center()
            a.update(x=x, y=y, node=item.node)
        elif kind in ("click", "scroll"):
            await self.move(w, a.pop("x"), a.pop("y"))
        elif kind == "drag":
            await self.move(w, a.pop("x1"), a.pop("y1"))
        return await runtime.act(w, a)

    async def batch(self, snapshot, actions, observe):
        if not self.snapshot or snapshot != self.snapshot:
            raise ValueError("stale_snapshot")
        if not 1 <= len(actions) <= 64:
            raise ValueError("invalid_batch_size")
        prepared = []
        for index, action in enumerate(actions):
            try:
                prepared.append(self.prepare(action))
            except (ValueError, KeyError, IndexError) as exc:
                return dict(completed=0, failed_index=index, error=str(exc))
        # A consumed snapshot cannot replay already delivered clicks or text.
        self.snapshot = None
        result = {"completed": 0}
        for index, (action, item) in enumerate(prepared):
            try:
                await self.perform(action, item)
            except Exception as exc:
                result.update(failed_index=index, error=str(exc))
                break
            result["completed"] += 1
        if observe:
            try:
                result.update(self.publish(await self.runtime.present()))
            except Exception as exc:
                result.setdefault("error", "observation_failed")
                result["observation_error"] = str(exc)
        return result


async def _serve():
    worker = _Operations()
    out, sys.stdout = sys.stdout, sys.stderr
    print('{"ready":true}', file=out, flush=True)
    try:
        while line := sys.stdin.buffer.readline():
            request = json.loads(line)
            try:
                result = await worker.call(request["op"], request["params"])
            except Exception as exc:
                result = {"error": str(exc)}
            png = result.pop("image", "").removeprefix("data:image/png;base64,")
            print(json.dumps(dict(id=request["id"], result=result, png=png or None)), file=out, flush=True)
    finally:
        worker.close()


_aio.run(_serve())
