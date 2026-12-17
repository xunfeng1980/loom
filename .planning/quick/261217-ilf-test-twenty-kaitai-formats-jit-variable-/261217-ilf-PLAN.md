---
phase: quick-261217-ilf
plan: "01"
mode: quick
type: execute
autonomous: true
---

# Measure real format coverage, lower variable records and stream input

1. Build a reproducible compatibility corpus of 20 upstream Kaitai formats and valid samples. Compare with the reference compiler and runtime. Report supported scope and rejected constructs without counting a reduced layout as the complete format.
2. Lower a verified variable integer/length-prefixed record subset to LLVM. Retain bounds, grants, validation and fail-closed unsupported behavior.
3. Add bounded incremental streaming over files and pipes, keeping row fragments, validation, aggregate state and budgets across reads. Require explicit finite stream limits and reject incompatible operators before I/O.
4. Test reference results, rejection paths, chunk splits, large input, cross-backend semantics, CI and the ARM interpreter. Document measurements and boundaries.
