# Spark JNI

The Spark module embeds Loom's `substrait-l2core/1` runtime in a Java 17
process. [`SparkPlanRunner`](../contrib/spark-ext/src/main/java/io/loom/spark/SparkPlanRunner.java)
converts supported Spark SQL plans and authorizes temporary views or one exact
local file. The lower-level
[`NativeProgram`](../contrib/spark-ext/src/main/java/io/loom/spark/NativeProgram.java)
loads a binary Substrait `Plan`, accepts host-authorized input and fresh
execution limits, and returns Apache Arrow IPC or an owned Arrow C Data batch.
[`NativeStream`](../contrib/spark-ext/src/main/java/io/loom/spark/NativeStream.java)
adds bounded incremental input and final aggregate events. Spark task code can
use these APIs on executors; table registration, file grants and Spark session
policy remain host responsibilities.

## Architecture

| Layer | Path | Responsibility |
| --- | --- | --- |
| Spark SQL adapter | [`contrib/spark-ext/src/main/java/io/loom/spark/SparkPlanRunner.java`](../contrib/spark-ext/src/main/java/io/loom/spark/SparkPlanRunner.java) | Spark 4 plan conversion, temporary-view and local-file authorization, record packing, Arrow decoding, streaming finalization and Spark result datasets |
| Java native API | [`contrib/spark-ext/src/main/java/io/loom/spark/NativeProgram.java`](../contrib/spark-ext/src/main/java/io/loom/spark/NativeProgram.java) | Java 17 API, explicit backend selection, direct `ByteBuffer` handling, per-program synchronization and `LoomException` failures |
| Arrow and streaming owners | [`NativeArrowBatch`](../contrib/spark-ext/src/main/java/io/loom/spark/NativeArrowBatch.java), [`NativeStream`](../contrib/spark-ext/src/main/java/io/loom/spark/NativeStream.java) | Arrow C Data ownership, reusable vector roots, bounded push/finish sessions, window events and poisoned-session handling |
| JNI bridge | [`contrib/spark-ext/native/loom_spark_jni.c`](../contrib/spark-ext/native/loom_spark_jni.c) | C11 JNI entry points, Java array/direct-buffer access, native-to-Java result copies and exception translation |
| Stable C ABI | [`contrib/spark-ext/native/loom_l2s1.h`](../contrib/spark-ext/native/loom_l2s1.h), [`loom_l2s1_carray.h`](../contrib/spark-ext/native/loom_l2s1_carray.h), [`crates/loom-ffi/src/l2s1.rs`](../crates/loom-ffi/src/l2s1.rs) | ABI version 1, opaque program/stream tokens, per-call limits, backend selection, Arrow output and panic containment |
| Execution | `substrait-l2core` | Plan validation, host catalog binding, bounded JIT execution, typed result cells and stream finalization |

`NativeProgram.load` validates and retains an immutable `Program`. `preflight`
resolves whole-plan backend support without executing input. Each `run` binds a
new host catalog and `RunLimits`, executes the selected backend, and builds one
Arrow `RecordBatch`. IPC runs serialize a complete stream; C Data runs transfer
an owned struct array and schema to `NativeArrowBatch`. Backend `INTERPRETER` is
rejected with `backend_unavailable`. Backend `JIT` requires a JIT build and a
supported plan; preflight or execution failures are returned directly. `AUTO`
can resolve only to JIT in this API and otherwise returns an error. This surface
does not select DuckDB.

The JNI API exposes Loom's stable L2S1 C ABI rather than Java-facing Rust types.
Java code can query `NativeProgram.abiVersion()` when checking native-library
compatibility.

## Spark SQL adapter

The Maven build pins Spark 4.0.2 for Scala 2.13 and Java 17.
`SparkPlanRunner.toProtobuf` accepts an optimized `LocalRelation` or
`LogicalRDD` beneath `Project`, `Filter`, `Aggregate` and `Sort` nodes.
It passes only the leaf attributes to the Substrait converter so conversion
does not count, sample or embed input rows. It then rebinds the local read
to a named temporary view and validates the resulting bytes. Native preflight
checks the complete plan, every expression and the input type profile before
execution.
The shared Rust `SupportResult` and C `loom_l2s1_support` contract keeps Spark
conversion (`normalizer`), L2S1 core, physical input and Arrow output
limitations distinct so a Spark-native fallback is not mislabeled as JIT. JNI
uses that structured entry point for preflight and exposes the layer through
`LoomException.supportComponent()`. `SparkPlanRunner.Execution` retains it as
`fallbackComponent`; conversion failures map to `NORMALIZER`, native preflight
limitations retain their core, physical-input or output component.

