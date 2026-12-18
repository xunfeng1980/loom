# L2S1 K / Lean / differential oracle

## Goal

Replicate the retired L2Core assurance architecture for the new
`substrait-l2core` production subject: an independent K executable semantics,
a Lean model with general proofs, and shared finite Rust differential vectors.
Do not claim that finite differential tests or Lean model theorems prove the
Rust/Protobuf/JIT implementation end to end.

## Common first semantic slice

Normalized L2S1 programs with VirtualTable, Filter and explicit-emit Project;
required/nullable int32, int64 and bool; typed NULL, literals, root fields,
int32-to-int64 cast, single-branch IF/ELSE, checked add/subtract/multiply,
equality/order comparisons, NOT/AND/OR and NULL predicates. Model Portable's
short-circuit and three-valued logic, strict TRUE filtering, row order,
checked integer overflow, whole-expression-tree step charging and final output
cell budgets. Static validation rejects ill-typed fields, schemas and required
NULL outputs before execution.

NamedTable, RecordInput, DecodeInput, floats, text, Protobuf parsing, host
authorization, Arrow/FFI, LLVM/JIT and DuckDB are outside this first shared
slice and must remain explicit exclusions.

## Workstreams

- Lean: `contrib/kloom/formal/SubstraitL2Core*.lean`; executable checked model,
  an unbudgeted relation reference sharing modeled scalar primitives, general
  schema/safety/budget/success-refinement theorems with no sorry/admit/
  native_decide in general proofs or new axioms.
- K + Rust: `contrib/kloom/src/l2s1.k`, `contrib/kloom/tests/l2s1/*`, and
  `crates/substrait-l2core/tests/formal_parity.rs`; K/Rust shared corpus and
  trace comparison, with Lean vector generation added after the Lean API lands.
- Root: GSD artifacts, scripts, CI gates, coverage and precise documentation.

## Acceptance

- Lean warning-as-error compilation and axiom audit pass.
- K standalone corpus and K/Rust differential pass without skip in CI.
- Rust production-only, Lean parity and existing L2S1 tests pass.
- `scripts/full-verifier-test.sh`, `contrib/kloom/scripts/kloom-diff.sh`, the
  new L2S1 differential script and coverage checks pass.
- Coverage keeps `substrait-l2core-production` unverified while adding a
  separately scoped production model-proved entry.
