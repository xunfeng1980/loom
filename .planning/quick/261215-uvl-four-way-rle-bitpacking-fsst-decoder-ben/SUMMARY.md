# Four-way physical decoder benchmark

- `820a222` adds closed, checked physical programs and the interpreter and MLIR/LLVM implementations. It covers run ends, the packed branch of the one-bit hybrid format, and three nonempty ASCII FSST columns.
- `aa04478` builds the pinned AnyBlox Wasm guests and compares them with independent Rust and both Loom paths. See the [reproduction instructions and results](../../../benchmarks/decoder/README.md) and [raw samples](../../../benchmarks/decoder/results/apple-m1-200k.json).

All 12 combinations matched original buffers at 8, 1,024, 200,000 and 1,000,000 rows. Repeating the 200,000-row run reproduced all input and Wasm hashes. The loom-ffi library passed 110 tests, and the two new physical tests passed both with JIT and with default features disabled.

These measurements cover synthetic, resident batches. The new instructions are internal to loom-ffi. They do not change the L2Core codec or DuckDB extension. The Wasm path runs the upstream decoder exports through a minimal host.
