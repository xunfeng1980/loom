# Physical Parquet scan in DuckDB

The generator reads the footer and V1 page headers. Its program reads file-backed input slices with relative offsets. The physical binding list covers the payloads and all intervening layout bytes, including the footer.

- `4abab07` adds layout extraction, IR generation and slice-relative verification.
- `3fbd4ca` connects the CLI, Arrow IPC, Arrow C Data Interface and DuckDB.
- `6f018b8` adds the reproducible comparison and scopes LLVM-only tests to the JIT feature.

DuckDB 1.5.3 matched all 10,000 rows in order for an arrow-rs fixture and an independent PyArrow 21 fixture. A changed value changed the query result with identical IR. A swapped sidecar produced a hash mismatch. The four affected crates passed 162 release tests with default features disabled.

Run `bash scripts/duckdb-physical.sh` with DuckDB CLI 1.5.3. The first implementation reads a whole file at bind time and accepts one uncompressed, dictionary-free PLAIN V1 page per required signed INT32 or INT64 column in one nonempty row group.
