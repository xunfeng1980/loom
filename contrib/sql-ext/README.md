# loom-sql

`loom-sql` provides the optional SQL and Kaitai Struct producers for Loom. They
emit canonical Substrait 0.110.0 plans with producer `substrait-l2core/1`.
Compilation does not execute SQL, open input files, select a backend or grant
host capabilities. `loom-runtime` loads the resulting plan, binds fresh
host-owned input and limits, and executes supported plans through the shared [LLVM JIT](../../crates/loom-jit).
The runtime does not depend on this producer or its SQL and YAML parsers.

The `loom-sql` standalone execution binary is retired. Use `loom compile` and
`loom run`; invoking the old binary prints the equivalent migration commands.

## Compile and run SQL

From the repository root:

```sh
cargo build --release --locked -p loom-cli --features jit
work=$(mktemp -d)
target/release/loom compile contrib/sql-ext/examples/foozip.sql \
    -o "$work/total.substrait"
target/release/loom inspect "$work/total.substrait"
target/release/loom run "$work/total.substrait" \
    --input assets/foozip/sample.bin
```

The result is `{"columns":["total"],"rows":[[214]]}`. The plan contains a
`DecodeInput` program, not a path, input digest, backend choice or resource-limit
override. Reuse it with another `--input`; each run binds and checks the new
buffer. Output paths must be new because `loom compile` refuses to overwrite an
existing file.

| Example | Computation | Result |
| --- | --- | --- |
| [clip](examples/clip.sql) | Two projections and searched CASE | scores 0, 16, 100, NULL |
| [orders](examples/orders.sql) | Multiply, filter and sum line totals | 56 |
| [sequence](examples/sequence.sql) | Bounded sequence and SUM | 10 |
| [accumulator](examples/accumulator.sql) | Descending cursor with running total | 0, 15 |
| [foozip](examples/foozip.sql) | DecodeInput, filter and SUM | 214 |
| [fused](examples/fused.sql) | DecodeInput, filter, project and SUM | 656 |

Execution support is deliberately narrower than SQL syntax accepted by the
producer. `Program::load` rejects relations outside L2S1, and JIT preflight
returns `backend_unavailable` for a valid plan it cannot execute. There is no
interpreter or automatic database fallback. See
[program distribution](../../docs/program-distribution.md) for inspection,
streaming and host limits.

## Compile one transition

`loom_sql::transition::compile(sql, inputs)` takes ordered input names, with
state first and then the event. The CLI accepts reusable function declarations
in a separate file.

```sh
target/release/loom compile scripts/tcp/transition.sql \
    --functions scripts/tcp/rules.sql \
    --transition phase,cn,sn,src,dst,hdr,flags,seq_no,ack_no,n \
    -o "$work/tcp.substrait"
```

Each `SELECT ... FROM step` reads the previous projection only. The first reads
one row of host-bound BIGINTs. Name computed columns with `AS`. The final
projection returns next state, action ID and optional action arguments. The
host chooses the state width, authorizes actions and bounds the session.

The producer checks all `CREATE FUNCTION ... USING LOOM` bodies, including
unused ones. Functions take 1–16 named BIGINT parameters, all referenced.
Use calls as whole projection items with plain field or integer literal
arguments. Put computed arguments in the preceding projection. This keeps
substitution free of repeated or discarded arithmetic. Expressions support
checked BIGINT addition, subtraction and multiplication, least/greatest,
comparisons, AND/OR and searched CASE with ELSE. Each expression is limited
to 16 operations. No external tables, filters, recursive calls or I/O are
available. Limits are 16 KiB of SQL, 32 function declarations, 2–32 input
words, 24 projections with at most 16 columns each and 64 KiB of plan bytes.

## SQL with a Kaitai Struct schema

The schema supplies an anonymous input table named by `meta.id`. Compile SQL and
the schema together, then provide bytes only when running:

```sh
examples=assets/program-distribution
target/release/loom compile "$examples/kaitai/analyze.sql" \
    --schema "$examples/sensor.ksy" -o "$work/combined.substrait"
target/release/loom run "$work/combined.substrait" \
    --input "$examples/sensor.bin"
target/release/loom run "$work/combined.substrait" \
    --input "$examples/sensor2.bin"
```

The results are `[[3,25.0,31]]` and `[[4,33.0,50]]`. A schema can also be
compiled on its own with `loom compile FORMAT.ksy -o PROGRAM.substrait`. See
[Kaitai Struct support](../../docs/kaitai.md) for layouts, field mapping and
runtime boundaries.

## Rust producer and execution APIs

Use `loom_sql::distribution` only to produce bytes, then hand those bytes to
`loom-runtime`:

```rust
use loom_runtime::{HostCatalog, Program, RunLimits};

let bytes = loom_sql::distribution::compile(
    "SELECT sum(value) AS total FROM input_i32le WHERE value >= 20",
)?;
let program = Program::load(&bytes)?;
let rows = program.run(
    &HostCatalog::new().with_input(input_bytes),
    &RunLimits::default(),
)?;
```

`compile_with_schema(sql, ksy)` adds a Kaitai-defined table, and
`distribution::kaitai::compile(ksy)` compiles a schema directly. Both return
plan bytes. The producer has no runtime or LLVM dependency. The host binds
data and selects the backend through `Program`. Features `jit`, `duckdb` and
`duckdb-native` enable integration tests only.

## SQL producer profile

- One read-only SELECT, unquoted identifiers, literal VALUES and up to 12 named
  CTEs. Each CTE has one consumer. Sources may have aliases; output names must
  be unique. A projection may contain up to 16 columns.
- INTEGER, BIGINT, finite DOUBLE, BOOLEAN, strings and NULL; widening numeric
  casts; checked `+`, `-` and `*`; comparisons; AND/OR/NOT; IS [NOT] NULL;
  searched CASE; `least` and `greatest`. Fractional literals use DOUBLE.
- Global and grouped `count(*)`, `count(expr)`, numeric `sum`, `min`, `max` and
  `avg`. Integer SUM widens to BIGINT, and AVG converts its input to DOUBLE.
- ORDER BY output columns or positions, ASC/DESC and NULLS FIRST/LAST, plus a
  literal LIMIT. L2S1 support and JIT support are checked again by
  `Program::load` and execution preflight.
- A recursive sequence has one INTEGER seed row and a constant nonzero stride
  toward a literal bound. Other INTEGER columns update simultaneously. The
  producer expands at most 1,024 rows into a VirtualTable.
- The [byte matcher](src/decode.rs) recognizes the Trino binary and arithmetic
  shift expressions used by the examples. It proves a forward-only cursor and
  emits `DecodeInput`; arbitrary recursion and external tables are rejected.
- SQL and KSY sources are capped at 16 KiB. SQL is limited to 1,024 tokens and
  decoder plans to 4,194,304 rows before tighter host limits.

## Checks

```sh
cargo test --release --locked -p loom-sql
cargo test --release --locked -p loom-jit -p loom-sql --features jit
cargo build --release --locked -p loom-cli --features jit
```

The standalone tests inspect the producer and load plans through
`loom_runtime::Program`. With JIT enabled, they also execute SQL/Kaitai
queries through that API, reuse one decoder program with different inputs, and
verify core rejection, overflow and input-limit behavior.
