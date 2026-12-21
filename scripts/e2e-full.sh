#!/usr/bin/env bash
# Exercise the no-JIT libraries and the LLVM-backed hosts in separate builds.
set -euo pipefail
cd "$(dirname "$0")/.."

python3 scripts/check-architecture.py
bash scripts/check-core-invariants.sh
bash contrib/duckdb-ext/tests/check-abi.sh
cargo test --release --locked --workspace --no-default-features
cargo test --release --locked -p loom-ffi -p loom-duckdb -p loom-runtime -p loom-runner --features jit
