# Compile a SELECT or use it as a subquery

After [building Loom](duckdb.md#build-and-test), run this from the repository
root with DuckDB 1.5.3. The [fixture](../assets/plans/orders.sql) creates
temporary tables in the same connection.

```sh
work=$(mktemp -d)
duckdb -no-init -unsigned -bail <<SQL
LOAD '$PWD/contrib/duckdb-ext/build/loom.duckdb_extension';
.read assets/plans/orders.sql

CALL loom_compile('SELECT * FROM orders WHERE amount > 10',
                  '$work/orders.substrait');

SELECT * FROM loom_plan('$work/orders.substrait', tables := ['orders'])
ORDER BY amount;

SELECT * FROM loom_query('SELECT * FROM orders WHERE amount > 10',
                         tables := ['orders']) AS q
WHERE q.amount < 30 ORDER BY q.amount;
SQL
target/release/loom verify-plan "$work/orders.substrait" --table orders
```

Replaying the file returns amounts 15, 25 and 50. The outer filter on the
inline query keeps 15 and 25. To try a second table in the same session, use

```sql
SELECT * FROM loom_query(
    'SELECT c.region, COUNT(*) AS paid_orders
     FROM orders o JOIN customers c ON o.customer = c.id
     WHERE o.paid GROUP BY c.region ORDER BY paid_orders DESC, c.region LIMIT 3',
    tables := ['orders', 'customers']
);
```

This counts paid orders with matching customers. The result is east 3,
north 3 and west 2. Omitting either grant rejects the query.

## What runs today

The [Rust frontend](../crates/loom-ffi/src/plan/sql.rs) parses the string with
`sqlparser`'s DuckDB dialect, requests base-table schemas from the active
DuckDB catalog and emits a binary Substrait 0.110.0 Plan. Both paths run
[Loom's verifier](substrait.md#check-each-stage-separately). No community
Substrait extension is required. Unsupported input returns an error.

| Interface | Behavior |
| --- | --- |
| `CALL loom_compile(sql, path)` | Reads catalog metadata and checks execution support. Creates a new local file only at execution and returns its path and byte count. Existing paths, unavailable external access and remote URLs fail. |
| `loom_query(sql, tables := [...])` | Checks exact table grants before schema lookup, qualifies each resolved catalog object to avoid outer CTE shadowing, and checks the in-memory Plan against those objects. DuckDB binds the verified generated SELECT in the current transaction. |
| `loom_plan(path, tables := [...])` | Rechecks the saved Plan and the host's current grants. Export preserves portable names. The destination SQL scope resolves them, so use a trusted catalog and avoid conflicting CTE names. |

Export requires a trusted caller with catalog and filesystem access. A file
contains no grants or result rows. Treat it as potentially sensitive because it
contains schema names and query literals. Keep the outer statement, connection
settings, grants and destination path under host control. Anyone able to submit
arbitrary DuckDB SQL can also query tables directly. These functions check
their argument, with no global query interception.

### Supported SQL subset

- One `SELECT` from a DuckDB base table, including temporary tables, with up
  to eight inner joins on column equality. Use `[schema.]table` and aliases.
  All source fields must use BOOLEAN, INTEGER, BIGINT, DOUBLE or VARCHAR.
  Views, generated columns, column collations, file readers and table
  functions are excluded.
- Plain wildcards, columns, aliased expressions, integer, boolean and string
  literals, `+`, `-`, `*`, comparisons, boolean operators and null tests.
  Output names must be unique. Use explicit aliases for computed expressions.
- Group by columns. Use COUNT, numeric MIN/MAX, DOUBLE SUM/AVG or
  `SUM(integer_column)::BIGINT`. The explicit cast accounts for DuckDB's
  wider integer SUM. Use ORDER BY projected columns or aliases and
  `LIMIT n [OFFSET m]`. The frontend defaults to ASC NULLS LAST. Spell out
  ordering when using different session defaults.
- Limits include 16 KiB of SQL, 256 non-whitespace tokens, eight levels of
  parentheses, 32 operators, 1,024 input columns in total and a 1 MiB Plan.
  The SQL producer covers a subset of [executable plans](substrait.md).
  No CTEs, nested SELECTs, windows, DDL, writes or statement batches inside
  the string.

Run `uv run scripts/duckdb-sql.py` to compare native SQL with both paths and
check denied access, export side effects, independent Protobuf decoding and
CLI verification. The optional `--extension` selects a different build.

## Design proposal for whole-query checks

Move the join from the earlier example into the surrounding SQL. With only
`orders` granted to Loom, this returns the same three groups because DuckDB
handles the separate `customers` read. Moving the join inside `loom_query` with
that single grant produces a denial. A connection-wide policy should see both
reads in either spelling.

```sql
SELECT c.region, COUNT(*) AS paid_orders
FROM loom_query('SELECT customer FROM orders WHERE paid', tables := ['orders']) o
JOIN customers c ON o.customer = c.id
GROUP BY c.region ORDER BY paid_orders DESC, c.region LIMIT 3;
```

```text
ordinary SQL → host entry policy → DuckDB bind → bound logical plan
                                                        │
                                    complete in-memory Substrait mapping
                                                        │
                                    Loom verification + session policy
                                           │                    │
                                         reject               allow
                                                                │
                                      DuckDB optimizes and runs the same plan
```

1. **Constrain the connection before binding.** The host supplies grants,
   controls extensions, settings and file access, and restricts statement
   classes. DuckDB can [inspect CSV data during binding](https://github.com/duckdb/duckdb/blob/v1.5.3/src/execution/operator/csv_scanner/table_function/csv_multi_file_info.cpp#L147-L195).
   Even `EXPLAIN` of a missing CSV triggers a file lookup.
2. **Observe the complete bound tree.** DuckDB 1.5.3 calls
   [post_bind_function](https://github.com/duckdb/duckdb/blob/v1.5.3/src/planner/planner.cpp#L33-L57)
   after resolving names and types, before optimization. Translate every
   relevant scan, function overload, cast and expression, including joins
   introduced by the outer SQL. Preserve object identity and dependencies.
   Any unmapped operation must be visible to the policy.
3. **Separate checking from SQL emission.** Reuse the typed verifier and
   authorization logic. Check faithful mapping of native semantics, then let
   DuckDB optimize the same bound tree. Regenerating SQL and binding again
   would repeat work and could resolve different objects. Trust only approved
   later rewrites. Recheck policy on [prepared execution](https://github.com/duckdb/duckdb/blob/v1.5.3/src/include/duckdb/main/client_context_state.hpp#L70-L86)
   and invalidate decisions on rebind, catalog changes or grant revocation.
4. **Start in audit mode.** Measure translation coverage and latency with
   ordinary read-only queries. Test denied outer joins, shadowed tables,
   revoked prepared statements and blocked external reads. Enable enforcement
   only for fully mapped operations, rejecting all others. Host-controlled
   commands such as LOAD, ATTACH, SET and COPY need separate policies.
