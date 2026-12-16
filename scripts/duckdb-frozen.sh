#!/usr/bin/env bash
# Always use the current producer. Isolate the old Rust build, C++ sources
# and extension so a cached library from the current checkout cannot leak in.
set -euo pipefail
cd "$(dirname "$0")/.."
# Pre-Substrait consumers cannot read this protocol. Freeze the first one
# that shipped physical.proto, even after later changes to the schema.
rev=${LOOM_FROZEN_REF:-}
if [[ -z "$rev" ]]; then
    if [[ $(git rev-parse --is-shallow-repository) == true ]]; then
        echo "Use a full clone or set LOOM_FROZEN_REF to a local Substrait consumer commit." >&2
        exit 1
    fi
    rev=$(git log --diff-filter=A --format=%H -- crates/loom-ir-core/physical.proto | tail -n 1)
fi
[[ -n "$rev" ]] || { echo "Substrait physical baseline not found." >&2; exit 1; }
rev=$(git rev-parse --verify --end-of-options "${rev}^{commit}")
old=$(mktemp -d "${TMPDIR:-/tmp}/loom-frozen.XXXXXXXX")
trap 'rm -rf "$old"' EXIT
git archive "$rev" | tar -x -C "$old"
(
    cd "$old"
    export CARGO_TARGET_DIR="$old/target"
    cargo build --release --locked --no-default-features -p loom-ffi
    cmake -S contrib/duckdb-ext -B contrib/duckdb-ext/build -DCMAKE_BUILD_TYPE=Release
    cmake --build contrib/duckdb-ext/build
)
echo "Frozen consumer $rev"
LOOM_FROZEN_ROOT="$old" "${PYTHON:-python}" scripts/duckdb-versions.py
