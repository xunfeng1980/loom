# kloom — K Framework semantics for L2S1 and legacy L2Core

Independent executable semantics serve as offline/CI **spec-oracles**, outside
the production dependency graph. `src/l2s1.k` models the normalized production
L2S1 VirtualTable/Filter/Project fragment over nullable integer and Boolean
expressions. `scripts/l2s1-diff.sh` compares finite value, status and step traces
with `substrait-l2core::Program`; the Lean model and its general theorems live in
`formal/SubstraitL2Core*.lean`. Neither artifact proves the Rust implementation
or Protobuf parser end to end.

## Legacy L2Core reference

The older `src/kloom.k` models Loom's retired L2Core language only.

## Position in Loom Architecture

K executes a bounded subset of the legacy L2Core reference offline. CI checks
the standalone K examples, then runs the same read and loop corpus through the
explicit `contrib/l2core-reference/Cargo.toml` manifest. The new
`substrait-l2core` production interpreter has no K or legacy L2Core dependency.
See [semantics and verification scope](docs/SEMANTICS.md) for the precise
comparison and remaining limits.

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

| Outcome | Meaning | Reference route impact |
|---------|---------|------------------------|
| `ProducedTrace` | krun ran and emitted a reference trace | Compared against reference native trace |
| `SkippedRefereeAbsent` | krun/kompile missing or timed out | Recorded skip; reference route proceeds |
| `UnsupportedProgram` | The program contains an unmodelled construct that the harness cannot faithfully serialize. `If` and `Bitcast` currently trigger this outcome; `Min`/`Max` and `Bytes` are modelled. | Recorded skip; reference route proceeds |
| Hard error (garbled / non-zero exit) | K present but output unusable | Fail-closed |

- `SkippedRefereeAbsent` and `UnsupportedProgram` do **not** disable the
  reference native route; only a genuine trace divergence does.
- The `LOOM_ALLOW_K_ORACLE_SKIP=1` environment variable enables skip tolerance
  for local development without K installed. CI gates run strict (no skip).

## Per-Shape Reference-Native-Route Disable

On a reference-native↔K trace divergence, the shape's `schema_fingerprint` is
recorded in an in-process registry. Subsequent reference route requests for that
shape short-circuit before JIT execution and before any krun invocation, falling
back to the reference interpreter (or fail-closed per policy). Disabled shapes
are never admitted to the reference runtime cache or replay evidence.

## Reproduce the checks

Follow [the verification guide](docs/SEMANTICS.md) to run the K corpus and
compare the Rust interpreter against K and Lean. The [Lean models](formal)
and [K definition](src/kloom.k) run offline. The [expected traces](tests/semantics/expected.txt)
describe the standalone K cases.

The optional [LLVM backend comparison](scripts/kloom-llvm-feasibility.sh)
writes a local report to `.tmp/LLVM-BACKEND-FEASIBILITY.md`. It compares
two backends for the K specification, separately from Loom's LLVM JIT.
