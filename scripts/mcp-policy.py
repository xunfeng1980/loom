"""Exercise the registry against three real SQL transitions over MCP stdio."""

import asyncio
import json
import secrets
import socket
import subprocess
import tempfile
from importlib import import_module
from pathlib import Path

import httpx
from mcp import ClientSession, StdioServerParameters
from mcp.client.stdio import stdio_client

registry = import_module("mcp-registry")
POLICY = registry.EXAMPLES / "orders-policy.substrait"
SUMMARY = dict(registry.PAID, item_count=2)
DENIED = {"error": "policy_denied"}
VERIFIED = {"verified": True, "stage": "static", "executed": False}
FIELDS = {"status": {"enum": ["paid", "shipped"]}, "item_count": "uint"}


def compile_policy(work, name, sql):
    source = work / f"{name}.sql"
    source.write_text(sql)
    plan = source.with_suffix(".substrait")
    subprocess.run(
        [
            registry.ROOT / "target/release/loom",
            "compile",
            source,
            "--transition",
            "used,phase,agent_tenant,resource_tenant,reply_tenant,active",
            "-o",
            plan,
        ],
        check=True,
    )
    return plan


def success(data):
    return {"verified": True, "executed": True, "data": data}


def check_startup(work, args):
    # A scoped grants file cannot silently fall back to the legacy registry.
    base = args[: args.index("--policy")]
    broken = work / "broken.substrait"
    broken.write_bytes(b"not a plan")
    for extra in (
        [],
        ["--tenant-id", "7"],
        ["--policy", str(POLICY)],
        ["--policy", str(broken), "--tenant-id", "7"],
    ):
        result = subprocess.run(
            [registry.BINARY, *base, *extra],
            input=b"",
            check=False,
            capture_output=True,
            timeout=6,
        )
        assert result.returncode != 0 and not result.stdout, result


