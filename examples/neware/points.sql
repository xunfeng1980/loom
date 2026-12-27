-- Common quantities only. The two versions have different time fields.
SELECT record_index,
       CAST(voltage_volt AS DOUBLE) AS voltage_volt,
       CAST(current_ma AS DOUBLE) * 0.001 AS current_ampere
FROM neware;
