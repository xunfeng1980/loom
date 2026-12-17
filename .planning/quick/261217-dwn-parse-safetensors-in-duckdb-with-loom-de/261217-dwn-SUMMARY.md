---
status: complete
---

# MiniLM decoded with trusted DuckDB SQL

Commit 22803e2 adds the [SQL decoder](../../../scripts/duckdb-safetensors.sql),
SDK checks and a [reproduction guide](../../../docs/duckdb-safetensors.md#decode-minilm-using-duckdb-sql-alone).
The unchanged DuckDB extension used native fallback and emitted no verified
plan. The original model and vocabulary sufficed. Reading words directly at
computed offsets avoided the excessive memory cost of slicing the whole
checkpoint for every row.

The SDK matched every name, shape and all 22,713,728 values across 104
tensors byte for byte. Both plan readers and SQL agreed on the five Paris
neighbors and scores. The small fixtures passed on default and LLVM builds
including I64 extrema, signed zero, a truncated payload and bad header length.
The full model test passed on the LLVM build. Ruff and the CLI example passed.

On macOS arm64 with DuckDB 1.5.3 and one thread the median of five timed
runs after warmup was 672.358 ms via SQL and 98.363 ms with the existing
FixedWidthScan plan for Paris top five. Full SQL table materialization
took 1310.513 ms. This example is for one trusted local checkpoint with
nonempty one- or two-dimensional F32 or I64 tensors.
