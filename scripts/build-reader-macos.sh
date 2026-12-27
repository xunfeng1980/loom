#!/usr/bin/env bash
# Build one relocatable reader. Homebrew and Cargo run only on the producer.
set -euo pipefail
cd "$(dirname "$0")/.."
if [[ $# -gt 1 || ( $# -eq 1 && "$1" != --adapters ) ]]; then
    echo "Usage: $0 [--adapters]" >&2
    exit 2
fi
[[ "$(uname -s)" == Darwin ]] || { echo 'Use this build on macOS.' >&2; exit 1; }
export LLVM_CONFIG="${LLVM_CONFIG:-$(brew --prefix llvm@22)/bin/llvm-config}"
export LOOM_STATIC_ZSTD_DIR="${LOOM_STATIC_ZSTD_DIR:-$(brew --prefix zstd)/lib}"
[[ -f "$LOOM_STATIC_ZSTD_DIR/libzstd.a" ]] || { echo 'Static zstd archive missing.' >&2; exit 1; }
"$LLVM_CONFIG" --version
target="${CARGO_TARGET_DIR:-target}"
cargo rustc --release --locked -p loom-runner --bin loom-runtime --features jit -- \
    -C strip=symbols -C link-arg=-Wl,-dead_strip_dylibs
binary="$target/release/loom-runtime"
# Verify install names as well as dependencies. No local package manager,
# build directory or adjacent compiler library is needed on the recipient.
check_dependencies() {
    local file=$1 deps
    deps="$(otool -L "$file" | tail -n +2)"
    printf '%s\n' "$deps"
    if printf '%s\n' "$deps" | grep -vE '^[[:space:]]+(/usr/lib/|/System/Library/|@rpath/(libloom_ffi.dylib|loom.duckdb_extension) )'; then
        echo "$file still depends on a non-system library." >&2
        exit 1
    fi
}
check_dependencies "$binary"
codesign --verify --strict "$binary"
out="$target/reader"
mkdir -p "$out"
install -m 755 "$binary" "$out/loom-runtime"
env -i PATH='' "$out/loom-runtime" read assets/neware/first.loom.tar >/dev/null
echo "Reader built at $out/loom-runtime"

[[ ${1:-} == --adapters ]] || exit 0
cargo rustc --release --locked -p loom-ffi --lib --features jit --crate-type cdylib -- \
    -C strip=symbols -C link-arg=-Wl,-dead_strip_dylibs
lib="$out/libloom_ffi.dylib"
install -m 755 "$target/release/libloom_ffi.dylib" "$lib"
install_name_tool -id @rpath/libloom_ffi.dylib "$lib"
codesign --force --sign - "$lib"
codesign --verify --strict "$lib"
check_dependencies "$lib"

build="$target/reader-duckdb"
cmake -S contrib/duckdb-ext -B "$build" -DLOOM_UDF_JIT=ON -DCMAKE_BUILD_TYPE=Release \
    -DLOOM_STATIC_ZSTD_DIR="$LOOM_STATIC_ZSTD_DIR" \
    -DCMAKE_OSX_DEPLOYMENT_TARGET="$(sw_vers -productVersion | cut -d. -f1,2)"
cmake --build "$build" --parallel "${CMAKE_BUILD_PARALLEL_LEVEL:-3}"
check_dependencies "$build/loom.duckdb_extension"
install -m 755 "$build/loom.duckdb_extension" "$out/loom.duckdb_extension"
echo "Native adapters built in $out"
