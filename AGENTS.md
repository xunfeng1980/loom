<!-- GSD:project-start source:PROJECT.md -->

## Project

**Loom — policy-governed, bounded execution for Substrait queries, expressions and decoders**

Loom is an experimental JIT execution engine for exactly one program
representation: `substrait-l2core/1`. A producer normalizes SQL, Kaitai, scalar
expressions and physical layouts into that profile. The consumer validates the
complete plan, checks host-owned grants and limits, and only then opens input.
Fully supported plans execute through the common LLVM JIT runtime. Other plans
may be delegated to the host during planning; explicit JIT and execution errors
never fall back.

The public wire format is **Substrait 0.110.0 Protobuf** with producer
`substrait-l2core/1`. L2S1 accepts host-bound `NamedTable`, embedded
`VirtualTable`, and registered `ExtensionTable` reads. Indexed, Record and
Decode payloads exist only within those typed reads. JIT Reader and Compute are
lowerings of the same plan, not separate backends. There is no portable
`loom-program/1` executor, NativeIndexed backend, independent scalar executor,
physical MLIR pipeline, or inspect-only device runtime.

**Core value:** Ship the decoder with the data without giving the producer
control of host paths, capabilities, executor selection, or resource limits.
Unsupported plans and malformed inputs must fail closed. An explicitly selected
backend must execute the requested plan or return an error; it must not silently
fall back to another backend.

### Current scope and limits

- The standalone SQL and Kaitai Struct frontends implement documented subsets,
  not complete SQL or Kaitai compatibility.
- Streaming supports sequential JIT global record aggregates without row
  windows, including bounded headers. Total-length-dependent fields and
  full-row output require buffering. Explicit streaming has host-owned total input
  and per-record budgets instead of the buffered 64 MiB whole-input ceiling.
- Record JIT supports independent NULL validity, finite FP32/FP64, UTF-8/bytes,
  mixed-endian nested and conditional fields, bounded substreams and owned
  outputs. Coverage claims require actual JIT execution and an independent
  oracle match; projections are not original-schema compatibility.
- Runtime assurance comes from executable validation, host-owned policy,
  cumulative limits, and differential and integration tests.
- BLAKE3 digests detect accidental changes; they do not authenticate a producer.
- Unsupported physical routes and artifacts are rejected without execution or
  fallback. Producers use standard Substrait and the registered typed reads.

### Constraints

- **Core:** Rust workspace; `loom-ir` remains `#![forbid(unsafe_code)]`,
  Arrow-free, and container/packaging-free.
- **Interop:** Apache Arrow C Data Interface at the Rust↔C++ FFI boundary.
- **Host boundary:** The host owns file paths, input buffers, capabilities,
  function grants, backend selection, and limits. Recheck them on every run.
- **Dependency boundary:** the Lance SDK stays in its adapter and must not leak
  into layout readers or the CLI. Vortex and MCAP components are retired.
- **Frontend boundary:** SQL/YAML parsers are optional producer features and
  must emit `substrait-l2core/1`, never a second program representation.
- **Native boundary:** Keep `unsafe` confined to FFI/JIT adapters, document every
  pointer and buffer invariant, and differential-test buffered and streaming JIT
  or host-native execution. Treat generated native code as runtime-tested execution.
- **Single production path:** `loom-runtime` owns L2S1 validation and JIT
  execution. Production source must not contain alternate plan representations
  or hidden Loom-native executors. Explicit host delegation is outside this
  runtime and must remain labeled and plan-time only.
- **Scope discipline:** Prefer narrow, verified vertical slices over broad format
  coverage or unverified execution paths.

<!-- GSD:project-end -->

<!-- GSD:stack-start source:research/STACK.md -->

## Technology Stack

