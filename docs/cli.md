# Run a Substrait program with the Loom CLI

From the repository root, use the [pinned Rust toolchain](../rust-toolchain.toml).
The standalone CLI runs without DuckDB or LLVM.

```sh
cargo build --release --locked -p loom-cli
target/release/loom run assets/quickstart.substrait
```

The quickstart is an L2S1 `VirtualTable` plan: its rows are values in the
Substrait relation, so it needs no input grant. `loom run` validates the
`substrait-l2core/1` profile, applies host limits and emits buffered JSON rows.
Validation, authorization and execution failures return a nonzero status.

Use [`loom compile` and `loom run`](program-distribution.md) to ship a reusable
query to an ARM64 Linux device without a SQL parser. On a development host,
[compare the same plan](program-distribution.md#choose-an-executor-on-the-development-machine)
with `--backend interp|jit|duckdb`. The [native vector example](program-distribution.md#run-fixed-records-on-native-backends)
uses `--backend duckdb-native`.

Use [`loom compile analyze.sql --schema sensor.ksy -o analyze.substrait`](kaitai.md)
to package a Kaitai reader and SQL together. Use [`loom run --input -`](program-distribution.md#stream-files-and-pipes)
for stdin or `--stream` for incremental file reads. The interpreter can publish
JSON results before EOF with `--window-rows N`. The default `--output-format
legacy` preserves the original JSON lines. Streaming callers can opt into
`--output-format windows-v1` for versioned `window`, `end` and `error` NDJSON
events with source-row ranges and an explicit terminal state. See the
[window output contract](program-distribution.md#window-event-output).

Use [`loom inspect`](program-distribution.md#check-host-permissions-and-data-errors)
on the host or device to list supported backends and input limits along with
functions, grants, possible errors and nullable fields. The host can restrict
`loom run` with `--allow`, `--allow-functions`, `--on-error reject`,
`--reject-nullable` and the documented input, step, cell and byte limits.

## Choose an L2S1 input

L2S1 keeps logical relations and typed physical inputs in one standard
Substrait `Plan`; it does not lower them to a private Kernel AST.

| `ReadRel` form | Production contract |
| --- | --- |
| `VirtualTable` | Literal or expression rows carried by the plan. No file or catalog grant is inferred. |
| `NamedTable` | A logical catalog name. The host must explicitly bind and authorize that name; the plan cannot supply a path or SQL. |
| `ExtensionTable` | A registered anonymous `RecordInput` or `DecodeInput`. The host supplies the input and fresh limits on every run; unknown types are rejected. |

For an anonymous physical input, pass `--input FILE` or `--input -` and apply
`--max-input-bytes` and the other host limits. For relational plans with named
sources, `loom verify-plan --table NAME` demonstrates explicit table grants.
Embedding hosts use their own catalog and policy to bind `NamedTable`; a grant
is never read from the plan.

The legacy `--ir`, `--op` and `--allow-bytes` interface, RON input, `gen-ir`,
`convert` and `verify-l2core` commands belong to the retired production path.
The old implementation is available only through the independent reference
test manifest. A bare or file-bound `loom.physical.v1.Kernel` ExtensionTable is
rejected as `legacy_kernel`; there is no production interpreter, JIT, FFI,
DuckDB or host-native fallback for it.

## Validate a program

`loom run` and `loom inspect` check the L2S1 profile before opening an input.
Producers should serialize one canonical Substrait 0.110.0 `Plan` with producer
`substrait-l2core/1`; see the [L2S1 profile](substrait.md#l2s1-production-profile).
Use the Rust builder and typed physical producers rather than recreating the
retired RON or Kernel wire format.

For the separate DuckDB relational-plan adapter, offline stages remain
available:

```sh
target/release/loom verify-plan assets/plans/orders.substrait --stage validate
target/release/loom verify-plan assets/plans/orders.substrait --stage capabilities
target/release/loom verify-plan assets/plans/orders.substrait \
  --stage authorize --table orders --table customers
```

The default checks the graph, backend support and requested grants offline.
Add `--input FILE` for a file-backed plan or `--root N` for another result.
[Execute a supported relational plan in DuckDB](substrait.md#run-a-complete-query-plan)
to check live sources. These adapter checks are distinct from the L2S1 runtime
profile and its host policy.

## Host responsibilities

Choose each input source and grant independently of the plan. A structurally
valid field reference can still select the wrong meaning; validate the result
schema and provenance separately. NamedTable authorization, physical input
identity, function grants, backend selection and cumulative limits remain
host-owned on every run. Buffered execution publishes no rows on failure;
explicit streaming windows follow their separate publication contract.
