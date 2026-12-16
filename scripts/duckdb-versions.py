"""Exercise one already-built DuckDB extension against real Parquet and Lance versions."""

import hashlib
import os
from pathlib import Path
import shutil
import struct
import subprocess
import tempfile

import lance.file as lf
import numpy as np
import pyarrow as pa
import pyarrow.compute as pc
import pyarrow.csv as csv
import pyarrow.parquet as pq

ROOT = Path(__file__).resolve().parents[1]
CLI = ROOT / "target/release/loom"
FROZEN = os.environ.get("LOOM_FROZEN_ROOT")
EXT = (
    Path(FROZEN) if FROZEN else ROOT
) / "contrib/duckdb-ext/build/loom.duckdb_extension"
DUCKDB = os.environ.get("DUCKDB_CLI") or (
    ROOT / ".tools/duckdb" if (ROOT / ".tools/duckdb").exists() else "duckdb"
)
ROWS = 131_101  # Five scan partitions, partial last vector and mini-block.


def quoted(path):
    return "'" + str(path).replace("'", "''") + "'"


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def sidecar(path):
    return Path(f"{path}.loomsidecar")


def run(command, error=None):
    result = subprocess.run(command, capture_output=True, text=True)
    if error is None and result.returncode == 0:
        return result.stdout
    if error and result.returncode != 0 and error in result.stderr:
        return
    raise AssertionError(
        f"Expected {error or 'success'}: {result.stdout} {result.stderr}"
    )


def sql(statements, error=None):
    # Native readers run only in Python. No extension installation during SQL.
    setup = f"LOAD {quoted(EXT)}; SET autoinstall_known_extensions=false; SET autoload_known_extensions=false;"
    return run([DUCKDB, "-unsigned", "-bail", "-c", setup + statements], error)


def files(work):
    schema = pa.schema(
        [
            pa.field("id", pa.int32(), False),
            pa.field("score", pa.int64(), False),
            pa.field("ratio32", pa.float32(), False),
            pa.field("ratio64", pa.float64(), False),
        ]
    )
    old = pa.table(
        [[1, 2, 3], [10, 20, 30], [1.25, -2.5, 3.75], [1.5, 2.5, 3.5]], schema=schema
    )
    fixtures = ROOT / "crates"
    parquet = fixtures / "loom-parquet-ingress/tests/fixtures/plain-pyarrow-15.parquet"
    lance = fixtures / "loom-lance-ingress/tests/fixtures/legacy/legacy-v1.lance/data"
    yield Path(shutil.copy(parquet, work)), "1.0", old
    yield (
        Path(shutil.copy(next(lance.glob("*.lance")), work / "rust-lance-6.lance")),
        "2.1",
        old,
    )

    rng = np.random.default_rng(13)
    table = pa.table(
        [
            rng.integers(-(2**31), 2**31, ROWS, dtype=np.int32),
            rng.integers(-(2**63), 2**63, ROWS, dtype=np.int64),
            rng.standard_normal(ROWS, dtype=np.float32),
            rng.standard_normal(ROWS),
        ],
        schema=schema,
    )
    # Format version and page version are independent Parquet writer settings.
    for version in ("1.0", "2.6"):
        for page in ("1.0", "2.0"):
            path = work / f"parquet-{version}-page-{page}.parquet"
            pq.write_table(
                table,
                path,
                version=version,
                data_page_version=page,
                compression=None,
                use_dictionary=False,
                write_page_checksum=True,
                row_group_size=17_003,
                data_page_size=8192,
            )
            yield path, version, table
    for version in ("2.0", "2.1", "2.2"):
        path = work / f"lance-{version}.lance"
        # Include a multi-page file with both full and partial final blocks.
        with lf.LanceFileWriter(
            str(path), schema, version=version, data_cache_bytes=8192
        ) as writer:
            for batch in table.to_batches(max_chunksize=16_384):
                writer.write_batch(batch)
        yield path, version, table


def native(path, version):
    if path.suffix == ".parquet":
        reader = pq.ParquetFile(path)
        assert reader.metadata.format_version == version
        if path.name.startswith("plain-"):
            assert "15.0.2" in reader.metadata.created_by
        return reader.read()
    major, minor, magic = struct.unpack("<HH4s", path.read_bytes()[-8:])
    assert magic == b"LANC"
    assert (major, minor) == {"2.0": (0, 3), "2.1": (2, 1), "2.2": (2, 2)}[version]
    return lf.LanceFileReader(str(path)).read_all().to_table()


def legacy_reader(path, version, reference):
    """Use a separate process so only the selected native libraries are loaded."""
    python = os.environ.get("LOOM_LEGACY_PYTHON")
    if not python:
        return
    probe = """
import hashlib, sys
import lance.file as lf
import pyarrow.parquet as pq
path = sys.argv[1]
table = pq.read_table(path) if path.endswith(".parquet") else lf.LanceFileReader(path).read_all().to_table()
print(hashlib.sha256(b"".join(c.to_numpy().tobytes() for c in table.columns)).hexdigest())
"""
    # The historical reader has an incompatible PageLayout type URL in
    # 2.1 and rejects the 2.2 trailer. Do not count unrelated failures.
    reason = None
    if path.suffix == ".lance":
        reason = {
            "2.1": "lance.encodings21.PageLayout",
            "2.2": "Unknown Lance storage version: 2.2",
        }.get(version)
    actual = run([python, "-c", probe, path], reason)
    if reason:
        print(f"CONTROL {path.name} rejected by old reader ({reason})")
    else:
        values = b"".join(c.to_numpy().tobytes() for c in reference.columns)
        assert actual.strip() == hashlib.sha256(values).hexdigest(), path
        print(f"CONTROL {path.name} old reader values match")


