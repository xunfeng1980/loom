# loom-sql

Write a small computation as one SQL statement. The standalone Rust binary
parses the statement, builds a binary Substrait 0.110.0 Plan, runs Loom's
validation and authorization checks, and interprets that Plan locally.
It needs no database, DuckDB extension, JVM, Python runtime or LLVM.

## Run from the repository root

```sh
cargo build --release --locked -p loom-sql
target/release/loom-sql contrib/sql-ext/examples/orders.sql --explain
```

[orders.sql](examples/orders.sql) prices each line, filters the amounts
and returns 56. A NULL amount fails the WHERE predicate.

```sql
WITH orders(price, quantity) AS (
    VALUES (12, 3), (8, 1), (5, 4), (15, NULL)
), lines AS (
    SELECT price * quantity AS amount FROM orders
)
SELECT sum(amount) AS revenue FROM lines WHERE amount >= 20;
```

Standard output contains a JSON object with column names and rows.
The optional explanation goes to standard error.

```text
verified Substrait 0.110.0 (427 bytes), Values -> Project -> Filter -> SUM
{"columns":["revenue"],"rows":[[56]]}
```

| Example | What executes | Result |
| --- | --- | --- |
| [clip.sql](examples/clip.sql) | Two projections and a searched CASE | 0, 16, 100, NULL |
| [sequence.sql](examples/sequence.sql) | Bounded recursive sequence and SUM | 10 |
| [foozip.sql](examples/foozip.sql) | DecodeScan, filter and SUM | 214 |

## Decode bytes and export the complete plan

```sh
work=$(mktemp -d)
target/release/loom-sql contrib/sql-ext/examples/foozip.sql \
    --input assets/foozip/sample.bin --explain --emit "$work/total.substrait"
```

The host binds the single row `source_bytes(content VARBINARY)`. The SQL
reads a four-byte little-endian integer, then adds one signed byte at a
time. The decoder produces 100, 103, 105 and 109. The outer query sums
the values above 103. Change the final SELECT to `SELECT val FROM decoded`
to inspect the stream. The input path stays out of the plan. The verified
physical read is bound to the input's length and BLAKE3 digest.

Use `-` to read SQL from standard input or `--input -` to read binary data
from standard input. Use `--verify-only` to skip execution. Verification
still needs the input to construct a bound decoder. Runtime errors such
as integer overflow are checked during execution. `--emit` creates a new
file and refuses to overwrite one.

The regular Loom CLI can check the exported artifact in a separate process.

```sh
cargo build --release --locked -p loom-cli
target/release/loom verify-plan "$work/total.substrait" \
    --stage authorize --input assets/foozip/sample.bin
```

## Supported SQL

- The [frontend](src/frontend.rs) uses sqlparser's ANSI dialect. It accepts
  one SELECT, unquoted identifiers, INTEGER literals and NULL, a VALUES
  source and a linear chain of CTEs. Each CTE consumes the preceding one.
- [Expressions](src/expr.rs) support checked 32-bit addition, subtraction
  and multiplication, integer comparisons in WHERE and CASE, two-argument
  least and greatest, and one final SUM with a nullable 64-bit result.
- A [recursive sequence](https://trino.io/docs/current/sql/select.html#with-recursive-clause)
  with a literal seed, positive increment and strict upper bound expands
  into at most 1,024 virtual rows at compile time.
- The [byte matcher](src/decode.rs) recognizes the specific one-based
  [Trino binary](https://trino.io/docs/current/functions/binary.html)
  and [arithmetic shift](https://trino.io/docs/current/functions/bitwise.html)
  expressions in the example. The cursor must start at 5, advance by one,
  read one byte per iteration and stop at the input length. The step can
  add or subtract. Select the decoded value explicitly. The cursor is private.
- SQL is limited to 16 KiB and 1,024 tokens, 12 CTEs and 16 columns. The
  decoder supports at most 4,194,304 rows. The output limit is 1,048,576
  cells. Use SUM for larger streams.
- The [interpreter](src/runtime.rs) executes only plans constructed by this
  frontend. The shared validator also builds a SQL rendering internally.
  This tool never executes that rendering. Unsupported syntax, unproven
  recursion, external tables and writes are rejected. There is no database
  fallback, JIT or arbitrary external plan execution in this prototype.

Run `cargo test --release --locked -p loom-sql` for the standalone checks.
The four SQL examples also passed a separate syntax check with Trino's
484 parser. The execution tests use the Loom interpreter.
