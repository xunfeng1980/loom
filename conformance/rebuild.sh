#!/bin/sh
# Reproduce the v1 wire fixtures in a new directory. Never rewrite the oracle.
set -eu
cd "$(dirname "$0")/.."
out=${1:?pass a new output directory}
loom=${LOOM:-target/release/loom}
mkdir "$out"
"$loom" compile assets/program-distribution/analyze.sql -o "$out/sensor.substrait"
"$loom" compile assets/program-distribution/sensor.ksy -o "$out/temperature.substrait"
"$loom" compile assets/program-distribution/kaitai/analyze.sql \
    --schema assets/program-distribution/kaitai/sensor.ksy -o "$out/packets.substrait"
"$loom" compile assets/program-distribution/kaitai/analyze.sql \
    --schema assets/program-distribution/kaitai/fixed.ksy -o "$out/fixed.substrait"
"$loom" compile assets/program-distribution/kaitai/analyze.sql \
    --schema assets/program-distribution/kaitai/variable.ksy -o "$out/variable.substrait"
"$loom" compile contrib/sql-ext/examples/foozip.sql -o "$out/delta.substrait"
"$loom" compile contrib/sql-ext/examples/report.sql -o "$out/report.substrait"

cat > "$out/nullable.sql" <<'SQL'
SELECT count(*) AS rows_seen, count(x) AS present, sum(x) AS total, avg(x) AS mean
FROM (VALUES (1), (NULL), (4)) AS t(x);
SQL
cat > "$out/checked.sql" <<'SQL'
SELECT value + 1 AS incremented FROM input_i32le;
SQL
cat > "$out/guarded.sql" <<'SQL'
SELECT x = 0 AS zero,
       x = 2147483647 OR x + 1 > 1 AS positive,
       CASE WHEN x = 2147483647 THEN x ELSE x + 1 END AS capped
FROM (VALUES (0), (2147483647), (NULL)) AS t(x);
SQL
for name in nullable checked guarded; do
    "$loom" compile "$out/$name.sql" -o "$out/$name.substrait"
done

# Append the undeclared varint field 127 to an otherwise valid Plan.
cat "$out/sensor.substrait" > "$out/unknown-field.substrait"
printf '\370\007\001' >> "$out/unknown-field.substrait"
head -c 3 "$out/sensor.substrait" > "$out/truncated.substrait"
