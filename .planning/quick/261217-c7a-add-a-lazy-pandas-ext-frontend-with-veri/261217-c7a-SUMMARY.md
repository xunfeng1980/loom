---
status: complete
---

# A pandas-style producer for verified query plans

The [frontend and example](../../../contrib/pandas-ext/README.md) are independent
of the DuckDB SQL producer. Both use binary Substrait 0.110.0 and the existing
Loom validator. All product changes live under contrib/pandas-ext.

| Commit | Result |
| --- | --- |
| 534f1c6 | Specify pandas compatibility, catalog-independent grants, rejection and live execution tests |
| d8d211c | Construct typed plans lazily, call the offline CLI and bind fresh grants on execution |
| 908944e | Replay SQL and pandas plans against registered frames and measure end-to-end latency |

## Local verification

- Built the Python wheel. All eight tests passed on the installed wheel with
  the default extension and on the editable package with both default and LLVM
  builds. Ruff, Black and git diff checks passed. Core and DuckDB sources
  remained unchanged from c4fdf62.
- The 527-byte pandas plan and 437-byte SQL plan each produced east 3,
  north 3 and west 2 on both registered pandas frames and native DuckDB tables.
  CLI verification accepted the two grants and denied the missing customers
  grant for both plans. The execution path also denied partial grants before
  binding nonexistent sources. A separate revenue test matched 45, 27 and 0.
- Repeated the 11-row fixture up to 100,000 and 1,000,000 rows. On this
  macOS arm64 host the million-row median was 78.783 ms in pandas, 13.203 ms
  in DuckDB SQL and 14.966 ms including pandas-ext construction, plan I/O,
  Loom checks and DuckDB execution. Each timed path returned a pandas frame.
  See the example for all sizes and the limited cardinality of this workload.
- The frontend supports a deliberately small lazy API. Raw Python and
  already-executed pandas operations are outside plan verification.
  No push or remote CI run.
