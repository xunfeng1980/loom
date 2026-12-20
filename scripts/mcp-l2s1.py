"""Exercise one scoped L2S1 policy over MCP stdio and loopback HTTP."""

import asyncio
import json
import os
import secrets
import select
import struct
import subprocess
import tempfile
from http.client import HTTPConnection
from pathlib import Path

from mcp import ClientSession, StdioServerParameters
from mcp.client.stdio import stdio_client

ROOT = Path(__file__).resolve().parents[1]
BIN = Path(os.getenv("CARGO_TARGET_DIR", ROOT / "target")).resolve() / "release"
PLAN = (ROOT / "assets/int32-pair.substrait").read_bytes()


def exercise_http(config):
    tokens = {"TOKEN_A": secrets.token_hex(32), "TOKEN_B": secrets.token_hex(32)}
    command = [BIN / "loom-compute-node", "--config", config]
    for args, env in [
        (command, dict(tokens, TOKEN_B=tokens["TOKEN_A"])),
        (command + ["--legacy-all-datasets"], tokens),
    ]:
        rejected = subprocess.run(
            args, check=False, env=env, capture_output=True, timeout=5
        )
        assert rejected.returncode and not rejected.stdout
        assert tokens["TOKEN_A"].encode() not in rejected.stderr
    node = subprocess.Popen(command, env=tokens, stdout=subprocess.PIPE, text=True)
    try:
        assert select.select([node.stdout], [], [], 10)[0]
        addr = node.stdout.readline().strip().removeprefix("http://")

        def check(token, dataset, status, body=PLAN, rows=None):
            connection = HTTPConnection(addr, timeout=5)
            try:
                connection.request(
                    "POST",
                    f"/v1/datasets/{dataset}/execute",
                    body,
                    {
                        "Authorization": f"Bearer {token}",
                        "Content-Type": "application/x-protobuf",
                    },
                )
                response = connection.getresponse()
                assert response.status == status, response.status
                data = response.read()
                if rows is None:
                    assert not data, data
                else:
                    assert json.loads(data)["rows"] == rows
            finally:
                connection.close()

        check("unknown", "pair", 401)
        check(tokens["TOKEN_A"], "secret", 403)
        check(tokens["TOKEN_B"], "pair", 403)
        check(tokens["TOKEN_A"], "pair", 403, PLAN + b"x")
        check(tokens["TOKEN_B"], "denied", 422)
        check(tokens["TOKEN_B"], "secret", 200, rows=[[99]])
        check(tokens["TOKEN_A"], "pair", 200, rows=[[42], [-7]])
        print("PASS HTTP bearer scopes, duplicate secrets, digest pin and buffered JIT")
    finally:
        node.terminate()
        node.wait(timeout=10)


async def exercise_mcp(config, plan, digest, numbers):
    server = StdioServerParameters(
        command=str(BIN / "loom-mcp"),
        args=["l2s1", "--config", str(config), "--principal-env", "TOKEN_A"],
        env={"PATH": "/nonexistent"},
    )

    def check_rejected(principal):
        rejected = subprocess.run(
            [server.command, *server.args[:-1], principal],
            check=False,
            input=b"",
            capture_output=True,
            timeout=5,
        )
        assert rejected.returncode and not rejected.stdout
        assert b"invalid L2S1 grant" in rejected.stderr, rejected.stderr

    # One out-of-policy plan invalidates the entire selected stdio scope.
    check_rejected("TOKEN_B")
    ir = {"dataset": "pair", "hash": digest}
    async with stdio_client(server) as streams, ClientSession(*streams) as client:
        await client.initialize()
        caps = await client.call_tool("loom.capabilities", {})
        assert caps.structuredContent == {
            "profile": "substrait-l2core/1",
            "plans": [{"ir": ir}],
        }

        async def check(tool, request, expected):
            result = await client.call_tool(tool, {"ir": request})
            assert result.isError == ("error" in expected), result
            assert result.structuredContent == expected, result
            assert json.loads(result.content[0].text) == expected

        await check(
            "loom.verify", ir, {"verified": True, "stage": "static", "executed": False}
        )
        for override in [{"dataset": "secret"}, {"hash": "0" * 64}]:
            await check("loom.execute", ir | override, {"error": "plan_denied"})
        for override in [{"path": "/tmp/host"}, {"max_steps": 1}, {"op": "sum"}]:
            await check("loom.execute", ir | override, {"error": "invalid_ir"})
        # Inspected bytes stay pinned, while each run reopens the dataset.
        plan.write_bytes(b"changed")
        success = {"verified": True, "executed": True}
        await check(
            "loom.execute",
            ir,
            success | {"data": {"columns": ["value"], "rows": [[42], [-7]]}},
        )
        numbers.write_bytes(bytes(12))
        await check("loom.execute", ir, {"error": "execution_failed"})
        numbers.write_bytes(struct.pack("<i", 9))
        await check(
            "loom.execute",
            ir,
            success | {"data": {"columns": ["value"], "rows": [[9]]}},
        )
    check_rejected("TOKEN_A")
    print(
        "PASS MCP scoped discovery, static checks, pinned JIT, input budget and recovery"
    )


def run(work):
    plan = work / "pair.substrait"
    plan.write_bytes(PLAN)
    runtime = BIN / "loom-runtime"
    digest = json.loads(subprocess.check_output([runtime, "inspect", plan]))["hash"]
    numbers = work / "pair"
    numbers.write_bytes(struct.pack("<ii", 42, -7))
    (work / "secret").write_bytes(struct.pack("<i", 99))
    config = work / "node.json"
    config.write_text(
        json.dumps(
            {
                "listen": "127.0.0.1:0",
                "runtime": str(runtime),
                "max_scratch_bytes": 1024,
                "timeout_ms": 5000,
                "max_steps": 1000000,
                "max_cells": 2,
                "max_bytes": 1048576,
                "max_response_bytes": 1048576,
                "principals": [
                    {"token_env": "TOKEN_A", "datasets": ["pair"]},
                    {"token_env": "TOKEN_B", "datasets": ["secret", "denied"]},
                ],
                "datasets": [
                    {
                        "id": name,
                        "path": str(numbers if name == "denied" else work / name),
                        "max_input_bytes": 8,
                        "allow_functions": "",
                        "allow_capabilities": "" if name == "denied" else "decode",
                        "plans": [{"hash": digest, "path": str(plan)}],
                    }
                    for name in ["pair", "secret", "denied"]
                ],
            }
        )
    )
    exercise_http(config)
    asyncio.run(asyncio.wait_for(exercise_mcp(config, plan, digest, numbers), 30))


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Run without -O to enable assertions")
    with tempfile.TemporaryDirectory() as directory:
        run(Path(directory).resolve())
