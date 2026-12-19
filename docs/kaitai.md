# Query binary records with a Kaitai schema

Write the layout in [sensor.ksy](../assets/program-distribution/kaitai/sensor.ksy)
and the calculation in [analyze.sql](../assets/program-distribution/kaitai/analyze.sql).
The developer CLI compiles both into a single Substrait plan. A device needs
the plan, the runtime and the input bytes.

```sql
SELECT count(*), avg(temperature), max(temperature)
FROM sensor
WHERE temperature >= 20;
```

Run these commands from the repository root. Use a fresh output path each time.

```sh
cargo build --release --locked -p loom-cli
export PATH="$PWD/target/release:$PATH"
cd assets/program-distribution/kaitai
loom compile analyze.sql --schema sensor.ksy -o analyze.substrait
loom inspect analyze.substrait
loom run analyze.substrait --input packets.bin
```

The 46-byte [input](../assets/program-distribution/kaitai/packets.bin) starts
with the bytes `LM` and a big-endian count of five. Each sample begins with
a flag and a seven-bit station ID. A little-endian signed temperature follows,
then an optional quality byte and a length-prefixed UTF-8 name. Three samples
pass the filter. The result is `[[3,25.0,31]]` in SQL projection order.

To see all fields, compile the schema on its own. To run the same SQL over
a headerless sequence of signed 32-bit temperatures, change only the schema.

```sh
loom compile sensor.ksy -o rows.substrait
loom run rows.substrait --input packets.bin
loom compile analyze.sql --schema ../sensor.ksy -o simple.substrait
loom run simple.substrait --input ../sensor.bin
loom run simple.substrait --input ../sensor2.bin
```

The second plan returns `[[3,25.0,31]]` and `[[4,33.0,50]]`.
Rust applications can call
`loom_sql::distribution::compile_with_schema(sql, ksy)` with two source
strings. Load the bytes with `Program::load` and reuse the checked program.

## How fields become columns

- `meta.id` names a single SQL table. Use it once, directly or through a
  CTE. It cannot shadow `input_i32le`, `source_bytes` or another CTE.
- A top-level `seq` without a final repetition describes one row.
  A final repeated primitive becomes one row per value. A final repeated
  user type becomes one row per object with its own member names.
  Earlier fields are read once and shared by all rows.
- Other nested members use underscore-separated names such as `header_count`.
  Fixed inner repetitions expand into `pair_0`, `pair_1` and so on.
  Name collisions fail compilation. An unnamed `contents` check is hidden.
- An absent conditional field becomes SQL NULL. A switch exposes distinct
  nullable columns such as `payload_small`, `payload_wide` and
  `payload_default`. Only the selected arm consumes bytes. A sized switch
  without a matching case can return the unmatched bytes as hex.
- Integer enums retain their numeric values. Raw bytes use lowercase hex.
  `b1` is BOOLEAN. Integer outputs use INTEGER or BIGINT. Both float widths
  become finite DOUBLE values. Values beyond signed 64-bit range fail.

## Supported Kaitai profile

