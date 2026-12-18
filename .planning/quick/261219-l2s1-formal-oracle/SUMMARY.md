# L2S1 K / Lean / differential oracle — summary

## Delivered

- Added `contrib/kloom/formal/SubstraitL2Core.lean`: normalized VirtualTable,
  Filter and explicit-emit Project semantics over required/nullable int32,
  int64 and Boolean expressions, with static checks, bounded execution and
  general schema/resource theorems.
- Added `SubstraitL2CoreRefinement.lean`: an unbudgeted relation reference that
  shares modeled scalar primitives and proves the successful bounded-to-
  reference implication. Failure priority and Rust refinement are excluded.
- Added `contrib/kloom/src/l2s1.k`: independent K executable semantics with
  actual values, status and steps, checked overflow, three-valued logic,
  short-circuiting and resource failures.
- Added 20 shared real-Plan vectors. The Rust harness loads production
  `substrait_l2core::Program`, executes it, serializes the loaded Plan to both K
  and Lean, and compares values, status, steps, cells and complete output
  schema/nullability. Unsupported constructs fail explicitly.
- Added production nullability regression tests and a Lean axiom audit. General
  theorems use only standard Lean axioms; `native_decide` is confined to finite
  examples and generated vectors.
- Added `contrib/kloom/scripts/l2s1-diff.sh`, CI integration, coverage entries
  and precise proof-boundary documentation. Legacy L2Core evidence remains
  reference-only and the production end-to-end entry remains unverified.

## Public general theorems

- `SubstraitL2Core.verified_program_safe`
- `SubstraitL2Core.successful_static_step_bound`
- `SubstraitL2Core.successful_static_cell_bound`
- `SubstraitL2Core.verified_reference_equivalence`

## Review

Two independent review passes were used. The first found cast and IF/ELSE
nullability drift plus unclear reference/failure boundaries. The implementation
was corrected to preserve cast target nullability, require complete IF branch
TypeInfo equality, compare full output schemas and narrow the documentation.
The final reviewer reported no blocking issues. A shared required-i32 to
nullable-i64 vector was then added to close its remaining test suggestion.

## Verification

All completed successfully:

- `bash contrib/kloom/scripts/l2s1-diff.sh` — 20 standalone K results, strict
  K/Rust traces and generated Lean parity, plus three schema regressions.
- `bash scripts/full-verifier-test.sh` — coverage, production residue, Lean and
  axiom audit, production Rust tests, CLI and 25 sensor cases.
- `bash contrib/kloom/scripts/kloom-diff.sh` — legacy standalone K, reference
  harness, verified loops and K/reference differential.
- `bash conformance/formal/run-reference-tests.sh` — 85 reference unit tests,
  Rust/Lean parity and verified loops.
- `cargo fmt --all -- --check`, `git diff --check` and shell syntax checks.

No git commit or push was performed.
