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

For trusted recursive SQL that describes an integer decoder, use the
[FooZip SQL example](duckdb-foozip.md#write-the-decoder-as-a-recursive-duckdb-query).
The separate `loom_decode_sql` entry point can run native DuckDB SQL when
the decoder cannot be lowered. The interfaces below keep their existing
verification requirements.

## How the same query reaches DuckDB

```text
SELECT string → DuckDB parser → Loom preflight → DuckDB binder
                                                     │
ordinary SELECT → DuckDB binder → audit hook ────────┤
                                                     ↓
                              bound operators, expressions and tables
                                                     ↓
                                   Substrait 0.110.0 → Loom checks
```

[Preflight](../contrib/duckdb-ext/sql_preflight.hpp) checks the explicit
string before binding. It walks nested SELECTs, CTE definitions and query
modifiers. It rejects file readers, table functions, views, generated
columns and calls outside a small list of built-ins. Inline queries require
the exact table spelling in `tables` before catalog lookup.

The [bound plan producer](../contrib/duckdb-ext/audit/bound.cpp) collects
every actual scan, checks its identity against the resolved tables and
passes typed operators to the [Rust adapter](../contrib/duckdb-ext/rust/src/audit.rs).
The adapter builds a binary Plan and checks output types, structure,
execution capabilities and grants. An unsupported explicit query fails
without executing its input SQL. No community Substrait extension is required.

| Interface | What happens after verification |
| --- | --- |
| `CALL loom_compile(sql, path)` | Creates a new local file at execution time and returns its path and byte count. Existing paths, disabled external access and remote URLs fail. The file retains the input table spelling. |
| `loom_query(sql, tables := [...])` | Pins each base table to its catalog, schema and name so outer CTEs cannot shadow it. DuckDB binds the SELECT generated from the Plan in the current transaction. |
| `loom_plan(path, tables := [...])` | Reads a saved Plan and checks it against the supplied grants. The destination SQL scope resolves portable names. |
| `loom_plan_bytes(blob, tables := [...])` | Checks a Plan in memory. This entry point takes no file input and works with external access disabled. |
| [Ordinary SQL audit](../contrib/duckdb-ext/README.md) | Logs the decision. DuckDB executes its original statement even on denial. |

With the JIT extension, `loom_query`, `loom_plan` and `loom_plan_bytes` may
delegate an unsupported plan to DuckDB during planning. Supplying any of
`jit_max_steps`, `jit_max_input_bytes`, `jit_max_output_cells`,
`jit_max_output_bytes` or `jit_max_scratch_bytes` requires JIT, even for zero
or a value equal to the default. DuckDB cannot enforce these Loom budgets.
Load, authorization and execution failures never cause delegation.

Export requires a trusted caller with catalog and filesystem access.
A file carries no grants or result rows. It may contain schema names and
sensitive literals. Keep the outer SQL, grants, destination path and
catalog under host control. Anyone able to submit arbitrary SQL can
query tables directly or choose their own grants.

For an agent that must obey revocation, expose only the
[plan host](../contrib/duckdb-ext/host/README.md). It uses a private
read-only connection, supplies the current grants on every request and
withholds results if the policy changes during execution.

### Supported SQL subset

- One read-only SELECT, including temporary base tables, joins, nonrecursive
  CTEs, supported subqueries, DISTINCT, aggregates, ordering and limits.
  Use one spelling per exported table, such as `orders`, `main.orders` or
  `temp.main.orders`. Only the first two travel across catalog names.
- The [bound mappings](../contrib/duckdb-ext/README.md#what-maps-to-a-complete-plan)
  cover DATE and DECIMAL, selected casts and functions, and integer sums
  with DuckDB's 128-bit result. Some plans need the
  [Loom numeric extension](substrait.md#numeric-extension).
- Limits include 16 KiB per SQL string, 1,024 columns per input table,
  64 distinct bound tables and 1 MiB per Plan. Recursive CTEs, window
  expressions, set operations, statement batches, parameters inside the
  string, DDL and writes are outside this SQL frontend.

### Reproduce the comparison

```sh
uv run contrib/duckdb-ext/tests/sql.py
# Requires the matching DuckDB tpch extension
uv run contrib/duckdb-ext/tests/sql.py --tpch
uv run contrib/duckdb-ext/tests/sql.py --tpch --scale 0.1
```

Use `--extension PATH` for a separate build. Set `DUCKDB_CLI` and
`DUCKDB_EXTENSION_DIRECTORY` to override the executable and extension cache.

At SF 0.01 and 0.1 on macOS arm64, **22/22** queries matched native
DuckDB 1.5.3 for column names, types and ordered rows through both
`loom_query` and `loom_compile` followed by `loom_plan` in a fresh database.
The test decodes each export independently and runs `loom verify-plan`
with full grants and one grant removed. This measures correctness.
The [audit timings](../contrib/duckdb-ext/README.md#local-results-on-macos-arm64)
exclude replay.

## Stream a record aggregate

The LLVM build supports opt-in streaming for `loom_run` with a local file
and a global record aggregate. This example returns `(3, 67.0, 150)` even
when the three-byte reads split records across chunks.

```sql
SELECT * FROM loom_run('conformance/v1/plans/variable.substrait',
                       'assets/program-distribution/kaitai/variable.bin',
                       stream := true, chunk_bytes := 3,
                       max_record_bytes := 35, max_input_bytes := 1024);
```

The default chunk is 64 KiB (maximum 16 MiB). The per-record limit defaults
to 1 MiB (maximum 64 MiB). Both must be positive and require streaming.
`max_input_bytes` defaults to 64 MiB and can be raised for streams. Steps,
input and output budgets apply to the entire execution. Adjust `max_steps`
for larger files. The default buffered path retains its 64 MiB ceiling.

Binding checks stream support without opening the data file. Each execution
rechecks the plan and file permissions, opens a fresh session and reads
bounded chunks. DuckDB receives a single Arrow C Data batch at EOF. A
truncated tail or budget failure publishes no rows. Row windows, full-row
projections and plans requiring the total file length fail preflight.

## Inspect an MP4 through trusted SQL fallback

The [MP4 query](../scripts/duckdb-mp4.sql) walks nested boxes, maps sample
numbers to chunks, applies the edit and composition offsets, then extracts
one compressed packet per row. It reads the original file without a plan.
It uses DuckDB's native execution with the active connection's permissions,
including on the LLVM build. Loom emits no verified decoder for this query.

Use the [MDN flower clip](https://developer.mozilla.org/shared-assets/videos/flower.mp4)
as `flower.mp4` in the repository root. Run with DuckDB 1.5.3 in unsigned mode.

```sql
LOAD 'contrib/duckdb-ext/build/loom.duckdb_extension';
SET VARIABLE mp4 = 'flower.mp4';
SET VARIABLE decoder = (SELECT content FROM read_text('scripts/duckdb-mp4.sql'));
SELECT route, reason FROM loom_decode_info(getvariable('decoder'));
CREATE TEMP TABLE packets AS SELECT * FROM loom_decode_sql(getvariable('decoder'));

SELECT codec, track_seconds, count(*) AS packets, sum(octet_length(payload)) AS bytes
FROM packets GROUP BY ALL ORDER BY codec;

SELECT packet_no, pts_s FROM packets WHERE codec='avc1' AND is_sync ORDER BY pts_s;
```

Expect 150 H.264 packets, 237 AAC packets and video sync points at 0 and
3.003 seconds. To check every packet against FFprobe and compare the video
frame hashes after FFmpeg decoding, run `uv run scripts/duckdb-mp4.py flower.mp4`
with both tools on PATH. The test checks the fixture hash before parsing.

This experiment reads the entire file into memory. It assumes a single
non-fragmented MP4 with one media data box, 32-bit box sizes and chunk
offsets, version-zero timing tables, one normal-speed edit per track and
the sample descriptions used by this clip. Use only trusted input.
