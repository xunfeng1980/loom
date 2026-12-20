# Read Parquet and Lance with DuckDB

## Build and test

Use the [pinned Rust toolchain](../rust-toolchain.toml), CMake, a C++17
compiler and DuckDB CLI v1.5.3. Run from the repository root. Set
`DUCKDB_CLI` to the executable if it is outside PATH and `.tools`.

```sh
bash scripts/duckdb-physical.sh
```

The script builds the CLI and extension, generates 10,000 temporary Parquet
rows and compares their values, order, types and a filtered aggregate with
DuckDB's native reader. It checks that invalid, missing or stale plans cause
a SQL error even under `COUNT(*)`. Use `read_parquet` for the native reader.

The [whole-query observer](../contrib/duckdb-ext/README.md) uses planner
headers missing from the public amalgamation. On first configuration,
CMake verifies and extracts the DuckDB 1.5.3 source distribution (about
18 MB). Only its C++ headers are used. For offline builds set
`-DFETCHCONTENT_SOURCE_DIR_DUCKDB_HEADERS=/path/to/duckdb-1.5.3` to a
local extraction containing `external/duckdb/src/include`.

On Linux x86-64 and ARM64, CMake downloads DuckDB v1.5.3 static libraries
from GitHub and verifies their SHA-256 digest. The extension links them
privately. For offline builds, extract the matching `static-libs-linux-amd64.zip`
or `static-libs-linux-arm64.zip` and configure `contrib/duckdb-ext/build`
first with `-DFETCHCONTENT_SOURCE_DIR_DUCKDB_STATIC_LIBS=/absolute/path/to/extracted-archives`.

## Read your own file

The producer writes or replaces `values.parquet.substrait` beside the
original file. It leaves the data unchanged. The following example assumes
`duckdb` is on PATH.

```sh
target/release/loom sidecar generate values.parquet
duckdb -unsigned -c "
LOAD '$(pwd)/contrib/duckdb-ext/build/loom.duckdb_extension';
SELECT * FROM loom_scan('values.parquet') LIMIT 5;"
```

At bind time Loom checks the plan and the BLAKE3 hashes of its bound
ranges. Execution reads projected columns in parallel. Use a trusted
producer and keep the files immutable during the scan. To select a plan
explicitly, use `loom_scan('values.parquet', substrait := 'plans/values.substrait')`.

## Supported layouts

- **Parquet** supports multiple row groups and uncompressed V1/V2 PLAIN
  pages without dictionaries.
- **Lance** supports selected 2.0, 2.1 and 2.2 layouts. Substitute a
  standalone `values.lance` file above to read physical rows. To honor
  deletions and fragment order, use a dataset directory. See the
  [Lance setup](duckdb-ai.md) for the offline PyLance dependency, FSST
  coverage and version pinning.
- **Both** support nullable signed 32/64-bit integers, 32/64-bit floats,
  UTF-8, binary and fixed-size numeric vectors in the tested layouts.
  The [version matrix](duckdb-file-versions.md) compares nine files with
  their reference readers.

The explicit `loom_scan_jit` Indexed/Lance path packs only the required scalar,
non-nullable I32/I64 fixed-width columns into its L2S1 RecordInput and remaps
Project/Filter field references to that packed layout. Other fields may remain
in the original sidecar: their schemas, spans and every bound source file are
still verified. A referenced unsupported field or layout is rejected during
preflight, and explicit JIT execution never retries through `loom_scan`. The
optional `jit_max_steps`, `jit_max_input_bytes`, `jit_max_output_cells`,
`jit_max_output_bytes` and `jit_max_scratch_bytes` parameters set one fixed
budget per scan. Every window consumes the remaining budget using its actual
L2S1 charges, including windows whose filter returns no rows; exceeding any
remaining limit fails and poisons the scan. Each successfully returned window
is independent: a later execution, I/O, verification, budget or output failure
cannot retract earlier chunks. The scan calls
`loom_index_read_jit_usage_progress`; its C++ execution, host-I/O, verification,
usage and result-validation exceptions include `published_input_rows`,
`published_output_rows`, `current_window_input_rows` and
`current_window_output_rows`, using `unknown` when an exact current count is
unavailable. Fixed Record Filter/Project scans have zero retained scratch. The
[Indexed JIT regression test](../contrib/duckdb-ext/tests/indexed_jit.py)
exercises this pruning and cumulative budgeting with the original four-field
Lance 2.1 sidecar and multi-window integer inputs.

Backend reporting must keep these paths distinct: ordinary `loom_scan` uses the
native Indexed reader and ordinary `loom_apply` uses the verified C++ vector
loop. Only `loom_scan_jit`, `loom_apply_jit` and L2S1 execution that actually
selected JIT are reported as JIT.

## Try a generated plan

The bundled [quickstart](../assets/quickstart.substrait) is an L2S1
VirtualTable that the standalone CLI can run without an input:

```sh
target/release/loom run assets/quickstart.substrait
```

For a supported Parquet or Lance layout, generate typed Indexed spans and their
file bindings from the original file, then query that sidecar:

```sh
cp assets/data.parquet target/example.parquet
target/release/loom sidecar generate target/example.parquet
duckdb -unsigned -c "
LOAD '$(pwd)/contrib/duckdb-ext/build/loom.duckdb_extension';
SELECT * FROM loom_scan('target/example.parquet') LIMIT 5;"
```

The bundled Parquet file may use compression or dictionary encoding outside
the generator's supported subset; in that case generation fails closed.
