# Lance snapshots, embeddings and FSST in DuckDB

Use a Lance **dataset directory** when a query should see the same rows as
a dataset reader. A standalone fragment file exposes its physical rows,
including any rows hidden by a dataset deletion.

## Run a query

Build the current extension with DuckDB CLI v1.5.3. For Lance datasets and
rich Lance files, point the generator at Python 3.12 with the pinned SDKs.
The independent plan inspection in `duckdb-ai.py` also requires `protoc` on PATH.
The test also builds typed Indexed bindings directly in Python and checks
relative spans, public output names and rejection of a changed plan digest.
Python runs during generation and native-oracle checks only. The DuckDB process reads the original
local files and their adjacent sidecar.

```sh
export DUCKDB_CLI=/path/to/duckdb
bash scripts/duckdb-physical.sh
python3.12 -m venv /tmp/loom-ai
export LOOM_PYTHON=/tmp/loom-ai/bin/python
"$LOOM_PYTHON" -m pip install -r scripts/duckdb-versions-requirements.txt
"$LOOM_PYTHON" scripts/duckdb-ai.py
```

For an existing dataset with a text column named `caption` and a vector
named `embedding`, generate the head and a historical snapshot separately.

```sh
target/release/loom sidecar generate points.lance
target/release/loom sidecar generate points.lance --version 1
"$DUCKDB_CLI" -unsigned -c "
LOAD '$(pwd)/contrib/duckdb-ext/build/loom.duckdb_extension';
SELECT caption, array_inner_product(embedding, embedding) AS squared_norm
FROM loom_scan('points.lance')
WHERE caption IS NOT NULL
LIMIT 5;
SELECT count(*) FROM loom_scan('points.lance', version=1);"
```

- `points.lance.substrait` names the head at generation time. A later
  append, delete or other commit makes that head stale. Regenerate it before
  binding another unversioned query.
- `points.lance.v1.substrait` pins version 1. Keep its manifest, data
  files and deletion files. A different version's sidecar cannot be used
  by renaming it.
- One local data file per fragment and a consistent schema are required.
  The offline producer uses the selected manifest and the SDK's row
  addresses to build ordered ranges for visible rows. It handles an empty
  head. Remote data, schema evolution and multi-file fragments are outside
  the tested subset.
- For a standalone file, use `loom sidecar generate values.parquet` or
  `loom sidecar generate values.lance` without a version. The Parquet
  producer runs in Rust.

## Which files work

| Input | Coverage |
| --- | --- |
| Parquet | Uncompressed PLAIN V1/V2 data pages, multiple row groups, no dictionary, including vectors spanning pages |
| Lance | Selected flat 2.0 buffers, 2.1/2.2 mini-blocks and full-zip layouts |
| Scalar values | Nullable signed 32/64-bit integers, floats of either width, UTF-8 and binary |
| Embeddings | Fixed-size lists of those numeric types, nullable parent, no null items in a present vector |
| FSST | Lance UTF-8 and binary pages with per-page symbol tables, tested on 2.1 and 2.2 |

Lance can choose FSST for text depending on the writer and the data. A page
may contain an FSST descriptor with compression switched off. The producer
checks that flag and compares the bytes recovered from each range with the
native reader. For compressed runs it records the file offset of the symbol
table, the encoded range and cumulative row ends. It stores no decoded text
or embeddings. The Rust reader shares tables by file and offset, reads the
projected codes and expands each row independently. It rejects invalid
symbols, truncated escapes and invalid UTF-8 for text. BLOBs retain arbitrary
bytes. An unsupported column can prevent generation for the entire file,
including a numeric column with an unsupported compressed layout or a
low-cardinality string column with bit-packed dictionary indices.

## Compatibility, validation and cost

Both paths use a single Substrait 0.110.0 `Plan`. The current
[nine-file matrix](duckdb-file-versions.md), snapshots and richer columns use
[`loom.physical.v1.IndexedScan`](../crates/loom-ir-core/physical.proto).
Contiguous layouts may use FixedWidthScan. Legacy Kernel plans are rejected;
they are not regenerated internally as Indexed plans.
Each group identifies a file and row count. Its columns contain ordered
spans and optional page tails or FSST table offsets and row ends.
`Plan.advanced_extensions.enhancement` carries the input bindings.
The Rust validator checks input names, version,
types, counts, bounds, offsets and plan identity. A [separate Lean model](../contrib/kloom/formal/Indexed.lean) checks
range and resource properties for indexed projections and FSST. The file
parser, provenance of the plan and the Rust implementation remain outside
that proof.

Use trusted producers and keep inputs immutable. At bind the extension
opens the local inputs and checks their BLAKE3 digests, including the
manifest and deletion files, even for a count. This detects changes but
does not authenticate a sidecar or independently prove its row selection.
Generation materializes native data offline. Indexed plans encode typed Protobuf spans and may
grow with row count. The current limits include 65,535 inputs, 4,096 fields,
2³²−1 visible rows, dimensions up to 16,384 and 64 MiB of decoded values
per column window. Bind cost includes reading all input files.

## What the regression tests check

[The DuckDB test](../scripts/duckdb-ai.py) compares row order, values, nulls
and SQL types with PyArrow and PyLance. It covers 768-dimensional vectors,
multi-fragment snapshots, historical reads, an empty head and tampered inputs.
It writes 33,777 rows each for Lance 2.1 and 2.2, lets Lance choose FSST for
UTF-8 and requests FSST for binary payloads. Both columns must have multiple
active symbol tables. Two more files exercise 1,200 long strings per version
in FullZip pages with FSST. A dataset test deletes three rows and checks the
remaining 33,774 rows as well as a text filter with a vector inner product.

For result comparison only, the test casts fixed-size arrays to lists when
exporting through DuckDB v1.5.3's Parquet writer. This avoids a null-array
offset issue reproduced with a SQL literal. The scan's array type and vector
operations are checked in DuckDB before relying on the exported values.
