# Native, WebAssembly and Loom on the same record aggregate

A host can reject an ungranted Loom function before opening a file. In this
experiment the same function grants admitted both a sum of readings and a
sum of private identifiers. Restricting the result to two cells did not
prevent disclosure. This matters for a service accepting newly authored
plans. The existing hash-pinned MCP backend already restricts the set of
eligible plans.

## Reproduce

Use a POSIX host with Rust, Python 3, Node.js, LLVM 22 with the Wasm target
and the matching `wasm-ld` on PATH. On macOS use Homebrew LLVM and LLD
instead of the default Apple compiler. Run from the repository root.

```sh
# On macOS with Homebrew LLVM 22 and LLD
# export PATH="$(brew --prefix llvm@22)/bin:$(brew --prefix lld)/bin:$PATH"
cargo build --locked --release -p loom-cli -p loom-runner --features jit
cargo build --locked --release -p loom-runner --features jit --example compute_comparison
python3 scripts/compute-comparison/run.py --smoke
python3 scripts/compute-comparison/run.py --json target/compute-comparison.json
```

Only run the checked-in test sources. The [driver](../scripts/compute-comparison/run.py)
compiles and executes local C. It uses a temporary directory and needs no
network service. The JSON contains individual samples, plan inspection
results, Wasm interfaces, input digest, compiler flags and tool versions.

## What was measured

Each record stores two signed little-endian i32 values, a synthetic
`private_id` and a `reading`. All hosts compute the count and i64 sum of
readings ≥ 20. Zero matches return `[0, null]`. An independent Python
calculation checks the result. Tests also cover empty input, signed extremes,
19, 20, sums above i32, partial records and oversize input.

* [Native](../scripts/compute-comparison/native.c) and [Node/V8](../scripts/compute-comparison/wasm.cjs)
  compile the [same C loop](../scripts/compute-comparison/kernel.c) using
  Clang -O3. The Wasm32 target enables SIMD128. The hosts enforce complete
  frames and an 8 MiB input cap. The native host links the kernel in a
  separate translation unit. The Wasm host copies bytes into fixed linear memory.
* Loom compiles [SQL](../scripts/compute-comparison/query.sql) plus a
  [Kaitai layout](../scripts/compute-comparison/record.ksy) to a 538-byte
  L2S1 plan. The [Rust host](../tools/loom-runner/examples/compute_comparison.rs)
  loads and authorizes it, binds one in-memory buffer and explicitly selects
  JIT. Calls include the runtime's permission checks, limits and result construction.

### Observed on Apple M1, macOS 26.5.2, 2026-12-21

Clang 22.1.7, Node 24.24.0 (V8 13.6), Rust 1.92.0. One synthetic 8 MiB input
contained 1,048,576 records. All three returned `[547297, 46525941]`.
The driver rotates host order over six fresh processes per host. Each
process times one first call, makes five untimed calls, then records 31
calls on the same resident bytes. Warm statistics cover 186 calls per host.

| Host | First including setup | Warm median | Warm p95 | Warm throughput |
| --- | ---: | ---: | ---: | ---: |
| Native | 0.297 ms | 0.280 ms | 0.288 ms | 27.92 GiB/s |
| Wasm | 2.861 ms | 0.491 ms | 0.509 ms | 15.91 GiB/s |
| Loom | 11.630 ms | 0.995 ms | 1.023 ms | 7.85 GiB/s |

First-call totals are medians of per-process sums. Wasm setup and input
copy medians were 0.133 and 0.729 ms. Loom load and authorization took
2.877 ms, binding and preflight 0.228 ms and the first execution 8.502 ms.
These time boundaries do not separate all lazy compiler work. Native code
was already compiled and linked. All times exclude process launch, file
I/O, source compilation, diagnostic probes, result comparison and JSON
printing. The warm Wasm number excludes copying a fresh batch. Native
and Wasm time the function call, while Loom times its public execution
API. This is a repeated-buffer comparison, not an end-to-end service
benchmark or a breakdown of the cause of the performance gap.

The Wasm module was 711 bytes. The 34,256-byte native executable includes
its host. Loom and Wasm artifact sizes exclude their runtimes.

## What was visible before reading data

The two-row probe contains `(7, 19)` and `(4242, 20)`. Only one row qualifies.
Every variant below ran with the same host settings. The raw C probe returns
the first matching pair, and the SQL projection returns all matching rows.
They are compared only on this single-match fixture.

| Submitted computation | All three results | Loom plan hash prefix |
| --- | --- | --- |
| Count and sum readings | `[1, 20]` | `fa0b77b0d445` |
| Sum private IDs instead | `[1, 4242]` | `c61faffbafef` |
| Raise threshold to 21 | `[0, null]` | `ce60b9d712a6` |
| Return identifier and reading directly | `[4242, 20]` | `50291f93fde6` |

* **Native** runs trusted builds. Its two-value return convention gives no
  evidence about the meaning of those values. No untrusted native code was run.
* **Wasm** reported identical imports and exports across variants. The host
  refused a malformed module and a valid module with a forbidden import
  before opening input. Growing the fixed 130-page memory by one page
  failed. These checks constrain the module interface and memory. They
  do not restrict how the module combines bytes already copied into it.
  No Wasm instruction metering was configured.
* **Loom** rejected malformed Protobuf, a missing aggregate grant and a
  forbidden `sum:i32` before file open. These probes use a nonexistent path.
  A permitted run on that path reaches the file-open error. Explicit streaming
  rejected the raw projection before opening input, but accepted the private sum.
  Separate runs hit input, step, cell and output byte limits. With a two-cell
  cap, the raw projection failed for multiple matching rows but passed for one.
  Both C hosts checked record alignment in their wrappers. Loom rejected
  truncation during execution.

The three aggregates have identical `inspect.requirements`, including both
declared fields and the same function signatures. The raw projection uses
a subset of the permitted operations. An allowlist does not require an
aggregate. The plan bytes distinguish the expressions, but the tested policy
does not restrict which expression may consume each field.

The independent `with_columns(["reading"])` probe rejected **all four** anonymous
plans with `untrusted physical schema`. This is deliberate. A producer can
rename fields or change byte offsets. The experiment runs under the explicit
capability and function policy only, never as a fallback from a denied grant.

## Decision

On this workload Loom used 2.03 times the warm execution time of Wasm
and 3.56 times that of native C. Its demonstrated advantage here is that
the host can inspect and restrict supported query operators before file
access. This experiment establishes neither a general performance advantage
nor stronger isolation than Wasm.

## Repeat with a trusted layout and semantic grants

The timing and disclosure controls above still use the original function
and capability grants. A separate [aggregate policy](runtime.md#authorize-a-new-aggregate-over-a-trusted-record-layout)
now checks which source fields can influence a result. The driver runs
both experiments. To exercise only the new contract with the two Loom
binaries, without building the C and Wasm hosts, run

```sh
python3 scripts/compute-comparison/run.py --policy-only
```

| Candidate | Without the new restriction | With the example policy |
| --- | --- | --- |
| Original threshold 20 | `[1, 20]` | `[1, 20]` |
| New threshold 21 | `[0, null]` | `[0, null]` |
| Sum of private IDs | `[1, 4242]` | Denied before input |
| Raw pair | `[4242, 20]` | Denied before input |

The test also allows a derived reading and an average. It rejects private
filters, aliases and mixed arithmetic, unapproved MAX, a grouping and swapped
layout fields. Each denied program passes ordinary verification first.
Both buffered and streaming runs must fail with a policy error and empty
stdout even when the file is missing. The allowed control reaches the
file-open error. A plan hash alone would also reject the new threshold.
