# L2S1 and Indexed scan verification

## Reproduce the gates

Run from the repository root with Rust and Lean from the checked-in toolchain
files and K Framework with the Haskell backend available on PATH.

```sh
bash scripts/full-verifier-test.sh
bash contrib/kloom/scripts/l2s1-diff.sh
bash scripts/duckdb-smoke-test.sh
```

The production gate checks L2S1, Indexed and Record separately. L2S1 also runs
an independent K differential job. A missing oracle, production manifest or
stuck K configuration fails its job. No alternate execution path is enabled.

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

## Indexed proof boundary

[Indexed.lean](../formal/Indexed.lean) covers fixed-width windows, split
embeddings, FSST table and row ranges, symbol slots, escapes, and the 64 MiB
column-window budget. The decoder takes an already bound compressed span and
the active symbols in table order. Theorems bound one row's output by eight
times its encoded size and a run's output by the remaining window budget.
Escape state is local to a row.

[Ten examples](../../../crates/loom-ffi/src/indexed_scan.rs) use Rust's actual
plan validator, local file binding and binary Arrow projection. The Lean gate
checks their acceptance and decoded bytes too. These finite examples do not
establish equivalence for every Rust program. Substrait Protobuf parsing and
lowering, dictionary extraction, producer-selected ranges, manifest visibility,
filesystem access, UTF-8 validation, FFI, Arrow buffers, JIT and DuckDB
execution are beyond the model.

For independent reader tests, see the [DuckDB file matrix](../../../docs/duckdb-file-versions.md)
and [snapshot and FSST suite](../../../docs/duckdb-ai.md).
