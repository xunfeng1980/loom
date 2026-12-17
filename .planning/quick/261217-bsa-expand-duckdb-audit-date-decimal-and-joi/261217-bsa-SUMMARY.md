---
status: complete
---

# DuckDB whole-query audit coverage

All product changes are in [the DuckDB extension](../../../contrib/duckdb-ext/README.md).
The observer is still opt-in, discards plan contents after the callback
and leaves DuckDB execution unchanged. The explicit SQL string interfaces
retain their previous scope. No core crate, public ABI or grant rules changed.

| Commit | Result |
| --- | --- |
| b29ac36 | Map dates, decimal types, expressions, aggregate outputs, join scopes, CTEs and references to typed Substrait |
| b453c6a | Inspect bound DuckDB types and operators, preserve output bindings and recognize the strict scalar guard |
| c105180 | Compare native query results and table inventories, test failure cases and document measured coverage |

## Native and replay checks

DuckDB 1.5.3 on macOS arm64 ran the 22 TPC-H queries at SF 0.01.
Both the default and LLVM builds returned 22/22 identical native results
with audit off and on. The expected table inventories matched in all 22
cases. Complete verified plans increased from Q13 alone on b427b7b to
18 queries. Three products in Q11, Q14 and Q20 require a decimal
intermediate wider than the verifier permits. Q12 needs HUGEINT.
All four were unsupported. No plan was denied, rejected or errored with
all eight table grants.

A separate local test build captured plans for synthetic queries only.
The regular extension replayed all 18 verified TPC-H plans and all 28
verified new regression plans through loom_plan. Rows, multiplicities,
order, names and column types matched native DuckDB. The capture code is
absent from the distributed extension and the regular audit test.

Directly dividing a decimal SUM by COUNT changed the last digit in Q1.
The adapter accumulates exact unscaled units and scales the denominator.
This lowering requires a binary64 finalizer. Hosts with a wider C++ long
double retain the unsupported decision for Q1, Q17 and Q22.

## Tests

- The default and LLVM builds each passed the 14 prior audit examples,
  19 type and DISTINCT cases, 18 join cases, two-connection isolation,
  13 explicit SQL comparisons and 25 expected failures. The plan suite
  passed 35 SQL comparisons and 71 expected failures. FooZip returned 214
  with the same LLVM extension hash before and after the test.
- The DuckDB smoke script ran 293 passing Rust tests with one ignored
  trace check. The separate verified_loops ignored-test run passed that
  K trace check, giving 294 passes total. The adapter accounts for 32.
  The existing ingress deprecation warnings remain.
- Workspace and adapter Clippy, adapter rustfmt, Ruff, Black, core
  invariants, extension ABI and git diff checks passed. The README example
  produced the documented plan sizes and decisions.
- Eight alternating warm pairs on one thread measured median CLI totals
  of 31.0 ms off and 45.5 ms on with the default build. The LLVM build
  measured 31.5 ms and 45.0 ms. Median paired increases were 14.5 ms and
  13.5 ms. These small-data estimates include native execution.
- No push or remote CI run.
