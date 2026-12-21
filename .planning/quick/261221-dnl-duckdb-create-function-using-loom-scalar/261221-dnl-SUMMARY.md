# SQL-defined DuckDB scalar JIT demo

Tested on 2026-12-21 with DuckDB 1.5.3 and LLVM 22 on macOS ARM64.

- c5bcdc2 recognizes CREATE FUNCTION with the USING LOOM suffix, uses DuckDB's
  expression parser and builds a checked L2S1 projection in memory. A temporary
  scalar catalog entry retains the compiled program for this connection.
- fa84b9b includes a [runnable example](../../../scripts/duckdb-create-function.sql).
  All ten million rows matched a guarded SQL baseline. NULL input propagates
  for Loom scalars. DuckDB's bare greatest ignores NULLs.
- The JIT and non-JIT extension suites passed. Checked filtered batches,
  multiple functions, rollback, disabled external access, overflow,
  unsupported expressions, duplicate names and isolation. All 77 DuckDB Rust
  tests passed, along with Clippy, formatting and the architecture gate.
- A local timing check used the existing SQL UDF comparison's ten million
  non-null hash-derived inputs, one thread, two warm-ups and seven alternating
  prepared SUM runs. Median times were 120 ms for guarded SQL, 41 ms for score
  and 39 ms for loom_apply_jit with the clip fixture. Each sum was 428727193.
  Definition, compilation and data generation are outside these timings.
- The demo supports one BIGINT argument and up to 16 input-dependent binary
  operations. Definitions last for the connection. DROP FUNCTION in DuckDB
  1.5.3 targets macros. No persistent catalog or replacement support was added.