`run(query, view, limits)` uses `AUTO`. It authorizes the temporary view, converts
the plan and preflights JIT before packing input. A supported plan executes once
with explicit JIT. With default limits, only a recognized unsupported conversion
or a structured `LOOM_L2S1_SUPPORT_UNSUPPORTED` preflight result can return the
original `Dataset<Row>` for Spark-native execution. Nondefault `RunLimits` and
`Backend.JIT` both require JIT. Load, policy and other errors propagate. After
preflight succeeds, packing, JNI execution and Arrow decoding failures are also
returned directly; `AUTO` does not retry a failed execution on Spark.

The returned `Execution` makes the choice observable. `provider()` is `LOOM_JIT`
or `SPARK_NATIVE`, `explain()` includes the provider and any fallback reason,
and `result()` is the dataset to consume. JIT executions retain `protobuf`,
`arrowIpc`, `loom` and the original `sparkNative` dataset for differential checks.
Native fallbacks have no Loom IPC or Loom result dataset and use the original
Spark dataset directly. They do not collect, repack and recreate the query as a
driver-local fallback. `toSparkDataset` requires the Spark 4 classic
`SparkSession` implementation and rejects `LocalFiles` before Spark can resolve
a path. The binary-plan `runLoom` overload applies the same preflight rules and
can convert a NamedTable plan back to Spark native in `AUTO`; authorized custom
`LocalFiles` inputs have no Spark-native substitute.

`runLoomCData` returns a `NativeArrowBatch`. `fromArrowCData` reads its live
`VectorSchemaRoot` without transferring or closing it, so one batch can be
converted more than once. The caller closes the batch and its allocator.
`runLoomStream` preflights a supported global record aggregate and returns its
final IPC window and source-row counts.

Only the selected Loom JIT path packs the complete temporary view on the Spark
driver, after preflight. Spark collects at most the number of fixed-width rows
that fit `maxInputBytes` plus one row to detect overflow. Zero permits only an
empty input. The Java array capacity and any smaller stream input budget also
apply. The host must size driver memory for Spark rows and Java/Arrow results. Use `NativeProgram` directly when integrating
a separately partitioned executor data path.

## Buffers and Arrow IPC

### Plans and input

A plan enters native code as a Java `byte[]`. The JNI bridge borrows its bytes
only while `loom_l2s1_load` validates and constructs the Rust-owned program.

`NativeProgram.run` accepts either a `byte[]` or a `ByteBuffer`:

- A **direct** `ByteBuffer` is passed through `GetDirectBufferAddress`, avoiding
  a Java heap copy. Native code reads exactly `remaining()` bytes starting at
  `position()`. The call does not change the buffer's position or limit.
- A heap or read-only non-direct `ByteBuffer` is copied through a duplicate, also
  without changing the caller's position or limit. A `byte[]` is accessed with
  JNI array operations for the duration of the call.
- Callers must not resize, close the allocator for, or mutate the accessed region
  while a native call is reading it. Native code does not retain the pointer
  after the call returns.

For a `NamedTable`, input is **packed record bytes**, in base-schema field order,
using required fixed-width little-endian values. The direct wire representation
currently accepts Boolean, signed 32/64-bit integer and 32/64-bit floating-point
fields. Nullable and text input fields have no direct representation here and
are rejected. Anonymous registered record/decode inputs use their own L2S1 wire
format. Neither form treats input bytes as Arrow IPC.

### Results

An IPC run returns a Java `byte[]` containing an **Arrow IPC stream**, with its
schema, one record batch and end-of-stream marker. Read it with Arrow Java's
`ArrowStreamReader`; close both the reader and its allocator. A C Data run
returns a `NativeArrowBatch` owning the imported vectors and dictionaries. Its
`root()` remains live until `close()` and may be read repeatedly. Result columns
support Boolean, Int32, Int64, Float32, Float64 and Utf8 values, including nulls
where the validated result schema permits them.

