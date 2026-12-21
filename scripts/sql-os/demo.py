#!/usr/bin/env python3
"""Replay fixed-width SQL OS events through the standalone Loom runtime."""

import argparse
import json
from pathlib import Path
import struct
import subprocess

HERE = Path(__file__).resolve().parent
RUNTIME = HERE.parents[1] / "target/release/loom-runtime"
FRAME = struct.Struct("<4q")
MAX_EVENTS = 100
ACTIONS = "DENY BOOT CREATE YIELD BLOCK WAKE ALLOC FREE WRITE READ EXIT HALT TICK".split()


def describe(event, row):
    op, pid, slot, arg = event
    action = ACTIONS[row["action"]]
    if action == "DENY":
        action += " " + (ACTIONS[op] if 0 < op < len(ACTIONS) else f"op={op}")
    fields = [action]
    if pid:
        fields.append(f"pid={pid}")
    if slot:
        fields.append(f"slot={slot}")
    if action == "WRITE":
        fields.append(f"value={arg}")
    if action == "READ":
        fields.append(f"result={row['args'][0]}")
    return f"{' '.join(fields)} | SCHED next_pid={row['state'][1]}"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("events", type=Path, nargs="?", default=HERE / "events.bin")
    args = parser.parse_args()
    with args.events.open("rb") as source:
        data = source.read(MAX_EVENTS * FRAME.size + 1)
    if len(data) > MAX_EVENTS * FRAME.size:
        parser.error(f"input exceeds --max-events {MAX_EVENTS}")
    if len(data) % FRAME.size:
        parser.error(f"truncated event (expected {FRAME.size}-byte frames)")

    events = list(FRAME.iter_unpack(data))
    result = subprocess.run(
        [RUNTIME, "transition", HERE / "os.substrait",
         "--state", "[0,0,0,0,0,0,0,0,0]",
         "--allow-actions", "[0,1,2,3,4,5,6,7,8,9,10,11,12]",
         "--max-events", str(MAX_EVENTS)],
        input="".join(json.dumps(event) + "\n" for event in events),
        text=True, stdout=subprocess.PIPE,
    )
    if result.returncode:
        raise SystemExit(result.returncode)
    rows = result.stdout.splitlines()
    if len(rows) != len(events):
        raise SystemExit("expected one runtime response per event")
    for i, (event, row) in enumerate(zip(events, rows), 1):
        print(f"{i:02} {describe(event, json.loads(row))}")


if __name__ == "__main__":
    try:
        main()
    except OSError as error:
        raise SystemExit(str(error))
