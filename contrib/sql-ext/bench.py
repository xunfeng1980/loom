"""Compare both backends of one release binary. No Python packages required."""
import json
import statistics
import struct
import subprocess
import sys
import tempfile
import time
from pathlib import Path


def generate(path):
    value = 100
    deltas = bytes([3, 2, 4, 255, 254, 249, 127, 130]) * 125_000
    path.write_bytes(struct.pack("<i", value) + deltas[:-1])
    total = fused = 0
    for delta in deltas[:-1]:
        value += delta if delta < 128 else delta - 256
        if value > 103:
            total += value
            fused += value * 3 + 7
    return {"foozip": total, "fused": fused}


def measure(binary, path, query, backend, expected):
    sql = Path(__file__).parent / "examples" / f"{query}.sql"
    cmd = [binary, sql, "--input", path, "--backend", backend]
    wall = []
    for _ in range(8):
        start = time.perf_counter_ns()
        result = subprocess.run(cmd, check=True, stdout=subprocess.PIPE)
        wall.append((time.perf_counter_ns() - start) / 1e6)
        if json.loads(result.stdout)["rows"] != [[expected]]:
            raise RuntimeError(f"wrong {backend} result for {query}")

    run = subprocess.run(cmd + ["--repeat", "12"], check=True, capture_output=True, text=True)
    if json.loads(run.stdout)["rows"] != [[expected]]:
        raise RuntimeError(f"wrong repeated {backend} result for {query}")
    if backend == "jit" and "cache_hits=11" not in run.stderr:
        raise RuntimeError(f"expected 11 cache hits, got {run.stderr}")
    print(f"{query} total={expected} process_median_ms={statistics.median(wall[1:]):.3f}")
    print(run.stderr.strip())


if __name__ == "__main__":
    if len(sys.argv) != 2:
        raise SystemExit("Usage: python3 bench.py /path/to/loom-sql")
    with tempfile.TemporaryDirectory() as tmp:
        sample = Path(tmp) / "million.bin"
        for name, total in generate(sample).items():
            for mode in ("interp", "jit"):
                measure(sys.argv[1], sample, name, mode, total)
