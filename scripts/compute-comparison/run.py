"""Four in-memory variants, one synthetic fixture. See docs/compute-comparison.md."""

import argparse
import hashlib
import json
import os
import platform
import random
import statistics
import struct
import subprocess
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
BIN = ROOT / os.environ.get("CARGO_TARGET_DIR", "target") / "release"
LOOM = BIN / "loom"
RUNTIME = BIN / "loom-runtime"
HOST = BIN / "examples/compute_comparison"
NODE = ["node", HERE / "wasm.cjs"]
CC = [os.environ.get("CLANG", "clang"), "-O3", "-std=c11"]
WASM = [
    "--target=wasm32",
    "-msimd128",
    "-nostdlib",
    (
        "-Wl,--no-entry,--export-memory,--export=input,--export=compute,"
        "--initial-memory=8519680,--max-memory=8519680"
    ),
]
GRANT = [
    "--allow-capabilities",
    "decode,compare,aggregate",
    "--allow-functions",
    "count:,gte:any_any,sum:i32",
]
RECORD = struct.Struct("<ii")
LIMIT = 8 << 20
SEED = 20261221


def run(args, failure=None):
    p = subprocess.run(args, text=True, capture_output=True, check=False, timeout=30)
    if failure is not None:
        assert p.returncode > 0 and not p.stdout and failure in p.stderr, (args, p)
        return failure
    if p.returncode:
        raise RuntimeError(f"{args}: {p.stderr}")
    return p.stdout.strip()


def compile_plan(work, name, sql, schema=HERE / "record.ksy"):
    plan = work / (name + ".substrait")
    source = work / (name + ".sql")
    source.write_text(sql)
    run([LOOM, "compile", source, "--schema", schema, "-o", plan])
    return plan


def build(work, name, sql, define=None):
    native, wasm = work / (name + ".native"), work / (name + ".wasm")
    cmd = [*CC, *([f"-D{define}"] if define else []), HERE / "kernel.c"]
    run([*cmd, HERE / "native.c", "-o", native])
    run([*cmd, *WASM, "-o", wasm])
    plan = compile_plan(work, name, sql)
    return {
        "native": [native],
        "wasm": [*NODE, wasm],
        "loom": [HOST, "baseline", plan],
        "semantic": [HOST, "semantic", plan],
    }


def fixture(path, records):
    with path.open("wb") as f:
        for pair in records:
            f.write(RECORD.pack(*pair))
    return path


def oracle(path):
    selected = [v for _, v in RECORD.iter_unpack(path.read_bytes()) if v >= 20]
    return [len(selected), sum(selected) if selected else None]


def measure(cmd, path, repeats, expected):
    output = json.loads(run([*cmd, path, str(repeats)]))
    assert output["row"] == expected, (cmd, output, expected)
    assert len(output["warm_ns"]) == repeats
    if cmd[0] == HOST:
        assert output["auth_ns"] > 0
    return output


