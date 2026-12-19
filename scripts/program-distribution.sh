#!/usr/bin/env bash
# Run on the development machine with the pinned Rust toolchain.
set -euo pipefail
cd "$(dirname "$0")/.."
export CARGO_TARGET_DIR="$PWD/target"
target=aarch64-unknown-linux-musl
out="$CARGO_TARGET_DIR/program-demo"
mkdir -p "$out"
stage=$(mktemp -d "$out/stage.XXXXXXXX")
trap 'rm -rf "$stage"' EXIT

# Separate Cargo invocations keep development features out of the inspect-only device build.
cargo build --locked --release -p loom-cli
"$CARGO_TARGET_DIR/release/loom" compile assets/program-distribution/analyze.sql -o "$stage/analyze.substrait"
cmp "$stage/analyze.substrait" contrib/sql-ext/tests/fixtures/analyze.substrait
"$CARGO_TARGET_DIR/release/loom" compile assets/program-distribution/sensor.ksy -o "$stage/temperature.substrait"
cmp "$stage/temperature.substrait" conformance/v1/plans/temperature.substrait
examples=assets/program-distribution
"$CARGO_TARGET_DIR/release/loom" compile "$examples/kaitai/analyze.sql" \
    --schema "$examples/sensor.ksy" -o "$stage/combined.substrait"
"$CARGO_TARGET_DIR/release/loom" compile "$examples/kaitai/analyze.sql" \
    --schema "$examples/kaitai/sensor.ksy" -o "$stage/packets.substrait"
cmp "$stage/packets.substrait" conformance/v1/plans/packets.substrait
"$CARGO_TARGET_DIR/release/loom" compile "$examples/kaitai/analyze.sql" \
    --schema "$examples/kaitai/fixed.ksy" -o "$stage/fixed.substrait"
cmp "$stage/fixed.substrait" conformance/v1/plans/fixed.substrait
"$CARGO_TARGET_DIR/release/loom" compile "$examples/kaitai/analyze.sql" \
    --schema "$examples/kaitai/variable.ksy" -o "$stage/variable.substrait"
cmp "$stage/variable.substrait" conformance/v1/plans/variable.substrait
cp "$examples"/{sensor,sensor2}.bin "$examples/kaitai"/{packets,fixed,variable}.bin "$stage/"

runtime=(--locked --target "$target" -p loom-sql --no-default-features --features portable)
cargo tree "${runtime[@]}" --edges normal --prefix none > "$stage/dependencies"
if grep -Ei '^(yaml-rust2|sqlparser|libloading|.*duckdb|pyo3|arrow|parquet|llvm-sys|loom-ffi|loom-cli)(-| )' "$stage/dependencies"; then
    echo "Unexpected device dependency" >&2
    exit 1
fi
export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld
cargo rustc "${runtime[@]}" --release --bin loom-runtime -- -C strip=symbols
cp "$CARGO_TARGET_DIR/$target/release/loom-runtime" "$stage/loom"
(
    cd "$stage"
    files=(loom analyze.substrait temperature.substrait combined.substrait packets.substrait fixed.substrait
           variable.substrait sensor.bin sensor2.bin packets.bin fixed.bin variable.bin)
    if command -v sha256sum >/dev/null; then
        sha256sum "${files[@]}" > SHA256SUMS
    else
        shasum -a 256 "${files[@]}" > SHA256SUMS
    fi
    export COPYFILE_DISABLE=1
    tar -czf package.tar.gz "${files[@]}" SHA256SUMS
)
mv "$stage/package.tar.gz" "$out/loom-aarch64-linux.tar.gz"
echo "$out/loom-aarch64-linux.tar.gz"
