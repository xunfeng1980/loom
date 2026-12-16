"""Native-oracle regressions for typed physical copies and Lance snapshot selection."""

from functools import cache
import os
from pathlib import Path
import subprocess
import sys
import tempfile

import lance
import lance.file as lf
import numpy as np
import pyarrow as pa
import pyarrow.parquet as pq
from blake3 import blake3
from google.protobuf import descriptor_pb2, descriptor_pool, message_factory
from substrait.plan_pb2 import Plan
from substrait.type_pb2 import Type

ROOT = Path(__file__).resolve().parents[1]
CLI = ROOT / "target/release/loom"
EXT = ROOT / "contrib/duckdb-ext/build/loom.duckdb_extension"
DUCKDB = os.environ.get("DUCKDB_CLI") or (
    ROOT / ".tools/duckdb" if (ROOT / ".tools/duckdb").exists() else "duckdb"
)


def run(args, error=None):
    result = subprocess.run(
        args,
        text=True,
        capture_output=True,
        env={**os.environ, "LOOM_PYTHON": sys.executable},
    )
    if error and result.returncode and error in result.stderr:
        return
    if not error and result.returncode == 0:
        return result.stdout
    raise AssertionError(
        f"expected {error or 'success'}: {result.stdout} {result.stderr}"
    )


def q(value):
    return "'" + str(value).replace("'", "''") + "'"


def sql(query, error=None):
    return run(
        [
            DUCKDB,
            "-unsigned",
            "-bail",
            "-csv",
            "-noheader",
            "-c",
            f"LOAD {q(EXT)}; SET threads=4; {query}",
        ],
        error,
    )


def generate(path, version=None, error=None):
    args = [CLI, "sidecar", "generate", path]
    if version is not None:
        args.extend(["--version", str(version)])
    run(args, error)


def scan(path, version=None, plan=None):
    opt = "" if version is None else f", version={version}"
    if plan is not None:
        opt += f", substrait := {q(plan)}"
    return f"loom_scan({q(path)}{opt})"


def compare(path, reference, version=None):
    source = scan(path, version)
    # Collect only the query result through DuckDB's Parquet writer. The input
    # to loom_scan is always the actual original host file or dataset directory.
    output = path.parent / "result.parquet"
    # DuckDB 1.5.3 writes invalid Parquet list offsets for null ARRAYs, even
    # for a SQL literal. Cast only the result being exported to a LIST.
    columns = (
        "* REPLACE (embedding::FLOAT[] AS embedding)"
        if "embedding" in reference.column_names
        else "*"
    )
    sql(
        f"COPY (SELECT {columns} FROM {source} WITH ORDINALITY) TO {q(output)} (FORMAT PARQUET)"
    )
    result = pq.read_table(output)
    assert result.column_names == [*reference.column_names, "ordinality"]
    np.testing.assert_array_equal(
        result["ordinality"].to_numpy(), np.arange(1, len(reference) + 1)
    )
    for field in reference.schema:
        got = result[field.name]
        wanted = reference[field.name]
        if pa.types.is_fixed_size_list(field.type):
            # Parquet exports arrays as lists, so check the actual SQL type too.
            if len(reference):
                assert (
                    sql(f'SELECT typeof("{field.name}") FROM {source} LIMIT 1').strip()
                    == f"FLOAT[{field.type.list_size}]"
                )
            assert got.to_pylist() == wanted.to_pylist(), (path, field)
        else:
            assert got.equals(wanted), (path, field)
    assert sql(f"SELECT count(*) FROM {source}").strip() == str(len(reference))
    print(f"PASS {path.name} version={version or 'head'} rows={len(reference)}")


def sample():
    return pa.table(
        {
            "id": pa.array([9, 1, 7, 3, 2, 5, 11], pa.int64()),
            "caption": ["cat", None, "中文", "", "ab", "cd", "🦆"],
            "payload": [b"\x00\xff", b"t", None, b"", b"abc", b"X", b"Z"],
            "score": pa.array([None, 0.5, 2, 4, 1, 5, None], pa.float32()),
            "embedding": pa.array(
                [
                    [1, 2, 3],
                    [0, 1, 2],
                    [2, 3, 4],
                    [1, 0, 0],
                    [1, 3, 7],
                    [4, 5, 6],
                    [1, 1, 1],
                ],
                pa.list_(pa.float32(), 3),
            ),
        }
    )


