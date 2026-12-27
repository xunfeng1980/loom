#!/usr/bin/env bash
# Check production L2S1, IR, Record, CLI and sensor runtime behavior.
set -euo pipefail
cd "$(dirname "$0")/.."
export CARGO_TARGET_DIR="$PWD/target"

if [[ ! -f crates/loom-runtime/Cargo.toml ]]; then
    echo "TODO: crates/loom-runtime is required; the runtime validation gate was not run." >&2
    exit 1
fi

cargo test --locked --release --no-default-features -p loom-runtime
cargo test --locked --release --no-default-features -p loom-ir
cargo test --locked --release --no-default-features -p loom-decode -p loom-duckdb-plan
cargo test --locked --release --no-default-features -p loom-cli -p loom-sensor
cargo build --locked --release --no-default-features -p loom-cli -p loom-sensor
python3 scripts/sensor-report.py
cli=target/release/loom
"$cli" verify-plan assets/quickstart.substrait --stage validate
work=$(mktemp -d "${TMPDIR:-/tmp}/loom-runtime-validation.XXXXXXXX")
trap 'rm -rf "$work"' EXIT
if "$cli" run assets/quickstart.substrait >"$work/rows" 2>"$work/errors"; then
    echo "A no-JIT build unexpectedly executed an L2S1 plan" >&2
    exit 1
fi
test ! -s "$work/rows"
grep -F 'backend_unavailable' "$work/errors"

cargo test --locked --release -p loom-runtime --features jit,dataset
cargo test --locked --release -p loom-jit -p loom-sql -p loom-runner --features jit
cargo test --locked --release -p loom-cli --features jit --test run --test distribution --test schema_sql --test conformance --test neware
cargo build --locked --release -p loom-cli -p loom-runner --features jit
python3 examples/neware/update/make_demo.py "$cli" "$work/update" \
    --reader target/release/loom-runtime
printf '\x01\x00\x00\x00\x02\x00\x00\x00' | "$cli" run assets/int32-pair.substrait --input - >"$work/jit-rows"
grep -F '"rows":[[1],[2]]' "$work/jit-rows"
