---
phase: quick-261217-ejr
plan: "01"
mode: quick
type: execute
autonomous: true
---

# Extend the standalone SQL runtime

1. Extend typed SQL binding, predicates, grouped measures, ordering and limits. Verify emitted plans with the shared validator.
2. Add bounded recursion, equi-joins and host execution limits. Test SQL NULL semantics, overflow and rejection paths.
3. Compile supported verified pipelines to cached LLVM kernels independently of DuckDB. Compare both backends on examples and a million-row decode. Document coverage and limits.
