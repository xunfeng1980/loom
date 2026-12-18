# Reading different Parquet and Lance versions with one DuckDB extension

The [version test](../scripts/duckdb-versions.py) loads the extension once in
DuckDB v1.5.3 and runs all successful scans in that process. Each host file
keeps its original bytes and gets its own external sidecar. The CLI knows the
file layouts. The scan plan knows fixed-width columns, row counts and byte
ranges. The DuckDB scan does not invoke either Python reader.

The [frozen reader check](../scripts/duckdb-frozen.sh) builds a consumer in
a separate directory and runs this matrix with `<file>.substrait` plans
from the current CLI. Its baseline is the first revision containing the
[physical extension schema](../crates/loom-ir-core/physical.proto).
Use `LOOM_FROZEN_REF` to specify another compatible revision. Current plans
use IndexedScan for these typed spans. The [snapshot, embedding and FSST tests](duckdb-ai.md)
exercise additional IndexedScan layouts with the current consumer. Legacy
Kernel plans are rejected rather than routed to the old fixed-width decoder.

## Substrait results

The historical measurements below included typed Kernel programs and file
bindings from the initial Substrait physical baseline at `17a726d`. Those
artifacts are compatibility evidence for that old profile, not inputs accepted
by the current production consumer. Regenerate current Indexed plans from the
original files; no L2IR or legacy Kernel compatibility follows from this run.

On macOS ARM64, all nine files matched the reference readers at both one
and four DuckDB threads. The reference readers were PyArrow 22.0.0 and
PyLance 7.0.0. The control used PyArrow 15.0.2 and PyLance 0.22.0 in an
isolated Python process.

| Files | Rows per file | Older native reader | DuckDB loom_scan | Plan bytes per file |
| --- | ---: | --- | --- | ---: |
| Parquet 1.0 from PyArrow 15.0.2 | 3 | Match | Match | 2,388 |
| Lance 2.1 from Rust Lance 6.0.0 | 3 | Page layout mismatch | Match | 2,386 |
| Parquet 1.0, pages V1 and V2 | 131,101 | Match | Both match | 183,960 |
| Parquet 2.6, pages V1 and V2 | 131,101 | Match | Both match | 183,960 |
| Lance 2.0 | 131,101 | Match | Match | 11,463 |
| Lance 2.1 | 131,101 | Page layout mismatch | Match | 355,320 |
| Lance 2.2 | 131,101 | Unknown storage version | Match | 355,336 |

PyLance 0.22.0 expects `/lance.encodings.PageLayout` where the 2.1 files
use `/lance.encodings21.PageLayout`. It rejects the 2.2 trailer. Loom handles
both with the same query binary. New layouts still require a compatible
producer to generate the sidecar. The Parquet control already reads all
five Parquet inputs. These results establish compatibility for these layouts
and make no throughput claim.

The seven larger files contain the same seeded signed integers and floating
point values at 32 and 64 bits. Parquet varies both the file version and
the data page version, with eight row groups and page checksums. Lance
uses multiple pages, including full and partial mini-blocks. Its 2.0 footer
stores version (0, 3). The two small fixtures have the same three rows.
The [fixture manifest](../assets/versions/README.md)
records their schema and values. The matching Parquet fixture was written
from the same Arrow table with PyArrow 15.0.2 using
`pq.write_table(table, path, version="1.0", data_page_version="1.0", compression=None, use_dictionary=False)`.

## Reproduce

Run from the repository root with Python 3.12 and the build prerequisites
in the [DuckDB guide](duckdb.md#build-and-test). Set `DUCKDB_CLI` if the executable is outside
PATH and not at `.tools/duckdb`.

```bash
bash scripts/duckdb-physical.sh
python3.12 -m venv .tools/current
python3.12 -m venv .tools/legacy
.tools/current/bin/python -m pip install -r scripts/duckdb-versions-requirements.txt
.tools/legacy/bin/python -m pip install numpy==1.26.4 pyarrow==15.0.2 pylance==0.22.0
LOOM_LEGACY_PYTHON=.tools/legacy/bin/python .tools/current/bin/python scripts/duckdb-versions.py
```

The test checks original file and extension SHA-256 digests, actual file
versions, SQL types, every value and row position, single-column projection,
and filtered aggregates. CSV is only used to collect query output. Swapping
sidecars between versions must fail even under `COUNT(*)`. A same-size data
change must also fail. An unknown Lance version must produce no sidecar.

## Boundaries and cost

- The input must be a local immutable file. Lance dataset manifests, fragment
  selection, deletion vectors, schema evolution and time travel are outside
  this test. A data file can include rows hidden by a dataset manifest.
- All columns must use supported flat fixed-width layouts. Parquet requires
  uncompressed, required PLAIN values. Lance accepts all-valid flat 2.0
  buffers and 2.1/2.2 mini-blocks. Unsupported layouts fail at generation.
- Offline generation loads the file in memory. At query bind, the reader
  validates the typed Indexed spans and checks BLAKE3 for every binding,
  including metadata. This reads the whole file once even for a single-column
  projection. Execution uses positional reads into DuckDB vectors and assigns
  32,768-row ranges to workers.
- Each mini-block needs its own typed span group and hash binding. Blocks with
  headers also introduce gaps with separate layout hashes. This accounts
  for the larger sidecars on Lance 2.1 and 2.2. The current wire
  format allows at most 65,535 bindings including gaps. In the earlier run on these larger
  samples the sidecar cost about 6.2% for Parquet, 0.39% for Lance 2.0
  and 12.1% for Lance 2.1/2.2. Tiny sidecars can exceed the host file size.
  Hashes detect mismatches. Authenticating the producer requires an external
  trust mechanism.
