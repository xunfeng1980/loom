# Execution and verification

Loom takes inspiration from [AnyBlox](https://gienieczko.com/anyblox-paper).
A producer can ship a decoder alongside a data file. The consumer must
implement the [Substrait extensions](substrait.md) used by that decoder.
Loom supports the `substrait-l2core/1` subset and is still experimental. It is
the only program representation executed by Loom. SQL, Kaitai,
`ExtendedExpression` and physical layouts are producer inputs that must be
normalized into L2S1. Fully supported plans use the same LLVM JIT runtime;
other plans can be delegated to the host during planning.

## What runs

| Input | Validation and execution |
| --- | --- |
| [Relational `Plan`](substrait.md#run-a-complete-query-plan) | A host-boundary input. DuckDB may validate and execute it natively; Loom JIT accepts it only after normalization to L2S1. |
| [L2S1 `Plan`](substrait.md#l2s1-production-profile) | `loom-runtime` validates and directly executes the original Plan without a portable rewrite. `NamedTable` uses host catalog grants, `VirtualTable` carries rows, and registered `ExtensionTable` messages describe typed physical inputs. |
| `IndexedScan` | A typed L2S1 `ReadRel`. The complete input and relational plan share validation, preflight, limits and publication. JIT Reader is only the ReadRel lowering; the ordinary host-native reader is labeled `HOST_NATIVE` and is not an L2S1 backend. |
| `FixedWidthScan` | The reader checks the input digest, dimensions and contiguous ranges, then uses the indexed reader. |
| `DecodeScan` | The LLVM build checks the integer instructions and lowers the first-value and subsequent-value programs through the common L2S1 decode kernel. |
| `ExtendedExpression` | The scalar boundary checks function references, types and limits, normalizes the producer expression to an L2S1 `Plan`, and executes it through the shared LLVM scalar JIT. |

The default DuckDB build runs without LLVM. Enable `LOOM_UDF_JIT` for both
[`loom_apply` names](duckdb-udf.md), [compiled HTTP functions](duckdb-serve.md)
and [`DecodeScan`](duckdb-foozip.md). Without it, scalar UDF binding, HTTP
registration and listener startup return `backend_unavailable`. The experimental
Physical MLIR pipeline, reference executor and dedicated benchmark have been
removed; they are not alternative Loom backends.

## Control-plane stages

The adapters share stage vocabulary. Authorization uses the current call's
grants; preflight checks the complete L2S1 plan without opening input; binding
and execution apply fresh input and limits.

| Path | Validate / derive | Authorize / preflight | Bind / execute / release |
| --- | --- | --- | --- |
| L2S1 Substrait execution | Validate the canonical Plan, relation and expression profile, typed reads and static bounds. | Check host catalog/input grants and selected-backend support separately. | Bind fresh host inputs and `RunLimits`, execute the selected L2S1 path, publish buffered output only on success, then release state. |
| Substrait relational `Plan` | Validate the relation tree and derive function and source requirements. | Check host grants and selected-backend support separately. | Bind authorized sources, execute in the selected host adapter, then release host batches and connections. |
| Scalar `ExtendedExpression` UDF | Validate functions, types and expression-specific limits, then normalize to L2S1. | Check host file authorization on every bind and compile only a supported Plan through L2S1 JIT. | Bind constant, dictionary and valid NULL runs to the shared JIT, then release compiled code and output buffers. |
| MCP operation | Validate the closed operation and registration revision. | Authenticate and authorize the application operation, then preflight its application budgets. | Bind authorized application resources, execute, apply publication rules, then release operation state. |

`loom_ir::execution` provides `StaticBounds`. The L2S1 runtime owns
`HostPolicy`, `RunLimits` and backend selection. A host binds its policy via
`HostCatalog::with_policy` or the C handle constructor `loom_l2s1_load_with_policy`.
The default portable profile is permissive within L2S1. Explicit capability
and function lists restrict that profile. Column grants apply to the full
declared named-table schema. A host must still authorize the dataset, the
specific decoder and any release of sensitive results.

The [JIT](../crates/loom-jit) builds independently of the SQL and Kaitai
producers. The [DuckDB plan adapter](../contrib/duckdb-ext/plan) owns database
capability checks, source binding and final executable SQL. `ValidatedPlan`
retains the plan and validation facts. Some expression and relation helpers
still build temporary SQL fragments during the shared walk.

[MCP and compute workers](compute-node.md) use host-approved plan hashes and
dataset scopes. MCP HTTP operations and order-specific publication rules
remain separate host responsibilities.

### Authorize a new aggregate over a trusted record layout

The Rust runtime and the shared `loom` and `loom-runtime` commands support
an opt-in contract for anonymous fixed-stride integer records. A trusted host
chooses the layout, dataset, limits and allowed calculations. A submitter can
change the predicate or the calculation within those grants. Keep the policy
and its reference plan outside the submitter's control.

The [example policy](../assets/aggregate-policy/reading.json) permits reading
statistics on the [comparison layout](../scripts/compute-comparison/record.ksy).

```json
{
  "trusted_plan": "sensor.substrait",
  "allow_columns": ["reading"],
  "allow_aggregates": ["count", "sum", "avg"],
  "max_output_rows": 1
}
```

`trusted_plan` resolves relative to the policy file. The reference supplies
only the exact validated physical read, including the decoder bytes, field
order, endianness and base schema. Generate it from a reviewed layout.
Do not use the incoming plan itself as the trust anchor. The example reference
is a build of the repository's own `query.sql` and `record.ksy`.

With the JIT binaries built, try a fresh threshold without editing the policy.

```sh
work=$(mktemp -d)
policy=assets/aggregate-policy/reading.json
printf 'SELECT count(*), sum(reading) FROM sensor WHERE reading >= 21;\n' > "$work/query.sql"
target/release/loom compile "$work/query.sql" --schema scripts/compute-comparison/record.ksy \
  -o "$work/new.substrait"
target/release/loom-runtime verify "$work/new.substrait" --aggregate-policy "$policy" \
  --input "$work/absent.bin"
printf '\007\000\000\000\025\000\000\000' | target/release/loom-runtime run \
  "$work/new.substrait" --aggregate-policy "$policy" --stream --input -
```

Verification succeeds without opening the nonexistent input. The streamed
record contains ID 7 and reading 21 and produces `[[1,21]]`. The option
also applies to `read`. It is independent of the default portable profile
and combines with existing function, capability and runtime limits.

Rust callers use `HostPolicy::with_aggregate_policy(&reference, columns, aggregates)`
with a trusted `Program` and two nonempty lists of unique names. Call
`policy.authorize(&candidate)` before acquiring input and bind that same policy
through `HostCatalog::with_policy` for execution. The verifier permits only a
single record read, filters and projections, then a global aggregate at the root.
It checks every projection, condition, cast, CASE branch and measure, including
unused expressions. Any field outside the allowlist causes denial. Output
aliases carry no authority. Supported aggregate names are count, sum, avg,
min and max, subject to the profile's type restrictions. The row limit must
be exactly 1. Grouping, nested aggregates and raw projections are rejected.

The policy restricts the query's use of decoded values. A trusted decoder
still consumes the entire record and may validate other fields. A one-row
aggregate can reveal an allowed value for a singleton group. This feature
does not enforce minimum cohort sizes, bound information across queries or
authorize dataset access. The MCP hash grants and C interface are unchanged.

### Publication and structured support

L2S1 has three explicit publication contracts:

| Mode | Publication and failure contract |
| --- | --- |
| Whole-input buffered/final | Execute and encode the complete result before returning any rows. A decoding, execution, limit or output-encoding failure publishes zero rows. |
| Independent row windows | Each successfully returned window is published independently. A later window failure cannot retract earlier windows; the session or scan remains poisoned according to its existing contract. |
| Incremental record stream | `push` publishes no rows. Clean EOF, final decoding, execution, limit and output-encoding checks must all succeed before the sole result window is emitted, followed by END. |

`loom_runtime::PublicationMode`, `PublicationProgress` and
`PublicationError` describe these contracts for Rust hosts. Progress retains
`published_input_rows` and `published_output_rows`; current-window counts are
optional and are reported only when exactly known. A successfully accepted
window remains counted if a later callback or window fails. The C ABI exposes
the same counts through `LoomPublicationProgress`,
`loom_l2s1_stream_push_progress`, `loom_l2s1_stream_finish_progress` and
`loom_index_read_jit_usage_progress`. Existing stream error text also includes
the published counts.

`Program::support` and `BoundProgram::support` return a reusable `SupportResult`
with a concrete selected backend or component-specific limitations.
`SupportComponent` distinguishes common core execution, adapter normalization,
physical input and output representation; `SupportStatus` distinguishes
supported, disabled, unsupported and unexpected-error results. Adapters can
merge limitations without discarding their original layer. The C equivalent is
`loom_l2s1_support` plus `LoomL2S1SupportResult`, with detailed text in
`loom_l2s1_last_error`. Structural support does not authorize an input or prove
that execution within runtime limits will succeed.

A JIT label applies only to a path that actually selected and executed Loom
JIT. Both `loom_apply` names and compiled HTTP services use `LOOM_L2S1_JIT`.
The ordinary `loom_index_read` compatibility reader is explicitly `HOST_NATIVE`;
sharing validation or physical metadata does not make it an L2S1 backend.

A host-native sidecar routing result is a recommendation to the host,
not authorization to open or read the input. The host policy decides whether
fallback is allowed and must separately authorize the selected reader, input
identity and resource access. An explicitly selected Loom backend still must
execute the requested plan or return an error.

## What the host must check

A valid program can still read the wrong field. A BLAKE3 digest detects
changes relative to the supplied plan. Anyone able to replace both artifacts
can recompute the digest. Authenticate the producer, authorize access to the
inputs and keep them immutable throughout the query.

Loom provides policy-governed, bounded execution through separate structural
validation, host authorization, backend support checks and cumulative limits.
`RunLimits::max_scratch_bytes` independently bounds retained L2S1 JIT auxiliary
state, including hash-group indexes and stable-merge auxiliary rows; its
default is 128 MiB. Plain Filter/Project output rows are not retained scratch.
`max_output_bytes` covers auxiliary state plus result materialization.
These are logical execution budgets, not process-RSS limits: host input copies,
Arrow/IPC encoding, LLVM, DuckDB and Java allocations can add further memory.
Rust unit tests, backend differential tests and integration suites exercise
these mechanisms and their failure behavior. Native lowering, Arrow interop and
format readers have their own runtime regression coverage.

### File-bound programs

[FileProgram](../crates/loom-runtime/src/file.rs) imports the supported
[single-file profiles](program-distribution.md#read-a-file-with-its-plan).
The runner owns path resolution. The runtime retains the original plan hash,
file size and BLAKE3 digest alongside a private L2S1 program. The strict
`Program::load` entry point and the worker profile remain unchanged.

DecodeScan uses the verified first and subsequent instructions as DecodeInput.
A global aggregate with omitted mapping receives an explicit identity mapping.
The importer checks the full query before conversion and checks the output
schema again after L2S1 validation. The same full-scan minimum limits used by
`DecodeProgram` apply even if an aggregate returns one cell.

For a plain indexed or fixed-width read, the importer verifies all ranges,
then gathers byte spans into row order after checking the supplied file.
The staging buffer carries hidden null flags and string lengths. Its size
counts toward scratch in addition to JIT scratch. RecordInput performs scalar
decoding. CLI inspection reports the original physical profile and the
lowered program's policy requirements.

### Specialized JIT calls

The runtime checks the same `HostPolicy` and five `RunLimits` dimensions for
scalar batches, tensor projections and pinned decode windows. The unit of accounting is explicit.

| Rust entry | Authorization and budget |
| --- | --- |
| [ScalarProgram](../crates/loom-runtime/src/scalar.rs) | `load_authorized` checks the normalized plan before lowering. `run_authorized` checks the current policy and limits before each non-null batch of 1–16 homogeneous BIGINT, FLOAT or DOUBLE arguments. Charge a scan step plus the projection and its expression nodes per row, 8 input bytes per argument per row, one cell, 8 output bytes and 24 scratch bytes per row. |
| [TensorProgram](../crates/loom-runtime/src/tensor.rs) | The dedicated loader accepts only canonical L2S1 projections over the named `tensor(x,y)` input using `extension:loom:functions_tensor_v1`. Each call rechecks arithmetic, exact function and column grants, fallibility, [shape and work limits](../crates/loom-ir/src/tensor.rs), input/output bytes, output cells and staging plus 128 temporary doubles. |
| [DecodeProgram](../crates/loom-runtime/src/decode.rs) | `bind_authorized` analyzes both verified instruction sequences as a portable DecodeInput. It checks the whole scan before hashing or copying the supplied input. The kernel also verifies the original pinned envelope and digest. `read_authorized` checks the same whole-scan cost against the current limits on every window. Charge the pinned input length, one step and one cell per row, and 4 bytes each of output and staging per row. |

`run` uses the stored scalar grant and default limits. `read` uses the grant and
limits from binding. Hosts with changing permissions must use the authorized
methods with current policy or replace the handle. DuckDB selects arithmetic
and comparison for scalar calls and decode and arithmetic for pinned scans.
Its pinned scan profile retains the 4,194,304-row format ceiling. DuckDB owns
file access and SQL scheduling. These checks apply to the supplied buffers,
without tracking cumulative work across independent calls or SQL statements.
A failed window leaves its destination unchanged. Earlier successful windows
remain visible.

### Packed named input

[Program::packed_named_catalog](../crates/loom-runtime/src/packed.rs) converts a
host-supplied dotted name and packed bytes into a fresh host catalog. Binding
matches the entire name, checks the schema and reauthorizes the added decoder.
Required I32, I64, FP32 and FP64 values use little-endian order. Each Boolean
is a 0 or 1 byte. Its checked conversion also requires comparison permission.
Nullable and other field types have no packed layout. Native callers use the
same mapping for support checks, preflight, buffered execution and streaming.

## Embed Loom

The [runtime header](../crates/loom-ffi/include/loom.h) exposes the
`loom_l2s1_*` calls for C, Python and JNI clients. SQL, UDF, HTTP and indexed
file operations require the [DuckDB adapter](../contrib/duckdb-ext/rust/include/loom_duckdb.h)
and its library. See [workspace boundaries](architecture.md).

| Task | Entry points |
| --- | --- |
| Validate and execute an L2S1 Plan | `loom-runtime` Rust API; `loom run` for the standalone host |
| Compile a read-only relational query | `loom_plan_compile`, `loom_free_cstr` |
| Read indexed Arrow columns | `loom_index_open`, `loom_index_read`, `loom_index_close` |
| Execute an Indexed Project/Filter through L2S1 JIT | `loom_index_open_jit`, `loom_index_read_jit`, `loom_index_read_jit_usage`, `loom_index_read_jit_usage_progress` |
| Inspect structured L2S1 support | `Program::support`, `BoundProgram::support`, `loom_l2s1_support` |
| Run bounded record streams and retain publication counts | `loom_l2s1_stream_open`, `loom_l2s1_stream_push_progress`, `loom_l2s1_stream_finish_progress` |
| Normalize and execute a scalar expression through L2S1 JIT | `loom_udf_jit_load`, `loom_udf_jit_run`, `loom_udf_jit_close` |
| Release returned strings or buffers | `loom_free_cstr`, `loom_free_bytes` |

Only typed physical readers are exposed. Unregistered physical plans fail
closed; there is no alternate extraction, verification, routing or decode ABI.

## Where the code lives

| Directory | Responsibility |
| --- | --- |
| [crates](../crates) | Shared [IR](../crates/loom-ir), [typed reads](../crates/loom-decode), [LLVM JIT](../crates/loom-jit), [runtime](../crates/loom-runtime), [C ABI](../crates/loom-ffi) and [worker policy](../crates/loom-host). |
| [tools](../tools) | Developer CLI and the parser-free standalone worker. |
| [formats](../formats) | Source readers, format layouts and SDK adapters. |
| [contrib](../contrib) | [SQL and Kaitai producers](../contrib/sql-ext), [DuckDB](../contrib/duckdb-ext), pandas, Spark, MCP and the compute node. |
| [examples](../examples) | Sensor reporting demo. |
| [assets](../assets) | Runnable plans, example inputs and [shared version fixtures](../assets/versions/README.md). |
| [scripts](../scripts) | Build and integration checks. Crate-specific tests live with each crate. |

The [CLI](../tools/loom-cli) uses the [Lance layout reader](../formats/lance-layout)
and [SafeTensors layout reader](../formats/safetensors-layout) to generate
plans. The [Lance SDK adapter](../formats/lance-ingress) stays separate
so that building the CLI does not pull in the Rust Lance SDK.

For file bindings, use the [producer guide](substrait.md#bind-an-indexedscan-to-files).

## Test changes

Run from the repository root. Choose the checks for the components you changed.

| Command | Coverage |
| --- | --- |
| `python3 scripts/check-architecture.py` | Workspace dependencies, SDK isolation and transitive dependencies for runtime, FFI, compiler and the minimal CLI. |
| `cargo test --release --locked --workspace --no-default-features` | Default production workspace, including `loom-runtime` and the Lance SDK adapter. Requires `protoc` and `rg`. |
| `cargo test --release --locked -p loom-runtime --no-default-features` | L2S1 profile, NamedTable/VirtualTable/ExtensionTable behavior, evaluator and limits. |
| `cargo test --manifest-path fuzz/Cargo.toml --locked` | Deterministic buffered-JIT cold/warm and buffered/streaming JIT differential seeds and oracle checks. Coverage-guided runs additionally need nightly and cargo-fuzz; see [fuzz README](../fuzz/README.md). |
| `node conformance/kaitai/real-check.cjs --offline --suite core --jit` | Ten complete files across four original layouts, four stream chunk sizes per aggregate and 37 structural truncations. |
| `bash scripts/e2e-full.sh` | C ABI, workspace tests and Rust JIT with LLVM 22. |
| `bash scripts/duckdb-smoke-test.sh` | [DuckDB build](duckdb.md#build-and-test), SQL, UDF, HTTP and native runtime checks. Requires Python with Substrait bindings or `uv`. |
| `bash scripts/runtime-validation-test.sh` | Production L2S1, IR, Record, CLI and sensor runtime checks. |
