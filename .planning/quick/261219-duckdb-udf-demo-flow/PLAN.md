# DuckDB Loom UDF demo flow

Create a self-contained Chinese HTML walkthrough of the current DuckDB scalar
UDF demo at main 1ab6976. Show ExtendedExpression production, host file access,
validation and lowering, DuckDB vector execution versus LLVM JIT, the SQL macro
call path, NULL-safe native comparison, actual 10-million-row correctness and
local timing results. Distinguish C++ vector kernels from the retired general
Rust Interpreter and avoid claiming arbitrary SQL UDF support or universal
speedups.
