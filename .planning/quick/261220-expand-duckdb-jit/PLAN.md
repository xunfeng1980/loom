# Expand DuckDB JIT coverage and audit unification

## Starting point

The L2S1 JIT now owns scalar UDF, relational provider and explicit Indexed/Lance
execution. `loom_scan_jit` has passed real Lance projection/filter parity with
`backend=L2S1_JIT`; unsupported shapes and execution failures do not use the
native reader. Shared C++ ORC setup lives in `contrib/jit/loom_orc.hpp` and the
retired native Arrow semantic/production MLIR pipeline has been removed.

## Goals

1. Increase real DuckDB execution-provider JIT coverage for useful relational
   workloads, prioritizing grouped aggregation, ordering/limit and the existing
   typed expression subset over speculative full-SQL claims.
2. Keep DuckDB native fallback as a plan-time decision for unsupported plans.
   Explicit JIT and all execution errors remain fail-closed without retry.
3. Produce a reviewable HTML audit of remaining execution paths, duplicated
   infrastructure, support boundaries and migration priorities.

## Parallel workstreams

- Core relational JIT: add high-value relational capabilities with checked
  memory/step budgets and differential tests; preserve existing scalar and
  record kernels.
- DuckDB provider: improve Substrait conversion/preflight/backend reporting and
  integration coverage without creating another executor.
- Indexed/Lance: reduce unnecessary host-side limitations only where hidden
  fields remain validated and the common JIT can execute the selected columns.
- Audit: inspect all current paths and write one self-contained HTML report;
  no production-code changes.

## Contract

Substrait remains the normalized plan. No Rust interpreter and no second LLVM
pipeline. Do not silently move an unsupported operation into a host loop and
call it JIT. Buffered results publish only after success; windowed scans retain
their documented poison/error behavior. Preserve cache identity, host grants,
overflow behavior and fresh limits.

## Verification

Run focused core tests, DuckDB provider/SQL/UDF/DecodeScan/Indexed tests, a
representative TPC-H comparison with actual backend counts, Spark/pandas when
shared FFI changes, runtime validation, formatting and diff checks. The HTML
must distinguish implemented JIT execution from plan-time native fallback and
from deleted or experimental paths.
