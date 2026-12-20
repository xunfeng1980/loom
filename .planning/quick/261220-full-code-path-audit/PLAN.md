# Full Loom code-path audit

## Goal

Audit all major paths in the current repository, not only JIT, and produce one
self-contained Chinese HTML report that distinguishes implemented production
paths, explicit host-native paths, experimental or disabled code, retired code,
and documentation-only aspirations.

## Parallel read-only workstreams

1. Program production and normalization: Substrait profiles, SQL/Kaitai frontends,
   DuckDB plans, pandas and Spark conversion.
2. Execution: L2S1 scalar/relational/record/decode JIT, streaming, DuckDB native,
   scalar UDF, ordinary apply/scan and backend selection/fallback.
3. Physical data and ingress: Indexed/Lance, Parquet, Vortex, MCAP, SafeTensors,
   FooZip, Kaitai layouts and DuckDB extension read paths.
4. Trust and control: validation, host grants, source identity, limits,
   publication/poison semantics, structured support, FFI and Arrow ownership.
5. Distribution and assurance: portable program, ARM runtime, packaging, MCP,
   formal/experimental remnants, test gates and deployment claims.

## Report requirements

Include an end-to-end architecture map, producer-to-executor sequence diagrams,
a comprehensive path matrix, repository entry points, supported types/operators,
backend/fallback and publication behavior, security boundaries, real-format
coverage, cross-platform/distribution status, test evidence and prioritized gaps.
Every material claim should cite concrete source/test/doc paths. Do not infer
production readiness from a focused demo. Clearly timestamp the audited worktree
and identify uncommitted P0/P1 changes.

Agents are read-only and do not commit. The root agent integrates their findings,
checks disputed claims against source and writes the HTML after the ongoing
P0/P1 integration settles.
