---
status: complete
---

# Verify all 22 DuckDB TPC-H queries

The four remaining mappings now pass the same validation, capability
and grant checks as other audited SELECTs. The post-bind observer still
leaves native execution alone. The restricted SQL string frontend has
the same scope as before.

| Commit | Change |
| --- | --- |
| 1547b93 | Add the [numeric profile](../../../contrib/duckdb-ext/numeric.yaml), validate declarations and overloads, and test independent binary plans. |
| 115486d | Preserve bound decimal scales and signed 128-bit sums, handle native AVG on wider hosts, and require 22 verified decisions in the [audit suite](../../../contrib/duckdb-ext/tests/audit.py). |

Q14 and Q20 use standard decimal multiplication with a capped precision.
Q11 needs 12 fractional digits, so it uses a checked product that preserves
the combined scale. Q12 declares one i128 type for both integer sums.

## Local verification

- On macOS arm64 with DuckDB 1.5.3, the baseline verified 18 of 22.
  After the change the default and LLVM builds both verified 22 of 22
  at SF 0.01. All native results and table inventories matched. The
  median paired increases were 17.5 ms and 17.0 ms for the full suite.
- A separate local test build captured the generated plans for replay
  through the normal extension. At SF 0.01 and 0.1, all 22 matched native
  names, types, ordered rows and counts. The production audit log retains
  no plans. The temporary capture code is excluded from the repository.
- Forcing the native decimal AVG branch on arm64 also matched all 22
  at SF 0.01. A host with wider long double has not been tested directly.
- Both builds passed 38 independent SQL comparisons and 77 expected
  failures. Cases include overflow, scale loss and invalid type references.
  The extension YAML passed the pinned Substrait 0.110.0 schema check.
- 80 core and 34 adapter unit tests passed. The SQL suite passed 13
  comparisons and 25 rejections, the connection isolation check passed,
  and all eight pandas tests passed. Targeted Clippy, rustfmt on changed
  files, Black, Ruff, core invariants and ABI checks passed.
