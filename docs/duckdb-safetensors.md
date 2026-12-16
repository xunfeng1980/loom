# Query MiniLM token embeddings in SafeTensors with DuckDB

Stock DuckDB CLI v1.5.3 rejected both a direct scan of the downloaded
`model.safetensors` and a call to `read_safetensors`. We added a Rust
[offline adapter](../crates/loom-safetensors-layout/src/lib.rs) that translates
the [SafeTensors layout](https://github.com/huggingface/safetensors#format)
into the existing LIX1 plan. The same extension binary built before this
adapter was added read the original file with `loom_scan`. The extension SHA-256
on the macOS ARM64 test machine was
`6962f431b6fffecd4a13c5b79c2948e97162ea49defd0ce60dbca0f3851a3452`
before and after the test.

## Reproduce the SQL query

Start at the repository root with the DuckDB v1.5.3 CLI on PATH.
If the LIX1 extension is already built, only the CLI needs rebuilding.
For a clean checkout, run `bash scripts/duckdb-physical.sh` first.

```sh
cargo build --release --locked --no-default-features -p loom-cli
root="$(pwd)"
dest="$(mktemp -d)"
base="https://huggingface.co/sentence-transformers/all-MiniLM-L6-v2/resolve/1110a243fdf4706b3f48f1d95db1a4f5529b4d41"
curl -fLsS "$base/model.safetensors" -o "$dest/model.safetensors"
curl -fLsS "$base/vocab.txt" -o "$dest/vocab.txt"
(
  cd "$dest"
  echo "53aa51172d142c89d9012cce15ae4d6cc0ca6895895114379cacb4fab128d9db  model.safetensors" | shasum -a 256 -c -
  echo "07eced375cec144d27c900241f3e339478dec958f92fddbc551f295c992038a3  vocab.txt" | shasum -a 256 -c -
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
"$dest/venv/bin/python" scripts/duckdb-safetensors.py --minilm "$dest"
```

The reference SDK and NumPy matched all 11,720,448 float32 values and the
top five token IDs. The test exports the SQL result to a temporary Parquet
file to compare the bytes. DuckDB always scans the original SafeTensors
input. The script also times seven fresh CLI processes after a warm-up.
Each includes loading Loom, verifying the host, reading the vocabulary
and running the vector query. Generation is measured separately. Without
`--minilm` the test uses SDK-generated local fixtures with no model download.

On the test machine, generation took 100.58 ms in one invocation. With a
warm filesystem cache and four DuckDB threads, the seven SQL invocations
took 107.29–108.23 ms with a median of 107.49 ms. These measurements
describe the example on this machine. The stock CLI had no native
SafeTensors query to time.

## Layout and cost

- The adapter reads the bounded JSON header, checks tensor names, shapes,
  element types and contiguous offsets, and hashes the file incrementally.
  Each selected column uses one span. The 90,868,376-byte model yielded a
  380-byte sidecar for the 30,522 × 384 matrix.
- A rank-one tensor becomes a scalar column. Rank two becomes a fixed-size
  DuckDB array. The tensor name is preserved, including dots. Quote it in
  SQL. Supported projected types are F32, F64, I32 and I64. Other types,
  including F16 and BF16, are outside this projection.
- Without `--tensor`, all tensors must have matching first dimensions and
  supported layouts. With `--tensor`, each successful generation replaces
  the adjacent sidecar with that single projection. Keep the host immutable.
- The LIX1 limits apply, including a 64 MiB decoded column window. At bind,
  the extension checks the BLAKE3 digest of the entire file, including
  unselected tensors. This cost grows with checkpoint size. Only the selected
  data range is projected into DuckDB during execution.
