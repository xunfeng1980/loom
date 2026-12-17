# Loom guides

Start with the [standalone CLI](cli.md) to run a decoder with Rust alone,
or [build the DuckDB extension](duckdb.md) to query files with SQL.

## Read files

| Goal | Guide |
| --- | --- |
| Read a model checkpoint directly | [MiniLM embeddings in SafeTensors](duckdb-safetensors.md) |
| Check compatibility across file versions | [Parquet and Lance](duckdb-file-versions.md) |
| Query a dataset at a specific version | [Lance snapshots, embeddings and FSST](duckdb-ai.md) |
| Validate an MCAP container and uncompressed chunks | [MCAP ingress and real rosbag2 checks](mcap.md) |
| Change a decoder in a running DuckDB process | [FooZip with LLVM](duckdb-foozip.md) |

## Run computations

- [Compile a Kaitai Struct layout with SQL](kaitai.md) and [inspect its requirements](program-distribution.md#check-host-permissions-and-data-errors).
- [Check a portable executor against the conformance suite](../conformance/README.md).
- [Distribute a program to ARM64 Linux](program-distribution.md) and run it on two sensor files.
- [Run SQL without a database](../contrib/sql-ext/README.md) covers grouped reports, hash joins, bounded recursion and a verified FooZip decoder with optional LLVM execution.
- [Audit ordinary DuckDB queries](../contrib/duckdb-ext/README.md) shows session grants, whole-query checks and measured TPC-H coverage.
- [Enforce revocable table grants](../contrib/duckdb-ext/host/README.md) accepts binary plans on a private DuckDB connection.
- [Compile SQL to Substrait](duckdb-sql.md) shows how to export a SELECT or use it as a subquery.
- [Substrait query execution](substrait.md#run-a-complete-query-plan) covers table grants, joins, aggregates, windows and execution limits.
- [DuckDB scalar functions](duckdb-udf.md) covers `loom_apply`, LLVM JIT and the C++ benchmark.
- [HTTP serving](duckdb-serve.md) registers an expression and serves integer batches from DuckDB.
- [MCP server](../crates/loom-mcp/README.md) shows how to register, authorize and revoke operations.
- [Sensor report](../assets/sensor-report/README.md) tests a host policy for reading, computing and reporting a status.

## Build and verify

- [Produce Substrait plans and migrate earlier artifacts](substrait.md)
- [Understand the runtime, C API and trust boundaries](runtime.md)
- [Reproduce the Lean and K checks](../contrib/kloom/docs/SEMANTICS.md)
- [Run decoder benchmarks](../benchmarks/decoder/README.md)
