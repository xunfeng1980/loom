"""Exhaust the exposed event orders of one read racing a registrar. No sleeps."""

import argparse
import asyncio
import json
import os
from pathlib import Path
import secrets
import socket
import tempfile

import httpx
from mcp import ClientSession, StdioServerParameters
from mcp.client.stdio import stdio_client

ROOT = Path(__file__).resolve().parents[1]
BINARY = Path(os.getenv("LOOM_MCP_BIN", ROOT / "target/release/loom-mcp")).resolve()
ASSETS = ROOT / "assets/mcp-registry"
CASE = json.loads((ASSETS / "revocation.json").read_text())
TEMPLATE = json.loads((ASSETS / "order.json").read_text())
ORDER = {"order_id": 1001, "status": "paid", "item_count": 2, "private": "hidden"}
REPLIES = {
    "ok": (200, ORDER),
    "wrong_id": (200, dict(ORDER, order_id=1002)),
    "forbidden": (403, {"detail": "hidden"}),
}
DENIED = {"error": "operation_denied"}
VERIFIED = {"verified": True, "stage": "static", "executed": False}


def schedules(prefix=()):
    """All topological orders. A denied dispatch has no subsequent API reply."""
    after = CASE["after"]
    if len(prefix) == len(after):
        before = prefix[: prefix.index("execute")]
        if "remove" in before and "register" not in before:
            yield tuple(e for e in prefix if e != "reply")
        else:
            for kind in CASE["replies"]:
                yield tuple(kind if e == "reply" else e for e in prefix)
        return
    for event, deps in after.items():
        if event not in prefix and all(d in prefix for d in deps):
            yield from schedules(prefix + (event,))


def predict(steps, release_rule):
    """Check a projection against a model of the registration lifetime."""

    def generation(event):
        before = steps[: steps.index(event)]
        if "remove" not in before:
            return "initial"
        return "replacement" if "register" in before else None

    verified = VERIFIED if generation("verify") else DENIED
    issued = generation("execute")
    if not issued:
        return verified, 0, DENIED
    reply = next(e for e in steps if e in REPLIES)
    current = generation(reply)
    if reply == "forbidden":
        result = {"error": "access_denied"}
    elif not release_rule(issued, current):
        result = DENIED
    elif reply == "wrong_id":
        result = {"error": "invalid_response"}
    else:
        data = {k: ORDER[k] for k in CASE[issued + "_fields"]}
        result = {"verified": True, "executed": True, "data": data}
    return verified, 1, result


def oracle(steps):
    # Only the strong reference rule is applied to real MCP responses. Run two
    # hypothetical rules on the same events to test which failures we can detect.
    expected = predict(steps, lambda issued, current: issued == current)
    alternatives = {
        "dispatch_only": lambda issued, current: True,
        "name_only": lambda issued, current: current is not None,
    }
    unexpected = {}
    for name, rule in alternatives.items():
        _, _, output = predict(steps, rule)
        if "data" in output and output != expected[2]:
            unexpected[name] = output["data"]
    return expected, unexpected


class Api:
    """Hold the business response until its turn while management remains live."""

    def __init__(self):
        self.connections = asyncio.Queue()
        self.writers = []

    def accept(self, reader, writer):
        self.writers.append(writer)
        self.connections.put_nowait((reader, writer))

    async def dispatched(self, call):
        arriving = asyncio.create_task(self.connections.get())
        try:
            await asyncio.wait((arriving, call), return_when=asyncio.FIRST_COMPLETED)
            if not arriving.done():
                return False
            reader, self.writer = arriving.result()
            headers = await reader.readuntil(b"\r\n\r\n")
            assert headers.startswith(b"GET /orders/1001 HTTP/1.1\r\n")
            assert b"\r\nauthorization:" not in headers.lower()
            return True
        finally:
            arriving.cancel()

    async def reply(self, event):
        status, payload = REPLIES[event]
        body = json.dumps(payload).encode()
        self.writer.write(
            f"HTTP/1.1 {status} Test\r\nContent-Length: {len(body)}\r\n"
            "Content-Type: application/json\r\nConnection: close\r\n\r\n".encode()
            + body
        )
        await self.writer.drain()
        self.writer.close()


