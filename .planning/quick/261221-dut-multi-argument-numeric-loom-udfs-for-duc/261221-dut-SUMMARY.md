# Multi-argument DuckDB scalars

- 99bc02e supports 1–16 same-type BIGINT, FLOAT or DOUBLE arguments. The
  L2S1 scalar kernel validates packed rows and charges every input word.
  DuckDB skips NULL rows. File and service calls retain their previous shape.
- 22d2343 adds numeric differential tests, synthetic attention and an optional
  [Qwen3.5-0.8B projection](../../../scripts/duckdb-qwen35.sql). Three pinned
  BF16 slices total 36 KiB. After RMSNorm on token 0, the 16 outputs of the
  first linear attention in_proj_a projection matched an independent DOUBLE
  reference within 8.89e-16. No full forward pass or text generation.
- DuckDB 1.5.3 and LLVM 22 on macOS ARM64. All 400002 selected rows matched
  native SQL. The original score demo also matched all ten million rows.
  Both JIT and no-JIT suites passed. 178 Rust tests passed across loom-jit,
  loom-runtime and loom-duckdb, along with Clippy, formatting and the
  architecture check.
