#!/usr/bin/env bash
# Check the production L2S1 path and the scoped Lean, Indexed and Record gates.
set -euo pipefail
cd "$(dirname "$0")/.."
export CARGO_TARGET_DIR="$PWD/target"
work=$(mktemp -d "${TMPDIR:-/tmp}/loom-verifier.XXXXXXXX")
trap 'rm -rf "$work"' EXIT

if [[ ! -f crates/substrait-l2core/Cargo.toml ]]; then
    echo "TODO: crates/substrait-l2core is required; the production verifier gate was not run." >&2
    exit 1
fi

python3 conformance/formal/check_coverage.py
python3 conformance/formal/check-production-residue.py
lean -DwarningAsError=true -R contrib/kloom/formal -o "$work/LoomCore.olean" contrib/kloom/formal/LoomCore.lean
lean -DwarningAsError=true contrib/kloom/formal/Indexed.lean
LEAN_PATH="$work${LEAN_PATH:+:$LEAN_PATH}" lean -DwarningAsError=true contrib/kloom/formal/KRefinement.lean
lean -DwarningAsError=true -R contrib/kloom/formal -o "$work/SubstraitL2Core.olean" contrib/kloom/formal/SubstraitL2Core.lean
LEAN_PATH="$work${LEAN_PATH:+:$LEAN_PATH}" lean -DwarningAsError=true -R contrib/kloom/formal -o "$work/SubstraitL2CoreRefinement.olean" contrib/kloom/formal/SubstraitL2CoreRefinement.lean
LEAN_PATH="$work${LEAN_PATH:+:$LEAN_PATH}" lean -DwarningAsError=true contrib/kloom/formal/SubstraitL2CoreAxioms.lean > "$work/SubstraitL2Core.axioms" 2>&1
python3 conformance/formal/check_lean_axioms.py "$work/SubstraitL2Core.axioms"
cargo test --locked --release --no-default-features -p substrait-l2core
cargo test --locked --release --no-default-features -p loom-ir-core
cargo test --locked --release --no-default-features -p loom-substrait-scan
cargo test --locked --release --no-default-features -p loom-cli -p loom-sensor
cargo build --locked --release --no-default-features -p loom-cli
python3 scripts/sensor-report.py
cli=target/release/loom
"$cli" verify-plan assets/quickstart.substrait --stage validate
"$cli" run assets/quickstart.substrait
