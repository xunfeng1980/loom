-- Run from the repository root with DuckDB 1.5.3:
-- .tools/duckdb -no-init -unsigned -bail < scripts/duckdb-sql-udf-compare.sql

LOAD 'target/udf-jit/loom.duckdb_extension';
SET threads = 1;

CREATE TEMP MACRO native_score(x) AS CASE WHEN x IS NULL THEN NULL ELSE least(100, greatest(0, x * 3 + 7)) END;
CREATE TEMP MACRO loom_score(x) AS loom_apply_jit('assets/udf/clip.substrait', x);

.print Correctness: representative rows and NULL propagation
SELECT
    x,
    native_score(x) AS native_sql,
    loom_score(x) AS loom_jit,
    native_score(x) IS NOT DISTINCT FROM loom_score(x) AS matches
FROM (VALUES (-5::BIGINT), (3), (100), (NULL)) AS input(x)
ORDER BY x NULLS LAST;

CREATE TEMP TABLE data AS
SELECT (hash(i) % 201)::BIGINT - 100 AS x
FROM range(0, 10000000, 1) AS generated(i);

.print Correctness: ten million generated rows
SELECT
    count(*) AS rows,
    sum(native_score(x)) AS native_sql_sum,
    sum(loom_score(x)) AS loom_jit_sum,
    count(*) FILTER (
        WHERE native_score(x) IS DISTINCT FROM loom_score(x)
    ) AS mismatches
FROM data;

PREPARE native_bench AS SELECT sum(native_score(x)) AS total FROM data;
PREPARE loom_bench AS SELECT sum(loom_score(x)) AS total FROM data;

.print Warm up both prepared queries
EXECUTE native_bench;
EXECUTE loom_bench;
EXECUTE native_bench;
EXECUTE loom_bench;

.timer on
.print Native DuckDB SQL: run 1
EXECUTE native_bench;
.print Loom JIT: run 1
EXECUTE loom_bench;
.print Native DuckDB SQL: run 2
EXECUTE native_bench;
.print Loom JIT: run 2
EXECUTE loom_bench;
.print Native DuckDB SQL: run 3
EXECUTE native_bench;
.print Loom JIT: run 3
EXECUTE loom_bench;
.timer off