def data_files(work):
    table = sample()
    for v in ["1.0", "2.0"]:
        path = work / f"mixed-{v}.parquet"
        pq.write_table(
            table,
            path,
            compression=None,
            use_dictionary=False,
            data_page_version=v,
            row_group_size=4,
            write_page_checksum=True,
        )
        generate(path)
        compare(path, pq.read_table(path))
    for v in ["2.0", "2.1", "2.2"]:
        path = work / f"mixed-{v}.lance"
        with lf.LanceFileWriter(str(path), table.schema, version=v) as writer:
            writer.write_batch(table)
        generate(path)
        compare(path, lf.LanceFileReader(str(path)).read_all().to_table())
        source = scan(path)
        assert (
            sql(
                f"SELECT array_inner_product(embedding,[1,2,3]::FLOAT[3]) FROM {source} WHERE id=9"
            ).strip()
            == "14.0"
        )
        assert (
            sql(
                f"SELECT typeof(payload),typeof(caption),hex(payload) FROM {source} WHERE id=9"
            ).strip()
            == "BLOB,VARCHAR,00FF"
        )
    # Empty, null and binary data must stay distinct across a vector and a
    # worker boundary. Use a V1 page smaller than a whole record batch.
    n = 33777
    rng = np.random.default_rng(17)
    batch = pa.table(
        {
            "id": rng.integers(-(2**63), 2**63, n, dtype=np.int64),
            "caption": [None if i % 17 == 0 else f"abc🎈{i}" for i in range(n)],
            "payload": [
                None if i % 7 == 0 else i.to_bytes(4, "little") for i in range(n)
            ],
            "score": pa.array(rng.standard_normal(n), mask=rng.random(n) < 0.2),
            "embedding": pa.FixedSizeListArray.from_arrays(
                pa.array(rng.random(n * 8, dtype=np.float32)), 8
            ),
        }
    )
    path = work / "multi.parquet"
    pq.write_table(
        batch,
        path,
        compression=None,
        use_dictionary=False,
        row_group_size=17003,
        data_page_size=8192,
    )
    generate(path)
    compare(path, batch)
    # Wide vectors use Lance FullZip. A Parquet V1 row may span pages.
    wide = pa.table(
        {
            "embedding": pa.FixedSizeListArray.from_arrays(
                pa.array(rng.random(2111 * 768, dtype=np.float32)), 768
            )
        }
    )
    path = work / "wide.parquet"
    pq.write_table(
        wide, path, compression=None, use_dictionary=False, data_page_size=8192
    )
    generate(path)
    compare(path, wide)
    for v in ["2.1", "2.2"]:
        path = work / f"wide-{v}.lance"
        with lf.LanceFileWriter(str(path), wide.schema, version=v) as writer:
            writer.write_batch(wide)
        generate(path)
        compare(path, wide)
    nullable = pa.table(
        {"embedding": pa.array([[1, 2, 3], None, [4, 5, 6]], pa.list_(pa.float32(), 3))}
    )
    path = work / "nullable.lance"
    with lf.LanceFileWriter(str(path), nullable.schema, version="2.1") as writer:
        writer.write_batch(nullable)
    generate(path)
    compare(path, nullable)


@cache
def physical_types():
    # Use the published protobuf schema independently of the Rust generator.
    proto = ROOT / "crates/loom-ir-core/physical.proto"
    data = subprocess.check_output(
        ["protoc", "-I", proto.parent, "--descriptor_set_out=/dev/stdout", proto]
    )
    pool = descriptor_pool.Default()
    pool.Add(descriptor_pb2.FileDescriptorSet.FromString(data).file[0])
    return tuple(
        message_factory.GetMessageClass(
            pool.FindMessageTypeByName(f"loom.physical.v1.{name}")
        )
        for name in ("IndexedScan", "Bindings", "Kernel")
    )