| Technology | Version / profile | Purpose |
| --- | --- | --- |
| Rust | pinned by `rust-toolchain.toml` | Verified plans, readers, JIT and host adapters |
| Substrait Protobuf | `substrait-prost = 0.110.0`, `prost = 0.14` | The sole L2S1 query, expression and typed physical-read wire format |
| Arrow family | `58.3.0`, one version across the workspace | Typed arrays and C Data Interface interop |
| DuckDB | `1.5.3` | C++ extension, host adapter, native result oracle |
| SQL frontend | `sqlparser = 0.61.0`, optional `frontend` feature | Bounded standalone SQL-to-Substrait compiler |
| Kaitai frontend | `yaml-rust2 = 0.13.0`, optional `frontend` feature | Checked Kaitai Struct subset compiler |
| LLVM | optional JIT feature; LLVM 22 in full native checks | Native scalar, indexed, record and decoder execution |
| Lance | `7.0.0`, isolated SDK adapter | Versioned Lance comparison and ingress |
| Node.js | 22+ for Kaitai conformance | Official Kaitai compiler/runtime oracle |

Do not mix Arrow implementations across the FFI boundary. Do not move file,
network, parser, or SDK dependencies into the L2S1 runtime merely to widen
coverage. Preserve `panic = "unwind"` and panic containment at extern C entry
points; see the rationale in `Cargo.toml` and `crates/loom-ffi`.

<!-- GSD:stack-end -->

<!-- GSD:conventions-start source:CONVENTIONS.md -->

## Conventions

- Make minimal changes that preserve the checked-plan and host-authorization
  boundaries. Add regression tests with every semantic or wire-format change.
- Structural validation, DuckDB capability checks, and host authorization are
  separate stages; do not treat one as evidence of the others.
- Never discard validation of hidden or unselected fields during native lowering.
- Budgets are host-owned and cumulative within an execution or stream session.
  A failed session is poisoned and cannot resume.
- Buffered execution publishes no rows on failure. Explicit row windows may
  publish earlier independent results; later failure must be documented and tested.
- Keep compatibility claims precise: projections and synthetic samples are not
  full original-schema or real-world format compatibility.
- Run focused tests for changed components, then the relevant integration gates.
  Do not claim CI, DuckDB, or ARM64 coverage unless it actually ran.

<!-- GSD:conventions-end -->

<!-- GSD:architecture-start source:ARCHITECTURE.md -->

## Architecture

| Path | Responsibility |
| --- | --- |
| `crates/loom-runtime` | Production `substrait-l2core/1` L2S1 profile, canonical Substrait validation, NamedTable/VirtualTable/ExtensionTable requirements and JIT execution |
| `crates/loom-ir` | Shared Substrait relational validation, Indexed types and checks, execution control types and host-neutral runtime ABI; no alternate physical execution |
| `crates/loom-decode` | Typed physical scan extensions, checked Record layouts, buffered and resumable decoding |
| `crates/loom-ffi` | L2S1 C ABI, policy JSON, Arrow C Data and IPC interchange |
| `tools/loom-cli` | Plan generation, validation, inspection, submission and DuckDB-facing CLI |
| `tools/loom-runner` | Standalone L2S1 run and inspect host, built without the frontend |
| `crates/loom-host` | Shared grant and budget checks and bounded worker supervision |
| `contrib/mcp-server` | MCP tools and host configuration |
| `formats/` | Format layouts and SDK adapters |
| `examples/sensor` | Standalone sensor report demonstration |
| `contrib/compute-node` | Authenticated loopback supervisor for per-request runtime workers |
| `contrib/sql-ext` | SQL/Kaitai L2S1 producers |
| `crates/loom-jit` | Parser-free LLVM lowering, execution and streaming |
| `contrib/duckdb-ext/plan` | DuckDB relational capabilities, source binding and final SQL |
| `contrib/duckdb-ext` | C++ extension, Rust SQL/UDF, HTTP service and indexed Arrow readers |
| `conformance` | Versioned L2S1 fixtures, JIT differential checks and real-producer Kaitai samples |
| `fuzz` | Independent cargo-fuzz workspace for buffered/streaming JIT differential checks; never a production dependency |
| `assets` | Runnable plans, example inputs and shared version fixtures |
| `scripts` | Build, integration, distribution and large-stream checks |

See `docs/runtime.md` for verification boundaries, `docs/substrait.md` for the
single wire profile, and `docs/program-distribution.md` for L2S1 production,
execution and streaming.

