# Substrait native execution-provider migration

## Target

Use standard Substrait as the only public logical plan representation. Loom
provides typed physical decoding and LLVM-native acceleration for supported
subgraphs. Unsupported subgraphs execute through the current host (DuckDB,
Spark, pandas) rather than a Loom interpreter. Explicit Loom-required mode
rejects unsupported plans; acceleration mode reports host fallback and never
retries after an execution error.

## Work discovery

Parallel read-only agents map: (1) full-Substrait admission and normalization,
(2) JIT/interpreter ownership and deletion impact, (3) Spark/DuckDB/pandas
host-fallback integration, and (4) formal/K removal, coverage and docs.

## Current scope: DuckDB only

Do not modify Spark. First prove the execution-provider model in DuckDB:
Substrait produced by the existing bound-plan producer, a fused supported
whole-plan Loom JIT path, and the existing DuckDB native path as the planning-
time fallback. No execution-error retry and no per-operator switching in the
first slice. Formal/interpreter cleanup waits until the replacement path and
its differential tests pass.

## DuckDB vertical-slice contract

Three agents implement separate layers:

- Rust provider normalization in `contrib/duckdb-ext/rust`: validated standard
  Plan to L2S1 Filter/Project, schema pruning/remapping, append emit, checked
  overflow options, NamedTable to packed RecordInput, and input SQL.
- FFI/JIT in `crates/loom-ffi`, `crates/substrait-l2core`, `contrib/sql-ext`:
  explicit-JIT Arrow C Data and schema export, preflight and empty-input
  behavior, without changing the existing API by accident.
- C++ in `contrib/duckdb-ext`: `loom_query`/`loom_plan` provider selection,
  internal `__loom_jit(TABLE, BLOB)` with `L2S1_JIT` explain marker, packed
  required-INTEGER input and Arrow output. Native SQL remains the fallback.

Acceptance starts with `SELECT customer FROM orders WHERE customer > 1`, then
empty results, overflow-no-retry, grants, CTE shadowing, transactions, Sort,
Join and nullable fallback. Default non-LLVM builds retain existing behavior.

## Review corrections

The independent reviewer required three fixes before acceptance: prune Project
expressions using parent-needed ordinals; do not treat table-in/out local-final
as a unique EOF; and preserve the existing loom_plan destination-scope
contract. The provider therefore executes pure Filter/Project per input chunk,
with shared cumulative budgets and poisoned state. Each published chunk is an
independent window; later failures cannot retract earlier windows and must be
covered explicitly. Planning-time JIT preflight is required, while runtime
errors never retry through native SQL. The execution-provider suite must be
part of the LLVM CI gate.

## Final budget blocker

Final review additionally requires cumulative steps, output cells and output
bytes across chunk windows, not only cumulative input bytes. Global state must
reserve before execution/allocation and settle actual usage on success. Add a
two-chunk small-limit test and the 1<<20+1-cell regression. Do not proceed to
formal/interpreter cleanup until this gate passes.

## Interpreter removal

The DuckDB provider no longer uses a Loom interpreter: supported plans use LLVM
JIT and other plans use the already validated DuckDB native path. Formal/Lean/K
artifacts are now removed. Remove the Rust interpreter as a production executor
while retaining the enum/wire tag only where needed for compatibility and
returning an explicit backend-unavailable error. Auto must not silently select
an interpreter. DuckDB native and other host-native fallbacks remain valid.
Do not remove structural validation or JIT preflight, and do not modify Spark.

## Guardrails

No silent fallback after execution begins. Host grants and budgets remain
cumulative and per run. Plan splitting uses fused subgraphs and Arrow C Data
boundaries, not per-row conversion. Preserve a compatibility path until each
replacement passes semantic differential tests. Do not claim full Substrait
execution by Loom JIT or end-to-end security verification.
