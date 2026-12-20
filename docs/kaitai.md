# Query binary records with a Kaitai schema

Write the layout in [sensor.ksy](../assets/program-distribution/kaitai/sensor.ksy)
and the calculation in [analyze.sql](../assets/program-distribution/kaitai/analyze.sql).
The developer CLI compiles both into one canonical `substrait-l2core/1` plan.
Execution needs only that plan, a JIT-enabled runtime and host-supplied bytes.

```sql
SELECT count(*), avg(temperature), max(temperature)
FROM sensor
WHERE temperature >= 20;
```

Run these commands from the repository root. Use a fresh output path each time.

```sh
cargo build --release --locked -p loom-cli --features jit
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
pass the filter. The result is `[[3,25.0,31]]` in SQL projection order when JIT
supports the concrete layout; otherwise execution returns `backend_unavailable`.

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
`loom_sql::distribution::compile_with_schema(sql, ksy)` with two source strings.
Load the resulting bytes with `substrait_l2core::Program::load`. Execution
and authorization remain separate host decisions.

## Granting imports at compilation

Give each dependency a logical name and an explicit host path. For example,
if `packet.ksy` imports `/common/header` and the header imports `flags`,
the second name resolves relative to `common`.

```sh
loom compile packet.ksy \
  --ksy-import common/header=schemas/header.ksy \
  --ksy-import common/flags=schemas/flags.ksy -o packet.substrait
