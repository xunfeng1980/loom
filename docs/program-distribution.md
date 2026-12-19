# Compile once, inspect on ARM64, execute on native hosts

A developer writes [analyze.sql](../assets/program-distribution/analyze.sql).
The portable artifact contains the decoder, filter, projection and aggregates,
but no host path, grant, backend choice or resource-limit override. The same
canonical plan can be inspected by the small ARM64 runtime and executed by a
host with LLVM JIT or an explicitly selected DuckDB adapter.

## Try it on the development machine

From the repository root, build the developer CLI with LLVM enabled and compile
SQL without passing data. Choose a fresh output path; the compiler refuses to
overwrite an existing file.

```sh
cargo build --locked --release -p loom-cli --features jit
export PATH="$PWD/target/release:$PATH"
cd assets/program-distribution
loom compile analyze.sql -o analyze.substrait
loom run analyze.substrait --input sensor.bin
loom run analyze.substrait --input sensor2.bin
```

`input_i32le` exposes one signed 32-bit little-endian column, `value`. The query
keeps readings of at least 20. The CLI returns a JSON object with `columns` and
`rows`.

| File | samples | low | high | total | mean |
| --- | ---: | ---: | ---: | ---: | ---: |
| [sensor.bin](../assets/program-distribution/sensor.bin) | 3 | 20 | 31 | 75 | 25.0 |
| [sensor2.bin](../assets/program-distribution/sensor2.bin) | 4 | 21 | 50 | 132 | 33.0 |

## Compile a Kaitai Struct schema

[Sensor.ksy](../assets/program-distribution/sensor.ksy) describes a sequence of
signed 32-bit little-endian temperatures. Compile it without data and use a
fresh destination.

```sh
loom=target/release/loom
work=$(mktemp -d)
"$loom" compile assets/program-distribution/sensor.ksy -o "$work/temperature.substrait"
"$loom" inspect "$work/temperature.substrait"
"$loom" run "$work/temperature.substrait" --allow decode --input assets/program-distribution/sensor.bin
```

The plan returns `{"columns":["temperature"],"rows":[[-5],[18],[20],[24],[31]]}`.
Use the same schema as a SQL table with `--schema`:

```sh
examples=assets/program-distribution
"$loom" compile "$examples/kaitai/analyze.sql" --schema "$examples/sensor.ksy" -o "$work/combined.substrait"
"$loom" run "$work/combined.substrait" --input "$examples/sensor.bin" --backend jit
"$loom" run "$work/combined.substrait" --input "$examples/sensor2.bin" --backend jit
```

The results are `[[3,25.0,31]]` and `[[4,33.0,50]]`. More complex layouts can
still be compiled and inspected. Execution requires support for the concrete
layout and query; otherwise the run returns `backend_unavailable`.

## Check host permissions and data errors

`loom inspect` reports the verified input contract, required capabilities,
exact function signatures, possible failures and nullable output fields. It
runs without an input buffer or database and never grants permissions.

The `backends` object lists `jit`, `duckdb` and `duckdb-native` for this build.
Each `status` is `supported`, `disabled` (excluded from this build),
`unsupported` (this plan cannot run there) or `error` (preflight failed). There
is no Interpreter capability. For programs with a decoder, supported backends
report `max_input_rows`. These checks use the plan alone; they do not open the
input, probe DuckDB or compile native code.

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

The [host policy](../contrib/sql-ext/src/distribution/policy.rs) is rechecked on
every call. Keep file paths, backend choice, executables, grants and limits
under host control. `--allow none` drops all portable capabilities;
`--allow-functions` restricts exact Substrait signatures. `--on-error reject`
refuses potentially fallible programs and `--reject-nullable` requires a
non-nullable result schema. Compile-time policy choices do not alter the plan.

Embedded Rust hosts use `Program::requirements()`, `Program::fallibility()` and
`Program::run_authorized(input, backend, &limits, &policy)`.
`HostPolicy::default()` grants no capabilities. Authorization errors can be
downcast to `PolicyDenial`.

## Choose an executor on the development machine

Set `DUCKDB_CLI` to a trusted DuckDB executable or install `duckdb` on the host
search path for the CLI adapter. The integration suite uses DuckDB 1.5.3.

