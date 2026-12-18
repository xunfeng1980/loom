# Formal evidence coverage

[`coverage.json`](coverage.json) is the machine-readable baseline for Loom's
verification claims. It records the exact evidence layer for each component and
keeps model theorems, implementation checks, finite comparisons, external
oracles, and unverified components separate. `execution_paths` additionally
assigns every entry to exactly one of `production` or `reference`. A scoped L2S1
Lean model and its K/Rust differential corpus have the new production subject,
but their entries are separate from the still-unverified Rust end-to-end path.
The legacy L2Core Lean model, Rust verifier, K differential corpus and
pure-append refinement are reference-only evidence. Evidence paths identify the
artifacts supporting an entry; their presence does not raise its evidence level.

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
The matrix also makes DuckDB, the Arrow ABI, and format readers explicit
exclusions. Existing conformance and differential results remain useful
implementation evidence for those components. Indexed model theorems and Record
layout runtime checks retain their separate, explicitly limited entries.

## Validate locally

From the repository root, run:

```sh
python3 conformance/formal/check_coverage.py
python3 conformance/formal/check-production-residue.py
bash scripts/full-verifier-test.sh
bash contrib/kloom/scripts/l2s1-diff.sh
bash conformance/formal/run-reference-tests.sh
```

The coverage script uses only the Python standard library. It rejects unknown or
missing categories, malformed entries, duplicate identifiers, absent or escaping
evidence paths, incomplete production/reference assignments, missing end-to-end
exclusions, forbidden unqualified claims, and broken local Markdown links in the
public documents covered by this baseline. The five components above must each
retain an explicit `unverified` entry.

The full verifier also compiles the L2S1 general theorems with warnings as
errors, emits `#print axioms` for their public roots, and uses
`check_lean_axioms.py` to reject `sorryAx`, `Lean.ofReduceBool` and every
non-standard axiom. This audits Lean's logical dependencies; it does not audit
whether the model faithfully represents Rust.

The production residue script scans non-test Rust, C/C++, Protobuf and CMake
sources under `crates`, `contrib/sql-ext` and `contrib/duckdb-ext`. It rejects
`loom.physical.v1.Kernel`, `interpret_l2core`, `decode_l2core_program` and
`verify_l2_core`, including suffixed verifier APIs. It also traverses reachable
normal and build dependencies from Cargo metadata and rejects any package from
`contrib/l2core-reference`. Development dependencies, test directories and Rust
`#[cfg(test)]` modules are outside this production-source scan.

The only source exemption is the exact `LEGACY_KERNEL` declaration in
`crates/substrait-l2core/src/program.rs`. The scanner accepts it only when the
constant has exactly one declaration and one production use, and that use is the
match arm returning `Err(Error::validate("legacy_kernel", ...))`. Renaming or
reusing the constant, changing the rejection branch, or adding another legacy
URL invalidates the exemption. No execution API or other legacy symbol is
exempted.

The reference command uses only `contrib/l2core-reference/Cargo.toml`; the
reference crate is excluded from the default workspace. A missing production or
reference manifest is a TODO failure, never a skipped success. The K job invokes
the same manifest for its Rust differential side.

## Required legacy rejection tests

Keep these negative tests in production integration-test directories so their
legacy fixtures do not weaken the source scan:

- **Bare Kernel:** construct an L2S1-shaped `Plan` whose `ExtensionTable` Any
  URL is `type.googleapis.com/loom.physical.v1.Kernel`. Validation and every
  execution entry point must reject it as `legacy_kernel`, with no rows.
- **Bound Kernel:** add the legacy `loom.physical.v1.Bindings` enhancement and a
  valid input binding to the same plan. File binding, FFI/scan entry points and
  host-native routing must still reject it; binding must not select an old
  decoder or convert it into an Indexed plan.
- **DuckDB bind:** pass both bare and bound bytes through `loom_scan` and the
  bound-plan host adapter. Binding must fail closed with no partial output and
  no interpreter/JIT/native fallback.

A source/dependency scan complements these behavioral tests; neither replaces
the other.
