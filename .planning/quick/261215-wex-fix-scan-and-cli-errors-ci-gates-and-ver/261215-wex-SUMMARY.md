---
status: complete
---

# SQL and verification regressions

Before the fixes an invalid scan could return a diagnostic row and produce a count of one. An invalid builder could also pass a shell check because the verifier CLI returned zero. Commit `797ad4b` makes both failures explicit. Callers that want a native Parquet scan can use `read_parquet` directly.

Commit `e216cfd` charges loop bodies by execution count, checks arithmetic overflow, and enforces step and append limits in the interpreter. The verifier, Rust interpreter and K model now agree on three appends for a cursor with limit five and stride two. Tests also cover nested loops, branches and empty ranges.

Commit `9339995` addresses workspace Clippy findings and documents the FFI contract. Commit `337280e` restores the CI scripts, runs actual SQL and checks CLI status, K outcomes and a Rust/K cursor trace.

## Local validation on macOS arm64

- DuckDB 1.5.3 matched 10,000 rows, their order and types, and a filtered aggregate. Stale, missing and corrupt sidecars and a missing host file all raised the expected SQL errors.
- The interpreter smoke suite passed 179 tests. The one K-dependent test also passed in the dedicated K job. The smoke suite excludes the Vortex and Lance ingress packages.
- The selected JIT suite passed 129 tests. Its coverage overlaps with the interpreter suite.
- The Lean model checked successfully. The verifier job passed 38 IR tests and six loop tests, accepted both valid CLI inputs and rejected the two invalid inputs.
- All 14 K fixtures matched the expected status and append counts. Five harness tests and seven loop tests passed, including the K trace comparison.
- Workspace release Clippy with default features disabled and warnings denied, core dependency and ABI checks, shell syntax and actionlint passed. Hosted Linux Actions have not run.
