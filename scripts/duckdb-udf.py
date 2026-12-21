"""Differential-test the unified L2S1 JIT UDF and its no-JIT error on DuckDB v1.5.3."""

import argparse
from collections import defaultdict
from importlib.util import find_spec
import json
import math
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


def check_qwen35_projection():
    import struct

    def tensor(name):
        data = (ROOT / f"target/qwen35/{name}.bf16").read_bytes()
        return [struct.unpack("<f", b"\0\0" + word)[0]
                for (word,) in struct.iter_unpack("2s", data)]

    sql = (ROOT / "scripts/duckdb-qwen35.sql").read_text()
    rows, _ = query(sql.split("LOAD 'target/udf-jit/loom.duckdb_extension';", 1)[1])
    assert rows[:2] == ["rms_scale,LOOM_L2S1_JIT", "qwen_product,LOOM_L2S1_JIT"] and len(rows) == 18, rows
    x, w = tensor("embedding0"), tensor("in_proj_a")
    gamma = tensor("norm")
    assert len(x) == len(gamma) == 1024 and len(w) == 16 * len(x)
    rms = math.sqrt(math.fsum(a*a for a in x) / len(x) + 1e-6)
    x = [a / rms * (1 + g) for a, g in zip(x, gamma)]
    errors = []
    for i, row in enumerate(rows[2:]):
        channel, actual = row.split(",")
        assert int(channel) == i
        expected = math.fsum(a * w[i * len(x) + j] for j, a in enumerate(x))
        errors.append(abs(float(actual) - expected))
    assert all(error <= 1e-14 for error in errors), errors
    print("PASS Qwen3.5-0.8B in_proj_a, 16 outputs, max absolute error", max(errors))


def check_tensor_functions():
    rows, _ = query("""
        SELECT loom_matvec([1,2,3,4,5,6],[2,-1,3]);
        SELECT count(*) FROM range(10003) r(i) WHERE i%5<>0 AND
            loom_matvec([i,1,2,i],[2,3]) IS DISTINCT FROM [i*2+3,4+i*3]::DOUBLE[];
        SELECT loom_conv([1,2,3,4],[0]), loom_swiglu([0,0],[1,2]);
        SELECT list_sum(loom_rope(repeat([0.0],256),repeat([0.0],257))),
               list_sum(loom_rms([0,0],[1,1]));
        SELECT list_sum(loom_attention(repeat([0.0],512),
               list_concat(repeat([0.0],256),repeat([2.0],256))));
        SELECT len(loom_delta(repeat([0.0],644), repeat([0.0],257)));
    """)
    assert rows == ['"[9.0, 21.0]"', "0", '0.0,"[0.0, 0.0]"',
                    "0.0,0.0", "256.0", "385"], rows
    rows, _ = query("""
        SELECT typeof(loom_matvec_f32([1],[1])), typeof(loom_matvec_bf16([1],[1])),
               loom_matvec_f32([1.00390625],[1])[1] = 1.00390625::FLOAT,
               loom_matvec_bf16([1.00390625,1.01171875],[1]) = [1,1.015625]::FLOAT[];
        SELECT count(*) FROM range(10003) r(i) WHERE i%5<>0 AND (
            loom_matvec_f32([i,1,2,i,3],[1,1,1,1,1]) IS DISTINCT FROM [2*i+6]::FLOAT[]
            OR loom_matvec_bf16([i%31,1,2,i%31],[2,3]) IS DISTINCT FROM
                [2*(i%31)+3,4+3*(i%31)]::FLOAT[]);
    """)
    assert rows == ["FLOAT[],FLOAT[],true,true", "0"], rows
    for expr, reason in [
        ("loom_matvec_bf16([1,NULL],[1,2])", "NULL tensor element"),
        ("loom_matvec_f32(['NaN'::FLOAT],[1])", "invalid numeric input"),
        ("loom_matvec_bf16([1,2],[1,2,3])", "tensor shape"),
        ("loom_matvec([1,2],[1,2,3])", "tensor shape"),
        ("loom_matvec([1,NULL],[1,2])", "NULL tensor element"),
        ("loom_matvec(NULL::DOUBLE[],[1])", "non-null lists"),
        ("loom_matvec(['NaN'::DOUBLE],[1])", "invalid numeric input"),
        ("loom_attention(repeat([0.0],512),repeat([0.0],513))", "tensor shape"),
        ("loom_conv([0,1,2,3],[]::DOUBLE[])", "tensor length"),
    ]:
        query(f"SELECT {expr};", reason)
    print("PASS L2S1 tensor JIT, multi-row tiles, filtered chunks and rejected inputs")


