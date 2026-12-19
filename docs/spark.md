# Spark JNI

The Spark module embeds Loom's `substrait-l2core/1` interpreter in a Java 17
process. [`SparkPlanRunner`](../contrib/spark-ext/src/main/java/io/loom/spark/SparkPlanRunner.java)
converts supported Spark SQL plans and authorizes temporary views, while the
lower-level [`NativeProgram`](../contrib/spark-ext/src/main/java/io/loom/spark/NativeProgram.java)
loads a binary Substrait `Plan`, accepts host-authorized input and fresh
execution limits, and returns an Apache Arrow IPC stream. Spark task code can
use `NativeProgram` on executors; table registration, file access and Spark
session policy remain host responsibilities.

## Architecture

| Layer | Path | Responsibility |
| --- | --- | --- |
| Spark SQL adapter | [`contrib/spark-ext/src/main/java/io/loom/spark/SparkPlanRunner.java`](../contrib/spark-ext/src/main/java/io/loom/spark/SparkPlanRunner.java) | Spark 4 plan conversion, temporary-view authorization, record packing, Arrow IPC decoding and Spark result datasets |
| Java native API | [`contrib/spark-ext/src/main/java/io/loom/spark/NativeProgram.java`](../contrib/spark-ext/src/main/java/io/loom/spark/NativeProgram.java) | Java 17 API, direct `ByteBuffer` handling, per-program synchronization, `AutoCloseable` lifecycle and `LoomException` failures |
| JNI bridge | [`contrib/spark-ext/native/loom_spark_jni.c`](../contrib/spark-ext/native/loom_spark_jni.c) | C11 JNI entry points, Java array/direct-buffer access, native-to-Java result copies and exception translation |
| Stable C ABI | [`contrib/spark-ext/native/loom_l2s1.h`](../contrib/spark-ext/native/loom_l2s1.h), [`crates/loom-ffi/src/l2s1.rs`](../crates/loom-ffi/src/l2s1.rs) | ABI version 1, opaque process-local program tokens, per-call limits, output allocation and panic containment |
| Execution | `substrait-l2core` | Plan validation, host catalog binding, bounded interpretation and typed result cells |

`NativeProgram.load` validates and retains an immutable `Program`. Each `run`
binds a new host catalog and `RunLimits`, executes the interpreter, builds one
Arrow `RecordBatch`, and serializes a complete Arrow IPC stream. The build uses
`loom-ffi --no-default-features`, so the Spark path does not enable the default
LLVM/JIT feature or select DuckDB. An unsupported plan or operator returns an
error; execution does not switch backends.

The JNI API exposes Loom's stable L2S1 C ABI rather than Java-facing Rust types.
Java code can query `NativeProgram.abiVersion()` when checking native-library
compatibility.

## Spark SQL adapter

The Maven build pins Spark 4.0.2 for Scala 2.13 and Java 17.
`SparkPlanRunner.toProtobuf` accepts an optimized `LocalRelation` beneath any
number of `Project` and `Filter` nodes, converts it to Substrait, rebinds the
local read to a named temporary view, and validates the resulting bytes.
Aggregates, sorts and other Spark relations are outside this adapter's current
conversion subset.

`runLoom` validates a binary plan, authorizes its `NamedTable`, collects and
packs the temporary view, runs a new `NativeProgram`, and decodes the Arrow IPC
result into a Spark `Dataset<Row>`. `run` additionally returns the Protobuf,
Arrow IPC and native Spark dataset for differential checks. `toSparkDataset`
requires the Spark 4 classic `SparkSession` implementation.

The high-level adapter collects the complete temporary view on the Spark driver
before native execution. Its `maxInputBytes` check applies to the packed bytes
before the JNI call; the host must also size driver memory for collection and
Java/Arrow result materialization. Use `NativeProgram` directly when integrating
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

