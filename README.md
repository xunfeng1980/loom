**English** | [Chinese](README-zh.md)

<p align="center">
  <img src="assets/loom-logo-minimal.svg" width="180" alt="Loom logo">
</p>

# Loom — Verified execution for Substrait expressions and physical reads

Loom lets producers ship a bounded decoder alongside data, an idea inspired by
[AnyBlox](https://gienieczko.com/anyblox-paper). Its DuckDB extension can read
selected Parquet, Lance and SafeTensors layouts and apply a scalar expression
to a column. Its CLI can run a decoder independently. Both use **Substrait
0.110.0 Protobuf** for interchange.

| Use | Protobuf message | Example |
| --- | --- | --- |
| Decode bounded input bytes | `Plan` with `loom.physical.v1.Kernel` | [CLI](#run-a-decoder-with-the-standalone-cli), fixed-width file scans |
| Project selected byte ranges | `Plan` with `loom.physical.v1.IndexedScan` | [Lance snapshots and FSST](docs/duckdb-ai.md) |
| Project contiguous columns | `Plan` with `loom.scan.v1.FixedWidthScan` | [SafeTensors](docs/duckdb-safetensors.md) |
| Run a bounded integer decoder with LLVM | `Plan` with `loom.scan.v1.DecodeScan` | [FooZip](docs/duckdb-foozip.md) |
| Compute over a nullable integer column | `ExtendedExpression` | [DuckDB UDF](docs/duckdb-udf.md) and [HTTP registration](docs/duckdb-serve.md) |

See the [wire format and producer guide](docs/substrait.md) for schema and file binding details.

**Breaking change.** Regenerate old L2IR and LIX1 artifacts from the original
source or dataset. Renaming `.loomsidecar` files will not convert their contents.
Rebuild both producer and consumer. For scalar functions, regenerate the
examples with `uv run scripts/substrait-udf.py` or supply a supported
`ExtendedExpression`. The SQL entry point determines the expected message.

## Run a decoder with the standalone CLI

Build from the repository root. The caller selects the decoder with `--ir`,
chooses the input operation with `--op`, and grants access to the first N bytes
with `--allow-bytes N`. Output is JSON lines. No DuckDB, curl or sidecar is required.

```sh
cargo build --release --locked -p loom-cli
target/release/loom convert assets/http-status.ron target/http-status.substrait
target/release/loom run --ir target/http-status.substrait --op text 'HTTP/1.1 404 Not Found' --allow-bytes 12
# {"status_code":"404"}
target/release/loom run --ir target/http-status.substrait --op http-status https://www.baidu.com/ --allow-bytes 12
target/release/loom convert assets/int32-pair.ron target/int32-pair.substrait
target/release/loom run --ir target/int32-pair.substrait --op hex 2a000000f9ffffff --allow-bytes 8
# {"value":42}
# {"value":-7}
```

| Operation | Input available to the IR |
|---|---|
| `stdin` (default) or `file PATH` | Raw bytes from stdin or a file |
| `text STRING` or `hex HEX` | UTF-8 text or decoded hexadecimal bytes |
| `http-status URL` | HEAD response version and status normalized to 12 bytes, e.g. `HTTP/1.1 404` |
| `http-get URL` | GET response body for 2xx responses. Other statuses fail. |

Use `.substrait` for an unbound Kernel plan. The CLI also accepts `.ron` as
a local authoring syntax. The positional program and `--input PATH` still
work. Agents can pipe a plan into `--ir -` when another operation supplies
the data. Add `--dry-run` to verify the IR, the grant and any known input length.
It reports the IR hash and required prefix without opening the data file or
making a request. Actual source availability is checked at execution time.

```sh
target/release/loom run --ir - --op http-status https://www.baidu.com/ --allow-bytes 12 --dry-run < target/http-status.substrait
```

The host should choose the file, URL and grant independently. HTTP(S) requests
use a ten-second timeout and never follow redirects. The grant limits the bytes
visible to the IR. Network traffic can exceed it.

The status example extracts three bytes at offset 9. Moving
the read to offset 10 fails verification. Widening the slice to 13 bytes
exceeds the host grant. Offset 0 is in bounds and returns `HTT`, so the caller
still needs to validate HTTP semantics. The prefix grant covers one data
source. Process isolation and resource quotas remain the host's responsibility.

## Query orders over MCP

The [standalone Rust MCP server](crates/loom-mcp/README.md) exposes
`loom.capabilities`, `loom.verify` and `loom.execute` over stdio. The
[HTTP example](scripts/mcp-http.py) reads one order status without DuckDB.
The [live registry example](scripts/mcp-registry.py) registers order and inventory
lookups over a separate local HTTP interface and revokes them during a session.
The optional DuckDB adapter uses `loom_scan` to return approved totals for
a host-selected Parquet or Lance file. The [26-case test](scripts/mcp-orders.py) checks
both formats with an independent MCP client. No Docker is required.

## Sensor report experiment

An agent supplies a [plan](assets/sensor-report/task.json) and
a Kernel plan compiled from the [detector source](assets/sensor-report/detect.ron). The host supplies a separate
[policy](assets/sensor-report/policy.json). Read two signed integers, check
whether either is negative, and send only the approved status to a loopback
monitor. Run the 25 cases with Python 3.10+ and the Rust CLI.

```sh
cargo build --release --locked -p loom-cli
target/release/loom convert assets/sensor-report/detect.ron assets/sensor-report/detect.substrait
target/release/loom verify --plan assets/sensor-report/task.json --policy assets/sensor-report/policy.json
python3 scripts/sensor-report.py --json target/sensor-audit.json
```

This experiment supports one three-step workflow. The host must control
the policy and restrict the agent's other access to files, commands and
the network. See [execution, audit fields and limits](assets/sensor-report/README.md).

## How file plans work

A file plan contains one root `ReadRel` with the output schema in
`base_schema`. The `extension_table.detail` field is a Protobuf `Any` with a
typed [physical](crates/loom-ir-core/physical.proto) or
[scan](crates/loom-substrait-scan/scan.proto) message. A consumer needs the
corresponding extension implementation to execute it. Loom accepts a limited
read profile and performs its own program and input checks.

- A bound `Kernel` or `IndexedScan` includes `loom.physical.v1.Bindings` in
  `Plan.advanced_extensions.enhancement`. These associate input ranges and
  their hashes with the unbound plan's identity. The compact `FixedWidthScan`
  and `DecodeScan` messages carry their own input size and digest.
- DuckDB finds `data.parquet.substrait` beside `data.parquet`. The original
  data stays unchanged. A pinned Lance snapshot uses `points.lance.v1.substrait`.
  An explicit plan path, as in `loom_scan('data.parquet', substrait := 'p.substrait')`,
  selects that plan. Invalid plans fail the query.
- The development-only embedded Parquet path stores the bound plan in
  `loom.sidecar.v1` metadata. Other readers can ignore it.

## Read Parquet and Lance data files in DuckDB

Run from the repository root with Rust, CMake, a C++17 compiler and DuckDB CLI
v1.5.3. The script builds and loads the extension, writes 10,000 temporary rows,
compares every value and row position against DuckDB, checks a filtered aggregate
and verifies that missing, stale and corrupt sidecars raise SQL errors even
under `COUNT(*)`. Use `read_parquet` explicitly for native fallback.

```bash
DUCKDB_CLI=/path/to/duckdb bash scripts/duckdb-physical.sh
```

On Linux (x86-64 and ARM64), CMake downloads DuckDB v1.5.3's static libraries
from GitHub on the first build and verifies their SHA-256 digest. The extension
links them privately and runs without a separate `libduckdb.so`. For offline
builds, configure `contrib/duckdb-ext/build` first with
`-DFETCHCONTENT_SOURCE_DIR_DUCKDB_STATIC_LIBS=/absolute/path/to/extracted-archives`
using the matching `static-libs-linux-amd64.zip` or `static-libs-linux-arm64.zip`.

Use the built tools with your own file. Generation writes or replaces the adjacent
`values.parquet.substrait` and leaves the original file unchanged.

```bash
target/release/loom sidecar generate values.parquet
duckdb -unsigned -c "
LOAD '$(pwd)/contrib/duckdb-ext/build/loom.duckdb_extension';
SELECT * FROM loom_scan('values.parquet') LIMIT 5;"
```

The same commands accept a standalone `values.lance` data file. Use one
`loom_scan` extension for both formats. The [file version test](docs/duckdb-file-versions.md)
compares nine files against their native readers and includes an older reader
that cannot load the tested Lance 2.1 and 2.2 files.

- Parquet supports multiple row groups and uncompressed V1/V2 PLAIN pages
  without dictionaries. Lance supports selected 2.0, 2.1 and 2.2 layouts.
- Both support nullable signed 32/64-bit integers, floats of either width,
  UTF-8, binary and fixed-size numeric vectors. The current reader also
  decodes Lance FSST text and binary pages tested on 2.1 and 2.2.
- Pass a Lance dataset directory to honor deletions and fragment order.
  Use `--version 1` at generation and `version=1` in SQL to pin a snapshot.
  See [setup and layout coverage](docs/duckdb-ai.md) for the offline PyLance
  dependency and the distinction between Kernel and IndexedScan plans.

Generation reads the original file offline and writes an adjacent sidecar.
At bind, the extension verifies the IR and streams through all byte ranges
to check their BLAKE3 hashes. Execution reads projected columns in parallel.
Keep the local files immutable during use.

## Query SafeTensors with the same DuckDB extension

Choose a tensor and write a Substrait extension table next to the checkpoint.
Load the current Loom DuckDB extension and pass the plan explicitly.

```sh
target/release/loom sidecar generate model.safetensors --tensor embeddings.word_embeddings.weight --format fixed-width
```

```sql
SELECT * FROM loom_scan('model.safetensors', substrait := 'model.safetensors.fixed-width.substrait') LIMIT 1;
```

For MiniLM this projects one of 104 tensors as 30,522 rows of `FLOAT[384]`.
Omit both `--format fixed-width` and the SQL option to generate and
auto-discover an `IndexedScan` in `model.safetensors.substrait`.
The [worked example](docs/duckdb-safetensors.md) includes model download,
SQL nearest neighbors and SDK byte checks for both plans.

## Load a new decoder after DuckDB starts

The LLVM build of `loom_scan` accepts a bounded integer stream program in
a Substrait extension table. In the [FooZip experiment](docs/duckdb-foozip.md),
one process loads the extension before the producer writes the input and
three plans. Switching the plan changes how the same seven bytes decode.

```sql
SELECT * FROM loom_scan('assets/foozip/sample.bin', substrait := 'assets/foozip/foozip.substrait');
```

## Apply an IR function to a DuckDB column

After loading the extension, use `loom_apply('assets/udf/double.substrait', amount)`
on any `BIGINT` column. DuckDB binds the verified program once and executes it
on vectors. The optional `loom_apply_jit` compiles the same IR into one
checked loop using LLVM ORC. Both require a binary Substrait 0.110.0
`ExtendedExpression`, for example
`loom_apply_jit('assets/udf/clip.substrait', amount)`.
See the [scalar UDF example and C++ comparison](docs/duckdb-udf.md)
for build instructions, supported operations and benchmark commands.

## Serve a verified function from DuckDB

Run `CALL loom_register('score', 'assets/udf/clip.substrait');` followed by
`CALL loom_serve('127.0.0.1', 8080);` in a persistent DuckDB session.
The [HTTP example](docs/duckdb-serve.md) uses the returned token to send
integer batches, inspect call counts and stop the listener.

## Handwritten IR demo

The separate example below runs a constant program to demonstrate Arrow output.
The bundled `assets/data.parquet` uses compression and dictionary encoding,
outside the physical generator's supported subset.

### 1. Build

```bash
cargo build --release -p loom-cli
```

### 2. Inspect the example Decode IR

```bash
cat assets/quickstart.ron
```

This program writes five rows of six constants, including `out_id = 42`.
Edit `assets/quickstart.ron` or write your own.

### 3. Convert and verify

```bash
cargo run --release -p loom-cli -- convert assets/quickstart.ron assets/quickstart.substrait
cargo run --release -p loom-cli -- verify-l2core assets/quickstart.substrait
```

`verify-l2core` exits nonzero on malformed or rejected IR and reports the
reason on stderr. The verifier accounts for loop iterations in the step and
output event limits. A cursor starts at zero and advances by the positive
constant in `cursor + stride`.

### 4. Bind the plan to the file

```bash
cargo run --release -p loom-cli -- sidecar embed-external assets/data.parquet assets/quickstart.substrait
```

Writes `assets/data.parquet.substrait`. The original `assets/data.parquet` is never touched.

### 5. Run the DuckDB extension

Build the extension from the repository root.

```bash
cmake -S contrib/duckdb-ext -B contrib/duckdb-ext/build -DCMAKE_BUILD_TYPE=Release
cmake --build contrib/duckdb-ext/build --parallel 2
```

Load the extension with DuckDB CLI v1.5.3.

```bash
duckdb -unsigned \
  -c "LOAD '$(pwd)/contrib/duckdb-ext/build/loom.duckdb_extension'; SELECT * FROM loom_scan('$(pwd)/assets/data.parquet');"
```

Run these queries to group and filter the six decoded columns.

```bash
duckdb -unsigned -c "
LOAD '$(pwd)/contrib/duckdb-ext/build/loom.duckdb_extension';

SELECT out_name, COUNT(*), MIN(out_id), MAX(out_count), AVG(out_score)
FROM loom_scan('$(pwd)/assets/data.parquet')
GROUP BY out_name
ORDER BY out_name;
"
```

```bash
duckdb -unsigned -c "
LOAD '$(pwd)/contrib/duckdb-ext/build/loom.duckdb_extension';

SELECT * FROM loom_scan('$(pwd)/assets/data.parquet')
WHERE out_ratio > 2.0 AND out_flag = true;
"
```

### 6. Run tests

```bash
cargo test --workspace
bash scripts/e2e-full.sh
```

## FFI Surface

The sidecar C ABI supports both Arrow output and direct vector scans.

```
loom_extract       → read sidecar (external file first, then embedded)
loom_verify        → semantic verification + BLAKE3 content hash
loom_verify_json   → structured facts/diagnostics JSON
loom_route         → 4-gate routing decision
loom_decode        → verified Arrow IPC output
loom_decode_carray → verified Arrow C Data Interface output
loom_scan_open     → verify a physical scan plan and expose its Arrow schema
loom_scan_read     → fill one fixed-width vector from a projected column
loom_scan_close    → release the plan and file descriptor
loom_index_open    → validate an indexed plan and bind its local inputs
loom_index_read    → return a projected Arrow column window
loom_index_close   → release the indexed plan and its files
loom_udf_compile   → verify a scalar program and emit bounded vector instructions
loom_free_cstr     → free returned strings
loom_free_bytes    → free returned byte buffers
```

## Correctness Model

The offline gates share [17 L2Core programs](crates/loom-ffi/tests/semantic_parity.rs).
The tests round-trip each program through a Substrait Kernel plan before
comparing the expected reads and acceptance decisions.

| Check | Evidence |
| --- | --- |
| Lean | Proofs for modeled reads, loop effects, typed append events and budgets. Separate proofs cover indexed ranges and FSST output bounds. |
| K Framework | 14 standalone cases plus the shared programs. The shared checks compare terminal status and the ordered read and append trace of accepted programs. |
| Rust | Verifier decisions and interpreter results on actual bytes. Ten indexed FSST examples compare the Rust validator and Arrow output with Lean. |
| DuckDB | SQL tests compare rows and types with native readers, including Lance snapshots and Parquet files. |

At query time Rust validates each plan against the bound files. Fixed-width
L2Core loops use `loom_scan_open`, richer indexed plans use `loom_index_open`,
and general L2Core examples use the interpreter. Lean and K run offline.
The proofs apply to the models. The Protobuf parser, Rust implementation,
native code, Arrow ABI and file-format readers remain outside that boundary.

See [semantics and reproduction](contrib/kloom/docs/SEMANTICS.md).

## Execution and trust boundaries

```text
Substrait Plan + local input                 ExtendedExpression + BIGINT
              │                                             │
   validate schema, extension,                    validate types, anchors,
   budgets and file bindings                       functions and limits
              │                                             │
    checked decoder or ranges                    bounded vector instructions
              │                                             │
   interpreter / scan / DecodeScan JIT           vector loop / scalar JIT
              └────────────────── DuckDB ───────────────────┘
```

The internal L2Core model and verifier handle Kernel programs. Other extensions
and scalar functions have their own validators. A host can use `loom_route`
to decide whether an integrated reader can handle a file. DuckDB's explicit
`loom_scan` reports validation failures. To use DuckDB's own Parquet reader,
call `read_parquet`.

BLAKE3 hashes detect changes to bound data. They do not authenticate the
producer or establish that a chosen decoder matches the intended format.
Use a trusted producer and keep inputs immutable during a scan.

## Repository Map

| Path | Purpose |
|------|---------|
| `crates/loom-ir-core` | Substrait Kernel and IndexedScan, internal L2Core model, verifier, file bindings and routing |
| `crates/loom-substrait-scan` | FixedWidthScan and DecodeScan extensions |
| `crates/loom-ffi` | C ABI, Rust interpreter, scan readers, scalar validation and lowering |
| `crates/loom-parquet-ingress` | Parquet adapter — sidecar extract/embed, decode IR auto-generation, chunk binding computation |
| `crates/loom-vortex-ingress` | Vortex adapter — ingress boundary for real Vortex files |
| `crates/loom-lance-ingress` | Lance adapter and offline file and snapshot layout discovery |
| `crates/loom-source-ingress` | Shared source-neutral contract types |
| `crates/loom-cli` | CLI — `run`, `verify-l2core`, `convert`, `sidecar` |
| `contrib/duckdb-ext` | C++ DuckDB extension (links `libloom_ffi.a`) |
| `contrib/kloom` | K framework spec-oracle for differential verification |

## Encodings

Raw, bitpack, frame-of-reference, dictionary, RLE, FSST, dict-over-FSST,
ALP Float32/Float64. L2Core IR supports Boolean, Int32, Int64, Float32,
Float64, Utf8.

## Decode runtime and JIT

For general Kernel programs, `loom_decode` runs the L2Core interpreter and
returns Arrow IPC. `loom_decode_carray` exports through the Arrow C Data Interface.
Fixed-width and indexed readers can project columns directly. The default
DuckDB build has no LLVM dependency.

Enable `LOOM_UDF_JIT` for `loom_apply_jit`, compiled HTTP functions and
`DecodeScan`. The separate Rust melior/LLVM backend is tested offline against
the interpreter. General Kernel plans still use the interpreter or a matching
fixed-width reader.