def external_kernel(work):
    # Construct the entire Plan outside Loom. The input holds a little-endian
    # integer at byte 2, relative to a two-byte prefix.
    path = work / "external.bin"
    path.write_bytes(b"XX" + (42).to_bytes(4, "little"))
    _, bindings_type, kernel_type = physical_types()
    kernel = kernel_type(artifact_version=1)
    kernel.capabilities.add(input=dict(id="src", offset=2, length=4))
    kernel.capabilities.add(builder=dict(id="output_id", kind="I32", max_events=1))
    kernel.budget.max_rows = kernel.budget.max_builder_events = 1
    kernel.budget.max_input_bytes_read = 4
    kernel.budget.max_steps = kernel.budget.max_constraint_count = 16
    load = kernel.body.add().read_input
    load.capability, load.bind = "src", "x"
    load.offset.u64_value, load.width.u64_value = 0, 4
    kernel.body.add(append_value=dict(builder="output_id", value=dict(var="x")))

    plan = Plan()
    plan.version.minor_number, plan.version.producer = 110, "python"
    root = plan.relations.add().root
    read = root.input.read
    root.names.append("id")
    read.base_schema.names.append("id")
    read.base_schema.struct.nullability = Type.NULLABILITY_REQUIRED
    read.base_schema.struct.types.add().i32.nullability = Type.NULLABILITY_REQUIRED
    detail = read.extension_table.detail
    detail.Pack(kernel)
    plan.expected_type_urls.append(detail.type_url)
    out = Path(f"{path}.substrait")
    bare = plan.SerializeToString(deterministic=True)
    out.write_bytes(bare)
    run([CLI, "verify-l2core", out])

    bindings = bindings_type()
    binding = bindings.inputs.add(granule_id="src", offset=2, length=4)
    binding.content_hash = "blake3:" + blake3(path.read_bytes()[2:]).hexdigest()
    binding.ir_identity = "blake3:" + blake3(bare).hexdigest()
    plan.advanced_extensions.enhancement.Pack(bindings)
    plan.expected_type_urls.append(plan.advanced_extensions.enhancement.type_url)
    out.write_bytes(plan.SerializeToString(deterministic=True))
    assert sql(f"SELECT id FROM {scan(path)}").strip() == "42"
    binding.ir_identity = "blake3:" + "0" * 64
    plan.advanced_extensions.enhancement.Pack(bindings)
    out.write_bytes(plan.SerializeToString(deterministic=True))
    sql(f"SELECT count(*) FROM {scan(path)}", "IR identity changed")
    print("PASS external Python Kernel, input window, public schema and plan identity")


def indexed_columns(path):
    plan = Plan.FromString(Path(f"{path}.substrait").read_bytes())
    assert plan.version.minor_number == 110
    (relation,) = plan.relations
    read = relation.root.input.read
    indexed_type, bindings_type, _ = physical_types()
    indexed = indexed_type()
    bindings = bindings_type()
    assert read.extension_table.detail.Unpack(indexed)
    assert plan.advanced_extensions.enhancement.Unpack(bindings)
    assert len(bindings.inputs) == len(indexed.sources) > 0
    assert list(read.base_schema.names) == [f.name for f in indexed.fields]
    return [c.runs for c in indexed.groups[0].columns]


def fsst_files(work):
    # Let Lance select FSST for UTF-8 automatically. Request it explicitly
    # for opaque bytes that include invalid UTF-8 and embedded zeros.
    text = [
        None if i % 17 == 0 else ("" if i % 103 == 0 else f"abc🎈北京{i}")
        for i in range(33777)
    ]
    binary = [None if s is None else s.encode() + bytes([255, 0]) for s in text]
    schema = pa.schema(
        [
            pa.field("caption", pa.string()),
            pa.field(
                "payload", pa.binary(), metadata={"lance-encoding:compression": "fsst"}
            ),
        ]
    )
    table = pa.table([text, binary], schema=schema)
    for version in ("2.1", "2.2"):
        path = work / f"fsst-{version}.lance"
        with lf.LanceFileWriter(
            str(path), schema, version=version, data_cache_bytes=100000
        ) as writer:
            for batch in table.to_batches(max_chunksize=8192):
                writer.write_batch(batch)
        native = lf.LanceFileReader(str(path))
        for column in native.metadata().columns:
            assert any("Fsst {" in page.encoding for page in column.pages)
        generate(path)
        # A page may carry an FSST descriptor with compression switched off.
        # Require real compressed runs, multiple symbol tables and both types.
        for spans in indexed_columns(path):
            runs = [s for s in spans if s.HasField("fsst")]
            assert len({s.fsst.table for s in runs}) >= 2
            assert sum(s.count for s in runs) > 16000
        reference = native.read_all().to_table()
        assert reference.equals(table)
        compare(path, reference)
        assert sql(f"SELECT count(caption) FROM {scan(path)}").strip() == str(
            len(text) - text.count(None)
        )
        changed_file(path, scan(path), runs[0].fsst.table)
        changed_file(path, scan(path), runs[0].offset)

        # Long strings use a different layout. Per-row control bytes and
        # lengths separate adjacent compressed values in FullZip.
        long_text = pa.table(
            {
                "caption": [
                    None if i % 17 == 0 else "abc北京" * 120 + str(i)
                    for i in range(1200)
                ]
            }
        )
        path = work / f"fullzip-fsst-{version}.lance"
        with lf.LanceFileWriter(str(path), long_text.schema, version=version) as writer:
            writer.write_batch(long_text)
        native = lf.LanceFileReader(str(path))
        assert "FullZipLayout" in native.metadata().columns[0].pages[0].encoding
        generate(path)
        assert any(s.HasField("fsst") for s in indexed_columns(path)[0])
        compare(path, native.read_all().to_table())

    # Low cardinality can select a dictionary of values with bit-packed
    # indices even though the logical type is the same.
    path = work / "dictionary.lance"
    low_cardinality = pa.table({"caption": ["name"] * 1200})
    with lf.LanceFileWriter(str(path), low_cardinality.schema, version="2.1") as writer:
        writer.write_batch(low_cardinality)
    generate(path, error="unsupported dictionary")
    assert not Path(f"{path}.substrait").exists()

    # Deletions split a compressed run in two. The remaining ranges must
    # still select the correct codes from the original page dictionary.
    path = work / "fsst-dataset.lance"
    values = np.random.default_rng(22).random(len(table) * 8, dtype=np.float32)
    mixed = table.append_column(
        "embedding", pa.FixedSizeListArray.from_arrays(pa.array(values), 8)
    )
    ds = lance.write_dataset(mixed, path, data_storage_version="2.1")
    ds.delete("caption IN ('abc🎈北京1', 'abc🎈北京2', 'abc🎈北京3001')")
    generate(path)
    captions = indexed_columns(path)[0]
    assert any(s.HasField("fsst") for s in captions)
    reference = ds.to_table()
    assert len(reference) == len(table) - 3
    compare(path, reference)
    assert (
        sql(
            f"SELECT count(*) FROM {scan(path)} WHERE caption = 'abc🎈北京3' "
            "AND array_inner_product(embedding,embedding) > 0"
        ).strip()
        == "1"
    )
    print(
        "PASS FSST symbol table and code integrity, projected UTF-8 and binary, deletes"
    )