```

The same grants work with `loom compile QUERY.sql --schema packet.ksy`.
A leading slash in a KSY import refers to the logical bundle root. Omit
that slash and the filename extension in the grant. Each name consists of
slash-separated ASCII letters, digits, hyphens or underscores. The compiler
rejects duplicate, missing and unused grants, path traversal and conflicting
`meta.id` values. It never searches the filesystem for dependencies.

Rust callers pass a `BTreeMap<String, String>` of logical names to source
text to `loom_sql::distribution::kaitai::compile_with_imports(ksy, &imports, sql)`,
where `sql` is `None` or `Some(query)`. Only lowered fields, operations and
checks enter the L2S1 read. The runtime needs neither the files nor their paths.

## How fields become columns

- `meta.id` names a single SQL table. Use it once, directly or through a
  CTE. It cannot shadow `input_i32le`, `source_bytes` or another CTE.
- A top-level `seq` without a final repetition describes one row.
  A final repeated primitive becomes one row per value. A final repeated
  user type becomes one row per object with its own member names.
  Earlier fields are read once and shared by all rows.
- Other nested members use underscore-separated names such as `header_count`.
  Fixed inner repetitions expand into `pair_0`, `pair_1` and so on.
  A dynamic inner repetition reserves four nullable slots per member.
  Exceeding four elements fails validation even if the query selects none
  of them. All slots count toward the layout limits.
  Name collisions fail compilation. An unnamed `contents` check is hidden.
- An absent conditional field becomes SQL NULL. A switch exposes distinct
  nullable columns such as `payload_small`, `payload_wide` and
  `payload_default`. Only the selected arm consumes bytes. A sized switch
  without a matching case can return the unmatched bytes as hex.
  When every arm including the default is a primitive integer, later
  expressions can use the original switch field as a single integer.
- Integer enums retain their numeric values. Raw bytes use lowercase hex.
  `b1` is BOOLEAN. Integer outputs use INTEGER or BIGINT. Both float widths
  become finite DOUBLE values. Values beyond signed 64-bit range fail.

## Supported Kaitai profile

Loom follows the [Kaitai Struct guide](https://doc.kaitai.io/user_guide.html)
for the following bounded subset. The example is also checked against the
output of the Kaitai Struct 0.11 JavaScript compiler and runtime in
[the conformance corpus](../conformance/kaitai/README.md).

| Area | Supported subset |
| --- | --- |
| Layout | Ordered fields, nested named `types`, inherited byte order, `size` and `size-eos` on byte ranges or user types, `contents` |
| Scalars | `s1/u1`, `s2/u2`, `s4/u4`, `s8/u8`, `f4/f8`, inherited or explicit `le` and `be`, `b1` through `b64` |
| Text | ASCII and UTF-8 `str` and `strz`, single-byte `terminator`, fixed-width `pad-right` |
| Repetition | Final `repeat: eos`, `expr` or `until`, including the terminating element. Inner arrays support positive constant counts or up to four dynamic elements. `eos` must end its containing sequence. |
| Decisions | `if`, `switch-on`, numeric enums, `valid` equality, ranges, `any-of`, `in-enum`, boolean predicates |
| Expressions | Checked integers, booleans, arithmetic, bit operations, comparisons, lazy boolean operators and ternaries, `.to_i`, preceding fields, constant indexes, enum labels, `_root`, `_parent`, `_io.pos`, `_io.size`, byte-position `_io.eof`, `_` and `_index` where in scope |
| Fixed widths | `field._sizeof` for preceding fixed-width numbers, literal contents and constant-size byte or text fields, before trimming |
| Computed fields | Integer or boolean `value` instances can reference other local instances declared later. They appear at first use or at the end of the sequence. Recursive dependencies and changing cursor positions are rejected. |
| Display metadata | Class `to-string` and `-webide-representation` have no effect on the read or its output. |

Sized user types read from a local substream. Unused bytes in that region
are padding. Outside those regions Loom requires exact file consumption.
Use byte-aligned fields with `_io.eof` and nested `repeat: eos`. Partial
bytes buffered by a bit reader cannot be checked with a byte offset alone.
Every emitted record must advance the cursor. A partial record, an invalid
field or an evaluation error aborts the whole run, even after valid rows.
For a top-level row repetition with `repeat: eos`, both `DecodeInput` and
`RecordInput` require at least one complete element. An empty stream or a header with no following row
fails. A `repeat: expr` count of zero yields no rows if input is fully consumed.

This profile excludes recursive or parameterized types, computed
endianness, arbitrary seeks and positioned instances, custom processing,
unbounded nested arrays, and string or floating-point arithmetic in KSY.
Use SQL for calculations on decoded floating-point columns.

## Runtime and limits

Single-column `repeat: eos` reads of `s1`, `u1`, `s2le` and `s4le` use
`DecodeInput` when no data-dependent checks are needed. Adding a literal
`if: true` or `valid: {expr: true}` to a plain read produces identical plan
bytes. Compound expressions and range checks retain their verified operations
and step costs. Other layouts use the
[`RecordInput` extension](../crates/loom-substrait-scan/scan.proto). Both are
`ReadRel::ExtensionTable` payloads inside the same L2S1 plan.

The [fixed sensor example](../assets/program-distribution/kaitai/fixed.ksy)
packs a signed timestamp, unsigned device ID, signed temperature and unsigned
humidity into 16 bytes. The
[layout checker](../crates/loom-substrait-scan/src/record/fixed.rs)
recognizes prefix-free EOF streams of signed and unsigned integers
(1, 2, 4 or 8 bytes, either byte order). Unsized groups can nest.
Unsigned 64-bit values above the signed 64-bit range fail. The checker
accepts literal true and conjunctions of equality or inclusive lower and
upper bounds on the current value against integer constants.

LLVM also handles [variable records](../assets/program-distribution/kaitai/variable.ksy)
with raw byte fields sized by a literal or an earlier integer field. It
checks the length, remaining bytes and text budget even if SQL skips the
payload. Compilation alone does not establish JIT support. For example, a
top-level `repeat: until` or a `pad-right` field can return
`backend_unavailable`. See the
[19-format compatibility report](../conformance/kaitai/results.md) for tested
layouts.

Even hidden fields and records dropped by a SQL filter must pass validation.
The [record reader](../crates/loom-substrait-scan/src/record.rs) rechecks field
types, child spans, dependencies, nullability, expressions and the declared
schema on load. Each run starts with a fresh cursor and checks host-supplied
data. A record plan cannot request a path. `loom inspect` reports static bounds;
`loom run` applies fresh step, input, result-cell and materialization limits.

| Resource | Limit |
| --- | --- |
| SQL source | 16 KiB |
| KSY source | 128 KiB per file and 512 KiB including imports. Each file allows one YAML document, 32 levels of nesting and 32,768 parser events, with no aliases, tags or duplicate keys. |
| KSY imports | Up to 32 distinct grants and 8 levels of imports. Logical names allow 256 bytes, with 64 bytes per path component. |
| Plan and buffered input | 64 KiB plan, 64 MiB physical input ceiling, 4,194,304 rows before tighter host limits |
| Layout | 128 fields including hidden markers, 32 visible columns, 16 levels of group nesting on the wire |
| Expressions | 128 terms each, stack depth 32, 1,024 terms across the layout |
| Execution | Host step, result cell and materialization limits, plus a cumulative decoded text limit of at most 64 MiB |

See [program distribution](program-distribution.md) for L2S1 packaging,
inspection and Rust host examples.
