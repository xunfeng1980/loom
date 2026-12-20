# /// script
# requires-python = ">=3.10"
# dependencies = ["duckdb==1.5.3", "substrait-protobuf==0.110.0", "blake3==1.0.12"]
# ///
"""Check trusted decoder CTEs against native recursion and independent plans."""

import argparse
import importlib
import os
from pathlib import Path
import random
import runpy
import subprocess
from statistics import median
import struct
import sys
import tempfile
from time import perf_counter_ns

from substrait.plan_pb2 import Plan

ROOT = Path(__file__).resolve().parents[3]
FIXTURES = ROOT / "assets/foozip"
SQL = (FIXTURES / "decode.sql").read_text().strip().rstrip(";")
SOURCE = "assets/foozip/sample.bin"
BODY = "val + loom_i8(content, pos)"


def quote(text):
    return "'" + str(text).replace("'", "''") + "'"


def optimized(sql):
    return f"SELECT * FROM loom_decode_sql({quote(sql)})"


def info(db, sql):
    return db.execute(f"SELECT * FROM loom_decode_info({quote(sql)})").fetchone()


def scan(path, plan):
    return f"SELECT value FROM loom_scan({quote(path)}, substrait := {quote(plan)}) WITH ORDINALITY ORDER BY ordinality"


def rejects(db, sql, message):
    try:
        db.execute(sql).fetchall()
    except importlib.import_module("duckdb").Error as err:
        assert message.lower() in str(err).lower(), str(err)
        return
    raise AssertionError(f"expected rejection {message!r}")


def check_route(db, sql, jit, supported=True):
    route, reason, encoded = info(db, sql)
    assert route == ("loom_jit" if jit and supported else "duckdb"), (
        sql,
        route,
        reason,
    )
    assert bool(encoded) == supported, (sql, reason)
    physical = db.execute("EXPLAIN " + optimized(sql)).fetchone()[1]
    assert ("LLVM JIT" in physical) == (route == "loom_jit"), physical
    return encoded


