-- Match the published BDF table's single-precision elapsed time.
-- Also expose the exact device seconds and fractional nanoseconds.
SELECT record_index,
       CAST(CAST(
           CAST(elapsed_s AS DOUBLE)
           + CAST(fractional_ns AS DOUBLE) * 0.000000001
           AS REAL) AS DOUBLE) AS test_time_second,
       CAST(voltage_volt AS DOUBLE) AS voltage_volt,
       CAST(current_ma AS DOUBLE) * 0.001 AS current_ampere,
       elapsed_s AS raw_seconds,
       fractional_ns AS raw_nanoseconds
FROM neware;
