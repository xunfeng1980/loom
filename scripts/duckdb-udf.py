"""Differential-test the unified L2S1 JIT UDF and its no-JIT error on DuckDB v1.5.3."""

import argparse
from collections import defaultdict
from importlib.util import find_spec
import json
import os
from pathlib import Path
import platform
import shutil
import statistics
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]
DUCK = os.getenv("DUCKDB_CLI") or (
    ROOT / ".tools/duckdb" if (ROOT / ".tools/duckdb").exists() else "duckdb"
)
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


def generate_cases(directory):
    # Use installed bindings in CI or the producer's isolated, pinned uv environment.
    if find_spec("substrait") is not None:
        runner = [sys.executable]
    elif shutil.which("uv"):
        runner = ["uv", "run"]
    else:
        raise SystemExit(
            "Install substrait-protobuf==0.110.0 or uv to generate test cases"
        )
    subprocess.run(
        [*runner, ROOT / "scripts/substrait-udf.py", "--test-dir", directory],
        check=True,
    )


def check(bench, function, fixtures):
    print("Checking", function)
    with tempfile.TemporaryDirectory() as work:
        branch = quote(fixtures / "branch.substrait")
        identity = quote(fixtures / "identity.substrait")
        # Filtered, nullable values, multiple chunks, tail and two different branches.
        clip_sql = "CASE WHEN x IS NOT NULL THEN " + SQL["clip"] + " END"
        checks = [
            (f"{function}('assets/udf/double.substrait', x)", "x * 2"),
            (f"{function}('assets/udf/clip.substrait', x)", clip_sql),
            ("branch_score(x)", "x*x-(20-x)"),
            (f"{function}({identity}, x)", "x"),
        ]
        if bench:
            checks += [
                ("loom_native_double(x)", checks[0][1]),
                ("loom_native_clip(x)", clip_sql),
            ]
        comparisons = " OR ".join(
            f"({lhs} IS DISTINCT FROM ({rhs}))" for lhs, rhs in checks
        )
        rows, _ = query(f"""
            SET threads=4;
            CREATE TEMP MACRO branch_score(v) AS {function}({branch}, v);
            CREATE TEMP TABLE vals AS SELECT i, CASE WHEN i%11<>0 THEN i%201-100 END AS x
              FROM range(500003) t(i);
            SELECT count(*), count(*) - count(x), count(*) FILTER (WHERE {comparisons})
              FROM vals WHERE i%5<>0;
            SELECT {function}('assets/udf/double.substrait',-12),
                   {function}('assets/udf/clip.substrait',NULL::BIGINT) IS NULL,
                   {function}('assets/udf/double.substrait',-4611686018427387904::BIGINT);
        """)
        assert rows == ["400002,36364,0", "-24,true,-9223372036854775808"], rows
        print(
            "PASS Substrait, 400002 filtered rows, 36364 NULLs, macro, limits and constants"
        )

        swap = quote(Path(work, "swap.substrait"))
        rows, _ = query(f"""
            COPY (SELECT content FROM read_blob('assets/udf/double.substrait')) TO {swap} (FORMAT BLOB);
            PREPARE old AS SELECT {function}({swap},i) FROM range(3,4) t(i);
            EXECUTE old;
            COPY (SELECT content FROM read_blob('assets/udf/clip.substrait')) TO {swap} (FORMAT BLOB);
            EXECUTE old;
            SELECT {function}({swap},3);
        """)
        assert rows == ["6", "6", "16"], rows
        print(
            "PASS prepared statement pins verified IR, a fresh bind sees replacement bytes"
        )

        bad = Path(work, "bad.substrait")
        bad.write_bytes((ASSETS / "double.substrait").read_bytes() + b"junk")
        query(f"SELECT {function}({quote(bad)},1);", "rejected IR")
        proto = (ASSETS / "clip.substrait").read_bytes()
        bad.write_bytes(proto.replace(b"ERROR", b"WRONG"))
        query(f"SELECT {function}({quote(bad)},1);", "rejected IR")
        query(f"SELECT {function}('assets/quickstart.substrait',1);", "rejected IR")
        query(
            f"SELECT {function}(p,i) FROM (VALUES ('assets/udf/double.substrait',1)) t(p,i);",
            "constant IR path",
        )
        query(
            f"SELECT {function}('assets/udf/double.substrait',i) FROM (VALUES (9223372036854775807::BIGINT)) t(i);",
            "BIGINT overflow",
        )
        # The second input fits the multiply but overflows on the add.
        for x in (9223372036854775807, 3074457345618258602):
            query(
                f"SELECT {function}('assets/udf/clip.substrait',{x}::BIGINT);",
                "BIGINT overflow",
            )
        query(
            f"""SELECT {function}('assets/udf/double.substrait',1);
              SET enable_external_access=false;
              SELECT {function}('assets/udf/double.substrait',1);""",
            "Permission Error",
        )
        print(
            "PASS invalid protobuf and options, trailing bytes, varying path, overflow and denied file access"
        )
        plus = quote(fixtures / "plus.substrait")
        negate = quote(fixtures / "negate.substrait")
        query(
            f"SELECT {function}({plus}, 9223372036854775807::BIGINT);",
            "BIGINT overflow",
        )
        query(
            f"SELECT {function}({negate}, '-9223372036854775808'::BIGINT);",
            "BIGINT overflow",
        )
        rows, _ = query(f"""
            CREATE TEMP TABLE edges AS SELECT i, CASE i%3
                WHEN 0 THEN 9223372036854775807::BIGINT WHEN 1 THEN -4 ELSE NULL END AS v
                FROM range(9000) AS t(i);
            SELECT sum({function}({plus},v)) FROM edges WHERE i%3<>0;
        """)
        assert rows == ["-9000"], rows
        print("PASS checked add and subtract, skipped overflow on unselected rows")