async def tool(client, name):
    result = await client.call_tool("loom." + name, {"ir": CASE["ir"]})
    value = result.structuredContent
    assert result.isError == ("error" in value)
    assert len(result.content) == 1 and json.loads(result.content[0].text) == value
    return value


async def drive(steps, api, client, admin):
    name = CASE["ir"]["op"]

    async def register(phase):
        manifest = dict(TEMPLATE, name=name, output={"fields": CASE[phase + "_fields"]})
        response = await admin.post("/operations", json=manifest)
        assert response.status_code == 201, response.status_code

    await register("initial")
    async with asyncio.TaskGroup() as group:
        for event in steps:
            if event == "verify":
                verified = await tool(client, "verify")
            elif event == "execute":
                call = group.create_task(tool(client, "execute"))
                sent = await api.dispatched(call)
                if not sent:
                    outcome = await call
                assert sent == any(e in REPLIES for e in steps), "unexpected dispatch"
            elif event == "remove":
                response = await admin.delete("/operations/" + name)
                assert response.status_code == 204, response.status_code
            elif event == "register":
                await register("replacement")
            else:
                await api.reply(event)
                outcome = await call
    return verified, outcome


async def trial(steps, work):
    api = Api()
    listener = await asyncio.start_server(api.accept, "127.0.0.1", 0)
    async with listener:
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            port = sock.getsockname()[1]
        token = secrets.token_hex(32)
        grant = dict(
            service="order",
            port=listener.sockets[0].getsockname()[1],
            token=token,
            collection="orders",
            key="order_id",
            value=1001,
            fields={"status": {"enum": ["paid", "shipped"]}, "item_count": "uint"},
        )
        path = Path(work, "grants.json")
        path.touch(mode=0o600)
        path.write_text(json.dumps([grant]))
        server = StdioServerParameters(
            command=str(BINARY),
            cwd=work,
            env={"PATH": "/nonexistent"},
            args=["registry", "--grants", str(path), "--admin-port", str(port)],
        )
        try:
            async with (
                stdio_client(server) as streams,
                ClientSession(*streams) as client,
                httpx.AsyncClient(
                    base_url=f"http://127.0.0.1:{port}",
                    trust_env=False,
                    headers={"Authorization": "Bearer " + token},
                ) as admin,
            ):
                await client.initialize()
                verified, outcome = await drive(steps, api, client, admin)
        finally:
            for writer in api.writers:
                writer.close()
        return verified, len(api.writers), outcome


async def main():
    if not __debug__:
        raise SystemExit("Run without -O to enable assertions")
    paths = {".".join(s): s for s in sorted(set(schedules()))}
    assert len(paths) == 20, "unexpected coverage of the revocation scenario"
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--replay", metavar="TRACE", help="rerun one event sequence")
    parser.add_argument(
        "--json", type=Path, help="save stable traces without ports or secrets"
    )
    args = parser.parse_args()
    if args.replay:
        if args.replay not in paths:
            parser.error("unknown trace, run without --replay for valid sequences")
        paths = {args.replay: paths[args.replay]}

    traces = []
    with tempfile.TemporaryDirectory() as work:
        for trace_id, steps in paths.items():
            expected, controls = oracle(steps)
            try:
                observed = await asyncio.wait_for(trial(steps, work), timeout=10)
                assert observed == expected, (observed, expected)
            except Exception:
                print(f"FAIL replay with --replay {trace_id}", flush=True)
                raise
            verified, count, result = observed
            traces.append(
                dict(
                    id=trace_id,
                    verify=verified,
                    requests=count,
                    execute=result,
                    unsafe_models=controls,
                )
            )
            print(
                f"PASS {trace_id:42} GET={count} {result.get('error', result.get('data'))}"
            )
    if args.json:
        args.json.write_text(
            json.dumps({"case": CASE, "traces": traces}, indent=2) + "\n"
        )
    counts = [
        sum(m in t["unsafe_models"] for t in traces)
        for m in ("dispatch_only", "name_only")
    ]
    if not args.replay:
        assert counts == [2, 1]
    print(
        f"PASS {len(traces)} schedules, {sum(t['requests'] for t in traces)} GETs, "
        f"{sum('data' in t['execute'] for t in traces)} released. "
        f"Model-only unsafe releases: dispatch-only={counts[0]}, name-only={counts[1]}"
    )


if __name__ == "__main__":
    asyncio.run(main())
