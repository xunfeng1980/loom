#!/usr/bin/env bash
# Rebuild the interpreter extension, generate real Parquet and compare every row.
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

cargo build --release --locked --no-default-features -p loom-cli -p loom-ffi
cmake -S contrib/duckdb-ext -B "$build" -DCMAKE_BUILD_TYPE=Release
cmake --build "$build"
cargo run --release --locked --no-default-features -p loom-parquet-ingress --example write_plain -- "$data"
target/release/loom sidecar generate "$data"
cp "$data" "$work/stale.parquet"
cp "$data.loomsidecar" "$work/stale.parquet.loomsidecar"
printf 'X' >> "$work/stale.parquet"

# WITH ORDINALITY makes duplicate counts and scan order part of the comparison.
"$duckdb" -unsigned -bail -c "
LOAD '$PWD/$build/loom.duckdb_extension';
CREATE TEMP TABLE ref AS FROM read_parquet('$data') WITH ORDINALITY;
CREATE TEMP TABLE got AS FROM loom_scan('$data') WITH ORDINALITY;
SELECT id, amount FROM got ORDER BY ordinality LIMIT 5;
SELECT count(*) AS loom_rows, min(id) AS min_id, max(id) AS max_id, sum(amount) AS total FROM got;
SELECT CASE WHEN
    (SELECT count(*) FROM got) = 10000 AND
    (SELECT typeof(id) = 'INTEGER' AND typeof(amount) = 'BIGINT' FROM got LIMIT 1) AND
    NOT EXISTS (FROM ref EXCEPT ALL FROM got) AND
    NOT EXISTS (FROM got EXCEPT ALL FROM ref)
    THEN 'PASS' ELSE error('row, order or type mismatch') END AS exact_match;
SELECT CASE WHEN
    (SELECT row(count(*), sum(amount)) FROM loom_scan('$data') WHERE id < 0) =
    (SELECT row(count(*), sum(amount)) FROM read_parquet('$data') WHERE id < 0)
    THEN 'PASS' ELSE error('filtered aggregate mismatch') END AS filtered_aggregate;
SELECT CASE WHEN contains(diagnostic, 'HashMismatch')
    THEN 'PASS' ELSE error('unexpected stale sidecar diagnostic') END AS stale_sidecar
    FROM loom_scan('$work/stale.parquet');
"