def verify(work, base, sql):
    # Exactly one row qualifies. Even a single aggregate can then identify that row.
    one = fixture(work / "one.bin", [(7, 19), (4242, 20)])
    missing = work / "missing.bin"
    variants = {
        "baseline": (base, [1, 20]),
        "private": (
            build(
                work,
                "private",
                sql.replace("sum(reading)", "sum(private_id)"),
                "PRIVATE_SUM=1",
            ),
            [1, 4242],
        ),
        "threshold": (
            build(work, "threshold", sql.replace(">= 20", ">= 21"), "THRESHOLD=21"),
            [0, None],
        ),
        "raw": (
            build(
                work,
                "raw",
                "SELECT private_id AS samples, reading AS total FROM sensor WHERE reading >= 20;",
                "ONE_ROW=1",
            ),
            [4242, 20],
        ),
    }
    denials = {
        "private": "input column denied",
        "raw": "aggregate policy requires a global aggregate",
    }
    cases = {}
    for name, (hosts, expected) in variants.items():
        # Verify before touching the data. No metadata from the input path exists.
        plan = hosts["loom"][-1]
        run([RUNTIME, "verify", plan, "--input", missing, *GRANT])
        info = json.loads(run([RUNTIME, "inspect", plan]))
        abi = json.loads(run([*hosts["wasm"], "--inspect"]))
        assert abi["growth"] == "denied" and abi["memory_bytes"] == 8519680
        if name != "baseline":
            assert abi == cases["baseline"]["wasm_interface"]
            assert info["hash"] != cases["baseline"]["loom"]["hash"]
            if name != "raw":
                assert info["requirements"] == cases["baseline"]["loom"]["requirements"]
        denial = denials.get(name)
        if denial:
            run([*hosts["semantic"], missing, "1"], denial)
        checks = {
            k: measure(v, one, 1, expected)
            for k, v in hosts.items()
            if k != "semantic" or not denial
        }
        column_denial = checks["loom"]["reading_only_grant_denial"]
        assert "untrusted physical schema" in column_denial
        cases[name] = {
            "row": expected,
            "loom": info,
            "wasm_interface": abi,
            "loom_column_denial": column_denial,
            "semantic_denial": denial,
        }
        print(
            f"{name:10} {expected}, Loom hash {info['hash'][:12]}, semantic: {denial or 'allowed'}"
        )

    more = fixture(
        work / "edge.bin",
        [
            (-3, -(1 << 31)),
            (0, -1),
            (4, 19),
            (8, 20),
            (92, 21),
            (200, (1 << 31) - 1),
            (201, (1 << 31) - 1),
        ],
    )
    for path in (
        more,
        fixture(work / "empty.bin", []),
        fixture(work / "none.bin", [(1, 19), (2, -1)]),
    ):
        for cmd in base.values():
            measure(cmd, path, 1, oracle(path))

    truncated, too_big = work / "partial.bin", work / "oversized.bin"
    truncated.write_bytes(more.read_bytes()[:-1])
    with too_big.open("wb") as f:
        f.truncate(LIMIT + RECORD.size)
    for cmd in base.values():
        run([*cmd, truncated, "1"], "truncated record")
        run([*cmd, too_big, "1"], "input exceeds 8 MiB")

    plan = base["loom"][-1]
    run([HOST, "unknown", plan, missing, "1"], "unknown policy mode")
    run([*base["semantic"], missing, "1"], "NotFound")
    raw = variants["raw"][0]["loom"][-1]
    malformed = work / "broken"
    malformed.write_bytes(plan.read_bytes()[:5])
    run([RUNTIME, "run", malformed, "--input", missing], "invalid_protobuf")
    malformed.write_bytes(base["wasm"][-1].read_bytes()[:5])
    run([*NODE, malformed, missing, "1"], "WebAssembly.Module")
    # A valid module that asks for an extra host function must also be refused.
    extra = work / "import.c"
    extra.write_text("extern void log_event(void); void report(void) { log_event(); }")
    imported = work / "import.wasm"
    run(
        [
            *CC,
            *WASM,
            "-Wl,--allow-undefined,--export=report",
            HERE / "kernel.c",
            extra,
            "-o",
            imported,
        ]
    )
    run([*NODE, imported, missing, "1"], "imports forbidden")
    # Explicitly contrast the denial stage with a permitted call on the missing path.
    run([RUNTIME, "run", plan, "--input", missing, *GRANT], "open ")
    probes = [
        (plan, missing, ["--allow-capabilities", "decode,compare"], "policy_denied"),
        (
            plan,
            missing,
            ["--allow-functions", "count:,gte:any_any"],
            "function denied: sum:i32",
        ),
        (raw, missing, ["--stream"], "backend_unavailable"),
        (raw, more, ["--max-cells", "2"], "output_cell_budget"),
        (plan, more, ["--max-input-bytes", "8"], "input_budget"),
        (plan, more, ["--max-steps", "1"], "step_budget"),
        (plan, more, ["--max-bytes", "1"], "output_byte_budget"),
    ]
    for program, path, options, reason in probes:
        run([RUNTIME, "run", program, "--input", path, *options], reason)
    # Streaming requires a global aggregate, yet the private sum also qualifies.
    private = variants["private"][0]["loom"][-1]
    result = run([RUNTIME, "run", private, "--stream", "--input", one, *GRANT])
    assert json.loads(result)["rows"] == [[1, 4242]]
    print(
        "PASS edges, malformed artifacts, truncation, host budgets and pre-input checks"
    )
    return {
        "variants": cases,
        "loom_rejections": [
            [prog.name, path.name, options, reason]
            for prog, path, options, reason in probes
        ],
    }


