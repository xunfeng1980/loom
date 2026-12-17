# Formal evidence coverage

[`coverage.json`](coverage.json) is the machine-readable baseline for Loom's
verification claims. It records the exact evidence layer for each component and
keeps model theorems, implementation checks, finite comparisons, external
oracles, and unverified components separate. Evidence paths identify the
artifacts supporting an entry; their presence does not raise its evidence level.

| Category | Meaning |
| --- | --- |
| `model-proved` | A Lean theorem about the stated model and assumptions. It does not by itself refine parsing, Rust, Arrow, FFI, or native execution. |
| `rust-checked` | An executable Rust validation or runtime check. Diagnostics and proof-obligation traces are implementation evidence, not independent proof certificates. |
| `differential` | A finite comparison between implementations or semantics. Coverage is limited to the exercised cases and vocabulary. |
| `externally-verified` | A finite observation checked against an external reference implementation. This does not imply general compatibility or formal correctness. |
| `unverified` | The named component lacks the stated model-level or end-to-end proof, regardless of supporting tests. |

The [execution and verification scope](../../docs/runtime.md#what-the-host-must-check)
and [formal semantics guide](../../contrib/kloom/docs/SEMANTICS.md#proof-boundary)
describe the model boundaries. **RecordInput, Streaming, SQL, and LLVM have no
end-to-end correctness proof.** The matrix also makes DuckDB, the Arrow ABI, and
format readers explicit exclusions. Existing conformance and differential
results remain useful implementation evidence for those components.

## Validate locally

From the repository root, run:

```sh
python3 conformance/formal/check_coverage.py
```

The script uses only the Python standard library. It rejects unknown or missing
categories, malformed entries, duplicate identifiers, absent or escaping
evidence paths, missing end-to-end exclusions, forbidden unqualified claims, and
broken local Markdown links in the public documents covered by this baseline.
The four components above must each retain an explicit `unverified` entry.
