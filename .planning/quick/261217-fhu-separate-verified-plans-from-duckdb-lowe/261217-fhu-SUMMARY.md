---
status: complete
---

# Backend independence for portable programs

- d93cf1b made the normalized tree, result selection, output types and
  requirements across every entry the reusable validation result. DuckDB
  binding checks authorization and verifies those facts on a second walk.
- f64fc35 added per-run grants, scan preflight, strict dispatch and typed
  output checks. The LLVM path supports fixed-width i32 input and exact
  i32 accumulation for AVG. The host can select a bounded DuckDB adapter.
- a5e3f32 added real [three-way comparisons](../../../contrib/sql-ext/tests/backend_parity.rs),
  CLI refusals and [usage instructions](../../../docs/program-distribution.md).

## Local verification

The same 648-byte analyze.substrait produced identical results on the
interpreter, LLVM and DuckDB 1.5.3. The ARM64 Linux VM ran the static
5,261,400-byte interpreter against that same file and rejected a partial
input record without emitting rows.

| Input | Output |
| --- | --- |
| sensor.bin | [3, 20, 31, 75, 25.0] |
| sensor2.bin | [4, 21, 50, 132, 33.0] |

The release suites for the CLI, core, FFI, scan and SQL crates passed
355 tests with the LLVM 22 tools on PATH. The separately enabled K cursor
trace test also passed. The parser-free build passed four tests.
The rebuilt DuckDB extension passed 38 SQL comparisons and 77 expected
rejections. Core dependency, C ABI and Clippy checks passed.
The developer CLI also matched an independent calculation in all 96
runs over 32 seeded signed integer buffers, from 1 to 1,024 records.

Tests include NULL, empty aggregates, integer limits, fractional means,
FooZip overflow, missing input grants on reuse, truncated data and tight budgets.
An aggregate that swaps its output columns preserves the new ordering on
DuckDB and the interpreter. LLVM rejects that layout.

## Boundaries

The host DuckDB CLI receives up to 1,024 decoded i32 values or literal
integer rows, with one global aggregate. The plan never supplies a path.
The common byte counter covers logical materialization. It excludes
process RSS, compilation, SQL text and DuckDB internals. The shared type
walker still creates temporary expression fragments. Only the DuckDB
adapter assembles a complete SQL query. No cross-backend equivalence is
claimed outside the tested subset.
