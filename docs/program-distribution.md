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

The `backends` object lists `interp`, `jit` and `duckdb` for this build.
Each `status` is `supported`, `disabled` (excluded from this build),
`unsupported` (this plan cannot run there) or `error` (preflight failed).
Refusals give a reason. For programs with a decoder, supported backends
report `max_input_rows`. The input contract includes `min_rows`,
`header_steps` and `row_steps`. These checks use the plan alone. They do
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
| `jit` | LLVM integer and boolean pipelines, fixed-width i8, u8, i16 or i32 and supported signed deltas, and global integer aggregates. AVG accepts an exact i32 to DOUBLE conversion. Non-identity aggregate output mappings are rejected. |
| `duckdb` | Host adapter for a direct decoded scan in input order or a single global aggregate with simple comparisons and field projections. Up to 1,024 decoded i32 values or literal integer rows. No joins, grouped results, arbitrary expressions or free-form result names. |

The portable DuckDB adapter passes verified integers as a generated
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
SQL fragments for some type checks. Only the DuckDB adapter assembles
the final query after authorization.

The [independent conformance suite](../conformance/README.md) provides
versioned wire fixtures, inputs, grants and expected outcomes for a new
executor. The [differential tests](../contrib/sql-ext/tests/backend_parity.rs)
execute the same loaded object with all three backends, including NULLs,
empty groups, integer extremes, stateful decoding, reordered output,
repeated calls and denied runs.

```sh
cargo test --release --locked -p loom-sql --features jit,duckdb
```

## Build a device package

Run these commands from the repository root on the development machine.

```sh
rustup target add aarch64-unknown-linux-musl
bash scripts/program-distribution.sh
```

The [script](../scripts/program-distribution.sh) builds the CLI and the
device binary separately. It checks the device dependency tree, recompiles
the examples, compares the versioned fixtures and packages the runtime,
four programs, three sample files and SHA-256 checksums.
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
   Programs are capped at 64 KiB and decoders at 4,194,304 rows and 64 MiB
   of input. This i32 example therefore accepts at most 16 MiB. The
   [execution limits](../contrib/sql-ext/src/lib.rs) also bound materialized
   results, joins, groups and sorts. A successful load cannot guarantee
   that every input fits those limits. Errors produce no result rows.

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
