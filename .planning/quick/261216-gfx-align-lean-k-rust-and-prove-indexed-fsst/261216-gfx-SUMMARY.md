---
status: complete
---

# Read, loop and indexed verification

- 78215bc checks induction intervals, loaded i32 string windows and actual capability lengths.
- 90b047a uses slice-relative reads, evaluates induction variables and records loop effects in Lean and K.
- ed2175c models LIX1 ranges, FSST symbol access, row boundaries and output budgets, with ten comparisons against Rust.
- 392ae06 adds 17 shared Rust ASTs to both CI gates.
- f8365bd updates the [scope and reproduction guide](../../../contrib/kloom/docs/SEMANTICS.md).

Local verification passed with Lean 4.30.0, K Haskell semantics and release Rust without default features. The DuckDB smoke script passed 191 Rust tests. The one K-only test skipped in that run passed in the K gate. Workspace Clippy and core ABI checks passed. The current reader matched all nine version fixtures and the snapshot and FSST suite. The original dynamic overrun was rejected, and the four-row copy recorded four reads and four events.

The Rust interval analysis is conservative. Loaded UTF-8 endpoints require runtime validation. The proofs cover modeled operations and do not establish full equivalence of implementations.
