#!/usr/bin/env python3
"""Build a direct L2S1 stream runner and exercise variable records at scale."""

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
RUNNER = ROOT / "target/release/l2s1-stream-runner"

RUNNER_MANIFEST = """\
[package]
name = "l2s1-stream-runner"
version = "0.0.0"
edition = "2021"
publish = false

[workspace]

[dependencies]
anyhow = "1"
serde_json = "1"
substrait-l2core = { path = "%s", features = ["jit"] }
"""

RUNNER_SOURCE = r"""
use anyhow::{Context, Result};
use std::{env, fs::File, io};
use substrait_l2core::{Backend, HostCatalog, Program, RunLimits, StreamOptions};

fn main() -> Result<()> {
    let args: Vec<_> = env::args().skip(1).collect();
    let [plan, input, steps, chunk] = args.as_slice() else {
        anyhow::bail!("usage: l2s1-stream-runner PLAN INPUT MAX_STEPS CHUNK_BYTES")
    };
    let program = Program::load(&std::fs::read(plan)?)?;
    let columns = program.schema().names.clone();
    let catalog = HostCatalog::new().with_input([]);
    let bound = program.bind(&catalog)?;
    let limits = RunLimits {
        max_steps: steps.parse()?,
        max_input_bytes: usize::MAX,
        ..RunLimits::default()
    };
    let options = StreamOptions {
        chunk_bytes: chunk.parse()?,
        max_input_bytes: u64::MAX,
        ..StreamOptions::default()
    };
    let mut rows = None;
    bound
        .stream(Backend::Jit, &limits, options)?
        .read_from(File::open(input)?, |execution| {
            if rows.replace(execution.rows).is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "windowless stream emitted more than one result",
                ));
            }
            Ok(())
        })?;
    let rows = rows.context("windowless stream ended without a result")?;
    serde_json::to_writer(io::stdout().lock(), &serde_json::json!({
        "columns": columns,
        "rows": rows,
    }))?;
    println!();
    Ok(())
}
"""


def write_if_changed(path, content):
    if not path.exists() or path.read_text() != content:
        path.write_text(content)


def build_runner():
    source = ROOT / "target/l2s1-stream-runner"
    (source / "src").mkdir(parents=True, exist_ok=True)
    manifest = RUNNER_MANIFEST % (ROOT / "crates/substrait-l2core").as_posix()
    write_if_changed(source / "Cargo.toml", manifest)
    write_if_changed(source / "src/main.rs", RUNNER_SOURCE)
    env = os.environ.copy()
    env["CARGO_TARGET_DIR"] = str(ROOT / "target")
    subprocess.run(
        ["cargo", "build", "--offline", "--release", "--manifest-path", source / "Cargo.toml"],
        check=True,
        env=env,
        stdout=sys.stderr,
    )
    return RUNNER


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


def reject(command, pattern):
    result = subprocess.run(command, capture_output=True, text=True, check=False)
    assert result.returncode == 1 and not result.stdout, result
    assert pattern in result.stderr, result.stderr


def run(tmp):
    runner = build_runner()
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
    assert info["profile"] == "substrait-l2core/1"
    sample = (SAMPLES / "variable.bin").read_bytes()
    # Chunks deliberately end inside records. Both successful inputs stay below
    # the physical 64 MiB bound; the larger refusal case crosses it.
    batch = sample * 10_000
    path = tmp / "variable.bin"
    for batches in (1, 180):
        with path.open("wb") as output:
            for _ in range(batches):
                output.write(batch)
        n = batches * 10_000
        length = path.stat().st_size
        expected = [[3 * n, 201 * n, 67.0, 100]]
        cmd = [runner, plan, path, str(80 * n), "65533"]
        rows, elapsed, rss = measure(cmd, tmp)
        assert rows == expected, (rows, expected)
        print(
            f"jit    {length:>9} bytes {5 * n:>9} records {elapsed:8.1f} ms "
            f"{rss:6.2f} MiB peak RSS {rows}",
            flush=True,
        )

    with path.open("ab") as output:
        output.write(sample[:1])
    reject(
        [runner, plan, path, str(80 * n + 16), "65533"],
        "truncated",
    )
    print("Truncated tail rejected without output")

    with path.open("wb") as output:
        for _ in range(240):
            output.write(batch)
    length = path.stat().st_size
    assert length > 64 << 20
    reject(
        [
            LOOM,
            "run",
            plan,
            "--input",
            path,
            "--max-input-bytes",
            str(length),
            "--max-steps",
            str(80 * 2_400_000),
        ],
        "byte",
    )
    reject([runner, plan, path, str(80 * 2_400_000), "65533"], "byte")
    print("Oversized buffered and streamed inputs rejected without output")


if __name__ == "__main__":
    if sys.argv[1:] == ["--build-runner"]:
        print(build_runner())
    elif not sys.argv[1:]:
        with tempfile.TemporaryDirectory() as directory:
            run(Path(directory))
    else:
        raise SystemExit("usage: stream-input.py [--build-runner]")
