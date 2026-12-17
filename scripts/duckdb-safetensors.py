"""Read real SafeTensors bytes with the existing Loom DuckDB extension."""

import argparse
import csv
import hashlib
import json
import os
from pathlib import Path
import shutil
import statistics
import subprocess
import tempfile
import time

import numpy as np
import pyarrow.parquet as pq
from safetensors import safe_open
from safetensors.numpy import save_file

ROOT = Path(__file__).resolve().parents[1]
CLI = ROOT / "target/release/loom"
EXT = Path(
    os.environ.get(
        "LOOM_DUCKDB_EXTENSION", ROOT / "contrib/duckdb-ext/build/loom.duckdb_extension"
    )
).resolve()
DUCKDB = os.environ.get("DUCKDB_CLI") or (
    ROOT / ".tools/duckdb" if (ROOT / ".tools/duckdb").exists() else "duckdb"
)
DUCKDB = Path(shutil.which(str(DUCKDB)) or DUCKDB).resolve()
WEIGHT = "embeddings.word_embeddings.weight"
DECODER = "loom_decode_sql(getvariable('decoder'))"
MODES = ("fixed_width", "indexed")
THREADS = 4
DUCK_ARGS = [DUCKDB, "-no-init", "-batch", "-bail", "-csv", "-noheader"]


def digest(path):
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def q(path):
    return "'" + str(path).replace("'", "''") + "'"


LOAD = f"LOAD {q(EXT)}; SET threads={THREADS}; "


def run(args, cwd=None, error=None):
    p = subprocess.run(args, cwd=cwd, capture_output=True, text=True)
    if error:
        assert p.returncode != 0 and error.lower() in p.stderr.lower(), (args, p.stderr)
    else:
        assert p.returncode == 0, (args, p.stderr)
    return p.stdout.strip()


def query(sql, cwd=None, error=None, native=False):
    args = DUCK_ARGS.copy()
    if not native:
        args.append("-unsigned")
        sql = LOAD + sql
    return run([*args, "-c", sql], cwd=cwd, error=error)


def descriptor(path, mode):
    suffix = ".fixed-width" if mode == "fixed_width" else ""
    return Path(f"{path}{suffix}.substrait")


def scan_sql(path, mode):
    option = (
        f", substrait := {q(descriptor(path, mode))}" if mode == "fixed_width" else ""
    )
    return f"loom_scan({q(path)}{option})"


def generate(path, mode, tensor=None, error=None):
    args = [CLI, "sidecar", "generate", path]
    if tensor is not None:
        args.extend(["--tensor", tensor])
    if mode == "fixed_width":
        args.extend(["--format", "fixed-width"])
    run(args, error=error)


def native_control(path):
    query(f"SELECT count(*) FROM {q(path)}", error="No extension found", native=True)
    query(
        f"SELECT count(*) FROM read_safetensors({q(path)})",
        error="does not exist",
        native=True,
    )
    print(f"PASS stock DuckDB rejected {path.name} by path and by read_safetensors")


def compare(path, work, mode, selected=None):
    before = digest(path)
    generate(path, mode, selected)
    assert before == digest(path)
    sidecar = descriptor(path, mode)
    scan = scan_sql(path, mode)
    # Only export the SQL result. DuckDB reads the checkpoint in place.
    out = work / "observed.parquet"
    query(
        f"COPY (SELECT * FROM {scan} WITH ORDINALITY ORDER BY ordinality) TO {q(out)} (FORMAT PARQUET, COMPRESSION UNCOMPRESSED)"
    )
    got = pq.read_table(out)
    np.testing.assert_array_equal(
        got["ordinality"].to_numpy(), np.arange(1, len(got) + 1)
    )
    total = 0
    with safe_open(path, framework="np") as reference:
        names = [selected] if selected else reference.keys()
        assert sorted(got.column_names) == sorted([*names, "ordinality"])
        for name in names:
            wanted = reference.get_tensor(name)
            col = got[name].combine_chunks()
            assert col.null_count == 0
            if wanted.ndim == 2:
                assert col.values.null_count == 0
                assert np.all(np.diff(col.offsets.to_numpy()) == wanted.shape[1])
                col = col.values
            observed = col.to_numpy().reshape(wanted.shape)
            assert observed.dtype == wanted.dtype
            assert observed.tobytes() == wanted.tobytes(), name
            total += wanted.size
    print(
        f"PASS {mode} {path.name} rows={len(got)} exact_values={total} host={path.stat().st_size} descriptor={sidecar.stat().st_size}"
    )