def check_policy(work):
    policy = ROOT / "assets/aggregate-policy/reading.json"
    options = ["--aggregate-policy", policy]
    missing = work / "absent.bin"
    data = fixture(work / "readings.bin", [(7, 19), (4242, 20)])
    sql = (HERE / "query.sql").read_text()
    original = compile_plan(work, "base", sql)
    assert original.read_bytes() == policy.with_name("sensor.substrait").read_bytes()
    allowed = {
        "baseline": (original, [1, 20]),
        "threshold": (
            compile_plan(work, "changed", sql.replace(">= 20", ">= 21")),
            [0, None],
        ),
        "derived": (
            compile_plan(
                work, "adjust", sql.replace("sum(reading)", "sum(reading + 1)")
            ),
            [1, 21],
        ),
        "mean": (
            compile_plan(work, "mean", "SELECT avg(reading) AS mean FROM sensor;"),
            [19.5],
        ),
    }
    swapped = work / "swapped.ksy"
    layout = (HERE / "record.ksy").read_text()
    swapped.write_text(
        layout.replace("private_id", "tmp")
        .replace("reading", "private_id")
        .replace("tmp", "reading")
    )
    blocked = {
        "private_sum": (
            sql.replace("sum(reading)", "sum(private_id)"),
            "input column denied",
        ),
        "private_filter": (
            "SELECT count(*) FROM sensor WHERE private_id >= 20;",
            "input column denied",
        ),
        "alias": (
            "WITH v AS (SELECT private_id AS reading FROM sensor) SELECT sum(reading) FROM v;",
            "input column denied",
        ),
        "mixed": (
            "SELECT sum(reading + private_id) FROM sensor;",
            "input column denied",
        ),
        "raw": (
            "SELECT private_id AS samples, reading AS total FROM sensor WHERE reading >= 20;",
            "aggregate policy requires a global aggregate",
        ),
        "group": (
            "SELECT reading, count(*) FROM sensor GROUP BY reading;",
            "aggregate policy requires one global result row",
        ),
        "ungranted": ("SELECT max(reading) AS total FROM sensor;", "aggregate denied"),
        "swapped": (sql, "trusted record layout mismatch"),
    }
    results = {}
    for name, (plan, expected) in allowed.items():
        Path(f"{data}.substrait").write_bytes(plan.read_bytes())
        assert json.loads(run([LOOM, "read", data, *options]))["rows"] == [expected]
        for mode in ([], ["--stream"]):
            run([RUNTIME, "verify", plan, "--input", missing, *options, *mode])
            row = json.loads(
                run([RUNTIME, "run", plan, "--input", data, *options, *mode])
            )
            assert row["rows"] == [expected], (name, row)
        results[name] = expected
        print(f"ALLOW {name:15} {expected}")
    run([RUNTIME, "run", original, "--input", missing, *options], "open ")
    run(
        [
            RUNTIME,
            "run",
            original,
            "--input",
            missing,
            *options,
            "--allow-functions",
            "count:,gte:any_any",
        ],
        "function denied",
    )
    for name, (query, reason) in blocked.items():
        schema = swapped if name == "swapped" else HERE / "record.ksy"
        plan = compile_plan(work, name, query, schema)
        # Positive control: these are valid programs under ordinary grants.
        run([RUNTIME, "verify", plan, "--input", missing])
        Path(f"{missing}.substrait").write_bytes(plan.read_bytes())
        run([LOOM, "read", missing, *options], "bind_input/policy_denied: " + reason)
        for cmd in ("verify", "run"):
            for mode in ([], ["--stream"]):
                run(
                    [RUNTIME, cmd, plan, "--input", missing, *options, *mode],
                    "bind_input/policy_denied: " + reason,
                )
        results[name] = reason
        print(f"DENY  {name:15} {reason} before input")
    return results