```sh
plan=contrib/sql-ext/tests/fixtures/analyze.substrait
input=assets/program-distribution/sensor.bin
for backend in jit duckdb; do
  target/release/loom run "$plan" --input "$input" --backend "$backend"
done
```

Both produce `[[3,20,31,75,25.0]]`. The default `auto` accepts only a supported
JIT plan. It never selects an Interpreter or a host database as a fallback. An
explicit backend must execute the requested plan or return an error. The CLI
checks policy and backend support before opening the input file.

| Executor | Portable execution boundary |
| --- | --- |
| `auto`, `jit` | LLVM integer and boolean pipelines, simple integer streams, supported signed deltas, fixed integer records, length-prefixed payloads with integer fields, and global integer aggregates. AVG accepts an exact i32 to DOUBLE conversion. Non-identity aggregate output mappings are rejected. Unsupported automatic execution returns `backend_unavailable`. |
| `duckdb` | Explicit host adapter for a direct decoded scan in input order or a single global aggregate with simple comparisons and field projections. Up to 1,024 decoded i32 values or literal integer rows. No joins, grouped results, arbitrary expressions or free-form result names. |
| `duckdb-native` | Explicit in-process DuckDB table function for fixed integer records and simple integer streams. Column projections, integer comparisons and a single global aggregate. |

The `duckdb` adapter passes verified integers as a generated `VALUES` relation
to a fresh safe-mode in-memory DuckDB CLI process. It receives no source path.
The native adapter uses a private in-process database. These host adapters are
explicit choices; the DuckDB extension's execution provider has its own
JIT-or-DuckDB-native provider behavior.

The shared execution gate checks the buffer grant and minimum scan cost on every
invocation. It checks the selected backend, result schema, cell count and
minimum result bytes before returning rows. Each executor accounts for retained
data and can refuse a tighter budget. Logical budgets do not cap process RSS,
LLVM compilation or database internals.

The [differential tests](../contrib/sql-ext/tests/backend_parity.rs) execute the
same loaded object with JIT and DuckDB. Native DuckDB tests also compare fixed
records with JIT when both features are enabled.

```sh
cargo test --release --locked -p loom-sql --features jit,duckdb
cargo test --release --locked -p loom-sql --features jit,duckdb-native --test duckdb_native
```

## Run fixed records on native backends

The [example layout](../assets/program-distribution/kaitai/fixed.ksy) packs a
signed timestamp, unsigned device ID, signed temperature and unsigned humidity
into 16 bytes. Set `DUCKDB_LIBRARY` to the absolute path of a trusted DuckDB
1.5.3 C library for the native adapter.

```sh
cargo build --release --locked -p loom-cli --features jit,duckdb-native
loom=target/release/loom
s=assets/program-distribution/kaitai
work=$(mktemp -d)
"$loom" compile "$s/analyze.sql" --schema "$s/fixed.ksy" -o "$work/fixed.substrait"
"$loom" inspect "$work/fixed.substrait"
for backend in jit duckdb-native; do
  "$loom" run "$work/fixed.substrait" --input "$s/fixed.bin" --backend "$backend" --max-steps 60
done
```

Each returns `[[3,25.0,31]]`. Each record costs 12 steps. LLVM fuses fixed reads,
field checks and supported SQL operators. DuckDB native registers a table
function in a private single-threaded in-memory database and checks unselected
constraints as well as selected fields.

The [benchmark](../contrib/sql-ext/examples/fixed_records.rs) compares LLVM,
DuckDB native and a hand-written Rust loop.

```sh
cargo run --release --locked -p loom-sql --example fixed_records --features jit,duckdb-native
cargo run --release --locked -p loom-sql --example fixed_records --features duckdb-native
```

## Stream files and pipes

JIT streaming supports fixed and variable record layouts with a supported
global aggregate. It publishes one result after successful EOF and preserves
source order for AVG. Row windows are not supported; `--window-rows` returns
`backend_unavailable` instead of selecting another executor.

```sh
cargo build --locked --release -p loom-cli --features jit
loom=target/release/loom
s=assets/program-distribution/kaitai
plan=conformance/v1/plans/variable.substrait
"$loom" inspect "$plan"
"$loom" run "$plan" --input "$s/variable.bin" --backend jit --stream --chunk-bytes 3 --max-steps 80
```

