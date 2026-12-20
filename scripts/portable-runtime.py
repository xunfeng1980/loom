#!/usr/bin/env python3
"""Black-box checks of a runtime executable using identical, precompiled plans.

Python is used by the test harness only. Neither a compiler nor a SQL/KSY
source is present in the runtime's working directory.
"""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]
RUNTIME = Path(sys.argv[1]).resolve() if len(sys.argv) > 1 else ROOT / "target/release/loom-runtime"
CORPUS = ROOT / "conformance/v1"
ERRORS = {
    "incomplete_row": "/execution: incomplete input row",
    "decoder_overflow": "overflow",
    "integer_overflow": "overflow",
    "step_limit": "/step_budget:",
    "byte_limit": "/output_byte_budget:",
    "cell_limit": "/output_cell_budget:",
    "record_validation": "record validation failed",
    "unused_input": "/unexpected_input:",
}


def call(work, *args, data=None, failure=None):
    result = subprocess.run([RUNTIME, *args], input=data, cwd=work,
                            env={**os.environ, "PATH": ""}, capture_output=True, timeout=60)
    if failure:
        detail = result.stderr.decode()
        token = ERRORS.get(failure, "/" + failure + ":")
        if result.returncode != 1 or result.stdout or token not in detail:
            raise AssertionError((args, failure, result))
        return
    if result.returncode or result.stderr:
        raise AssertionError((args, result))
    return json.loads(result.stdout)


def canonical(value):
    # Distinguish JSON boolean/integer values and integral floating points.
    return json.dumps(value, sort_keys=True, separators=(",", ":"), allow_nan=False)


def exercise(work):
    suite = json.loads((CORPUS / "cases.json").read_bytes())
    evidence = {}
    for invalid in suite["invalid_plans"]:
        call(work, "inspect", CORPUS / "plans" / (invalid["plan"] + ".substrait"),
             failure=invalid["error"])
    for group in suite["programs"]:
        plan = CORPUS / "plans" / (group["plan"] + ".substrait")
        info = call(work, "inspect", plan)
        assert info["profile"] == suite["profile"] and info["columns"] == group["columns"]
        for case in group["cases"]:
            args = ["run", plan]
            data = None
            if "input" in case:
                data = bytes(case["input"])
                args.extend(["--input", "-"])
            for key, value in case.get("limits", {}).items():
                args.extend(["--" + key.replace("_", "-"), str(value)])
            expected = case["expect"]
            result = call(work, *args, data=data, failure=expected.get("error"))
            if "rows" in expected:
                assert canonical(result) == canonical(dict(columns=group["columns"], **expected)), (case, result)
            evidence[case["id"]] = [info["hash"], result or expected]
    # Same plan and two new bindings, including exact aggregate result types.
    for name, rows in [("sensor.bin", [[3, 20, 31, 75, 25.0]]),
                       ("sensor2.bin", [[4, 21, 50, 132, 33.0]])]:
        result = call(work, "run", CORPUS / "plans/sensor.substrait", "--input",
                      ROOT / "assets/program-distribution" / name)
        assert canonical(result["rows"]) == canonical(rows)
        evidence[name] = result
    # Replay the same bytes through the bounded cursor, including a split header.
    for name, rows in [("packets", [[3, 25.0, 31]]), ("variable", [[3, 67.0, 150]])]:
        plan = CORPUS / "plans" / (name + ".substrait")
        data = (ROOT / "assets/program-distribution/kaitai" / (name + ".bin")).read_bytes()
        args = ["run", plan, "--input", "-", "--stream", "--chunk-bytes", "1"]
        result = call(work, *args, data=data)
        assert canonical(result["rows"]) == canonical(rows)
        evidence["stream-" + name] = result
        call(work, *args, "--max-steps", "0", data=data, failure="step_limit")
        evidence["denied-" + name] = "step_limit"
    print(canonical({"cases": len(evidence) + len(suite["invalid_plans"]),
                     "sha256": hashlib.sha256(canonical(evidence).encode()).hexdigest()}))


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        exercise(Path(directory))