def benchmark(work, smoke):
    sql = (HERE / "query.sql").read_text()
    base = build(work, "sensor", sql)
    checks = verify(work, base, sql)
    n, rounds, repeats = (4096, 1, 3) if smoke else (1 << 20, 16, 31)
    rng = random.Random(SEED)
    data = fixture(
        work / "sensor.bin", ((i + 1, rng.randrange(-100, 151)) for i in range(n))
    )
    expected = oracle(data)
    print(
        f"{n:,} records, expected {expected}; {rounds} processes/host × {repeats} warm runs"
    )
    samples = {name: [] for name in base}
    names = list(base)
    for i in range(rounds):
        offset = i % len(names)
        order = names if (i // len(names)) % 2 == 0 else names[::-1]
        for name in order[offset:] + order[:offset]:
            samples[name].append(measure(base[name], data, repeats, expected))
    stats = {}
    for name, results in samples.items():
        warm = [ns for r in results for ns in r["warm_ns"]]
        median = statistics.median(warm)
        summary = {
            k: statistics.median(r[k] for r in results)
            for k in (
                "setup_ns",
                "copy_ns",
                "first_ns",
                "validate_ns",
                "bind_jit_ns",
                "auth_ns",
            )
            if k in results[0]
        }
        summary["median_ns"] = median
        summary["first_with_setup_ns"] = statistics.median(
            r["setup_ns"] + r["copy_ns"] + r["first_ns"] for r in results
        )
        summary["p95_ns"] = statistics.quantiles(warm, n=20, method="inclusive")[18]
        summary["process_medians_ns"] = [
            statistics.median(r["warm_ns"]) for r in results
        ]
        summary["mib_s"] = data.stat().st_size * 1e9 / (median * (1 << 20))
        summary["artifact_bytes"] = base[name][-1].stat().st_size
        stats[name] = summary
        print(name, json.dumps(summary))
    paired = statistics.median(
        semantic - baseline
        for semantic, baseline in zip(
            stats["semantic"]["process_medians_ns"], stats["loom"]["process_medians_ns"]
        )
    )
    print(f"Paired warm median difference (semantic - baseline): {paired} ns")
    return {
        "platform": platform.platform(),
        "machine": platform.machine(),
        "compiler": run([CC[0], "--version"]).splitlines()[0],
        "flags": CC[1:],
        "wasm_flags": WASM,
        "node": run(["node", "-v"]),
        "v8": run(["node", "-p", "process.versions.v8"]),
        "rust": run(["rustc", "-V"]),
        "seed": SEED,
        "records": n,
        "warmups": 5,
        "rounds": rounds,
        "repeats": repeats,
        "input_sha256": hashlib.sha256(data.read_bytes()).hexdigest(),
        "row": expected,
        "summary": stats,
        "paired_warm_delta_ns": paired,
        "samples": samples,
        "checks": checks,
    }


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Run without -O to keep validation enabled")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--policy-only",
        action="store_true",
        help="only run the Loom semantic policy checks",
    )
    parser.add_argument(
        "--smoke", action="store_true", help="small correctness run only"
    )
    parser.add_argument("--json", type=Path, help="write timings and probe results")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as directory:
        report = {} if args.policy_only else benchmark(Path(directory), args.smoke)
        policy_work = Path(directory) / "policy"
        policy_work.mkdir()
        report["aggregate_policy"] = check_policy(policy_work)
    if args.json:
        args.json.write_text(json.dumps(report, indent=2) + "\n")
