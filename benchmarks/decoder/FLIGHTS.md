# Reusing a physical decoder across files in DuckDB

> Historical experiment: the `physical` ExecutionEngine currently returns
> `UNSUPPORTED`; the commands and measurements below do not represent a
> currently executable JIT backend.

The [direct DuckDB output backend](DUCKDB.md) adds two scans to the comparison, with and without verified batch reuse. The five-path measurements below record the earlier buffered implementation.

## Reproduce

Use the [kernel benchmark toolchain](README.md#reproduce). From the repository root run

```sh
benchmarks/decoder/run.sh 200000 9 > micro.json
benchmarks/decoder/run-sql.sh > flights.json
```

The SQL runner checks SHA-256 digests of [the CSV mirror](https://vincentarelbundock.github.io/Rdatasets/csv/nycflights13/flights.csv) and the [DuckDB 1.5.3 macOS library](https://github.com/duckdb/duckdb/releases/tag/v1.5.3) and caches downloads under `.tools/flights`. On other supported 64-bit little-endian platforms set `DUCKDB_LIB_DIR` to the directory containing the DuckDB 1.5.3 shared library. Run the commands separately on an idle machine. The benchmark reports JSON on stdout and progress on stderr.

## What runs

The source is [nycflights13](https://nycflights13.tidyverse.org/reference/flights.html), 336,776 flights from New York City in 2013. DuckDB projects the original row order to five fields. The benchmark encodes them once, outside query timing.

| Fields | Encoding | Interpretation |
| --- | --- | --- |
| `day_no` | u32 run ends and i32 values | Day of year from the departure date |
| `late` | Single one-bit packed run | Positive recorded departure delay. Missing delays count as false. |
| `carrier`, `origin`, `dest` | Three FSST columns | Nonempty ASCII codes. Each batch trains independent tables from up to 4,096 values per column. |

The [encoder](src/flights/files.rs) writes two temporary files, each containing three batches of all three encodings. The first two batches per file have 65,536 rows. The tails have 37,312 and 37,320 rows. A temporary in-memory manifest describes the ranges, buffer capacities and digests. The encoded files are benchmark fixtures, with no permanent container or external reader contract.

[DuckDB's C API](src/flights/db.rs) registers a benchmark-only table function inside the Rust executable. DuckDB pulls chunks during SQL execution. Each custom path reads the same batch ranges and verifies their BLAKE3 digests on first use. Only [`loom_duckdb_cached`](DUCKDB.md#verified-batch-cache) reuses verified batches across queries. Each query still decodes and writes DuckDB vectors. The Wasm host caches modules and creates fresh instances for new file metadata. It copies the guest buffers before writing DuckDB vectors. The production `loom_scan` extension and typed physical serialization are unchanged.

```sql
SELECT origin, carrier, count(*) AS n, sum(day_no) AS day_total,
       count(*) FILTER (WHERE late) AS delayed,
       count(DISTINCT dest) AS destinations
FROM flight_scan()
GROUP BY origin, carrier
ORDER BY origin, carrier
```

A fifth control uses DuckDB's built-in reader over a Snappy Parquet projection of the same five columns. It uses a different storage format and scan implementation. The SQL harness compares all 35 result groups with the CSV-derived reference for every timed query. An additional untimed pair of `EXCEPT ALL` operations compares every row, including its position, for each path.

## Cache and verification boundary

- [VerifiedKernel](../../crates/loom-ffi/src/interp/physical.rs) constructs only built-in instruction templates and checks register initialization, stationary loop limits and required increments. The input binder separately checks every batch, including run ends, packed headers, offsets, symbol lengths, ASCII and escape boundaries. Only bound programs expose executable operands internally.
- [KernelCache](../../crates/loom-ffi/src/jit/physical.rs) holds at most three compiled engines on the owning worker. One encoding identifies exactly one immutable template within this executable. Different input addresses, sizes, row counts and dictionary locations are runtime arguments. The cache holds no input slices. Arbitrary programs or multiple code-generation policies would need a richer cache key.
- The packed JIT reads 16 bytes, expands them into eight 16-lane vectors and emits 128 bytes of status codes. A scalar loop handles the final zero to fifteen groups without a speculative read. The scalar control bypasses the vector cache for a same-process comparison.

A minimal reuse example in Rust is

```rust
use loom_ffi::interp::physical::{Encoding, VerifiedKernel};
use loom_ffi::jit::physical::KernelCache;

fn scan(batches: &[(&[u8], usize)]) -> Result<(), &'static str> {
    let template = VerifiedKernel::verify(Encoding::PackedStatus)?;
    let mut cache = KernelCache::default();
    for &(bytes, rows) in batches {
        let bound = template.bind(bytes, rows)?;
        let mut output = vec![0; bound.output_len()];
        cache.get(&template)?.decode(&bound, &mut output)?;
        // Consume the decoded status codes here.
    }
    Ok(())
}
```

## Timing boundaries

Each query starts before the synchronous DuckDB call and ends after materializing and converting the result. One first-use measurement per backend precedes nine warm samples in rotating order. Each query rereads the files. The OS page cache is left enabled. First use includes compilation on demand and may include runtime initialization. CSV preparation, encoding, loading the database library and result comparisons are outside the timer.

The JSON records file read plus digest, template verification, input checks, compilation, guest setup, decoding, and transfer into DuckDB vectors. The remainder covers SQL plus other uninstrumented work, including result conversion and buffer management. Individual stage medians need not add to median total time. A failed comparison or unexpected JIT count terminates the run.

## Recorded run before direct vector output on 2026-12-15

Apple M1, macOS 26.5.2, one DuckDB 1.5.3 thread, Rust 1.92.0, LLVM 22.1.7 and Wasmtime 26.0.1. The [SQL samples](results/apple-m1-flights.json) include all nine warm timings in nanoseconds, first use, group and row checks, cache counts and per-stage measurements.

| Path | First query, ms | Warm median, ms | Warm decode only, ms |
| --- | ---: | ---: | ---: |
| DuckDB Parquet | 10.29 | 9.86 | Included in scan |
| Handwritten Rust | 29.55 | 29.01 | 2.54 |
| AnyBlox Wasm | 76.10 | 35.77 | 7.78 |
| Loom interpreter | 73.26 | 72.95 | 44.06 |
| Loom JIT | 330.13 | 29.55 | 1.04 |

The first Loom JIT query verified three templates, compiled three engines in 299.63 ms combined, reused code 15 times and checked 18 inputs. Each subsequent query reused all 18 kernels and still checked every input. The warm JIT median was 17.4% below Wasm in elapsed time and 0.54 ms above the handwritten reference.

| Warm Loom JIT stage | Median, ms |
| --- | ---: |
| File reads and integrity checks | 3.49 |
| Per-batch input validation | 1.97 |
| Compilation | 0.00 |
| Decoding | 1.04 |
| DuckDB vector transfer | 12.62 |
| SQL and remaining work | 10.41 |

Transferring results into DuckDB consumed more time than input validation and decoding combined. DuckDB's built-in reader scanned a 643,590-byte Parquet projection. The four decoder paths scanned 5,109,738 bytes and performed extra digest checks and explicit vector transfer. This is a comparison of these particular pipelines. It cannot isolate a universal advantage for either format.

### Packed SIMD control

The [separate kernel benchmark](results/apple-m1-simd-200k.json) used the same input and Wasm hashes as the [earlier run](results/apple-m1-200k.json) and checked all output bytes. For 200,000 rows in resident memory, the scalar control took 28.08 microseconds and the vectorized kernel took 4.16 microseconds. This gives **6.75×** the scalar JIT throughput and **2.88×** the handwritten reference. These numbers exclude query execution, input checks and compilation.
