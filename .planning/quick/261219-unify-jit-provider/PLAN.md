# Unified JIT execution-provider migration

## Outcome

Use the validated Substrait plan as the normalized execution input and make the
L2S1 JIT the common execution engine. Unify preflight, native-code lifetime and
cache semantics, backend reporting, output/error behavior, and host input
binding. Keep specialized physical adapters only where the host requires them;
do not introduce another IR or interpreter fallback.

## Workstreams

1. **Shared native infrastructure and DecodeScan**
   - Consolidate duplicated C++ ORC setup/module verification and lifetime
     handling used by L2S1 and DuckDB DecodeScan.
   - Preserve bounded LRU caching, exact-plan cache keys, explicit JIT backend
     identity, overflow/status mapping, pinned-input checks, and no execution
     fallback.

2. **Scalar ExtendedExpression compatibility**
   - Convert the accepted scalar expression to an equivalent one-input
     Substrait Project/VirtualTable execution plan.
   - Keep `loom_apply` and `loom_apply_jit` public behavior, NULL partitioning,
     checked overflow and bounded plan size, while removing the independent
     `LoomUdfStep -> C++ IRBuilder` emitter.
   - Execute supported JIT calls through L2S1 and report the same cache/backend
     semantics as relational execution.

3. **Indexed/Lance physical adapter**
   - Add a checked adapter from required, fixed-width Indexed spans to the
     L2S1-compatible physical execution path, initially projection plus the
     existing supported expression subset.
   - Keep file identity, host authorization and range validation in the Indexed
     adapter. Unsupported kinds/nullability/layouts fail before execution.
   - Expose explicit JIT selection for the Lance/Indexed path and compare output
     with the existing Arrow reader; never retry on the native reader after a
     JIT execution failure.

4. **Retire native Arrow semantic / MLIR production path**
   - Delete `native_arrow_semantic`, `production_native_lowering`,
     `NativeBackendRequest/Report`, MLIR validation/lowering pipeline modules,
     their dedicated tests, feature/dependency wiring and obsolete scripts/docs.
   - Retain the supported Indexed/Arrow readers and the L2S1 LLVM JIT. Do not
     retain a compatibility interpreter or silently redirect removed APIs.

## Integration contract

- Substrait is the only normalized plan representation; adapters translate host
  inputs into it rather than creating a parallel execution IR.
- Preflight performs support/capability checks without publishing rows.
- Native code is keyed by the exact validated plan/kernel and remains alive for
  every cached entry point.
- Buffered execution is all-or-error. Overflow, malformed input and budget
  failures never trigger native fallback.
- Existing public SQL/UDF and scan entry points remain unless explicitly retired
  in workstream 4.

## Verification

- `cargo test --release --locked -p substrait-l2core --features jit`
- `cargo test --release --locked -p loom-ffi --no-default-features`
- `uv run scripts/duckdb-udf.py --jit`
- DuckDB execution-provider, DecodeScan and SQL integration tests
- Lance versioned fixture parity and explicit JIT rejection cases
- Spark and pandas suites when shared FFI behavior changes
- `bash scripts/runtime-validation-test.sh`
- `cargo fmt --all -- --check` and `git diff --check`

## Existing worktree

Uncommitted concept/UDF HTML reports, their quick-planning directories and
`assets/versions/rust-lance-6.lance.substrait` predate this task. Do not modify
or revert them during the migration.
