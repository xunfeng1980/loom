#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../.."
export RUSTC_WRAPPER="${RUSTC_WRAPPER:-}"
rev=02447f8b5dff3cee53ecc82f2992355b0600fa05
repo=.tools/anyblox
out=.tools/wasm-src
mkdir -p "$out"
if ! git -C "$repo" cat-file -e "$rev^{commit}" 2>/dev/null; then
    git init -q "$repo"
    git -C "$repo" fetch --depth 1 https://github.com/AnyBlox/anyblox.git "$rev"
fi
git -C "$repo" archive "$rev" decompress/{decoder-lib,decoder-logger,rle,rle-linestatus-paged,taxpayer-fsst,Cargo.lock} | tar -xf - -C "$out"
# Keep the upstream release profile, omitting unrelated workspace members with git dependencies.
cd "$out/decompress"
cat > Cargo.toml <<'TOML'
[workspace]
members = ["decoder-lib", "decoder-logger", "rle", "rle-linestatus-paged", "taxpayer-fsst"]
resolver = "2"
[profile.release]
lto = "fat"
codegen-units = 1
debug = 0
strip = "debuginfo"
TOML
CARGO_TARGET_DIR="$PWD/target" cargo +"${WASM_TOOLCHAIN:-nightly}" build --release --target wasm32-unknown-unknown -p rle -p rle-linestatus-paged -p taxpayer-fsst
