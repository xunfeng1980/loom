# Qwen3.5-0.8B text generation in DuckDB and Loom SQL

This example runs the text decoder of the [pinned checkpoint](https://huggingface.co/Qwen/Qwen3.5-0.8B/tree/2fc06364715b967f1860aea9cf38778875588b17)
with DuckDB 1.5.3 and the [Loom JIT extension](../../docs/duckdb-udf.md#run-a-file-expression).
Build the extension at `target/udf-jit/loom.duckdb_extension`. Run from the repo root.
Set `DUCKDB_CLI` if the CLI is outside `.tools/duckdb`.

## One-time preparation

Allow about 3 GiB of disk for the checkpoint and derived files. The preparation
step needs Python 3.10+, NumPy, PyArrow and curl. It checks the checkpoint and
tokenizer SHA-256 values, expands BF16 losslessly into FP32 and stores rows
and BPE metadata in Parquet under `target/qwen35/`. It performs no inference.
Use a trusted local directory for the derived files.

```sh
python3 -m venv target/qwen-env
target/qwen-env/bin/python -m pip install numpy pyarrow
target/qwen-env/bin/python scripts/qwen35/prepare.py
```

## Generate offline

```sh
sh scripts/qwen35/run.sh --text 'The capital of France is'
NEW_TOKENS=3 sh scripts/qwen35/run.sh --chat '中国的首都是哪里？'
sh scripts/qwen35/run.sh 760 6511 314 9338 369
```

The first and last commands generate ` Paris.` (IDs 11751 and 13).
The CLI also prints the six JIT registrations and each winning logit.
The shell schedules SQL statements and passes numeric token IDs. No model
server, Python or ML library runs during generation.

- [tokenize.sql](tokenize.sql) runs NFC normalization, regex splitting and byte-level BPE.
  Use `--text` for continuation or `--chat` for a single user turn without thinking.
  Text is limited to 256 UTF-8 bytes. For consecutive whitespace, special tokens
  or custom chat templates, supply token IDs directly. No vision input or tools.
- [init.sql](init.sql) defines the six Loom scalar functions and DuckDB macros.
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
- DuckDB runs matrix-vector products, reductions, transcendental functions and
  state management in DOUBLE. Loom verifies and JIT-compiles the scalar functions
  for scaling, products, residuals, delta updates, gating and rotations. The SQL
  script and file access remain under DuckDB's control. This demo makes no
  whole-model L2S1 verification or BF16 bitwise parity claim.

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