def fixture_checks(db, jit, work):
    for body, filename, expected in [
        (BODY, "foozip", [100, 103, 105, 109]),
        ("val - loom_i8(content, pos)", "subtract", [100, 97, 95, 91]),
        ("xor(val, loom_u8(content, pos))", "xor", [100, 103, 101, 97]),
    ]:
        sql = SQL.replace(BODY, body)
        raw = check_route(db, sql, jit)
        generated = Plan.FromString(raw)
        reference = FIXTURES / (filename + ".substrait")
        hand = Plan.FromString(reference.read_bytes())
        decode_url = "type.googleapis.com/loom.scan.v1.DecodeScan"
        for plan in (generated, hand):
            read = plan.relations[0].root.input.read
            assert read.extension_table.detail.type_url == decode_url
            assert plan.expected_type_urls == [decode_url]
        assert generated.relations == hand.relations
        assert SOURCE.encode() not in raw
        queries = [sql, optimized(sql)]
        if jit:
            exported = work / (filename + ".substrait")
            exported.write_bytes(raw)
            queries += [scan(SOURCE, reference), scan(SOURCE, exported)]
        for query in queries:
            assert db.execute(query).fetchall() == [(v,) for v in expected], query
        print(f"PASS {filename}, {len(raw)} bytes, {expected}")

    # Only the recursive body is replaced. Retain aliases and the outer query.
    alternate = (
        SQL.replace("decoded", "stream")
        .replace("pos", "cursor_idx")
        .replace(
            "val AS value FROM stream ORDER BY cursor_idx",
            "sum(val) AS total FROM stream WHERE cursor_idx > 4",
        )
    )
    check_route(db, alternate, jit)
    assert db.execute(optimized(alternate)).fetchall() == [(317,)]
    assert db.execute(alternate).fetchall() == [(317,)]

    misses = [
        SQL.replace("pos + 1", "pos + 2"),
        SQL.replace(quote(SOURCE), quote(work / "absent.bin")),
        SQL.replace("sample.bin", "sample.*in"),
        SQL.replace("pos < octet_length(content)", "pos < 6"),
        SQL.replace(BODY, "val * loom_i8(content, pos)"),
        SQL.replace(BODY, BODY + " + loom_i8(content, pos)"),
        SQL.replace("UNION ALL", "UNION"),
        SQL.replace("sample.bin'))", "sample.bin') WHERE false)"),
        SQL.replace("WHERE pos", "WHERE val < 103 AND pos"),
        "WITH x AS (SELECT 42 AS n) SELECT n FROM x",
    ]
    for sql in misses:
        check_route(db, sql, jit, supported=False)
        assert db.execute(optimized(sql)).fetchall() == db.execute(sql).fetchall(), sql
    db.execute("CREATE TEMP MACRO loom_i8(b, p) AS 1")
    check_route(db, SQL, jit, supported=False)
    assert db.execute(optimized(SQL)).fetchall() == [(100,), (101,), (102,), (103,)]
    db.execute("DROP MACRO loom_i8")
    print(
        "PASS native fallback for modified recurrences, unsupported SELECTs and shadowed functions"
    )

    rejects(db, optimized("SELECT 1; SELECT 2"), "single SELECT")
    rejects(db, optimized("DELETE FROM t"), "single SELECT")
    rejects(db, f"SELECT * FROM loom_query({quote(SQL)})", "rejected")
    rejects(db, "SELECT loom_i8(from_hex('01'), -1)", "bounds")
    bad = work / "quote's.bin"
    sql = SQL.replace(quote(SOURCE), quote(bad))
    bad.write_bytes(b"abc")
    rejects(db, optimized(sql), "bounds")
    bad.write_bytes(struct.pack("<i", 2147483647) + b"\x01")
    rejects(db, optimized(sql), "overflow")
    rejects(db, sql, "overflow")
    # Exceed the decode profile by a row. Inspect only, without running a
    # four-million-step native recursive CTE.
    with bad.open("wb") as stream:
        stream.truncate(4 * 1024 * 1024 + 4)
    assert info(db, sql) == ("duckdb", "outside DecodeScan row budget", None)
    bad.write_bytes(struct.pack("<i", -15))
    raw = check_route(db, sql, jit)
    assert db.execute(optimized(sql)).fetchall() == [(-15,)]
    if jit:
        pinned = work / "pinned.substrait"
        pinned.write_bytes(raw)
        bad.write_bytes(struct.pack("<i", -16))
        rejects(db, scan(bad, pinned), "HashMismatch")
    print(
        "PASS bounds, overflow, strict SQL isolation, quoted paths and one-row streams"
    )


def compare(db, jit, sql, path, plan, values, bench):
    statements = {"native": sql, "sql_auto": optimized(sql)}
    if jit:
        statements["manual"] = scan(path, plan)
    timings = {name: [] for name in statements}
    expected = [(v,) for v in values]
    for i in range(6 if bench else 1):
        names = list(statements)
        for name in names[i % len(names) :] + names[: i % len(names)]:
            start = perf_counter_ns()
            actual = db.execute(statements[name]).fetchall()
            elapsed = (perf_counter_ns() - start) / 1e6
            assert actual == expected, name
            if i:
                timings[name].append(elapsed)
    print(f"PASS {len(values)} signed outputs")
    if bench:
        print("Median ms, 5 measured runs, 1 thread, including bind and fetch")
        for name, times in timings.items():
            print(f"{name:10} {median(times):.3f} ms")


