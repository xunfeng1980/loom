# Reusing verified physical kernels

- `10d05e0` separates template verification from binding immutable data. One compiled engine per encoding can scan different files, dictionaries, batch lengths and output layouts. The packed JIT emits 128-row SIMD blocks and a scalar tail.
- `b9f9526` adds the DuckDB flight SQL harness, a scalar control for the microbenchmark and separate validation timings.
- [Measurements and reproduction](../../../benchmarks/decoder/FLIGHTS.md) cover 336,776 input rows and five SQL paths. The first JIT query compiled three templates. Nine warm scans each reported 18 hits, 18 input checks and zero compilations.

The JIT-enabled loom-ffi library and physical tests passed 116 checks. The four-crate build without default features passed 165 tests. The benchmark passed Clippy with warnings denied. The existing DuckDB PLAIN scan passed all three checks. Tests and benchmark runs overlapped during development, so the recorded measurements were repeated after builds and tests finished.

The benchmark uses a separate C table function and worker-local code cache. The existing sidecar extension and persisted L2Core format are unchanged.
