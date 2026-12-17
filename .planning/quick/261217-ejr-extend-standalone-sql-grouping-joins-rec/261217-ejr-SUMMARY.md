---
status: complete
---

# Standalone SQL reports and cached LLVM pipelines

- aa4bb51 adds typed projections, three-valued logic, GROUP BY and five
  aggregates, ORDER BY and LIMIT, bounded recursive state, inner/left
  equi-joins and shared per-execution [limits](../../../contrib/sql-ext/README.md).
- 55e67d1 adds optional LLVM ORC code generation from verified INTEGER and
  BOOLEAN pipelines. Each thread keeps 16 entries. Native execution
  preserves the decoder's input checks and active-branch overflow checks.
- 9e3e80e bounds the storage used for ORDER BY with LIMIT. The million-row
  test selected 1,000,000, 999,999 and 999,998 with a three-row sorting budget.
- af1f7b0 adds a [benchmark](../../../contrib/sql-ext/bench.py), documents
  the supported profile and adds the JIT test run to the Linux CI workflow.

## Local verification

On macOS arm64, the interpreter passed 18 debug and release tests.
Both LLVM 20 and 22 passed 24 release tests. All seven SQL examples passed
Trino 484 syntax checks. In a clean directory with no executable search
path, both builds produced byte-identical JSON and Substrait artifacts.
The standalone Loom verifier authorized each exported plan with the
appropriate input grant. Neither dependency tree contains DuckDB.
The default executable linked only libSystem. The LLVM build added
libLLVM and libc++. Both rejected exhausted limits without emitting
partial results. Workspace Clippy, package formatting, CI YAML parsing
and core invariants passed. Workspace formatting reported pre-existing
differences in crates outside the SQL changes. Remote CI was not run.

## One million synthetic rows

The release benchmark used one LLVM 22 binary and checked all results
against Python. Process medians include startup, reading, planning,
verification, execution and output, with seven launches after a warmup.
Warm medians cover 11 subsequent in-process executions of a prepared
query and include the per-run byte binding check. Both native cases
recorded 11 cache hits after initial compilation.

| Pipeline | Result | Process interpreter / JIT | Warm interpreter / JIT |
| --- | ---: | ---: | ---: |
| Decode, filter, SUM | 81,750,000 | 63.411 / 23.432 ms | 45.196 / 2.085 ms |
| Decode, filter, project, SUM | 249,625,000 | 97.574 / 26.056 ms | 79.072 / 4.306 ms |

Grouped aggregates, joins, sorting, LIMIT, AVG, wider arithmetic and
text use the interpreter. Recursion remains bounded. General SQL,
arbitrary external plan execution and cross-process caching are outside
this profile. Byte accounting estimates materialization costs.
