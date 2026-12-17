WITH valid AS (
    SELECT value AS reading
    FROM input_i32le
    WHERE value >= 20
)
SELECT count(*) AS samples, min(reading) AS low, max(reading) AS high,
       sum(reading) AS total, avg(reading) AS mean
FROM valid;
