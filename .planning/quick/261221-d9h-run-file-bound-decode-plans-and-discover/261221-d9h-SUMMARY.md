# Standalone file decoding

Verified locally on macOS arm64 with LLVM 22 on 2026-12-21.

- 24c6006 adds a bounded single-file importer. FileProgram retains the original
  identity, checks the supplied bytes, and authorizes the lowered L2S1 program.
  DecodeScan uses the same minimum scan grant as DecodeProgram. Fixed-width and
  indexed scans stage plain scalar spans into a bounded RecordInput buffer.
- f75af34 shares explicit run, read, inspect and verify between loom-runtime and
  loom. Discovery appends .substrait to the full input name. The file never
  selects another input. Portable programs remain reusable without a pin.

## Results

- Release JIT regression across 17 packages passed 440 tests. Both ignored
  worker submission tests passed separately. Without default features the
  runtime, runner and developer CLI passed 33 tests.
- All 37 portable cases passed. The two-million-record pushdown smoke test,
  scoped MCP and HTTP checks, 19-package dependency gate, formatting and
  strict Clippy checks for the three changed packages passed.
- The standalone runtime read the Parquet fixture in a temporary directory
  with an empty PATH. All 25 cells matched DuckDB's native Parquet reader.
  FooZip produced 100, 103, 105, 109 and the filtered sum was 214. Both
  SafeTensors scan encodings produced the same three floats.
- Negative tests cover replacement, truncation, duplicate input overrides,
  changed binding identity, permissions, all five budgets, snapshot rejection
  and unsupported streaming.

## Limits

The [single-file contract](../../../docs/program-distribution.md#read-a-file-with-its-plan)
requires LLVM and buffers pinned inputs. Indexed staging adds a bounded copy.
Snapshots, lists, binary fields, split and compressed spans are excluded.
Cross-platform CI and performance benchmarks were outside this local check.
