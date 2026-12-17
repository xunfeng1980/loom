---
phase: quick-261217-cmv
plan: "01"
mode: quick
type: execute
autonomous: true
---

# Verify the remaining DuckDB TPC-H queries

1. Reproduce Q11, Q12, Q14 and Q20 on the pinned DuckDB build. Add regressions for the missing numeric signatures, exact results and unsafe cases.
2. Preserve DuckDB's checked decimal products and signed integer SUM output in validated, executable plans. Keep backend-specific semantics in the DuckDB adapter where possible, preserve fail-closed handling of other types and check grants.
3. Compare full audited and replayed TPC-H results with native execution. Run adapter and affected verifier tests, document the supported profile, platform limits and timings.
