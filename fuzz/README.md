# JIT differential fuzz

This independent workspace checks buffered JIT cold/warm equivalence and compares
buffered JIT with streaming JIT on the same validated program. It is excluded
from the production workspace and keeps `arbitrary`/`libfuzzer-sys` out of
production dependencies.

## Deterministic checks

```sh
cargo test --manifest-path fuzz/Cargo.toml --locked
cargo check --manifest-path fuzz/Cargo.toml --locked --bins
```

The checked-in JSON corpus covers typed expressions, fixed and variable
records, late stream failures, budget boundaries and input fragmentation. All
plans pass through `substrait_l2core::Program::load`; buffer cases reuse a
`BoundProgram`, and stream cases use `BoundProgram::stream` with
`window_rows=None`.

## Replay

```sh
cargo run --manifest-path fuzz/Cargo.toml --locked --bin replay -- \
  jit_buffer fuzz/corpus/jit_buffer/values_expr.json
cargo run --manifest-path fuzz/Cargo.toml --locked --bin replay -- \
  jit_stream fuzz/corpus/jit_stream/stream_late_error.json
```

The replay command accepts either a readable JSON case or an original arbitrary
byte artifact. A differential failure preserves the structured case dump.

## Coverage-guided run

Install nightly with `rust-src`, `cargo-fuzz`, and LLVM development headers.
Then run from the repository root:

```sh
mkdir -p fuzz/artifacts/jit_buffer fuzz/artifacts/jit_stream
cd fuzz
cargo +nightly fuzz run jit_buffer corpus/jit_buffer -- \
  -max_total_time=60 -timeout=20 -rss_limit_mb=2048 -max_len=16384 \
  -artifact_prefix=artifacts/jit_buffer/
cargo +nightly fuzz run jit_stream corpus/jit_stream -- \
  -max_total_time=60 -timeout=20 -rss_limit_mb=2048 -max_len=16384 \
  -artifact_prefix=artifacts/jit_stream/
```

The oracle compares successful cells exactly, including floating-point bit
patterns. Errors are compared by normalized class and available row/field
location, not unstable display strings. A one-sided materialization-budget
failure is replayed with ample `max_bytes` before it is classified. Streaming
failures must not publish partial results and must poison the session.

Guard pages, long nightly runs, and broader cache/interleaving generation are
follow-up work, not claims of this initial harness.
