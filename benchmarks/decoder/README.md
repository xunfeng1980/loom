# Four-way physical decoder comparison

> **Current status:** the recorded native-JIT numbers below are historical. The
> experimental `physical` ExecutionEngine is disabled because LLVM/MLIR 22
> crashes while combining static MLIR with the production shared LLVM. The
> benchmark still compiles with `loom-ffi/physical`, but native-JIT execution
> returns `UNSUPPORTED`; the commands below do not reproduce the JIT numbers
> until that toolchain issue is fixed.

[DuckDB vector output and matched SQL measurements](DUCKDB.md) compare the buffered JIT with the direct DuckDB JIT backend.

For the flight SQL benchmark, cache lifecycle, and SIMD results see
[DuckDB over real flight records](FLIGHTS.md). The historical table below
predates cached machine code and vector lowering.

One deterministic input per encoding goes to four implementations. The benchmark measures repeated, single-threaded decoding of one resident batch. It excludes file I/O, DuckDB scans, SQL and Arrow import into a host database.

| Path | Code being timed |
| --- | --- |
| Native | [Handwritten Rust](src/native.rs) with slice bounds checks and reusable destinations |
| AnyBlox Wasm | The original [AnyBlox decoders](https://github.com/AnyBlox/anyblox/tree/02447f8b5dff3cee53ecc82f2992355b0600fa05/decompress) called through a [small Wasmtime host](src/wasm.rs) |
| Loom interpreter | [Experimental physical instructions](../../crates/loom-ffi/src/interp/physical.rs) dispatched in Rust |
| Loom native JIT | [The same instructions lowered to MLIR](../../crates/loom-ffi/src/jit/physical.rs) and compiled via melior and LLVM |

The [paper artifact](https://github.com/AnyBlox/vldb-2025/tree/3cf5008b4af5165761021b9f6f24d326d83d2a56) pins AnyBlox at `02447f8b`. The script extracts the three guest crates, their dependencies and lockfile, and preserves the release profile. It leaves decoder source unchanged. The minimal host instantiates the exported `anyblox_decode` function, stages bytes once and checks the returned ArrowArray tree. This omits the full libanyblox runtime, file container and database integration. The Wasm timing includes the call boundary, guest buffer management and Arrow metadata writes. The other paths write the equivalent logical buffers directly.

The two Loom paths share a closed instruction set and an input validator. The verifier checks lengths, run ends, packed headers, FSST table references, row boundaries and escapes. Only the built-in templates can create a program. The resulting machine code borrows that same immutable input and requires a sufficiently large output buffer. These instructions are benchmark-local and are not serialized or routed by DuckDB.

## Workloads

The [AnyBlox paper, sections 5.1.3 and 5.5](https://www.vldb.org/pvldb/vol18/p4017-gienieczko.pdf#page=10) motivates these cases. The [generator](src/data.rs) uses synthetic values and fixed seeds. The original CommonGovernment, TPC-H and Taxpayer data are outside this experiment.

| Encoding | Wasm guest | Input and output |
| --- | --- | --- |
| RLE | `rle` | Exclusive u32 run ends followed by i32 values. Geometric run lengths target the paper's mean of about 5.2 rows. The sample has 38,460 runs. |
| Bitpacking | `rle_linestatus_paged` | One bit-packed run of the Parquet RLE/bit-packing hybrid. A variable-length header precedes groups of eight 1-bit values, LSB first. The output is one O or F byte per row. This isolates the packed branch and omits mixed runs, page framing and dictionary lookup. |
| FSST | `taxpayer_fsst` | Three nonempty ASCII string columns for first name, last name and state. Each has its own fsst-rs 0.5.11 trained table, u32 offsets and compressed bytes. Hyphens exercise literal escapes. A row counts all three columns. |

Each implementation is compared against buffers derived from the original values before timing and after every sample. FSST checks all validity bytes, offsets and payload bytes, excluding unused scratch capacity. The Wasm host also checks batch shape and input immutability. Any mismatch aborts the run.

## Reproduce

The host uses the repository Rust toolchain, LLVM/MLIR 22 with development libraries and libclang, and a 64-bit little-endian target. The Wasm build uses a Rust toolchain with the wasm32 target. Git and network access are needed on the first run. From the repository root run

```sh
rustup target add wasm32-unknown-unknown --toolchain nightly
benchmarks/decoder/run.sh 200000 9 > results.json
cargo test --release --locked -p loom-ffi --test physical
cargo test --release --locked -p loom-ffi --test physical --no-default-features
```

Set `MLIR_SYS_220_PREFIX` for an LLVM installation outside `/opt/homebrew/opt/llvm` and `WASM_TOOLCHAIN` to select another installed guest compiler. The harness has its own Cargo workspace and lockfile. The launcher uses the repository target directory and stores guest builds under `.tools`. The row count must be a multiple of eight from 8 through 1,000,000. Sample counts must be odd from 1 through 101.

## Recorded run before SIMD and cross-batch reuse

[Raw samples, input and guest hashes](results/apple-m1-200k.json) were collected on 2026-12-15 on Apple M1, macOS 26.5.2, rustc 1.92.0, LLVM 22.1.7, Wasmtime 26.0.1 with Cranelift and guest rustc 1.98.0-nightly (61d7280f3). Each cell shows **million rows per second** for 200,000 rows per batch. Higher is faster. After calibration targeting 10 ms per sample, the runner rotates the order of the four paths and reports the median of nine samples. Output verification is outside the timed interval.

| Encoding | Native | AnyBlox Wasm | Loom interpreter | Loom JIT | JIT / native | JIT / Wasm |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| RLE | 488.86 | 417.76 | 80.37 | 547.88 | 1.12× | 1.31× |
| Bitpacking | 16,379.09 | 442.82 | 144.47 | 7,004.46 | 0.43× | 15.82× |
| FSST | 104.07 | 31.60 | 7.78 | 202.66 | 1.95× | 6.41× |

**Setup in milliseconds** uses medians from five fresh compilations after first use. The JSON separately records the first setup for each case and the first decode for each backend. RLE runs first and sees process initialization. Its initial Loom compilation and lookup took 246.72 ms. The standalone Wasm validation times concern module validity. Wasmtime also validates during compilation, so avoid adding those columns together. Loom validation scans the encoded data and builds the instruction sequence.

| Encoding | Wasm validate | Wasm compile incl. validation | Instantiate and copy input | Loom validate and plan | Loom compile and lookup |
| --- | ---: | ---: | ---: | ---: | ---: |
| RLE | 0.113 | 8.009 | 0.065 | 0.027 | 21.435 |
| Bitpacking | 0.122 | 8.891 | 0.039 | 0.002 | 24.122 |
| FSST | 0.125 | 9.255 | 0.294 | 1.568 | 19.703 |

The FSST JIT saved about 0.94 ms per repeated batch versus the Rust reference. At the measured warm setup cost of 21.27 ms, that suggests roughly 23 decodes of the **same verified batch** to recover preparation and compilation. That estimate assumes stable median times and excludes process initialization. One native FSST sample took 5.63 ms compared with a median of 1.92 ms. The RLE advantage was smaller, and the packed Rust loop remained faster than JIT. These are implementation-specific results on a warm workload. Code specialization, bounds checks, allocation behavior and the guest ABI all contribute to the differences.
