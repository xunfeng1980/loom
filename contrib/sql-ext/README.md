# loom-sql

Write one read-only SQL statement, turn it into a Substrait 0.110.0 plan,
then validate, authorize and execute it locally. The default Rust binary
needs no database or LLVM. An optional LLVM ORC backend compiles integer
pipelines. Both paths execute the same verified plan.

Use [`loom compile` and `loom run`](../../docs/program-distribution.md) to ship a reusable query to an ARM64 Linux device without a SQL parser.

## Run from the repository root

```sh
cargo build --release --locked -p loom-sql
target/release/loom-sql contrib/sql-ext/examples/report.sql --explain
```

[report.sql](examples/report.sql) joins customers to orders and keeps
customers without a matching order. It groups by region, sorts by revenue
and displays the top three regions. In the north, `COUNT(*)` includes the
unmatched row, `COUNT(o.price)` returns zero and `SUM` returns NULL.

```text
HashJoin[Left](Values, Values) -> Filter -> GroupBy -> Sort -> Limit
```

| region | lines | priced | revenue | low | high | mean_price |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| east | 3 | 2 | 56 | 5 | 12 | 8.5 |
| west | 1 | 1 | 15 | 15 | 15 | 15.0 |
| north | 1 | 0 | NULL | NULL | NULL | NULL |

Stdout contains one JSON object with `columns` and `rows`. Explanations
and timings go to stderr. Pass `-` for SQL or `--input -` for binary stdin.

| Example | Computation | Result |
| --- | --- | --- |
| [clip](examples/clip.sql) | Two projections and searched CASE | scores 0, 16, 100, NULL |
| [orders](examples/orders.sql) | Multiply, filter and sum line totals | 56 |
| [sequence](examples/sequence.sql) | Bounded sequence and SUM | 10 |
| [accumulator](examples/accumulator.sql) | Descending cursor with running total | 0, 15 |
| [foozip](examples/foozip.sql) | DecodeScan, filter and SUM | 214 |
| [fused](examples/fused.sql) | DecodeScan, filter, project and SUM | 656 |

