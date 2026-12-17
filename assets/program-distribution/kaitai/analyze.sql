SELECT
    count(*),
    avg(temperature),
    max(temperature)
FROM sensor
WHERE temperature >= 20;
