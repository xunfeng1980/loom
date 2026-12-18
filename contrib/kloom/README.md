# kloom — K Framework and Lean semantics for L2S1 and Indexed

Independent executable semantics provide offline/CI **spec-oracles**, outside
the production dependency graph. `src/l2s1.k` models the normalized production
L2S1 VirtualTable/Filter/Project fragment over nullable integer and Boolean
expressions. `scripts/l2s1-diff.sh` compares finite value, status and step traces
with `substrait-l2core::Program`. The Lean models and their general theorems live
in `formal/SubstraitL2Core*.lean`. Neither artifact proves the Rust
implementation or Protobuf parser end to end.

## Position in Loom architecture

- The production interpreter is `substrait-l2core`; K and Lean are validation
  and differential tools, not runtime dependencies.
- `formal/Indexed.lean` models fixed-width windows, split spans and FSST ranges.
  Its output-bound theorems are separate from the L2S1 relation model.
- `tests/l2s1` compares finite production traces with independent K semantics.
  Lean mode checks corresponding modeled vectors. Missing tools, a stuck K
  configuration, or a missing production manifest fail the relevant strict job.

See [semantics and verification scope](docs/SEMANTICS.md) for exact vocabulary,
proof assumptions and excluded components.

## Reproduce the checks

```sh
bash scripts/full-verifier-test.sh
bash contrib/kloom/scripts/l2s1-diff.sh
```

The K job requires `kompile` and `krun` on PATH. Lean checks use the checked-in
toolchain and audit public theorem axiom dependencies. No alternate execution
path is enabled by these checks.
