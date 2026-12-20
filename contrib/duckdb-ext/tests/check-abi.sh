#!/usr/bin/env bash
# The extension links one static library containing the adapter and the shared ABI.
set -euo pipefail
cd "$(dirname "$0")/../../.."
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"
work=$(mktemp -d "${TMPDIR:-/tmp}/loom-duckdb-abi.XXXXXXXX")
trap 'rm -rf "$work"' EXIT

cargo tree --locked --no-default-features --edges normal --prefix none -p loom-duckdb > "$work/dependencies"
if grep -E '^(vortex|lance|melior|llvm-sys|sqlparser)(-| )' "$work/dependencies"; then
    echo "Unexpected dependency in the DuckDB extension" >&2
    exit 1
fi
header=contrib/duckdb-ext/rust/include/loom_duckdb.h
cp "$header" "$work/loom_duckdb.h.before"
cargo build --release --locked --no-default-features -p loom-duckdb
cmp -s "$work/loom_duckdb.h.before" "$header" || {
    echo "cbindgen changed $header during the build" >&2
    exit 1
}
nm -g "$CARGO_TARGET_DIR/release/libloom_duckdb.a" > "$work/symbols" 2>"$work/nm.log" || { cat "$work/nm.log" >&2; exit 1; }
if grep -Eq '[[:space:]][TDB][[:space:]]_?((je_|mi_|tc_)?(malloc|free|calloc|realloc)|jemalloc)$' "$work/symbols"; then
    echo "Unexpected allocator exported by loom-duckdb" >&2
    exit 1
fi
for name in loom_duckdb_audit loom_duckdb_decode_plan; do
    grep -Eq "^int32_t ${name}[(]" "$header"
done
for name in loom_duckdb_audit loom_duckdb_decode_plan loom_plan_compile loom_substrait_open \
            loom_http_start loom_decode_verify loom_index_open loom_index_read loom_index_close \
            loom_free_cstr loom_free_bytes; do
    grep -Eq "[[:space:]]T[[:space:]]_?$name$" "$work/symbols"
done
for name in loom_verify loom_verify_json loom_route loom_decode loom_decode_carray \
            loom_scan_open loom_scan_read loom_scan_close loom_udf_compile; do
    if grep -Eq "[[:space:]]T[[:space:]]_?$name$" "$work/symbols"; then
        echo "Retired ABI is still exported: $name" >&2
        exit 1
    fi
done
echo "PASS DuckDB adapter dependencies and typed C ABI"
