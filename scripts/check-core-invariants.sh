#!/usr/bin/env bash
# Check the sidecar dependency boundary and the library linked by DuckDB.
set -euo pipefail
cd "$(dirname "$0")/.."
export CARGO_TARGET_DIR="$PWD/target"
work=$(mktemp -d "${TMPDIR:-/tmp}/loom-invariants.XXXXXXXX")
trap 'rm -rf "$work"' EXIT
dependencies() {
    cargo tree --locked --no-default-features --edges normal --prefix none -p "$1" | awk '{print $1, $2}' | sort -u
}
dependencies loom-ir-core > "$work/ir"
dependencies loom-ffi > "$work/ffi"
if grep -E '^(arrow|parquet|vortex|lance|sqlparser)(-| )' "$work/ir" ||
   grep -E '^(vortex|lance|melior|llvm-sys|sqlparser)(-| )' "$work/ffi"; then
    echo "Unexpected dependency in IR or interpreter-only FFI" >&2
    exit 1
fi
awk '/^arrow(-| )/ && seen[$1]++ {print "Conflicting Arrow versions for", $1; bad=1} END {exit bad}' "$work/ffi"
dependencies loom-duckdb > "$work/duckdb"
if grep -E '^(vortex|lance|melior|llvm-sys)(-| )' "$work/duckdb"; then
    echo "Unexpected dependency in the DuckDB extension" >&2
    exit 1
fi

grep -Eq '^panic *= *"unwind"' Cargo.toml
grep -A1 '^#\[global_allocator\]' crates/loom-ffi/src/lib.rs | grep -Eq ': System = System;'
cargo build --release --locked --no-default-features -p loom-ffi -p loom-duckdb
header=crates/loom-ffi/include/loom.h
duckdb_header=contrib/duckdb-ext/rust/include/loom_duckdb.h
git diff --exit-code -- "$header" "$duckdb_header"
for lib in ffi duckdb; do
    nm -g "target/release/libloom_${lib}.a" > "$work/$lib.symbols" 2>"$work/nm.log" || { cat "$work/nm.log" >&2; exit 1; }
    if grep -Eq '[[:space:]][TDB][[:space:]]_?((je_|mi_|tc_)?(malloc|free|calloc|realloc)|jemalloc)$' "$work/$lib.symbols"; then
        echo "Unexpected allocator exported by loom-$lib" >&2
        exit 1
    fi
done
for name in loom_extract loom_verify loom_route loom_decode_carray loom_free_bytes loom_free_cstr \
            loom_scan_open loom_scan_read loom_scan_close loom_udf_compile loom_plan_compile \
            loom_http_start loom_http_stop \
            loom_decode_verify loom_decode_matches \
            loom_index_open loom_substrait_is_bound loom_substrait_open loom_index_read loom_index_close; do
    # cbindgen attaches the pointer star to the function for handle returns.
    grep -Eq "^[[:alpha:]][[:alnum:]_ ]*[ *]${name}[(]" "$header"
    grep -Eq "[[:space:]]T[[:space:]]_?$name$" "$work/ffi.symbols"
    grep -Eq "[[:space:]]T[[:space:]]_?$name$" "$work/duckdb.symbols"
done
if grep -Eq 'loom_sql_|LoomSql|LOOM_SQL_' "$header" ||
   grep -Eq '[[:space:]]T[[:space:]]_?loom_sql_' "$work/ffi.symbols"; then
    echo "DuckDB SQL ABI leaked into loom-ffi" >&2
    exit 1
fi
grep -Eq '^int32_t loom_sql_prepare\(' "$duckdb_header"
grep -Eq '[[:space:]]T[[:space:]]_?loom_sql_prepare$' "$work/duckdb.symbols"
echo "PASS core dependencies, allocator, release panic policy and C ABI"
