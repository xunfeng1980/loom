# Execution and verification

Loom takes inspiration from [AnyBlox](https://gienieczko.com/anyblox-paper).
A producer can ship a decoder alongside a data file. The consumer must
implement the [Substrait extensions](substrait.md) used by that decoder.
Loom supports a subset of Substrait and is still experimental.

## What runs

| Input | Validation and execution |
| --- | --- |
| [Relational `Plan`](substrait.md#run-a-complete-query-plan) | Loom checks supported operators, expressions, sources and physical leaves. DuckDB binds and executes the selected root. |
| [Portable `loom-program/1` Plan](program-distribution.md#choose-an-executor-on-the-development-machine) | Loom checks the input grant and budgets on every run. LLVM JIT and host DuckDB adapters execute different subsets. Auto accepts only JIT; unsupported automatic execution returns `backend_unavailable`. An explicit backend must run the requested plan or return an error. |
| [L2S1 `Plan`](substrait.md#l2s1-production-profile) | `substrait-l2core` validates standard relations, expressions, schemas and host requirements. `NamedTable` uses host catalog grants, `VirtualTable` carries rows, and registered `ExtensionTable` messages describe typed physical inputs. |
| `IndexedScan` | The native reader checks the schema, file bindings and byte spans before projecting Arrow columns. The explicit JIT adapter validates the same complete input, packs only referenced supported columns and executes Project/Filter through L2S1. |
| `FixedWidthScan` | The reader checks the input digest, dimensions and contiguous ranges, then uses the indexed reader. |
| `DecodeScan` | The LLVM build checks the integer instructions and lowers the first-value and subsequent-value programs through the common L2S1 decode kernel. |
| `ExtendedExpression` | The scalar validator checks function references, types and limits before emitting vector instructions for a DuckDB loop or LLVM JIT. |

The default DuckDB build runs without LLVM. Enable `LOOM_UDF_JIT` for
[`loom_apply_jit`](duckdb-udf.md), [compiled HTTP functions](duckdb-serve.md)
and [`DecodeScan`](duckdb-foozip.md). The separate `physical` feature isolates
experimental MLIR/LLVM templates from the default `jit` build. Their
ExecutionEngine route is currently disabled and returns `UNSUPPORTED`: on the
tested arm64 LLVM/MLIR 22 toolchain, engine creation crashed before symbol
lookup or C ABI invocation. Physical MLIR is not an available production
backend; input validation and checked non-LLVM reference tests remain enabled.

## Control-plane stages

The five execution paths share stage vocabulary, while their validators,
capabilities, evaluators and output representations remain path-specific.
Authorization uses the current call's grants; preflight checks plan support
without opening input; binding and execution apply fresh input and limits.

| Path | Validate / derive | Authorize / preflight | Bind / execute / release |
| --- | --- | --- | --- |
| L2S1 Substrait execution | Validate the canonical Plan, relation and expression profile, typed reads and static bounds. | Check host catalog/input grants and selected-backend support separately. | Bind fresh host inputs and `RunLimits`, execute the selected L2S1 path, publish buffered output only on success, then release state. |
| Substrait relational `Plan` | Validate the relation tree and derive function and source requirements. | Check host grants and selected-backend support separately. | Bind authorized sources, execute in the selected host adapter, then release host batches and connections. |
| Portable `loom-program/1` | Revalidate the canonical program and derive its closed requirements. | Recheck `HostPolicy` on every run; `prepare` performs pure-plan backend preflight. | Bind a fresh optional buffer and `Limits`, execute the pinned backend, then release owned cells and backend state. |
| Scalar `ExtendedExpression` UDF | Validate functions, types, steps and the expression-specific limits. | Apply the host UDF policy and compile only a supported expression. | Bind host vectors, execute the checked vector loop or shared L2S1 JIT, then release compiled code and output buffers. |
| MCP operation | Validate the closed operation and registration revision. | Authenticate and authorize the application operation, then preflight its application budgets. | Bind authorized application resources, execute, apply publication rules, then release operation state. |

`loom_ir_core::execution` defines the host-neutral `BackendSupport` and
`StageError` types plus minimal `StaticBounds` and `RunLimits`. Portable uses
these shared types through its existing `distribution::BackendCapability`
export. Its JSON wire representation and displayed preflight errors remain
unchanged.

### Publication and structured support

L2S1 has three explicit publication contracts:

| Mode | Publication and failure contract |
| --- | --- |
| Whole-input buffered/final | Execute and encode the complete result before returning any rows. A decoding, execution, limit or output-encoding failure publishes zero rows. |
| Independent row windows | Each successfully returned window is published independently. A later window failure cannot retract earlier windows; the session or scan remains poisoned according to its existing contract. |
| Incremental record stream | `push` publishes no rows. Clean EOF, final decoding, execution, limit and output-encoding checks must all succeed before the sole result window is emitted, followed by END. |

`substrait_l2core::PublicationMode`, `PublicationProgress` and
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
JIT. Ordinary `loom_apply` uses the verified C++ vector loop, and the ordinary
`loom_index_read` Indexed reader is native column projection; neither becomes
JIT merely because it shares validation or physical metadata with a JIT path.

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

## Embed Loom

The [C header](../crates/loom-ffi/include/loom.h) defines the ABI used by
the [DuckDB extension](../contrib/duckdb-ext).

| Task | Entry points |
| --- | --- |
| Validate and execute an L2S1 Plan | `substrait-l2core` Rust API; `loom run` for the standalone host |
| Compile a read-only relational query | `loom_plan_compile`, `loom_free_cstr` |
| Read indexed Arrow columns | `loom_index_open`, `loom_index_read`, `loom_index_close` |
| Execute an Indexed Project/Filter through L2S1 JIT | `loom_index_open_jit`, `loom_index_read_jit`, `loom_index_read_jit_usage`, `loom_index_read_jit_usage_progress` |
| Inspect structured L2S1 support | `Program::support`, `BoundProgram::support`, `loom_l2s1_support` |
| Run bounded record streams and retain publication counts | `loom_l2s1_stream_open`, `loom_l2s1_stream_push_progress`, `loom_l2s1_stream_finish_progress` |
| Validate and lower a scalar expression | `loom_udf_compile`, `loom_udf_jit_load`, `loom_udf_jit_run` |
| Release returned strings or buffers | `loom_free_cstr`, `loom_free_bytes` |

Only typed physical readers are exposed. Unregistered physical plans fail
closed; there is no alternate extraction, verification, routing or decode ABI.

## Where the code lives

| Directory | Responsibility |
| --- | --- |
| [crates](../crates) | Rust workspace. `substrait-l2core` owns the production L2S1 profile and evaluator. [IR core](../crates/loom-ir-core) and [scan extensions](../crates/loom-substrait-scan) define shared typed reads. [loom-ffi](../crates/loom-ffi) implements vector readers, scalar lowering and the supported C ABI. |
| [contrib](../contrib) | [DuckDB extension](../contrib/duckdb-ext) and [portable relational runtime](../contrib/sql-ext). |
| [assets](../assets) | Runnable plans, example inputs and [shared version fixtures](../assets/versions/README.md). |
| [scripts](../scripts) | Build and integration checks. Crate-specific tests live with each crate. |
| [benchmarks](../benchmarks/decoder) and [sandbox](../sandbox) | Standalone benchmark and isolation experiments. |

The [CLI](../crates/loom-cli) uses the [Lance layout reader](../crates/loom-lance-layout)
and [SafeTensors layout reader](../crates/loom-safetensors-layout) to generate
plans. The [Lance SDK adapter](../crates/loom-lance-ingress) stays separate
so that building the CLI does not pull in the Rust Lance SDK.

The [Vortex adapter](../crates/loom-vortex-ingress) exposes file metadata and
native value scans for comparison tests. Inspecting a valid file returns
its metadata with `Unsupported` for payload emission. Malformed input is
rejected. DuckDB's `loom_scan` has no Vortex producer.

For file bindings, use the [producer guide](substrait.md#bind-an-indexedscan-to-files).

## Test changes

Run from the repository root. Choose the checks for the components you changed.

| Command | Coverage |
| --- | --- |
| `cargo test --release --locked --workspace --no-default-features` | Default production workspace, including `substrait-l2core` and the Lance and Vortex SDK adapters. Requires `protoc` and `rg`. |
| `cargo test --release --locked -p substrait-l2core --no-default-features` | L2S1 profile, NamedTable/VirtualTable/ExtensionTable behavior, evaluator and limits. |
| `cargo test --manifest-path fuzz/Cargo.toml --locked` | Deterministic buffered-JIT cold/warm and buffered/streaming JIT differential seeds and oracle checks. Coverage-guided runs additionally need nightly and cargo-fuzz; see [fuzz README](../fuzz/README.md). |
| `cargo test --release --locked -p loom-mcap-ingress && python3 conformance/mcap/check.py` | Bounded MCAP M1 container checks and the real rosbag2 sample. |
| `node conformance/kaitai/real-check.cjs --offline --suite core` | Four original Kaitai layouts against independently sourced real-producer samples. |
| `bash scripts/e2e-full.sh` | C ABI, workspace tests and Rust JIT with LLVM/MLIR 22. |
| `bash scripts/duckdb-smoke-test.sh` | [DuckDB build](duckdb.md#build-and-test), SQL, UDF, HTTP and native runtime checks. Requires Python with Substrait bindings or `uv`. |
| `bash scripts/runtime-validation-test.sh` | Production L2S1, IR, Record, CLI and sensor runtime checks. |
