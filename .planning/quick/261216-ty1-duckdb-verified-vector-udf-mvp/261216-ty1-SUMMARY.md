---
status: complete
---

# Verified DuckDB scalar functions

Commit `7d5c2f0` implements `loom_apply(path, x)` and the bounded
`loom.udf.i64.v1` profile. It verifies a constant local L2IR artifact on
cache miss and runs checked BIGINT vector operations over the input column.
This first version supports one input and up to 16 operations. It leaves
the standalone interpreter, JIT and formal models unchanged.

Commit `ebad88a` adds the smoke checks, native controls, Python runner and
[reproduction guide](../../../docs/duckdb-udf.md).

- The interpreter smoke suite passed 211 Rust tests with two existing
  ignored tests. Parquet, C ABI invariants, scoped Clippy and Ruff passed.
- Four expressions matched SQL on 400,002 filtered rows. The MiniLM
  SafeTensors scan and scalar clamp matched on all 30,522 rows.
- On DuckDB v1.5.3 with 10 million rows and 18 measured runs, single-thread
  medians for Loom vs C++ were 20.25 vs 14.84 ms for double and 28.07 vs
  24.53 ms for clip. Four-thread medians were 7.52 vs 5.73 ms and 10.05
  vs 7.33 ms. The comparison includes scan and aggregation.
