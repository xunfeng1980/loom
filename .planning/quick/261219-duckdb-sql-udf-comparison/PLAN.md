# DuckDB SQL versus Loom JIT UDF comparison

Create and run `scripts/duckdb-sql-udf-compare.sql` using the same clip
expression `least(100, greatest(0, x * 3 + 7))` through a native DuckDB macro
and `loom_apply_jit` with `assets/udf/clip.substrait`.

Verify representative rows, NULL propagation and one million generated rows,
then compare prepared single-thread SUM queries over ten million rows after
warmup. Rebuild the current JIT extension with LLVM 22 before running. Record
actual results and avoid generalizing a local microbenchmark into a universal
performance claim.
