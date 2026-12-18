#!/usr/bin/env bash
# Keep the Rust JIT tests separate from the interpreter-only DuckDB library.
set -euo pipefail
cd "$(dirname "$0")/.."

bash scripts/check-core-invariants.sh
cargo test --release --locked --workspace --no-default-features
cargo test --release --locked -p loom-ffi --features jit

if command -v kompile >/dev/null && command -v krun >/dev/null; then
    bash contrib/kloom/scripts/kloom-diff.sh
    bash contrib/kloom/scripts/l2s1-diff.sh
else
    echo "SKIP K differential tests (kompile and krun required)" >&2
fi
