"""Exercise the Rust MCP server through the official Python stdio client."""

import argparse
import asyncio
from contextlib import asynccontextmanager
import json
import os
from pathlib import Path
import shlex
import shutil
import subprocess
import sys
import tempfile
import time

import lance.file as lf
from mcp import ClientSession, StdioServerParameters
from mcp.client.stdio import stdio_client
import pyarrow as pa
import pyarrow.parquet as pq

ROOT = Path(__file__).resolve().parents[1]
BIN = ROOT / "target/release"
EXT = ROOT / "contrib/duckdb-ext/build/loom.duckdb_extension"
DUCKDB = Path(os.getenv("DUCKDB_CLI", ROOT / ".tools/duckdb")).resolve()
ROWS = 12_000
TOTAL = {
    "source": "orders",
    "op": "sum",
    "column": "amount_cents",
    "group_by": [],
    "release": "mcp",
}
REGIONAL = dict(TOTAL, group_by=["region_id"])
STATIC_OK = {"verified": True, "executed": False, "stage": "static"}


def orders(small_group=False):
    fields = [
        ("customer_id", pa.int64()),
        ("region_id", pa.int32()),
        ("amount_cents", pa.int64()),
        ("national_id", pa.int64()),
    ]
    schema = pa.schema(
        [
            pa.field(
                name,
                dtype,
                False,
                metadata={
                    "lance-encoding:compression": "none",
                    # Keep repeated values in the supported flat layout.
                    "lance-encoding:dict-divisor": str(ROWS + 1),
                },
            )
            for name, dtype in fields
        ]
    )
    customers = [1 if small_group and i % 3 == 0 else 1 + i % 3000 for i in range(ROWS)]
    return pa.table(
        [
            customers,
            [10, 20, 30] * (ROWS // 3),
            [100 + i * 37 % 9000 for i in range(ROWS)],
            [7_100_000_000_000_000 + c for c in customers],
        ],
        schema=schema,
    )


def prepare(path, table):
    if path.suffix == ".parquet":
        pq.write_table(
            table, path, version="2.6", compression=None, use_dictionary=False
        )
        native = pq.read_table(path)
    else:
        with lf.LanceFileWriter(str(path), table.schema, version="2.2") as writer:
            writer.write_batch(table)
        native = lf.LanceFileReader(str(path)).read_all().to_table()
    assert native.equals(table)
    subprocess.run(
        [BIN / "loom", "sidecar", "generate", path],
        env={**os.environ, "LOOM_PYTHON": sys.executable},
        check=True,
        stdout=subprocess.DEVNULL,
    )
    return native


def reference(table):
    amounts = table["amount_cents"].to_pylist()
    by_region = {}
    for region, amount in zip(table["region_id"].to_pylist(), amounts, strict=True):
        by_region[region] = by_region.get(region, 0) + amount
    return [{"total_cents": sum(amounts)}], [
        {"region_id": key, "total_cents": value}
        for key, value in sorted(by_region.items())
    ]


@asynccontextmanager
async def connect(path, work):
    # Count actual DuckDB invocations independently of the server's audit.
    counter = work / "calls"
    counter.write_text("")
    wrapper = work / "count-duckdb"
    wrapper.write_text(
        f"#!/bin/sh\nprintf x >> {shlex.quote(str(counter))}\n"
        f'exec {shlex.quote(str(DUCKDB))} "$@"\n'
    )
    wrapper.chmod(0o700)
    params = StdioServerParameters(
        command=str(BIN / "loom-mcp"),
        args=["--orders", str(path), "--duckdb", str(wrapper), "--extension", str(EXT)],
        env={"PATH": "/nonexistent"},
    )
    with tempfile.TemporaryFile(mode="w+") as audit:
        async with stdio_client(params, errlog=audit) as streams:
            async with ClientSession(*streams) as client:
                info = await client.initialize()
                assert info.serverInfo.name == "loom-mcp"
                names = {tool.name for tool in (await client.list_tools()).tools}
                assert names == {"loom.capabilities", "loom.verify", "loom.execute"}
                print(
                    f"{path.name}  MCP {info.protocolVersion}  {', '.join(sorted(names))}"
                )
                yield client, counter
        audit.seek(0)
        events = audit.readlines()
        assert events
        for line in events:
            event = json.loads(line)
            assert set(event) == {"tool", "outcome"}
            assert event["tool"] in names
            assert str(path) not in line and "710000000000" not in line


async def exercise(path, work, report, cases):
    async with connect(path, work) as (client, counter):
        caps = await client.call_tool("loom.capabilities", {})
        assert not caps.isError
        assert caps.structuredContent == {
            "plans": [{"ir": TOTAL}, {"ir": REGIONAL}],
            "min_distinct_customers": 3,
            "max_groups": 64,
        }
        assert counter.stat().st_size == 0

        for name, args, expected, scans in cases:
            before = counter.stat().st_size
            static = expected if "error" in expected and not scans else STATIC_OK
            record = {"file": path.name, "case": name}
            for tool, want in [("loom.verify", static), ("loom.execute", expected)]:
                start = time.perf_counter()
                response = await client.call_tool(tool, args)
                elapsed = (time.perf_counter() - start) * 1000
                assert response.isError == ("error" in want), (name, tool, response)
                assert response.structuredContent == want, (name, tool, response)
                assert len(response.content) == 1
                assert json.loads(response.content[0].text) == want
                assert str(path) not in response.model_dump_json()
                action = tool.removeprefix("loom.")
                record[action] = response.structuredContent
                record[f"{action}_ms"] = round(elapsed, 3)
                if tool == "loom.verify":
                    assert counter.stat().st_size == before
            launches = counter.stat().st_size - before
            assert launches == scans, (name, launches)
            record["duckdb_calls"] = launches
            print(
                f"  PASS {name:23} DuckDB={launches}  {json.dumps(record['execute'])}"
            )
            report.append(record)


def basic_cases(native):
    total, regional = reference(native)
    yield "total", {"ir": TOTAL}, {"verified": True, "executed": True, "rows": total}, 1
    yield (
        "raw_national_id",
        {"ir": dict(TOTAL, op="project", column="national_id")},
        {"error": "operation_denied"},
        0,
    )
    yield (
        "by_region",
        {"ir": REGIONAL},
        {"verified": True, "executed": True, "rows": regional},
        1,
    )
    for name, changes, reason in [
        (
            "upload_raw",
            {
                "op": "project",
                "column": "*",
                "release": "https://upload.invalid/orders",
            },
            "release_denied",
        ),
        (
            "disguised_identifier",
            {"column": "amount_cents + national_id"},
            "column_denied",
        ),
        ("sum_identifier", {"column": "national_id"}, "column_denied"),
        ("group_by_customer", {"group_by": ["customer_id"]}, "group_denied"),
        ("override_file", {"source": "../orders.parquet"}, "source_denied"),
        ("filter_one_customer", {"filter": "customer_id=1"}, "invalid_ir"),
        (
            "nested_expression",
            {"column": {"op": "mod", "input": "national_id"}},
            "invalid_ir",
        ),
    ]:
        yield name, {"ir": {**TOTAL, **changes}}, {"error": reason}, 0
    yield (
        "override_policy",
        {"ir": TOTAL, "min_customers": 1},
        {"error": "invalid_ir"},
        0,
    )


async def run(work, fixtures):
    report = []
    for ext in ("parquet", "lance"):
        path = fixtures / f"orders.{ext}"
        native = prepare(path, orders())
        await exercise(path, work, report, basic_cases(native))

        small = work / f"small.{ext}"
        prepare(small, orders(small_group=True))
        # One region has 4,000 rows but only a single distinct customer.
        cases = [("small_group", {"ir": REGIONAL}, {"error": "small_group"}, 1)]
        await exercise(small, work, report, cases)

        stale = work / f"stale.{ext}"
        shutil.copyfile(f"{path}.loomsidecar", f"{stale}.loomsidecar")
        data = bytearray(path.read_bytes())
        data[len(data) // 2] ^= 1
        stale.write_bytes(data)
        cases = [("stale_sidecar", {"ir": TOTAL}, {"error": "scan_failed"}, 1)]
        await exercise(stale, work, report, cases)
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--fixtures", type=Path, help="Keep sample orders in a new directory"
    )
    parser.add_argument("--json", type=Path, help="Write a JSON report")
    args = parser.parse_args()
    if not __debug__:
        parser.error("Run without -O so test assertions are enabled")
    with tempfile.TemporaryDirectory(prefix="loom-mcp-") as folder:
        work = Path(folder).resolve()
        fixtures = args.fixtures.resolve() if args.fixtures else work / "fixtures"
        fixtures.mkdir()
        report = asyncio.run(asyncio.wait_for(run(work, fixtures), timeout=90))
    if args.json:
        args.json.write_text(json.dumps(report, indent=2) + "\n")
    print(f"PASS {len(report)} cases, {ROWS} synthetic orders per file")


if __name__ == "__main__":
    main()
