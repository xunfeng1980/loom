#!/usr/bin/env python3
"""Recreate the miniature offline examples. No vendor/exported data.

These structural test doubles exercise the declared fields. Unprojected
metadata is synthetic and these files are not intended for vendor software.
"""
from pathlib import Path
import struct
import subprocess
import sys
from tempfile import TemporaryDirectory

HERE = Path(__file__).resolve().parent


def sample(stride, rows):
    size = len(rows) * stride
    metadata = 1024 + size
    test = metadata + 3
    footer = test + 432
    data = bytearray(footer + 1)
    data[:6] = b"NEWARE"
    data[6:14] = b"TESTONLY"
    struct.pack_into("<HHQQQQ", data, 14, 130, 19, metadata, 3, test, 432)
    struct.pack_into("<QQ", data, 82, 1024, size)
    struct.pack_into("<QQ", data, 359, footer, 1)
    struct.pack_into("<H", data, test, 19)
    struct.pack_into("<I", data, test + 428, len(rows))
    for i, row in enumerate(rows):
        tag = {52: 0x0055, 56: 0x0655}[stride]
        struct.pack_into("<H6xIIIff", data, 1024 + i * stride, tag, i + 1, *row)
    return data


def build(cli, dest):
    dest.mkdir(parents=True, exist_ok=True)
    first = sample(52, [(0, 0, -1250, 3.5), (0, 250000000, 0, 3.75), (1, 250000000, 500, 4)])
    second = sample(56, [(10, 0, 750, 3.25), (131072, 1000000, -250, 3.5)])
    with TemporaryDirectory() as tmp:
        raw = Path(tmp) / "first.nda"
        raw.write_bytes(first)
        plan = Path(tmp) / "measurements.substrait"
        subprocess.run([cli, "compile", HERE / "measurements.sql", "--schema",
                        HERE / "neware-130-19.ksy", "-o", plan], check=True)
        subprocess.run([cli, "pack", plan, "--input", raw,
                        "-o", dest / "first.loom.tar"], check=True)
        with (dest / "next.nda").open("xb") as f:
            f.write(second)


if __name__ == "__main__":
    if len(sys.argv) != 3:
        raise SystemExit("Usage: fixtures.py PATH_TO_LOOM OUTPUT_DIRECTORY")
    build(Path(sys.argv[1]).resolve(), Path(sys.argv[2]))