Loom follows the [Kaitai Struct guide](https://doc.kaitai.io/user_guide.html)
for the following bounded subset. The example is also checked against the
output of the Kaitai Struct 0.11 JavaScript compiler and runtime in
[the SQL integration tests](../contrib/sql-ext/tests/schema_sql.rs).

| Area | Supported subset |
| --- | --- |
| Layout | Ordered fields, nested named `types`, inherited byte order, `size` and `size-eos` on byte ranges or user types, `contents` |
| Scalars | `s1/u1`, `s2/u2`, `s4/u4`, `s8/u8`, `f4/f8`, inherited or explicit `le` and `be`, `b1` through `b64` |
| Text | ASCII and UTF-8 `str` and `strz`, single-byte `terminator`, fixed-width `pad-right` |
| Repetition | Final `repeat: eos`, `expr` or `until`, including the terminating element. Non-final and nested repetitions require a positive constant count. |
| Decisions | `if`, `switch-on`, numeric enums, `valid` equality, ranges, `any-of`, `in-enum`, boolean predicates |
| Expressions | Checked integers, booleans, arithmetic, bit operations, comparisons, lazy boolean operators and ternaries, `.to_i`, preceding fields, constant indexes, enum labels, `_root`, `_parent`, `_io.pos`, `_io.size`, `_` and `_index` where in scope |
| Computed fields | Integer or boolean `instances` with `value`, evaluated eagerly in declaration order |

Sized user types read from a local substream. Unused bytes in that region
are padding. Outside those regions Loom requires exact file consumption.
Every emitted record must advance the cursor. A partial record, an invalid
field or an evaluation error aborts the whole run, even after valid rows.
For `repeat: eos`, both `DecodeInput` and `RecordInput` require at least
one complete element. An empty stream or a header with no following row
fails, including for previously compiled record plans. A `repeat: expr`
count of zero still yields no rows if the input is fully consumed.

This profile excludes imports, recursive or parameterized types, computed
endianness, arbitrary seeks and positioned instances, custom processing,
dynamic nested arrays, and string or floating-point arithmetic in KSY.
Use SQL for calculations on decoded floating-point columns. The
[fixed and variable JIT tests](../contrib/sql-ext/tests/record_jit.rs) show
native-supported forms; frontend and loader tests cover rejected combinations.

## Runtime and limits

Single-column `repeat: eos` reads of `s1`, `u1`, `s2le` and `s4le` use
`DecodeInput` when no data-dependent checks are needed. Adding a literal
`if: true` or `valid: {expr: true}` to a plain read produces identical plan
bytes. Compound expressions and range checks retain their grants and step
costs. Loading an existing record plan preserves its encoding.
The example aggregate on the simple layout runs on LLVM JIT and the host
DuckDB adapter. Other layouts use the
[`RecordInput` extension](../crates/loom-substrait-scan/scan.proto). Loading
and structural validation accept the full documented layout profile; execution
requires a backend that supports the concrete layout and query. Generic
Substrait consumers need the same extension to decode the data.

The [fixed sensor example](../assets/program-distribution/kaitai/fixed.ksy)
also runs on LLVM and the native DuckDB adapter. The
[layout checker](../crates/loom-substrait-scan/src/record/fixed.rs)
recognizes prefix-free EOF streams of signed and unsigned integers
(1, 2, 4 or 8 bytes, either byte order). Unsized groups can nest.
Unsigned 64-bit values above the signed 64-bit range fail. The checker
accepts literal true and conjunctions of equality or inclusive lower and
upper bounds on the current value against integer constants.

LLVM also handles [variable records](../assets/program-distribution/kaitai/variable.ksy)
with raw byte fields sized by a literal or an earlier integer field. It
checks the length, remaining bytes and text budget even if the SQL skips
the payload. The SQL can use the integer fields. Queries reading the
payload, more complex sizes, conditional fields and computed fields currently
return `backend_unavailable`. See [streaming examples](program-distribution.md#stream-files-and-pipes)
and the [20-format compatibility report](../conformance/kaitai/results.md)
for the layouts tested.

The buffered fixed path checks the entire byte count and step budget before a
native loop. Even hidden fields and records dropped by a SQL filter must
pass validation. The [host commands](program-distribution.md#run-fixed-records-on-native-backends)
show how to inspect support and compare the same plan on JIT and DuckDB native.

The [runtime](../crates/loom-substrait-scan/src/record.rs) rechecks field
types, child spans, dependencies, nullability, expressions and the declared
schema on load. It prepares typed field and expression nodes once. Each
run starts with a fresh cursor and checks the supplied data. Only the
host supplies the input. A record plan cannot
request a path. `loom inspect` reports the header and row step costs.
Every field and expression term counts, including skipped branches.
Grants cover decoder expressions as well as SQL. For this example, even
the unselected `tenths` instance requires `arithmetic`.

| Resource | Limit |
| --- | --- |
| SQL and KSY source | 16 KiB each, one YAML document, no aliases, tags or duplicate keys |
| Plan and buffered input | 64 KiB plan, 64 MiB input ceiling, 4,194,304 rows before tighter host limits |
| Streamed input | Host byte and step limits across reads, 1 MiB per record by default, 64 MiB maximum per record |
| Layout | 128 fields including hidden markers, 32 visible columns, 16 levels of group nesting on the wire |
| Expressions | 128 terms each, stack depth 32, 1,024 terms across the layout |
| Execution | Host step, result cell and materialization limits, plus a cumulative decoded text limit of at most 64 MiB |

See [program distribution](program-distribution.md) for the ARM64 package,
host policy and build commands.
