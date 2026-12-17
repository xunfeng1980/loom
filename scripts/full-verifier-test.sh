#!/usr/bin/env bash
# Check the model, Rust verifier, interpreter and the actual CLI process status.
set -euo pipefail
cd "$(dirname "$0")/.."
export CARGO_TARGET_DIR="$PWD/target"
work=$(mktemp -d "${TMPDIR:-/tmp}/loom-verifier.XXXXXXXX")
trap 'rm -rf "$work"' EXIT

python3 scripts/l2core-sync-checklist.py
lean -DwarningAsError=true -R contrib/kloom/formal -o "$work/LoomCore.olean" contrib/kloom/formal/LoomCore.lean
lean -DwarningAsError=true contrib/kloom/formal/Indexed.lean
LEAN_PATH="$work${LEAN_PATH:+:$LEAN_PATH}" lean -DwarningAsError=true contrib/kloom/formal/KRefinement.lean
LOOM_PARITY=lean cargo test --locked --release --no-default-features -p loom-ffi --test semantic_parity
LOOM_PARITY=lean cargo test --locked --release --no-default-features -p loom-ffi --lib indexed_scan::tests
cargo test --locked --release --no-default-features -p loom-ir-core
cargo test --locked --release --no-default-features -p loom-ffi --test verified_loops
cargo test --locked --release --no-default-features -p loom-cli -p loom-sensor
cargo build --locked --release --no-default-features -p loom-cli
python3 scripts/sensor-report.py
cli=target/release/loom
"$cli" verify-l2core --sample
"$cli" convert assets/quickstart.ron "$work/good.substrait"
"$cli" verify-l2core "$work/good.substrait"
cmp "$work/good.substrait" assets/quickstart.substrait
"$cli" convert assets/sensor-report/detect.ron "$work/detect.substrait"
cmp "$work/detect.substrait" assets/sensor-report/detect.substrait

expect_rejection() {
    local reason=$1
    "$cli" convert "$work/bad.ron" "$work/bad.substrait"
    if "$cli" verify-l2core "$work/bad.substrait" > "$work/verify.log" 2>&1; then
        cat "$work/verify.log" >&2
        echo "Verification of invalid IR returned success" >&2
        exit 1
    fi
    grep -Fq "[$reason]" "$work/verify.log" || { cat "$work/verify.log" >&2; exit 1; }
    echo "PASS rejected $reason"
}

sed 's/id: "out_name"/id: "undeclared"/' assets/quickstart.ron > "$work/bad.ron"
expect_rejection MissingOutputBuilder
sed '/id: "out_name"/,/max_events:/s/max_events: 5/max_events: 1/' assets/quickstart.ron > "$work/bad.ron"
expect_rejection ResourceBudgetExceeded
