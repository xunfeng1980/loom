---
status: complete
---

# DuckDB isolation and whole-query audit

The [extension guide](../../../contrib/duckdb-ext/README.md) covers the
public controls, the observation boundary and reproducible tests. The
default mode is off. Both supported and unsupported queries retain their
original DuckDB execution plan. Enforcement remains out of scope.

| Commit | Result |
| --- | --- |
| 4560688 | Add a dependency check that caught the SQL parser in generic FFI |
| dae4691 | Move the SQL producer, ABI and tests into the DuckDB adapter and use pinned source headers |
| 4bb4621 | Traverse the bound tree, emit a typed Substrait Plan, validate it and record decisions per connection |
| 3522a01 | Move SQL regression checks, add connection and TPC-H tests, document and wire CI |

The new Rust package under `contrib/duckdb-ext/rust` links the shared runtime.
`git diff --exit-code b97ec08 HEAD -- crates` showed no differences from
before the SQL frontend was introduced. The generic dependency and symbol
checks now run independently of the extension build. CMake downloads the
checksum-pinned DuckDB source package for headers missing from the
amalgamation. Offline builds can provide an extracted source directory.

## Verification on DuckDB 1.5.3, macOS arm64

- The smoke suite passed 277 Rust tests and the normally ignored K trace
  test passed separately. The adapter accounts for 16 of the 278 passes.
  Release Clippy, adapter Clippy including tests, Rust formatting, Ruff,
  core and adapter ABI guards, workflow YAML and shell syntax checks passed.
- Interpreter and LLVM builds each passed 14 ordinary query comparisons,
  log retention and redaction, two live connections to the same database,
  13 explicit SQL comparisons and 25 expected failures, plus 35 existing
  plan comparisons and 71 expected failures. The frozen FooZip test returned
  214. Running the documented SQL produced a 249-byte verified filter and
  identical 474-byte join sizes with denied and verified outcomes.
- TPC-H SF 0.01 returned identical results with audit off and on for 22/22.
  Q13 verified. First unsupported reasons were DATE (7), DECIMAL (5),
  dependent joins (5), other join types (3) and materialized CTE (1).
  Eight warmed pairs on one thread had median CLI totals of 32 and 33 ms
  and a median paired difference of +1 ms. These estimates reflect early
  exits for unsupported plans. All 22 recorded base-table reads.
- No remote CI or push. Existing deprecated-ingress warnings and a macOS
  deployment-target warning for BLAKE3 appeared during successful builds.