def check_numeric_definition(jit):
    affine = "CREATE FUNCTION affine(x FLOAT, w FLOAT, b FLOAT) AS x*w+b USING LOOM;"
    if not jit:
        query(affine, "backend_unavailable")
        return
    signature = ", ".join(f"x{i} BIGINT" for i in range(16))
    arguments = ", ".join(str(i) for i in range(16))
    rows, _ = query(f"""
        SET threads=4;
        SET enable_external_access=false;
        {affine}
        CREATE FUNCTION score3(x BIGINT, w BIGINT, b BIGINT)
            AS least(100, greatest(0,x*w+b)) USING LOOM;
        CREATE FUNCTION inner2(a DOUBLE, b DOUBLE, c DOUBLE, d DOUBLE)
            AS a*c+b*d USING LOOM;
        CREATE FUNCTION edges16({signature}) AS x15-x0 USING LOOM;
        SELECT edges16({arguments}), score3(3,3,7),
               score3(9223372036854775807, 2, NULL) IS NULL,
               affine(0.5,-3,2.5), inner2(0.25,-2.125,1.5,4);
        CREATE TEMP TABLE vals AS
            SELECT i, CASE WHEN i%11<>0 THEN i%201-100 END x,
                   CASE WHEN i%7<>0 THEN i%9-4 END w,
                   CASE WHEN i%13<>0 THEN i%17 END b
            FROM range(500003) t(i);
        SELECT count(*), count(*) FILTER (WHERE
            score3(x,w,b) IS DISTINCT FROM CASE WHEN x*w+b IS NOT NULL
                THEN least(100,greatest(0,x*w+b)) END OR
            affine(x,w,b) IS DISTINCT FROM (x*w+b)::FLOAT OR
            inner2(x,b,w,0.25) IS DISTINCT FROM (x*w+b*0.25)::DOUBLE)
        FROM vals WHERE i%5<>0;
    """)
    assert rows == [f"{name},LOOM_L2S1_JIT" for name in
                    ("affine", "score3", "inner2", "edges16")] + [
                        "15,16,true,1.0,-8.125", "400002,0"], rows
    query(f"CREATE FUNCTION bad({signature}, x16 BIGINT) AS x0 USING LOOM;", "USING LOOM")
    query("CREATE FUNCTION bad(x BIGINT, X BIGINT) AS x USING LOOM;", "Parser Error")
    query("CREATE FUNCTION prod2(x BIGINT, w BIGINT) AS x*w USING LOOM;\n"
          "SELECT prod2(9223372036854775807,2);", "BIGINT overflow")
    for dtype, large in [("FLOAT", "1e38"), ("DOUBLE", "1e308")]:
        create = (f"CREATE FUNCTION clipped(x {dtype}, w {dtype}) "
                  "AS least(1.25,greatest(0.25,x*w)) USING LOOM;\n")
        rows, _ = query(create + "SELECT clipped(-1,2), clipped(0.25,2), clipped(1,2);")
        assert rows[-1] == "0.25,0.5,1.25", rows
        for value in ("'NaN'", "'Infinity'", large):
            query(create + f"SELECT clipped({value}::{dtype},8);", "non-finite")
    print("PASS 1..16 numeric arguments, 400002 filtered rows, NULLs, shape and overflow")

    demo = (ROOT / "scripts/duckdb-attention.sql").read_text()
    rows, _ = query(demo)
    assert rows[:2] == ["dot4,LOOM_L2S1_JIT", "weighted_value,LOOM_L2S1_JIT"], rows
    # Independent closed form for logits [2, 3] and scalar values [10, 20].
    assert math.isclose(float(rows[2]), (10 + 20 * math.e) / (1 + math.e),
                        rel_tol=1e-14), rows
    print("PASS synthetic attention with SQL softmax and two JIT scalars")


def check_sql_definition(jit):
    check_numeric_definition(jit)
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
    case = """CASE WHEN x <= 0 AND y <> 2 THEN 7
                   WHEN x >= 3 OR y < 0 THEN x - y
                   WHEN x = 1 AND y > 0 THEN y ELSE x END"""
    rows, _ = query(f"""
        CREATE FUNCTION choose_int(x BIGINT, y BIGINT) AS {case} USING LOOM;
        WITH inputs AS (SELECT i%17-7 x, i%23-8 y FROM range(10003) t(i))
        SELECT count(*) FROM inputs WHERE choose_int(x,y) IS DISTINCT FROM {case};
        SELECT choose_int(NULL,2) IS NULL, choose_int(5,NULL) IS NULL;
        CREATE FUNCTION guarded(x BIGINT) AS CASE WHEN x=9223372036854775807
            THEN x ELSE x+1 END USING LOOM;
        SELECT guarded(9223372036854775807);
    """)
    assert rows == ["choose_int,LOOM_L2S1_JIT", "0", "true,true",
                    "guarded,LOOM_L2S1_JIT", "9223372036854775807"], rows
    query("CREATE FUNCTION inc(x BIGINT) AS CASE WHEN x>0 THEN x+1 ELSE x END USING LOOM;\n"
          "SELECT inc(9223372036854775807);", "BIGINT overflow")
    for signature, body in [
        ("x INTEGER", "x+1"), ("x BIGINT, y DOUBLE", "x+y"),
        ("x BIGINT", "x/2"), ("x BIGINT", "x + y"),
        ("x BIGINT", "(SELECT 1)"), ("x BIGINT", "random()"),
        ("x BIGINT", "CASE WHEN x>0 THEN x END"),
        ("x BIGINT", "CASE WHEN x THEN 1 ELSE 0 END"),
        ("x BIGINT", "CASE WHEN x=1 THEN 0 ELSE random() END"),
        ("x BIGINT", "CASE WHEN " + " AND ".join(["x=0"] * 9) + " THEN 0 ELSE 1 END"),
        ("x BIGINT", "x=1"),
        ("x DOUBLE", "CASE WHEN x=1 THEN x ELSE 0 END"),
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
    parser.add_argument("--qwen35", action="store_true", help="also check the optional Qwen3.5-0.8B slices")
    args = parser.parse_args()
    if args.qwen35 and not args.jit:
        parser.error("--qwen35 requires --jit")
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
            check_tensor_functions()
            if args.qwen35:
                check_qwen35_projection()
            check(args.bench, "loom_apply", fixtures)
            check(args.bench, "loom_apply_jit", fixtures)
            check_alias_differential()
            check_jit_cache(fixtures, "loom_apply")
            check_jit_cache(fixtures, "loom_apply_jit")
        else:
            check_backend_unavailable()
    if args.bench:
        benchmark(args, version)
