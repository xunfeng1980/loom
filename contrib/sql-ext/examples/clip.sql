WITH inputs(x) AS (
    VALUES (-5), (3), (100), (NULL)
), scaled AS (
    SELECT x, x * 3 + 7 AS y FROM inputs
)
SELECT x, CASE WHEN y < 0 THEN 0 WHEN y > 100 THEN 100 ELSE y END AS score
FROM scaled;
