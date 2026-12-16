"""Live manifest registration across two loopback services and one MCP session."""

import asyncio
from contextlib import contextmanager
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
from pathlib import Path
import secrets
import socket
import tempfile
from threading import Event, Thread

from mcp import ClientSession, StdioServerParameters
from mcp.client.stdio import stdio_client

ROOT = Path(__file__).resolve().parents[1]
BINARY = Path(os.getenv("LOOM_MCP_BIN", ROOT / "target/release/loom-mcp")).resolve()
EXAMPLES = ROOT / "assets/mcp-registry"
ORDER = json.loads((EXAMPLES / "order.json").read_text())
STOCK = json.loads((EXAMPLES / "inventory.json").read_text())
ORDER_IR = {"op": "order.status", "order_id": 1001}
STOCK_IR = {"op": "inventory.lookup", "sku": "SKU-001"}
PAID = {"order_id": 1001, "status": "paid"}
AVAILABLE = {"sku": "SKU-001", "available": 17}
DENIED = {"error": "operation_denied"}


class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        api = self.server
        api.paths.append((self.path, self.headers.get("Authorization")))
        api.started.set()
        api.release.wait(4)
        self.send_response(api.code)
        self.send_header("Content-Type", "application/json")
        self.end_headers()
        self.wfile.write(json.dumps(api.reply).encode())

    def log_message(self, *args):
        pass


@contextmanager
def service(reply):
    with HTTPServer(("127.0.0.1", 0), Handler) as api:
        api.paths = []
        api.code, api.reply = 200, dict(reply, private="never relay")
        api.started, api.release = Event(), Event()
        api.release.set()
        thread = Thread(target=api.serve_forever, daemon=True)
        thread.start()
        try:
            yield api
        finally:
            api.release.set()
            api.shutdown()
            thread.join()