The result is `[[3,67.0,150]]`. Chunks may end inside fields. The decoder
retains incomplete data and carries state across reads. An incomplete final
record, execution error, I/O error or exhausted budget publishes no result.
DuckDB adapters require a complete input buffer.

The versioned NDJSON output remains available for this windowless stream:

```sh
"$loom" run "$plan" --input - --backend jit --stream \
  --output-format windows-v1 < "$s/variable.bin"
```

It emits one `window` with `"backend":"jit"`, `window_id=0`, `first=0` and
`last` equal to the decoded source-row count, followed by one `end` with
`window_count=1`. A later failure emits an `error` instead of `end`; a log with
neither terminal event is incomplete.

- `--stream`, `--input -` or any stream option enables incremental I/O.
- `--chunk-bytes` defaults to 64 KiB and accepts up to 16 MiB.
- `--max-record-bytes` defaults to 1 MiB and accepts up to 64 MiB.
- `--max-input-bytes` defaults to 64 MiB per session. SQL limits accumulate
  across the session.
- `loom inspect` reports JIT streaming support separately from buffered
  support. `streaming.window_rows` is false.

Rust callers open a session with
`Program::stream(backend, &limits, &policy, options)` and use `read_from`, or
successive `push` calls followed by `finish`. Event-aware callers use
`push_events`, `finish_events` or `read_from_events`. A failed session is
poisoned and cannot resume.

Run the large-input check after a release JIT build:

```sh
python3 scripts/stream-input.py
```

## Build an inspect-only device package

```sh
rustup target add aarch64-unknown-linux-musl
bash scripts/program-distribution.sh
```

The [script](../scripts/program-distribution.sh) keeps frontend and LLVM
features out of the device build, recompiles the examples, compares versioned
fixtures and packages the runtime, plans, samples and checksums.

```sh
tar -xzf loom-aarch64-linux.tar.gz
sha256sum --check SHA256SUMS
./loom inspect analyze.substrait
./loom inspect packets.substrait
```

The device runtime needs no SQL or YAML parser, Python, DuckDB, LLVM, shared
libraries or compiler. It validates and inspects portable artifacts. It has no
relation execution backend, so `run` returns `backend_unavailable`; policy and
input-binding errors that precede backend preflight retain their normal order.
Use a native host with JIT or an explicitly selected host adapter to execute.

To build the runtime alone:

```sh
CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld \
  cargo rustc --locked --release --target aarch64-unknown-linux-musl \
  -p loom-sql --no-default-features --features portable --bin loom-runtime \
  -- -C strip=symbols
```

## What the runtime checks

1. **Load.** Compiler and device load the same canonical Substrait 0.110.0 Plan
   with producer tag `loom-program/1`. Structure, types, functions, decoder and
   closed-profile semantics are checked before opening data.
2. **Bind.** The caller supplies a regular file for DecodeInput or RecordInput.
   Plans cannot choose paths or network requests. Record sizes, repetition,
   progress and expressions are checked against each buffer.
3. **Preflight and execute.** Host policy, input binding and backend support are
   separate stages. JIT preflight and structural/type validation remain intact.
   Programs are capped at 64 KiB and decoders have documented row and byte
   limits. Successful native execution applies fresh cumulative limits and
   publishes buffered rows only on success. Unsupported execution returns
   `backend_unavailable` without trying another engine.

## Reuse a program in a Rust host

```rust
use loom_sql::{distribution::Program, Backend};

let program = Program::load(&plan_bytes)?;
let prepared = program.prepare(Backend::Auto)?;
for bytes in inputs {
    let result = prepared.run_authorized(Some(bytes), &limits, &policy)?;
    consume(result);
}
```

`Auto` selects JIT when supported and otherwise returns `backend_unavailable`.
`Program::run` uses the same automatic rule. `Backend::Interpreter` remains only
as a source/ABI compatibility tag and is always rejected. The prepared view
borrows the program and reuses backend checks and any lowered JIT kernel. Every
authorized call rechecks policy and limits with fresh input and decoder state.

Existing `DecodeScan` files stay bound to a specific length and digest. DuckDB's
file binder rejects the portable input extension. Use `loom verify-plan FILE
--stage validate` for shared structural validation.
