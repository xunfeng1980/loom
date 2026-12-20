#!/usr/bin/env python3
"""Exercise incremental L2S1 record aggregates at exact byte and step budgets."""

import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]
TARGET = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "target"))
if not TARGET.is_absolute():
    TARGET = ROOT / TARGET
TARGET = TARGET.resolve()
LOOM = Path(os.environ.get("LOOM", TARGET / "release/loom")).resolve()
RUNNER = TARGET / "release/l2s1-stream-runner"
SAMPLES = ROOT / "assets/program-distribution/kaitai"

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
use anyhow::{ensure, Context, Result};
use std::{env, fs::File, io::{self, Read}};
use substrait_l2core::{
    Backend, BoundProgram, HostCatalog, InputStream, Program, RunLimits, StreamOptions,
};

fn open_input(path: &str) -> Result<Box<dyn Read>> {
    if path == "-" {
        return Ok(Box::new(io::stdin()));
    }
    let file = File::open(path)?;
    ensure!(file.metadata()?.is_file(), "expected regular file");
    Ok(Box::new(file))
}

fn execute(
    mut stream: InputStream<'_>,
    reader: &mut dyn Read,
    chunk_bytes: usize,
) -> Result<(Vec<Vec<substrait_l2core::Cell>>, usize, usize)> {
    let mut rows = None;
    let mut buffer = vec![0; chunk_bytes];
    let pushed = (|| -> Result<()> {
        loop {
            let count = match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => count,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error.into()),
            };
            stream.push(&buffer[..count], |execution| {
                if rows.replace(execution.rows).is_some() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "windowless stream emitted more than one result",
                    ));
                }
                Ok(())
            })?;
            ensure!(rows.is_none(), "windowless push published a result");
        }
        Ok(())
    })();
    if let Err(error) = pushed {
        let poisoned_push = stream.push(&[], |_| Ok(())).is_err();
        let poisoned_finish = stream.finish(|_| Ok(())).is_err();
        ensure!(poisoned_push && poisoned_finish, "failed stream was not poisoned");
        return Err(error);
    }
    let retained = stream.retained_bytes();
    let peak = stream.peak_retained_bytes();
    stream.finish(|execution| {
        if rows.replace(execution.rows).is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "windowless stream emitted more than one result",
            ));
        }
        Ok(())
    })?;
    Ok((
        rows.context("windowless stream ended without a result")?,
        retained,
        peak,
    ))
}

fn read_small(path: &str) -> Result<Vec<u8>> {
    let mut reader = open_input(path)?;
    let mut bytes = Vec::new();
    let mut buffer = [0; 97];
    loop {
        let count = match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        };
        let len = bytes.len().checked_add(count).context("small input size overflow")?;
        ensure!(len <= 1 << 20, "split input exceeds 1 MiB");
        bytes.extend_from_slice(&buffer[..count]);
    }
    Ok(bytes)
}

fn split_cases(
    bound: &BoundProgram<'_>,
    limits: &RunLimits,
    options: StreamOptions,
    input: &[u8],
) -> Result<(Vec<Vec<substrait_l2core::Cell>>, usize, usize)> {
    let mut expected = None;
    let mut retained = 0;
    let mut peak = 0;
    for split in 0..=input.len() {
        let stream = bound.stream(Backend::Jit, limits, options)?;
        let mut reader = (&input[..split]).chain(&input[split..]);
        let (rows, current, high) = execute(stream, &mut reader, options.chunk_bytes)?;
        if let Some(expected) = &expected {
            ensure!(&rows == expected, "split {split} changed the result");
        } else {
            expected = Some(rows);
        }
        retained = retained.max(current);
        peak = peak.max(high);
    }
    Ok((expected.context("no split cases")?, retained, peak))
}

