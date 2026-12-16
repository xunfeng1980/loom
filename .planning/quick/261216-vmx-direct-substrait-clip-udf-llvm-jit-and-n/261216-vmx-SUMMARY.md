---
status: complete
---

# Direct Substrait UDF in DuckDB

- `498d1b4` accepts bounded Substrait 0.110.0 ExtendedExpression protobufs,
  verifies nullable i64 inputs, signatures and overflow options and reuses the
  vector and LLVM steps. The Python fixture and L2IR clip produce identical steps.
- `25bc10d` checks SQL parity and documents [timings and commands](../../../docs/duckdb-udf.md#substrait-clip-vs-handwritten-c).

On Apple M1 with DuckDB v1.5.3 and LLVM 22.1.7, all ten 10-million-row runs
returned 428727193. Median warm query times in milliseconds for Substrait JIT
and native C++ were 22.32 and 24.50 at one thread, 8.43 and 8.48 at four.
The first JIT query was slower at both thread counts.

The filtered comparison had zero differences on 400,002 rows. A separate
Substrait expression for `-11 - x*x` agreed with SQL on 40,001 rows. The
DuckDB smoke suite passed, including 215 Rust tests with two existing skips.
Core ABI, Clippy, rustfmt, Ruff and deterministic fixture regeneration passed.
The new parser covers the documented scalar subset and has no formal proof.
