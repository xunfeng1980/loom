#!/usr/bin/env python3
"""Replay identical frozen L2S1 bytes through Python, DuckDB and the CLI."""

import json
import os
import subprocess
import sys
import tempfile
from pathlib import Path

import loom

if sys.platform == "darwin":
    sys.setdlopenflags(sys.getdlopenflags() | os.RTLD_GLOBAL)
import duckdb

ROOT = Path(__file__).resolve().parents[1]
CORPUS = ROOT / "conformance/v1"
CLI = Path(os.environ.get("LOOM_CLI", ROOT / "target/release/loom"))
EXT = Path(
    os.environ.get("LOOM_JIT_EXTENSION", ROOT / "target/udf-jit/loom.duckdb_extension")
)
LIMITS = {
    "max_steps": "max_steps",
    "max_cells": "max_output_cells",
    "max_bytes": "max_output_bytes",
}
ERRORS = {
    "incomplete_row": "incomplete input row",
    "decoder_overflow": "overflow",
    "integer_overflow": "overflow",
    "step_limit": "/step_budget:",
    "byte_limit": "/output_byte_budget:",
    "cell_limit": "/output_cell_budget:",
    "record_validation": "record validation failed",
    "unused_input": "/unexpected_input:",
}


def canonical(value):
    return json.dumps(value, sort_keys=True, allow_nan=False)


def check(db, path, plan, case, columns):
    args = [CLI, "run", plan]
    params = [str(plan)]
    placeholders = ["?"]
    source = None
    if "input" in case:
        path.write_bytes(bytes(case["input"]))
        source = path
        args += ["--input", path]
        params.append(str(path))
        placeholders.append("?")
    options = {}
    for key, value in case.get("limits", {}).items():
        args += ["--" + key.replace("_", "-"), str(value)]
        options[LIMITS[key]] = value
        placeholders.append(LIMITS[key] + " := ?")
        params.append(value)
    sql = "SELECT * FROM loom_run(" + ", ".join(placeholders) + ")"
    result = subprocess.run(
        args, check=False, capture_output=True, text=True, timeout=30
    )
    error = case["expect"].get("error")
    if error:
        token = ERRORS.get(error, "/" + error + ":")
        assert (
            result.returncode == 1 and not result.stdout and token in result.stderr
        ), result
        for operation, expected in [
            (
                lambda: loom.run(plan, source, limits=loom.Limits(**options)),
                loom.LoomError,
            ),
            (lambda: db.execute(sql, params).fetchall(), duckdb.Error),
        ]:
            try:
                operation()
            except expected as exc:
                assert token in str(exc), (case["id"], token, exc)
            else:
                raise AssertionError(f"Unexpected acceptance of {case['id']}")
        return

    assert result.returncode == 0, result.stderr
    expected = {"columns": columns, **case["expect"]}
    assert canonical(json.loads(result.stdout)) == canonical(expected), case["id"]
    frame = loom.run(plan, source, limits=loom.Limits(**options))
    arrow = db.execute(sql, params).to_arrow_table()
    assert [dtype.pyarrow_dtype for dtype in frame.dtypes] == arrow.schema.types, case[
        "id"
    ]
    for actual in [
        {
            "columns": list(frame.columns),
            "rows": frame.to_numpy(dtype=object, na_value=None).tolist(),
        },
        {
            "columns": arrow.column_names,
            "rows": [list(row.values()) for row in arrow.to_pylist()],
        },
    ]:
        assert canonical(actual) == canonical(expected), (case["id"], actual, expected)


def check_large_stream(db, path):
    """Force mid-record splits and exceed the buffered file ceiling."""
    plan = CORPUS / "plans/variable.substrait"
    batch = (ROOT / "assets/program-distribution/kaitai/variable.bin").read_bytes()
    batch *= 10_000
    with path.open("wb") as writer:
        for _ in range(192):
            writer.write(batch)
    size = path.stat().st_size
    assert size > 64 << 20
    steps = 80 * 1_920_000
    chunk = 65_533
    cli = subprocess.run(
        [
            CLI,
            "run",
            plan,
            "--input",
            path,
            "--stream",
            "--chunk-bytes",
            str(chunk),
            "--max-input-bytes",
            str(size),
            "--max-steps",
            str(steps),
        ],
        check=False,
        capture_output=True,
        text=True,
        timeout=120,
    )
    assert cli.returncode == 0, cli.stderr
    expected = json.loads(cli.stdout)
    assert expected["rows"] == [[5_760_000, 67.0, 150]], expected
    table = loom.run_arrow(
        plan,
        path,
        stream=loom.Stream(chunk_bytes=chunk),
        limits=loom.Limits(max_input_bytes=size, max_steps=steps),
    )
    arrow = db.execute(
        "SELECT * FROM loom_run(?, ?, stream := true, chunk_bytes := ?, "
        "max_input_bytes := ?, max_steps := ?)",
        [str(plan), str(path), chunk, size, steps],
    ).to_arrow_table()
    # DuckDB exports all result fields as nullable. Check the type, value
    # and actual NULL bitmap of each column independently of that metadata.
    assert table.schema.types == arrow.schema.types
    assert table.column_names == arrow.column_names == expected["columns"]
    for left, right in zip(table.columns, arrow.columns, strict=True):
        assert left.equals(right), (left, right)
    assert [list(row.values()) for row in table.to_pylist()] == expected["rows"]
    print("PASS three-host stream", size, "bytes", expected["rows"])


def main():
    corpus = json.loads((CORPUS / "cases.json").read_bytes())
    with (
        duckdb.connect(config={"allow_unsigned_extensions": "true"}) as db,
        tempfile.TemporaryDirectory() as work,
    ):
        db.execute("LOAD '" + str(EXT.resolve()).replace("'", "''") + "'")
        path = Path(work) / "input.bin"
        counts = {"results": 0, "denials": 0}
        for group in corpus["programs"]:
            plan = CORPUS / "plans" / (group["plan"] + ".substrait")
            for case in group["cases"]:
                check(db, path, plan, case, group["columns"])
                counts["denials" if "error" in case["expect"] else "results"] += 1
        for bad in corpus["invalid_plans"]:
            plan = CORPUS / "plans" / (bad["plan"] + ".substrait")
            check(db, path, plan, {"id": bad["plan"], "expect": bad}, [])
            counts["denials"] += 1
        print("PASS Python, DuckDB loom_run and CLI", counts)
        check_large_stream(db, path)


if __name__ == "__main__":
    main()
