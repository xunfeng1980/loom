<!-- GSD:project-start source:PROJECT.md -->

## Project

**Loom — policy-governed, bounded execution for Substrait queries, expressions and decoders**

Loom is an experimental, distribution-oriented execution system. A producer can
ship a small Substrait plan beside its data; the consumer validates the plan,
checks host-owned grants and limits, and only then opens the input. Supported
programs can run on optional LLVM JIT or DuckDB adapters, depending on the plan
and build features. Other plans fail with `backend_unavailable`.

Current public wire format: **Substrait 0.110.0 Protobuf**. The main paths are
the `substrait-l2core/1` L2S1 profile, read-only relational `Plan`, portable
`loom-program/1`, typed physical read extensions, scalar `ExtendedExpression`,
and resumable record decoding. L2S1 accepts host-bound `NamedTable`, embedded
`VirtualTable`, and registered `ExtensionTable` reads. The standalone ARM64
Linux runtime validates and inspects plans without a SQL parser, YAML parser,
DuckDB, LLVM, Python, shared libraries, or compiler; relation execution requires
a native JIT or host adapter.

**Core value:** Ship the decoder with the data without giving the producer
control of host paths, capabilities, executor selection, or resource limits.
Unsupported plans and malformed inputs must fail closed. An explicitly selected
backend must execute the requested plan or return an error; it must not silently
fall back to another backend.

### Current scope and limits

- The standalone SQL and Kaitai Struct frontends implement documented subsets,
  not complete SQL or Kaitai compatibility.
- Streaming supports sequential JIT global record aggregates without row
  windows, with explicitly documented support boundaries.
- Runtime assurance comes from executable validation, host-owned policy,
  cumulative limits, and differential and integration tests.
- BLAKE3 digests detect accidental changes; they do not authenticate a producer.
- Unsupported physical routes and artifacts are rejected without execution or
  fallback. Producers use standard Substrait and the registered typed reads.

### Constraints

- **Core:** Rust workspace; `loom-ir-core` remains `#![forbid(unsafe_code)]`,
  Arrow-free, and container/packaging-free.
- **Interop:** Apache Arrow C Data Interface at the Rust↔C++ FFI boundary.
- **Host boundary:** The host owns file paths, input buffers, capabilities,
  function grants, backend selection, and limits. Recheck them on every run.
- **Dependency boundary:** Vortex belongs only in `loom-vortex-ingress`; the
  Lance SDK stays in its adapter and must not leak into layout readers or the CLI.
- **Frontend boundary:** SQL/YAML parsers are optional development features and
  must not enter the portable device runtime.
- **Native boundary:** Keep `unsafe` confined to FFI/JIT adapters, document every
  pointer and buffer invariant, and differential-test buffered and streaming JIT
  or host-native execution. Treat generated native code as runtime-tested execution.
- **Single production path:** `substrait-l2core` owns L2S1 execution.
  Production source and normal/build dependencies must not contain alternate
  decoders, interpreters or full verifiers.
- **Scope discipline:** Prefer narrow, verified vertical slices over broad format
  coverage or unverified execution paths.

<!-- GSD:project-end -->

<!-- GSD:stack-start source:research/STACK.md -->

## Technology Stack

| Technology | Version / profile | Purpose |
| --- | --- | --- |
| Rust | pinned by `rust-toolchain.toml` | Verified plans, readers, JIT and host adapters |
| Substrait Protobuf | `substrait-prost = 0.110.0`, `prost = 0.14` | Public query, expression, physical-read and portable-program wire format |
| Arrow family | `58.3.0`, one version across the workspace | Typed arrays and C Data Interface interop |
| DuckDB | `1.5.3` | C++ extension, host adapter, native result oracle |
| SQL frontend | `sqlparser = 0.61.0`, optional `frontend` feature | Bounded standalone SQL-to-Substrait compiler |
| Kaitai frontend | `yaml-rust2 = 0.13.0`, optional `frontend` feature | Checked Kaitai Struct subset compiler |
| LLVM / MLIR | optional JIT features; LLVM/MLIR 22 in full native checks | Native scalar, record and decoder execution |
| Lance | `7.0.0`, isolated SDK adapter | Versioned Lance comparison and ingress |
| Vortex | `0.74.0`, isolated ingress crate | Metadata and native comparison only; no DuckDB Vortex producer |
| Node.js | 22+ for Kaitai conformance | Official Kaitai compiler/runtime oracle |

Do not mix Arrow implementations across the FFI boundary. Do not move file,
network, parser, or SDK dependencies into the portable runtime merely to widen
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
| `crates/substrait-l2core` | Production `substrait-l2core/1` L2S1 profile, canonical Substrait validation, NamedTable/VirtualTable/ExtensionTable requirements and JIT execution |
| `crates/loom-ir-core` | Shared Substrait relational validation, Indexed types and checks, execution control types and host-neutral runtime ABI; no alternate physical execution |
| `crates/loom-substrait-scan` | Typed physical scan extensions, checked Record layouts, buffered and resumable decoding |
| `crates/loom-mcap-ingress` | Host-owned, bounded MCAP container and uncompressed-chunk validation; compressed payloads remain outside M1 |
| `crates/loom-ffi` | Supported Indexed/Arrow readers, scalar lowering and C ABI without alternate physical fallback |
| `crates/loom-cli` | Plan generation, validation, inspection and DuckDB-facing CLI |
| `contrib/sql-ext` | Optional SQL/Kaitai compilers, portable `Program`, policy, JIT, streaming events and DuckDB adapters |
| `contrib/duckdb-ext` | C++ DuckDB extension and its thin Rust boundary |
| `conformance` | Versioned portable fixtures, backend parity, and real-producer Kaitai and MCAP samples |
| `fuzz` | Independent cargo-fuzz workspace for buffered/streaming JIT differential checks; never a production dependency |
| `assets` | Runnable plans, example inputs and shared version fixtures |
| `scripts` | Build, integration, distribution and large-stream checks |

See `docs/runtime.md` for verification boundaries, `docs/substrait.md` for wire
profiles, and `docs/program-distribution.md` for portable execution and streaming.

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
CARGO_TARGET_DIR=target/spark-jit-tests cargo test --release --locked -p substrait-l2core --features jit --test extended
mvn --batch-mode --no-transfer-progress -f contrib/spark-ext/pom.xml test
```

The Ubuntu gate is `.github/workflows/spark-jni.yml`.

### Common focused checks

```sh
cargo test --release --locked -p substrait-l2core --no-default-features
cargo test --release --locked -p loom-substrait-scan
cargo test --release --locked -p loom-sql --no-default-features --features portable
cargo test --release --locked -p loom-sql --features jit
cargo test --release --locked -p loom-mcap-ingress
cargo test --manifest-path fuzz/Cargo.toml --locked
node conformance/kaitai/check.cjs --offline --jit
node conformance/kaitai/real-check.cjs --offline --suite core
python3 conformance/mcap/check.py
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
