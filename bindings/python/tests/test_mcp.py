"""Real MCP transports with local, deterministic peers."""

import asyncio
import json
import sys
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import pie
import pytest


def reply(request):
    method = request["method"]
    if "id" not in request:
        return None
    if method == "initialize":
        result = {
            "protocolVersion": "2025-11-25",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "fixture", "version": "1"},
        }
    elif method == "tools/list":
        page = request.get("params", {}).get("cursor")
        result = {"tools": [{
            "name": "echo.text" if page else "fail",
            "description": "Echo the supplied text",
            "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}},
        }]}
        if not page:
            result["nextCursor"] = "2"
    elif method == "tools/call":
        params = request["params"]
        if params["name"] == "fail":
            result = {"isError": True, "content": [{"type": "text", "text": "rejected"}]}
        else:
            assert params["name"] == "echo.text"
            result = {"content": [{"type": "text", "text": params["arguments"]["text"]}]}
    else:
        raise AssertionError(method)
    return {"jsonrpc": "2.0", "id": request["id"], "result": result}


class Handler(BaseHTTPRequestHandler):
    def do_POST(self):
        assert self.headers["Authorization"] == "Bearer fixture-token"
        result = reply(json.loads(self.rfile.read(int(self.headers["Content-Length"]))))
        if not result:
            self.send_response(202)
            self.end_headers()
            return
        body = json.dumps(result).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


@pytest.mark.parametrize("transport", ["stdio", "http"])
def test_external_mcp(transport, tmp_path, monkeypatch):
    monkeypatch.setenv("PIE_HOME", str(tmp_path))
    config = pie.Config()
    server = None
    if transport == "stdio":
        import inspect
        script = tmp_path / "server.py"
        script.write_text("import sys, json\n" + inspect.getsource(reply) + """
for line in sys.stdin:
    result = reply(json.loads(line))
    if result:
        print(json.dumps(result), flush=True)
""")
        source = dict(name="fixture", command=sys.executable, args=[str(script)])
    else:
        monkeypatch.setenv("FIXTURE_TOKEN", "fixture-token")
        server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        source = dict(name="fixture", url=f"http://127.0.0.1:{server.server_port}/mcp",
                      token_env="FIXTURE_TOKEN")

    async def check():
        config.update({"expose": {"tools": [], "mcp": [source]}})
        p = pie.Pie(config)
        assert await p.apply("mcp/fixture/echo_text", text="hello") == "hello"
        with pytest.raises(pie.OpError, match="rejected"):
            await p.apply("mcp/fixture/fail")

    try:
        asyncio.run(check())
    finally:
        if server:
            server.shutdown()
            server.server_close()


def test_python_registry_stdio(tmp_path, monkeypatch):
    monkeypatch.setenv("PIE_HOME", str(tmp_path))
    script = tmp_path / "plugin.py"
    script.write_text("""
import pie
registry = pie.Registry("example")

@registry.op(mcp=True)
async def hello(ctx: pie.Ctx, name: str):
    return {"owner": ctx.owner, "hello": name}

@registry.op(tool=True)
def private():
    return "unavailable"

registry.serve()
""")
    config = pie.Config()
    source = dict(name="example", command=sys.executable, args=[str(script)])
    config.update({"expose": {"mcp": [source]}})

    async def check():
        p = pie.Pie(config)
        assert await p.apply("mcp/example/hello", name="world") == {
            "owner": "example", "hello": "world"
        }
        with pytest.raises(pie.OpError):
            await p.apply("mcp/example/private")

    asyncio.run(check())