def changed_file(path, source, offset=0):
    saved = path.read_bytes()
    try:
        path.write_bytes(
            saved[:offset] + bytes([saved[offset] ^ 1]) + saved[offset + 1 :]
        )
        sql(f"SELECT count(*) FROM {source}", "HashMismatch")
    finally:
        path.write_bytes(saved)


def snapshots(work):
    path = work / "points.lance"
    table = sample()
    ds = lance.write_dataset(
        table, path, max_rows_per_file=4, data_storage_version="2.1"
    )
    assert len(ds.get_fragments()) == 2
    generate(path)
    generate(path, 1)
    compare(path, table)
    ds.delete("id=1")
    assert ds.version == 2
    sql(f"SELECT count(*) FROM {scan(path)}", "HashMismatch")
    generate(path)
    generate(path, 2)
    compare(path, ds.to_table())
    compare(path, table, 1)
    # Pinned explicit plans must match the requested snapshot, independent
    # of the name of the plan file or the latest available version.
    pinned = f"{path}.v1.substrait"
    assert sql(f"SELECT count(*) FROM {scan(path, 1, pinned)} WHERE id=1").strip() == "1"
    sql(f"SELECT count(*) FROM {scan(path, 2, pinned)}", "HashMismatch")
    assert sql(f"SELECT count(*) FROM {scan(path)} WHERE id=1").strip() == "0"
    deletion = next(f.deletion_file() for f in ds.get_fragments() if f.deletion_file())
    changed_file(path / deletion, scan(path, 2))
    changed_file(path / "_versions" / f"{(1 << 64) - 3:020d}.manifest", scan(path))
    changed_file(next((path / "data").glob("*.lance")), scan(path, 1))
    # Version binding is independent of the adjacent plan's filename.
    Path(f"{path}.v99.substrait").write_bytes(
        Path(f"{path}.v1.substrait").read_bytes()
    )
    sql(f"SELECT count(*) FROM {scan(path, 99)}", "HashMismatch")
    ds = lance.write_dataset(table, path, mode="append")
    sql(f"SELECT count(*) FROM {scan(path)}", "HashMismatch")
    generate(path)
    compare(path, ds.to_table())
    compare(path, lance.dataset(path, version=2).to_table(), 2)
    ds.delete("true")
    generate(path)
    compare(path, ds.to_table())
    compare(path, table, 1)
    print(
        "PASS stale heads, corrupt manifest/deletion/fragment, swapped snapshot, empty head"
    )


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="loom-ai-") as directory:
        external_kernel(Path(directory))
        data_files(Path(directory))
        snapshots(Path(directory))
        fsst_files(Path(directory))
