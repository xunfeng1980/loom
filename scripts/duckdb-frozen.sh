#!/usr/bin/env bash
# Always use the current producer. Isolate the old Rust build, C++ sources
# and extension so a cached library from the current checkout cannot leak in.
set -euo pipefail
cd "$(dirname "$0")/.."
rev=576cf81d46fc722ebc65a48553c07139fc33cfd4
old=$(mktemp -d "${TMPDIR:-/tmp}/loom-frozen.XXXXXXXX")
trap 'rm -rf "$old"' EXIT
git archive "$rev" | tar -x -C "$old"
(
    cd "$old"
    export CARGO_TARGET_DIR="$old/target"
    cargo build --release --locked --no-default-features -p loom-ffi -p loom-cli
    cmake -S contrib/duckdb-ext -B contrib/duckdb-ext/build -DCMAKE_BUILD_TYPE=Release
    cmake --build contrib/duckdb-ext/build
)
echo "Frozen consumer $rev"
LOOM_FROZEN_ROOT="$old" "${PYTHON:-python}" scripts/duckdb-versions.py
