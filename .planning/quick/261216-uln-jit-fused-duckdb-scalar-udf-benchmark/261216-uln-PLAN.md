# JIT for verified DuckDB scalar functions

1. Add an optional LLVM ORC backend for the existing validated signed BIGINT profile. Compile one checked loop per program, retain executable code with the bound plan and preserve NULL, overflow and file access semantics. Keep the default extension independent of LLVM.
2. Exercise both backends against SQL and handwritten C++ UDFs. Measure first queries and warm prepared runs with one and four threads on the same data, record results and limitations, run regressions and push main.
