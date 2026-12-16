#!/usr/bin/env bash
# Build and load the extension, exercise real SQL, then check the decoder workspace.
set -euo pipefail
cd "$(dirname "$0")/.."
bash scripts/duckdb-physical.sh
python3 scripts/duckdb-udf.py
python3 scripts/duckdb-serve.py
cargo test --release --locked --workspace --no-default-features \
    --exclude loom-vortex-ingress --exclude loom-lance-ingress
