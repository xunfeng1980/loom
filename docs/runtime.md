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
| `Kernel` | The L2Core verifier checks bounded reads, loops, types and budgets. General programs run in the interpreter. A matching fixed-width reader can scan columns directly. |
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
| L2Core physical decode | Verify the Substrait physical extension, kernel, reads and static budgets. | Check host resource grants, then choose a supported lowering or reader. | Bind verified input identity, execute with host limits, then release buffers and reader state. |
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

Lean proofs cover modeled reads, loop effects, typed append events and
budgets, with separate checks for indexed ranges and FSST output bounds.
K compares acceptance and ordered read and append traces against the
[shared Rust cases](../crates/loom-ffi/tests/semantic_parity.rs). Both
run offline. The parser, Rust implementation, generated native code, Arrow
ABI and format readers are outside these proofs.

## Embed Loom

The [C header](../crates/loom-ffi/include/loom.h) defines the ABI used by
the [DuckDB extension](../contrib/duckdb-ext).

| Task | Entry points |
| --- | --- |
| Extract a plan, verify it and choose a reader | `loom_extract`, `loom_verify`, `loom_verify_json`, `loom_route` |
| Export Arrow IPC or Arrow C Data | `loom_decode`, `loom_decode_carray` |
| Compile a read-only query | `loom_plan_compile`, `loom_free_cstr` |
| Fill fixed-width vectors | `loom_scan_open`, `loom_scan_read`, `loom_scan_close` |
| Read indexed Arrow columns | `loom_index_open`, `loom_index_read`, `loom_index_close` |
| Validate and lower a scalar expression | `loom_udf_compile` |
| Release returned strings or buffers | `loom_free_cstr`, `loom_free_bytes` |

## Where the code lives

| Directory | Responsibility |
| --- | --- |
| [crates](../crates) | Rust workspace. [IR core](../crates/loom-ir-core) and [scan extensions](../crates/loom-substrait-scan) define the read profiles. [loom-ffi](../crates/loom-ffi) implements the interpreter, vector readers, scalar lowering and C ABI. |
| [contrib](../contrib) | [DuckDB extension](../contrib/duckdb-ext) and [K and Lean models](../contrib/kloom). |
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

Rust callers of the former `loom-interp` wrapper can use
`loom_ffi::interp::l2core_interp` with the default features disabled. For file
bindings, use the [producer guide](substrait.md#bind-a-kernel-or-indexedscan-to-files).
The old `bind_content_hash_to_*` helpers and Vortex embed stub never wrote a binding.

## Test changes

Run from the repository root. Choose the checks for the components you changed.

| Command | Coverage |
| --- | --- |
| `cargo test --release --locked --workspace --no-default-features` | Rust workspace including the Lance and Vortex SDK adapters. Requires `protoc` and `rg`. |
| `cargo test --manifest-path fuzz/Cargo.toml --locked` | Deterministic interpreter/JIT differential seeds and oracle checks. Coverage-guided runs additionally need nightly and cargo-fuzz; see [fuzz README](../fuzz/README.md). |
| `cargo test --release --locked -p loom-mcap-ingress && python3 conformance/mcap/check.py` | Bounded MCAP M1 container checks and the real rosbag2 sample. |
| `node conformance/kaitai/real-check.cjs --offline --suite core` | Four original Kaitai layouts against independently sourced real-producer samples. |
| `python3 conformance/formal/check_coverage.py` | Machine-readable evidence categories, scoped claims and local documentation links. |
| `bash scripts/e2e-full.sh` | C ABI, workspace tests, Rust JIT with LLVM/MLIR 22, and K when installed. |
| `bash scripts/duckdb-smoke-test.sh` | [DuckDB build](duckdb.md#build-and-test), SQL, UDF, HTTP and interpreter checks. Requires Python with Substrait bindings or `uv`. |
| `bash scripts/full-verifier-test.sh` | Lean, Rust validation, CLI rejection and sensor tests. |

The [formal verification guide](../contrib/kloom/docs/SEMANTICS.md) covers the
required tools and the standalone K check.
