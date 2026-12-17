---
phase: quick-261217-cyo
plan: "01"
mode: quick
type: execute
autonomous: true
---

# DuckDB public queries, revocable execution and Linux builds

1. Route public SQL export and inline execution through DuckDB bound SELECTs and the existing verified plan producer. Guard binding, preserve fail-closed grants, and compare all TPC-H queries with native execution.
2. Add a trusted, plan-only host with private connection, current grants, revocation, resource bounds and no raw SQL interface. Test the same saved bytes before and after a policy change. Ordinary audit stays observational.
3. Fix the Linux DuckDB linker conflicts without disabling symbol validation. Run integration and release checks, record exact platform coverage, and document the public trust boundaries.
