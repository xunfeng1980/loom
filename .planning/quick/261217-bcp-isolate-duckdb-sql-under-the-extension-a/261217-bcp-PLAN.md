---
phase: quick-261217-bcp
plan: "01"
mode: quick
type: execute
wave: 1
depends_on: []
autonomous: true
requirements: ["261217-bcp"]
files_modified:
  - Cargo.toml
  - Cargo.lock
  - crates/loom-ffi/Cargo.toml
  - crates/loom-ffi/src/plan.rs
  - crates/loom-ffi/src/plan/sql.rs
  - crates/loom-ffi/include/loom.h
  - contrib/duckdb-ext/rust/Cargo.toml
  - contrib/duckdb-ext/rust/src/lib.rs
  - contrib/duckdb-ext/rust/src/sql.rs
  - contrib/duckdb-ext/rust/src/audit.rs
  - contrib/duckdb-ext/rust/include/loom_duckdb.h
  - contrib/duckdb-ext/loom_sql.cpp
  - contrib/duckdb-ext/audit/session.cpp
  - contrib/duckdb-ext/audit/bound.cpp
  - contrib/duckdb-ext/loom_extension.cpp
  - contrib/duckdb-ext/CMakeLists.txt
  - scripts/check-core-invariants.sh
  - contrib/duckdb-ext/tests/audit.py
  - docs/duckdb-sql.md
must_haves:
  truths:
    - "DuckDB SQL support builds under the extension. Generic Loom builds exclude the DuckDB frontend."
    - "An opted-in session sees whole SELECT diagnostics including reads outside loom_query."
    - "Audit results never change the native query result or authorize access."
  artifacts:
    - path: contrib/duckdb-ext/rust/Cargo.toml
      provides: "One extension archive with the shared FFI"
    - path: contrib/duckdb-ext/audit/session.cpp, contrib/duckdb-ext/audit/bound.cpp
      provides: "Read-only bound-plan observation and session diagnostics"
    - path: contrib/duckdb-ext/tests/audit.py
      provides: "Orders regression and TPC-H measurements"
  key_links:
    - from: contrib/duckdb-ext/CMakeLists.txt
      to: contrib/duckdb-ext/rust/Cargo.toml
      via: "Locked Cargo build and single Rust archive"
    - from: contrib/duckdb-ext/audit/session.cpp, contrib/duckdb-ext/audit/bound.cpp
      to: contrib/duckdb-ext/rust/src/audit.rs
      via: "Bound operator and expression metadata for verified in-memory Substrait"
---

<objective>
Isolate DuckDB SQL integration and let users measure whole-query verification coverage without affecting execution. Leave loom-ir-core unchanged.
</objective>

<execution_context>
@/Users/macintoshhd/.codex/gsd-core/workflows/execute-plan.md
@/Users/macintoshhd/.codex/gsd-core/templates/summary.md
</execution_context>

<context>
@AGENTS.md
@.planning/STATE.md
@docs/duckdb-sql.md
@assets/plans/orders.sql
@scripts/check-core-invariants.sh
</context>

<tasks>
<task type="auto" tdd="true">
  <name>Move the SQL frontend and C ABI into the DuckDB extension</name>
  <files>Cargo.toml, Cargo.lock, crates/loom-ffi/Cargo.toml, crates/loom-ffi/src/plan.rs, crates/loom-ffi/src/plan/sql.rs, crates/loom-ffi/include/loom.h, contrib/duckdb-ext/rust/Cargo.toml, contrib/duckdb-ext/rust/src/lib.rs, contrib/duckdb-ext/rust/src/sql.rs, contrib/duckdb-ext/rust/include/loom_duckdb.h, contrib/duckdb-ext/loom_sql.cpp, contrib/duckdb-ext/CMakeLists.txt, scripts/check-core-invariants.sh</files>
  <behavior>Only the extension archive exports loom_sql_prepare. Both archives expose generic FFI functions. Existing grant, export and error tests pass.</behavior>
  <action>Adjust dependency and symbol guards first. Relocate the locked sqlparser producer, catalog callback, SQL ABI and tests to the extension package. Refresh the generic header and put SQL declarations beside their C++ caller. Build one staticlib incorporating loom-ffi as an rlib with default features disabled. Preserve allocator, panic handling, buffer ownership, loom_plan_compile, loom_compile and loom_query behavior. Guard against SQL dependencies leaking into core or generic FFI and retain existing dependency checks.</action>
  <verify><automated>cargo test --locked --manifest-path contrib/duckdb-ext/rust/Cargo.toml --lib &amp;&amp; bash scripts/check-core-invariants.sh</automated></verify>
  <done>Generic FFI excludes the frontend, the extension links one Rust archive, and both explicit SQL interfaces retain their checks.</done>
