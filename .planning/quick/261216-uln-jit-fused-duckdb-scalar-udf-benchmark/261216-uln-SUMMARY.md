---
status: complete
---

# LLVM JIT for DuckDB scalar UDFs

Commit `41decba` adds the optional `LOOM_UDF_JIT` build and
`loom_apply_jit`. Rust verifies the existing profile and LLVM ORC compiles
one checked loop. Plans keep their code alive across cache eviction.

Commit `058f348` adds cache, overflow, selection and correctness checks,
a Linux CI step and [benchmark instructions](../../../docs/duckdb-udf.md).

- Tested LLVM 22.1.7 with DuckDB v1.5.3 on macOS ARM64 and ran a second
  SQL smoke test on LLVM 20.1.8. The default build linked without LLVM.
- Local smoke tests passed with 211 Rust tests and two existing ignored
  tests. Both paths matched 400,002 filtered rows per expression. JIT and
  C++ agreed on 30,522 MiniLM coordinates.
- Three independent trials per thread count measured 24 prepared queries
  per case over 10 million rows. JIT vs C++ single-thread medians were
  15.56 vs 14.87 ms for double and 21.94 vs 24.33 ms for clip. Four-thread
  medians were 6.04 vs 5.07 ms and 7.58 vs 7.77 ms. Parallel clip results
  overlapped across trials. First JIT binds took 2.44 to 3.78 ms across
  the four median measurements.