def decoder_setup(path):
    sql = ROOT / "scripts/duckdb-safetensors.sql"
    return (
        f"SET VARIABLE checkpoint = {q(path)}; "
        f"SET VARIABLE decoder = (SELECT content FROM read_text({q(sql)})); "
    )


def compare_decoder(path, work):
    setup = decoder_setup(path)
    route = query(
        setup
        + "SELECT route, plan IS NULL FROM loom_decode_info(getvariable('decoder'))"
    )
    assert route == "duckdb,true", route
    out = work / "decoder.parquet"
    query(
        setup + f"COPY (SELECT * FROM {DECODER} ORDER BY tensor, row_id) "
        f"TO {q(out)} (FORMAT PARQUET, COMPRESSION UNCOMPRESSED)"
    )
    got = pq.read_table(out)
    offset = total = 0
    with safe_open(path, framework="np") as sdk:
        names = sorted(sdk.keys())
        for name in names:
            expected = sdk.get_tensor(name)
            rows = 1 if expected.ndim == 1 else len(expected)
            part = got.slice(offset, rows)
            assert part["tensor"].to_pylist() == [name] * rows
            assert part["shape"].to_pylist() == [list(expected.shape)] * rows
            assert part["row_id"].to_pylist() == list(range(rows))
            dtype = "F32" if expected.dtype == np.float32 else "I64"
            assert part["dtype"].to_pylist() == [dtype] * rows
            col = part[dtype.lower()].combine_chunks()
            assert np.all(np.diff(col.offsets.to_numpy()) == expected.shape[-1])
            values = col.flatten().to_numpy()
            assert values.dtype == expected.dtype
            assert values.tobytes() == expected.tobytes(), name
            total += expected.size
            offset += rows
    assert offset == len(got)
    print(f"PASS SQL fallback {path.name} tensors={len(names)} exact_values={total}")


def fixtures(work):
    sample = work / "decoder.safetensors"
    save_file(
        {
            "ids": np.array([-(2**63), -1, 2**32, 2**63 - 1], dtype=np.int64),
            "weights": np.array([[1.0, -0.0], [-0.5, 0.125]], dtype=np.float32),
        },
        sample,
        metadata={"source": "sql"},
    )
    compare_decoder(sample, work)
    sample.write_bytes(sample.read_bytes()[:-1])
    query(decoder_setup(sample) + f"SELECT * FROM {DECODER}", error="layout")
    sample.write_bytes(b"\xff" * 8)
    query(decoder_setup(sample) + f"SELECT * FROM {DECODER}", error="header length")

    path = work / "vectors.safetensors"
    rng = np.random.default_rng(7)
    n = 33777
    save_file(
        {
            "id": np.arange(n, dtype=np.int64),
            "group_id": rng.integers(0, 8, n, dtype=np.int32),
            "score": rng.normal(size=n),
            "embedding": rng.normal(size=(n, 32)).astype(np.float32),
        },
        path,
        metadata={"source": "loom test"},
    )
    native_control(path)
    for mode in MODES:
        compare(path, work, mode)
        if mode == "fixed_width":
            assert not descriptor(path, "indexed").exists()
        assert (
            query(
                f"SELECT typeof(embedding),count(*) FROM {scan_sql(path, mode)} WHERE id>=32768 GROUP BY ALL"
            )
            == "FLOAT[32],1009"
        )

    # Both profiles support an explicit path. A bad explicit plan must never
    # fall back to the valid, automatically discovered IndexedScan sibling.
    indexed = descriptor(path, "indexed")
    moved = indexed.rename(work / "explicit-indexed.substrait")
    explicit = f"SELECT count(*) FROM loom_scan({q(path)}, substrait := {q(moved)})"
    assert query(explicit) == str(n)
    query("SET enable_external_access=false; " + explicit, error="disabled")
    plan = descriptor(path, "fixed_width")
    shutil.copyfile(plan, indexed)
    implicit = f"SELECT count(*) FROM loom_scan({q(path)})"
    assert query(implicit) == str(n)
    query("SET enable_external_access=false; " + implicit, error="disabled")
    moved.replace(indexed)
    # The MCP backend allows only these two host-selected paths.
    for single in (path, indexed):
        query(
            f"SET allowed_paths=[{q(single)}]; SET enable_external_access=false; " + implicit,
            error="disabled",
        )
    restricted = f"SET allowed_paths=[{q(path)}, {q(indexed)}]; SET enable_external_access=false; "
    assert query(restricted + implicit) == str(n)
    sql = f"SELECT count(*) FROM {scan_sql(path, 'fixed_width')}"
    query(restricted + sql, error="disabled")
    query("SET enable_external_access=false; " + sql, error="disabled")
    query(sql[:-1] + ", version := 1)", error="without version")
    for bad in [
        plan.read_bytes()[:-1],
        indexed.read_bytes()[:-1],
        b'\x06\x00\x00\x00LIX1{}\x00\x00',  # retired length-prefixed JSON overlay
        bytes(65537),
    ]:
        plan.write_bytes(bad)
        query(sql, error="substrait/rejected")

    # Bind the whole file, including bytes of an unselected tensor.
    original = path.read_bytes()
    header_len = int.from_bytes(original[:8], "little")
    start = 8 + header_len
    id_offset = start + json.loads(original[8:start])["id"]["data_offsets"][0]
    altered = bytearray(original)
    altered[id_offset] ^= 1
    for mode in MODES:
        generate(path, mode, "embedding")
        path.write_bytes(altered)
        query(f"SELECT count(*) FROM {scan_sql(path, mode)}", error="HashMismatch")
        path.write_bytes(original)

    checkpoint = work / "mixed.safetensors"
    save_file(
        {"b": np.zeros(3, dtype=np.float32), "W": np.eye(5, dtype=np.float32)},
        checkpoint,
    )
    broken = work / "broken.safetensors"
    broken.write_bytes(b"\xff" * 8)
    empty = work / "empty.safetensors"
    save_file({"v": np.empty((0, 3), dtype=np.float32)}, empty)
    for mode in MODES:
        generate(checkpoint, mode, error="row counts differ")
        generate(checkpoint, mode, "absent", error="unknown tensor")
        assert not descriptor(checkpoint, mode).exists()
        compare(checkpoint, work, mode, "W")
        descriptor(checkpoint, mode).write_bytes(descriptor(path, mode).read_bytes())
        query(
            f"SELECT count(*) FROM {scan_sql(checkpoint, mode)}", error="HashMismatch"
        )
        generate(broken, mode, error="header length")
        assert not descriptor(broken, mode).exists()
        generate(empty, mode)
        assert query(f"SELECT count(*) FROM {scan_sql(empty, mode)}") == "0"
    print(
        "PASS selection, projection, empty tensors, malformed inputs, changed bytes and swapped plans"
    )


