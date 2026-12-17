#!/usr/bin/env python3
"""Generate the frozen M0/M1 oracle with the official MCAP Python SDK."""

import argparse
import hashlib
import importlib.metadata
import json
from pathlib import Path

from mcap.reader import make_reader
from mcap.stream_reader import StreamReader


def sha256(data):
    return hashlib.sha256(data).hexdigest()


def generate(path):
    data = path.read_bytes()
    with path.open("rb") as stream:
        records = list(
            StreamReader(
                stream,
                emit_chunks=True,
                validate_crcs=True,
                record_size_limit=16 * 1024 * 1024,
            ).records
        )
    with path.open("rb") as stream:
        reader = make_reader(stream, validate_crcs=True)
        header = reader.get_header()
        summary = reader.get_summary()
    with path.open("rb") as stream:
        messages = [
            {
                "channel_id": message.channel_id,
                "sequence": message.sequence,
                "log_time": message.log_time,
                "publish_time": message.publish_time,
                "data_len": len(message.data),
                "data_sha256": sha256(message.data),
            }
            for _, _, message in make_reader(stream, validate_crcs=True).iter_messages(
                log_time_order=False
            )
        ]

    statistics = summary.statistics
    return {
        "format": "loom-mcap-oracle/v1",
        "file": {"bytes": len(data), "sha256": sha256(data)},
        "header": {"profile": header.profile, "library": header.library},
        "record_types": [type(record).__name__ for record in records],
        "data_end": {
            "data_section_crc": next(
                record.data_section_crc
                for record in records
                if type(record).__name__ == "DataEnd"
            )
        },
        "footer": vars(next(record for record in records if type(record).__name__ == "Footer")),
        "summary": {
            "statistics": {
                "message_count": statistics.message_count,
                "schema_count": statistics.schema_count,
                "channel_count": statistics.channel_count,
                "attachment_count": statistics.attachment_count,
                "metadata_count": statistics.metadata_count,
                "chunk_count": statistics.chunk_count,
                "message_start_time": statistics.message_start_time,
                "message_end_time": statistics.message_end_time,
                "channel_message_counts": {
                    str(key): value
                    for key, value in sorted(statistics.channel_message_counts.items())
                },
            },
            "schemas": [
                {
                    "id": schema.id,
                    "name": schema.name,
                    "encoding": schema.encoding,
                    "data_len": len(schema.data),
                    "data_sha256": sha256(schema.data),
                }
                for schema in sorted(summary.schemas.values(), key=lambda value: value.id)
            ],
            "channels": [
                {
                    "id": channel.id,
                    "schema_id": channel.schema_id,
                    "topic": channel.topic,
                    "message_encoding": channel.message_encoding,
                }
                for channel in sorted(summary.channels.values(), key=lambda value: value.id)
            ],
            "chunk_indexes": [
                {
                    "message_start_time": index.message_start_time,
                    "message_end_time": index.message_end_time,
                    "chunk_start_offset": index.chunk_start_offset,
                    "chunk_length": index.chunk_length,
                    "message_index_offsets": {
                        str(key): value
                        for key, value in sorted(index.message_index_offsets.items())
                    },
                    "message_index_length": index.message_index_length,
                    "compression": index.compression,
                    "compressed_size": index.compressed_size,
                    "uncompressed_size": index.uncompressed_size,
                }
                for index in summary.chunk_indexes
            ],
        },
        "messages": messages,
    }


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("sample", type=Path)
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    version = importlib.metadata.version("mcap")
    if version != "1.7.0":
        raise SystemExit(f"official oracle requires mcap==1.7.0, found {version}")
    result = json.dumps(generate(args.sample), indent=2, sort_keys=True) + "\n"
    if args.output:
        args.output.write_text(result)
    else:
        print(result, end="")


if __name__ == "__main__":
    main()
