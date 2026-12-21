SELECT count(*) AS samples, sum(reading) AS total
FROM sensor
WHERE reading >= 20;