def paired(n):
    # Alternate AB and BA to balance process startup and thermal drift.
    for i in range(n):
        yield from (MODES if i % 2 == 0 else reversed(MODES))


def profiles(raw):
    decoder = json.JSONDecoder()
    raw = raw.strip()
    while raw:
        profile, end = decoder.raw_decode(raw)
        yield profile
        raw = raw[end:].strip()


def scan_nodes(node):
    if node.get("operator_name") == "LOOM_SCAN":
        yield node
    for child in node["children"]:
        yield from scan_nodes(child)


def profile_top5(directory, queries, reference, results, prepared):
    statements = [LOAD]
    if prepared:
        # read_csv causes DuckDB to rebind even on EXECUTE. Cache only the
        # vocabulary so the prepared scan still reads all the original weights.
        for mode, sql in queries.items():
            tokens = sql.split("tokens AS MATERIALIZED (")[1].split("), query AS (")[0]
            if mode == MODES[0]:
                statements.append(f"CREATE TEMP TABLE vocab_cache AS {tokens};")
            cached = sql.replace(tokens, "SELECT * FROM vocab_cache")
            statements.append(f"PREPARE p_{mode} AS {cached}")
        queries = {mode: f"EXECUTE p_{mode};" for mode in MODES}
    statements += [
        "PRAGMA profiling_mode='detailed';",
        "PRAGMA enable_profiling='json';",
    ]
    order = list(paired(34 if prepared else 18))
    statements.extend(queries[m] for m in order)
    p = subprocess.run(
        [*DUCK_ARGS, "-unsigned"],
        input="\n".join(statements) + "\n",
        cwd=directory,
        text=True,
        capture_output=True,
    )
    assert p.returncode == 0, p.stderr
    assert p.stdout.splitlines() == reference.splitlines() * len(order)
    stage = "prepared" if prepared else "adhoc"
    for i, (mode, profile) in enumerate(zip(order, profiles(p.stderr), strict=True)):
        if i < 4:  # Two warm-up runs per mode.
            continue
        (scan,) = scan_nodes(profile)
        assert scan["operator_cardinality"] == 30522
        for metric, seconds in (
            ("top5", profile["latency"]),
            ("bind", profile["planner_binding"]),
            ("scan", scan["operator_timing"]),
        ):
            results[mode].setdefault(f"{stage}_{metric}", []).append(seconds * 1000)


