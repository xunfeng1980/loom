# Direct DuckDB vector output

The [physical JIT backend](../../crates/loom-ffi/src/jit/physical/duckdb.rs) can decode an arbitrary row slice of a verified batch into the current flat DuckDB vectors. The [SQL adapter](src/flights/db.rs) exercises this path as `loom_duckdb` alongside the original `loom_jit` path through Rust buffers. The backend plugs into the benchmark table function. The existing sidecar extension, on-disk format and default `loom_scan` execution stay unchanged.

| Input | Destination | Implementation |
| --- | --- | --- |
| Exclusive u32 run ends + i32 values | INTEGER | Find the run containing the start row and clip writes to this chunk, including runs spanning multiple chunks. |
| One-bit packed status | BOOLEAN | Output 0/1 bytes directly. Reuse the 128-row SIMD loop with scalar handling for partial vectors, groups and unaligned starts. |
| Three non-null ASCII FSST columns | VARCHAR | Accumulate at most 12 bytes and store the length and zero-padded payload in one 16-byte inline slot. Longer values use DuckDB-owned storage. |

The adapter checks the [DuckDB 1.5.3 string layout](https://github.com/duckdb/duckdb/blob/v1.5.3/src/include/duckdb.h#L423-L437) at startup. The JIT stops before writing a value longer than twelve bytes. Rust decodes that row, resumes the compiled loop on subsequent rows, then assigns the long values through DuckDB's string API after releasing its mutable slice. Only the current callback holds vector pointers.

Machine code uses its own per-worker cache because the vector entry ABI differs from that of the buffer target. Each binding retains the verified immutable encoded file bytes across chunk calls. Every query reads and checks both files again. The SQL benchmark asserts that the direct path allocates none of the buffered path's three full decoded output arrays.

## Reproduce

Use the [flight benchmark setup](FLIGHTS.md#reproduce) and run the following commands separately from the repository root.

```sh
LOOM_DIRECT_FIRST=0 benchmarks/decoder/run-sql.sh > buffered-first.json
LOOM_DIRECT_FIRST=1 benchmarks/decoder/run-sql.sh > direct-first.json
cargo test --release --locked -p loom-ffi --test physical_duckdb
```

For the SQL ownership test, set `DUCKDB_LIB_DIR` and the platform's dynamic library search path to a directory containing the DuckDB 1.5.3 shared library, then run

```sh
cargo test --release --locked --manifest-path benchmarks/decoder/Cargo.toml --features sql --bin flight-sql
```

The extra test exercises values at and beyond the inline limit across two batches and four chunks. It materializes a table, drops the scan and files, then checks the persisted values. The flight codes themselves all fit inline.

The two fresh processes invert which JIT pays LLVM initialization. Both run the same [flight query and validation](FLIGHTS.md#what-runs) with nine interleaved warm samples per path. Compare first-use latency only for the backend that ran first among the JITs in its own process. This measures first use in a running DuckDB connection, without clearing the OS page cache.

## Measurements on Apple M1, 2026-12-15

DuckDB 1.5.3, one thread, macOS 26.5.2, Rust 1.92.0, LLVM 22.1.7. All six paths matched the original 336,776 rows in order and produced the same 35 aggregate groups in each process. The median of all 18 warm samples per path is computed from individual times across both runs. Times are milliseconds per query.

| Path | [Buffered first](results/apple-m1-buffered-first.json) | [Direct first](results/apple-m1-direct-first.json) | Pooled warm median |
| --- | ---: | ---: | ---: |
| Built-in Parquet | 12.29 | 10.19 | 11.43 |
| Handwritten Rust | 35.69 | 35.41 | 35.66 |
| AnyBlox Wasm | 40.68 | 41.95 | 41.10 |
| Loom interpreter | 80.17 | 78.52 | 79.37 |
| Loom buffered JIT | 34.23 | 33.75 | 34.00 |
| Loom direct DuckDB JIT | 21.34 | 18.93 | 20.92 |

The direct target reduced warm query latency by 37.6% and 43.9% within the two processes, or 38.5% comparing pooled medians. Variation includes a 97.85 ms buffered sample in the first process. The files retain every sample. The native Parquet control reads a different 643,590-byte file using its own scan implementation. All five custom paths read the same 5,109,738 bytes and validate their digests.

**Output cost.** The comparable measurement is the median of each buffered sample's combined `decode_ns + bridge_ns` against the direct sample's `fused_decode_write_ns`. It dropped from 17.01 to 2.17 ms across the 18 samples. Direct output includes vector access, decoding, any heap assignments and setting the chunk size. Its separate decode and bridge counters are zero because both operations share this one timer. Each direct query emitted 166 chunks with zero heap assignments. The result applies to the observed short-string mix.

**First use.** With its own process initializing LLVM, buffered JIT took 417.86 ms including 382.47 ms to compile, and direct JIT took 387.88 ms including 368.51 ms to compile. These are single observations. Both paths compiled three kernels and had 15 hits on their first query, then 18 hits and zero compilations per warm query. Every query checked 18 encoded inputs.
