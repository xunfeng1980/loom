-- The raw voltage is stored in units of 100 microvolts.
-- For positive ranges, apply the current scale directly in amperes.
SELECT record_index,
       CAST(voltage_raw AS DOUBLE) * 0.0001 AS voltage_volt,
       CAST(current_raw AS DOUBLE) *
         CASE WHEN fixed_range < 10 THEN 0.0000001
              WHEN fixed_range < 100 THEN 0.000001
              WHEN fixed_range < 1000 THEN 0.00001
              ELSE 0.0001 END AS current_ampere
FROM neware
WHERE tag = 0;
