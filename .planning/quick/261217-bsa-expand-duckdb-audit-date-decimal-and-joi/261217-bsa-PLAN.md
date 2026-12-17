---
phase: quick-261217-bsa
plan: "01"
mode: quick
type: execute
wave: 1
depends_on: []
autonomous: true
requirements: ["261217-bsa"]
files_modified:
  - contrib/duckdb-ext/audit/bound.cpp
  - contrib/duckdb-ext/rust/src/audit.rs
  - contrib/duckdb-ext/rust/src/audit/expr.rs
  - contrib/duckdb-ext/rust/src/audit/relation.rs
  - contrib/duckdb-ext/rust/src/audit/tests.rs
  - contrib/duckdb-ext/tests/audit.py
  - contrib/duckdb-ext/README.md
must_haves:
  truths:
    - "Ordinary SELECTs preserve dates, exact decimal shapes and join semantics in audit."
    - "Only complete validated, capable and authorized plans earn verified."
    - "All 22 TPC-H results match with audit off and on."
  artifacts:
    - path: contrib/duckdb-ext/audit/bound.cpp
      provides: "Bound type and join metadata"
    - path: contrib/duckdb-ext/tests/audit.py
      provides: "Result and decision regressions"
  key_links:
    - from: contrib/duckdb-ext/audit/bound.cpp
      to: contrib/duckdb-ext/rust/src/audit.rs
      via: "Typed JSON bridge to Substrait and existing validate_plan gates"
---

<objective>
Extend whole-query audit inside contrib/duckdb-ext and measure verified coverage against 1/22 on b427b7b. Preserve DuckDB execution, the explicit SQL profile and all crates.
</objective>

<execution_context>
@/Users/macintoshhd/.codex/gsd-core/workflows/execute-plan.md
@/Users/macintoshhd/.codex/gsd-core/templates/summary.md
</execution_context>

<context>
@AGENTS.md
@.planning/STATE.md
@contrib/duckdb-ext/README.md
</context>

<tasks>
<task type="auto" tdd="true">
  <name>Preserve DATE and exact DECIMAL throughout audit</name>
  <files>contrib/duckdb-ext/audit/bound.cpp, contrib/duckdb-ext/rust/src/audit.rs, contrib/duckdb-ext/rust/src/audit/expr.rs, contrib/duckdb-ext/rust/src/audit/relation.rs, contrib/duckdb-ext/rust/src/audit/tests.rs</files>
  <behavior>Test pre-epoch dates, negative and wide decimals, distinct scales, nulls and malformed metadata. Inspect emitted types and values.</behavior>
  <action>Carry signed epoch days and exact unscaled decimal values with checked precision and scale across scans, literals, casts, arithmetic, aggregates and output checks. Keep audit-specific types local. Reject unrepresentable values and mismatched types without rounding or weakening Loom checks.</action>
  <verify><automated>cargo test --locked -p loom-duckdb --lib audit</automated></verify>
  <done>Supported plans retain bound types, precision, scale and nullability. Invalid mappings cannot verify.</done>
</task>

<task type="auto" tdd="true">
  <name>Translate additional joins and address remaining TPC-H gaps</name>
  <files>contrib/duckdb-ext/audit/bound.cpp, contrib/duckdb-ext/rust/src/audit/relation.rs, contrib/duckdb-ext/rust/src/audit/expr.rs, contrib/duckdb-ext/rust/src/audit/tests.rs, contrib/duckdb-ext/tests/audit.py</files>
  <behavior>Check both input bindings, outer null extension, semi/anti output sides, correlated references, duplicate keys, missing grants and unsupported children.</behavior>
  <action>Map join kinds and predicates using resolved bindings and exact output ordering. Rebuild and inspect first failures across all queries. Cover dependent, marker and scalar joins, materialized CTEs and remaining expressions wherever complete semantics fit the existing verifier. Preserve NULL behavior, cardinality, independent table inventory and traversal limits. Fail closed on incomplete translation. Never special-case SQL text or query IDs, drop operators or change execution.</action>
  <verify><automated>cargo test --locked -p loom-duckdb --lib &amp;&amp; cmake --build contrib/duckdb-ext/build &amp;&amp; python3 contrib/duckdb-ext/tests/audit.py</automated></verify>
  <done>Ordinary queries exercise positive and negative decisions, with identical native results and complete base reads.</done>
</task>

<task type="auto">
  <name>Repeat the full comparison and publish measured coverage</name>
  <files>contrib/duckdb-ext/tests/audit.py, contrib/duckdb-ext/README.md</files>
  <action>Run DuckDB 1.5.3 TPC-H SF 0.01 on identical data. Compare every row and multiplicity for each query, verify table inventories and retain Q13 verification. Report verified IDs and count versus 1/22 separately from result parity. Record remaining decisions, first reasons and eight warmed alternating timing pairs on one thread. Recheck ABI, SQL and session isolation.</action>
  <verify><automated>python3 contrib/duckdb-ext/tests/audit.py --tpch &amp;&amp; bash contrib/duckdb-ext/tests/check-abi.sh &amp;&amp; uv run contrib/duckdb-ext/tests/sql.py &amp;&amp; uv run contrib/duckdb-ext/tests/connections.py &amp;&amp; git diff --exit-code b427b7b -- crates</automated></verify>
  <done>22/22 result comparisons pass. Documentation states actual verification coverage, timings and residual limitations.</done>
</task>
</tasks>

<threat_model>
The bound tree crosses a private C++ to Rust bridge. Mitigate tampering by checking type metadata, bindings and complete tree authorization. Mitigate resource exhaustion with existing limits and disclosure with redacted reasons.
</threat_model>

<verification>Run all task checks against the rebuilt extension. Confirm product changes stay under contrib/duckdb-ext.</verification>
<success_criteria>Typed and join regressions pass, coverage improves over Q13 alone and every native result is preserved.</success_criteria>
<output>Create 261217-bsa-SUMMARY.md beside this plan with commands and measured results.</output>
