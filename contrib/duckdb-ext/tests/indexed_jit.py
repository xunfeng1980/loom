# /// script
# requires-python = ">=3.10"
# dependencies = [
#   "duckdb==1.5.3",
#   "substrait-protobuf==0.110.0",
#   "blake3>=0.4",
#   "grpcio-tools>=1.60",
# ]
# ///
"""Exercise explicit Indexed/Lance L2S1 JIT scans against HOST_NATIVE loom_scan."""

import argparse
import importlib
import os
from pathlib import Path
import struct
import sys
import tempfile

from blake3 import blake3
from grpc_tools.protoc import main as protoc_main
from substrait import algebra_pb2 as alg
from substrait.plan_pb2 import ExecutionBehavior, Plan
from substrait.type_pb2 import Type

ROOT = Path(__file__).resolve().parents[3]
INDEXED = "type.googleapis.com/loom.physical.v1.IndexedScan"
BINDINGS = "type.googleapis.com/loom.physical.v1.Bindings"
LANE = ROOT / "assets/versions/rust-lance-6.lance"
ORIGINAL_SIDECAR = ROOT / "assets/versions/rust-lance-6.lance.substrait"


def quote(value):
    return "'" + str(value).replace("'", "''") + "'"


def unbind(plan, physical):
    bindings = physical.Bindings.FromString(plan.advanced_extensions.enhancement.value)
    plan.advanced_extensions.ClearField("enhancement")
    if not plan.advanced_extensions.ListFields():
        plan.ClearField("advanced_extensions")
    urls = [url for url in plan.expected_type_urls if url != BINDINGS]
    del plan.expected_type_urls[:]
    plan.expected_type_urls.extend(urls)
    return bindings


def bind(plan, bindings):
    plan = Plan.FromString(plan.SerializeToString(deterministic=True))
    unbound = plan.SerializeToString(deterministic=True)
    identity = "blake3:" + blake3(unbound).hexdigest()
    for binding in bindings.inputs:
        binding.ir_identity = identity
    plan.expected_type_urls.append(BINDINGS)
    enhancement = plan.advanced_extensions.enhancement
    enhancement.type_url = BINDINGS
    enhancement.value = bindings.SerializeToString(deterministic=True)
    return plan.SerializeToString(deterministic=True)


def read_indexed(plan, physical):
    return physical.IndexedScan.FromString(
        plan.relations[0].root.input.read.extension_table.detail.value
    )


def write_indexed(plan, scan):
    plan.relations[0].root.input.read.extension_table.detail.value = (
        scan.SerializeToString(deterministic=True)
    )


def keep_columns(plan, scan, indices):
    fields = [scan.fields[index] for index in indices]
    del scan.fields[:]
    scan.fields.extend(fields)
    for group in scan.groups:
        columns = [group.columns[index] for index in indices]
        del group.columns[:]
        group.columns.extend(columns)
    write_indexed(plan, scan)
    root = plan.relations[0].root
    schema = root.input.read.base_schema
    names = [schema.names[index] for index in indices]
    types = [schema.struct.types[index] for index in indices]
    del schema.names[:]
    schema.names.extend(names)
    del schema.struct.types[:]
    schema.struct.types.extend(types)
    del root.names[:]
    root.names.extend(names)


def column(index):
    expression = alg.Expression()
    expression.selection.root_reference.SetInParent()
    expression.selection.direct_reference.struct_field.field = index
    return expression


def declare(plan, library, name):
    urn = f"extension:io.substrait:functions_{library}"
    for entry in plan.extension_urns:
        if entry.urn == urn:
            urn_anchor = entry.extension_urn_anchor
            break
    else:
        urn_anchor = len(plan.extension_urns)
        plan.extension_urns.add(extension_urn_anchor=urn_anchor, urn=urn)
    for declaration in plan.extensions:
        function = declaration.extension_function
        if function.extension_urn_reference == urn_anchor and function.name == name:
            return function.function_anchor
    anchor = len(plan.extensions)
    function = plan.extensions.add().extension_function
    function.extension_urn_reference = urn_anchor
    function.function_anchor = anchor
    function.name = name
    return anchor