async def trial(work, api, plan):
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    tokens = {s: secrets.token_hex(32) for s in ("order", "other", "foreign")}
    grants = [
        {
            "service": s,
            "token": token,
            "tenant_id": 8 if s == "foreign" else 7,
            "port": api.server_port,
            "collection": "orders",
            "key": "order_id",
            "value": 1001,
            "fields": FIELDS,
        }
        for s, token in tokens.items()
    ]
    path = work / "grants.json"
    path.touch(mode=0o600)
    path.write_text(json.dumps(grants))
    server = StdioServerParameters(
        command=str(registry.BINARY),
        cwd=work,
        env={"PATH": "/nonexistent"},
        args=[
            "registry",
            "--admin-port",
            str(port),
            "--grants",
            str(path),
            "--policy",
            str(plan),
            "--tenant-id",
            "7",
        ],
    )
    if plan == POLICY:
        await asyncio.to_thread(check_startup, work, server.args)
    api.paths.clear()
    async with (
        stdio_client(server) as streams,
        ClientSession(*streams) as client,
        httpx.AsyncClient(
            base_url=f"http://127.0.0.1:{port}", trust_env=False
        ) as admin,
    ):
        await client.initialize()

        async def manage(name, *fields, expected=201):
            service = name.split(".")[0]
            auth = {"Authorization": "Bearer " + tokens[service]}
            if fields:
                manifest = dict(
                    registry.ORDER,
                    name=name,
                    executor=dict(registry.ORDER["executor"], service=service),
                    output={"fields": ["order_id", *fields]},
                )
                response = await admin.post("/operations", json=manifest, headers=auth)
            else:
                response = await admin.delete("/operations/" + name, headers=auth)
            assert response.status_code == expected, (name, response.status_code)

        async def check(name, expected, get=False, tool="loom.execute"):
            before = len(api.paths)
            args = {"ir": dict(registry.ORDER_IR, op=name)} if name else {}
            result = await client.call_tool(tool, args)
            assert result.isError == ("error" in expected), result
            assert result.structuredContent == expected, (name, expected, result)
            assert (
                len(result.content) == 1
                and json.loads(result.content[0].text) == expected
            )
            assert api.paths[before:] == [("/orders/1001", None)] * get, api.paths

        name = "order.summary"
        await manage(name, *FIELDS)
        await manage("other.count", "item_count")
        await check(name, VERIFIED, tool="loom.verify")

        if plan.stem == "overflow":
            await check(name, success(SUMMARY), get=True)
            for op in (name, "other.count"):
                await check(op, {"error": "policy_unavailable"})
            assert len(api.paths) == 1
            print("PASS worker failure stops all further GETs")
            return

        if plan.stem == "strict":
            await check(name, success(registry.PAID), get=True)
            await check("other.count", DENIED, get=True)
            await check(name, DENIED)
            assert len(api.paths) == 2
            print("PASS replacement SQL limits the session to two GETs and status only")
            return

        await manage("foreign.read", "status")
        await manage("order.secret", "private", expected=403)
        plans = [
            {
                "ir": dict(registry.ORDER_IR, op=name),
                "fields": ["order_id", "item_count", "status"],
            },
            {
                "ir": dict(registry.ORDER_IR, op="other.count"),
                "fields": ["order_id", "item_count"],
            },
        ]
        await check(None, {"plans": plans}, tool="loom.capabilities")
        await check("foreign.read", registry.DENIED, tool="loom.verify")
        await check("foreign.read", registry.DENIED)
        for key, value in (("tenant_id", 7), ("used", 0), ("field_mask", 3)):
            ir = dict(registry.ORDER_IR, op=name, **{key: value})
            result = await client.call_tool("loom.execute", {"ir": ir})
            assert result.isError and result.structuredContent == {
                "error": "invalid_ir"
            }
        assert not api.paths

        await check(name, success(SUMMARY), get=True)
        await check(
            "other.count", success({"order_id": 1001, "item_count": 2}), get=True
        )
        api.code = 403
        await check(name, {"error": "access_denied"}, get=True)
        api.code = 200
        api.reply["tenant_id"] = 8
        await check(name, DENIED, get=True)
        del api.reply["tenant_id"]
        await check(name, DENIED, get=True)
        api.reply["tenant_id"] = 7

        # Wait for actual dispatch before revoking. Identical replacements are new reads.
        for replace in (False, True):
            api.started.clear()
            api.release.clear()
            pending = asyncio.create_task(check(name, registry.DENIED, get=True))
            try:
                assert await asyncio.to_thread(api.started.wait, 2)
                await manage(name, expected=204)
                if replace:
                    await manage(name, *FIELDS)
            finally:
                api.release.set()
            await pending
            if not replace:
                await manage(name, *FIELDS)

        for _ in range(3):
            await check(name, success(SUMMARY), get=True)
        await check("other.count", DENIED)
        await check(name, DENIED)
        assert len(api.paths) == 10
        print(
            "PASS ten shared GETs including forbidden, mismatched and revoked replies"
        )


def prepare(work):
    sql = POLICY.with_suffix(".sql").read_text()
    assert compile_policy(work, "rebuild", sql).read_bytes() == POLICY.read_bytes()
    # Direct checks also exercise the SQL guards that overlap host checks.
    proc = subprocess.run(
        [
            registry.BINARY.with_name("loom-runtime"),
            "transition",
            POLICY,
            "--state",
            "[0]",
            "--allow-actions",
            "[0,1,2]",
            "--max-events",
            "4",
        ],
        input="[1,7,8,0,1]\n[1,7,7,0,1]\n[2,7,7,7,0]\n[2,7,7,8,1]\n",
        text=True,
        capture_output=True,
        check=True,
        timeout=6,
    )
    assert [json.loads(line) for line in proc.stdout.splitlines()] == [
        {"state": [used], "action": action, "args": [0]}
        for used, action in [(0, 0), (1, 1), (1, 0), (1, 0)]
    ]
    strict = sql.replace("used<10", "used<2").replace(
        "decision=2 THEN 3", "decision=2 THEN 1"
    )
    # First dispatch and release succeed. The second dispatch overflows i64.
    overflow = sql.replace("used+1", "used+1+used*9223372036854775807")
    return [
        POLICY,
        compile_policy(work, "strict", strict),
        compile_policy(work, "overflow", overflow),
    ]


async def main(work, api):
    for plan in await asyncio.to_thread(prepare, work):
        await trial(work, api, plan)


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Run without -O to enable assertions")
    with (
        tempfile.TemporaryDirectory() as tmp,
        registry.service(dict(SUMMARY, tenant_id=7)) as api,
    ):
        asyncio.run(asyncio.wait_for(main(Path(tmp), api), timeout=30))
