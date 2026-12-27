# Audit ordinary DuckDB queries with Loom

The DuckDB 1.5.3 extension can observe an ordinary SELECT without wrapping
it in another SQL function. **Audit records a decision and lets DuckDB run
the original query, including when the decision is `denied`.** It starts
off on each connection.

To enforce current table grants for untrusted plans, use the
[plan-only host](host/README.md). To compile a SELECT or run a verified
Plan inside a trusted SQL session, see [the SQL interfaces](../../docs/duckdb-sql.md).

## Run a precompiled L2S1 file

With the LLVM build (`-DLOOM_UDF_JIT=ON`), use the same canonical plan
and anonymous input as the standalone runtime. From the repository root,
after loading the extension, this returns `(3, 25.0, 31)`.

```sql
SELECT * FROM loom_run('conformance/v1/plans/packets.substrait',
                       'assets/program-distribution/kaitai/packets.bin',
                       max_input_bytes := 1024);
```

A [packaged dataset](../../docs/program-distribution.md#one-file-for-the-recipient)
supplies the original bytes and its plan. Give it one local path. A prepared
query checks access again at execution and rejects a changed binding.

```sql
SELECT record_index, voltage_volt FROM loom_run('assets/neware/first.loom.tar');
```

The host checks local paths through DuckDB's filesystem. Plan
validation and JIT preflight precede input I/O. Each execution reads fresh
bytes and applies `max_steps`, `max_input_bytes`, `max_output_cells`,
`max_output_bytes` and `max_scratch_bytes`. Defaults match Loom's runtime.
By default the input is buffered and subject to the plan ceiling and 64 MiB
maximum. For [streaming global record aggregates](../../docs/duckdb-sql.md#stream-a-record-aggregate),
pass `stream := true` with a file path and set the total input budget explicitly
for files above 64 MiB.
The JIT returns one Arrow C Data batch, copied into DuckDB vectors only
after successful execution. There is no SQL retry. For a plan with embedded
virtual rows, omit the second path, e.g. `loom_run('conformance/v1/plans/nullable.substrait')`.
Named tables and LocalFiles grants are outside this interface.

Run `python3 contrib/duckdb-ext/tests/run.py` with DuckDB 1.5.3. Set
`LOOM_JIT_EXTENSION` and `LOOM_CLI` to override the default binaries
`target/udf-jit/loom.duckdb_extension` and `target/release/loom`.

## Try an order query

[Build the extension](../../docs/duckdb.md#build-and-test) and run this
from the repository root in the DuckDB CLI with `-unsigned -no-init`.

```sql
LOAD './contrib/duckdb-ext/build/loom.duckdb_extension';
.read assets/plans/orders.sql

CALL loom_audit('audit', tables := ['orders']);
SELECT * FROM orders WHERE amount > 10;

SELECT c.region, COUNT(*) AS paid_orders
FROM orders o JOIN customers c ON c.id = o.customer
WHERE o.paid GROUP BY c.region ORDER BY paid_orders DESC, c.region LIMIT 3;

CALL loom_audit('audit', tables := ['orders', 'customers']);
SELECT c.region, COUNT(*) AS paid_orders
FROM orders o JOIN customers c ON c.id = o.customer
WHERE o.paid GROUP BY c.region ORDER BY paid_orders DESC, c.region LIMIT 3;

SELECT id, status, tables, plan_bytes, reason FROM loom_audit_log() ORDER BY id;
CALL loom_audit('off');
```

Both joins return east 3, north 3 and west 2. The two decisions differ because
the second grant list includes customers.

| id | status | tables | plan_bytes | reason |
| ---: | --- | --- | ---: | --- |
| 1 | verified | temp.main.orders | 249 | |
| 2 | denied | temp.main.customers,temp.main.orders | 474 | named table not granted |
| 3 | verified | temp.main.customers,temp.main.orders | 474 | |

Each call replaces the list for that connection. Short names resolve to
catalog, schema and table when the control statement binds. Omitting
`tables` grants no base tables. The log holds the latest 128 planning
events in memory until displaced or disconnected. Turning audit off retains
the log. `CALL loom_audit_log()` also returns the timing column `audit_us`.
Only metadata survives the callback. SQL text, literals and plan bytes are
discarded.

## Where the check runs

```text
SQL → DuckDB binder → bound tree → DuckDB optimizer → native execution
                          │
                     post-bind observer
                          ├─ collect resolved table reads
                          └─ map complete tree → Substrait 0.110.0
                                                  │
                                      validate → capabilities → grants
                                                  │
                                           session audit log
```

- [Session controls](audit/session.cpp) register a
  [DuckDB post-bind callback](https://github.com/duckdb/duckdb/blob/v1.5.3/src/planner/planner.cpp#L33-L57).
  [The visitor](audit/bound.cpp) inspects bound column positions, types,
  functions and operators. It never reparses the SQL string. A separate
  pass records base tables even if another part of the tree cannot be mapped.
- [The Rust adapter](rust/src/audit.rs) receives typed metadata over a private
  in-memory JSON bridge, produces a Protobuf Plan, checks its output schema
  and calls the existing Loom verifier. No generated SQL is submitted to
  DuckDB for audit. The observer never replaces the bound tree.
- [The explicit SQL entry points](loom_sql.cpp) run a
  [preflight](sql_preflight.hpp) before binding the input with DuckDB.
  They share the observer's bound visitor and Rust adapter. Export writes
  verified bytes. Inline execution submits the query generated from those
  bytes. Neither path falls back to running unverified SQL.

| Decision | Meaning |
| --- | --- |
| `verified` | The complete mapping passed structural checks, capability checks and table authorization. |
| `denied` | A table grant is missing. A zero byte count means the visitor found the missing grant even though the tree could not be fully mapped. |
| `unsupported` | A required mapping or capability is missing, or a traversal limit was reached. |
| `rejected` | Loom rejected a generated Substrait Plan. |
| `error` | The observer encountered an internal error. |

## What maps to a complete Plan

The visitor covers base scans, projections, filters, grouped aggregates,
full-row `DISTINCT`, nonrecursive materialized CTEs, ordering and constant
limits. Expressions include typed NULLs, casts, boolean logic, arithmetic,
comparisons, `BETWEEN`, `CASE`, `IN`, `LIKE` and selected string functions.

- **Dates.** Finite date literals use signed days from 1970-01-01. The
  verifier accepts literal years 1000 through 9999. Date comparisons,
  year extraction and date minima and maxima retain the bound types.
- **Decimals.** The adapter preserves precision, scale and all digits up to
  38. It checks intermediate widths for addition, subtraction and
  multiplication and restores the DuckDB result width with a checked cast.
  It also maps `SUM`, `MIN` and `MAX`. For precision 5–18 and scale up to
  17, [decimal AVG](rust/src/audit/expr/average.rs) divides the unscaled
  sum by the non-null count times the scale factor when C++ `long double`
  and `double` have the same mantissa precision. Other hosts emit the
  native `avg:dec` overload to preserve the platform's final rounding.
- **Integer sums.** DuckDB returns a nullable `HUGEINT` for `SUM(INTEGER)`
  and `SUM(BIGINT)`. The plan declares a signed 128-bit result using
  [Loom's numeric extension](numeric.yaml). Standalone `HUGEINT` literals,
  base columns and casts to `HUGEINT` remain outside the audit profile.
- **Joins.** The adapter maps inner, cross, outer, semi, anti, mark and
  single joins. Mark joins retain three-valued membership tests. Correlated
  `EXISTS` and scalar subqueries use explicit outer references.
  [The scalar guard](audit/scalar_subquery.hpp) recognizes DuckDB's
  first-row and count check. Permissive multi-row scalar subqueries,
  correlated `ANY` and arbitrary lateral joins remain unsupported.

The visitor limits relation depth to 20, expression depth to 12 and each
bridge payload and Plan to 1 MiB. Unsupported branches cannot receive
`verified`.

## Limits and reproducibility

Audit is for read-only query planning. The log is best effort and records
binds, so a cached prepared execution may have no new tree or appear as
`unsupported`. Catalog grants are name-based and do not track object
versions. A user with SQL access can change this session's audit settings.
Binding can already access files, for example while
[detecting CSV types](https://github.com/duckdb/duckdb/blob/v1.5.3/src/execution/operator/csv_scanner/table_function/csv_multi_file_info.cpp#L147-L195).
Keep filesystem restrictions, extension loading and resource limits under
host control. The [plan host](host/README.md) accepts binary plans through
a separate interface. It rechecks grants on every request, including
repeated use of the same bytes, and discards pending results on revocation.

```sh
bash scripts/check-core-invariants.sh
bash contrib/duckdb-ext/tests/check-abi.sh
uv run contrib/duckdb-ext/tests/sql.py
uv run contrib/duckdb-ext/tests/connections.py
uv run contrib/duckdb-ext/host/test_host.py
python3 contrib/duckdb-ext/tests/audit.py
# Optional with the DuckDB tpch extension available
python3 contrib/duckdb-ext/tests/audit.py --tpch
uv run contrib/duckdb-ext/tests/sql.py --tpch
```

The [SQL comparison](../../docs/duckdb-sql.md#reproduce-the-comparison)
checks native results against inline and exported plans in separate
sessions. The audit test uses [DuckDB's TPC-H extension](https://duckdb.org/docs/stable/core_extensions/tpch.html)
at SF 0.01. It requires all 22 decisions to be `verified`, checks the
base tables and every result row with audit off and on, then times
eight warm pairs in alternating order on one thread. Set `DUCKDB_CLI` and
`DUCKDB_EXTENSION_DIRECTORY` to override the executable and extension cache.

### Local results on macOS arm64

Both builds verified **22/22** queries, up from 18/22. Every native result
and expected base-table inventory matched. Q14 and Q20 use standard
Substrait decimal multiplication with the precision capped at 38.
Q11 uses the Loom product to keep all 12 fractional digits. Q12 uses
the Loom integer sums for both conditional counts.

| Extension build | Audit off | Audit on | Median paired increase |
| --- | ---: | ---: | ---: |
| Default | 35.0 ms | 51.5 ms | 17.5 ms |
| LLVM enabled | 31.5 ms | 48.5 ms | 17.0 ms |

Times are CLI estimates for the full 22-query suite. DuckDB executes the
original SQL in both modes. The timings include planning and audit work.
The CLI rounds each query time. The paired increase is the median of
the eight differences. These measurements exclude plan replay.