def execution(plan, names, projection, threshold=None, add=None):
    plan = Plan.FromString(plan.SerializeToString(deterministic=True))
    root = plan.relations[0].root
    source = alg.Rel()
    source.CopyFrom(root.input)
    if threshold is not None:
        anchor = declare(plan, "comparison", "gt:any_any")
        call = alg.Expression()
        function = call.scalar_function
        function.function_reference = anchor
        function.output_type.bool.nullability = Type.NULLABILITY_REQUIRED
        function.arguments.add().value.CopyFrom(column(0))
        function.arguments.add().value.literal.i32 = threshold
        filtered = alg.Rel()
        filtered.filter.input.CopyFrom(source)
        filtered.filter.condition.CopyFrom(call)
        source = filtered
    if add is not None:
        anchor = declare(plan, "arithmetic", "add:i32_i32")
        value = alg.Expression()
        function = value.scalar_function
        function.function_reference = anchor
        function.output_type.i32.nullability = Type.NULLABILITY_REQUIRED
        option = function.options.add()
        option.name = "overflow"
        option.preference.append("ERROR")
        function.arguments.add().value.CopyFrom(column(0))
        function.arguments.add().value.literal.i32 = add
        expressions = [value]
    else:
        expressions = [column(index) for index in projection]
    projected = alg.Rel()
    projected.project.input.CopyFrom(source)
    for expression in expressions:
        projected.project.expressions.add().CopyFrom(expression)
    input_width = len(root.input.read.base_schema.names)
    projected.project.common.emit.output_mapping.extend(
        range(input_width, input_width + len(expressions))
    )
    root.input.CopyFrom(projected)
    del root.names[:]
    root.names.extend(names)
    plan.execution_behavior.variable_eval_mode = (
        ExecutionBehavior.VARIABLE_EVALUATION_MODE_PER_PLAN
    )
    return plan.SerializeToString(deterministic=True)


def single_column(plan, bindings, physical, host):
    scan = read_indexed(plan, physical)
    keep_columns(plan, scan, [0])
    scan.ClearField("version")
    del scan.sources[:]
    scan.sources.append("")
    del scan.groups[:]
    group = scan.groups.add()
    group.file = 0
    group.rows = len(host) // 4
    span = group.columns.add().runs.add()
    span.offset = 0
    span.width = 4
    span.count = group.rows
    write_indexed(plan, scan)
    del bindings.inputs[:]
    binding = bindings.inputs.add()
    binding.granule_id = "input.0"
    binding.offset = 0
    binding.length = len(host)
    binding.content_hash = "blake3:" + blake3(host).hexdigest()
    return plan, bindings


def native_sql(source, sidecar):
    return f"loom_scan({quote(source)}, substrait := {quote(sidecar)})"


def jit_sql(source, plan, sidecar, **budgets):
    arguments = "".join(f", {name}={int(value)}" for name, value in budgets.items())
    return (
        f"loom_scan_jit({quote(source)}, from_hex('{plan.read_bytes().hex()}'), "
        f"substrait := {quote(sidecar)}{arguments})"
    )


def rejected(connection, statement, *fragments, parameters=None):
    try:
        connection.execute(statement, parameters or []).fetchall()
    except Exception as error:
        message = str(error).lower()
        for fragment in fragments:
            assert fragment.lower() in message, (statement, message)
        return message
    raise AssertionError("statement unexpectedly succeeded: " + statement)


