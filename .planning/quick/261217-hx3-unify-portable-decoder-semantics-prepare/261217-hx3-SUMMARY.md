---
status: complete
---

# Prepare portable programs and check execution contracts

- 98101ea prepares immutable typed layout and expression nodes in the
  verifier. Both EOF decoders require a complete first row, including after
  a header. An explicit repeat count can still be zero. On supported
  single-column streams a literal true guard compiles to the same plan as
  the plain read. Previously distributed record plans keep their encoding.
- 99b01d7 captures the checked decoder once during plan validation, adds
  `Program::prepare` and exposes backend support through `loom inspect` on
  the host and device. Explicit requests fail before input I/O for disabled
  or unsupported backends. The Rust Auto selector permits switching to the
  interpreter only during preparation. Grants, budgets and input checks
  are repeated on each invocation. JIT lowering is reusable and native
  compilation remains deferred until execution.

## Local verification

- 209 release tests passed across loom-ir-core, loom-substrait-scan, loom-sql
  and loom-cli with JIT and the DuckDB CLI. The portable-only SQL build
  passed 12 tests. All ten v1 fixtures were reproduced byte for byte.
  Backend support matched the conformance corpus. Clippy with warnings
  denied, formatting, workflow YAML and shell syntax checks passed.
- The packaged static runtime ran in a local ARM64 Linux VM. Eight calls
  succeeded, including inspection and queries on both sensor files and the
  nested record sample. Eight expected rejections covered missing backend
  features, denied grants, fallibility and malformed data. No remote CI ran.

## Local CLI timings

Compared release builds at 509fa0d and 99b01d7. The query in
`assets/program-distribution/kaitai/analyze.sql` read 500,000 rows from
100,000 copies of `sensor.bin`. Each variant used the same schema with the
specified validation and returned `[[300000,25.0,31]]`. Medians in milliseconds
cover process startup, plan load, I/O, decoding, filtering and aggregation.
Cases were interleaved with two warmups and seven measured invocations each.

| Interpreter case | Before | After | Elapsed time change |
| --- | ---: | ---: | ---: |
| Plain | 52.50 | 52.84 | +0.7% |
| Literal true | 88.32 | 53.21 | −39.8% |
| Minimum −100 | 93.73 | 61.10 | −34.8% |
| Range −100 to 150 | 106.16 | 67.79 | −36.1% |

One plain run reached 122 ms. Small timing differences can be noise.
These local synthetic runs do not measure long-lived host reuse or ARM speed.
The literal true case changes encoding. The range checks keep RecordInput.

## Boundaries

Complex RecordInput still requires the interpreter. The DuckDB host adapter
retains its 1,024-row cap. Backend support describes structural compatibility
and build features. Native code compilation, installed executable availability,
data validity and host grants remain execution-time checks.
