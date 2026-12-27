<h1 align="center">
  <img src="assets/loom-logo-minimal.svg" width="104" alt=""><br>
  Loom
</h1>

<p align="center"><a href="docs/runtime.md#what-the-host-must-check">Policy-governed, bounded execution</a> for Substrait queries, expressions and decoders.</p>

<p align="center">
  <a href="docs/cli.md">Quick start</a> ·
  <a href="docs/README.md">Documentation</a> ·
  <a href="README-zh.md">简体中文</a>
</p>

**Send the original file with its decoder.** Give a colleague one `.loom.tar`
file. They can open it locally, export a CSV and use the same decoder on
the next batch. The recipient needs a Loom reader with LLVM JIT support.

## Try two batches

```sh
cargo build --release --locked -p loom-runner --features jit
reader=target/release/loom-runtime
"$reader" read assets/neware/first.loom.tar
"$reader" export assets/neware/first.loom.tar --input assets/neware/next.nda -o next-batch
```

The first sample has three 52-byte records. The second has two 56-byte
records. Check `next-batch/0001.csv` and `report.json`. Both samples are
synthetic. [Try a published battery dataset](examples/neware/README.md)
or [use the same package in DuckDB and pandas](docs/program-distribution.md#one-file-for-the-recipient).

A package carries the raw data, a [Substrait plan](docs/substrait.md#l2s1-production-profile)
and checksums. The reader enforces local permissions and resource limits.
Change the plan to handle a new layout using existing operations. A new
operation still requires a reader update. [Ask a new question about a file
you already have](examples/neware/README.md#ask-a-new-question-about-the-same-file).

## Query a model file in DuckDB

A **267-byte plan** lets DuckDB read token embeddings directly from MiniLM’s
original SafeTensors file. [Generate the plan and load Loom](docs/duckdb-safetensors.md#run-the-readme-example),
then query the vocabulary size and vector dimensions.

```sql
SELECT count(*) AS tokens, array_length(first(vec)) AS dimensions
FROM loom_scan(
    'model.safetensors',
    substrait := 'model.safetensors.fixed-width.substrait'
) AS weights(vec);
```

The result is **30,522 tokens × 384 dimensions**. You can now use SQL to
[find the nearest tokens to `paris`](docs/duckdb-safetensors.md#find-the-nearest-tokens-to-paris).

## Explore Loom

- [Run the same binary plan from Python, DuckDB and the CLI](contrib/pandas-ext/README.md). Python can return pandas or Arrow results without DuckDB.
- [Run a plan without a SQL parser](docs/program-distribution.md#standalone-runtime) or [submit it to a local dataset](docs/compute-node.md).
- [Query binary records with SQL and a Kaitai schema](docs/kaitai.md).
- [Compile SQL once into `substrait-l2core/1`](docs/program-distribution.md) and execute supported plans with the same LLVM JIT runtime on a native host.
- Run one [checked L2S1 plan](docs/runtime.md#what-runs) on Loom JIT, or delegate unsupported plans to the host during planning with explicit backend reporting.
- [Read Parquet and Lance](docs/duckdb.md) with the same DuckDB extension.
- [Run a scalar expression](docs/duckdb-udf.md) on a column, optionally with LLVM JIT.
- [Run a Substrait query plan](docs/substrait.md#run-a-complete-query-plan) and see [what Loom verifies](docs/runtime.md#what-runs).
- [Explore the compiler, runtime and host boundaries](docs/architecture.md).
