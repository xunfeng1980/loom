# Loom guides

Start with the [standalone CLI](cli.md) to run a decoder with Rust alone,
or [build the DuckDB extension](duckdb.md) to query files with SQL.
See [workspace boundaries](architecture.md) for library and host responsibilities.

## Read files

| Goal | Guide |
| --- | --- |
| Send raw bytes and reuse the decoder on a second batch | [Package a dataset](program-distribution.md#one-file-for-the-recipient) · [Compare against a published table](../examples/neware/README.md) |
| Read a model checkpoint directly | [MiniLM embeddings in SafeTensors](duckdb-safetensors.md) |
| Check Parquet and Lance file versions | [Version fixtures](duckdb-file-versions.md) |
| Query a dataset at a specific version | [Lance snapshots, embeddings and FSST](duckdb-ai.md) |
| Change a decoder in a running DuckDB process | [FooZip with LLVM](duckdb-foozip.md) |

## Run computations

- [Replay TCP and generate Qwen text from the CLI](standalone-demos.md) without DuckDB or Python.
- [Replay SQL OS](../scripts/sql-os/README.md) to simulate round-robin scheduling and memory ownership.
- [Run a bounded state machine](transitions.md) with explicit action grants and a standalone TCP example.
- [Run or stream a precompiled plan](program-distribution.md#standalone-runtime) with the parser-free runtime.
- [Submit a plan to a loopback dataset](compute-node.md) with a host-controlled worker.

- [Compile a Kaitai Struct layout with SQL](kaitai.md) and [inspect its requirements](program-distribution.md#inspect-and-apply-host-limits).
- [Check the L2S1 runtime against the conformance suite](../conformance/README.md).
- [Compile SQL/Kaitai into `substrait-l2core/1`](program-distribution.md) and execute supported plans with Loom JIT.
- [Run SQL without a database](../contrib/sql-ext/README.md) covers grouped reports, hash joins, bounded recursion and a verified FooZip decoder with optional LLVM execution.
- [Audit ordinary DuckDB queries](../contrib/duckdb-ext/README.md) shows session grants, whole-query checks and measured TPC-H coverage.
- [Enforce revocable table grants](../contrib/duckdb-ext/host/README.md) accepts binary plans on a private DuckDB connection.
- [Compile SQL to Substrait](duckdb-sql.md) shows how to export a SELECT or use it as a subquery.
- [Substrait query execution](substrait.md#run-a-complete-query-plan) covers table grants, joins, aggregates, windows and execution limits.
- [DuckDB scalar functions](duckdb-udf.md) covers `loom_apply`, LLVM JIT and the C++ benchmark.
- [HTTP serving](duckdb-serve.md) registers an expression and serves integer batches from DuckDB.
- [MCP server](../contrib/mcp-server/README.md) shows how to register, authorize and revoke operations.
- [Sensor report](../assets/sensor-report/README.md) tests a host policy for reading, computing and reporting a status.

## Build and verify

- [Compare Native, WebAssembly and Loom](compute-comparison.md) on one binary aggregate and check what each host can enforce.
- [L2S1 JIT P0 development plan (中文)](l2s1-jit-p0.md) defines proposed coverage, type, record and streaming gates.
- [Produce Substrait plans and typed physical reads](substrait.md)
- [Understand the runtime, C API and trust boundaries](runtime.md)
- [Run the runtime validation gate](../scripts/runtime-validation-test.sh)
