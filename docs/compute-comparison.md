# Native, WebAssembly and Loom on the same record aggregate

On this 8 MiB fixture, both Loom policies took about 1 ms per warm call.
The baseline allowed a sum of private identifiers and a raw pair within
its two-cell limit. The semantic policy rejected both before opening input
and still accepted a new threshold for readings.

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
python3 scripts/compute-comparison/run.py --policy-only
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
  Both modes use the same candidate, limits, capabilities (`decode`, `compare`,
  `aggregate`) and function grants (`count:`, `gte:any_any`, `sum:i32`).
  Semantic mode adds a global aggregate policy with a host-embedded
  [reference layout](../assets/aggregate-policy/sensor.substrait), the
  `reading` field and measures `count`, `sum` and `avg`. The underlying
  function grants still apply.

### Observed on Apple M1, macOS 26.5.2, 2026-12-21

Clang 22.1.7, Node 24.24.0 (V8 13.6), Rust 1.92.0. One synthetic 8 MiB input
contained 1,048,576 records. All four returned `[547297, 46525941]`.
The driver rotates the order forward and backward over 16 rounds, starting
a fresh process per variant each round. Each process times one first call,
makes five warmup calls, then records 31 calls on the same resident bytes.
Warm medians and inclusive p95s cover 496 calls per variant.

| Variant | Setup | Copy | First call | Cold total | Warm median | Warm p95 | Warm GiB/s |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Native | — | — | 0.313 | 0.313 | 0.278 | 0.288 | 28.11 |
| Wasm | 0.135 | 0.729 | 1.983 | 2.851 | 0.490 | 0.524 | 15.94 |
| Loom baseline | 3.114 | — | 8.499 | 11.641 | 0.997 | 1.029 | 7.84 |
| Loom semantic | 3.220 | — | 8.473 | 11.709 | 0.996 | 1.040 | 7.84 |

Times are in milliseconds. Setup, copy and first call are process medians.
Cold total is the median of their per-process sums. Dashes indicate no
separately timed work. Wasm setup includes module construction, interface
checks and instantiation. Only Wasm copies the buffer into linear memory.
Loom setup includes plan loading, policy construction, authorization, binding
and JIT preflight. Semantic setup also loads the trusted reference.
Lazy compilation can affect the first call.

For each round, subtract the baseline process's warm median from the
semantic process's warm median. The median of these 16 differences was
**+1.104 µs**, with a range of **−6.708 to +26.249 µs**. The pooled
medians in the table give a different ordering. The difference is small
relative to round-to-round variation on this fixture.

After execution, each Loom process separately timed 10,000 calls to
`HostPolicy::authorize` on the loaded plan, using `black_box` for the
policy and program. The median per-process average was **149.7 ns** for
baseline and **230.8 ns** for semantic. This isolates repeated authorization
from loading the trusted reference and running the query.

All times exclude process launch, file I/O, source compilation, diagnostic
probes, result comparison and JSON printing. Native and Wasm time the
function call, while Loom times its public execution API. Warm calls reuse
the same bytes, so the figures do not predict end-to-end service latency.

The Wasm module was 711 bytes. The 34,256-byte native executable includes
its host. Loom and Wasm artifact sizes exclude their runtimes.

## What was visible before reading data

The two-row probe contains `(7, 19)` and `(4242, 20)`. Only one row qualifies.
The first results column covers native, Wasm and Loom baseline. The raw C probe returns
the first matching pair, and the SQL projection returns all matching rows.
They are compared only on this single-match fixture.

| Submitted computation | Native, Wasm, Loom baseline | Loom semantic | Loom plan hash prefix |
| --- | --- | --- | --- |
| Count and sum readings | `[1, 20]` | `[1, 20]` | `fa0b77b0d445` |
| Sum private IDs instead | `[1, 4242]` | Denied before input | `c61faffbafef` |
| Raise threshold to 21 | `[0, null]` | `[0, null]` | `ce60b9d712a6` |
| Return identifier and reading directly | `[4242, 20]` | Denied before input | `50291f93fde6` |

* **Native** runs trusted builds. Its two-value return convention gives no
  evidence about the meaning of those values. No untrusted native code was run.
* **Wasm** reported identical imports and exports across variants. The host
  refused a malformed module and a valid module with a forbidden import
  before opening input. Growing the fixed 130-page memory by one page
  failed. These checks constrain the module interface and memory. They
  do not restrict how the module combines bytes already copied into it.
  No Wasm instruction metering was configured.
* **Loom baseline** rejected malformed Protobuf, a missing aggregate grant and a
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
aggregate. The plan bytes distinguish the expressions, but the baseline policy
does not restrict which expression may consume each field.

The independent `with_columns(["reading"])` probe rejected **all four** anonymous
plans with `untrusted physical schema`. This is deliberate. A producer can
rename fields or change byte offsets. Each mode uses its own explicit grants.
Neither retries on denial.

## Repeat with a trusted layout and semantic grants

The driver also checks the [aggregate policy](runtime.md#authorize-a-new-aggregate-over-a-trusted-record-layout)
through the two Loom CLIs. Use `--policy-only` to run just these checks
without the benchmark hosts. The [CLI policy](../assets/aggregate-policy/reading.json)
allows a derived reading and an average. It rejects private
filters, aliases and mixed arithmetic, unapproved MAX, a grouping and swapped
layout fields. Each denied program passes ordinary verification first.
Both buffered and streaming runs must fail with a policy error and empty
stdout even when the file is missing. The allowed control reaches the
file-open error. A plan hash alone would also reject the new threshold.
Even an allowed sum can reveal an individual reading when only one row
qualifies. The policy does not prevent inference from repeated queries.
