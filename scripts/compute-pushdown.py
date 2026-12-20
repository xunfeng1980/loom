#!/usr/bin/env python3
"""Run a single plan against a sparse, sensor-shaped dataset on loopback.

Logical size measures data consumed, not physical disk traffic. This is an
execution and transfer-size test, not a storage bandwidth benchmark.
"""
import argparse
import json
import os
import secrets
import select
import struct
import subprocess
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
BIN = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "target")).resolve() / "release"


def run(work, size):
    dataset = work / "sensor.bin"
    with dataset.open("wb") as out:
        out.write(struct.pack("<ii", 20, 19))
        out.seek(size // 8 * 4)
        out.write(struct.pack("<i", 24))
        out.seek(size - 4)
        out.write(struct.pack("<i", 31))
    plan = work / "analyze.substrait"
    examples = ROOT / "assets/program-distribution"
    subprocess.run([BIN / "loom", "compile", examples / "kaitai/analyze.sql",
                    "--schema", examples / "kaitai/telemetry.ksy", "-o", plan], check=True)
    digest = json.loads(subprocess.check_output([BIN / "loom-runtime", "inspect", plan]))["hash"]
    config = work / "node.json"
    config.write_text(json.dumps({
        "listen": "127.0.0.1:0", "runtime": str(BIN / "loom-runtime"),
        "timeout_ms": 180000, "max_steps": size * 5, "max_cells": 3,
        "max_bytes": 1048576, "max_response_bytes": 1024,
        "principals": [{"token_env": "LOOM_NODE_TOKEN", "datasets": ["sensor"]}],
        "datasets": [{"id": "sensor", "plans": [{"hash": digest}], "path": str(dataset), "max_input_bytes": size,
                      "stream": {"chunk_bytes": 65533, "max_record_bytes": 4}}],
    }))
    env = {**os.environ, "LOOM_NODE_TOKEN": secrets.token_hex(32)}
    node = subprocess.Popen([BIN / "loom-compute-node", "--config", config],
                            env=env, stdout=subprocess.PIPE, text=True)
    try:
        if not select.select([node.stdout], [], [], 10)[0]:
            raise TimeoutError("node startup")
        endpoint = node.stdout.readline().strip()
        start = time.monotonic()
        result = subprocess.check_output([BIN / "loom", "submit", plan, "--endpoint",
                                          endpoint, "--dataset", "sensor"], env=env, timeout=200)
        elapsed = time.monotonic() - start
        rows = json.loads(result)["rows"]
        assert rows == [[3, 25.0, 31]], rows
        print(json.dumps({"logical_bytes": size, "records": size // 4, "sparse": True,
                              "plan_bytes": plan.stat().st_size, "response_bytes": len(result),
                              "seconds": round(elapsed, 3), "rows": rows}))
    finally:
        if node.poll() is None:
            node.terminate()
        node.wait(timeout=10)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--ten-gb", action="store_true", help="require sparse file support")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as directory:
        run(Path(directory).resolve(), 10_000_000_000 if args.ten_gb else 8_000_000)
