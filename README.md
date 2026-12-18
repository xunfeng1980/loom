<h1 align="center">
  <img src="assets/loom-logo-minimal.svg" width="104" alt=""><br>
  Loom
</h1>

<p align="center"><a href="docs/runtime.md#what-the-host-must-check">Verified execution</a> for Substrait queries, expressions and decoders.</p>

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
Substrait `NamedTable`, `VirtualTable` and typed `ExtensionTable` reads. Legacy
Kernel plans have no production fallback; their old implementation is an
independent reference test oracle.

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

- [Query binary records with SQL and a Kaitai schema](docs/kaitai.md).
- [Compile SQL once and run it on ARM64 Linux](docs/program-distribution.md) with a standalone interpreter.
- Run one [checked program](docs/runtime.md#what-runs) on the [interpreter, LLVM JIT and DuckDB](docs/program-distribution.md#choose-an-executor-on-the-development-machine).
- [Read Parquet and Lance](docs/duckdb.md) with the same DuckDB extension.
- [Run a scalar expression](docs/duckdb-udf.md) on a column, optionally with LLVM JIT.
- [Run a Substrait query plan](docs/substrait.md#run-a-complete-query-plan) and see [what Loom verifies](docs/runtime.md#what-runs).
