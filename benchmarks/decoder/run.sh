#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../.."
# The host and guest use different toolchains. Keep compiler wrappers opt-in.
export RUSTC_WRAPPER="${RUSTC_WRAPPER:-}"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"
export MLIR_SYS_220_PREFIX="${MLIR_SYS_220_PREFIX:-/opt/homebrew/opt/llvm}"
export TABLEGEN_220_PREFIX="${TABLEGEN_220_PREFIX:-$MLIR_SYS_220_PREFIX}"
export LIBCLANG_PATH="${LIBCLANG_PATH:-$MLIR_SYS_220_PREFIX/lib}"
export PATH="$MLIR_SYS_220_PREFIX/bin:$PATH"
bash benchmarks/decoder/build-wasm.sh >&2
exec cargo run --manifest-path benchmarks/decoder/Cargo.toml --release --locked -- \
  .tools/wasm-src/decompress/target/wasm32-unknown-unknown/release "${1:-200000}" "${2:-9}"
