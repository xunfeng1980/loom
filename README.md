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

**Ship the decoder with the data.** A small `.substrait` file tells Loom how to
turn bytes into columns. Loom checks the plan and its input before DuckDB
reads the rows. If a new layout uses operations Loom already supports, you
can change the plan without rebuilding the DuckDB extension. The production
[L2S1 profile](docs/substrait.md#l2s1-production-profile) uses standard
Substrait `NamedTable`, `VirtualTable` and typed `ExtensionTable` reads.

## Read a file without DuckDB

```sh
cargo build --release --locked -p loom-runner --features jit
target/release/loom-runtime read assets/data.parquet
```

The [standalone runtime](docs/program-distribution.md#read-a-file-with-its-plan)
finds the adjacent plan, checks the file digest and returns five rows as JSON.
It needs LLVM and supports a subset of single-file scans with scalar columns.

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
