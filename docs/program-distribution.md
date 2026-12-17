# Compile once, run on ARM64 Linux

A developer writes [analyze.sql](../assets/program-distribution/analyze.sql).
The device receives a static `loom` executable and a 648-byte Substrait
program. Its only other input is the sensor data. The program contains
the decoder, filter, projection and aggregates.

## Try it on the development machine

From the repository root, build the developer CLI and compile the SQL
without passing any data. Choose a fresh output path. The compiler
refuses to overwrite an existing file.

```sh
cargo build --locked --release -p loom-cli
export PATH="$PWD/target/release:$PATH"
cd assets/program-distribution
loom compile analyze.sql -o analyze.substrait
loom run analyze.substrait --input sensor.bin
loom run analyze.substrait --input sensor2.bin
```

`input_i32le` exposes one column, `value`. Each sample is a signed
32-bit little-endian integer. The input has no header. The query keeps
readings of at least 20. The CLI returns a JSON object with `columns`
and `rows`.

| File | All readings | samples | low | high | total | mean |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| [sensor.bin](../assets/program-distribution/sensor.bin) | −5, 18, 20, 24, 31 | 3 | 20 | 31 | 75 | 25.0 |
| [sensor2.bin](../assets/program-distribution/sensor2.bin) | 33, 16, 28, 50, 21, 19 | 4 | 21 | 50 | 132 | 33.0 |

## Compile a Kaitai Struct schema

[Sensor.ksy](../assets/program-distribution/sensor.ksy) describes a sequence
of signed 32-bit little-endian temperatures. Compile it on the development
machine without data. From the repository root, use a fresh destination.

```sh
loom=target/release/loom
work=$(mktemp -d)
"$loom" compile assets/program-distribution/sensor.ksy -o "$work/temperature.substrait"
"$loom" inspect "$work/temperature.substrait"
"$loom" run "$work/temperature.substrait" --allow decode --input assets/program-distribution/sensor.bin
```

The 168-byte plan returns
`{"columns":["temperature"],"rows":[[-5],[18],[20],[24],[31]]}`.
Use the same schema as a SQL table by passing `--schema`. The table name
comes from `meta.id`. The [query](../assets/program-distribution/kaitai/analyze.sql)
computes count, average and maximum for temperatures of at least 20.

```sh
examples=assets/program-distribution
"$loom" compile "$examples/kaitai/analyze.sql" --schema "$examples/sensor.ksy" -o "$work/combined.substrait"
"$loom" run "$work/combined.substrait" --input "$examples/sensor.bin"
"$loom" run "$work/combined.substrait" --input "$examples/sensor2.bin"
```

