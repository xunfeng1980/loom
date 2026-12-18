#!/usr/bin/env bash
# Strict L2S1 K, production Rust and Lean differential gate.
set -euo pipefail

ROOT="$(git rev-parse --show-toplevel)"
cd "${ROOT}"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-${ROOT}/target}"

if [[ -f /nix/var/nix/profiles/default/etc/profile.d/nix-daemon.sh ]]; then
    # shellcheck disable=SC1091
    . /nix/var/nix/profiles/default/etc/profile.d/nix-daemon.sh
fi

work="$(mktemp -d "${TMPDIR:-/tmp}/loom-l2s1.XXXXXXXX")"
trap 'rm -rf "${work}"' EXIT

bash contrib/kloom/tests/l2s1/run.sh
cargo test --locked --release --no-default-features -p substrait-l2core --test formal_schema
cargo test --locked --release --no-default-features -p substrait-l2core --test formal_parity
LOOM_PARITY=k cargo test --locked --release --no-default-features -p substrait-l2core --test formal_parity

lean -DwarningAsError=true -R contrib/kloom/formal \
    -o "${work}/SubstraitL2Core.olean" contrib/kloom/formal/SubstraitL2Core.lean
LEAN_PATH="${work}${LEAN_PATH:+:${LEAN_PATH}}" lean -DwarningAsError=true \
    -R contrib/kloom/formal -o "${work}/SubstraitL2CoreRefinement.olean" \
    contrib/kloom/formal/SubstraitL2CoreRefinement.lean
LEAN_PATH="${work}${LEAN_PATH:+:${LEAN_PATH}}" LOOM_PARITY=lean \
    cargo test --locked --release --no-default-features -p substrait-l2core \
    --test formal_parity
