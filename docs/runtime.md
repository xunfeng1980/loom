# Execution and verification

Loom takes inspiration from [AnyBlox](https://gienieczko.com/anyblox-paper).
A producer can ship a decoder alongside a data file. The consumer must
implement the [Substrait extensions](substrait.md) used by that decoder.
Loom supports a subset of Substrait and is still experimental.

## What runs

| Input | Validation and execution |
| --- | --- |
| [Relational `Plan`](substrait.md#run-a-complete-query-plan) | Loom checks supported operators, expressions, sources and physical leaves. DuckDB binds and executes the selected root. |
| [Portable `loom-program/1` Plan](program-distribution.md#choose-an-executor-on-the-development-machine) | Loom checks the input grant and budgets on every run. The interpreter, LLVM JIT and host DuckDB adapter can execute different subsets. An explicit backend must run the requested plan or return an error. |
| [L2S1 `Plan`](substrait.md#l2s1-production-profile) | `substrait-l2core` validates standard relations, expressions, schemas and host requirements. `NamedTable` uses host catalog grants, `VirtualTable` carries rows, and registered `ExtensionTable` messages describe typed physical inputs. |
| `IndexedScan` | The reader checks the schema, file bindings and byte spans before projecting Arrow columns. |
| `FixedWidthScan` | The reader checks the input digest, dimensions and contiguous ranges, then uses the indexed reader. |
| `DecodeScan` | The LLVM build checks the integer instructions and compiles the first-value and subsequent-value programs. |
| `ExtendedExpression` | The scalar validator checks function references, types and limits before emitting vector instructions for a DuckDB loop or LLVM JIT. |

The default DuckDB build runs without LLVM. Enable `LOOM_UDF_JIT` for
[`loom_apply_jit`](duckdb-udf.md), [compiled HTTP functions](duckdb-serve.md)
and [`DecodeScan`](duckdb-foozip.md). The separate Rust MLIR/LLVM backend
is tested offline against the interpreter.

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
| Scalar `ExtendedExpression` UDF | Validate functions, types, steps and the expression-specific limits. | Apply the host UDF policy and compile only a supported expression. | Bind host vectors, execute the interpreter or JIT, then release compiled code and output buffers. |
| MCP operation | Validate the closed operation and registration revision. | Authenticate and authorize the application operation, then preflight its application budgets. | Bind authorized application resources, execute, apply publication rules, then release operation state. |

`loom_ir_core::execution` defines the host-neutral `BackendSupport` and
`StageError` types plus minimal `StaticBounds` and `RunLimits`. Portable uses
these shared types through its existing `distribution::BackendCapability`
compatibility export. Its JSON wire representation and displayed preflight
errors remain unchanged. The other paths retain their current execution APIs.

A `HostNativeReader` sidecar routing result is a recommendation to the host,
not authorization to open or read the input. The host policy decides whether
fallback is allowed and must separately authorize the selected reader, input
identity and resource access. An explicitly selected Loom backend still must
execute the requested plan or return an error.

## What the host must check

A valid program can still read the wrong field. A BLAKE3 digest detects
changes relative to the supplied plan. Anyone able to replace both artifacts
can recompute the digest. Authenticate the producer, authorize access to the
inputs and keep them immutable throughout the query.

A production-subject L2S1 Lean model covers normalized VirtualTable, Filter and
explicit-emit Project programs over nullable integer and Boolean expressions.
Its general theorems relate successful bounded execution to a separate
unbudgeted relation executor that shares the modeled scalar primitives, and
establish schema, nullability and resource properties inside that model. A separate K definition compares finite value, status and
step traces with the production Rust entry point. These results do not establish
a refinement from Substrait parsing or the Rust implementation, and do not cover
NamedTable, physical inputs, floating point, text, Arrow, FFI, JIT or DuckDB.

Reference-only Lean proofs cover modeled legacy L2Core reads, loop effects,
typed append events and budgets. A separate pure-append theorem relates accepted
Lean executions to a K-style chronological reference trace under its stated
assumptions. Indexed proofs cover modeled ranges and FSST output bounds; Record
layout checks remain executable Rust evidence. Legacy K compares acceptance and
ordered read and append traces with the explicitly selected reference crate.
The parser, Rust implementations, generated native code, Arrow ABI and format
readers remain outside all of these model proofs.

## Embed Loom

The [C header](../crates/loom-ffi/include/loom.h) defines the ABI used by
the [DuckDB extension](../contrib/duckdb-ext).

| Task | Entry points |
| --- | --- |
| Validate and execute an L2S1 Plan | `substrait-l2core` Rust API; `loom run` for the standalone host |
| Compile a read-only relational query | `loom_plan_compile`, `loom_free_cstr` |
| Read indexed Arrow columns | `loom_index_open`, `loom_index_read`, `loom_index_close` |
| Validate and lower a scalar expression | `loom_udf_compile` |
| Release returned strings or buffers | `loom_free_cstr`, `loom_free_bytes` |

The retired Kernel extraction, verification, routing and decode ABI is not a
fallback for L2S1 or Indexed readers. Bare and bound legacy Kernel plans fail
closed.

## Where the code lives

| Directory | Responsibility |
| --- | --- |
| [crates](../crates) | Rust workspace. `substrait-l2core` owns the production L2S1 profile and evaluator. [IR core](../crates/loom-ir-core) and [scan extensions](../crates/loom-substrait-scan) define shared typed reads. [loom-ffi](../crates/loom-ffi) implements vector readers, scalar lowering and the supported C ABI. |
| [contrib](../contrib) | [DuckDB extension](../contrib/duckdb-ext), [portable relational runtime](../contrib/sql-ext) and [K and Lean models](../contrib/kloom). `l2core-reference` is a separate, explicitly selected test workspace outside the default production workspace. |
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
Production crates must not depend on `contrib/l2core-reference`; the legacy
interpreter, decoder and full verifier are test-oracle code only. The production
residue and dependency scan enforces this single-path boundary.

## Test changes

Run from the repository root. Choose the checks for the components you changed.

| Command | Coverage |
| --- | --- |
| `cargo test --release --locked --workspace --no-default-features` | Default production workspace, including `substrait-l2core` and the Lance and Vortex SDK adapters. Requires `protoc` and `rg`; the legacy reference is excluded. |
| `cargo test --release --locked -p substrait-l2core --no-default-features` | L2S1 profile, NamedTable/VirtualTable/ExtensionTable behavior, evaluator, limits and legacy rejection tests. |
| `bash conformance/formal/run-reference-tests.sh` | Independent legacy Rust and Lean differential tests through `contrib/l2core-reference/Cargo.toml` only. A missing manifest is a TODO failure. |
| `python3 conformance/formal/check-production-residue.py` | Production source and reachable normal/build dependency scan for legacy L2Core execution APIs and reference packages. |
| `cargo test --manifest-path fuzz/Cargo.toml --locked` | Deterministic interpreter/JIT differential seeds and oracle checks. Coverage-guided runs additionally need nightly and cargo-fuzz; see [fuzz README](../fuzz/README.md). |
| `cargo test --release --locked -p loom-mcap-ingress && python3 conformance/mcap/check.py` | Bounded MCAP M1 container checks and the real rosbag2 sample. |
| `node conformance/kaitai/real-check.cjs --offline --suite core` | Four original Kaitai layouts against independently sourced real-producer samples. |
| `python3 conformance/formal/check_coverage.py` | Machine-readable evidence categories, scoped claims and local documentation links. |
| `bash scripts/e2e-full.sh` | C ABI, workspace tests, Rust JIT with LLVM/MLIR 22, and K when installed. |
| `bash scripts/duckdb-smoke-test.sh` | [DuckDB build](duckdb.md#build-and-test), SQL, UDF, HTTP and interpreter checks. Requires Python with Substrait bindings or `uv`. |
| `bash scripts/full-verifier-test.sh` | Production L2S1, scoped Lean/Indexed/Record checks, CLI and sensor tests. |
| `bash contrib/kloom/scripts/l2s1-diff.sh` | Standalone L2S1 K corpus and strict K/Rust/Lean shared differential vectors. Requires K Framework and Lean. |

The [formal verification guide](../contrib/kloom/docs/SEMANTICS.md) covers the
required tools and the standalone K check.
