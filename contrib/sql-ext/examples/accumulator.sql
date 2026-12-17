WITH RECURSIVE steps(n, total) AS (
    VALUES (5, 0)
    UNION ALL
    SELECT n - 1, total + n FROM steps WHERE n >= 1
)
SELECT n, total FROM steps ORDER BY n LIMIT 1;
