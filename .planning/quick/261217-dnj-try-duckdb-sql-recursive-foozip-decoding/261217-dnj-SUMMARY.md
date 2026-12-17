---
status: complete
---

# Recursive SQL as a DuckDB decoder

- 87676ef generates a verified Substrait DecodeScan from bounded row operations and the input digest.
- 073c6b9 adds the trusted loom_decode_sql and loom_decode_info functions. A matching one-byte recurrence uses the LLVM scan in JIT builds. DuckDB executes the outer SELECT and handles unmatched queries. Permission and data errors propagate. The strict SQL and plan-only interfaces retain their verification requirements.
- 2e4599a adds default and JIT tests to CI and documents the [SQL example and comparison](../../../docs/duckdb-foozip.md#write-the-decoder-as-a-recursive-duckdb-query).

On macOS arm64 with DuckDB 1.5.3, addition, subtraction and XOR matched independently generated plans. Changing the cursor step to two preserved native recursion. CLI verification and DuckDB replay of the exported decoder passed. Both builds matched all 22 TPC-H queries at SF 0.01 and the plan suite passed 38 comparisons and 77 expected errors. All 33 Rust tests for the two changed packages passed.

Single-thread medians over five runs at 10,001 rows were 301.621 ms for the recursive CTE, 3.856 ms for automatic lowering and 3.285 ms for the handwritten plan. At four rows native recursion won. There is no size-based cost model. Native fallback assumes trusted SQL and uses the connection's existing privileges. Remote CI was not run.
