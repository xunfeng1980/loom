---
phase: quick-261217-fhu
plan: "01"
mode: quick
type: execute
autonomous: true
---

# Backend independence

1. Retain immutable checked Substrait and typed results with host-independent requirements. Move DuckDB capability, SQL production and binding behind an adapter while keeping existing call sites usable.
2. Route portable interpreter and optional LLVM JIT through the same checked plan, per-run grants and limits. Reject unverifiable backend changes. Keep the minimal device build.
3. Compare identical artifacts on real DuckDB, interpreter and LLVM. Cover denied inputs, unsupported shapes, resource ceilings, overflow and NULLs. Document the exact contract and remaining differences.
