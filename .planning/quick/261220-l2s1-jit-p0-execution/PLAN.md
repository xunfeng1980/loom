# Execute L2S1 JIT P0

## Baseline and non-negotiables

Baseline is `9558eea` plus the two local P0 planning commits. Only
`substrait-l2core/1` may represent a program. All execution uses the common LLVM
JIT. No interpreter, second protocol, NativeIndexed backend, Hash Join, AOT or
streaming windows. Explicit JIT and execution failures never fall back.

## Parallel ownership

1. **A — Evidence and preflight**: `conformance/kaitai/**`, CI coverage reports,
   `crates/substrait-l2core/src/support.rs`. Separate compile, preflight, actual
   backend, execution, match, expected rejection and not_run. Do not edit CLI or
   runtime execution.
2. **B — Types and expressions**: `contrib/sql-ext/src/jit/{emit.rs,value.rs,
   mod.rs,record.rs,engine.rs}` and focused core/FFI tests. Add nullable values,
   FP32/FP64, UTF-8/Bytes and their Project/Filter/comparison semantics. Do not
   edit variable.rs or stream.rs.
3. **C — Complex records**: `contrib/sql-ext/src/jit/variable.rs`, RecordInput
   validation under `crates/loom-substrait-scan`, complex-record tests and
   format-specific conformance fixtures. Implement UDP/STL then SHX/utmp/packets
   using layout-driven LLVM, never filename-specific parsers. Do not edit shared
   emitter/main loop/streaming budget files.
4. **D — Streaming and CLI**: `contrib/sql-ext/src/jit/stream.rs`,
   `crates/substrait-l2core/src/program.rs`, `crates/loom-cli/src/execute.rs`,
   `scripts/stream-input.py`, streaming fuzz/CLI tests. Separate buffered 64 MiB
   from explicitly authorized stream sessions; add --stream/chunk options,
   incremental file/stdin, preflight and exact failure accounting.

## Integration contract

B owns new SlotType/value representations and output conversion. C consumes that
interface without modifying it; missing helpers are reported to root. D owns
stream-session changes and must preserve C's complex-record decoding semantics.
A's CI/report expectations are updated only after real B/C/D execution succeeds.

Results own their memory. Pointer/offset/length checks precede addresses. Hidden
and filtered fields remain validated. Integer extremes are never NULL. Float
NaN/infinity are rejected. UTF-8 and hex expansion are budgeted. Stream input
never calls read_to_end and publishes only after clean EOF. No new successful
case is reported until it actually executes on JIT and matches the independent
oracle.

## Verification

Per-agent focused tests, then no-JIT/JIT core and CLI, four real formats and 19
truncations, complex packets, 84 MB file/pipe/Rust streaming with exact budgets,
DuckDB/FFI/Spark/pandas when shared output changes, fuzz, workspace checks and
the full HTML audit. No agent commits or pushes; root integrates and reviews.