def long_stream(db, jit, work, bench):
    producer = runpy.run_path(str(ROOT / "scripts/duckdb-foozip.py"))
    op = producer["proto_class"]()
    rng = random.Random(42)
    values = [-30]
    for _ in range(10000 if bench else 2200):
        values.append(values[-1] + rng.randint(-128, 127))
    data = producer["encode"](values)
    path, plan = work / "long.bin", work / "manual.substrait"
    path.write_bytes(data)
    producer["make_plan"](
        plan, data, len(values), [op.READ_I32_LE], [op.PREVIOUS, op.READ_I8, op.ADD], op
    )
    sql = SQL.replace(quote(SOURCE), quote(path))
    encoded = check_route(db, sql, jit)
    assert (
        Plan.FromString(encoded).relations
        == Plan.FromString(plan.read_bytes()).relations
    )

    if bench:
        compare(
            db,
            jit,
            SQL,
            SOURCE,
            FIXTURES / "foozip.substrait",
            [100, 103, 105, 109],
            bench,
        )
    compare(db, jit, sql, path, plan, values, bench)
    if jit:
        # More than one 32768-row scan partition. Re-execute the bound scan.
        path.write_bytes(struct.pack("<i", -1) + bytes([1]) * 33000)
        db.execute("PREPARE long_decode AS " + optimized(sql))
        for _ in range(2):
            assert db.execute("EXECUTE long_decode").fetchall() == [
                (n - 1,) for n in range(33001)
            ]
        print("PASS prepared JIT decoder resets state and spans scan partitions")

        # Exercise the common Substrait kernel directly with distinct multi-byte
        # seed and step layouts, including every arithmetic operation.
        first = [op.READ_I8, op.READ_U8, op.READ_I16_LE, op.ADD, op.ADD]
        body = [
            op.PREVIOUS,
            op.READ_I16_LE,
            op.READ_U8,
            op.ADD,
            op.READ_I8,
            op.SUB,
            op.XOR,
        ]
        data = bytes(
            [
                0xFB, 5, 2, 0,
                1, 0, 2, 0xFF,
                3, 0, 4, 1,
                0xFE, 0xFF, 7, 2,
                2, 0, 1, 0,
            ]
        )
        multi = work / "multi.bin"
        multi_plan = work / "multi.substrait"
        multi.write_bytes(data)
        producer["make_plan"](multi_plan, data, 5, first, body, op)
        assert db.execute(scan(multi, multi_plan)).fetchall() == [
            (2,), (6,), (0,), (3,), (0,),
        ]
        source = f"loom_scan({quote(multi)}, substrait := {quote(multi_plan)})"
        assert db.execute(f"SELECT count(*), sum(value) FROM {source}").fetchall() == [(5, 11)]
        print("PASS multi-read common JIT and projected-away stateful scans")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--extension",
        type=Path,
        default=ROOT / "contrib/duckdb-ext/build/loom.duckdb_extension",
    )
    parser.add_argument(
        "--jit", action="store_true", help="require LLVM JIT in EXPLAIN"
    )
    parser.add_argument("--bench", action="store_true")
    args = parser.parse_args()
    extension = args.extension.resolve()
    os.chdir(ROOT)
    if sys.platform == "darwin":
        sys.setdlopenflags(sys.getdlopenflags() | os.RTLD_GLOBAL)
    duckdb = importlib.import_module("duckdb")
    with tempfile.TemporaryDirectory() as work, duckdb.connect(
        config={"allow_unsigned_extensions": "true"}
    ) as db:
        db.execute("LOAD " + quote(extension))
        db.execute("SET threads=1")
        fixture_checks(db, args.jit, Path(work))
        long_stream(db, args.jit, Path(work), args.bench)
        db.execute("SET enable_external_access=false")
        for sql in (SQL, SQL.replace("pos + 1", "pos + 2")):
            rejects(db, optimized(sql), "disabled")
        print("PASS DuckDB external access policy on both routes")
    if args.jit:
        subprocess.run(
            [
                sys.executable,
                str(ROOT / "contrib/duckdb-ext/tests/execution_provider.py"),
                "--extension",
                str(extension),
            ],
            cwd=ROOT,
            check=True,
        )


if __name__ == "__main__":
    main()