def check_backend_unavailable():
    for function in ("loom_apply", "loom_apply_jit"):
        query(
            f"SELECT {function}('assets/udf/double.substrait',1);",
            "backend_unavailable: LOOM_L2S1_JIT",
        )
    query(
        "CALL loom_register('unavailable', 'assets/udf/double.substrait');",
        "backend_unavailable: LOOM_L2S1_JIT",
    )
    print("PASS no-JIT build reports backend_unavailable for UDF aliases and registration")


def check_alias_differential():
    rows, _ = query("""
        CREATE TEMP TABLE vals AS
        SELECT i, CASE WHEN i%11<>0 THEN i%201-100 END AS x FROM range(500003) t(i);
        SELECT count(*) FROM vals WHERE i%5<>0 AND (
            loom_apply('assets/udf/double.substrait',x) IS DISTINCT FROM
                loom_apply_jit('assets/udf/double.substrait',x) OR
            loom_apply('assets/udf/clip.substrait',x) IS DISTINCT FROM
                loom_apply_jit('assets/udf/clip.substrait',x));
    """)
    assert rows == ["0"], rows
    print("PASS loom_apply and loom_apply_jit execute identically through LOOM_L2S1_JIT")


def check_sql_definition(jit):
    create = f"CREATE FUNCTION score(x BIGINT) AS {SQL['clip']} USING LOOM;"
    if not jit:
        query(create, "backend_unavailable")
        return
    rows, _ = query(f"""
        SET threads=4;
        SET enable_external_access=false;
        BEGIN;
        {create}
        SELECT score(3);
        ROLLBACK;
        SELECT count(*) FROM duckdb_functions() WHERE function_name='score';
        {create}
        CREATE FUNCTION bonus(v BIGINT) AS v * v - 5 USING LOOM;
        SELECT function_type, database_name, return_type
        FROM duckdb_functions() WHERE function_name='score';
        SELECT score(-5), score(3), score(100), score(NULL::BIGINT) IS NULL, bonus(5);
        WITH vals AS (SELECT i, CASE WHEN i%11<>0 THEN i%201-100 END AS x
                      FROM range(500003) t(i))
        SELECT count(*) FROM vals WHERE i%5<>0 AND
            (score(x) IS DISTINCT FROM CASE WHEN x IS NOT NULL THEN {SQL['clip']} END
             OR bonus(x) IS DISTINCT FROM x*x-5);
    """)
    registered = "score,LOOM_L2S1_JIT"
    assert rows == [registered, "16", "0", registered, "bonus,LOOM_L2S1_JIT",
                    "scalar,temp,BIGINT", "0,16,100,true,20", "0"], rows
    query(create + "\n" + create, "already exists")
    query(create + "\nSELECT score(9223372036854775807);", "BIGINT overflow")
    query("CREATE FUNCTION abs(x BIGINT) AS x USING LOOM;", "already exists")
    for signature, body in [
        ("x INTEGER", "x+1"), ("x BIGINT, y BIGINT", "x+y"),
        ("x BIGINT", "x/2"), ("x BIGINT", "x + y"),
        ("x BIGINT", "(SELECT 1)"), ("x BIGINT", "random()"),
        ("x BIGINT", "7"), ("x BIGINT", "x" + "+1"*17),
    ]:
        query(f"CREATE FUNCTION bad({signature}) AS {body} USING LOOM;", "USING LOOM")
    query("SELECT score(1);", "does not exist")
    print("PASS SQL-defined JIT scalars, isolation, rollback, NULLs, overflow and rejection")


