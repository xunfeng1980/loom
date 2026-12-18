# Formal evidence coverage

[`coverage.json`](coverage.json) is the machine-readable baseline for Loom's
verification claims. It records the exact evidence layer for each production
component and keeps model theorems, implementation checks, finite comparisons,
external oracles, and unverified components separate. `execution_paths` assigns
every entry to `production`. Evidence paths identify supporting artifacts;
their presence does not raise an entry's evidence level.

| Category | Meaning |
| --- | --- |
| `model-proved` | A Lean theorem about the stated model and assumptions. It does not by itself refine parsing, Rust, Arrow, FFI, or native execution. |
| `rust-checked` | An executable Rust validation or runtime check. Diagnostics and proof-obligation traces are implementation evidence, not independent proof certificates. |
| `differential` | A finite comparison between implementations or semantics. Coverage is limited to the exercised cases and vocabulary. |
| `externally-verified` | A finite observation checked against an external reference implementation. This does not imply general compatibility or formal correctness. |
| `unverified` | The named component lacks the stated model-level or end-to-end proof, regardless of supporting tests. |

The [execution and verification scope](../../docs/runtime.md#what-the-host-must-check)
and [formal semantics guide](../../contrib/kloom/docs/SEMANTICS.md#l2s1-production-subject-model)
describe the model boundaries. **substrait-l2core, RecordInput, Streaming, SQL,
and LLVM have no end-to-end correctness proof.** The L2S1 model proves general
properties only for its normalized VirtualTable/Filter/Project integer/Boolean
fragment; it does not prove Protobuf parsing or refine the Rust implementation.
DuckDB, the Arrow ABI and format readers are also explicit exclusions.
Indexed model theorems and Record layout runtime checks have separate,
explicitly limited entries.

## Validate locally

From the repository root, run:

```sh
python3 conformance/formal/check_coverage.py
bash scripts/full-verifier-test.sh
bash contrib/kloom/scripts/l2s1-diff.sh
```

The coverage script uses only the Python standard library. It rejects unknown or
missing categories, malformed entries, duplicate identifiers, absent or escaping
evidence paths, incomplete production assignments, missing end-to-end
exclusions, forbidden unqualified claims, and broken local Markdown links. The
five components above must each retain an explicit `unverified` entry.

The full verifier compiles the L2S1 general theorems with warnings as errors,
emits `#print axioms` for their public roots, and uses `check_lean_axioms.py` to
reject `sorryAx`, `Lean.ofReduceBool` and every non-standard axiom. This audits
Lean's logical dependencies; it does not audit whether the model faithfully
represents Rust.

A missing production manifest, missing oracle, stuck K configuration, or failed
boundary test is a failure, never a skipped success.