def benchmark(directory, queries, reference):
    path = directory / "model.safetensors"
    results = {m: {} for m in MODES}
    for stage in ("generate", "fresh_cli_top5"):
        for mode in paired(16):
            start = time.perf_counter_ns()
            if stage == "generate":
                generate(path, mode, WEIGHT)
            else:
                actual = query(queries[mode], cwd=directory)
            ms = (time.perf_counter_ns() - start) / 1e6
            if stage == "fresh_cli_top5":
                assert actual == reference
            results[mode].setdefault(stage, []).append(ms)
    for prepared in (False, True):
        profile_top5(directory, queries, reference, results, prepared)
    summary = {}
    for stage in results["indexed"]:
        medians = {m: statistics.median(results[m][stage]) for m in MODES}
        delta = 100 * (medians["fixed_width"] / medians["indexed"] - 1)
        summary[stage] = medians
        print(
            f"{stage:18} n={len(results['indexed'][stage]):2} median ms "
            f"IndexedScan={medians['indexed']:.4f} FixedWidthScan={medians['fixed_width']:.4f} delta={delta:+.2f}%"
        )
    return {
        "duckdb": run([DUCKDB, "-version"]),
        "extension_sha256": digest(EXT),
        "model_sha256": digest(path),
        "vocab_sha256": digest(directory / "vocab.txt"),
        "tensor": WEIGHT,
        "threads": THREADS,
        "top5": list(csv.reader(reference.splitlines())),
        "descriptor_bytes": {m: descriptor(path, m).stat().st_size for m in MODES},
        "median_ms": summary,
        "samples_ms": results,
    }


def minilm(directory, work):
    path = directory / "model.safetensors"
    vocab = (directory / "vocab.txt").read_text().splitlines()
    native_control(path)
    sql = (ROOT / "scripts/duckdb-minilm.sql").read_text()
    compare_decoder(path, work)
    # Reuse the exact same vocabulary, distance and ordering as the plan test.
    tail = sql.split("), tokens AS MATERIALIZED (", 1)[1]
    sql_result = query(
        decoder_setup(path)
        + "WITH weights AS MATERIALIZED ("
        + f"SELECT row_id + 1 AS ordinality, f32::FLOAT[384] AS vec FROM {DECODER} "
        + f"WHERE tensor = {q(WEIGHT)}), tokens AS MATERIALIZED ({tail}",
        cwd=directory,
    )
    queries = {}
    baseline = None
    for mode in MODES:
        compare(path, work, mode, WEIGHT)
        assert (
            query(f'SELECT typeof("{WEIGHT}") FROM {scan_sql(path, mode)} LIMIT 1')
            == "FLOAT[384]"
        )
        queries[mode] = sql.replace(
            scan_sql(path.name, "indexed"), scan_sql(path.name, mode)
        )
        actual = query(queries[mode], cwd=directory)
        if baseline is None:
            baseline = actual
        assert actual == baseline
    assert queries["indexed"] != queries["fixed_width"]
    assert sql_result == baseline
    result = list(csv.reader(baseline.splitlines()))
    with safe_open(path, framework="np") as f:
        w = f.get_tensor(WEIGHT).astype(np.float64)
    assert w.shape == (len(vocab), 384)
    w /= np.linalg.norm(w, axis=1, keepdims=True)
    anchor = vocab.index("paris")
    scores = w @ w[anchor]
    scores[anchor] = -np.inf
    best = np.argsort(-scores, kind="stable")[:5]
    assert [int(row[0]) for row in result] == best.tolist()
    assert [row[1] for row in result] == [vocab[i] for i in best]
    np.testing.assert_allclose(
        [float(row[2]) for row in result], scores[best], atol=2e-6, rtol=0
    )
    print("PASS MiniLM token neighbors for paris")
    for row in result:
        print(*row)
    return benchmark(directory, queries, baseline)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--minilm",
        type=Path,
        help="directory with model.safetensors and vocab.txt, writes both adjacent plans",
    )
    parser.add_argument("--json", type=Path, help="write raw MiniLM benchmark samples")
    args = parser.parse_args()
    if args.json and not args.minilm:
        parser.error("--json requires --minilm")
    extension = digest(EXT)
    print("DuckDB", run([DUCKDB, "-version"]), "extension SHA-256", extension)
    with tempfile.TemporaryDirectory(prefix="loom-safetensors-") as d:
        fixtures(Path(d))
        if args.minilm:
            report = minilm(args.minilm.resolve(), Path(d))
            if args.json:
                args.json.write_text(json.dumps(report, indent=2) + "\n")
    assert digest(EXT) == extension