A successful run returns a Java `byte[]` containing an **Arrow IPC stream**, with
its schema, one record batch and end-of-stream marker. Read it with Arrow Java's
`ArrowStreamReader`; close both the reader and its allocator. Result columns
support Boolean, Int32, Int64, Float32, Float64 and Utf8 values, including nulls
where the validated result schema permits them.

This transport uses Arrow IPC serialization. It does not pass Arrow C Data
Interface pointers or Java Arrow vector ownership through JNI.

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
or removing tokens; a run clones its `Arc<Program>` before interpretation.

Use an independently owned program per concurrent Spark task, or accept the
serialization of a shared instance. Do not pool a token across class loaders or
processes. The last-error slot is thread-local, so diagnostic text does not use
a process-global error buffer.

Resource budgets are per run, not per JVM. Supply fresh host-selected
[`RunLimits`](../contrib/spark-ext/src/main/java/io/loom/spark/RunLimits.java)
for steps, input bytes, output cells, output bytes and scratch bytes. Spark task
parallelism and executor memory settings are additional host controls; they do
not enlarge Loom limits implicitly.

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
generated/native code are outside Loom's formal proofs; see the general
[runtime trust boundaries](runtime.md#embed-loom).

## Host authorization: `LocalFiles` and `NamedTable`

Structural plan validation, host authorization and execution are separate
stages. A producer-supplied plan cannot grant itself a table, path, function or
budget. The general L2S1 rules are in
[Substrait binding and authorization](substrait.md#binding-and-authorization).

### `LocalFiles`

This JNI surface exposes no file-open, path-resolution or URI operation.
`LocalFiles` is outside its accepted input surface, so adding a Java path check
does not make such a plan executable. If a Spark host reads files, it must
authorize and open them in trusted host code before handing bytes to a supported
L2S1 input binding. Never reinterpret an untrusted `LocalFiles` URI as a
`NamedTable` grant.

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
- Maven, CMake 3.16 or newer, clang and `nm` (`binutils` on Ubuntu).

On Ubuntu x86-64:

```sh
sudo apt-get update -y
sudo apt-get install -y openjdk-17-jdk maven cmake clang binutils
export JAVA_HOME=/usr/lib/jvm/java-17-openjdk-amd64
export PATH="$JAVA_HOME/bin:$PATH"
```

From the repository root, build the interpreter-only Rust dynamic library, check
its C exports, and compile the JNI shared library:

```sh
CC=clang bash contrib/spark-ext/build.sh
cargo test --release --locked -p loom-ffi --no-default-features
mvn --batch-mode --no-transfer-progress -f contrib/spark-ext/pom.xml test
```

The build script respects `JAVA_HOME`, `CARGO_TARGET_DIR` and
`LOOM_SPARK_BUILD_DIR`. On macOS, select the JDK explicitly if needed:

```sh
JAVA_HOME="$(/usr/libexec/java_home -v 17)" bash contrib/spark-ext/build.sh
mvn --batch-mode --no-transfer-progress -f contrib/spark-ext/pom.xml test
```

Default artifacts are `target/release/libloom_ffi.so` and
`contrib/spark-ext/build/native/libloom_spark_jni.so` on Linux, with `.dylib` on
macOS. At runtime, either place the JNI library on `java.library.path`, or set
the absolute `loom.spark.nativeLibrary` system property. Its build RPATH points
to the Cargo library directory; deployed executor layouts must preserve a
usable dynamic-loader path for both libraries.

The Java tests exercise ABI discovery, the quickstart virtual table, Arrow IPC
decoding, direct-buffer position preservation, named record input, program
reuse, failure mapping, limits and idempotent close. A local Spark 4 session
checks Project/Filter round trips against native Spark results, nulls and row
order, plus rejection of unsupported relations, `LocalFiles` and unauthorized
names. The focused Rust command covers the C ABI and its interpreter
dependencies. The
[Spark JNI workflow](../.github/workflows/spark-jni.yml) installs the Linux
prerequisites, builds both native layers, and runs the Rust and Java tests on
Ubuntu.
