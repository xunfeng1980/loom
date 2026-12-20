---
status: complete
date: 2026-12-21
base: 504e74f
---

# Shared execution and host policy

Three workers covered the host adapters, JIT and gateways. The integration
work joined those changes to the policy, FFI and relational boundaries.

- P0. L2S1 exposes read, function, capability and output requirements. Host
  grants apply at binding and session creation, including indexed and streamed
  execution. Python export, verification and execution share JIT plan bytes.
  Spark defers input collection and DuckDB honors explicit JIT budgets.
  Scoped MCP operations and the loopback node check dataset and plan grants.
- P1. The standalone runtime depends on loom-jit without SQL, YAML or DuckDB.
  The DuckDB plan adapter owns capability checks, path binding, row operators
  and executable SQL. CLI preflight can check a binding before input I/O.
  Python and DuckDB publish a final Arrow batch for supported record streams.
- P2. Deleted the unused FFI layout interpreter and duplicate execution
  contracts. Kept retired ABI tags for explicit rejection. Added checks for
  Arrow ownership, C exports, adapter features and large-stream parity.

## Evidence on macOS ARM64

- Release JIT tests across 12 Rust packages passed 372 cases. Two local-worker
  tests skipped by default passed in the separate three-test submit suite.
  A focused rerun of the runtime and core passed 92 tests after gating
  JIT-only code. These counts overlap.
- Cargo fmt, no-default-feature Clippy for the 12 packages with MCP DuckDB,
  changed Python file Ruff checks and both native ABI checks passed.
- Standalone executable replay passed 37 cases. Python passed 9 tests in a
  DuckDB-free environment and 19 with optional dependencies. Direct DuckDB
  passed 9. Spark JNI passed 41 with the rebuilt native bridge.
- The CLI, Python and DuckDB matched 12 results and 19 expected denials.
  A 67,200,000-byte stream split into 65,533-byte chunks gave the same row
  [5760000, 67.0, 150]. DuckDB marked the count column nullable on Arrow
  export. Field names, value types and actual nulls and values matched.
- DuckDB relational tests covered 38 SQL comparisons and 77 expected errors.
  The SQL producer passed 20 comparisons and 42 expected rejections. SF 0.01
  TPC-H matched on all 22 queries. The provider selected JIT only on Q6 and
  native DuckDB on the other 21. The focused provider suite selected JIT in
  27 of 34 comparisons.
- MCP stdio and HTTP covered scoped discovery, plan pinning, authorization,
  budget denial and recovery. Local pushdown processed 2,000,000 records
  from an 8,000,000-byte logical file and returned [3, 25.0, 31].

## Limits

Some shared expression and relation validation helpers still construct
temporary SQL fragments. Streaming requires sequential global record
aggregates. Column grants cover declared named schemas. Host-pinned grants
do not implement business-specific release rules. The order and HTTP tools
keep their own policies. Remote CI and cross-architecture replay were not run.