Expect `[[3,25.0,31]]` and `[[4,33.0,50]]`. The same SQL also works
with a [nested record schema](kaitai.md) containing packed bits, mixed byte
orders, conditional fields and variable-length text. That page lists the
supported [Kaitai Struct](https://doc.kaitai.io/user_guide.html) subset and limits.

## Check host permissions and data errors

`loom inspect` reports the portable program's verified input contract,
required capabilities, exact function signatures, possible failures and
nullable output fields. It runs on both the development machine and the
device without an input buffer or database. It never grants permissions.

The `backends` object lists `interp`, `jit`, `duckdb` and `duckdb-native` for this build.
Each `status` is `supported`, `disabled` (excluded from this build),
`unsupported` (this plan cannot run there) or `error` (preflight failed).
Refusals give a reason. For programs with a decoder, supported backends
report `max_input_rows`. The input contract includes `min_rows`,
`header_steps` and `row_steps`. A recognized fixed record layout also reports
`fixed_stride` in bytes. These checks use the plan alone. They do
not probe the DuckDB installation, compile native code or establish that a
particular file fits the host's limits.

```sh
plan=contrib/sql-ext/tests/fixtures/analyze.substrait
input=assets/program-distribution/sensor.bin
target/release/loom inspect "$plan"
target/release/loom run "$plan" --input "$input" --allow decode,compare,aggregate
# Each of the following fails before the input file is opened.
target/release/loom run "$plan" --input "$input" --allow decode,compare
target/release/loom run "$plan" --input "$input" --allow-functions count:,gte:any_any,min:i32,max:i32,sum:i32
target/release/loom run "$plan" --input "$input" --on-error reject
target/release/loom run "$plan" --input "$input" --reject-nullable
```

The [host policy](../contrib/sql-ext/src/distribution/policy.rs) is
rechecked on every call. The host owns the CLI flags or API arguments.
An untrusted producer should supply only the program. Keep the file path,
backend choice, executable, grants and limits under host control.

| Capability | Operations in the portable profile |
| --- | --- |
| `decode` | Read an anonymous byte buffer provided separately by the host |
| `arithmetic` | Scalar add, subtract and multiply, plus decoder arithmetic and bitwise operations |
| `compare` | Comparisons, least, greatest and NULL tests |
| `boolean` | AND, OR, NOT and conditional expressions in record layouts |
| `aggregate` | Grouping, count, min, max, sum and average |
| `join`, `sort` | Join and sort relations respectively |

Omitting `--allow` preserves the existing seven portable capabilities.
`--allow none` drops them all. Constants, field selection, casts, CASE,
projection, filtering and limits remain available subject to the operations
inside them. Authorization includes both sides of a join and every branch
of CASE. Optional `--allow-functions` further restricts named Substrait
calls to exact signatures. Pass `none` for an empty list. Decoder
instructions are covered by capabilities. Every data read still requires
a separate buffer. The closed profile offers no file or network functions.

`--on-error abort` is the default. An invalid record, overflow or non-finite
calculation aborts the whole result. `--on-error reject` refuses even a
potential data error before execution. [Analysis](../contrib/sql-ext/src/distribution/fallibility.rs)
is conservative and includes guarded operations. For example, any external
buffer may be incomplete. A successful analysis leaves resource checks
and backend support to execution. SQL NULL remains a valid value.
`--reject-nullable` independently requires a non-nullable output schema.
Both strict checks also work at compile time. Compile-time choices leave
the serialized plan unchanged. Consumers enforce their own policies.

Embedded Rust hosts use `Program::requirements()`, `Program::fallibility()`
and `Program::run_authorized(input, backend, &limits, &policy)`.
`HostPolicy::default()` grants no capabilities. `HostPolicy::only(&["decode"])?`
allows just the simple sensor read. Authorization errors can be downcast to
`PolicyDenial`. Existing `run` and `run_with_backend` use `HostPolicy::portable()`.

## Choose an executor on the development machine

From the repository root, build the developer CLI with LLVM enabled.
Set `DUCKDB_CLI` to a trusted DuckDB executable or install `duckdb` on
the host search path. The integration suite uses DuckDB 1.5.3.

```sh
cargo build --locked --release -p loom-cli --features jit
plan=contrib/sql-ext/tests/fixtures/analyze.substrait
input=assets/program-distribution/sensor.bin
for backend in interp jit duckdb; do
  target/release/loom run "$plan" --input "$input" --backend "$backend"
done
```

All three produce `[[3,20,31,75,25.0]]`. Try `--max-steps 4` or omit
`--input` to check refusal. The caller selects the executor. A request
for a particular executor never retries on a different one. The CLI checks
host policy and backend support before opening the input file. It checks
fixed-width row limits against the file size before reading the data and
again against the actual buffer before decoding.

| Executor | Portable execution boundary |
| --- | --- |
| `interp` (default) | Full supported standalone profile, including bounded joins, groups and sorts |
| `jit` | LLVM integer and boolean pipelines, simple integer streams, supported signed deltas, fixed integer records, length-prefixed payloads with integer fields, and global integer aggregates. AVG accepts an exact i32 to DOUBLE conversion. Non-identity aggregate output mappings are rejected. |
| `duckdb` | Host adapter for a direct decoded scan in input order or a single global aggregate with simple comparisons and field projections. Up to 1,024 decoded i32 values or literal integer rows. No joins, grouped results, arbitrary expressions or free-form result names. |
| `duckdb-native` | In-process DuckDB table function for fixed integer records and simple integer streams. Column projections, integer comparisons and a single global aggregate. No CLI row cap. |

The `duckdb` adapter passes verified integers as a generated
`VALUES` relation to a fresh, safe-mode, in-memory DuckDB CLI process.
The host decodes the input. DuckDB orders raw scans by record number
or evaluates the filter, projection and aggregate. The process receives no source file path. Process startup and
the extra copy make this a correctness exercise. The separate database
extension continues to require a pinned file for its physical scans.

The [common execution gate](../contrib/sql-ext/src/lib.rs) checks the
buffer grant and minimum scan cost on every invocation. It checks the
selected backend, column count, types, nullability, cell count and minimum
result bytes before returning rows. Each executor accounts for additional
retained data and can refuse a tighter budget. `--max-steps` charges scan
rows and join output, `--max-cells` limits result cells and `--max-bytes`
limits accounted data materialization. These are logical limits. Process
RSS, LLVM compilation, generated SQL text and database internals are
outside this byte counter. The shared plan walker still uses transient
SQL fragments for some type checks. The native adapter prepares a bounded
query from verified operators and generated column names. Only an authorized
execution can load the host library or open a connection.

The [independent conformance suite](../conformance/README.md) provides
versioned wire fixtures, inputs, grants and expected outcomes for a new
executor. The [differential tests](../contrib/sql-ext/tests/backend_parity.rs)
execute the same loaded object with all three backends, including NULLs,
empty groups, integer extremes, stateful decoding, reordered output,
repeated calls and denied runs.

```sh
cargo test --release --locked -p loom-sql --features jit,duckdb
```

## Run fixed records on native backends

The [example layout](../assets/program-distribution/kaitai/fixed.ksy)
packs a signed timestamp, unsigned device ID, signed temperature and
unsigned humidity into 16 bytes with mixed byte order. Use a trusted
DuckDB 1.5.3 C library. Set `DUCKDB_LIBRARY` to its absolute path on the host.
The process caches the first library and rejects path changes.

```sh
cargo build --release --locked -p loom-cli --features jit,duckdb-native
loom=target/release/loom
s=assets/program-distribution/kaitai
work=$(mktemp -d)
"$loom" compile "$s/analyze.sql" --schema "$s/fixed.ksy" -o "$work/fixed.substrait"
"$loom" inspect "$work/fixed.substrait"
for backend in interp jit duckdb-native; do
  "$loom" run "$work/fixed.substrait" --input "$s/fixed.bin" --backend "$backend" --max-steps 60
done
```

Each returns `[[3,25.0,31]]`. Each record costs 12 steps. Setting
`--max-steps 59` rejects the file. The [fixed-layout rules](kaitai.md#runtime-and-limits)
apply to both native paths.

- LLVM fuses fixed reads, field checks and supported SQL operators in
  one loop. Required BIGINT columns support direct projection and COUNT.
  BIGINT arithmetic, other BIGINT aggregates and nullable BIGINT expressions
  are outside the SQL JIT profile.
- The native DuckDB adapter registers a table function in a private
  single-threaded in-memory database per call. It disables external access
  and optimizer rewrites to preserve mandatory reads. With `jit` enabled,
  LLVM writes the requested record columns directly into DuckDB vectors.
  A build with only `duckdb-native` uses checked Rust reads. The host still
  supplies the whole input buffer. The adapter charges one full vector
  batch plus result cells against the materialization limit.
- The native adapter accepts COUNT, MIN and MAX of integer fields, SUM of
  32-bit fields and AVG of 32-bit fields widened to DOUBLE. Unselected
  constraints are checked even for COUNT(*). It rejects joins, grouping,
  raw scans and computed projections. The old `duckdb` backend retains
  its CLI behavior.

The [benchmark](../contrib/sql-ext/examples/fixed_records.rs) repeats the
five-record input to one million rows. First runs include loading the
plan, preparation, authorization and execution. The nine timed repeats
reuse prepared programs and keep database setup inside each DuckDB call.
The hand-written Rust loop checks the same temperature range. Input
generation, original SQL compilation and file I/O are outside the timings.

```sh
cargo run --release --locked -p loom-sql --example fixed_records --features jit,duckdb-native
cargo run --release --locked -p loom-sql --example fixed_records --features duckdb-native
```

## Stream files and pipes

The [variable layout](../assets/program-distribution/kaitai/variable.ksy)
contains a temperature, a byte count, that many payload bytes and a
big-endian humidity reading. Each record costs 16 steps. The checked-in
plan runs the same temperature query as the fixed example.

```sh
cargo build --locked --release -p loom-cli --features jit
loom=target/release/loom
s=assets/program-distribution/kaitai
plan=conformance/v1/plans/variable.substrait
"$loom" inspect "$plan"
"$loom" run "$plan" --input "$s/variable.bin" --backend jit --stream --chunk-bytes 3 --max-steps 80
"$loom" run "$plan" --input - --window-rows 2 < "$s/variable.bin"
```

The first run returns `[[3,67.0,150]]` after EOF. The second prints one
JSON object per window. Its three results are `[[0,null,null]]`,
`[[2,25.5,31]]` and `[[1,150.0,150]]`. A window counts decoded rows
before filtering. Each full window is flushed immediately. A clean EOF
publishes a final partial window. An error aborts the pending result and
leaves previously published windows intact.

### Window event output

The default `--output-format legacy` prints the original `columns`/`rows`
JSON objects, byte-for-byte. Opt into versioned NDJSON with
`--output-format windows-v1` on a streaming invocation:

```sh
"$loom" run "$plan" --input - --window-rows 2 \
  --output-format windows-v1 < "$s/variable.bin"
```

The format flag does not enable streaming. Using `windows-v1` without
`--stream`, `--input -` or another stream option is rejected before the input
is opened. Every event has `"protocol":"loom-window-output/v1"` and a `type`
of `window`, `end` or `error`:

```json
{"protocol":"loom-window-output/v1","type":"window","window_id":2,"first":4,"last":5,"final":false,"backend":"interp","columns":["samples"],"rows":[[1]]}
{"protocol":"loom-window-output/v1","type":"end","final":true,"window_count":3,"source_rows":5}
```

Window IDs start at zero within one session. `first` and `last` are decoded
source-row ordinals before filtering and form a half-open `[first,last)` range.
The `backend` is the executor that actually produced the rows. Aggregate state
is reset after each window. Every `window` has `final=false`, including the
last partial window written during EOF handling. An exact window boundary does
not create an extra empty window. A legal zero-row input still writes one
`[0,0)` window: a projection has `rows=[]`, while `COUNT(*)` is zero and other
empty aggregates retain their SQL NULL semantics.

Successful EOF writes a separate `end` with the total window and source-row
counts. Only `end` and `error` have `final=true`; consumers must treat a log
without either terminal event as incomplete. A later decode, execution, I/O or
resource error retains already written windows, discards the pending window,
and writes no `end`. It instead writes an `error` and the process still exits
with status 1:

```json
{"protocol":"loom-window-output/v1","type":"error","final":true,"next_window_id":1,"next_source_row":2,"error":{"code":"invalid_input","message":"incomplete input row"}}
```

`next_window_id` and `next_source_row` describe the next position after the
last successfully written window. Stable error codes are `policy_denied`,
`preflight_error`, `input_io`, `resource_limit` and `invalid_input`. The
message is diagnostic text, not a machine matching contract. Preflight errors
also use this envelope and are reported before opening the input whenever the
existing host-authorization order requires it.

A stdout failure while writing a window or terminal event returns a nonzero
status without recursively writing an `error` to the failed sink. A sink can
accept bytes and then return an error, so delivery of that event is unknown.
The protocol does not add acknowledgements, checkpoints, replay, rollback or
exactly-once delivery. JIT streams have one no-window result and source-row
count; JIT window execution and DuckDB streaming remain unsupported.

- `--stream`, `--input -` or any stream option enables incremental I/O.
  `--chunk-bytes` defaults to 64 KiB and accepts up to 16 MiB. Chunks
  may end inside a field. A decoder retains incomplete data and carries
  its state across reads and windows.
- `--max-record-bytes` defaults to 1 MiB and accepts up to 64 MiB.
  `--max-input-bytes` defaults to 64 MiB per session. For larger inputs
  raise the input and step budgets explicitly. Step, output cell, output
  byte and decoded text budgets accumulate across windows. A pipe can
  stay open while the session has budget. Authorize a fresh session
  before consuming a new independent stream.
- `loom inspect` reports `streaming` separately from buffered support.
  The interpreter supports a single sequential input, filters, projections
  and an optional global aggregate. It rejects layouts requiring the
  overall input length, joins, grouping, sorting and LIMIT. Global
  aggregates keep running state. A projection retains its output until
  publication, bounded by the result limits.
- Streaming LLVM requires a supported fixed or variable record layout
  and a global aggregate. The kernel preserves source order for AVG and
  limits a stream to 4,294,967,295 rows to keep integer sums in range.
  `--window-rows` requires the interpreter. Both DuckDB adapters require
  a complete input buffer. An explicit unsupported backend fails before
  the first read.

Rust callers open a session with
`Program::stream(backend, &limits, &policy, options)`. The host supplies
[`StreamOptions`](../contrib/sql-ext/src/distribution/stream.rs) and
uses `read_from(reader, emit)` or successive `push(bytes, emit)` calls
followed by `finish(emit)`. A failed session cannot resume.

Window-aware hosts use `push_events`, `finish_events` or `read_from_events`.
Their callback receives `StreamEvent::Window(Window)` and, after successful
EOF, one `StreamEvent::End(StreamEnd)`. `Window` contains `window_id`, `first`,
`last` and the existing `Execution`; `StreamEnd` contains `window_count` and
`source_rows`. Rust failures remain `Result::Err` and never appear as a second
in-band error channel. The legacy methods are compatibility adapters: they
forward only `Window.execution`, preserve their callback count and discard the
independent `End`. An emit error poisons the session; consuming `finish` or
`read_from` cannot be retried.

Run [the large-input check](../scripts/stream-input.py) with
`python3 scripts/stream-input.py` after the release build. It compares
50,000 and 12 million synthetic records across both backends, prints
wall time and peak resident memory, and checks a truncated tail.

## Build a device package

Run these commands from the repository root on the development machine.

```sh
rustup target add aarch64-unknown-linux-musl
bash scripts/program-distribution.sh
```

The [script](../scripts/program-distribution.sh) builds the CLI and the
device binary separately. It checks the device dependency tree, recompiles
the examples, compares the versioned fixtures and packages the runtime,
six programs, five sample files and SHA-256 checksums.
Copy `target/program-demo/loom-aarch64-linux.tar.gz` to the device and
extract it into an empty directory.

```sh
tar -xzf loom-aarch64-linux.tar.gz
sha256sum --check SHA256SUMS
./loom inspect packets.substrait
./loom run temperature.substrait --input sensor.bin --allow decode
./loom run analyze.substrait --input sensor.bin
./loom run analyze.substrait --input sensor2.bin
./loom run combined.substrait --input sensor2.bin
./loom run packets.substrait --input packets.bin
./loom run fixed.substrait --input fixed.bin --max-steps 60
./loom run variable.substrait --input - --chunk-bytes 1 < variable.bin
```

The runtime uses a bounded interpreter. The device needs no SQL or YAML parser,
Python, DuckDB, LLVM, shared libraries or compiler. For another supported
query, transfer just the new program. For another compatible data file,
change only `--input`.

To build the runtime alone, use a dedicated Cargo invocation. A workspace
build can enable frontend features through the developer CLI.

```sh
CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld \
  cargo rustc --locked --release --target aarch64-unknown-linux-musl \
  -p loom-sql --no-default-features --features portable --bin loom-runtime \
  -- -C strip=symbols
```

## What the runtime checks

1. **Load.** The compiler and device both load the same canonical Substrait
   0.110.0 Plan with producer tag `loom-program/1`. The tag selects the
   version. Every load checks the structure, types, function declarations,
   decoder and supported semantics. The [device profile](../contrib/sql-ext/src/distribution/profile.rs)
   accepts one result and at most one runtime input. It rejects unsupported
   fields, sources, functions, versions and extensions before opening data.
2. **Bind.** The caller supplies a single regular file for
   [DecodeInput or RecordInput](../crates/loom-substrait-scan/scan.proto).
   The plan cannot choose a path or initiate network requests. DecodeInput
   uses a checked first record width and stride and requires a complete
   first record. RecordInput supports variable layouts and checks sizes,
   repetition, progress and expressions against each buffer. EOF repetition
   requires a complete first row, even after a header. An explicit count of
   zero allows zero rows. Partial records and trailing bytes fail.
3. **Execute.** The interpreter enforces arithmetic and resource checks.
   Programs are capped at 64 KiB and buffered decoders at 4,194,304 rows and 64 MiB
   of input. This i32 example therefore accepts at most 16 MiB. The
   [execution limits](../contrib/sql-ext/src/lib.rs) also bound materialized
   results, joins, groups and sorts. A successful load cannot guarantee
   that every input fits those limits. A failed run produces no result rows
   unless the caller opted into [early windows](#stream-files-and-pipes).

The profile supports the [standalone SQL subset](../contrib/sql-ext/README.md),
including the [stateful FooZip decoder](../contrib/sql-ext/examples/foozip.sql).

## Reuse a program in a Rust host

`Program::load` verifies the plan and prepares decoder expressions once.
Use `program.backend_capabilities()` to inspect the build and
`program.prepare(backend)` to select an executor for repeated calls.

```rust
use loom_sql::{distribution::Program, Backend};

let program = Program::load(&plan_bytes)?;
let prepared = program.prepare(Backend::Auto)?;
for bytes in inputs {
    let result = prepared.run_authorized(Some(bytes), &limits, &policy)?;
    consume(result);
}
```

The Rust API's `Auto` selects JIT when supported and the interpreter when
JIT is disabled or unsupported. Preflight errors stop preparation. The
prepared view borrows the program and reuses backend checks and any lowered
JIT kernel. Native compilation happens on execution. Every authorized call
rechecks its policy and limits with fresh input and decoder state.
`Program::run` still selects the interpreter. Each CLI invocation loads the
plan afresh.

Existing `DecodeScan` files stay bound to a specific length and digest.
DuckDB's file binder rejects the portable input extension. Use `loom verify-plan FILE
--stage validate` for the shared structural check. The default
`verify-plan` command also checks DuckDB capabilities.

The package checksums detect accidental corruption. Publisher identity,
authenticity of sensor data and the business meaning of a query require
separate checks. Distribute the binary and plans through a trusted channel.
