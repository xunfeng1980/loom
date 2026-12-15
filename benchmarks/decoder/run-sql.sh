#!/usr/bin/env bash
# Execute the flight benchmark in an isolated scratch directory.
set -euo pipefail
cd "$(dirname "$0")/../.."
export RUSTC_WRAPPER="${RUSTC_WRAPPER:-}"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"
export MLIR_SYS_220_PREFIX="${MLIR_SYS_220_PREFIX:-/opt/homebrew/opt/llvm}"
export TABLEGEN_220_PREFIX="${TABLEGEN_220_PREFIX:-$MLIR_SYS_220_PREFIX}"
export LIBCLANG_PATH="${LIBCLANG_PATH:-$MLIR_SYS_220_PREFIX/lib}"
export PATH="$MLIR_SYS_220_PREFIX/bin:$PATH"
cache="$PWD/.tools/flights"
mkdir -p "$cache"
work=$(mktemp -d "${TMPDIR:-/tmp}/loom-flights.XXXXXXXX")
trap 'rm -rf "$work"' EXIT

download() {
    local name=$1 url=$2 sha=$3
    if [[ ! -f "$cache/$name" ]]; then
        curl --retry 2 -fsSL "$url" -o "$work/$name"
        echo "$sha  $work/$name" | shasum -a 256 -c - >&2
        mv "$work/$name" "$cache/$name"
    fi
    echo "$sha  $cache/$name" | shasum -a 256 -c - >&2
}

download flights.csv https://vincentarelbundock.github.io/Rdatasets/csv/nycflights13/flights.csv \
    b791a2590c9167aa0bd3cb45af3f64101180878cf088c183eae4011e3a654f42
if [[ -z "${DUCKDB_LIB_DIR:-}" ]]; then
    if [[ $(uname -s) != Darwin ]]; then
        echo 'Set DUCKDB_LIB_DIR to a directory containing the DuckDB 1.5.3 shared library.' >&2
        exit 1
    fi
    download duck.zip https://github.com/duckdb/duckdb/releases/download/v1.5.3/libduckdb-osx-universal.zip \
        386f8e8b3b4bc8d128762327121e22065ce45f2ee55ef1b1f412ce11e0e6c51f
    unzip -oq "$cache/duck.zip" libduckdb.dylib -d "$work"
    export DUCKDB_LIB_DIR="$work"
fi
bash benchmarks/decoder/build-wasm.sh >&2
cargo build --release --locked --manifest-path benchmarks/decoder/Cargo.toml --features sql --bin flight-sql >&2
DYLD_LIBRARY_PATH="$DUCKDB_LIB_DIR:${DYLD_LIBRARY_PATH:-}" LD_LIBRARY_PATH="$DUCKDB_LIB_DIR:${LD_LIBRARY_PATH:-}" \
    "$CARGO_TARGET_DIR/release/flight-sql" \
    "$PWD/.tools/wasm-src/decompress/target/wasm32-unknown-unknown/release" "$cache/flights.csv" "$work/run"