async def exercise(work, orders, stock):
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    order_token, stock_token = secrets.token_hex(32), secrets.token_hex(32)
    grants = [
        dict(
            service="order",
            port=orders.server_port,
            token=order_token,
            collection="orders",
            key="order_id",
            value=1001,
            fields={"status": {"enum": ["paid", "shipped"]}},
        ),
        dict(
            service="inventory",
            port=stock.server_port,
            token=stock_token,
            collection="inventory",
            key="sku",
            value="SKU-001",
            fields={"available": "uint", "reserved": "uint"},
        ),
    ]
    path = Path(work, "grants.json")
    path.touch(mode=0o600)
    path.write_text(json.dumps(grants))
    server = StdioServerParameters(
        command=str(BINARY),
        cwd=work,
        env={"PATH": "/nonexistent"},
        args=["registry", "--admin-port", str(port), "--grants", str(path)],
    )
    passed = 0

    def record(label):
        nonlocal passed
        passed += 1
        print(f"PASS {label}")

    def manage(token, payload, expected):
        conn = HTTPConnection("127.0.0.1", port, timeout=3)
        headers = {"Content-Type": "application/json"}
        if token:
            headers["Authorization"] = "Bearer " + token
        try:
            if isinstance(payload, str):
                conn.request("DELETE", "/operations/" + payload, headers=headers)
                name = "remove " + payload
            else:
                conn.request("POST", "/operations", json.dumps(payload), headers)
                name = "register " + payload["name"][:32]
            response = conn.getresponse()
            assert response.status == expected, (name, expected, response.status)
            assert response.read() == b""
            record(f"{name:30} HTTP {expected}")
        finally:
            conn.close()

    async with stdio_client(server) as streams, ClientSession(*streams) as client:
        await client.initialize()
        tools = [t.name for t in (await client.list_tools()).tools]
        assert sorted(tools) == ["loom.capabilities", "loom.execute", "loom.verify"]

        async def check(label, ir, expected, request=None, tool="loom.execute"):
            before = len(orders.paths), len(stock.paths)
            result = await client.call_tool(tool, {"ir": ir} if ir else {})
            assert result.isError == ("error" in expected), result
            assert result.structuredContent == expected, result
            assert (
                len(result.content) == 1
                and json.loads(result.content[0].text) == expected
            )
            assert orders.paths[before[0] :] == (
                [("/orders/1001", None)] if request == "order" else []
            )
            assert stock.paths[before[1] :] == (
                [("/inventory/SKU-001", None)] if request == "stock" else []
            )
            record(f"{label:30} GET {int(request is not None)}  {expected}")

        async def discover(*plans):
            await check(
                "discover", None, {"plans": list(plans)}, tool="loom.capabilities"
            )

        order = {"ir": ORDER_IR, "fields": ["order_id", "status"]}
        item = {"ir": STOCK_IR, "fields": ["sku", "available"]}
        await discover()
        await check("before registration", ORDER_IR, DENIED)
        manage(None, ORDER, 401)
        manage("0" * 64, ORDER, 401)
        manage(stock_token, ORDER, 403)
        manage(order_token, dict(ORDER, name="inventory.read"), 403)
        for override in (
            {"service": "unknown"},
            {"method": "POST"},
            {"path": "/admin/{order_id}"},
        ):
            manage(
                order_token,
                dict(ORDER, executor=dict(ORDER["executor"], **override)),
                403,
            )
        manage(
            order_token, dict(ORDER, output={"fields": ["order_id", "private"]}), 403
        )
        manage(order_token, dict(ORDER, url="http://example.invalid"), 400)
        manage(order_token, dict(ORDER, effect="write"), 403)
        manage(
            order_token,
            dict(ORDER, input={"order_id": {"type": "integer", "minimum": 1002}}),
            403,
        )
        manage(order_token, dict(ORDER, name="x" * 8500), 413)
        await discover()
        manage(order_token, ORDER, 201)
        await discover(order)
        manage(order_token, ORDER, 409)
        manage(stock_token, STOCK, 201)
        await discover(item, order)
        manage(stock_token, "order.status", 404)
        await check("unknown operation", {"op": "order.cancel"}, DENIED)
        await check(
            "extra key",
            dict(ORDER_IR, url="http://example.invalid"),
            {"error": "invalid_ir"},
        )
        await check(
            "other order", dict(ORDER_IR, order_id=1002), {"error": "resource_denied"}
        )
        await check(
            "other SKU", dict(STOCK_IR, sku="../admin"), {"error": "resource_denied"}
        )
        assert not orders.paths and not stock.paths
        await check(
            "order",
            ORDER_IR,
            {"verified": True, "executed": True, "data": PAID},
            "order",
        )
        stock.reply["reserved"] = 3
        await check(
            "inventory",
            STOCK_IR,
            {"verified": True, "executed": True, "data": AVAILABLE},
            "stock",
        )
        # A new operation can use another host-approved field of the same resource.
        reserved = dict(
            STOCK, name="inventory.reserved", output={"fields": ["sku", "reserved"]}
        )
        manage(stock_token, reserved, 201)
        await check(
            "reserved stock",
            dict(STOCK_IR, op=reserved["name"]),
            {
                "verified": True,
                "executed": True,
                "data": {"sku": "SKU-001", "reserved": 3},
            },
            "stock",
        )
        manage(stock_token, reserved["name"], 204)
        stock.reply["available"] = -1
        await check(
            "invalid quantity", STOCK_IR, {"error": "invalid_response"}, "stock"
        )
        stock.reply["available"] = AVAILABLE["available"]

        orders.code = 403
        await check("business denial", ORDER_IR, {"error": "access_denied"}, "order")
        orders.code = 200
        for reply in (
            dict(PAID, order_id=1002),
            dict(PAID, status="private"),
            dict(PAID, extra="x" * 5000),
        ):
            orders.reply = reply
            await check(
                "invalid reply", ORDER_IR, {"error": "invalid_response"}, "order"
            )
        orders.reply = PAID
        await check(
            "verify only",
            ORDER_IR,
            {"verified": True, "stage": "static", "executed": False},
            tool="loom.verify",
        )
        manage(order_token, "order.status", 204)
        await discover(item)
        await check("replay after removal", ORDER_IR, DENIED)
        await check("verify after removal", ORDER_IR, DENIED, tool="loom.verify")
        await check(
            "inventory still live",
            STOCK_IR,
            {"verified": True, "executed": True, "data": AVAILABLE},
            "stock",
        )

        # Hold a real GET open. Even a same-name replacement cannot release its result.
        manage(order_token, ORDER, 201)
        orders.started.clear()
        orders.release.clear()
        pending = asyncio.create_task(
            check("replaced during GET", ORDER_IR, DENIED, "order")
        )
        try:
            assert await asyncio.to_thread(orders.started.wait, 2)
            manage(order_token, "order.status", 204)
            manage(order_token, ORDER, 201)
        finally:
            orders.release.set()
        await pending
        await check(
            "new registration",
            ORDER_IR,
            {"verified": True, "executed": True, "data": PAID},
            "order",
        )
        assert [t.name for t in (await client.list_tools()).tools] == tools

    print(
        f"PASS {passed} registry checks in one session, {len(orders.paths)} order and {len(stock.paths)} inventory GETs"
    )

    server.args.extend(["--manifest", str(EXAMPLES / "inventory.json")])
    async with stdio_client(server) as streams, ClientSession(*streams) as fresh:
        await fresh.initialize()
        caps = await fresh.call_tool("loom.capabilities", {})
        assert caps.structuredContent == {"plans": [item]}, caps
        print("PASS fresh registry with one startup manifest")


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Run without -O to enable assertions")
    with (
        tempfile.TemporaryDirectory() as work,
        service(PAID) as orders,
        service(AVAILABLE) as stock,
    ):
        asyncio.run(asyncio.wait_for(exercise(work, orders, stock), timeout=30))
