---
status: complete
---

# Fixed integer records on LLVM and DuckDB

- 7012eb0 derives read-only, verified layouts for fixed integer EOF streams
  and provides a 16-byte mixed-endian [sensor schema](../../../assets/program-distribution/kaitai/fixed.ksy).
- a4d29ef fuses validation and SQL with LLVM and adds the explicit
  `duckdb-native` backend. With LLVM, the lowered record loop writes
  directly into the caller's typed DuckDB vectors. Without LLVM, checked
  Rust reads populate the same chunks. The CLI adapter stays available.
- 3d700f6 adds the fixed program to the ARM64 package and tests both
  native DuckDB configurations in the CI workflow.

## Local verification

233 release tests passed across loom-sql, loom-cli, loom-substrait-scan and
loom-ir-core. The separate portable build passed 12 tests. The corpus now
has 41 execution cases per backend and two rejected plans. It passed with
and without the source frontends. The native adapter's six integration
tests also passed without LLVM. All 11 fixtures were reproduced byte for
byte. Formatting, Clippy, YAML and shell syntax checks passed. No remote
CI ran.

Nine calls succeeded and ten expected refusals were observed in an ARM64
Linux VM with the static 5,060,928-byte interpreter. The same 709-byte
Substrait program on the host and device returned `[[3,25.0,31]]` on the
five records and rejected a budget one step below 60.

## Local benchmark

The [reproducible benchmark](../../../contrib/sql-ext/examples/fixed_records.rs)
uses one million rows, 16 MB and 12 million steps. The five-record fixture
is repeated 200,000 times. All implementations returned `[[600000,25.0,31]]`.
A separate file-based CLI run confirmed that all three supported paths
reject 11,999,999 steps without any result bytes.

| Path | First call (ms) | Warm median, 9 runs (ms) |
| --- | ---: | ---: |
| Interpreter | 123.730 | 121.468 |
| LLVM JIT | 7.277 | 2.403 |
| Native DuckDB with LLVM vectors | 16.852 | 7.415 |
| Native DuckDB with Rust vectors, separate build | 16.044 | 9.970 |
| Hand-written Rust loop | — | 1.308 |

The first Loom call includes plan load, preparation and execution. Warm
calls reuse in-memory data and prepared programs with fresh authorization.
Each DuckDB call opens a private single-threaded database with external
access and optimizer rewrites disabled. SQL compilation, data generation
and file I/O are excluded. These are local synthetic host results.

## Boundaries

The fixed layout excludes conditional fields, substreams and variable sizes.
The JIT supports required BIGINT projections and COUNT. The native DuckDB
adapter supports a bounded global aggregate profile. The host selects a
trusted shared library by absolute path. Only the interpreter is enabled
in the ARM64 package. See [execution rules](../../../docs/program-distribution.md#run-fixed-records-on-native-backends).