fn main() -> Result<()> {
    let args: Vec<_> = env::args().skip(1).collect();
    let (splits, args) = match args.first().map(String::as_str) {
        Some("splits") => (true, &args[1..]),
        _ => (false, args.as_slice()),
    };
    let [plan, input, steps, chunk, max_input, max_record] = args else {
        anyhow::bail!("usage: l2s1-stream-runner [splits] PLAN INPUT MAX_STEPS CHUNK_BYTES MAX_INPUT_BYTES MAX_RECORD_BYTES")
    };
    let program = Program::load(&std::fs::read(plan)?)?;
    let columns = program.schema().names.clone();
    let catalog = HostCatalog::new().with_input([]);
    let bound = program.bind(&catalog)?;
    let limits = RunLimits {
        max_steps: steps.parse()?,
        max_input_bytes: max_input.parse()?,
        ..RunLimits::default()
    };
    let options = StreamOptions {
        chunk_bytes: chunk.parse()?,
        max_record_bytes: max_record.parse()?,
        max_input_bytes: max_input.parse()?,
        window_rows: None,
    };
    let (rows, retained, peak, split_count) = if splits {
        let input = read_small(input)?;
        let count = input.len() + 1;
        let (rows, retained, peak) = split_cases(&bound, &limits, options, &input)?;
        (rows, retained, peak, count)
    } else {
        let stream = bound.stream(Backend::Jit, &limits, options)?;
        let mut reader = open_input(input)?;
        let (rows, retained, peak) = execute(stream, reader.as_mut(), options.chunk_bytes)?;
        (rows, retained, peak, 0)
    };
    serde_json::to_writer(io::stdout().lock(), &serde_json::json!({
        "columns": columns,
        "rows": rows,
        "retained_bytes": retained,
        "peak_retained_bytes": peak,
        "split_count": split_count,
    }))?;
    println!();
    Ok(())
}
"""


def write_if_changed(path, content):
    if not path.exists() or path.read_text() != content:
        path.write_text(content)


def build_runner():
    source = TARGET / "l2s1-stream-runner"
    (source / "src").mkdir(parents=True, exist_ok=True)
    manifest = RUNNER_MANIFEST % (ROOT / "crates/substrait-l2core").as_posix()
    write_if_changed(source / "Cargo.toml", manifest)
    write_if_changed(source / "src/main.rs", RUNNER_SOURCE)
    env = os.environ.copy()
    env["CARGO_TARGET_DIR"] = str(TARGET)
    subprocess.run(
        ["cargo", "build", "--offline", "--release", "--manifest-path", source / "Cargo.toml"],
        check=True,
        env=env,
        stdout=sys.stderr,
    )
    return RUNNER


def commands(command, pipe=None):
    command = [str(part) for part in command]
    if pipe is None:
        return command
    return [
        "/bin/bash",
        "-c",
        'set -o pipefail; cat "$1" | "${@:2}"',
        "loom-stream-pipe",
        str(pipe),
        *command,
    ]


def measure(command, tmp, pipe=None):
    # wait4 reports this process's own peak, independent of previous runs.
    with (tmp / "stdout").open("wb") as out, (tmp / "stderr").open("wb") as err:
        start = time.perf_counter()
        with subprocess.Popen(commands(command, pipe), stdout=out, stderr=err) as proc:
            _, status, usage = os.wait4(proc.pid, 0)
            proc.returncode = os.waitstatus_to_exitcode(status)
        elapsed = (time.perf_counter() - start) * 1000
    if proc.returncode:
        raise RuntimeError((tmp / "stderr").read_text())
    mib = usage.ru_maxrss / (1048576 if sys.platform == "darwin" else 1024)
    return json.loads((tmp / "stdout").read_text()), elapsed, mib


def reject(command, pattern):
    result = subprocess.run([str(part) for part in command], capture_output=True, text=True, check=False)
    assert result.returncode == 1 and not result.stdout, result
    assert pattern in result.stderr, result.stderr


def runner_args(runner, plan, path, steps, chunk, max_input, max_record=35):
    return [runner, plan, path, str(steps), str(chunk), str(max_input), str(max_record)]


def cli_args(plan, path, steps, chunk=None, max_input=None, buffered=False):
    command = [LOOM, "run", plan, "--input", path, "--max-steps", str(steps)]
    if not buffered:
        command += ["--stream", "--chunk-bytes", str(chunk), "--max-record-bytes", "35"]
    if max_input is not None:
        command += ["--max-input-bytes", str(max_input)]
    return command


def report(label, result, elapsed, rss):
    rows = result["rows"]
    peak = result.get("peak_retained_bytes", "n/a")
    print(
        f"{label:<24} {elapsed:9.1f} ms {rss:7.2f} MiB peak RSS "
        f"peak retained {peak!s:>4} B {rows}",
        flush=True,
    )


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
    assert len(sample) == 35

    small = tmp / "small.bin"
    small.write_bytes(sample * 3)
    small_expected = [[9, 603, 67.0, 100]]
    for chunk in (1, 3, 65_533, 65_536):
        result, elapsed, rss = measure(
            runner_args(runner, plan, small, 240, chunk, small.stat().st_size), tmp
        )
        assert result["rows"] == small_expected, result
        assert result["retained_bytes"] == 0 and result["peak_retained_bytes"] < 35, result
        report(f"rust chunk {chunk}", result, elapsed, rss)

    sample_path = tmp / "sample.bin"
    sample_path.write_bytes(sample)
    result, elapsed, rss = measure(
        [runner, "splits", plan, sample_path, "80", "3", "35", "35"], tmp
    )
    assert result["rows"] == [[3, 201, 67.0, 100]], result
    assert result["split_count"] == len(sample) + 1, result
    assert result["peak_retained_bytes"] < len(sample), result
    report("all 36 split points", result, elapsed, rss)

    path = tmp / "large.bin"
    batch = sample * 10_000
    with path.open("wb") as output:
        for _ in range(240):
            output.write(batch)
    length = path.stat().st_size
    assert length == 84_000_000
    steps = 192_000_000
    expected = [[7_200_000, 482_400_000, 67.0, 100]]

    result, elapsed, rss = measure(
        runner_args(runner, plan, path, steps, 65_533, length), tmp
    )
    assert result["rows"] == expected, result
    assert result["retained_bytes"] == 0 and result["peak_retained_bytes"] < 35, result
    report("rust 84000000 B", result, elapsed, rss)

    result, elapsed, rss = measure(cli_args(plan, path, steps, 65_536, length), tmp)
    assert result["rows"] == expected, result
    report("CLI file 84000000 B", result, elapsed, rss)

    result, elapsed, rss = measure(
        cli_args(plan, "-", steps, 65_533, length), tmp, pipe=path
    )
    assert result["rows"] == expected, result
    report("CLI pipe 84000000 B", result, elapsed, rss)

    reject(cli_args(plan, path, steps, 65_533), "input_budget")
    reject(
        cli_args(plan, path, steps, max_input=length, buffered=True),
        "input_budget",
    )
    reject(cli_args(plan, path, steps, 65_533, length - 1), "input_budget")
    reject(runner_args(runner, plan, path, steps - 1, 65_533, length), "step_budget")
    print("Default stream, oversized buffer, byte-1 and step-1 rejected without output")

    with path.open("ab") as output:
        output.write(b"\0")
    reject(cli_args(plan, path, steps + 16, 65_533, length + 1), "truncated")
    print("Truncated tail rejected without output; Rust push failures verified poisoned")


def gib(tmp):
    """Scale the same aggregate 16x, measuring RSS in fresh processes."""
    plan = tmp / "variable.substrait"
    sql = tmp / "aggregate.sql"
    sql.write_text("SELECT count(*), sum(temperature), avg(temperature), max(humidity) "
                   "FROM sensor WHERE temperature >= 20")
    subprocess.run([LOOM, "compile", sql, "--schema", SAMPLES / "variable.ksy",
                    "-o", plan], check=True)
    batch = (SAMPLES / "variable.bin").read_bytes() * 10_000
    data = tmp / "samples.bin"
    peaks = []
    for batches in [192, 3072]:
        with data.open("wb") as out:
            for _ in range(batches):
                out.write(batch)
        repetitions = batches * 10_000
        size = data.stat().st_size
        assert size == repetitions * 35
        command = cli_args(plan, data, repetitions * 80, 65533, size)
        # Each five-record sample includes ten payload bytes. Hidden byte
        # fields still spend the cumulative hexadecimal conversion budget.
        command += ["--max-bytes", str(repetitions * 20 + 1024)]
        result, elapsed, rss = measure(command, tmp)
        assert result["rows"] == [[3 * repetitions, 201 * repetitions, 67.0, 100]]
        report(f"CLI {size} B", result, elapsed, rss)
        peaks.append(rss)
    assert size >= 1 << 30
    # Allow startup/JIT variance while catching whole-input buffering.
    assert peaks[1] <= peaks[0] + 64, peaks


if __name__ == "__main__":
    if sys.argv[1:] == ["--build-runner"]:
        print(build_runner())
    elif sys.argv[1:] == ["--gib"]:
        with tempfile.TemporaryDirectory() as directory:
            gib(Path(directory))
    elif not sys.argv[1:]:
        with tempfile.TemporaryDirectory() as directory:
            run(Path(directory))
    else:
        raise SystemExit("usage: stream-input.py [--build-runner|--gib]")
