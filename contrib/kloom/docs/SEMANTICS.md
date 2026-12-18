# L2S1, legacy L2Core and indexed scan verification

## Reproduce the gates

Run from the repository root with Rust and Lean from the checked-in toolchain
files and K Framework with the Haskell backend available on PATH.

```sh
bash scripts/full-verifier-test.sh
bash contrib/kloom/scripts/l2s1-diff.sh
bash conformance/formal/run-reference-tests.sh
bash contrib/kloom/scripts/kloom-diff.sh
bash scripts/duckdb-smoke-test.sh
```

The production gate checks L2S1, Indexed and Record separately from the legacy
reference. The reference and K commands select
`contrib/l2core-reference/Cargo.toml` explicitly and set `LOOM_PARITY` to `lean`
and `k` respectively for the same copied Rust test. Each case encodes a legacy
Kernel as a Substrait Plan, decodes it through the reference reader and compares
the resulting L2Core program and verification report with the original. Both
jobs read the required Int32 column from the Plan’s base schema and run the
reference Rust verifier and interpreter. Each test specifies rejection or the
expected offsets for 4-byte reads. Rust decodes distinct bytes into an Int32
array. Lean checks the offsets, event count and acceptance. Accepted examples
apply the Lean schema theorem to the decoded field. K checks the interleaved
reads, widths and terminal status, comparing builder events with that field.
Rejected runs must fail closed. Partial traces on failure are diagnostic only.
A missing oracle, reference manifest or stuck K configuration fails its job.

The 14 standalone K tests also compare the status and number of appends with
[expected.txt](../tests/semantics/expected.txt). The separate stride test
compares K with the reference interpreter. These jobs run without LLVM or a JIT
and do not make the legacy implementation a production dependency.

## Address and budget rules

- The host uses the capability's base to select an input slice. Every
  `readInput` offset is relative to that slice. For a slice at file byte 32
  with length 8 and width 4, offsets 0 and 4 work. Offsets 5 and 32 fail.
- The shared subset uses checked unsigned 64-bit address arithmetic.
  `forRange` iterates over a half-open interval. A cursor starts at zero and
  advances by its positive constant stride while below the limit.
- The Rust verifier computes conservative intervals over induction variables,
  tracking nonzero starts, the last reachable cursor value and let bindings.
  It can reject safe expressions when interval arithmetic loses correlations.
  The interpreter checks the supplied buffer and declared length independently
  of the static result. Generated UTF-8 uses a distinct data-dependent pattern
  with two loaded i32 offsets. The interpreter checks both endpoints on the
  actual input. This bitcast pattern lies outside the shared AST subset.
- K checks loop limits separately from appends. In the shared cases a single
  builder uses the same limit as the global event budget and maxRows. Lean
  also accounts for steps and per-builder limits. A loop body that appends
  four times uses four events. A zero-trip loop emits no events.

## L2S1 production-subject model

`formal/SubstraitL2Core.lean` models normalized VirtualTable, Filter and
explicit-emit Project programs over required/nullable int32, int64 and Boolean
values. It includes typed NULL, field and literal expressions, integer casts,
IF/ELSE, checked arithmetic, comparisons, short-circuit three-valued Boolean
operations and NULL predicates. Static checks reject ill-typed schemas and
expressions. The bounded executor charges the whole expression tree before
evaluation, preserves row order, retains only strict TRUE filter results and
enforces step and final output-cell budgets.

`formal/SubstraitL2CoreRefinement.lean` uses a separate unbudgeted relation
executor that shares the modeled scalar primitives. It proves the one-way
implication from successful bounded execution to the same reference rows, and
states general schema, nullability and resource properties for arbitrary
programs in this fragment. `src/l2s1.k` is an independent executable K
semantics. `tests/formal_parity.rs` drives real `substrait_l2core::Program`
plans and compares finite K/Rust value, status and step traces; its Lean mode
checks corresponding vectors against the model.

These are model theorems and finite differential observations, not a Rust
refinement proof. `Verified` is the model's normalized type-correctness
predicate, not a claim to reproduce every `Program::load` profile limit. The
general reference theorem does not cover failure status, error priority or
partial internal state. NamedTable, RecordInput, DecodeInput, floats, text,
Protobuf parsing, host authorization, Arrow/FFI, LLVM/JIT and DuckDB are outside
this first shared slice. General theorems do not use `native_decide`; the
verifier gate audits their axiom dependencies.

## Legacy proof boundary

These L2Core and pure-append results apply to the checked-in reference models,
not to the new `substrait-l2core` production relation/evaluator path.

[LoomCore.lean](../formal/LoomCore.lean) has a structural pass and a bounded
preflight execution. Dynamic reads have to resolve before a read event
can be constructed. The `accepted_program_safe` theorem applies to programs
passing both passes in Lean. It proves slice containment, event typing and
resource bounds for the resulting trace. Given a decoded base schema equal
to the ordered builder declarations, `accepted_kernel_output_safe` proves
each modeled event also matches that schema’s type and nullability.
`loop_effects` gives the exact visit and event totals when each iteration
has fixed cost. The model tracks types, address values and effects. It does
not materialize arbitrary Arrow payloads.

[KRefinement.lean](../formal/KRefinement.lean) proves a narrow refinement for
successful `Verified` pure-append programs only. Each accepted Lean pure-append
execution is proved equal to the trace of an independent K-style chronological
append executor, so the safety proved for the Lean execution transfers to that
reference trace. The reference models the chronological append rules in
[kloom.k](../src/kloom.k); their correspondence is manually represented and
audited, not mechanically extracted. The theorem does not establish general
K ≡ Lean equivalence. Rejected programs, reads, loops, full failure parity,
Rust/JIT, parsers, Arrow and FFI are outside its scope. Existing K/Lean/Rust
differential tests remain separate evidence.

[Indexed.lean](../formal/Indexed.lean) covers fixed-width windows, split
embeddings, FSST table and row ranges, symbol slots, escapes, and the
64 MiB column-window budget. The decoder takes an already bound compressed
span and the active symbols in table order. Theorems bound the output of
one row by eight times the encoded size and the output of a run by the
remaining window budget. Escape state is local to a row.
[Ten examples](../../../crates/loom-ffi/src/indexed_scan.rs) use Rust's
actual plan validator, local file binding and binary Arrow projection.
The Lean gate checks their acceptance and decoded bytes too.

No claim of equivalence for every Rust program follows from these examples.
Substrait Protobuf parsing and lowering, dictionary extraction, the
producer's choice of ranges, manifest visibility, filesystem access,
UTF-8 validation, FFI, Arrow buffers, JIT
and DuckDB execution are beyond the model. For independent reader tests,
see the [DuckDB file matrix](../../../docs/duckdb-file-versions.md) and
[snapshot and FSST suite](../../../docs/duckdb-ai.md).
