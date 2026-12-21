# Compile and distribute an L2S1 program

A developer writes [analyze.sql](../assets/program-distribution/analyze.sql).
The compiler emits one canonical Substrait 0.110.0 Plan with producer
`substrait-l2core/1`. The plan contains the typed input, filter, projection and
aggregates, but no host path, grant, backend choice or resource-limit override.
`loom-runtime` validates that same plan for inspection and execution.

## Try it on the development machine

From the repository root, build the developer CLI with LLVM enabled and compile
SQL without passing data. Choose a fresh output path; the compiler refuses to
overwrite an existing file.

```sh
cargo build --locked --release -p loom-cli --features jit
export PATH="$PWD/target/release:$PATH"
cd assets/program-distribution
loom compile analyze.sql -o analyze.substrait
loom inspect analyze.substrait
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

## Standalone runtime

Build the target host separately from the compiler. It needs the native LLVM
runtime libraries. Its normal dependencies exclude the SQL and YAML parsers,
Python and DuckDB. Transfer the plan bytes unchanged and bind a local input
for each invocation. From the repository root, try the committed sensor plan.

```sh
cargo build --locked --release -p loom-runner --features jit
runtime=target/release/loom-runtime
plan=conformance/v1/plans/sensor.substrait
"$runtime" inspect "$plan"
"$runtime" verify "$plan" --input assets/program-distribution/sensor.bin
"$runtime" run "$plan" --input assets/program-distribution/sensor.bin
"$runtime" run "$plan" --input assets/program-distribution/sensor2.bin
python3 scripts/portable-runtime.py
```

The last command is a test harness. It compares successful results, rejections
and budgets against frozen expectations. The [platform workflow](../.github/workflows/runtime-portability.yml)
compares the evidence on ARM64 macOS, ARM64 Linux and x86-64 Linux.

## Read a file with its plan

Ship the original file and a small Substrait plan. The standalone host needs
LLVM and the supported physical operations. Format producers stay on the
development machine.

```sh
runtime=target/release/loom-runtime
"$runtime" read assets/data.parquet
"$runtime" inspect assets/data.parquet.substrait
"$runtime" verify assets/data.parquet.substrait --input assets/data.parquet
"$runtime" run assets/foozip/foozip.substrait --input assets/foozip/sample.bin
"$runtime" run assets/foozip/filtered-total.substrait --input assets/foozip/sample.bin
```

The first command reads the five-row fixture with nulls and UTF-8 text.
The last two return `[[100],[103],[105],[109]]` and `[[214]]`.
`read FILE` is shorthand for `run FILE.substrait --input FILE`. It appends the
suffix to the entire name and never searches another location or generates
a plan. Use explicit `run` for other names, including
`FILE.fixed-width.substrait`, or for standard input via `--input -`.

| Plan | Data contract |
| --- | --- |
| Portable L2S1 anonymous input | Reusable with matching input layouts. No file digest is implied by a sibling name. |
| File-bound DecodeScan | A verified integer fold with a size and BLAKE3 pin. Supported relational operations above the fold run in the same JIT plan. |
| File-bound IndexedScan or FixedWidthScan | One file with plain contiguous scalar spans. Supports I32, I64, F32 and F64, plus nullable fields and UTF-8 for indexed reads, subject to RecordInput limits. |

`inspect` reports the original plan hash and, for a pinned file, the physical
type URL and `file_binding`. `verify` checks policy, binding shape and JIT support
without opening the data. Execution checks the actual bytes before decoding.
The digest detects a different file. Authenticate the plan separately if its
publisher matters.

File-bound reads are buffered. The default file budget is 64 MiB. The host
also charges staging against scratch for indexed and fixed-width scans.
Staging is capped at 64 MiB and 4,194,304 rows. Streaming, snapshot directories,
list-valued columns such as embedding matrices, binary fields, split values
and FSST spans are outside this path. Unsupported shapes fail without switching
to another engine.

## Stream files and pipes

```sh
target/release/loom-runtime run conformance/v1/plans/packets.substrait \
  --input - --stream --chunk-bytes 1 < assets/program-distribution/kaitai/packets.bin