### Spark JNI

`contrib/spark-ext` hosts the Java 17/JNI bridge documented in `docs/spark.md`.
Its `NativeProgram` API accepts host-owned bytes (with zero-heap-copy direct
`ByteBuffer` input), returns Arrow IPC or an owned `NativeArrowBatch`, and
supports explicit JIT or automatic JIT-only selection. `INTERPRETER` is rejected.
Whole-plan preflight performs no input execution, and explicit JIT never falls
back. `NativeStream` adds bounded push/finish sessions for global record
aggregates without row windows. Java owns programs, streams and batches through
`AutoCloseable`; calls on one instance are serialized. Rust panics are contained
at the C boundary, but native crashes still terminate the executor JVM.

`SparkPlanRunner` converts Project/Filter, global and grouped Aggregate, and
Sort plans. Automatic execution preflights the complete plan and returns the
original Spark Dataset on conversion or JIT-support failure; its report
distinguishes Loom JIT from Spark native. Execution failures never retry on
Spark. The host must authorize every input and supply fresh `RunLimits` on every
run. `NamedTable` requires an exact host-supplied logical name plus packed input
bytes. `LocalFiles` requires one exact `file://` URI, host path, length and
BLAKE3 grant; globs, directories and other schemes are denied, and trusted Java
code checks the regular file and digest after authorization. Neither a plan nor
Spark's ambient catalog grants access. Keep validation, authorization and
execution separate; no DuckDB fallback is available.

Build and test from the repository root with a Java 17 JDK and LLVM/MLIR 22:

```sh
CC=clang bash contrib/spark-ext/build.sh
CARGO_TARGET_DIR=target/spark-no-jit-tests cargo build --release --locked -p loom-ffi --no-default-features
CARGO_TARGET_DIR=target/spark-no-jit-tests cargo test --release --locked -p loom-ffi --no-default-features
cargo build --release --locked -p loom-ffi --no-default-features --features jit
CARGO_TARGET_DIR=target/spark-jit-tests cargo test --release --locked -p loom-runtime --features jit --test extended
mvn --batch-mode --no-transfer-progress -f contrib/spark-ext/pom.xml test
```

The Ubuntu gate is `.github/workflows/spark-jni.yml`.

### Common focused checks

```sh
cargo test --release --locked -p loom-runtime --no-default-features
cargo test --release --locked -p loom-decode
cargo test --release --locked -p loom-sql --no-default-features
cargo test --release --locked -p loom-jit -p loom-sql --features jit
cargo test --manifest-path fuzz/Cargo.toml --locked
node conformance/kaitai/check.cjs --offline --jit
node conformance/kaitai/real-check.cjs --offline --suite core --jit
python3 scripts/stream-input.py
```

The Kaitai and large-stream commands require their documented dependencies and a
release CLI. For broader changes, use the workspace, DuckDB, runtime-validation
and CI commands listed in `docs/runtime.md` and `.github/workflows/ci.yml`.

<!-- GSD:architecture-end -->

<!-- GSD:skills-start source:skills/ -->

## Project Skills

No project skills found. Add skills to any of: `.Codex/skills/`, `.agents/skills/`, `.cursor/skills/`, `.github/skills/`, or `.codex/skills/` with a `SKILL.md` index file.
<!-- GSD:skills-end -->

<!-- GSD:workflow-start source:GSD defaults -->

## GSD Workflow Enforcement

Before using Edit, Write, or other file-changing tools, start work through a GSD command so planning artifacts and execution context stay in sync.

Use these entry points:

- `/gsd-quick` for small fixes, doc updates, and ad-hoc tasks
- `/gsd-debug` for investigation and bug fixing
- `/gsd-execute-phase` for planned phase work

Do not make direct repo edits outside a GSD workflow unless the user explicitly asks to bypass it.
<!-- GSD:workflow-end -->

<!-- GSD:profile-start -->

## Developer Profile

> Profile not yet configured. Run `/gsd-profile-user` to generate your developer profile.
> This section is managed by `generate-Codex-profile` -- do not edit manually.
<!-- GSD:profile-end -->
