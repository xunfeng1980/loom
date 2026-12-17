#!/usr/bin/env python3
"""Exercise the release CLI on the same variable records in small and large files."""

import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]
LOOM = Path(os.environ.get("LOOM", ROOT / "target/release/loom")).resolve()
SAMPLES = ROOT / "assets/program-distribution/kaitai"


def measure(command, tmp):
    # wait4 reports this process's own peak, independent of previous runs.
    with (tmp / "stdout").open("wb") as out, (tmp / "stderr").open("wb") as err:
        start = time.perf_counter()
        with subprocess.Popen(command, stdout=out, stderr=err) as proc:
            _, status, usage = os.wait4(proc.pid, 0)
            proc.returncode = os.waitstatus_to_exitcode(status)
        elapsed = (time.perf_counter() - start) * 1000
    if proc.returncode:
        raise RuntimeError((tmp / "stderr").read_text())
    mib = usage.ru_maxrss / (1048576 if sys.platform == "darwin" else 1024)
    return json.loads((tmp / "stdout").read_text())["rows"], elapsed, mib


def run(tmp):
    sql = tmp / "aggregate.sql"
    sql.write_text(
        "SELECT count(*), sum(temperature), avg(temperature), max(humidity) FROM sensor WHERE temperature >= 20"
    )
    plan = tmp / "aggregate.substrait"
    subprocess.run(
        [LOOM, "compile", sql, "--schema", SAMPLES / "variable.ksy", "-o", plan],
        check=True,
    )
    info = json.loads(subprocess.check_output([LOOM, "inspect", plan]))
    assert info["streaming"]["jit"] and info["streaming"]["interp"]
    assert info["input"]["row_steps"] == 16
    sample = (SAMPLES / "variable.bin").read_bytes()
    # The chunks deliberately end inside records. Generation uses < 1 MiB.
    batch = sample * 10_000
    path = tmp / "variable.bin"
    for batches in (1, 240):
        with path.open("wb") as output:
            for _ in range(batches):
                output.write(batch)
        n = batches * 10_000
        length = path.stat().st_size
        expected = [[3 * n, 201 * n, 67.0, 100]]
        common = [LOOM, "run", plan, "--input", path, "--max-steps", str(80 * n)]
        if length > 64 << 20:
            refusal = subprocess.run(
                common, capture_output=True, text=True, check=False
            )
            assert refusal.returncode == 1 and not refusal.stdout
            assert "byte budget" in refusal.stderr
        for backend in ("jit", "interp"):
            cmd = common + [
                "--stream",
                "--max-input-bytes",
                str(length),
                "--chunk-bytes",
                "65533",
                "--backend",
                backend,
            ]
            rows, elapsed, rss = measure(cmd, tmp)
            assert rows == expected, (backend, rows, expected)
            print(
                f"{backend:6} {length:>9} bytes {5 * n:>9} records {elapsed:8.1f} ms "
                f"{rss:6.2f} MiB peak RSS {rows}",
                flush=True,
            )
        if length > 64 << 20:
            with path.open("ab") as output:
                output.write(sample[:1])
            broken = subprocess.run(
                [
                    LOOM,
                    "run",
                    plan,
                    "--input",
                    path,
                    "--stream",
                    "--max-input-bytes",
                    str(length + 1),
                    "--max-steps",
                    str(80 * n + 16),
                    "--backend",
                    "jit",
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            assert (
                broken.returncode == 1
                and not broken.stdout
                and "truncated" in broken.stderr
            ), broken
            print("Truncated tail rejected without output")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        run(Path(directory))
