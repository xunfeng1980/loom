---
status: complete
---

# Substrait validation, capabilities and authorization

- `bd385d6` checks the seven remaining relation forms and records resource and backend requirements across all PlanRel entries. It checks write schemas and modes, update assignments, DDL defaults and views, all five exchange kinds and extension envelopes. Statements producing no rows cannot supply a relational input. Unsupported operators and ungranted reads cannot be bound, including in unselected roots.
- `e598df1` exposes validation, backend checks and read-only authorization through the CLI and routes DuckDB through the same checks. File paths are bound only after authorization. The [insert example](../../../assets/plans/insert-orders.substrait) passes validation and fails the two remaining gates independently.
- `e76021b` documents [the three stages and limitations](../../../docs/substrait.md#check-each-stage-separately). No new execution permission or dynamic registration was added.

Work was divided among mutation validation, exchange and extension validation, conformance fixtures and integration. An independent review identified repeated CSV rendering for unsupported multi-file reads, unchecked extensions on file formats, and incomplete validation hiding errors on later roots. The changes validate every file option, render a single supported input at most once, mark opaque extensions explicitly and continue checking independent roots.

## Limits

The counts measure successful fixtures per Protobuf oneof, not universal conformance. The three generic relation extensions have structural checks only. Their payloads and output types need extension-specific validators. A dependent operator requiring that output fails with incomplete validation. The pinned type and function profile still applies. DuckDB remains read-only through Loom. Capabilities are checked offline against the operator profile. Engine availability, physical file integrity and actual permissions are checked at binding and runtime. New relational checks are outside the Kernel proofs.

## Verification on macOS ARM64

- Debug tests passed for the core (79), CLI (13), scan (5) and the FFI Substrait filter (8). The release subset overlaps those cases.
- Workspace Clippy with the CI flags, the ABI and dependency checks, targeted rustfmt, Ruff, local Markdown links and git diff checks passed. No remote CI was run.
- DuckDB v1.5.3 JIT and non-JIT builds each passed 35 SQL comparisons and 71 expected error cases. Validation exercised 26/26 relation forms (including three opaque envelopes) and 17/17 expression forms. Execution exercised 19/26 and 17/17 respectively. Failure cases rechecked the orders table in the same connection and checked that no exchange target was created.
- The smoke suite passed 261 release tests with zero failures, excluding the Vortex and Lance ingress packages. Its one ignored K case passed separately. Physical Parquet comparison, UDF and HTTP tests passed. FooZip passed 100,003 values and the composed query returned 214 with an unchanged extension hash. The macOS linker warned about an existing BLAKE3 object built for macOS 26.5 while targeting 26.0.
