**English** | [Chinese](README-zh.md)

<p align="center">
  <img src="assets/loom-logo-minimal.svg" width="180" alt="Loom logo">
</p>

# Loom — Decode IR for Self-Decoding Datasets

Loom is the **Decode IR** implementation predicted by the [AnyBlox](https://gienieczko.com/anyblox-paper) paper (VLDB 2025 Best Paper). It is a deliberately
non-Turing-complete, total-function language whose only possible output is
well-formed Apache Arrow.

Loom realizes the **self-decoding dataset** vision: bundle a verified, tiny
decoder with the data so any engine can read it without learning every source
format. The Decode IR is small enough to formally verify, total enough to
guarantee termination, and Arrow-shaped so host engines consume the result
without format-specific logic.

## Run L2Core with the standalone CLI

Build from the repository root. The caller selects the decoder with `--ir`,
chooses the input operation with `--op`, and grants access to the first N bytes
with `--allow-bytes N`. Output is JSON lines. No DuckDB, curl or sidecar is required.

```sh
cargo build --release --locked -p loom-cli
target/release/loom run --ir assets/http-status.ron --op text 'HTTP/1.1 404 Not Found' --allow-bytes 12
# {"status_code":"404"}
target/release/loom run --ir assets/http-status.ron --op http-status https://www.baidu.com/ --allow-bytes 12
target/release/loom run --ir assets/int32-pair.ron --op hex 2a000000f9ffffff --allow-bytes 8
# {"value":42}
# {"value":-7}
```

| Operation | Input available to the IR |
|---|---|
| `stdin` (default) or `file PATH` | Raw bytes from stdin or a file |
| `text STRING` or `hex HEX` | UTF-8 text or decoded hexadecimal bytes |
| `http-status URL` | HEAD response version and status normalized to 12 bytes, e.g. `HTTP/1.1 404` |
| `http-get URL` | GET response body for 2xx responses. Other statuses fail. |

The CLI accepts `.ron` and `.l2ir` files. The positional program and `--input PATH`
still work. Agents can pipe RON into `--ir -` when another operation supplies
the data. Add `--dry-run` to verify the IR, the grant and any known input length.
It reports the IR hash and required prefix without opening the data file or
making a request. Actual source availability is checked at execution time.

```sh
target/release/loom run --ir - --op http-status https://www.baidu.com/ --allow-bytes 12 --dry-run < assets/http-status.ron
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
[detector IR](assets/sensor-report/detect.ron). The host supplies a separate
[policy](assets/sensor-report/policy.json). Read two signed integers, check
whether either is negative, and send only the approved status to a loopback
monitor. Run the 25 cases with Python 3.10+ and the Rust CLI.

```sh
cargo build --release --locked -p loom-cli
target/release/loom verify --plan assets/sensor-report/task.json --policy assets/sensor-report/policy.json
python3 scripts/sensor-report.py --json target/sensor-audit.json
```

This experiment supports one three-step workflow. The host must control
the policy and restrict the agent's other access to files, commands and
the network. See [execution, audit fields and limits](assets/sensor-report/README.md).

## Integration Model: Sidecar Overlay

The sidecar is strippable metadata carried alongside host data:

- **External sidecar** (production): `data.parquet.loomsidecar` — never touches the original file
- **Embedded sidecar** (dev): `loom.sidecar.v1` KeyValue metadata in Parquet
- **Iceberg/Puffin** (planned): metadata references to external sidecar blobs

Engines that understand Loom take the verifiable-native fast path; engines that
don't keep reading with their own host-native reader.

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
`values.parquet.loomsidecar` and leaves the original file unchanged.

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
  dependency and the distinction between L2Core and indexed sidecars.

Generation reads the original file offline and writes an adjacent sidecar.
At bind, the extension verifies the IR and streams through all byte ranges
to check their BLAKE3 hashes. Execution reads projected columns in parallel.
Keep the local files immutable during use.

## Query SafeTensors with the same DuckDB extension

Choose a tensor and write a Substrait extension table next to the checkpoint.
Load the current Loom DuckDB extension and pass the plan explicitly.

```sh
target/release/loom sidecar generate model.safetensors --tensor embeddings.word_embeddings.weight --format substrait
```

```sql
SELECT * FROM loom_scan('model.safetensors', substrait := 'model.safetensors.substrait') LIMIT 1;
```

For MiniLM this projects one of 104 tensors as 30,522 rows of `FLOAT[384]`.
Omit both `--format substrait` and the SQL option for the original LIX1 path.
The [worked example](docs/duckdb-safetensors.md) includes model download,
SQL nearest neighbors, SDK byte checks and timings for both paths.

## Load a new decoder after DuckDB starts

The LLVM build of `loom_scan` accepts a bounded integer stream program in
a Substrait extension table. In the [FooZip experiment](docs/duckdb-foozip.md),
one process loads the extension before the producer writes the input and
three plans. Switching the plan changes how the same seven bytes decode.

```sql
SELECT * FROM loom_scan('assets/foozip/sample.bin', substrait := 'assets/foozip/foozip.substrait');
```

## Apply an IR function to a DuckDB column

After loading the extension, use `loom_apply('assets/udf/double.l2ir', amount)`
on any `BIGINT` column. DuckDB binds the verified program once and executes it
on vectors. The optional `loom_apply_jit` compiles the same IR into one
checked loop using LLVM ORC. Both accept a binary Substrait 0.110.0
`ExtendedExpression` directly, for example
`loom_apply_jit('assets/udf/clip.substrait', amount)`.
See the [scalar UDF example and C++ comparison](docs/duckdb-udf.md)
for build instructions, supported operations and benchmark commands.

## Serve a verified function from DuckDB

Run `CALL loom_register('score', 'assets/udf/clip.l2ir');` followed by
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

This is a 5-row program: for each row, append `Int32(42)` to the output.
Edit `assets/quickstart.ron` or write your own.

### 3. Convert and verify

```bash
cargo run --release -p loom-cli -- convert assets/quickstart.ron assets/quickstart.l2ir
cargo run --release -p loom-cli -- verify-l2core assets/quickstart.l2ir
```

`verify-l2core` exits nonzero on malformed or rejected IR and reports the
reason on stderr. The verifier accounts for loop iterations in the step and
output event limits. A cursor starts at zero and advances by the positive
constant in `cursor + stride`.

### 4. Embed as external sidecar

```bash
cargo run --release -p loom-cli -- sidecar embed-external assets/data.parquet assets/quickstart.l2ir
```

Writes `assets/data.parquet.loomsidecar`. The original `assets/data.parquet` is never touched.

### 5. Run the DuckDB extension

Build the extension:

```bash
cd contrib/duckdb-ext && mkdir -p build && cd build && cmake .. && make -j$(sysctl -n hw.logicalcpu) && cd ../../..
```

Load the extension with DuckDB CLI v1.5.3.

```bash
duckdb -unsigned \
  -c "LOAD '$(pwd)/contrib/duckdb-ext/build/loom.duckdb_extension'; SELECT * FROM loom_scan('$(pwd)/assets/data.parquet');"
```

The decoded data is real Arrow — any SQL works. Try complex queries:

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
Each job uses the same Rust AST, expected slice offsets and acceptance decisions.

| Check | Evidence |
| --- | --- |
| Lean | Proofs for modeled reads, loop effects, typed append events and budgets. Separate proofs cover indexed ranges and FSST output bounds. |
| K Framework | 14 standalone cases plus the shared programs. The shared checks compare terminal status and the ordered read and append trace of accepted programs. |
| Rust | Verifier decisions and interpreter results on actual bytes. Ten indexed FSST examples compare the Rust validator and Arrow output with Lean. |
| DuckDB | SQL tests compare rows and types with native readers, including Lance snapshots and Parquet files. |

At query time Rust validates each plan against the bound files. Fixed-width
L2Core loops use `loom_scan_open`, richer indexed plans use `loom_index_open`,
and general L2Core examples use the interpreter. Lean and K run offline.
The proofs apply to the models. The Rust implementation, native code,
Arrow ABI and file-format readers remain outside the proof boundary.

See [semantics and reproduction](contrib/kloom/docs/SEMANTICS.md).

## 4-Gate Routing

Every sidecar read passes through four fail-closed gates:

1. Engine integrated? → no → fallback
2. Sidecar present? → no → fallback
3. Content-hash match? → no → fallback
4. Encoding supported? → no → fallback
5. All pass → Loom-native decode

Content hashes use **BLAKE3-256** (`blake3:<hex>`) for tamper-resistant binding.

## End-to-End Flow

```
 ┌──────────────────────────────────────────────────────────────────────┐
 │                        DATA PRODUCER                                 │
 │                                                                      │
 │  Parquet / Lance / Vortex                        L2Core Decode IR    │
 │  ┌──────────────────┐                           ┌──────────────┐    │
 │  │  id  name  score │     loom sidecar          │ for i in 0..N │    │
 │  │   1  alice  0.5  │──── embed-external ──────→│   copy input  │    │
 │  │   2  bob    1.2  │                           │   → output    │    │
 │  └──────────────────┘                           └──────────────┘    │
 │         │                                              │             │
 │         │         data.parquet.loomsidecar             │             │
 │         └──────────────┬───────────────────────────────┘             │
 └────────────────────────┼────────────────────────────────────────────┘
                          │
               ship / distribute / Iceberg snapshot
                          │
 ┌────────────────────────┼────────────────────────────────────────────┐
 │                        │         DATA CONSUMER                       │
 │                        ▼                                             │
 │  ┌─────────────────────────────────────────────────────────────┐    │
 │  │                    loom-ffi (C ABI)                          │    │
 │  │                                                              │    │
 │  │  extract ──→ verify ──→ 4-gate route ──→ decode             │    │
 │  │     │           │         ┌───┴───┐           │              │    │
 │  │     │    verify_l2core    │ Loom  │ Host     │              │    │
 │  │     │    + kloom diff     │ native│ native   │              │    │
 │  │     │                     │ decode│ fallback │              │    │
 │  │     │                     └───┬───┴─────┬────┘              │    │
 │  │     │                         │         │                   │    │
 │  │     │                    interp/JIT   host reader           │    │
 │  └─────┼─────────────────────────┼─────────┼──────────────────┘    │
 │        │                         │         │                        │
 │        ▼                         ▼         ▼                        │
 │  ┌─────────────────────────────────────────────────────────────┐    │
 │  │              DuckDB / Spark / DataFusion / Arrow             │    │
 │  │                                                              │    │
 │  │  SELECT * FROM loom_scan('data.parquet')                     │    │
 │  │  ┌──────────────────────────────┐                            │    │
 │  │  │  id  name   score            │                            │    │
 │  │  │   1  alice   0.5             │                            │    │
 │  │  │   2  bob     1.2             │                            │    │
 │  │  └──────────────────────────────┘                            │    │
 │  └─────────────────────────────────────────────────────────────┘    │
 └──────────────────────────────────────────────────────────────────────┘
```

The Decode IR is the contract: verified once at write time, replayed at read time.
The sidecar is strippable — engines that don't understand it fall back to their
own native reader seamlessly.

## Repository Map

| Path | Purpose |
|------|---------|
| `crates/loom-ir-core` | Zero-dependency decode IR — L2Core program model, sidecar overlay, BLAKE3 content-hash identity, 4-gate routing, verifier |
| `crates/loom-ffi` | Production core + C ABI — `interp/` Rust decoder (kloom-verified), `jit/` melior/LLVM acceleration, 7-function FFI surface |
| `crates/loom-parquet-ingress` | Parquet adapter — sidecar extract/embed, decode IR auto-generation, chunk binding computation |
| `crates/loom-vortex-ingress` | Vortex adapter — ingress boundary for real Vortex files |
| `crates/loom-lance-ingress` | Lance adapter and offline file and snapshot layout discovery |
| `crates/loom-source-ingress` | Shared source-neutral contract types |
| `crates/loom-cli` | CLI — `run`, `verify-l2core`, `convert`, `sidecar` |
| `contrib/duckdb-ext` | C++ DuckDB extension (links `libloom_ffi.a`) |
| `contrib/kloom` | K framework spec-oracle for differential verification |

## Architecture

```
Parquet / Lance / Vortex
        │
  .loomsidecar (external)  or  embedded metadata
        │
        ▼
  loom-ffi (C ABI)
  extract → verify → 4-gate route → decode
        │
   ┌────┴────┐
   ▼         ▼
Loom-native  Host-native
   decode      fallback
(L2Core interp)  │
   │             │
   └─────┬───────┘
         ▼
  DuckDB / Arrow consumer
```

## Encodings

Raw, bitpack, frame-of-reference, dictionary, RLE, FSST, dict-over-FSST,
ALP Float32/Float64. L2Core IR supports Boolean, Int32, Int64, Float32,
Float64, Utf8.

## Decode runtime & JIT

The production decode runtime is the **L2Core interpreter**: `loom_decode`
extracts the sidecar, verifies the IR, evaluates the 4-gate route, and — on the
Loom-native path — interprets the program to a real Arrow `RecordBatch`, returned
as a bare IPC stream and via the Arrow C Data Interface. The DuckDB `loom_scan`
table function materializes those columns into typed SQL rows. Auto-generated IR
(`generate_decode_ir_from_parquet`) covers non-null i32/i64/f32/f64/bool, nullable
fixed-width, and non-null Utf8 columns.

The melior/LLVM **JIT** is compiled in and validated against the interpreter in
CI (offline differential, `production_arrow_semantic_*`), but is **not yet wired
to the production sidecar FFI** — routing decode through the JIT is future work.
The DuckDB extension links `libloom_ffi.a` built with `--no-default-features`.
The default build has no LLVM dependency. Enabling `LOOM_UDF_JIT` links
LLVM separately for scalar UDFs and leaves `loom_scan` unchanged.

## Why Loom

Data engines share query plans and columnar memory. They don't share the
decoder with the data. AnyBlox predicted Decode IR as the bridge. Loom builds
it: a decoder small enough to verify, total enough to terminate, and
Arrow-shaped enough that any host engine can consume the result without
learning every source format.
