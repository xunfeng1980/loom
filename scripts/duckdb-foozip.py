# /// script
# requires-python = ">=3.10"
# dependencies = ["substrait-protobuf==0.110.0", "blake3==1.0.12"]
# ///
"""Load a frozen extension, then generate new compressed data and Substrait plans."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import random
import shutil
import struct
import subprocess
import tempfile
import time

from blake3 import blake3
from google.protobuf import (
    descriptor_pb2,
    descriptor_pool,
    json_format,
    message_factory,
)
from substrait.plan_pb2 import Plan
from substrait.type_pb2 import Type

ROOT = Path(__file__).resolve().parents[1]
PROTO = ROOT / "crates/loom-substrait-scan/scan.proto"
DUCK = os.getenv("DUCKDB_CLI") or (
    ROOT / ".tools/duckdb" if (ROOT / ".tools/duckdb").exists() else "duckdb"
)
CLI = [DUCK, "-no-init", "-unsigned", "-batch", "-bail", "-csv", "-noheader"]


def proto_class():
    # Read the published extension schema, without linking the Rust producer.
    data = subprocess.check_output(
        ["protoc", "-I", PROTO.parent, "--descriptor_set_out=/dev/stdout", PROTO]
    )
    pool = descriptor_pool.Default()
    pool.Add(descriptor_pb2.FileDescriptorSet.FromString(data).file[0])
    return message_factory.GetMessageClass(
        pool.FindMessageTypeByName("loom.scan.v1.DecodeScan")
    )


def quote(path):
    return "'" + str(path).replace("'", "''") + "'"


def sha(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def encode(values):
    # The example stores a little-endian i32 seed, then signed byte differences.
    return struct.pack("<i", values[0]) + b"".join(
        struct.pack("b", b - a) for a, b in zip(values, values[1:])
    )


def make_plan(path, data, rows, first, body, cls):
    plan = Plan()
    plan.version.minor_number = 110
    plan.version.producer = "python"
    root = plan.relations.add().root
    root.names.append("value")
    read = root.input.read
    read.base_schema.names.append("value")
    schema = read.base_schema.struct
    schema.nullability = Type.NULLABILITY_REQUIRED
    schema.types.add().i32.nullability = Type.NULLABILITY_REQUIRED
    program = cls(
        file_size=len(data),
        file_blake3=blake3(data).digest(),
        rows=rows,
        first=first,
        next=body,
    )
    detail = read.extension_table.detail
    detail.Pack(program)
    plan.expected_type_urls.append(detail.type_url)
    path.write_bytes(plan.SerializeToString())
    if path.name == "foozip.substrait":
        path.with_suffix(".json").write_text(
            json_format.MessageToJson(plan, preserving_proto_field_name=True) + "\n"
        )


def scan(data, plan):
    return f"loom_scan({quote(data)}, substrait := {quote(plan)})"


def query(extension, sql, error=None):
    result = subprocess.run(
        CLI,
        input=f"LOAD {quote(extension)};\n{sql}\n",
        capture_output=True,
        text=True,
        timeout=30,
    )
    if error:
        assert result.returncode > 0 and error in result.stderr, (
            result.returncode,
            result.stderr,
        )
    else:
        assert result.returncode == 0, result.stderr
    return result.stdout


def run_after_load(proc, ext, work, op):
    # The file is a handshake from this process, after LOAD has returned.
    ready = work / "loaded.csv"
    proc.stdin.write(
        f"LOAD {quote(ext)};\nSET threads=4;\nCOPY (SELECT version()) TO {quote(ready)} (HEADER false);\n"
    )
    proc.stdin.flush()
    deadline = time.monotonic() + 30
    while not ready.exists() or not ready.stat().st_size:
        if proc.poll() is not None:
            raise RuntimeError(proc.stderr.read())
        if time.monotonic() > deadline:
            raise TimeoutError("DuckDB did not acknowledge LOAD")
        time.sleep(0.01)
    print(
        "Loaded", ready.read_text().strip(), "PID", proc.pid, "before generating plans"
    )

    first = [op.READ_I32_LE]
    add = [op.PREVIOUS, op.READ_I8, op.ADD]
    data = work / "sample.bin"
    raw = encode([100, 103, 105, 109])
    data.write_bytes(raw)
    assert raw.hex() == "64000000030204"
    checks = [
        ("foozip", add, [100, 103, 105, 109]),
        ("subtract", [op.PREVIOUS, op.READ_I8, op.SUB], [100, 97, 95, 91]),
        ("xor", [op.PREVIOUS, op.READ_U8, op.XOR], [100, 103, 101, 97]),
    ]
    sql = []
    for name, body, _ in checks:
        plan = work / f"{name}.substrait"
        make_plan(plan, raw, 4, first, body, op)
        sql.append(
            f"SELECT value FROM {scan(data, plan)} WITH ORDINALITY ORDER BY ordinality;"
        )
    rng = random.Random(18)
    values = [-50]
    for _ in range(100002):
        values.append(values[-1] + rng.randint(-128, 127))
    blob = encode(values)
    large = work / "long.bin"
    large.write_bytes(blob)
    plan = work / "long.substrait"
    make_plan(plan, blob, len(values), first, add, op)
    source = scan(large, plan)
    actual = work / "observed.csv"
    sql.extend(
        [
            f"COPY (SELECT value FROM {source} WITH ORDINALITY ORDER BY ordinality) TO {quote(actual)} (HEADER false);",
            f"PREPARE total AS SELECT count(*),sum(value) FROM {source};",
            "EXECUTE total;",
            "EXECUTE total;",
        ]
    )
    script = "\n".join(sql) + "\n"
    (work / "demo.sql").write_text(f"LOAD {quote(ext)};\nSET threads=4;\n" + script)
    stdout, stderr = proc.communicate(script, timeout=60)
    assert proc.returncode == 0, (proc.returncode, stderr)
    lines = stdout.splitlines()
    results = {}
    for name, _, expected in checks:
        got, lines = list(map(int, lines[:4])), lines[4:]
        assert got == expected, (name, got)
        results[name] = got
        print("PASS", name, raw.hex(), got)
    assert lines == [f"{len(values)},{sum(values)}"] * 2, lines
    assert list(map(int, actual.read_text().splitlines())) == values
    for name in (
        "sample.bin",
        "foozip.substrait",
        "subtract.substrait",
        "xor.substrait",
    ):
        assert (work / name).read_bytes() == (
            ROOT / "assets/foozip" / name
        ).read_bytes()
    print("PASS all", len(values), "signed values, repeated prepared sum", sum(values))
    return dict(
        duckdb=ready.read_text().strip(),
        pid=proc.pid,
        input_hex=raw.hex(),
        outputs=results,
        rows=len(values),
        sum=sum(values),
        compressed_bytes=len(blob),
        uncompressed_bytes=len(values) * 4,
    )


def filtered_total(leaf):
    """One portable Plan containing DecodeScan, a predicate and a measure."""
    from substrait.algebra_pb2 import AGGREGATION_PHASE_INITIAL_TO_RESULT, Expression, Rel
    from substrait.plan_pb2 import ExecutionBehavior

    plan = Plan.FromString(leaf.read_bytes())
    plan.execution_behavior.variable_eval_mode = ExecutionBehavior.VARIABLE_EVALUATION_MODE_PER_PLAN
    for index, (library, name) in enumerate(
        [("comparison", "gt:any_any"), ("arithmetic", "sum:i32")]
    ):
        plan.extension_urns.add(
            extension_urn_anchor=index, urn=f"extension:io.substrait:functions_{library}"
        )
        fn = plan.extensions.add().extension_function
        fn.extension_urn_reference = fn.function_anchor = index
        fn.name = name
    root = plan.relations[0].root
    root.names[0] = "total"
    value = Expression()
    value.selection.root_reference.SetInParent()
    value.selection.direct_reference.struct_field.field = 0
    filtered = Rel()
    filtered.filter.input.CopyFrom(root.input)
    test = filtered.filter.condition.scalar_function
    test.function_reference = 0
    test.output_type.bool.nullability = Type.NULLABILITY_REQUIRED
    test.arguments.add().value.CopyFrom(value)
    test.arguments.add().value.literal.i32 = 103
    agg = root.input.aggregate
    agg.input.CopyFrom(filtered)
    measure = agg.measures.add().measure
    measure.function_reference = 1
    measure.phase = AGGREGATION_PHASE_INITIAL_TO_RESULT
    measure.arguments.add().value.CopyFrom(value)
    measure.output_type.i64.nullability = Type.NULLABILITY_NULLABLE
    return plan.SerializeToString(deterministic=True)


def check_full_plan(ext, work):
    plan = work / "filtered-total.substrait"
    plan.write_bytes(filtered_total(work / "foozip.substrait"))
    assert plan.read_bytes() == (ROOT / "assets/foozip" / plan.name).read_bytes()
    data = work / "sample.bin"

    def sql(source):
        return f"SELECT total FROM loom_plan({quote(plan)}, input := {quote(source)});"

    assert query(ext, sql(data)).strip() == "214"
    changed = work / "changed.bin"
    changed.write_bytes(data.read_bytes()[:-1] + b"X")
    query(ext, sql(changed), "HashMismatch")
    query(ext, f"FROM loom_plan({quote(plan)});", "requires explicit input")
    query(ext, "SET enable_external_access=false; " + sql(data), "disabled")
    print("PASS complete DecodeScan → Filter → Aggregate plan, result 214 and host checks")


def rejection_checks(ext, work, op):
    first = [op.READ_I32_LE]
    add = [op.PREVIOUS, op.READ_I8, op.ADD]
    data = work / "test.bin"
    plan = work / "test.substrait"
    sql = f"SELECT value FROM {scan(data, plan)};"
    raw = encode([100, 103, 105, 109])
    data.write_bytes(raw)
    for rows, seed, body in [
        (4, first, [99]),
        (4, first, [op.READ_I8, op.ADD]),
        (4, add, add),
        (4, first, [op.PREVIOUS]),
        (4, first, [op.READ_I8] * 17),
        (5, first, add),
        (2**64 - 1, first, add),
    ]:
        make_plan(plan, raw, rows, seed, body, op)
        query(ext, sql, "substrait/rejected")
    make_plan(plan, raw, 4, first, add, op)
    query(ext, "SET enable_external_access=false; " + sql, "disabled")
    data.write_bytes(raw[:-1])
    query(ext, sql, "verification/size")
    data.write_bytes(raw[:-1] + b"X")
    query(ext, sql, "HashMismatch")
    for value, delta in [(2**31 - 1, 1), (-(2**31), -1)]:
        raw = struct.pack("<ib", value, delta)
        data.write_bytes(raw)
        make_plan(plan, raw, 2, first, add, op)
        query(ext, sql, "decode/overflow")
    raw = encode([-17])
    data.write_bytes(raw)
    make_plan(plan, raw, 1, first, add, op)
    assert query(ext, sql).strip() == "-17"
    # Unaligned i16, multiple reads, and different operand order.
    raw = struct.pack("<hBh", -7, 255, -2)
    data.write_bytes(raw)
    make_plan(
        plan,
        raw,
        2,
        [op.READ_I16_LE],
        [op.READ_U8, op.READ_I16_LE, op.SUB, op.PREVIOUS, op.ADD],
        op,
    )
    assert query(ext, sql).splitlines() == ["-7", "250"]
    print(
        "PASS invalid plans, permissions, length, digest, overflow, singleton and multi-read"
    )


def verify(args, work):
    op = proto_class()
    ext = work / "loom.duckdb_extension"
    shutil.copyfile(args.extension, ext)
    ext.chmod(0o555)
    before = sha(ext)
    assert before == sha(args.extension)
    print("Frozen SHA-256", before)
    with subprocess.Popen(
        CLI,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    ) as proc:
        try:
            report = run_after_load(proc, ext, work, op)
        finally:
            if proc.poll() is None:
                proc.kill()
    example = scan(work / "sample.bin", work / "foozip.substrait")
    explain = query(ext, f"EXPLAIN ANALYZE SELECT sum(value) FROM {example};")
    assert "Decoder: LLVM JIT" in explain, explain
    (work / "explain.txt").write_text(explain)
    print("PASS EXPLAIN ANALYZE shows LLVM JIT")
    check_full_plan(ext, work)
    rejection_checks(ext, work, op)
    if args.before:
        query(args.before, f"SELECT value FROM {example};", "substrait/rejected")
        report["old_extension_sha256"] = sha(args.before)
        print("PASS previous fixed-width extension rejected the plan")
    if args.no_jit:
        query(args.no_jit, f"SELECT value FROM {example};", "decode/jit-required")
        report["no_jit_sha256"] = sha(args.no_jit)
        print("PASS no-JIT build rejected the plan")
    report.update(
        decoder="LLVM JIT",
        plan_bytes=(work / "foozip.substrait").stat().st_size,
        generated_after_load=True,
        sha256_before=before,
        sha256_after=sha(ext),
        plans={
            p.name: sha(p)
            for p in sorted(work.glob("*.substrait"))
            if p.name != "test.substrait"
        },
    )
    assert before == report["sha256_after"] == sha(args.extension)
    (work / "results.json").write_text(json.dumps(report, indent=2) + "\n")
    print("PASS unchanged SHA-256", before)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--extension", type=Path, default=ROOT / "target/udf-jit/loom.duckdb_extension"
    )
    parser.add_argument(
        "--before", type=Path, help="previous Substrait fixed-width extension"
    )
    parser.add_argument(
        "--no-jit", type=Path, help="current extension compiled without LLVM"
    )
    parser.add_argument(
        "--out",
        type=Path,
        help="new directory for the frozen binary, sample, plans and results",
    )
    args = parser.parse_args()
    if args.out:
        args.out.mkdir(parents=True)
        verify(args, args.out.resolve())
    else:
        with tempfile.TemporaryDirectory(prefix="loom-stream-") as tmp:
            verify(args, Path(tmp))