def run(connection, work, extension, physical):
    original = Plan.FromString(ORIGINAL_SIDECAR.read_bytes())
    original_bindings = unbind(original, physical)
    original_scan = read_indexed(original, physical)
    assert original_scan.HasField("version")
    assert [field.name for field in original_scan.fields] == [
        "id",
        "score",
        "ratio32",
        "ratio64",
    ]

    projected_execution = work / "lance-filter-project.substrait"
    projected_execution.write_bytes(
        execution(original, ["score", "id"], [1, 0], threshold=1)
    )
    native = native_sql(LANE, ORIGINAL_SIDECAR)
    jit = jit_sql(LANE, projected_execution, ORIGINAL_SIDECAR)
    native_rows = connection.execute(f"SELECT id, score FROM {native} ORDER BY id").fetchall()
    assert native_rows == [(1, 10), (2, 20), (3, 30)], native_rows
    native_explain = "\n".join(
        str(row) for row in connection.execute("EXPLAIN " + f"SELECT * FROM {native}").fetchall()
    )
    assert "HOST_NATIVE" in native_explain and "L2S1_JIT" not in native_explain
    expected = connection.execute(
        f"SELECT score, id FROM {native} WHERE id > 1 ORDER BY id"
    ).fetchall()
    for threads in (1, 4):
        connection.execute(f"SET threads={threads}")
        result = connection.execute(f"SELECT * FROM {jit} ORDER BY id")
        assert result.description[0][0] == "score"
        assert result.description[1][0] == "id"
        assert [str(column[1]) for column in result.description] == ["BIGINT", "INTEGER"]
        assert result.fetchall() == expected
        projected = connection.execute(f"SELECT id FROM {jit} ORDER BY id").fetchall()
        assert projected == [(2,), (3,)]
    explain = "\n".join(
        str(row) for row in connection.execute("EXPLAIN " + f"SELECT * FROM {jit}").fetchall()
    )
    assert "LOOM_SCAN_JIT" in explain and "L2S1_JIT" in explain
    connection.execute("SET threads=1")
    print(f"PASS real Lance native rows={native_rows}")
    print(f"PASS original four-field Lance sidecar JIT projection/filter rows={expected} backend=L2S1_JIT")

    identity_execution = work / "lance-original-identity.substrait"
    identity_execution.write_bytes(original.SerializeToString(deterministic=True))
    unsupported = jit_sql(LANE, identity_execution, ORIGINAL_SIDECAR)
    rejected(connection, f"SELECT * FROM {unsupported}", "loom_scan_jit[backend/unsupported]", "code 7")
    selected_float_execution = work / "lance-selected-float.substrait"
    selected_float_execution.write_bytes(execution(original, ["ratio32"], [2]))
    selected_float = jit_sql(LANE, selected_float_execution, ORIGINAL_SIDECAR)
    rejected(connection, f"SELECT * FROM {selected_float}", "loom_scan_jit[backend/unsupported]", "code 7")
    assert connection.execute(f"SELECT count(*) FROM {native}").fetchone() == (3,)

    malformed = Plan.FromString(original.SerializeToString(deterministic=True))
    malformed_scan = read_indexed(malformed, physical)
    malformed_scan.groups[0].columns[2].runs[0].offset = 2**63
    write_indexed(malformed, malformed_scan)
    malformed_sidecar = work / "lance-hidden-invalid-span.substrait"
    malformed_sidecar.write_bytes(bind(malformed, original_bindings))
    malformed_jit = jit_sql(LANE, projected_execution, malformed_sidecar)
    rejected(connection, f"SELECT * FROM {malformed_jit}", "verification/HashMismatch")

    nullable = Plan.FromString(original.SerializeToString(deterministic=True))
    nullable_scan = read_indexed(nullable, physical)
    nullable_scan.fields[0].nullable = True
    write_indexed(nullable, nullable_scan)
    nullable.relations[0].root.input.read.base_schema.struct.types[0].i32.nullability = (
        Type.NULLABILITY_NULLABLE
    )
    nullable_sidecar = work / "lance-nullable.substrait"
    nullable_sidecar.write_bytes(bind(nullable, original_bindings))
    nullable_execution = work / "lance-nullable-execution.substrait"
    nullable_execution.write_bytes(execution(nullable, ["id"], [0]))
    nullable_jit = jit_sql(LANE, nullable_execution, nullable_sidecar)
    rejected(connection, f"SELECT * FROM {nullable_jit}", "loom_scan_jit[backend/unsupported]", "code 7")
    nullable_native = native_sql(LANE, nullable_sidecar)
    assert connection.execute(f"SELECT count(*) FROM {nullable_native}").fetchone() == (3,)
    print("PASS referenced F32/F64 and nullable plans reject without native fallback")
    print("PASS hidden F32/F64 spans and the original file identity remain validated")

    host = work / "values.i32"
    values = list(range(5001))
    host.write_bytes(struct.pack("<5001i", *values))
    single = Plan.FromString(original.SerializeToString(deterministic=True))
    single, single_bindings = single_column(single, original_bindings, physical, host.read_bytes())
    single_sidecar = work / "values.substrait"
    single_sidecar.write_bytes(bind(single, single_bindings))
    filtered_execution = work / "values-filter.substrait"
    filtered_execution.write_bytes(execution(single, ["id"], [0], threshold=2500))
    filtered_native = native_sql(host, single_sidecar)
    filtered_jit = jit_sql(host, filtered_execution, single_sidecar)
    expected_window = connection.execute(
        f"SELECT id FROM {filtered_native} WHERE id > 2500 ORDER BY id"
    ).fetchall()
    actual_window = connection.execute(f"SELECT * FROM {filtered_jit} ORDER BY id").fetchall()
    assert actual_window == expected_window
    assert len(actual_window) == 2500 and actual_window[0] == (2501,)
    assert connection.execute(f"SELECT count(*) FROM {filtered_jit}").fetchone() == (2500,)
    print("PASS multi-window filter continues after an empty first JIT chunk (2500 rows)")

    exact_budget_jit = jit_sql(
        host,
        filtered_execution,
        single_sidecar,
        jit_max_output_cells=2500,
        jit_max_scratch_bytes=0,
    )
    assert connection.execute(f"SELECT count(*) FROM {exact_budget_jit}").fetchone() == (2500,)
    cumulative_cells_jit = jit_sql(
        host, filtered_execution, single_sidecar, jit_max_output_cells=2000
    )
    rejected(
        connection,
        f"SELECT * FROM {cumulative_cells_jit}",
        "loom_scan_jit[execution/failed]",
        "code 8",
        "published_input_rows=4096",
        "published_output_rows=1595",
        "current_window_input_rows=905",
        "current_window_output_rows=unknown",
    )
    cumulative_input_jit = jit_sql(
        host, filtered_execution, single_sidecar, jit_max_input_bytes=20_000
    )
    rejected(
        connection,
        f"SELECT * FROM {cumulative_input_jit}",
        "loom_scan_jit[execution/failed]",
        "code 8",
        "published_input_rows=4096",
        "published_output_rows=1595",
        "current_window_input_rows=905",
        "current_window_output_rows=unknown",
    )
    assert connection.execute(f"SELECT count(*) FROM {filtered_native}").fetchone() == (5001,)
    print("PASS cumulative output-cell/input-byte budgets fail in a later window without fallback")
    print("PASS exact total output cells and zero retained scratch permit the complete scan")

    overflow_execution = work / "values-overflow.substrait"
    overflow_execution.write_bytes(execution(single, ["next"], [], add=2_147_480_000))
    overflow_jit = jit_sql(host, overflow_execution, single_sidecar)
    rejected(
        connection,
        f"SELECT * FROM {overflow_jit}",
        "loom_scan_jit[execution/failed]",
        "code 8",
        "published_input_rows=2048",
        "published_output_rows=2048",
        "current_window_input_rows=2048",
        "current_window_output_rows=unknown",
    )
    assert connection.execute(f"SELECT count(*) FROM {filtered_native}").fetchone() == (5001,)
    print("PASS second-window JIT overflow reports code 8; native loom_scan remains usable")

    print(f"FIXTURES {work}")