C Data ownership moves from native code into Arrow Java during import. The
batch releases child vectors before dictionaries, and close is idempotent.
Native program close does not invalidate an already imported batch. Callers
must not use `root()` after batch close or close the allocator before the batch.

```java
import io.loom.spark.NativeProgram;
import io.loom.spark.RunLimits;
import java.nio.ByteBuffer;
import java.util.Optional;

try (NativeProgram program = NativeProgram.load(planBytes)) {
    byte[] arrowIpc = program.run(
            Optional.of("numbers"), directInput, RunLimits.defaults());
    // Pass arrowIpc to ArrowStreamReader and close the reader and allocator.
}
```

## ABI ownership and lifecycle

| Resource | Owner and release rule |
| --- | --- |
| Plan and input arrays/buffers | The JVM/caller retains ownership. Rust borrows readable bytes only for the C call. |
| Program token | `loom_l2s1_load` creates a process-local opaque token. Java stores it in one `NativeProgram`; `close()` releases it exactly once at the Java layer. |
| Native Arrow IPC allocation | Rust owns `out_bytes` after a successful C run. JNI copies the stated extent into a Java array and calls `loom_l2s1_free_bytes` with the original pointer and length, including allocation/error paths. |
| Arrow C Data roots | Native code transfers one struct array and schema. Arrow Java imports their children into a `NativeArrowBatch`; batch close releases vectors and dictionaries exactly once. |
| Stream token and window IPC | A `NativeStream` owns one session. Push/finish is serialized, window IPC is copied before its callback returns, and a failed session is poisoned. Finish consumes the native session; Java close is idempotent. |
| `loom_l2s1_last_error()` string | Rust owns a borrowed, NUL-terminated, thread-local string. Copy it before the next L2S1 call on that thread; never free it. |

Always use try-with-resources for `NativeProgram`. Java `close()` is idempotent,
and every later run fails with `lifecycle/closed`. At the C layer, a null close
is a no-op; invalid/repeated tokens and invalid/repeated output frees are
rejected without dereferencing or deallocating the supplied pointer.

## Concurrency

`NativeProgram` synchronizes `run` and `close` on the same instance. A close
therefore waits for an active run on that instance, and one instance never runs
two calls concurrently. Separate instances have separate tokens and may execute
concurrently. The Rust registry holds a mutex only while looking up, inserting
or removing tokens; a run clones its `Arc<Program>` before JIT execution.

Use an independently owned program per concurrent Spark task, or accept the
serialization of a shared instance. Do not pool a token across class loaders or
processes. The last-error slot is thread-local, so diagnostic text does not use
a process-global error buffer.

Resource budgets are per run, not per JVM. Supply fresh host-selected
[`RunLimits`](../contrib/spark-ext/src/main/java/io/loom/spark/RunLimits.java)
for steps, input bytes, output cells, output bytes and scratch bytes. Spark task
parallelism and executor memory settings are additional host controls; they do
not enlarge Loom limits implicitly.

## Streaming finalization

`NativeStream.open` binds one program and host-selected `RunLimits`, stream
options and backend before any input is pushed. `push` accepts arbitrary byte
fragments without changing a direct buffer's position or limit and publishes no
rows. `finish` requires clean EOF and successful final decoding, execution,
limit and IPC checks before emitting the sole final aggregate window and one
END event. A failure poisons the session; further push or finish calls fail
instead of resuming with partial state. If the final window callback succeeded
but a later callback fails, that window remains published. JNI calls the
`_progress` stream entry points and throws `LoomException` with a structured
`PublicationProgress`, available through `publicationProgress()`. Its published
input/output counts survive the failure; nullable current-window counts are
present only when exactly known.

Current JIT streaming requires a supported global record aggregate with
`windowRows == 0`. Positive row windows, grouped aggregation, sort and local-file
input are rejected. Each event carries its window id, half-open source-row
interval and actual JIT backend. `SparkPlanRunner.StreamResult` retains the
final window's IPC and Spark dataset together with final counts. Explicit JIT
and automatic stream selection never fall back to another Loom backend.

