---
phase: quick-261217-dnj
plan: "01"
mode: quick
type: execute
autonomous: true
---

# DuckDB recursive decoding experiment

1. Recognize a bounded SQL decoder by its syntax and semantics. Lower supported patterns to a verified Substrait DecodeScan with the existing LLVM backend. Keep existing verified-only paths strict.
2. Fall back to the original DuckDB semantics when a trusted query cannot be lowered. Surface the selected path. Test parity, fallback and failures.
3. Compare native DuckDB, a handwritten plan and SQL lowering on identical input. Document how to reproduce and what is supported.
