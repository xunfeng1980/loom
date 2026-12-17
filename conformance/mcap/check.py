#!/usr/bin/env python3
"""Offline M0/M1 conformance gate; --official also reruns the MCAP SDK oracle."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[2]
HERE = Path(__file__).resolve().parent
CRATE = ROOT / "crates" / "loom-mcap-ingress"
RECORD_TYPES = {
    0x01: "Header",
    0x02: "Footer",
    0x03: "Schema",
    0x04: "Channel",
    0x05: "Message",
    0x06: "Chunk",
    0x07: "MessageIndex",
    0x08: "ChunkIndex",
    0x09: "Attachment",
    0x0A: "AttachmentIndex",
    0x0B: "Statistics",
    0x0C: "Metadata",
    0x0D: "MetadataIndex",
    0x0E: "SummaryOffset",
    0x0F: "DataEnd",
}


def sha256(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def run_inventory(sample, expect_success=True):
    env = os.environ.copy()
    env["CARGO_NET_OFFLINE"] = "true"
    result = subprocess.run(
        [
            "cargo",
            "run",
            "--quiet",
            "--offline",
            "--locked",
            "--manifest-path",
            str(CRATE / "Cargo.toml"),
            "--bin",
            "loom-mcap-inventory",
            "--",
            str(sample),
        ],
        cwd=ROOT,
        env=env,
        text=True,
        capture_output=True,
        timeout=120,
        check=False,
    )
    if expect_success:
        if result.returncode != 0:
            raise AssertionError(f"inventory failed for {sample}:\n{result.stderr}")
        return json.loads(result.stdout)
    if result.returncode == 0:
        raise AssertionError(f"malformed input was accepted: {sample}")
    if result.stdout:
        raise AssertionError(f"malformed input produced partial output: {result.stdout}")
    return None


def check_sample(sample):
    path = HERE / sample["path"]
    data = path.read_bytes()
    assert len(data) == sample["bytes"]
    assert hashlib.sha256(data).hexdigest() == sample["sha256"]
    producer_metadata = HERE / sample["producer"]["metadata_path"]
    assert sha256(producer_metadata) == sample["producer"]["metadata_sha256"]
    license_file = HERE / sample["license"]["path"]
    assert sha256(license_file) == sample["license"]["sha256"]

    expected_path = HERE / sample["oracle"]["path"]
    assert sha256(expected_path) == sample["oracle"]["sha256"]
    expected = json.loads(expected_path.read_text())
    assert expected["file"] == {"bytes": len(data), "sha256": sample["sha256"]}
    inventory = run_inventory(path)
    assert inventory["bytes"] == len(data)
    assert inventory["data_end_crc"] == expected["data_end"]["data_section_crc"]
    assert inventory["footer"] == {
        "offset": inventory["records"][-1][0],
        **expected["footer"],
    }
    assert [RECORD_TYPES[item[1]] for item in inventory["records"]] == expected["record_types"]
    for item in inventory["records"]:
        offset, _, body_len, end = item
        assert end == offset + 9 + body_len
        assert end <= len(data) - 8

    chunk_indexes = expected["summary"]["chunk_indexes"]
    assert len(inventory["chunks"]) == len(chunk_indexes)
    for chunk, index in zip(inventory["chunks"], chunk_indexes):
        assert chunk["offset"] == index["chunk_start_offset"]
        matching = next(item for item in inventory["records"] if item[0] == chunk["offset"])
        assert matching[3] - matching[0] == index["chunk_length"]
        assert chunk["records_len"] == index["compressed_size"]
        if index["compression"] == "":
            assert chunk["records_len"] == index["uncompressed_size"]
            assert chunk["record_count"] == (
                len(expected["messages"])
                + len(expected["summary"]["schemas"])
                + len(expected["summary"]["channels"])
            )

    actual_messages = []
    for message in inventory["messages"]:
        payload = bytes.fromhex(message["data_hex"])
        assert len(payload) == message["data_len"]
        actual_messages.append(
            {
                "channel_id": message["channel_id"],
                "sequence": message["sequence"],
                "log_time": message["log_time"],
                "publish_time": message["publish_time"],
                "data_len": len(payload),
                "data_sha256": hashlib.sha256(payload).hexdigest(),
            }
        )
    assert actual_messages == expected["messages"]
    return expected


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--official", action="store_true")
    args = parser.parse_args()
    manifest = json.loads((HERE / "manifest.json").read_text())
    for sample in manifest["samples"]:
        expected = check_sample(sample)
        if args.official:
            from official_oracle import generate

            official = generate(HERE / sample["path"])
            assert official == expected, "official MCAP SDK output differs from frozen oracle"

        original = (HERE / sample["path"]).read_bytes()
        with tempfile.TemporaryDirectory(prefix="mcap-negative-", dir=ROOT / "target") as tmp:
            corrupted = bytearray(original)
            corrupted[expected["footer"]["summary_start"] + 9] ^= 1
            bad_crc = Path(tmp) / "bad-summary-crc.mcap"
            bad_crc.write_bytes(corrupted)
            run_inventory(bad_crc, expect_success=False)
            truncated = Path(tmp) / "truncated.mcap"
            truncated.write_bytes(original[:-1])
            run_inventory(truncated, expect_success=False)
        print(f"ok {sample['id']} official={args.official}")


if __name__ == "__main__":
    main()
