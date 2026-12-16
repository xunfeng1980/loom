#!/usr/bin/env bash
# Install the Rust JIT toolchain on macOS.
set -euo pipefail

major=${LOOM_EXPECTED_MLIR_MAJOR:-22}
formula="llvm@$major"
if ! command -v brew >/dev/null; then
    echo "This installer requires Homebrew." >&2
    exit 1
fi
prefix=$(brew --prefix "$formula")
if [[ ! -x "$prefix/bin/llvm-config" ]]; then
    brew install "$formula"
fi
for tool in llvm-config mlir-opt mlir-translate lli; do
    if [[ ! -x "$prefix/bin/$tool" ]]; then
        echo "Missing $prefix/bin/$tool" >&2
        exit 1
    fi
done

version=$("$prefix/bin/llvm-config" --version)
if [[ ${version%%.*} != "$major" ]]; then
    echo "Expected LLVM $major, found $version" >&2
    exit 1
fi
echo "LLVM/MLIR $version available at $prefix"