## Error and crash boundary

Expected load, binding, authorization, data, execution and limit failures cross
JNI as `LoomException`. Rust wraps each L2S1 C entry point with
`catch_unwind`; an unwinding Rust panic becomes status `LOOM_L2S1_PANIC` and an
error message. Keep the workspace's `panic = "unwind"` setting for this
containment to work.

The native library shares the Spark executor JVM's address space. A JNI memory
error, invalid foreign pointer, native segmentation fault, explicit abort,
stack overflow, or process-wide out-of-memory termination can terminate the JVM
and cannot be converted reliably into `LoomException`. Spark may retry a failed
task according to its own policy. The C ABI, JNI shim, Arrow serialization and
generated/native code are covered by runtime differential and integration
checks, not an end-to-end formal proof; see the general
[runtime trust boundaries](runtime.md#embed-loom).

## Host authorization: `LocalFiles` and `NamedTable`

Structural plan validation, host authorization and execution are separate
stages. A producer-supplied plan cannot grant itself a table, path, function or
budget. The general L2S1 rules are in
[Substrait binding and authorization](substrait.md#binding-and-authorization).

### `LocalFiles`

`SparkPlanRunner.runLoom(plan, limits, localFilePolicy)` accepts exactly one
`LocalFiles` item and one exact `LocalFilePolicy`. The policy supplies the
expected `file://` URI, absolute host path, byte length and 64-character
lowercase BLAKE3 digest. The plan URI and policy URI must match exactly. Globs,
folders, scheme-less paths, non-file schemes, remote authorities, query or
fragment components, multiple files and file slices are rejected.

After the exact URI match, native code validates the original LocalFiles plan.
The trusted Java adapter then requires a regular file,
reads at most the authorized length plus one byte, rechecks its metadata and
verifies BLAKE3 before execution. Length changes, content changes, directories,
symbolic links, missing files and digest mismatches fail closed. The checked
bytes and the item's typed extension become one anonymous L2S1 input; the plan
cannot turn itself into a `NamedTable` grant or select another path. BLAKE3 uses
Bouncy Castle's `Blake3Digest`, declared explicitly in the Spark module. The
current file source uses the registered typed `RecordInput` extension and
whole-file execution; it is not a general Parquet, glob or directory reader.

The two-argument `runLoom(plan, limits)` and C Data convenience method retain
their NamedTable-only policy. `toSparkDataset` also rejects LocalFiles before
Substrait's Spark converter can resolve a location.

### `NamedTable`

For the native `NamedTable` path, trusted Java code supplies both:

1. the exact, case-sensitive, dot-separated logical name in `Optional<String>`;
2. the packed input bytes and fresh `RunLimits` for that call.

The C ABI constructs a fresh catalog containing only that named binding. An
empty `Optional`, a missing/wrong name, a schema mismatch, or malformed input
fails instead of consulting a filesystem or ambient Spark catalog. The name
argument is a host grant: do not copy it from an untrusted plan without checking
it against the host's policy. `VirtualTable` and registered anonymous
`ExtensionTable` programs use `Optional.empty()` and their corresponding
host-supplied input rules.

`SparkPlanRunner` applies a narrower policy before using this C ABI: the plan
must contain one `NamedTable` name matching `[A-Za-z_][A-Za-z0-9_]*`, and that
name must resolve to an existing temporary view in the supplied `SparkSession`.
Path-like names, qualified names and non-temporary catalog tables are denied.
The adapter rechecks the view for each public conversion/execution entry point;
the low-level catalog still contains only the explicitly supplied table bytes.

Authorization must be repeated for every run with the current table bytes and
limits. Loading a program once does not preserve a catalog grant for later runs.

## Build and test

Requirements:

- the Rust toolchain pinned by `rust-toolchain.toml`, with Cargo;
- a **Java 17 JDK**, including `javac` and JNI headers (a newer JDK does not
  satisfy the native build's Java 17 check);
- Maven, CMake 3.16 or newer, clang, `nm` (`binutils` on Ubuntu), and LLVM/MLIR
  22 development headers/libraries and TableGen tools for the L2S1 JIT build.

On Ubuntu x86-64 with the LLVM 22 packages available:

```sh
sudo apt-get update -y
sudo apt-get install -y openjdk-17-jdk maven cmake binutils \
  clang-22 llvm-22-dev libclang-22-dev libmlir-22-dev mlir-22-tools
export JAVA_HOME=/usr/lib/jvm/java-17-openjdk-amd64
export PATH="$JAVA_HOME/bin:/usr/lib/llvm-22/bin:$PATH"
export CC=clang-22
export LLVM_CONFIG=/usr/lib/llvm-22/bin/llvm-config
export MLIR_SYS_220_PREFIX=/usr/lib/llvm-22
export TABLEGEN_220_PREFIX=/usr/lib/llvm-22
export LIBCLANG_PATH=/usr/lib/llvm-22/lib
```

From the repository root, build the Rust dynamic library and JNI shared
library, then enable L2S1 JIT in the final native library used by Java:

```sh
CC=clang bash contrib/spark-ext/build.sh
CARGO_TARGET_DIR=target/spark-no-jit-tests cargo build --release --locked -p loom-ffi --no-default-features
CARGO_TARGET_DIR=target/spark-no-jit-tests cargo test --release --locked -p loom-ffi --no-default-features
cargo build --release --locked -p loom-ffi --no-default-features \
  --features jit
CARGO_TARGET_DIR=target/spark-jit-tests cargo test --release --locked -p substrait-l2core \
  --features jit --test extended
mvn --batch-mode --no-transfer-progress -f contrib/spark-ext/pom.xml test
```

For a no-JIT build, omit the JIT build/test commands. Backend preflight and all
execution requests then return an unavailable-backend error; `INTERPRETER` is
rejected regardless of build features.

The build script respects `JAVA_HOME`, `CARGO_TARGET_DIR` and
`LOOM_SPARK_BUILD_DIR`. On macOS, select the JDK explicitly if needed. Cargo
records the `deps` library in the JNI install name, so the final
`install_name_tool` step selects the JIT library built in the preceding command:

```sh
JAVA_HOME="$(/usr/libexec/java_home -v 17)" bash contrib/spark-ext/build.sh
cargo build --release --locked -p loom-ffi --no-default-features \
  --features jit
install_name_tool -change \
  "$PWD/target/release/deps/libloom_ffi.dylib" \
  "$PWD/target/release/libloom_ffi.dylib" \
  contrib/spark-ext/build/native/libloom_spark_jni.dylib
mvn --batch-mode --no-transfer-progress -f contrib/spark-ext/pom.xml test
```

Default artifacts are `target/release/libloom_ffi.so` and
`contrib/spark-ext/build/native/libloom_spark_jni.so` on Linux, with `.dylib` on
macOS. At runtime, either place the JNI library on `java.library.path`, or set
the absolute `loom.spark.nativeLibrary` system property. Its build RPATH points
to the Cargo library directory; deployed executor layouts must preserve a
usable dynamic-loader path for both libraries.

The Java tests exercise ABI discovery, JIT preflight, Arrow IPC and C Data
ownership, direct-buffer position preservation, named record input, program
reuse, failure mapping, limits, idempotent close and stream lifecycle. They
also verify that every Interpreter request is rejected and that unsupported
VirtualTable and stream-window plans fail without allocation or fallback.
A real `local[1]` Spark 4 session compares Project/Filter, global and grouped
Aggregate, and supported Sort JIT results with Spark, checks unsupported
Sort/Join native fallbacks and their reports, and covers explicit JIT planning,
unsupported-type and execution failures, empty input and authorization. It also
checks reusable C Data conversion, final
stream aggregates, exact-file authorization, regular-file/digest failures, and
rejection of globs, directories, other schemes and unauthorized names. The
focused Rust commands cover the C ABI with and without JIT. The
[Spark JNI workflow](../.github/workflows/spark-jni.yml) installs versioned
LLVM/MLIR 22 prerequisites, builds both native layers with L2S1 JIT enabled for
the Java run, and runs the Rust and Java tests on Ubuntu.
