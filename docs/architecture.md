# Workspace boundaries

A producer writes a Substrait plan with profile `substrait-l2core/1`. Renaming
the Rust crates does not change the wire profile or require new plan files.

```mermaid
flowchart TD
    SQL["loom-sql · SQL / Kaitai"] --> Plan["L2S1 bytes"]
    Formats["formats/ · layout producers"] --> Plan
    Plan --> Runtime["loom-runtime · validate, bind, run"]
    Runtime --> JIT["loom-jit · LLVM kernels"]
    Runtime --> Decode["loom-decode · typed physical reads"]
    JIT --> Decode
    Decode --> IR["loom-ir · shared validation and types"]
    Python["Python / Spark"] --> FFI["loom-ffi · C ABI and Arrow"]
    FFI --> Runtime
    Duck["DuckDB"] --> FFI
    Duck -->|scalar and pinned decode| Runtime
    Duck --> Adapter["loom-duckdb-plan · dialect and capabilities"]
    Adapter --> IR
    Host["MCP / Compute Node"] --> Policy["loom-host · grants and worker limits"]
    Policy -->|worker process| Runner["loom-runner · executable loom-runtime"]
    Runner --> Runtime
```

The arrows show selected data paths and dependencies. The [CI check](../scripts/check-architecture.py)
lists all allowed production dependencies between packages. It also checks
transitive dependencies with Cargo. The SQL comparison tests can link LLVM
and DuckDB as development dependencies.

## Where a decision belongs

- **Shared validation** checks plan structure and types. The DuckDB adapter
  renders dialect-specific SQL from validation callbacks and checks engine
  capabilities. A valid plan can still fail at binding.
- **The execution host** supplies grants, limits and input. For a local file,
  supply a lazy reader factory to `LocalFile::new`. The runtime checks access
  before requesting a reader and checks the bytes against the plan. The host
  decides which file to open. Input outside the host grants stays inaccessible.
- **The runtime** owns [packed NamedTable layouts and specialized execution
  policy](runtime.md#specialized-jit-calls). The FFI converts host arguments
  and publishes Arrow batches. The runtime selects the supported execution path. The JIT lowers checked
  operations. A runtime error never triggers SQL delegation.
- **The gateways** use a shared Unix worker layer. MCP can expose pinned
  programs and the compute node can accept submitted programs. Each gateway
  keeps its own transport, authentication and request format.

## Migration

| Previous package or entry | Current location |
| --- | --- |
| `substrait-l2core` library | `crates/loom-runtime` |
| `loom-runtime` executable package | `tools/loom-runner`, binary still named `loom-runtime` |
| `loom-ir-core`, `loom-substrait-scan` | `crates/loom-ir`, `crates/loom-decode` |
| SQL, indexed file, UDF and HTTP C calls in `loom-ffi` | [DuckDB adapter header](../contrib/duckdb-ext/rust/include/loom_duckdb.h) and `loom-duckdb` archive |
| Sensor report commands | `examples/sensor`, executable `loom-sensor` |

The developer CLI still supports DuckDB plan inspection. Its format producers
are enabled by default. The standalone worker has no SQL or YAML frontend.

```sh
cargo build --release --locked -p loom-runner --features jit
cargo build --release --locked -p loom-cli --no-default-features --features jit
python3 scripts/check-architecture.py
bash scripts/check-core-invariants.sh
```
