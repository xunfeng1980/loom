---
phase: quick-261221-ivj
plan: "01"
type: execute
wave: 1
depends_on: []
files_modified:
  - tools/loom-runner/examples/compute_comparison.rs
  - scripts/compute-comparison/run.py
  - docs/compute-comparison.md
autonomous: true
requirements: [QUICK-261221-IVJ]
must_haves:
  truths:
    - "Native, Wasm and both Loom policies agree with the independent oracle."
    - "The semantic policy rejects private and raw output before opening input."
    - "Readers can reproduce the four-way measurements and isolate authorization cost."
  artifacts:
    - path: tools/loom-runner/examples/compute_comparison.rs
      provides: "Single JIT host with two policy modes"
    - path: scripts/compute-comparison/run.py
      provides: "Rotated trials and correctness checks"
    - path: docs/compute-comparison.md
      provides: "Commands, observations and limits"
  key_links:
    - from: scripts/compute-comparison/run.py
      to: tools/loom-runner/examples/compute_comparison.rs
      via: "Two modes of the same release example running one plan"
---

<objective>
Make the last four-way aggregate comparison reproducible using only checked-in benchmark sources. Keep production code unchanged.
</objective>

<execution_context>
@/Users/macintoshhd/.codex/gsd-core/workflows/execute-plan.md
@/Users/macintoshhd/.codex/gsd-core/templates/summary.md
</execution_context>

<context>
@AGENTS.md
@.planning/STATE.md
@docs/compute-comparison.md
@scripts/compute-comparison/run.py
@tools/loom-runner/examples/compute_comparison.rs
</context>

<tasks>
<task type="auto" tdd="true">
  <name>Exercise both policies in one benchmark host</name>
  <files>tools/loom-runner/examples/compute_comparison.rs, scripts/compute-comparison/run.py</files>
  <behavior>Check the four results against one oracle, including edge cases. Deny raw rows and private sums under the semantic grant before missing-file errors. Accept the permitted threshold variant.</behavior>
  <action>Extend driver checks first. Use the same explicit JIT host, capabilities, functions, limits, candidate and data for both Loom runs. Reject unknown modes. Only semantic mode adds a host-owned aggregate grant from assets/aggregate-policy/sensor.substrait for reading and count/sum/avg. Authorize before input. Measure 10,000 repeated authorizations separately with black_box and aggregate the per-process averages by median. Preserve --smoke and --policy-only. Rotate forward and reverse order across 16 fresh processes per variant, each with a first call, five warmups and 31 timed calls. Save raw JSON samples, setup, copy, first, cold totals, warm median and inclusive p95, plus median paired semantic minus baseline process medians. Retain existing provenance and policy checks.</action>
  <verify><automated>cargo build --locked --release -p loom-cli -p loom-runner --features jit && cargo build --locked --release -p loom-runner --features jit --example compute_comparison && python3 scripts/compute-comparison/run.py --smoke && python3 scripts/compute-comparison/run.py --policy-only</automated></verify>
  <done>Both commands pass. The driver runs all four variants in smoke mode and keeps authorization timing outside execution samples.</done>
</task>

<task type="auto">
  <name>Publish reproducible results from a full run</name>
  <files>docs/compute-comparison.md</files>
  <action>Run the updated driver and use its report to refresh the table, commands, machine details, sample counts, policy distinctions and timing definitions. Report the paired difference with units and run variability. Keep conclusions specific to this fixture. Treat the temporary experiment as reference only and keep generated files out of version control.</action>
  <verify><automated>python3 scripts/compute-comparison/run.py --json target/compute-comparison.json && git diff --check</automated></verify>
  <done>All 496 warm calls per variant match the oracle. Published values agree with the report and distinguish authorization, first execution and warm calls.</done>
</task>
</tasks>

<threat_model>
## Trust Boundaries
The host owns the reference layout and grants. Candidate plans cannot choose either.

## STRIDE Threat Register
| Threat ID | Category | Component | Disposition | Mitigation Plan |
|---|---|---|---|---|
| T-IVJ-01 | Information disclosure | JIT example | mitigate | Check private and raw denials before input under the semantic grant. Use synthetic records only. |
</threat_model>

<verification>Verify both short modes and compare the full JSON to the documented four-way results.</verification>
<success_criteria>One reproducible command measures four variants without production changes or external temporary sources.</success_criteria>
<output>Create .planning/quick/261221-ivj-publish-four-way-aggregate-policy-compar/261221-ivj-SUMMARY.md after execution.</output>
