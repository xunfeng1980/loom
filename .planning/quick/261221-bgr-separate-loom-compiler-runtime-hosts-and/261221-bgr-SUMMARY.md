# Separate Loom compiler, runtime, host and adapter dependencies

Completed locally on macOS arm64 on 2026-12-21. The three parallel worktrees
covered compiler/JIT, relational validation, and host policy and CLI. The main
worktree handled the FFI, input binding, integration, package moves and CI.

## Changes

- 1474060 and 4045ad2 move the SQL, HTTP, UDF and file reader ABI to the DuckDB
  adapter. The only workspace production dependency of loom-ffi is loom-runtime.
  Arrow and JSON remain at the ABI boundary.
- bedd8ae and e3050d4 separate producers from execution and typed validation from
  DuckDB SQL rendering. Production LLVM code no longer selects a backend.
- 916dbc3, 6152159, 32fa8d7 and 65caae1 introduce deferred host readers, common
  scoped worker supervision, a separate sensor demo and optional format producers.
- dbefee3 separates the runtime library and worker package, moves format and
  host adapters, updates the fuzz workspace and checks all 19 packages in CI.
  See [workspace boundaries](../../../docs/architecture.md) for migration details.

## Evidence

- The main release suite with JIT, DuckDB CLI and native DuckDB passed 427 tests.
  Both deferred submit integration tests passed against a built worker. The
  no-default-feature suite passed 264 tests excluding the Lance SDK package.
- The Lance SDK triggered a large Cargo rebuild. For a separate local check,
  rustc rebuilt the current source-ingress and lance-ingress libraries and their
  two integration test binaries against the cached Lance 7.0.0 dependency set.
  All nine tests passed. The full SDK Cargo rebuild was stopped.
- The test-only feature guards in 90f71a8a were checked with 25 targeted
  tests without default features and 68 with JIT.
- Both runtime and DuckDB C ABI checks passed. Clippy passed on the 18 packages
  outside the Lance SDK. The separate fuzz workspace passed 14 deterministic
  tests and built its targets with cargo check.
- All 37 portable fixtures passed on this host. Ten real Kaitai inputs matched
  buffered execution and four stream chunk sizes. All 37 truncations were rejected.
- Python passed 9 tests with no DuckDB installed and 19 with DuckDB. Spark JNI
  passed 41. DuckDB loom_run passed 9. Three hosts agreed on 12 results, 19
  rejections and a 67,200,000-byte aggregate.
- DuckDB 1.5.3 passed 38 plan comparisons and 77 expected errors, 20 SQL
  comparisons and 42 expected rejections, and 56 provider comparisons including
  TPC-H SF 0.01. All 22 queries matched. Q6 ran through LLVM and the remaining
  21 used DuckDB. UDF, serve, MCP, HTTP policy, compute pushdown and 25 sensor checks passed.

## Limits

The public L2S1 producer and executable names are unchanged. Library names,
the low-level Renderer API, LocalFile construction, and the location of
host-specific C symbols changed. DuckDB still executes only 19/26 relation
forms in the coverage suite. These are local checks. No Linux CI or
cross-architecture rerun was performed. The local extension linker warned
about macOS 26.5 objects with a 26.0 deployment target.
