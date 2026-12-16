"""Read real SafeTensors bytes with the existing Loom DuckDB extension."""

import argparse
import csv
import hashlib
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


def digest(path):
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def q(path):
    return "'" + str(path).replace("'", "''") + "'"


def run(args, cwd=None, error=None):
    p = subprocess.run(args, cwd=cwd, capture_output=True, text=True)
    if error:
        assert p.returncode != 0 and error.lower() in p.stderr.lower(), (args, p.stderr)
    else:
        assert p.returncode == 0, (args, p.stderr)
    return p.stdout.strip()


def query(sql, cwd=None, error=None, native=False):
    args = [DUCKDB, "-bail", "-csv", "-noheader"]
    if not native:
        args.append("-unsigned")
        sql = f"LOAD {q(EXT)}; SET threads=4; " + sql
    return run([*args, "-c", sql], cwd=cwd, error=error)


def generate(path, tensor=None, error=None):
    args = [CLI, "sidecar", "generate", path]
    if tensor is not None:
        args.extend(["--tensor", tensor])
    run(args, error=error)


def native_control(path):
    query(f"SELECT count(*) FROM {q(path)}", error="No extension found", native=True)
    query(
        f"SELECT count(*) FROM read_safetensors({q(path)})",
        error="does not exist",
        native=True,
    )
    print(f"PASS stock DuckDB rejected {path.name} by path and by read_safetensors")


def compare(path, work, selected=None):
    before = digest(path)
    start = time.perf_counter()
    generate(path, selected)
    gen_ms = (time.perf_counter() - start) * 1000
    assert before == digest(path)
    sidecar = Path(f"{path}.loomsidecar")
    scan = f"loom_scan({q(path)})"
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
        f"PASS {path.name} rows={len(got)} exact_values={total} host={path.stat().st_size} sidecar={sidecar.stat().st_size} generate_ms={gen_ms:.2f}"
    )


def fixtures(work):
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
    compare(path, work)
    assert (
        query(
            f"SELECT typeof(embedding),count(*) FROM loom_scan({q(path)}) WHERE id>=32768 GROUP BY ALL"
        )
        == "FLOAT[32],1009"
    )
    # Bind the whole original file, even when only one tensor is requested.
    generate(path, "embedding")
    original = path.read_bytes()
    altered = bytearray(original)
    altered[-1] ^= 1
    path.write_bytes(altered)
    query(f"SELECT count(*) FROM loom_scan({q(path)})", error="HashMismatch")
    path.write_bytes(original)
    checkpoint = work / "mixed.safetensors"
    save_file(
        {"b": np.zeros(3, dtype=np.float32), "W": np.eye(5, dtype=np.float32)},
        checkpoint,
    )
    generate(checkpoint, error="row counts differ")
    generate(checkpoint, "absent", error="unknown tensor")
    assert not Path(f"{checkpoint}.loomsidecar").exists()
    compare(checkpoint, work, "W")
    Path(f"{checkpoint}.loomsidecar").write_bytes(
        Path(f"{path}.loomsidecar").read_bytes()
    )
    query(f"SELECT count(*) FROM loom_scan({q(checkpoint)})", error="HashMismatch")
    broken = work / "broken.safetensors"
    broken.write_bytes(b"\xff" * 8)
    generate(broken, error="header length")
    assert not Path(f"{broken}.loomsidecar").exists()
    print(
        "PASS selection, projection, malformed header, changed bytes and swapped sidecar"
    )


def minilm(directory, work):
    path = directory / "model.safetensors"
    vocab = (directory / "vocab.txt").read_text().splitlines()
    native_control(path)
    compare(path, work, WEIGHT)
    assert (
        query(f'SELECT typeof("{WEIGHT}") FROM loom_scan({q(path)}) LIMIT 1')
        == "FLOAT[384]"
    )
    sql = (ROOT / "scripts/duckdb-minilm.sql").read_text()
    # The byte comparison already warmed the filesystem cache. Each measured
    # query still starts a new DuckDB process and binds the original file.
    baseline = query(sql, cwd=directory)
    elapsed = []
    for _ in range(7):
        start = time.perf_counter()
        actual = query(sql, cwd=directory)
        elapsed.append((time.perf_counter() - start) * 1000)
        assert actual == baseline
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
    print(
        f"PASS MiniLM token neighbors for paris, 7 CLI runs including LOAD and bind, "
        f"median {statistics.median(elapsed):.2f} ms (range {min(elapsed):.2f}–{max(elapsed):.2f})"
    )
    for row in result:
        print(*row)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--minilm",
        type=Path,
        help="directory with model.safetensors and vocab.txt, writes the adjacent sidecar",
    )
    args = parser.parse_args()
    extension = digest(EXT)
    print("DuckDB", run([DUCKDB, "-version"]), "extension SHA-256", extension)
    with tempfile.TemporaryDirectory(prefix="loom-safetensors-") as d:
        fixtures(Path(d))
        if args.minilm:
            minilm(args.minilm.resolve(), Path(d))
    assert digest(EXT) == extension