```

This returns `[[3,25.0,31]]`. A supported global aggregate can resume a partial
header or record across chunks and emits a result only after a successful EOF.
The host bounds the total input, pending record, steps, scratch and output.
Even skipped byte fields count toward the cumulative decoding budget.
Full-row queries, row windows and layouts requiring the total length cannot
use this path. Inspect `anonymous_input_access` and request streaming explicitly.
Unsupported streaming fails before opening a file.

Long-lived Rust hosts share up to 16 compiled kernels per process, keyed by
the exact lowered LLVM IR. Concurrent cold callers for a resident entry share
compilation. Each invocation binds its own grants, data and limits. Separate
CLI invocations and [local compute node workers](compute-node.md) start cold.

## Compile a Kaitai Struct schema

[Sensor.ksy](../assets/program-distribution/sensor.ksy) describes a sequence of
signed 32-bit little-endian temperatures. Compile it without data and use a
fresh destination.

```sh
loom=target/release/loom
work=$(mktemp -d)
"$loom" compile assets/program-distribution/sensor.ksy -o "$work/temperature.substrait"
"$loom" inspect "$work/temperature.substrait"
"$loom" run "$work/temperature.substrait" --input assets/program-distribution/sensor.bin
```

The plan returns `{"columns":["temperature"],"rows":[[-5],[18],[20],[24],[31]]}`.
Use the same schema as a SQL table with `--schema`:

```sh
examples=assets/program-distribution
"$loom" compile "$examples/kaitai/analyze.sql" --schema "$examples/sensor.ksy" -o "$work/combined.substrait"
"$loom" run "$work/combined.substrait" --input "$examples/sensor.bin"
"$loom" run "$work/combined.substrait" --input "$examples/sensor2.bin"
```

The results are `[[3,25.0,31]]` and `[[4,33.0,50]]`. More complex layouts can
be compiled and inspected. Execution requires JIT support for the concrete
layout and query; otherwise the run returns `backend_unavailable`.

## Inspect and apply host limits

`loom inspect` reports the profile, plan hash, output columns, requirements,
fallibility and static bounds. It runs without an input buffer or database and
never grants permissions.

`loom run` accepts these host-owned limits:

- `--max-input-bytes N` bounds the anonymous input buffer.
- `--max-steps N` bounds verified decoder and relational work.
- `--max-cells N` bounds published result cells.
- `--max-bytes N` bounds materialized output bytes.

Validation and input binding happen before execution. Buffered execution emits
no rows on failure. An unsupported plan returns `backend_unavailable` without
trying another executor.

## What the runtime checks

1. **Load.** The plan must be canonical Substrait 0.110.0 with producer
   `substrait-l2core/1`. `loom-runtime` checks structure, types, functions,
   the registered physical input and L2S1 semantics before opening data.
2. **Bind.** The caller supplies a regular file or standard input for an
   anonymous `RecordInput` or `DecodeInput` extension table. Plans cannot choose
   paths or network requests. Record sizes, repetition, progress and expressions
   are checked against each buffer.
3. **Execute.** JIT preflight preserves structural and type validation. Fresh
   cumulative limits apply to every run. Unsupported execution returns
   `backend_unavailable`; explicit host delegation is configured outside the
   plan and is never a runtime retry.

## Reuse a program in a Rust host

```rust
use loom_runtime::{HostCatalog, Program, RunLimits};

let program = Program::load(&plan_bytes)?;
for bytes in inputs {
    let catalog = HostCatalog::new().with_input(bytes);
    let rows = program.run(&catalog, &RunLimits::default())?;
    consume(rows);
}
```

Each call binds fresh host-owned input and limits. Named tables and local files
use their corresponding explicit `HostCatalog` entries. See
[the CLI contract](cli.md) and [Kaitai producer](kaitai.md) for supported input
forms.

The versioned [L2S1 conformance corpus](../conformance/v1/cases.json) provides
canonical plans, anonymous input bytes, resource limits and expected outcomes.
Its rebuild script uses the same SQL and Kaitai producers as the CLI.
