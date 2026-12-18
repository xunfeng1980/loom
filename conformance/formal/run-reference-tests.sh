#!/usr/bin/env bash
# Run the legacy L2Core implementation only as an independent reference oracle.
set -euo pipefail

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/../.." && pwd)
MANIFEST="$ROOT/contrib/l2core-reference/Cargo.toml"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target/l2core-reference}"

if [[ ! -f "$MANIFEST" ]]; then
    echo "TODO: contrib/l2core-reference/Cargo.toml is required; reference tests were not run." >&2
    exit 1
fi

cargo test --manifest-path "$MANIFEST" --locked --release --no-default-features
LOOM_PARITY=lean cargo test --manifest-path "$MANIFEST" --locked --release \
    --no-default-features --test semantic_parity
