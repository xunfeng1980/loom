# Audit ordinary DuckDB queries with Loom

The DuckDB 1.5.3 extension can observe an ordinary SELECT without wrapping
it in another SQL function. **Audit records a decision and lets DuckDB run
the original query, including when the decision is `denied`.** It starts
off on each connection.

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
- [The SQL string frontend](rust/src/sql.rs) serves the explicit
  [loom_compile and loom_query interfaces](../../docs/duckdb-sql.md).
  These use a separate SQL subset. The adapter depends on `loom-ffi`, which
  has no dependency on the adapter or its SQL parser.

| Decision | Meaning |
| --- | --- |
| `verified` | The complete mapping passed structural checks, capability checks and table authorization. |
| `denied` | A table grant is missing. A zero byte count means the visitor found the missing grant even though the tree could not be fully mapped. |
| `unsupported` | A required mapping or capability is missing, or a traversal limit was reached. |
| `rejected` | Loom rejected a generated Substrait Plan. |
| `error` | The observer encountered an internal error. |

The initial mapping covers base scans, filters, projections, inner, left
and cross joins, grouped counts, selected numeric aggregates, ordering and
constant limits. Expressions include typed literals, references, casts,
arithmetic, boolean logic, null checks, comparisons and LIKE. The visitor
limits plan depth to 20, expression depth to 12 and each bridge payload and
Plan to 1 MiB. Unsupported branches cannot receive `verified`.

## Limits and reproducibility

Audit is for read-only query planning. The log is best effort and records
binds, so a cached prepared execution may have no new tree or appear as
`unsupported`. Catalog grants are name-based and do not track object
versions. A user with SQL access can change this session's audit settings.
Binding can already access files, for example while
[detecting CSV types](https://github.com/duckdb/duckdb/blob/v1.5.3/src/execution/operator/csv_scanner/table_function/csv_multi_file_info.cpp#L147-L195).
Keep filesystem restrictions, extension loading and resource limits under
host control. Enforcement would also require trusted grants and fresh
checks on every execution and rebind.

```sh
bash scripts/check-core-invariants.sh
bash contrib/duckdb-ext/tests/check-abi.sh
uv run contrib/duckdb-ext/tests/sql.py
uv run contrib/duckdb-ext/tests/connections.py
python3 contrib/duckdb-ext/tests/audit.py
# Optional with the DuckDB tpch extension available
python3 contrib/duckdb-ext/tests/audit.py --tpch
```

The optional test uses [DuckDB's TPC-H extension](https://duckdb.org/docs/stable/core_extensions/tpch.html)
at SF 0.01. It checks every result row with audit off and on, then times
eight warm pairs in alternating order on one thread. Set `DUCKDB_CLI` and
`DUCKDB_EXTENSION_DIRECTORY` to override the executable and extension cache.

One local macOS arm64 run recorded base tables for all 22 queries. All
results matched. Only Q13 passed complete verification. The first missing
mapping in the other 21 queries was DATE (7), DECIMAL (5), dependent joins
(5), other join types (3) or a materialized CTE (1). The median suite time
was 32 ms off and 33 ms on. The CLI rounds individual timings, and most
queries stopped mapping early. Use these numbers only for this audit profile.
