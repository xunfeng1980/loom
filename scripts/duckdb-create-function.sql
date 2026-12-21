-- From the repository root after building the JIT extension
-- .tools/duckdb -no-init -unsigned -bail < scripts/duckdb-create-function.sql
LOAD 'target/udf-jit/loom.duckdb_extension';

CREATE FUNCTION score(x BIGINT)
AS least(100, greatest(0, x * 3 + 7))
USING LOOM;

SELECT x, score(x) AS result
FROM (VALUES (-5::BIGINT), (0), (3), (31), (100), (NULL)) AS t(x);

-- Compare with SQL that uses the same strict NULL convention as Loom.
WITH samples AS (
    SELECT CASE WHEN i % 11 <> 0 THEN i % 201 - 100 END AS x
    FROM range(10000000) t(i)
)
SELECT count(*) AS rows,
       count(*) FILTER (
           WHERE score(x) IS DISTINCT FROM
               CASE WHEN x IS NOT NULL THEN least(100, greatest(0, x * 3 + 7)) END
       ) AS mismatches
FROM samples;
