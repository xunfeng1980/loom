---
phase: quick-261221-gpz
plan: "01"
type: execute
wave: 1
depends_on: []
autonomous: true
requirements: [COMPUTE-COMPARISON]
files_modified:
  - scripts/compute-comparison/run.py
  - scripts/compute-comparison/kernel.c
  - scripts/compute-comparison/native.c
  - scripts/compute-comparison/wasm.cjs
  - scripts/compute-comparison/record.ksy
  - scripts/compute-comparison/query.sql
  - tools/loom-runner/examples/compute_comparison.rs
  - docs/compute-comparison.md
must_haves:
  truths: ["All three programs match an independent oracle", "Measurements separate setup and execution", "Probes show what each host sees and enforces before input"]
  artifacts:
    - path: scripts/compute-comparison/run.py
      provides: Reproducible differential benchmark
    - path: docs/compute-comparison.md
      provides: Measurements and boundary evidence
  key_links:
    - from: scripts/compute-comparison/run.py
      to: tools/loom-runner/examples/compute_comparison.rs
      via: Identical fixture and compiled L2S1 plan
---

<objective>Compare native, WebAssembly and Loom on one fixed-record aggregate without changing production code.</objective>
<context>
@AGENTS.md
@docs/runtime.md
@docs/program-distribution.md
</context>
<tasks>
<task type="auto">
  <name>1. Establish equivalent workloads</name>
  <files>scripts/compute-comparison/run.py, scripts/compute-comparison/kernel.c, scripts/compute-comparison/native.c, scripts/compute-comparison/wasm.cjs</files>
  <action>Generate deterministic little-endian signed i32 pairs (private_id, reading). Compute an independent count and wide sum for reading ≥ 20. Compile identical C for native and Wasm and run via C and Node hosts. Exercise negatives, 19, 20 and wide sums. Define empty-result semantics explicitly.</action>
  <verify><automated>python3 scripts/compute-comparison/run.py --smoke</automated></verify>
  <done>Both C builds match the oracle.</done>
</task>
<task type="auto">
  <name>2. Measure the three execution paths</name>
  <files>tools/loom-runner/examples/compute_comparison.rs, scripts/compute-comparison/run.py, scripts/compute-comparison/record.ksy, scripts/compute-comparison/query.sql</files>
  <action>Compile matching SQL plus KSY to L2S1. Use the existing Loom runtime with explicit JIT and host-owned grants. Time validation, setup, first execution and repeated runs where separable. Record timing boundaries, copies and any combined stages. Check every result against the oracle. Capture raw samples, sizes, warmups, versions and build flags.</action>
  <verify><automated>python3 scripts/compute-comparison/run.py</automated></verify>
  <done>One command reproduces three checked results and timing distributions.</done>
</task>
<task type="auto">
  <name>3. Test visibility and resource controls</name>
  <files>scripts/compute-comparison/run.py, docs/compute-comparison.md</files>
  <action>Inspect delivered artifacts before supplying bytes. Vary sensitive-field use, predicate and row output separately. Probe truncated records and exceeded budgets. Record what changes are visible, what each host rejects, when input is accessed and which controls require wrapper code. Publish commands, evidence, timings and limits on generalization.</action>
  <verify><automated>python3 scripts/compute-comparison/run.py --smoke</automated></verify>
  <done>Each variant and failure has an observed outcome for every path, with semantic visibility distinguished from enforced authorization.</done>
</task>
</tasks>
<threat_model>
| Threat | Boundary | Disposition | Control |
|---|---|---|---|
| I | Artifact to input | mitigate | Use synthetic records and observe access order |
| D | Workload to host | mitigate | Bound fixture sizes and trial duration |
</threat_model>
<verification>Run smoke probes and the measured suite from the repository root.</verification>
<success_criteria>Results agree on valid fixtures and evidence supports each comparison.</success_criteria>
<output>Record execution evidence in 261221-gpz-SUMMARY.md.</output>
