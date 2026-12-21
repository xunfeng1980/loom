---
phase: quick-261221-gxb
plan: "01"
type: execute
wave: 1
depends_on: []
autonomous: true
requirements: [P0]
files_modified:
  - crates/loom-runtime/src/lib.rs
  - crates/loom-runtime/src/aggregate_policy.rs
  - tools/loom-runner/src/lib.rs
  - scripts/compute-comparison/run.py
  - docs/runtime.md
  - docs/compute-comparison.md
must_haves:
  truths:
    - "A trusted reading aggregate may change its threshold and return one global row."
    - "Private field use, layout changes and raw output fail before data access."
    - "The optionless runner retains its existing behavior."
  artifacts:
    - path: crates/loom-runtime/src/aggregate_policy.rs
      provides: Checked RecordInput aggregate authorization
    - path: scripts/compute-comparison/run.py
      provides: Pre-open denial and allowed result probes
  key_links:
    - from: tools/loom-runner/src/lib.rs
      to: crates/loom-runtime/src/aggregate_policy.rs
      via: Shared run and verify preflight on the loaded Program
---

<objective>Let the host restrict an external fixed RecordInput query to approved columns and aggregate functions before opening data.</objective>
<execution_context>
@/Users/macintoshhd/.codex/gsd-core/workflows/execute-plan.md
@/Users/macintoshhd/.codex/gsd-core/templates/summary.md
</execution_context>
<context>
@AGENTS.md
@crates/loom-runtime/src/program.rs
@docs/compute-comparison.md
</context>
<tasks>
<task type="auto" tdd="true">
  <name>1. Authorize the validated aggregate</name>
  <files>crates/loom-runtime/src/aggregate_policy.rs, crates/loom-runtime/src/lib.rs</files>
  <behavior>Reject private references through renaming, nested arithmetic and filters, swapped physical fields, unsupported reads, grouping and raw rows. Allow COUNT(*) and SUM(reading) with either approved predicate threshold.</behavior>
  <action>Build a host policy from a separately validated trusted reference plan and explicit column and aggregate allowlists. Require an exact fixed external record layout and schema match. Resolve permitted source ordinals against trusted names. Trace each filter, projection, emit mapping and measure argument back to source fields through the checked plan. Require one global aggregate result row with only authorized measures. Deny ambiguous mappings, unknown expressions, unapproved functions and unsupported shapes. Preserve existing grants and bounds.</action>
  <verify><automated>cargo test --locked -p loom-runtime --no-default-features aggregate_policy</automated></verify>
  <done>Tests distinguish same-schema plans by field use and accept a changed threshold without comparing full plan bytes.</done>
</task>
<task type="auto" tdd="true">
  <name>2. Enforce the optional host policy on run and verify</name>
  <files>tools/loom-runner/src/lib.rs</files>
  <behavior>Malformed policies and unsupported routes fail closed. Policy denial precedes a missing input error in buffered and streaming runs. Verify never opens data.</behavior>
  <action>Add --aggregate-policy FILE to shared argument handling and usage. Load bounded host JSON with a trusted reference plan path and both allowlists. Reject ambiguous or invalid configuration. Apply authorization to the same validated Program used for execution before any data binding, opening or alternate dispatch. Keep capability and function checks, limits and optionless execution intact.</action>
  <verify><automated>cargo test --locked -p loom-runner --features jit</automated></verify>
  <done>Both commands apply the same decision and denial emits no rows.</done>
</task>
<task type="auto">
  <name>3. Demonstrate the boundary with the comparison fixture</name>
  <files>scripts/compute-comparison/run.py, docs/runtime.md, docs/compute-comparison.md</files>
  <action>Keep the original optionless controls. Use the base plan as trusted layout and allow reading, count and sum. With a nonexistent input, assert policy-specific denial of SUM(private_id) and raw output in verify and run, including streaming. Verify the threshold change from 20 to 21 and check its executed result against the oracle. Document policy format, commands, trust assumptions and limits on inference protection.</action>
  <verify><automated>python3 scripts/compute-comparison/run.py --smoke</automated></verify>
  <done>Reproducible output distinguishes semantic denial from missing data and validates both permitted thresholds.</done>
</task>
</tasks>
<threat_model>
| Threat | Boundary | Disposition | Control |
|---|---|---|---|
| Tampering | Producer layout to host schema | mitigate | Match the trusted layout and resolve source ordinals |
| Information disclosure | Query to data | mitigate | Check lineage and aggregate-only output before input access |
| Information disclosure | Repeated approved queries | accept | Document that aggregate authorization provides no inference guarantee |
</threat_model>
<verification>Run focused Rust tests and the smoke comparison with rebuilt release binaries.</verification>
<success_criteria>Only permitted global aggregates reach input under the policy. Existing controls still pass.</success_criteria>
<output>Record commands and outcomes in 261221-gxb-SUMMARY.md.</output>
