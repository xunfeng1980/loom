---
status: complete
---

# SQL with verified Kaitai records

- 1984a2b adds a typed, bounded RecordInput extension and checks field
  dependencies, group spans, operation types, repetition and output schema.
  The interpreter reuses checked types across buffers and enforces input,
  progress, data and resource checks for every execution.
- 9976a79 adds `loom compile QUERY.sql --schema FORMAT.ksy -o PROGRAM.substrait`
  and `compile_with_schema`. The table name comes from `meta.id`.
  Original single-column scans retain their exact encoding. RecordInput
  requires the interpreter. Explicit JIT and DuckDB requests fail.
- ef56299 packages the [example](../../../docs/kaitai.md), adds two
  conformance cases and exercises both layouts in the ARM64 CI job.

## Local verification

- 113 release tests across the SQL, CLI and scan crates with LLVM and DuckDB
  plus 80 core tests passed. Eight tests also passed in the separate portable
  configuration. All ten conformance fixtures were reproduced byte for byte.
  The corpus has 38 execution cases per backend and two malformed plans.
  Clippy and formatting checks passed. No remote CI was run.
- The official Kaitai Struct 0.11 JavaScript compiler and runtime produced
  matching values for both temperature files, nested packets, sized TLV
  switches, enum termination, padded strings and both branches of a bit-field
  condition. The comparison normalizes absent fields to NULL and bytes to hex.
- The 534-byte single-column query ran on the interpreter, LLVM and DuckDB
  with results `[[3,25.0,31]]` and `[[4,33.0,50]]`. The 894-byte record
  query on the 46-byte mixed-endian sample returned `[[3,25.0,31]]`.
  Both ran in an ARM64 Linux VM with the packaged static runtime. Seven
  successful invocations and six expected rejections were observed.

## Boundaries

Loom maps one final dynamic repetition to rows, broadcasts header fields
and flattens nested members and constant repetitions. Unsupported KSY
features include arbitrary nested dynamic arrays, positioned instances,
imports, recursive or parameterized types and custom byte processors.
The [profile](../../../docs/kaitai.md) documents additional limits and
differences from a general Kaitai Struct compiler.