def check_authorization(connection, work):
    connection.execute("SET enable_external_access=false")
    rejected(
        connection,
        "SELECT * FROM loom_scan_jit(?, ?, substrait_bytes := ?)",
        "access",
        parameters=[
            str(LANE),
            (work / "lance-filter-project.substrait").read_bytes(),
            ORIGINAL_SIDECAR.read_bytes(),
        ],
    )
    print("PASS disabled external access rejects loom_scan_jit before host execution")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--extension",
        type=Path,
        default=Path(__file__).resolve().parents[1]
        / "build/provider-jit/loom.duckdb_extension",
    )
    parser.add_argument("--work", type=Path, help="Retain generated sidecars and execution Plans here")
    args = parser.parse_args()
    work = args.work.resolve() if args.work else None
    if work:
        work.mkdir(parents=True, exist_ok=True)
        context = None
    else:
        context = tempfile.TemporaryDirectory(prefix="loom-indexed-jit-")
        work = Path(context.name)
    try:
        proto = work / "proto"
        proto.mkdir(exist_ok=True)
        result = protoc_main(
            [
                "grpc_tools.protoc",
                "-I" + str(ROOT / "crates/loom-ir-core"),
                "--python_out=" + str(proto),
                str(ROOT / "crates/loom-ir-core/physical.proto"),
            ]
        )
        assert result == 0, result
        sys.path.insert(0, str(proto))
        physical = importlib.import_module("physical_pb2")
        if sys.platform == "darwin":
            sys.setdlopenflags(sys.getdlopenflags() | os.RTLD_GLOBAL)
        duckdb = importlib.import_module("duckdb")
        assert duckdb.__version__ == "1.5.3"
        with duckdb.connect(config={"allow_unsigned_extensions": "true"}) as connection:
            connection.execute("LOAD " + quote(args.extension.resolve()))
            run(connection, work, args.extension.resolve(), physical)
        with duckdb.connect(config={"allow_unsigned_extensions": "true"}) as connection:
            connection.execute("LOAD " + quote(args.extension.resolve()))
            check_authorization(connection, work)
    finally:
        if context:
            context.cleanup()


if __name__ == "__main__":
    main()
