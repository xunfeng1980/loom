#!/usr/bin/env python3
"""Producer check for Neware 130/19 measurements against a BDF CSV.

Use --download DIR to get the two published SINTEF inputs, without running
any program. The comparison itself is offline. See SOURCES in README.md.
"""
import argparse
import csv
from decimal import Decimal, InvalidOperation
import hashlib
import itertools
import json
from pathlib import Path
import struct
import sys
from urllib.request import urlopen

STEM = "SINTEF__G20M7-202512-Gru6mV__20251228__C30__25degC__Neware"
FILES = (
    ("18986774", ".nda", 928720, "37520eb4a9ada4b20b9df0e231807b6005389f7c485c444527764c81386a0275"),
    ("22230066", ".bdf.csv", 2287249, "bfbd35f58b5a354906ff6a95b73db96297e169aa104b4cda14d963ef7ea87722"),
)
COLUMNS = ("test_time_second", "voltage_volt", "current_ampere")
TOLERANCE = Decimal("0.000001")
THRESHOLD = Decimal("3.5")


def download(dest):
    # Fixed public files only. Never upload the local input or run a decoder.
    dest.mkdir()
    for record, suffix, size, digest in FILES:
        url = f"https://zenodo.org/api/records/{record}/files/{STEM}{suffix}/content"
        with urlopen(url, timeout=90) as response:
            blob = response.read(size + 1)
        if len(blob) != size or hashlib.sha256(blob).hexdigest() != digest:
            raise ValueError(f"size or SHA-256 mismatch for {url}")
        path = dest / ("sintef" + suffix)
        with path.open("xb") as out:
            out.write(blob)
        print(digest, path)


def rows(path):
    with path.open(encoding="utf-8-sig", newline="") as file:
        reader = csv.DictReader(file, strict=True)
        names = reader.fieldnames or []
        if len(set(names)) != len(names) or not set(("record_index", *COLUMNS)) <= set(names):
            raise ValueError(f"{path} needs unambiguous record_index and measurement columns")
        for n, row in enumerate(reader, 1):
            if None in row or None in row.values() or int(row["record_index"]) != n:
                raise ValueError(f"{path} has wrong width or record index at row {n}")
            values = [Decimal(row[key]) for key in COLUMNS]
            if not all(v.is_finite() for v in values):
                raise ValueError(f"{path} has a non-finite value at row {n}")
            yield row, values


def compare(output, reference, raw=None):
    if output.samefile(reference):
        raise ValueError("select two different files")
    # Optional extra check on the published input. The public hash fixes its
    # exact 52-byte layout, so this offset is not a general NDA parser.
    data = None
    if raw:
        with raw.open("rb") as file:
            data = file.read(FILES[0][2] + 1)
        if hashlib.sha256(data).hexdigest() != FILES[0][3]:
            raise ValueError("--sintef-raw requires the published SINTEF sample")
    maxima = [Decimal(0)] * len(COLUMNS)
    count = exact = matches = 0
    for a, b in itertools.zip_longest(rows(output), rows(reference)):
        count += 1
        if a is None or b is None:
            raise ValueError(f"unequal lengths at row {count}")
        got, values = a
        _, expected = b
        for i, (x, y) in enumerate(zip(values, expected)):
            delta = abs(x - y)
            if delta > TOLERANCE:
                raise ValueError(f"row {count}, {COLUMNS[i]} differs: {x} vs {y}")
            exact += int(delta == 0)
            maxima[i] = max(maxima[i], delta)
        if (values[1] > THRESHOLD) != (expected[1] > THRESHOLD):
            raise ValueError(f"strict 3.5 V filter changes at row {count}")
        matches += int(values[1] > THRESHOLD)
        if data is not None:
            offset = 1024 + 52 * (count - 1) + 12
            clock = (int(got["raw_seconds"]), int(got["raw_nanoseconds"]))
            if clock != struct.unpack_from("<II", data, offset):
                raise ValueError(f"device clock mismatch at row {count}")
    if count == 0 or (data is not None and count != 17_587):
        raise ValueError(f"unexpected row count {count}")
    return dict(rows=count, exact_values=exact, over_3_5_volt=matches,
                max_absolute_error=dict(zip(COLUMNS, map(str, maxima))),
                raw_clock_checked=data is not None)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--download", type=Path, metavar="NEW_DIR")
    parser.add_argument("--sintef-raw", type=Path, metavar="SINTEF_NDA")
    parser.add_argument("output", type=Path, nargs="?")
    parser.add_argument("reference", type=Path, nargs="?")
    args = parser.parse_args()
    try:
        if args.download:
            if args.output or args.reference or args.sintef_raw:
                parser.error("use --download separately")
            download(args.download)
        elif args.output and args.reference:
            print(json.dumps(compare(args.output, args.reference, args.sintef_raw), indent=2))
        else:
            parser.error("provide an exported CSV and a BDF reference, or --download NEW_DIR")
    except (OSError, ValueError, KeyError, InvalidOperation, csv.Error, struct.error) as error:
        sys.exit(f"Check failed: {error}")


if __name__ == "__main__":
    main()