</task>

<task type="auto" tdd="true">
  <name>Observe ordinary SELECTs at post-bind</name>
  <files>contrib/duckdb-ext/loom_extension.cpp, contrib/duckdb-ext/audit/session.cpp, contrib/duckdb-ext/audit/bound.cpp, contrib/duckdb-ext/rust/include/loom_duckdb.h, contrib/duckdb-ext/rust/src/lib.rs, contrib/duckdb-ext/rust/src/audit.rs, contrib/duckdb-ext/CMakeLists.txt</files>
  <behavior>Audit starts disabled. A complete mapped tree reaches the existing verifier. Any unmapped child prevents a verified result. Diagnostics are local to one connection.</behavior>
  <action>Register the DuckDB 1.5.3 post_bind_function and session controls. Traverse the resolved logical tree read-only, preserving object identities, column bindings, types, casts, joins, functions and output ordering. Convert supported trees to bounded in-memory Substrait and invoke Loom's typed verifier. Return diagnostic status, observed reads, failure reason and timing. Distinguish unsupported mapping from verifier failure. Contain failures, bound traversal and prevent recursive inspection or diagnostics overwriting themselves. Never reparse SQL, infer grants, emit SQL, rebind, rewrite or block execution in audit mode.</action>
  <verify><automated>cargo test --locked --manifest-path contrib/duckdb-ext/rust/Cargo.toml --lib audit</automated></verify>
  <done>Only complete verified plans earn success. DuckDB optimizes and runs its original tree on every audit outcome.</done>
</task>

<task type="auto" tdd="true">
  <name>Exercise orders and measure whole-query coverage</name>
  <files>contrib/duckdb-ext/tests/audit.py, docs/duckdb-sql.md</files>
  <behavior>Audit observes both orders and customers when the join surrounds loom_query. A LEFT JOIN preserves unmatched rows. Unsupported SQL still executes normally. Disabling audit and using a second connection confirm isolation.</behavior>
  <action>Compare native results with audit off and on for ordinary orders filters, joins, grouped counts, ORDER BY, LIMIT, shadowing and unsupported expressions. Include the documented orders-only grant with the customers join outside the wrapper and retain the inner denial test. Run all 22 TPC-H queries on the same fixture, recording coverage by status, reasons, scale factor and paired timings after warm-up. Document reproducible commands, session controls, limits, bind-time side effects and prepared execution scope. State that audit confers no security guarantee.</action>
  <verify><automated>uv run contrib/duckdb-ext/tests/audit.py</automated></verify>
  <done>Actual order comparisons and TPC-H outcomes account for every query. Failures and unsupported cases remain visible separately from verified plans.</done>
</task>
</tasks>

<threat_model>
DuckDB supplies bound metadata across the C ABI. Session diagnostics stay within the originating connection.

| Threat ID | STRIDE | Component | Disposition | Mitigation |
| --- | --- | --- | --- | --- |
| T-bcp-01 | T | Translation | mitigate | Reject incomplete mappings for verification and test outer reads. |
| T-bcp-02 | I | Diagnostics | mitigate | Retain bounded session metadata without raw SQL or literals. |
| T-bcp-03 | D | Bound tree | mitigate | Limit size and depth and contain conversion errors. |
| T-bcp-SC | T | Dependencies | mitigate | Keep locked versions and verify archive symbols and dependency trees. |
</threat_model>

<verification>
Rebuild via bash scripts/duckdb-smoke-test.sh, run the audit, contrib/duckdb-ext/tests/sql.py and scripts/duckdb-plan.py suites against that build, then check git diff --check and confirm no loom-ir-core changes.
</verification>

<success_criteria>
Quick goal and request 261217-bcp are covered by isolation in task 1, observation in task 2 and measured regressions in task 3. No separate phase requirements, research or locked context decisions apply.
</success_criteria>

<output>
The orchestrator records checks, measurements and limitations in .planning/quick/261217-bcp-isolate-duckdb-sql-under-the-extension-a/261217-bcp-SUMMARY.md and owns commits.
</output>
