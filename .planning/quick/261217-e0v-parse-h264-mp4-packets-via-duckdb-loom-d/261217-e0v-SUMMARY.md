---
status: complete
---

# MP4 sample tables in DuckDB SQL

Commit 42654fc adds the [recursive SELECT](../../../scripts/duckdb-mp4.sql),
an [independent comparison](../../../scripts/duckdb-mp4.py) and
[reproduction steps](../../../docs/duckdb-sql.md#inspect-an-mp4-through-trusted-sql-fallback).
The MDN flower clip was copied to a directory containing only the MP4.
Both builds took the native DuckDB fallback with no Loom verification or JIT.

All 150 video and 237 audio packets matched FFprobe on offsets, byte
lengths, timestamps, durations, key flags and SHA-256. FFmpeg decoded the
same 150 frame hashes from the SQL payloads and the original container.
The display window from 2 seconds inclusive to 3 seconds exclusive held 30
video packets and 174,403 bytes. Local negative probes rejected truncation,
an undersized box, an invalid sample count and a chunk outside mdat.

Single-threaded DuckDB 1.5.3 on macOS arm64 took a median of 46.34 ms
to materialize all packets using the LLVM-enabled binary after one warmup
and seven measurements. This excludes FFprobe and FFmpeg. The example
assumes this trusted clip's non-fragmented layout and loads it into memory.
