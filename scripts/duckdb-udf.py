"""Check loom_apply on DuckDB v1.5.3 and optionally time prepared vector queries."""

import argparse
from collections import defaultdict
import json
import os
from pathlib import Path
import platform
import statistics
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
DUCK = os.getenv("DUCKDB_CLI") or (
    ROOT / ".tools/duckdb" if (ROOT / ".tools/duckdb").exists() else "duckdb"
)
CLI = ROOT / "target/release/loom"
ASSETS = ROOT / "assets/udf"
EXT = ROOT / "contrib/duckdb-ext/build/loom.duckdb_extension"
SQL = {"double": "x * 2", "clip": "least(100, greatest(0, x * 3 + 7))"}


def quote(path):
    return "'" + str(path).replace("'", "''") + "'"


def query(sql, error=None):
    p = subprocess.run(
        [DUCK, "-no-init", "-batch", "-unsigned", "-bail", "-csv", "-noheader"],
        cwd=ROOT,
        input=f"LOAD {quote(EXT)};\n{sql}\n",
        text=True,
        capture_output=True,
        timeout=120,
    )
    if error:
        assert p.returncode != 0 and error in p.stderr, (sql, p.stderr)
    else:
        assert p.returncode == 0, (sql[:512], p.stderr[-1024:])
    return p.stdout.strip().splitlines(), p.stderr


def build_case(work, name, expression):
    source = (ASSETS / "double.ron").read_text()
    source = source.replace('Mul(Var("x"), Const(Int64(2)))', expression)
    ron = Path(work, name + ".ron")
    artifact = ron.with_suffix(".l2ir")
    ron.write_text(source)
    subprocess.run(
        [CLI, "convert", ron, artifact], stdout=subprocess.DEVNULL, check=True
    )
    return quote(artifact)


def check(bench):
    with tempfile.TemporaryDirectory() as work:
        branch = build_case(
            work,
            "branch",
            'Sub(Mul(Var("x"), Var("x")), Sub(Const(Int64(20)), Var("x")))',
        )
        identity = build_case(work, "identity", 'Var("x")')
        # Filtered, nullable values, multiple chunks, tail and two different branches.
        checks = [
            ("loom_apply('assets/udf/double.l2ir', x)", "x * 2"),
            (
                "loom_apply('assets/udf/clip.l2ir', x)",
                "CASE WHEN x IS NOT NULL THEN " + SQL["clip"] + " END",
            ),
            ("branch_score(x)", "x*x-(20-x)"),
            (f"loom_apply({identity}, x)", "x"),
        ]
        if bench:
            checks += [
                ("loom_native_double(x)", checks[0][1]),
                ("loom_native_clip(x)", checks[1][1]),
            ]
        comparisons = " OR ".join(
            f"({lhs} IS DISTINCT FROM ({rhs}))" for lhs, rhs in checks
        )
        rows, _ = query(f"""
            SET threads=4;
            CREATE TEMP MACRO branch_score(v) AS loom_apply({branch}, v);
            CREATE TEMP TABLE vals AS SELECT i, CASE WHEN i%11<>0 THEN i%201-100 END AS x
              FROM range(500003) t(i);
            SELECT count(*), count(*) FILTER (WHERE {comparisons}) FROM vals WHERE i%5<>0;
            SELECT loom_apply('assets/udf/double.l2ir',-12),
                   loom_apply('assets/udf/clip.l2ir',NULL::BIGINT) IS NULL,
                   loom_apply('assets/udf/double.l2ir',-4611686018427387904::BIGINT);
        """)
        assert rows == ["400002,0", "-24,true,-9223372036854775808"], rows
        print(
            "PASS 400002 filtered rows per expression, macro, NULLs, signed limits and constants"
        )

        swap = quote(Path(work, "swap.l2ir"))
        rows, _ = query(f"""
            COPY (SELECT content FROM read_blob('assets/udf/double.l2ir')) TO {swap} (FORMAT BLOB);
            PREPARE old AS SELECT loom_apply({swap},i) FROM range(3,4) t(i);
            EXECUTE old;
            COPY (SELECT content FROM read_blob('assets/udf/clip.l2ir')) TO {swap} (FORMAT BLOB);
            EXECUTE old;
            SELECT loom_apply({swap},3);
        """)
        assert rows == ["6", "6", "16"], rows
        print(
            "PASS prepared statement pins verified IR, a fresh bind sees replacement bytes"
        )

        bad = Path(work, "bad.l2ir")
        bad.write_bytes((ASSETS / "double.l2ir").read_bytes() + b"junk")
        query(f"SELECT loom_apply({quote(bad)},1);", "rejected IR")
        query("SELECT loom_apply('assets/quickstart.l2ir',1);", "rejected IR")
        query(
            "SELECT loom_apply(p,i) FROM (VALUES ('assets/udf/double.l2ir',1)) t(p,i);",
            "constant IR path",
        )
        query(
            "SELECT loom_apply('assets/udf/double.l2ir',i) FROM (VALUES (9223372036854775807::BIGINT)) t(i);",
            "BIGINT overflow",
        )
        query(
            "SELECT loom_apply('assets/udf/clip.l2ir',9223372036854775807::BIGINT);",
            "BIGINT overflow",
        )
        query(
            """SELECT loom_apply('assets/udf/double.l2ir',1);
              SET enable_external_access=false;
              SELECT loom_apply('assets/udf/double.l2ir',1);""",
            "Permission Error",
        )
        print(
            "PASS wrong profile, trailing bytes, varying path, overflow and denied file access"
        )


