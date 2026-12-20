# JIT P0/P1 hardening

## Baseline

`9cf72c9` is pushed and contains the common L2S1 JIT provider, DuckDB grouped
aggregation and Sort/Fetch, explicit Indexed/Lance JIT, and the unification
audit. This phase addresses the audit's P0/P1 items without restoring the Rust
interpreter or adding another normalized plan representation.

## Workstreams

1. **Physical MLIR safety**: reproduce the LLVM/MLIR 22 SIGSEGV with focused
   RunEnds/PackedStatus/Fsst3 cases, distinguish compiler, ExecutionEngine and
   ABI failures, and fix or explicitly feature-isolate the experimental route.
2. **DecodeScan convergence**: express multi-read, Previous, Add/Sub/Xor and
   window-previous decoding in the common L2S1 JIT, preserve verification,
   digest, overflow, limits and cache identity, then remove the C++ emitter.
3. **TPC-H vertical slices**: add composable join, decimal and date support with
   normalization, preflight, limits, output mapping and differential tests.
   Measure actual backend counts and require at least one real TPC-H JIT query.
4. **Algorithms**: replace quadratic Sort and linear group lookup with bounded
   stable merge sort and hash/group indexing while preserving NULL ordering,
   first-seen groups, AVG order, overflow and exact step accounting.
5. **Common contracts**: make publication behavior explicit, retain published
   input/output row counts on errors, and expose structured support diagnostics
   for core, normalization, physical input and output restrictions.

## File ownership

Parallel agents use disjoint ownership where practical. Shared module exports
and adapter integration are resolved by the root agent after focused tests.
No agent commits or pushes.

## Required invariants

- Substrait remains the only normalized plan; L2S1 owns production JIT.
- Unsupported DuckDB plans may fall back only during planning. Explicit JIT and
  execution failures never retry native execution.
- Buffered whole-input execution publishes only after complete success. Row
  windows may publish earlier chunks and are poisoned after failure. Record
  streaming remains EOF-only.
- Host grants, full source identity, hidden-field validation and fresh cumulative
  limits remain mandatory.
- Experimental physical MLIR is never counted as a production backend unless
  its focused runtime tests pass.

## Verification

Run focused Rust and C++/DuckDB tests per workstream, then core, FFI, DuckDB
provider/UDF/SQL/DecodeScan/Indexed/Lance, Spark/pandas, runtime-validation,
TPC-H backend counts, formatting and diff checks. Update the self-contained HTML
audit with implemented behavior and all remaining limitations.
