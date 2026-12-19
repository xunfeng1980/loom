# Spark and pandas execution-provider integration — summary

## Delivered

- Spark `AUTO` now uses explicit Loom JIT for supported whole plans and returns
  the original Spark `Dataset<Row>` for planning-time unsupported cases. The
  fallback does not repack input or rebuild a driver-local dataset. Explicit
  JIT failures never retry through Spark native execution.
- Spark exposes `LOOM_JIT` versus `SPARK_NATIVE` in execution reports and
  `explain()`. `Backend.INTERPRETER` is rejected across IPC, C Data, streaming
  and preflight. No Loom Interpreter was reintroduced.
- Spark CI now installs versioned LLVM/MLIR 22 packages and configures the
  corresponding toolchain paths.
- pandas Join/Group/Sort executes through DuckDB native physical plans, while
  required-i32 Filter/Project has a tested Loom JIT capability probe. Public
  `loom-pandas-ext` and nullable input still fall back by design.
- Added execution-route, authorization, empty-input, execution-error and
  backend-selection tests and updated the relevant guides.

## Verification

- Spark Java 17 / Spark 4.0.2: **36 tests, 0 failures, 0 errors, 0 skipped**,
  including 16 real `local[1]` SparkPlanRunner tests.
- pandas: **10 tests passed**, including native fallback, a real L2S1_JIT
  probe and grant denials. The original demo returns east 3, north 3, west 2.
- `cargo test --release --locked -p loom-ffi --no-default-features`: all tests
  passed (73 unit tests plus integration suites).
- `cargo test --release --locked -p substrait-l2core --features jit --test extended`:
  6 passed.
- `cargo fmt --all -- --check` and `git diff --check`.

## Boundaries

- Spark fallback is planning-time only; execution errors are terminal. The
  high-level supported JIT path still materializes supported input as before,
  while native fallback returns the original distributed Dataset directly.
- Public pandas execution remains primarily DuckDB native because the provider
  currently requires `loom-duckdb` and required-i32 input. The JIT test is an
  explicit capability probe, not a claim of universal public pandas JIT.
- Ubuntu Spark CI configuration was updated but not executed locally.
- No git commit or push has been performed by the implementation agents.
