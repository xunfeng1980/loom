# Execution and verification

Loom takes inspiration from [AnyBlox](https://gienieczko.com/anyblox-paper).
A producer can ship a decoder alongside a data file. The consumer must
implement the [Substrait extensions](substrait.md) used by that decoder.
Loom supports a subset of Substrait and is still experimental.

## What runs

| Input | Validation and execution |
| --- | --- |
| `Kernel` | The L2Core verifier checks bounded reads, loops, types and budgets. General programs run in the interpreter. A matching fixed-width reader can scan columns directly. |
| `IndexedScan` | The reader checks the schema, file bindings and byte spans before projecting Arrow columns. |
| `FixedWidthScan` | The reader checks the input digest, dimensions and contiguous ranges, then uses the indexed reader. |
| `DecodeScan` | The LLVM build checks the integer instructions and compiles the first-value and subsequent-value programs. |
| `ExtendedExpression` | The scalar validator checks function references, types and limits before emitting vector instructions for a DuckDB loop or LLVM JIT. |

The default DuckDB build runs without LLVM. Enable `LOOM_UDF_JIT` for
[`loom_apply_jit`](duckdb-udf.md), [compiled HTTP functions](duckdb-serve.md)
and [`DecodeScan`](duckdb-foozip.md). The separate Rust MLIR/LLVM backend
is tested offline against the interpreter.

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
| Fill fixed-width vectors | `loom_scan_open`, `loom_scan_read`, `loom_scan_close` |
| Read indexed Arrow columns | `loom_index_open`, `loom_index_read`, `loom_index_close` |
| Validate and lower a scalar expression | `loom_udf_compile` |
| Release returned strings or buffers | `loom_free_cstr`, `loom_free_bytes` |

The [IR core](../crates/loom-ir-core) owns Kernel and IndexedScan plans,
bindings and routing. The [scan crate](../crates/loom-substrait-scan)
owns FixedWidthScan and DecodeScan. The [FFI crate](../crates/loom-ffi)
implements the interpreter, vector readers and scalar lowering. Format
adapters live in separate [crates](../crates).

## Test changes

Run these checks from the repository root. See the [Lean and K guide](../contrib/kloom/docs/SEMANTICS.md)
for the separate formal checks and their prerequisites.

```sh
cargo test --workspace
bash scripts/e2e-full.sh
```
