---
status: complete
---

# Substrait scalar functions

The original scalar-only work was completed in the broader
[protocol migration](../261216-wy6-unify-loom-public-wire-formats-on-substr/261216-wy6-SUMMARY.md).
Commit `bf25be7` removes the custom scalar parser, the four retired sample
files and the old generator. The interpreter and LLVM share checked
operations lowered from ExtendedExpression. Clip, double, overflow,
NULL handling, cache replacement and HTTP registration passed on DuckDB
v1.5.3. The two-round native comparison was a functional benchmark check.
