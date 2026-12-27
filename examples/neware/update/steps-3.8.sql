-- This u32 counter plus one is exact in binary64. The report counts from one.
-- Which test steps produced the readings just above the reporting cutoff?
-- Only the four modes present in the reference tables are accepted here.
SELECT record_index,
       CAST(voltage_volt AS DOUBLE) AS voltage_volt,
       CAST(cycle_index_zero_based AS DOUBLE) + 1.0 AS cycle_count,
       step_id,
       CASE WHEN step_kind = 1 THEN 'CC_Chg'
            WHEN step_kind = 2 THEN 'CC_DChg'
            WHEN step_kind = 3 THEN 'CV_Chg'
            ELSE 'Rest'
       END AS step_type
FROM neware
WHERE CAST(voltage_volt AS DOUBLE) > 3.8
  AND CAST(voltage_volt AS DOUBLE) < 3.80005;
