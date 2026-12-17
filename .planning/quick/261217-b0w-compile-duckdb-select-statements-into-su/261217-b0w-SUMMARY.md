---
status: complete
---

# DuckDB SELECT to Substrait

Added two explicit entry points in DuckDB 1.5.3. The
[guide](../../../docs/duckdb-sql.md) includes runnable queries, limits,
authorization boundaries and a proposal for connection-wide checks.

## Implementation

| Commit | Change |
| --- | --- |
| 9f3585d | Introduce the catalog callback, C ABI and failing translation tests |
| 98118c0 | Parse a bounded SELECT and emit typed Substrait 0.110.0 Protobuf |
| 7c9aaf0 | Register loom_compile and loom_query and reuse DuckDB's built-in query binder |
| 4b665f0 | Add native comparisons, negative tests, CI steps and the design note |
| e5d8a4d | Fix an unused import reported by release Clippy after cleanup |

The producer uses the locked sqlparser DuckDB dialect and live base-table
metadata. Export retains portable names. Inline execution checks exact grants
before schema lookup and binds a qualified name to prevent an outer CTE from
shadowing the inspected table. A failing CTE case demonstrated the original
problem and passed after qualification.

The host remains responsible for the surrounding statement and the grant
list. Moving a customer join outside the verified orders query succeeded
with an orders-only grant. Putting the join inside failed with the same
grant. The proposed global design uses a connection policy, a full bound
plan mapping at post-bind, and execution of the same authorized tree. No
planner hook was installed.

## Checks on macOS arm64

- Both builds of the extension passed 13 native vs inline vs file comparisons
  and 25 expected denials in `scripts/duckdb-sql.py`. The tests decode the
  exported Protobuf independently and verify it with the CLI. The documented
  filter produced 203 bytes. The inline outer filter returned 15 and 25.
- Both passed `scripts/duckdb-plan.py` with 35 SQL comparisons and 71 expected
  errors. The LLVM FooZip regression returned 214 and verified the unchanged
  extension digest during the run.
- The interpreter smoke suite passed 269 tests. Its ignored K trace test
  passed separately. The eight SQL frontend and ABI tests passed.
- Release workspace Clippy with the CI flags, the core dependency and ABI
  checks, targeted rustfmt, Ruff and whitespace checks passed. A separate
  Clippy run including test targets found pre-existing lints in legacy
  decoder tests. The build also emitted existing deprecation warnings and
  a macOS deployment target warning for the BLAKE3 NEON object.
- No push or remote CI run. Linux verification is pending CI.