def check_jit_cache(fixtures, function):
    commands = [
        f"PREPARE pinned AS SELECT sum({function}('assets/udf/double.substrait',i)) FROM range(10) t(i);",
        "EXECUTE pinned;",
    ]
    for k in range(32):
        path = quote(fixtures / f"add{k}.substrait")
        commands.append(f"SELECT sum({function}({path},i)) FROM range(10) t(i);")
    commands.append("EXECUTE pinned;")
    rows, _ = query("\n".join(commands))
    assert rows == ["90"] + [str(45 + k * 10) for k in range(32)] + ["90"], rows
    print(f"PASS {function} bound JIT code survives eviction after 33 distinct programs")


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


def benchmark_cases(args):
    cases = {}
    for name, expr in SQL.items():
        if args.case and name != args.case:
            continue
        # Start with the JIT so its first bind includes LLVM initialization.
        if args.jit:
            cases[f"{name}_substrait_jit"] = (
                f"loom_apply_jit('assets/udf/{name}.substrait',x)"
            )
        cases[f"{name}_cpp"] = f"loom_native_{name}(x)"
        cases[f"{name}_sql"] = expr
    return cases


def benchmark(args, version):
    queries = {
        key: f"SELECT sum({body}) FROM amounts"
        for key, body in benchmark_cases(args).items()
    }
    commands = [
        f"SET threads={args.threads};",
        f"CREATE TEMP TABLE amounts AS SELECT (hash(i)%201)::BIGINT-100 x FROM range({args.rows}) t(i);",
        "PRAGMA profiling_mode='detailed';",
        "PRAGMA enable_profiling='json';",
    ]
    keys = list(queries)
    order = []
    # Two direct queries expose cache miss and rebind time before preparation.
    for _ in range(2):
        for key, sql in queries.items():
            commands.append(sql + ";")
            order.append(key)
    commands.append("PRAGMA profiling_mode='standard';")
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
        sample = {
            "query_ms": report["latency"] * 1000,
            "projection_ms": projection(report) * 1000,
        }
        if len(samples[key]) < 2:
            sample["binding_ms"] = report["planner_binding"] * 1000
        samples[key].append(sample)
    summary = {}
    print(
        "query                first ms  first bind ms  rebind ms   hot median ms   projection ms     vs C++"
    )
    for key in keys:
        data = samples[key]
        summary[key] = {
            "first_ms": data[0]["query_ms"],
            "first_bind_ms": data[0]["binding_ms"],
            "rebind_ms": data[1]["binding_ms"],
            **{
                field: statistics.median(row[field] for row in data[4:])
                for field in ("query_ms", "projection_ms")
            },
        }
    for key, record in summary.items():
        ratio = record["query_ms"] / summary[key.split("_")[0] + "_cpp"]["query_ms"]
        print(
            f"{key:19} {record['first_ms']:9.3f} {record['first_bind_ms']:14.3f}"
            f" {record['rebind_ms']:10.3f} {record['query_ms']:15.3f}"
            f" {record['projection_ms']:15.3f} {ratio:9.2f}x"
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
                    samples_including_first_rebind_and_two_warmups=samples,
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
        "--bench", action="store_true", help="include the separate LOOM_UDF_BENCHMARK controls"
    )
    parser.add_argument(
        "--jit", action="store_true", help="exercise the LLVM build in target/udf-jit"
    )
    parser.add_argument(
        "--extension", type=Path, help="override the DuckDB extension path"
    )
    parser.add_argument(
        "--case", choices=SQL, help="time a single UDF in a fresh DuckDB session"
    )
    # Keep the previous clip benchmark command working.
    parser.add_argument(
        "--substrait",
        dest="case",
        action="store_const",
        const="clip",
        help=argparse.SUPPRESS,
    )
    parser.add_argument("--rows", type=int, default=10_000_000)
    parser.add_argument("--threads", type=int, default=1)
    parser.add_argument("--rounds", type=int, default=18)
    parser.add_argument("--json", type=Path)
    args = parser.parse_args()
    if args.case and not args.bench:
        parser.error("--case requires --bench")
    if args.bench and not args.jit:
        parser.error("--bench requires --jit")
    if min(args.rows, args.threads, args.rounds) < 1:
        parser.error("rows, threads and rounds must be positive")
    if args.jit:
        EXT = ROOT / "target/udf-jit/loom.duckdb_extension"
    if args.extension:
        EXT = args.extension
    version = subprocess.check_output([DUCK, "--version"], text=True).strip()
    print(version)
    with tempfile.TemporaryDirectory() as directory:
        fixtures = Path(directory)
        generate_cases(fixtures)
        check_sql_definition(args.jit)
        if args.jit:
            check(args.bench, "loom_apply", fixtures)
            check(args.bench, "loom_apply_jit", fixtures)
            check_alias_differential()
            check_jit_cache(fixtures, "loom_apply")
            check_jit_cache(fixtures, "loom_apply_jit")
        else:
            check_backend_unavailable()
    if args.bench:
        benchmark(args, version)
