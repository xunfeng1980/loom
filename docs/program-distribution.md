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

## Build a device package

Run these commands from the repository root on the development machine.

```sh
rustup target add aarch64-unknown-linux-musl
bash scripts/program-distribution.sh
```

The [script](../scripts/program-distribution.sh) builds the CLI and the
device binary separately. It checks the device dependency tree, recompiles
the example, compares the resulting bytes with the versioned fixture and
packages the runtime, program, two sample files and SHA-256 checksums.
Copy `target/program-demo/loom-aarch64-linux.tar.gz` to the device and
extract it into an empty directory.

```sh
tar -xzf loom-aarch64-linux.tar.gz
sha256sum --check SHA256SUMS
./loom run analyze.substrait --input sensor.bin
./loom run analyze.substrait --input sensor2.bin
```

The runtime uses a bounded interpreter. The device needs no SQL parser,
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
   [DecodeInput](../crates/loom-substrait-scan/scan.proto). The plan cannot
   choose a path or initiate network requests. The verifier derives the
   first record width and subsequent stride from the decoder instructions.
   The runtime checks exact consumption and derives the row count for each
   buffer. An empty file or a partial record fails.
3. **Execute.** The interpreter enforces arithmetic and resource checks.
   Programs are capped at 64 KiB and decoders at 4,194,304 rows and 64 MiB
   of input. This i32 example therefore accepts at most 16 MiB. The
   [execution limits](../contrib/sql-ext/src/lib.rs) also bound materialized
   results, joins, groups and sorts. A successful load cannot guarantee
   that every input fits those limits. Errors produce no result rows.

The profile supports the [standalone SQL subset](../contrib/sql-ext/README.md),
including the [stateful FooZip decoder](../contrib/sql-ext/examples/foozip.sql).
Embedded callers can load `loom_sql::distribution::Program` once and call
`run` with multiple buffers. Each CLI invocation loads the plan afresh.

Existing `DecodeScan` files stay bound to a specific length and digest.
DuckDB rejects the portable input extension. Use `loom verify-plan FILE
--stage validate` for the shared structural check. The default
`verify-plan` command also checks DuckDB capabilities.

The package checksums detect accidental corruption. Publisher identity,
authenticity of sensor data and the business meaning of a query require
separate checks. Distribute the binary and plans through a trusted channel.
