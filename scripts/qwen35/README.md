# Qwen3.5-0.8B text generation in DuckDB and Loom SQL

This example runs the text decoder of the [pinned checkpoint](https://huggingface.co/Qwen/Qwen3.5-0.8B/tree/2fc06364715b967f1860aea9cf38778875588b17)
with DuckDB 1.5.3 and the [Loom JIT extension](../../docs/duckdb-udf.md#run-a-file-expression).
Build the extension at `target/udf-jit/loom.duckdb_extension`. Run from the repo root.
Set `DUCKDB_CLI` if the CLI is outside `.tools/duckdb`.

## One-time preparation

The [standalone CLI](../../docs/standalone-demos.md#generate-text-with-qwen35-08b) reads the original weights and tokenizer directly. The steps below prepare the DuckDB example.

Allow about 3 GiB of disk for the checkpoint and derived files. The preparation
step needs Python 3.10+, NumPy, PyArrow and curl. It checks the checkpoint and
tokenizer SHA-256 values, expands BF16 losslessly into FP32 and stores rows
and BPE metadata in Parquet under `target/qwen35/`. It performs no inference.
Use a trusted local directory for the derived files. Rerun preparation when
upgrading from the row-at-a-time demo. Matrix files now use 32-row tiles
(`*.tiles.parquet`). Preparation reuses the downloaded weights.

```sh
python3 -m venv target/qwen-env
target/qwen-env/bin/python -m pip install numpy pyarrow
target/qwen-env/bin/python scripts/qwen35/prepare.py
```

## Generate offline

```sh
sh scripts/qwen35/run.sh --text 'The capital of France is'
NEW_TOKENS=6 sh scripts/qwen35/run.sh --chat '中国的首都是哪里？'
sh scripts/qwen35/run.sh 760 6511 314 9338 369
```

The first and last commands generate ` Paris.` (IDs 11751 and 13).
The CLI prints the residual UDF registration and each winning logit.
The shell schedules SQL statements and passes numeric token IDs. No model
server, Python or ML library runs during generation.

- [tokenize.sql](tokenize.sql) runs NFC normalization, regex splitting and byte-level BPE.
  Use `--text` for continuation or `--chat` for a single user turn without thinking.
  Text is limited to 256 UTF-8 bytes. For consecutive whitespace, special tokens
  or custom chat templates, supply token IDs directly. No vision input or tools.
- [init.sql](init.sql) defines the residual function and DuckDB macros.
  The 18 [linear attention](linear.sql) blocks apply a four-tap causal convolution
  and gated delta updates. Each cached key and delta represents one rank-one
  update to the recurrent state. The six [full attention](full.sql) blocks use
  per-head Q/K normalization, partial RoPE, grouped KV history and gated output.
  Every block includes [SwiGLU and residuals](ffn.sql).
- [logits.sql](logits.sql) uses the final RMSNorm and tied embedding table to
  rank all 248320 tokens. Each greedy winner becomes the next input. Generation
  runs a fixed number of steps (default 2), with prompt plus new tokens capped at
  64. Display ends at the first end marker. An incomplete UTF-8 suffix is shown
  as hex. This short-context implementation scans history and streams matrices
  from Parquet on each step.

## Matrix precision

```sh
LOOM_MATVEC=fp32 sh scripts/qwen35/run.sh 760 6511 314 9338 369
LOOM_MATVEC=bf16 sh scripts/qwen35/run.sh 760 6511 314 9338 369
```

The default `fp64` processes two matrix rows in parallel without changing the
sum order within each row. Both other modes use four FP32 lanes and combine
their partial sums as `(s0+s2)+(s1+s3)`. The BF16 mode rounds both operands to
BF16 precision (nearest, ties to even) before the multiply. It uses portable
bit operations and FP32 registers, with FP32 accumulation. The Parquet files
stay unchanged. These modes apply to matrix projections and vocabulary scoring.
The remaining operations still use DOUBLE. Use the default for the FP64 oracle.

## What runs in Loom

DuckDB reads Parquet, selects and orders the rows for each layer, keeps history,
tokenizes and chooses the top token. The residual is a SQL-defined Loom scalar.
The following built-ins run [verified tensor projections](../../crates/loom-runtime/src/tensor.rs)
through LLVM ORC with no SQL fallback. All operands are required lists of finite
DOUBLE or FLOAT values. The JIT accepts magnitudes up to 1e12. A missing JIT build,
NULL element, inconsistent shape or invalid position aborts generation.

| Function | First input | Second input | Output |
| --- | --- | --- | --- |
| `loom_matvec` | Row-major matrix tile, 1–32 rows | Vector, width 1–4096 | One dot product per row |
| `loom_matvec_f32` | FLOAT matrix tile, 1–32 rows | FLOAT vector, width 1–4096 | FLOAT dot products |
| `loom_matvec_bf16` | FLOAT matrix tile, 1–32 rows | FLOAT vector, width 1–4096 | BF16 inputs, FLOAT sums |
| `loom_rms` | Vector, width 1–4096 | Matching gamma | RMSNorm with offset gamma |
| `loom_swiglu` | Gate, width 1–4096 | Matching up projection | SiLU(gate) × up |
| `loom_conv` | Four depthwise coefficients | Last 1–4 samples | Scalar causal convolution with SiLU |
| `loom_rope` | 256-channel query or key | 256 gamma values and integer position 0–63 | Normalized head with partial rotation |
| `loom_attention` | Query and gate, 256 channels each | 1–64 chronological key/value pairs | Scaled scores, stable softmax, weighted values and gate |
| `loom_delta` | Q, K, V, Z and gamma of width 128, then a, b, dt bias and log rate | 1–64 records of K, delta and cumulative log decay | Next 257-value record followed by 128 gated channels |

At position zero the delta input is a single all-zero record. The log rate must
be in [-80, 80] and history log decays nonpositive and nonincreasing.
The [LLVM templates](../../crates/loom-jit/src/jit/tensor) use fixed math
helpers. A plan cannot supply code or symbol names.

The authorization and resource checks apply per projection call. The host
still controls file access, input provenance, layer ordering and the overall
64-token cap. A checksum at preparation time does not protect subsequent
changes to local Parquet files. Mixed precision can change logits and the selected tokens.

## Check the calculation

```sh
target/qwen-env/bin/python scripts/qwen35/check.py
```

The test runs the English text example, checks prompt IDs and decoded output,
and compares all 1024 channels after every block with an independent FP64 NumPy
calculation over the original SafeTensors. The reference keeps a dense delta
state and independently selects the winning token from all logits. See the
[model configuration](https://huggingface.co/Qwen/Qwen3.5-0.8B/blob/2fc06364715b967f1860aea9cf38778875588b17/config.json)
and [reference equations](https://github.com/huggingface/transformers/blob/main/src/transformers/models/qwen3_5/modeling_qwen3_5.py).
