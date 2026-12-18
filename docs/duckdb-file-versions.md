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
Use `LOOM_FROZEN_REF` to specify another revision. Current plans use
IndexedScan for these typed spans. The [snapshot, embedding and FSST tests](duckdb-ai.md)
exercise additional IndexedScan layouts with the current consumer.

## Version fixtures

The nine original inputs cover Parquet 1.0 and 2.6, V1 and V2 data pages, and
Lance 2.0, 2.1 and 2.2. The seven larger files contain the same seeded signed
integers and floating-point values at 32 and 64 bits. Parquet uses eight row
groups and page checksums. Lance uses multiple pages, including full and
partial mini-blocks. The two small fixtures contain the same three rows.

The [fixture manifest](../assets/versions/README.md) records their schema,
values and provenance. The reproduction check below regenerates current
Indexed plans from the original bytes, then compares SQL types, every value
and row position with PyArrow and PyLance.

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
  for the larger sidecars on Lance 2.1 and 2.2. The current wire format allows
  at most 65,535 bindings including gaps. Sidecar size depends on the layout
  and can exceed the host file size for tiny inputs. Hashes detect mismatches.
  Authenticating the producer requires an external trust mechanism.
