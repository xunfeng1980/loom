-- A report rounded to 0.1 mV may display these points on the cutoff.
-- This is a precision check for a strict > comparison, not an equipment rating.
SELECT record_index,
       CAST(voltage_volt AS DOUBLE) AS voltage_volt,
       (CAST(voltage_volt AS DOUBLE) - 3.8) * 1000000.0 AS excess_microvolt
FROM neware
WHERE CAST(voltage_volt AS DOUBLE) > 3.8
  AND CAST(voltage_volt AS DOUBLE) < 3.80005;
