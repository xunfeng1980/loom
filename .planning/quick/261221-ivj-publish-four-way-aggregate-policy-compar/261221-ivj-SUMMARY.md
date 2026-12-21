---
phase: quick-261221-ivj
plan: "01"
subsystem: benchmarks
tags: [jit, wasm, aggregate-policy]
requires:
  - phase: quick-261221-gxb
    provides: Trusted layout and aggregate grants
  - phase: quick-261221-gpz
    provides: Native, Wasm and Loom comparison
provides: [Four-way aggregate benchmark, Paired warm timings, Isolated authorization timings]
affects: [compute-comparison]
tech-stack:
  added: []
  patterns: [Rotated process order, Independent Python oracle]
key-files:
  created: []
  modified:
    - scripts/compute-comparison/run.py
    - tools/loom-runner/examples/compute_comparison.rs
    - docs/compute-comparison.md
key-decisions:
  - Embed the trusted layout into the benchmark host independently of the candidate.
  - Measure repeated authorization after all execution samples.
requirements-completed: [QUICK-261221-IVJ]
duration: 2min
completed: 2026-12-21
status: complete
---

# Phase quick-261221-ivj Plan 01: Four-way aggregate comparison Summary

**Native, Wasm and both Loom JIT modes matched the oracle on 1,048,576 records. The semantic grant rejected private sums and raw pairs before input while accepting a changed threshold.**

## Task Commits

1. `2e4dd9c` added the smoke checks. The original host failed on the new mode argument. `dfb0766` implemented both modes, rotated samples and timing summaries.
2. `a3e3c17` published the [commands and results](../../../docs/compute-comparison.md).

## Verification

Both locked release builds, rustfmt, Ruff, smoke, policy-only, full benchmark and Git whitespace checks passed. The CLI probes accepted four candidates and rejected eight. The full run checked 496 warm results per variant against `[547297, 46525941]`. The published table and authorization averages were checked against the generated JSON.

On the Apple M1 fixture, the paired warm difference had a median of +1.104 µs and ranged from −6.708 to +26.249 µs. Isolated authorization averaged 149.7 ns for baseline and 230.8 ns for semantic at the median process. These timings cover a reused buffer.

## Deviations from Plan

None. Production code was unchanged.

## Self-Check: PASSED

Verified all three source files, the summary and all task commits.
