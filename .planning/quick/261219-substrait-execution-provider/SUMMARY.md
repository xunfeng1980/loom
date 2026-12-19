# Substrait execution-provider migration — summary

## Delivered

- Added a DuckDB execution-provider vertical slice. The existing bound-plan
  producer and authorization path emits a standard Substrait Plan; a fused,
  supported single-table required-INTEGER Filter/Project is normalized and
  executed by Loom LLVM JIT. Other plans use the already validated DuckDB
  native SQL path. No Spark files were changed.
- Added `loom_duckdb_jit_prepare`, schema pruning and ordinal remapping,
  append-only Project emit normalization, checked overflow options,
  NamedTable→RecordInput conversion and source SQL generation.
- Added internal `system.main.__loom_jit(TABLE, BLOB)`, explicit-JIT preflight,
  packed DataChunk input, Arrow C Data schema/result export and the `L2S1_JIT`
  explain marker. Planning-time unsupported cases fall back; execution errors
  never retry through native SQL.
- Executes each input chunk as an independent window. Global state enforces
  cumulative steps, input bytes, output cells and output bytes with upper-bound
  reservation, actual-usage settlement and poisoned failure handling. Later
  failures cannot be hidden by an earlier successful chunk or trigger a retry.
- Removed all Lean/K artifacts, formal coverage and formal-safety marketing.
  Renamed the remaining gate to `scripts/runtime-validation-test.sh` while
  preserving structural validation, host authorization, resource limits and
  fail-closed checks.
- Removed the general relational and streaming Rust Interpreter from production
  execution. Auto no longer selects an interpreter; compatibility tags return
  `backend_unavailable`. JIT and host-native execution remain. ARM keeps
  load/inspect/preflight but rejects relational execution without a supported
  backend.

## Verification

- DuckDB provider: 10 native/loom_query/loom_plan comparisons, including
  `1<<20+1` output-cell and cross-chunk budget cases.
- `decode_sql.py --jit`, prepared decoder and external-access checks.
- Default DuckDB SQL: 20 comparisons and 42 expected rejections; TPC-H SF 0.01
  22/22 schemas and rows.
- `loom-duckdb`: 33 tests; L2S1, C Data, C smoke, JIT, fuzz and runtime-validation
  suites; full workspace Clippy with warnings denied; core ABI checks.
- Kaitai 20-format and real-producer suites; 25 sensor cases; ARM64 static
  binary build plus inspect/backend-unavailable contract.
- `cargo fmt --all -- --check` and `git diff --check`.

## Remaining limitations

- The provider slice does not implement arbitrary Substrait or per-operator
  splitting. Unsupported plans use the host, not a Loom interpreter.
- Full JIT `loom-ffi` still has SIGSEGVs in pre-existing native Arrow/physical
  JIT tests. The modified L2S1 and DuckDB provider JIT paths pass independently.
- ARM64 was built and checked as an AArch64 ELF, but QEMU execution was not run
  because qemu-aarch64 is unavailable.
- No git commit or push has been performed by the implementation agents.