def compare(work):
    extension = digest(EXT)
    statements = []
    checks = []
    for path, version, expected in files(work):
        original = digest(path)
        reference = native(path, version)
        assert reference.equals(expected), path
        legacy_reader(path, version, reference)
        if FROZEN:
            # The historical producer cannot generate sidecars for these layouts.
            old = Path(FROZEN) / "target/release/loom"
            reason = (
                "missing PAR1"
                if path.suffix == ".lance"
                else (
                    "expected INT32 or INT64"
                    if reference.num_rows == 3
                    else "expected exactly one row group"
                )
            )
            run([old, "sidecar", "generate", path], reason)
            assert not sidecar(path).exists()
        run([CLI, "sidecar", "generate", path])
        scan = f"loom_scan({quoted(path)})"
        filtered = sum(v for v in reference["score"].to_pylist() if v < 0)
        selected = reference.filter(pc.less(reference["id"], 0))
        max_ratio = pc.max(selected["ratio64"]).as_py()
        expected_max = "NULL" if max_ratio is None else repr(max_ratio)
        for threads in (1,) if FROZEN else (1, 4):
            output = work / f"{path.name}-{threads}.csv"
            # Only the SQL result goes to CSV, never the input to loom_scan.
            statements.append(f"""
                SET threads={threads};
                COPY (FROM {scan} WITH ORDINALITY) TO {quoted(output)} (FORMAT CSV);
                SELECT CASE WHEN typeof(id)='INTEGER' AND typeof(score)='BIGINT'
                    AND typeof(ratio32)='FLOAT' AND typeof(ratio64)='DOUBLE'
                    THEN true ELSE error('type mismatch') END FROM {scan} LIMIT 1;
                SELECT CASE WHEN count(*)={reference.num_rows}
                    AND coalesce(sum(score) FILTER (WHERE score < 0),0)={filtered}
                    THEN true ELSE error('projected aggregate mismatch') END FROM {scan};
                SELECT CASE WHEN count(*) = {selected.num_rows}
                    AND max(ratio64) IS NOT DISTINCT FROM {expected_max}
                    THEN true ELSE error('filtered row count mismatch') END
                    FROM (SELECT ratio64, id FROM {scan} WHERE id < 0);
            """)
            checks.append((path, original, reference, output))
    # One process, one LOAD for all successful scans across all file versions.
    statements.append(f"EXPLAIN SELECT sum(score) FROM {scan};")
    plans = sql("".join(statements))
    if not FROZEN:
        assert "Projections: score" in plans, plans[-1000:]
    assert digest(EXT) == extension
    print(f"DuckDB extension SHA-256 {extension}")
    for path, original, reference, output in checks:
        assert digest(path) == original, f"modified host {path}"
        result = csv.read_csv(
            output, convert_options=csv.ConvertOptions(column_types=reference.schema)
        )
        assert result.column_names == [*reference.column_names, "ordinality"]
        np.testing.assert_array_equal(
            result["ordinality"].to_numpy(), np.arange(1, reference.num_rows + 1)
        )
        for name in reference.column_names:
            assert result[name].equals(reference[name]), (output.name, name)
        if FROZEN or output.name.endswith("-4.csv"):
            print(
                f"PASS {path.name} rows={reference.num_rows} threads={'1 frozen' if FROZEN else '1,4'} "
                f"host={path.stat().st_size} sidecar={sidecar(path).stat().st_size}"
            )


def negative(work):
    for source, other in [
        ("parquet-1.0-page-1.0.parquet", "parquet-2.6-page-2.0.parquet"),
        ("lance-2.0.lance", "lance-2.1.lance"),
    ]:
        # Identical logical values must not let another version's binding pass.
        host = work / source
        scan = f"loom_scan({quoted(host)})"
        shutil.copy(sidecar(work / other), sidecar(host))
        sql(f"SELECT count(*) FROM {scan}", "HashMismatch")
        run([CLI, "sidecar", "generate", host])
        with host.open("r+b") as f:
            f.seek(4096)
            byte = f.read(1)[0]
            f.seek(4096)
            f.write(bytes([byte ^ 1]))
        sql(f"SELECT sum(score) FROM {scan}", "HashMismatch")
        print(f"PASS {source} rejects swapped sidecar and changed bytes")
    unknown = work / "unknown.lance"
    data = bytearray((work / "lance-2.1.lance").read_bytes())
    data[-6:-4] = b"\xff\xff"
    unknown.write_bytes(data)
    run([CLI, "sidecar", "generate", unknown], "unsupported Lance trailer")
    assert not sidecar(unknown).exists()
    print("PASS unknown Lance version rejected")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="loom-versions-") as directory:
        compare(Path(directory))
        negative(Path(directory))
