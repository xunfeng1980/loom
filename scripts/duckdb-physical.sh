#!/usr/bin/env bash
# Rebuild the extension, generate real Parquet and compare every row.
set -euo pipefail
cd "$(dirname "$0")/.."
duckdb=${DUCKDB_CLI:-duckdb}
if [[ -z "${DUCKDB_CLI:-}" && -x .tools/duckdb ]]; then duckdb=.tools/duckdb; fi
if ! "$duckdb" --version | grep -q '^v1\.5\.3 '; then
    echo "Set DUCKDB_CLI to the DuckDB v1.5.3 executable." >&2
    exit 1
fi
export CARGO_TARGET_DIR="$PWD/target"
work=$(mktemp -d "${TMPDIR:-/tmp}/loom-physical.XXXXXXXX")
trap 'rm -rf "$work"' EXIT
data="$work/values.parquet"
build=contrib/duckdb-ext/build

cargo build --release --locked --no-default-features -p loom-cli -p loom-ffi --features loom-cli/formats
cmake -S contrib/duckdb-ext -B "$build" -DCMAKE_BUILD_TYPE=Release
cmake --build "$build"
cargo run --release --locked --no-default-features -p loom-parquet-ingress --example write_plain -- "$data"
target/release/loom sidecar generate "$data"
target/release/loom verify-plan "$data.substrait" --input "$data"
target/release/loom verify-plan assets/plans/orders.substrait --table orders --table customers
if target/release/loom verify-plan assets/plans/orders.substrait --table orders >"$work/denied.log" 2>&1; then
    echo "Unexpectedly accepted a join without a grant for its right input" >&2
    exit 1
fi
grep -Fq 'denied: named table' "$work/denied.log"
cp "$data.substrait" "$work/explicit.substrait"
cp "$data" "$work/stale.parquet"
cp "$data.substrait" "$work/stale.parquet.substrait"
printf 'X' >> "$work/stale.parquet"
cp "$data" "$work/missing.parquet"
cp "$data" "$work/corrupt.parquet"
printf 'broken' > "$work/corrupt.parquet.substrait"
cp "$data.substrait" "$work/no-host.parquet.substrait"

# WITH ORDINALITY makes duplicate counts and scan order part of the comparison.
"$duckdb" -unsigned -bail -c "
LOAD '$PWD/$build/loom.duckdb_extension';
CREATE TEMP TABLE ref AS FROM read_parquet('$data') WITH ORDINALITY;
CREATE TEMP TABLE planned AS
    SELECT *, row_number() OVER () AS ordinality
    FROM loom_plan('$data.substrait', input := '$data');
CREATE TEMP TABLE got AS FROM loom_scan('$data') WITH ORDINALITY;
CREATE TEMP TABLE explicit_scan AS FROM loom_scan('$data', substrait := '$work/explicit.substrait') WITH ORDINALITY;
SELECT id, amount FROM got ORDER BY ordinality LIMIT 5;
SELECT count(*) AS loom_rows, min(id) AS min_id, max(id) AS max_id, sum(amount) AS total FROM got;
SELECT CASE WHEN
    (SELECT count(*) FROM got) = 10000 AND
    (SELECT typeof(id) = 'INTEGER' AND typeof(amount) = 'BIGINT' FROM got LIMIT 1) AND
    NOT EXISTS (FROM ref EXCEPT ALL FROM planned) AND
    NOT EXISTS (FROM planned EXCEPT ALL FROM ref) AND
    NOT EXISTS (FROM ref EXCEPT ALL FROM explicit_scan) AND
    NOT EXISTS (FROM explicit_scan EXCEPT ALL FROM ref) AND
    NOT EXISTS (FROM ref EXCEPT ALL FROM got) AND
    NOT EXISTS (FROM got EXCEPT ALL FROM ref)
    THEN 'PASS' ELSE error('row, order or type mismatch') END AS exact_match;
SELECT CASE WHEN
    (SELECT row(count(*), sum(amount)) FROM loom_scan('$data') WHERE id < 0) =
    (SELECT row(count(*), sum(amount)) FROM read_parquet('$data') WHERE id < 0)
    THEN 'PASS' ELSE error('filtered aggregate mismatch') END AS filtered_aggregate;
"

# An aggregate can hide a diagnostic row. Require a SQL error and its cause.
expect_scan_error() {
    local input=$1 reason=$2
    if "$duckdb" -unsigned -bail -c "
        LOAD '$PWD/$build/loom.duckdb_extension';
        SELECT count(*) FROM loom_scan('$work/$input.parquet');
    " > "$work/error.log" 2>&1; then
        echo "Unexpected successful COUNT(*) for $input" >&2
        cat "$work/error.log" >&2
        exit 1
    fi
    grep -Fq "$reason" "$work/error.log" || { cat "$work/error.log" >&2; exit 1; }
    echo "PASS $input ($reason)"
}
expect_scan_error stale HashMismatch
expect_scan_error missing NoSidecar
expect_scan_error corrupt "substrait/rejected"
expect_scan_error no-host "host/read-failed"