def profiles(raw):
    decoder = json.JSONDecoder()
    raw = raw.strip()
    while raw:
        data, end = decoder.raw_decode(raw)
        yield data
        raw = raw[end:].strip()


def projection(node):
    if node.get("operator_type") == "PROJECTION":
        return node["operator_timing"]
    return sum(projection(child) for child in node["children"])


def benchmark(args, version):
    queries = {}
    for name, expr in SQL.items():
        for kind, body in [
            ("loom", f"loom_apply('assets/udf/{name}.l2ir',x)"),
            ("cpp", f"loom_native_{name}(x)"),
            ("sql", expr),
        ]:
            queries[f"{name}_{kind}"] = f"SELECT sum({body}) FROM amounts"
    commands = [
        f"SET threads={args.threads};",
        f"CREATE TEMP TABLE amounts AS SELECT (hash(i)%201)::BIGINT-100 x FROM range({args.rows}) t(i);",
        "PRAGMA enable_profiling='json';",
    ]
    keys = list(queries)
    order = []
    # First query includes parsing and binding. Prepared statements reuse plans.
    for key, sql in queries.items():
        commands.append(sql + ";")
        order.append(key)
    for key, sql in queries.items():
        commands.append(f"PREPARE {key} AS {sql};")
    for i in range(args.rounds + 2):
        offset = i % len(keys)
        for key in keys[offset:] + keys[:offset]:
            commands.append(f"EXECUTE {key};")
            order.append(key)
    commands.append("PRAGMA disable_profiling;")
    values, raw = query("\n".join(commands))
    reports = list(profiles(raw))
    assert len(values) == len(reports) == len(order), (
        len(values),
        len(reports),
        len(order),
    )
    checksums = {}
    samples = defaultdict(list)
    for key, value, report in zip(order, values, reports):
        name = key.split("_")[0]
        assert checksums.setdefault(name, value) == value, (key, value)
        assert report["cumulative_rows_scanned"] >= args.rows, report["query_name"]
        samples[key].append(
            {
                "query_ms": report["latency"] * 1000,
                "projection_ms": projection(report) * 1000,
            }
        )
    summary = {}
    print("query                first ms   hot median ms   projection ms     vs C++")
    for key in keys:
        data = samples[key]
        summary[key] = {
            "first_ms": data[0]["query_ms"],
            **{
                field: statistics.median(row[field] for row in data[3:])
                for field in data[0]
            },
        }
    for key, record in summary.items():
        ratio = record["query_ms"] / summary[key.split("_")[0] + "_cpp"]["query_ms"]
        print(
            f"{key:19} {record['first_ms']:9.3f} {record['query_ms']:15.3f} {record['projection_ms']:15.3f} {ratio:9.2f}x"
        )
    if args.json:
        args.json.write_text(
            json.dumps(
                dict(
                    duckdb=version,
                    platform=platform.platform(),
                    rows=args.rows,
                    threads=args.threads,
                    rounds=args.rounds,
                    checksums=checksums,
                    summary=summary,
                    samples_including_first_and_two_warmups=samples,
                ),
                indent=2,
            )
            + "\n"
        )


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Run without -O to enable assertions")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--bench", action="store_true", help="use the separate LOOM_UDF_BENCHMARK build"
    )
    parser.add_argument("--rows", type=int, default=10_000_000)
    parser.add_argument("--threads", type=int, default=1)
    parser.add_argument("--rounds", type=int, default=18)
    parser.add_argument("--json", type=Path)
    args = parser.parse_args()
    if min(args.rows, args.threads, args.rounds) < 1:
        parser.error("rows, threads and rounds must be positive")
    if args.bench:
        EXT = ROOT / "target/udf-bench/loom.duckdb_extension"
    version = subprocess.check_output([DUCK, "--version"], text=True).strip()
    print(version)
    check(args.bench)
    if args.bench:
        benchmark(args, version)
