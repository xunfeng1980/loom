# /// script
# requires-python = ">=3.10"
# dependencies = ["duckdb==1.5.3"]
# ///
"""Check the MDN flower MP4 experiment against FFprobe and FFmpeg."""

import argparse
from collections import namedtuple
from hashlib import sha256
import json
from pathlib import Path
from statistics import median
import subprocess
from time import perf_counter

import duckdb

ROOT = Path(__file__).resolve().parents[1]
EXT = ROOT / "contrib/duckdb-ext/build/loom.duckdb_extension"
SQL = Path(__file__).with_suffix(".sql").read_text()
FLOWER = "0cd83d944a6ca7822b4a8306cecc60a36e859b041f6702c6a1ad9ead78924451"


def digest(data):
    return "SHA256:" + sha256(data).hexdigest()


def check_packets(rows, path):
    reference = json.loads(
        subprocess.check_output(
            [
                "ffprobe",
                "-v",
                "error",
                "-show_packets",
                "-show_streams",
                "-show_data_hash",
                "sha256",
                "-of",
                "json",
                path,
            ]
        )
    )
    assert len(rows) == len(reference["packets"])
    for stream in reference["streams"]:
        track = int(stream["id"], 0)
        got = [r for r in rows if r.track_id == track]
        expected = [
            p for p in reference["packets"] if p["stream_index"] == stream["index"]
        ]
        assert len(got) == int(stream["nb_frames"])
        first = got[0]
        assert first.codec == stream["codec_tag_string"]
        assert first.track_seconds == float(stream["duration"])
        assert f"1/{first.timescale}" == stream["time_base"]
        if first.codec == "avc1":
            assert (first.width, first.height) == (stream["width"], stream["height"])
            assert digest(first.avcc) == stream["extradata_hash"]
        else:
            assert first.channels == stream["channels"]
            assert first.sample_rate == int(stream["sample_rate"])
        for i, (packet, ref) in enumerate(zip(got, expected, strict=True)):
            assert packet.packet_no == i
            assert packet.pos == int(ref["pos"])
            assert packet.size_bytes == len(packet.payload) == int(ref["size"])
            assert packet.is_sync == ("K" in ref["flags"])
            assert (packet.dts, packet.pts, packet.duration) == (
                ref["dts"],
                ref["pts"],
                ref["duration"],
            )
            assert digest(packet.payload) == ref["data_hash"]
        print(
            f"PASS {first.codec} {len(got)} packets, {sum(r.size_bytes for r in got)} bytes"
        )


def annex_b(video):
    """Reframe the SQL output for FFmpeg. Only SQL reads the original sample tables."""
    cfg = video[0].avcc
    prefix = (cfg[4] & 3) + 1
    stream = bytearray()

    def append_unit(data, pos, width):
        start = pos + width
        end = start + int.from_bytes(data[pos:start], "big")
        assert start < end <= len(data)
        stream.extend(b"\x00\x00\x00\x01")
        stream.extend(data[start:end])
        return end

    pos = 5
    for mask in (31, 255):  # SPS and PPS arrays from avcC
        count = cfg[pos] & mask
        pos += 1
        for _ in range(count):
            pos = append_unit(cfg, pos, 2)
    for packet in video:
        pos = 0
        while pos < len(packet.payload):
            pos = append_unit(packet.payload, pos, prefix)
    return stream


def frames(source, data=None):
    hashes = subprocess.check_output(
        [
            "ffmpeg",
            "-v",
            "error",
            "-xerror",
            *source,
            "-map",
            "0:v:0",
            "-fps_mode",
            "passthrough",
            "-pix_fmt",
            "yuv420p",
            "-f",
            "framehash",
            "-hash",
            "sha256",
            "-",
        ],
        input=data,
    ).decode()
    return [
        s.rsplit(",", 1)[1].strip()
        for s in hashes.splitlines()
        if not s.startswith("#")
    ]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mp4", type=Path)
    parser.add_argument("--extension", type=Path, default=EXT)
    args = parser.parse_args()
    path = args.mp4.resolve()
    if sha256(path.read_bytes()).hexdigest() != FLOWER:
        parser.error("This experiment uses the original MDN flower.mp4 fixture")
    db = duckdb.connect(config={"allow_unsigned_extensions": "true", "threads": 1})
    db.load_extension(str(args.extension.resolve()))
    db.execute("SET VARIABLE mp4 = ?", [str(path)])
    db.execute("SET VARIABLE decoder = ?", [SQL])
    route, reason, plan = db.execute(
        "SELECT * FROM loom_decode_info(getvariable('decoder'))"
    ).fetchone()
    assert route == "duckdb" and plan is None
    print(f"{route} ({reason})")
    timings = []
    for _ in range(8):
        start = perf_counter()
        db.execute(
            "CREATE OR REPLACE TEMP TABLE packets AS SELECT * FROM loom_decode_sql(getvariable('decoder'))"
        )
        timings.append((perf_counter() - start) * 1000)
    print(
        f"SQL materialization median after warmup (7 runs) {median(timings[1:]):.2f} ms"
    )
    result = db.execute("SELECT * FROM packets ORDER BY track_id, packet_no")
    packet = namedtuple("Packet", [d[0] for d in result.description])
    rows = [packet(*row) for row in result.fetchall()]
    check_packets(rows, path)
    video = [r for r in rows if r.codec == "avc1"]
    direct = frames(["-i", path])
    decoded = frames(["-f", "h264", "-i", "pipe:0"], annex_b(video))
    assert direct == decoded and len(decoded) == len(video)
    print(
        f"PASS {len(decoded)} decoded frame hashes, sync points {[r.pts_s for r in video if r.is_sync]}"
    )
    window = db.execute("""
        SELECT count(*), sum(octet_length(payload)) FROM packets
        WHERE codec='avc1' AND pts_s >= 2 AND pts_s < 3
    """).fetchone()
    assert window == (30, 174403)
    print(f"PASS [2, 3) seconds, {window[0]} video packets, {window[1]} bytes")


if __name__ == "__main__":
    main()
