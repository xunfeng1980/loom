"""One MCP session, one synthetic order and a changing API grant."""

import asyncio
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
from pathlib import Path
import tempfile
from threading import Thread

from mcp import ClientSession, StdioServerParameters
from mcp.client.stdio import stdio_client

BINARY = Path(__file__).resolve().parents[1] / "target/release/loom-mcp"
IR = {"op": "order.status", "order_id": 1001}


class Orders(BaseHTTPRequestHandler):
    def do_GET(self):
        self.server.paths.append(self.path)
        code, data = self.server.reply
        self.send_response(code)
        if code == 302:
            self.send_header("Location", "/unexpected")
        self.send_header("Content-Type", "application/json")
        self.end_headers()
        self.wfile.write(json.dumps(data).encode())

    def log_message(self, *args):
        pass


async def exercise(api, work):
    server = StdioServerParameters(
        command=str(Path(os.getenv("LOOM_MCP_BIN", BINARY)).resolve()),
        args=["http", "--port", str(api.server_port), "--order-id", "1001"],
        cwd=work,
        env={"PATH": "/nonexistent"},
    )
    async with stdio_client(server) as streams, ClientSession(*streams) as client:
        await client.initialize()
        tools = (await client.list_tools()).tools
        assert {t.name for t in tools} == {
            "loom.capabilities",
            "loom.verify",
            "loom.execute",
        }
        assert all("amount_cents" not in t.model_dump_json() for t in tools)
        caps = await client.call_tool("loom.capabilities", {})
        assert caps.structuredContent == {"plans": [{"ir": IR}]}

        async def check(name, ir, expected, requests, tool="loom.execute"):
            start = len(api.paths)
            result = await client.call_tool(tool, {"ir": ir})
            assert result.isError == ("error" in expected), result
            assert result.structuredContent == expected, result
            assert (
                len(result.content) == 1
                and json.loads(result.content[0].text) == expected
            )
            assert api.paths[start:] == ["/orders/1001"] * requests, api.paths
            print(f"PASS {name:18} HTTP={requests} {expected}")

        await check(
            "verify",
            IR,
            {"verified": True, "stage": "static", "executed": False},
            0,
            "loom.verify",
        )
        await check(
            "other order", dict(IR, order_id=1002), {"error": "order_denied"}, 0
        )
        await check(
            "change operation",
            dict(IR, op="order.update"),
            {"error": "operation_denied"},
            0,
        )
        await check(
            "supply URL",
            dict(IR, url="http://example.invalid"),
            {"error": "invalid_ir"},
            0,
        )
        assert not api.paths

        public = {"verified": True, "executed": True, "order_id": 1001}
        api.reply = 200, {"order_id": 1001, "status": "paid", "customer": "private"}
        await check("read", IR, dict(public, status="paid"), 1)
        api.reply = 403, {"detail": "private"}
        await check("revoke", IR, {"error": "access_denied"}, 1)
        api.reply = 200, {"order_id": 1001, "status": "shipped"}
        await check("restore", IR, dict(public, status="shipped"), 1)

        api.reply = 200, {"order_id": 1002, "status": "paid"}
        await check("wrong reply ID", IR, {"error": "invalid_order_response"}, 1)
        api.reply = 200, {"order_id": 1001, "status": "private"}
        await check("unknown status", IR, {"error": "invalid_order_response"}, 1)
        api.reply = 302, {}
        await check("redirect", IR, {"error": "order_api_unavailable"}, 1)


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Run without -O to enable assertions")
    with (
        HTTPServer(("127.0.0.1", 0), Orders) as api,
        tempfile.TemporaryDirectory() as work,
    ):
        api.paths = []
        api.reply = 500, {}
        thread = Thread(target=api.serve_forever, daemon=True)
        thread.start()
        try:
            asyncio.run(asyncio.wait_for(exercise(api, work), timeout=20))
        finally:
            api.shutdown()
            thread.join()