To query binary records, use [`loom compile QUERY.sql --schema FORMAT.ksy`](../../docs/kaitai.md). The schema defines the input table and columns. The runtime takes the verified plan and either a buffer or a [stream](../../docs/program-distribution.md#stream-files-and-pipes).

## Decode bytes and export a plan

```sh
work=$(mktemp -d)
target/release/loom-sql contrib/sql-ext/examples/fused.sql \
    --input assets/foozip/sample.bin --explain --emit "$work/total.substrait"
cargo build --release --locked -p loom-cli
target/release/loom verify-plan "$work/total.substrait" \
    --stage authorize --input assets/foozip/sample.bin
```

The host grants one row `source_bytes(content VARBINARY)`. The decoder
reads a four-byte little-endian INTEGER, then one signed delta per row.
The sample yields 100, 103, 105 and 109. The final CTE keeps 105 and 109,
computes `val * 3 + 7` for each, and sums the two scores. The plan carries
the input length and BLAKE3 digest. The file path stays with the host.
`--emit` refuses to overwrite files. `--verify-only` skips execution and
still requires the granted bytes for a decoder.

## Optional LLVM execution

Use a C++17 compiler and a shared LLVM installation. Set `LLVM_CONFIG`
to the path of `llvm-config` when needed. Local builds were tested with
LLVM 20 and 22 on macOS arm64.

```sh
cargo build --release --locked -p loom-sql --features jit
target/release/loom-sql contrib/sql-ext/examples/fused.sql \
    --input assets/foozip/sample.bin --backend jit --repeat 12 --explain
```

- `--backend interp` always uses the interpreter.
- `--backend jit` (or `--jit`) requires native execution. The [emitter](src/jit)
  fuses an INTEGER/BOOLEAN VALUES scan, a fixed-width integer decoder,
  a supported [record layout](../../docs/kaitai.md#runtime-and-limits)
  or a signed delta decoder with filters, projections, CASE and optional
  global SUM, COUNT, MIN, MAX and AVG. AVG accepts i32 converted to DOUBLE.
  A fused aggregate keeps state in the loop and writes only the final
  measures. An unsupported plan fails in this mode.
- `--backend auto` is the CLI default. It uses native execution when built
  and supported. The interpreter handles joins, grouping, sorting, LIMIT,
  wider arithmetic, text and other AVG inputs. A failed check, compilation
  error, overflow or exhausted budget terminates execution.
- The thread-local LRU holds up to 16 compiled modules keyed by exact
  generated LLVM IR. Different inputs can share code. Each run verifies
  the decoder and its byte binding, including on a cache hit. The cache
  ends with the thread. Running the CLI again starts a fresh process.

The Rust API exposes `compile(sql, input)?.run(backend, &limits)` for typed
rows, actual backend and cache status. `execute_with(&limits)` uses the
interpreter. `execute()` retains the original integer-only interface.

For a distributed program, [loom run](../../docs/program-distribution.md#choose-an-executor-on-the-development-machine)
defaults to the interpreter. The developer CLI also supports an explicit
LLVM JIT, a bounded DuckDB CLI adapter and an optional
[in-process DuckDB vector path](../../docs/program-distribution.md#run-fixed-records-on-native-backends)
for fixed integer records and global aggregates. Each invocation checks the
input grant and limits again, including when the plan is reused.

## SQL profile and bounds

- The [frontend](src/frontend.rs) accepts one SELECT, unquoted names,
  literal VALUES and up to 12 named CTEs. Each CTE has one consumer.
  Sources may have aliases. Qualify ambiguous inputs and give output
  columns unique names. A projection may contain up to 16 columns.
- [Expressions](src/expr.rs) include INTEGER, BIGINT, finite DOUBLE,
  BOOLEAN, strings and NULL, widening numeric casts, checked `+`, `-` and
  `*`, comparisons, AND/OR/NOT, IS [NOT] NULL, searched CASE, least and
  greatest. Fractional literals use DOUBLE. Predicates use SQL three-valued
  logic. WHERE keeps only TRUE.
- INNER and LEFT hash joins accept equality of same-type columns on
  opposite sides, including multiple keys combined with AND. The right
  side builds the hash table. NULL keys never match. Duplicates retain
  their full multiplicity.
- GROUP BY accepts scalar keys. Select a key or a top-level measure
  (`count(*)`, `count(expr)`, numeric `sum`, `min`, `max`, `avg`).
  Integer SUM widens to BIGINT. AVG converts its input to DOUBLE.
  ORDER BY accepts output columns or positions, ASC/DESC, NULLS FIRST/LAST
  with NULLS LAST by default. A literal LIMIT following ORDER BY bounds
  the retained rows using a heap. LIMIT alone caps output and still
  checks the upstream stream.
- A [recursive sequence](https://trino.io/docs/current/sql/select.html#with-recursive-clause)
  has one INTEGER seed row. Its first column advances by a constant
  nonzero stride toward a literal bound (`<`, `<=`, `>`, `>=`). Other
  INTEGER columns update simultaneously from the previous row. The
  compiler expands up to 1,024 rows into a Substrait VirtualTable.
- The [byte matcher](src/decode.rs) recognizes the [Trino binary](https://trino.io/docs/current/functions/binary.html)
  and [arithmetic shift](https://trino.io/docs/current/functions/bitwise.html)
  expressions in the examples. A private cursor starts at 5, advances by
  one and stops at the input length. Each step may add or subtract.
  Select the decoded value explicitly. The decoder accepts up to 4,194,304 rows.
- SQL is capped at 16 KiB and 1,024 tokens. Unsupported clauses, arbitrary
  recursion, external tables and writes are rejected. The runtime accepts
  only plans built through this frontend. The shared validator's internal
  SQL rendering is never executed.

Host budgets apply per execution across all branches. Failures return no
partial rows. A step counts one source row or one emitted join row. The byte
budget accounts for materialized rows, strings, operator state and native
scratch buffers. It estimates storage and does not cap total process memory,
LLVM compilation or elapsed time.

| CLI flag | Default | Resource |
| --- | ---: | --- |
| `--max-steps` | 8,388,608 | Source rows and join output, including unmatched LEFT rows |
| `--max-groups` | 65,536 | Distinct groups across grouped aggregates |
| `--max-build-rows` | 65,536 | Rows read to build join tables |
| `--max-sort-rows` | 262,144 | Retained sorting rows |
| `--max-cells` | 1,048,576 | Final result cells |
| `--max-bytes` | 134,217,728 | Estimated materialization bytes |

## Reproduce checks and timings

```sh
cargo test --release --locked -p loom-sql
cargo test --release --locked -p loom-sql --features jit
cargo build --release --locked -p loom-sql --features jit
python3 contrib/sql-ext/bench.py target/release/loom-sql
```

The optional [benchmark](bench.py) generates one million rows and checks
both queries against independent Python sums. The process median covers
seven fresh CLI launches after one warmup, including startup, file reads,
planning, verification, execution and output. `--repeat 12` separately
reports planning, first execution (including native compilation) and the
median of 11 subsequent executions within the same process. Timings vary
by machine. The seven examples also passed a separate syntax check using
the Trino 484 parser.
