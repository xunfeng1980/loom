---
status: complete
---

# DuckDB plan compilation, enforcement and Linux linking

The public SQL functions now use the same bound operators and Substrait
producer as the audit hook. Explicit SQL goes through a parsed-tree guard
before binding, then through scan inventory, execution checks and table
authorization. Audit continues to observe ordinary SQL. The plan-only
host rechecks grants for each request and discards pending replies if
the policy revision changes.

| Commit | Change |
| --- | --- |
| f6eb477 | Bind in-memory Plan bytes without requiring file access. |
| 2daa492, 4c1c6a1 | Share the bound visitor, preserve portable export names and remove the duplicate DuckDB SQL parser and private lookup ABI. |
| 42d9710 | Add the trusted plan host, current grants, revocation and output limits. |
| 6c9e192 | Use weak constexpr copies under Linux GCC and link the thread dependency. |
| 437237d | Add the signed TPC-H fixture and the SQL, host and pandas checks to CI. |
| 9f1354c | Compare native, inline and independently replayed results. Verify full and incomplete grants. |
| 21a127f | Document the SQL profile and the distinction between audit and plan enforcement. |

## Local verification

- macOS arm64, DuckDB 1.5.3. At SF 0.01 the default and LLVM builds passed
  all 22 native, inline and export/replay comparisons. The default build
  repeated the comparison at SF 0.1. The tests check column names, types,
  ordered results, table inventory and CLI authorization with one grant
  removed. The files replay in a fresh in-memory database. This is a
  correctness check. It establishes no performance parity.
- Both builds passed 22/22 audit decisions, 20 additional SQL comparisons,
  42 expected SQL rejections, 38 independent plan comparisons and 77
  expected plan errors. The connection test and eight pandas tests passed.
- The plan host passed the same seven groups on both builds. An unchanged
  two-table Plan returned rejected, ok, rejected, ok across four revisions.
  Revoking and immediately restoring a grant discarded an in-flight reply.
  A newly exported SQL Plan also failed after revocation.
- The DuckDB smoke script passed Parquet, scalar UDF, HTTP and Rust checks.
  Its Rust suite passed 289 tests with one ignored, excluding the Vortex
  and Lance ingress packages as configured. The subsequent verified_loops
  run with --include-ignored passed all seven, including the K trace.
  Workspace Clippy, rustfmt for the adapter, Python lint, core invariants
  and DuckDB adapter ABI checks passed.
- The Linux agent reproduced both duplicate symbols with x86_64 GNU
  GCC 15.2.0, ld.bfd 2.45 and DuckDB 1.5.3 archives. The C++ relocatable
  link passed after the change. The complete Linux Rust link and native
  extension load still require a Linux runner. No push or remote run.

## Boundaries

- The [SQL profile](../../../docs/duckdb-sql.md) remains restricted.
  The trusted caller supplies the catalog, SQL scope and grants.
- The [plan host](../../../contrib/duckdb-ext/host/README.md) exposes only
  Plan bytes to the untrusted caller. The host controls its Python process
  and connection. It cannot revoke previously delivered data or provide
  hard operating system limits on native execution.
