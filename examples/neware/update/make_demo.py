"""Build the follow-up plans and synthetic samples from SQL and Kaitai."""
import argparse
import json
import math
from pathlib import Path
import struct
import subprocess
from tempfile import TemporaryDirectory

HERE = Path(__file__).resolve().parent


def instrument(version, points, gap=0):
    """Structural test data only. Metadata and flags are synthetic."""
    config = 2048
    info = config + 42
    extension = info + 64
    start = extension + gap
    buf = bytearray(start) + points
    buf[:6] = b"NEWARE"
    buf[6:14] = b"TESTONLY"
    struct.pack_into("<HII", buf, 14, version, config, 42)
    struct.pack_into("<i", buf, config + 26, 50)
    struct.pack_into("<II", buf, 48, info, 64)
    struct.pack_into("<II", buf, 64, start, len(points) if version != 8 else 0)
    if version != 8:
        struct.pack_into("<I", buf, 72, len(buf))
        struct.pack_into("<II", buf, 188, extension, gap)
    return buf


def slot(tag, index, voltage=0, current=0, scale=0):
    # Signed measurements in an 86-byte slot.
    buf = bytearray(86)
    struct.pack_into("<HI", buf, 0, tag, index)
    struct.pack_into("<ii", buf, 22, voltage, current)
    struct.pack_into("<i", buf, 78, scale)
    return buf


def trace8(tail=None):
    def record(tag, index, voltage=0, current=0):
        data = bytearray(59)
        struct.pack_into("<BI", data, 0, tag, index)
        struct.pack_into("<ii", data, 15, voltage, current)
        return data
    body = record(255, 1) + record(0, 1, 33200, -20) + record(0, 2, 35000, 10)
    ending = record(255, 3) if tail is None else record(0, 3, 36000, 0)[:tail]
    return instrument(8, body + ending)


def build(compiler, dest):
    dest.mkdir(parents=True, exist_ok=False)
    for name in ("points86", "nda8", "incomplete8"):
        subprocess.run([compiler, "compile", HERE / f"{name}.sql",
                        "--schema", HERE / f"{name}.ksy",
                        "-o", dest / f"{name}.substrait"], check=True)

    subprocess.run([compiler, "compile", HERE / "steps-3.8.sql",
                    "--schema", HERE / "steps.ksy",
                    "-o", dest / "steps-3.8.substrait"], check=True)

    first = instrument(22, slot(170, 1) + slot(85, 1, 34250, 500, 500)
                       + slot(85, 2, 36100, -600, 500))
    later = instrument(23, slot(170, 1) + slot(85, 1, 34999, 1000, 500)
                       + slot(85, 2, 35000, 0, 500) + slot(85, 3, 35001, -1000, 500))
    with TemporaryDirectory() as tmp:
        path = Path(tmp) / "first.nda"
        path.write_bytes(first)
        subprocess.run([compiler, "pack", dest / "points86.substrait", "--input", path,
                        "-o", dest / "first-22.loom.tar"], check=True)
    (dest / "next-23.nda").write_bytes(later)
    (dest / "finished-8.nda").write_bytes(trace8())
    (dest / "incomplete-8.nda").write_bytes(trace8(12))


def check(reader, root):
    def invoke(*args, ok=True):
        result = subprocess.run([reader, *args], cwd=root, capture_output=True)
        if (result.returncode == 0) != ok:
            raise ValueError(f"{args}: {result.stderr!r}")
        return json.loads(result.stdout)["rows"] if ok else None

    def read(name, data, ok=True):
        return invoke("run", f"{name}.substrait", "--input", data, ok=ok)

    def expect(rows, expected):
        assert len(rows) == len(expected)
        for (i, v, a), (index, volts, amps) in zip(rows, expected):
            assert i == index
            assert math.isclose(v, volts, rel_tol=0, abs_tol=1e-12)
            assert math.isclose(a, amps, rel_tol=0, abs_tol=1e-12)

    expect(invoke("read", "first-22.loom.tar"), [[1, 3.425, 0.005], [2, 3.61, -0.006]])
    expect(read("points86", "next-23.nda"), [
        [1, 3.4999, 0.01], [2, 3.5, 0.0], [3, 3.5001, -0.01]])
    expect(read("nda8", "finished-8.nda"), [[1, 3.32, -0.00002], [2, 3.5, 0.00001]])
    read("nda8", "incomplete-8.nda", ok=False)
    read("incomplete8", "finished-8.nda", ok=False)
    assert read("incomplete8", "incomplete-8.nda") == [["INCOMPLETE", 2, 3, 12, 59]]
    print("Checked two versions, signed units, closed input and incomplete input.")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("compiler", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--reader", type=Path)
    args = parser.parse_args()
    build(args.compiler.resolve(), args.output)
    if args.reader:
        if not __debug__:
            raise RuntimeError("enable assertions for reader checks")
        check(args.reader.resolve(), args.output)
