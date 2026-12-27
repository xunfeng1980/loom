#!/usr/bin/env bash
# Check the generic runtime in isolation from engine adapters.
set -euo pipefail
cd "$(dirname "$0")/.."
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"
work=$(mktemp -d "${TMPDIR:-/tmp}/loom-invariants.XXXXXXXX")
trap 'rm -rf "$work"' EXIT
header=crates/loom-ffi/include/loom.h
cp "$header" "$work/loom.h.before"
cargo build --release --locked --no-default-features -p loom-ffi
cmp -s "$work/loom.h.before" "$header" || {
    echo "cbindgen changed crates/loom-ffi/include/loom.h during the build" >&2
    exit 1
}
dependencies() {
    cargo tree --locked --no-default-features --edges normal --prefix none -p "$1" | awk '{print $1, $2}' | sort -u
}
dependencies loom-ir > "$work/ir"
dependencies loom-ffi > "$work/ffi"
if grep -E '^(arrow|parquet|lance|sqlparser)(-| )' "$work/ir" ||
   grep -E '^(loom-duckdb|loom-parquet|parquet|hyper|reqwest|lance|melior|llvm-sys|sqlparser)(-| )' "$work/ffi"; then
    echo "Unexpected dependency in IR or no-JIT FFI" >&2
    exit 1
fi
awk '/^arrow(-| )/ && seen[$1]++ {print "Conflicting Arrow versions for", $1; bad=1} END {exit bad}' "$work/ffi"

grep -Eq '^panic *= *"unwind"' Cargo.toml
grep -A1 '^#\[global_allocator\]' crates/loom-ffi/src/lib.rs | grep -Eq ': System = System;'
nm -g "$CARGO_TARGET_DIR/release/libloom_ffi.a" > "$work/symbols" 2>"$work/nm.log" || { cat "$work/nm.log" >&2; exit 1; }
for name in loom_l2s1_load loom_l2s1_run loom_l2s1_close loom_l2s1_free_bytes \
            loom_l2s1_load_with_policy loom_l2s1_stream_finish_carray \
            loom_l2s1_dataset_schema loom_l2s1_dataset_run_carray; do
    # cbindgen attaches the pointer star to the function for handle returns.
    grep -Eq "^[[:alpha:]][[:alnum:]_ ]*[ *]${name}[(]" "$header"
    grep -Eq "[[:space:]]T[[:space:]]_?$name$" "$work/symbols"
done
for name in loom_extract loom_free_bytes loom_free_cstr loom_plan_compile \
            loom_http_start loom_http_stop loom_decode_verify loom_decode_matches \
            loom_index_open loom_substrait_is_bound loom_substrait_open loom_index_read loom_index_close \
            loom_verify loom_verify_json loom_route loom_decode loom_decode_carray \
            loom_scan_open loom_scan_read loom_scan_close loom_udf_compile; do
    if grep -Eq "^[[:alpha:]][[:alnum:]_ ]*[ *]${name}[(]" "$header" ||
       grep -Eq "[[:space:]]T[[:space:]]_?$name$" "$work/symbols"; then
        echo "Host-specific or retired ABI in runtime FFI: $name" >&2
        exit 1
    fi
done
if grep -Eq '[[:space:]][TDB][[:space:]]_?((je_|mi_|tc_)?(malloc|free|calloc|realloc)|jemalloc)$' "$work/symbols"; then
    echo "Unexpected allocator exported by loom-ffi" >&2
    exit 1
fi
if grep -Eq 'loom_(sql|duckdb)_|LoomSql|LOOM_SQL_' "$header" ||
   grep -Eq '[[:space:]]T[[:space:]]_?loom_(sql|duckdb)_' "$work/symbols"; then
    echo "DuckDB SQL ABI leaked into loom-ffi" >&2
    exit 1
fi
echo "PASS core dependencies, allocator, release panic policy and C ABI"
