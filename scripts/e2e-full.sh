#!/usr/bin/env bash
# Keep the Rust JIT tests separate from the no-JIT DuckDB library.
set -euo pipefail
cd "$(dirname "$0")/.."

bash scripts/check-core-invariants.sh
cargo test --release --locked --workspace --no-default-features
cargo test --release --locked -p loom-ffi --features jit
