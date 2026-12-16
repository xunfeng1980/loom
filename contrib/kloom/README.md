# kloom — K Framework Semantics for L2Core

Independent executable semantics for Loom's L2Core language, serving as a
**spec-oracle** in the differential validation architecture.

## Position in Loom Architecture

K executes a bounded subset of L2Core offline. CI checks the standalone K
examples, then runs the same read and loop corpus as the Lean verifier job.
The production interpreter runs without K. See [semantics and verification
scope](docs/SEMANTICS.md) for the precise comparison and remaining limits.

## Supported vocabulary

- **Types**: `int32`, `int64`, `float32`, `float64`, `bool`, `bytes`
- **Capabilities**: `input` columns, `output` builders (with nullable flag)
- **Statements**:
  - `appendValue(builder, scalarExpr)`
  - `appendNull(builder)`
  - `readInput(capability, offset, width, bind)`
  - `letScalar(name, expr)`
  - `forRange(index, start, end, body)`
  - `cursorLoop(cursor, limit, progress, body)`
  - `failClosed(code)`
- **Expressions**: constants (including `bytesConst`), variables, `add`, `sub`, `mul`, `min`, `max`, `eq`, `lt`, `le`
- **Program**: `program <caps> body <stmts> maxRows <n>`
- **Output**: builder-event trace (`append-value:builder:type`, `append-null:builder:type`,
  `terminal:finished`)

## K-Oracle Outcome Taxonomy (Phase 48)

The Rust harness that invokes krun returns one of four typed outcomes:

| Outcome | Meaning | Route impact |
|---------|---------|--------------|
| `ProducedTrace` | krun ran and emitted a reference trace | Compared against native trace |
| `SkippedRefereeAbsent` | krun/kompile missing or timed out | Recorded skip; route proceeds |
| `UnsupportedProgram` | Reserved for unmodelled constructs the harness cannot serialize. With `Min`/`Max` and `Bytes` now modelled, no construct currently triggers it — kept as a forward guard. | Recorded skip; route proceeds |
| Hard error (garbled / non-zero exit) | K present but output unusable | Fail-closed |

- `SkippedRefereeAbsent` and `UnsupportedProgram` do **not** disable the native
  route; only a genuine trace divergence does.
- The `LOOM_ALLOW_K_ORACLE_SKIP=1` environment variable enables skip tolerance
  for local development without K installed. CI gates run strict (no skip).

## Per-Shape Native-Route Disable

On a native↔K trace divergence, the shape's `schema_fingerprint` is recorded in
an in-process registry. Subsequent route requests for that shape short-circuit
before JIT execution and before any krun invocation, falling back to the
interpreter (or fail-closed per policy). Disabled shapes are never admitted to
the runtime cache or replay evidence.

## Trust Model

kloom is **outside the production TCB**. It runs in CI / offline only.
Its value is **statistical independence** — bugs in kloom and bugs in the Rust
implementation have low correlation, making simultaneous failure unlikely.

## Directory Layout

```
kloom/
├── src/
│   └── kloom.k                     # Main K definition (syntax + semantics) v4
├── tests/
│   ├── syntax/                     # Parse-only tests
│   └── semantics/                  # krun execution tests with expected traces
├── scripts/
│   ├── kloom-diff.sh               # Differential gate: K vs native (strict)
│   └── kloom-llvm-feasibility.sh   # LLVM-backend kompile + trace parity (skip-aware)
├── docs/
│   ├── SEMANTICS.md                # Semantic design notes and Lean alignment
│   └── LLVM-BACKEND-FEASIBILITY.md # Findings doc for LLVM backend evidence
└── README.md                       # This file
```
