# Direct DuckDB output

- `8993e06` adds a separate JIT cache and checked DuckDB chunk bindings for integer run ends, packed booleans, and three ASCII FSST columns.
- `291924a` integrates the output path into the benchmark and tests DuckDB-owned strings across chunk and file boundaries.

The [matched runs](../../../benchmarks/decoder/DUCKDB.md) compare both LLVM initialization orders. Pooled warm query medians were 34.00 ms buffered and 20.92 ms direct. All six paths matched all 336,776 rows and 35 groups. The sidecar extension and persisted format are unchanged.

Validation included 111 library tests, five existing physical tests, three new target tests, two physical tests without default features, the DuckDB long-string ownership test and benchmark Clippy with warnings denied.
