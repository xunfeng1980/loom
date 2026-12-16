# Query MiniLM token embeddings in SafeTensors with DuckDB

Stock DuckDB CLI v1.5.3 rejected both a direct scan of the downloaded
`model.safetensors` and a call to `read_safetensors`. The Rust
[offline adapter](../crates/loom-safetensors-layout/src/lib.rs) translates
the [SafeTensors layout](https://github.com/huggingface/safetensors#format)
into either a Substrait extension table or the original LIX1 sidecar.
Both paths read the same unmodified checkpoint. The current Loom DuckDB
extension accepts either plan. Earlier LIX1 readers can keep using LIX1.

## What travels in the Substrait plan

The producer writes a binary Substrait 0.110.0 `Plan` with one root and one
[`ReadRel.extension_table`](https://github.com/substrait-io/substrait/blob/v0.110.0/proto/substrait/algebra.proto).
The base schema declares the required names, scalar types and lists.
`detail` packs [`loom.scan.v1.FixedWidthScan`](../crates/loom-substrait-scan/scan.proto)
in a protobuf `Any`. It carries the byte length, BLAKE3 digest, row count
and a contiguous offset and dimension per column. For this matrix the
first row starts at byte 808088 and each row contains 384 float32 values.
The plan has no file path, tensor data, executable code or nested LIX1.

The [consumer](../crates/loom-substrait-scan/src/lib.rs) limits the plan to
64 KiB, checks the schema, type URL, dimensions, ranges and per-column
budget, and lowers the result to the same in-memory ranges as LIX1.
DuckDB supplies the local file. The [shared reader](../crates/loom-ffi/src/indexed_scan.rs)
checks the entire file digest at bind and reads only projected columns in
batches. The explicit Substrait path rejects a bad plan even when a valid
LIX1 sidecar exists. It also rejects `version`, extra relations, filters
and projections inside the plan. DuckDB handles the SQL operations.

This MVP requires a consumer that implements this extension. The file
digest binds the plan to the file. It cannot authenticate a plan's author
or prove that an in-bounds offset belongs to the claimed tensor. Use a
trusted producer and authorize access to the whole immutable file.

## Reproduce the SQL query

Start at the repository root with the DuckDB v1.5.3 CLI on PATH.
Build the current CLI and extension, then fetch the pinned model and vocabulary.

```sh
bash scripts/duckdb-physical.sh
root="$(pwd)"
dest="$(mktemp -d)"
base="https://huggingface.co/sentence-transformers/all-MiniLM-L6-v2/resolve/1110a243fdf4706b3f48f1d95db1a4f5529b4d41"
curl -fLsS "$base/model.safetensors" -o "$dest/model.safetensors"
curl -fLsS "$base/vocab.txt" -o "$dest/vocab.txt"
(
  cd "$dest"
  echo "53aa51172d142c89d9012cce15ae4d6cc0ca6895895114379cacb4fab128d9db  model.safetensors" | shasum -a 256 -c -
  echo "07eced375cec144d27c900241f3e339478dec958f92fddbc551f295c992038a3  vocab.txt" | shasum -a 256 -c -
  "$root/target/release/loom" sidecar generate model.safetensors --tensor embeddings.word_embeddings.weight --format substrait
  sql=$(sed "s/loom_scan('model.safetensors')/loom_scan('model.safetensors', substrait := 'model.safetensors.substrait')/" "$root/scripts/duckdb-minilm.sql")
  duckdb -unsigned -bail -c "LOAD '$root/contrib/duckdb-ext/build/loom.duckdb_extension';
    SET threads=4;
    $sql"
  "$root/target/release/loom" sidecar generate model.safetensors --tensor embeddings.word_embeddings.weight
  duckdb -unsigned -bail -c "LOAD '$root/contrib/duckdb-ext/build/loom.duckdb_extension';
    SET threads=4;
    $(cat "$root/scripts/duckdb-minilm.sql")"
)
```

The [checkpoint](https://huggingface.co/sentence-transformers/all-MiniLM-L6-v2/tree/1110a243fdf4706b3f48f1d95db1a4f5529b4d41)
contains 104 tensors. The [query](../scripts/duckdb-minilm.sql) joins token
IDs from the vocabulary with row positions from the selected matrix, computes
cosine similarity against the input embedding for `paris`, and excludes that
token from the results. These are static token embeddings. No transformer
inference or sentence encoding runs.

| ID | Token | Cosine similarity |
| ---: | --- | ---: |
| 24262 | parisian | 0.5688719 |
| 2605 | france | 0.5090415 |
| 2414 | london | 0.41455156 |
| 2413 | french | 0.41429743 |
| 5548 | montreal | 0.37808278 |

## Verify the result independently

With Python 3.12 and the same `dest` directory, run the following commands.

```sh
python3.12 -m venv "$dest/venv"
"$dest/venv/bin/python" -m pip install -r scripts/duckdb-versions-requirements.txt
"$dest/venv/bin/python" scripts/duckdb-safetensors.py --minilm "$dest" --json "$dest/results.json"
```

Both paths matched all 11,720,448 float32 values byte for byte against the
reference SDK and matched NumPy's top five IDs, tokens and scores within
an absolute score tolerance of 0.000002. The test exports only the SQL
result to temporary Parquet for comparison. Without `--minilm` it uses
local SDK fixtures, including empty and mixed-shape tensors, malformed
plans and mutations outside the selected tensor.

## LIX1 and Substrait timings

The benchmark uses a warm filesystem cache, four DuckDB threads, one
release extension and alternating AB and BA pairs. Generation and fresh
CLI runs use wall time and include startup. Each fresh query loads the
extension, verifies the file and runs the original Top 5 SQL with the CSV
vocabulary. Same-session results use DuckDB's detailed JSON profiles
after two warm-ups per path. Bind and scan are components of a query.
Operator time can accumulate across threads.

For prepared queries the script materializes only the vocabulary in a
temporary table before `PREPARE`. This avoids the rebind observed with
`read_csv` on `EXECUTE`. The weights are read again on every execution.
The prepared timing excludes setup, the initial file hash and CSV parsing.

The table gives pooled medians from three runs of the script on Apple M1,
macOS arm64, DuckDB v1.5.3, revision `26b9c16`. Each run collected 16
pairs per stage and 32 prepared pairs. A positive delta means more time
with Substrait. The LIX1 sidecar matched the original MiniLM sidecar byte
for byte.

| Stage | Samples per path | LIX1 (ms) | Substrait (ms) | Delta |
| --- | ---: | ---: | ---: | ---: |
| Generate plan, including file hash | 48 | 116.95 | 114.63 | −1.98% |
| Fresh CLI Top 5 | 48 | 128.83 | 129.01 | +0.14% |
| Same session, new SQL bind and Top 5 | 48 | 91.52 | 92.13 | +0.67% |
| Binding within that query | 48 | 69.12 | 68.82 | −0.42% |
| Loom scan within that query | 48 | 6.96 | 7.08 | +1.71% |
| Prepared Top 5, cached vocabulary | 96 | 21.23 | 20.85 | −1.82% |
| Loom scan within prepared execution | 96 | 6.79 | 6.63 | −2.29% |

The fresh CLI medians differed by 0.18 ms. The middle 50% of prepared
times overlapped almost completely (19.49–23.26 ms for LIX1 and
19.49–23.23 ms for Substrait). The faster path changed across runs.
The smaller descriptor saves 113 bytes, with no consistent query speed
advantage. Binding, including full-file verification, accounts for roughly
three quarters of the same-session query time. Both formats reuse the
same scan implementation after binding.

## Layout and cost

- The adapter reads the bounded JSON header, checks tensor names, shapes,
  element types and contiguous offsets, and hashes the file incrementally.
  Each selected column uses one span. The 90,868,376-byte model yielded a
  267-byte Substrait plan or a 380-byte LIX1 sidecar for the 30,522 × 384 matrix.
- A rank-one tensor becomes a scalar column. Rank two becomes a fixed-size
  DuckDB array. The tensor name is preserved, including dots. Quote it in
  SQL. Supported projected types are F32, F64, I32 and I64. Other types,
  including F16 and BF16, are outside this projection.
- Without `--tensor`, all tensors must have matching first dimensions and
  supported layouts. With `--tensor`, each successful generation replaces
  the adjacent plan of the chosen format with that single projection.
- Both paths limit the decoded column window to 64 MiB. At bind,
  the extension checks the BLAKE3 digest of the entire file, including
  unselected tensors. This cost grows with checkpoint size. Only the selected
  data range is projected into DuckDB during execution.
