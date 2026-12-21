# Verified live TCP rules

4ae7e37 lowers bounded BIGINT CASE, comparisons and AND/OR into the existing
L2S1 JIT. c929417 moves live packet decisions and transitions into 11 Loom
SQL functions. DuckDB wires together independently authorized projections
and owns history. Python retains UDP and host limits. The offline trace uses
its original DuckDB state machine.

185 Rust tests passed for loom-duckdb, loom-runtime and loom-jit with JIT.
Formatting, clippy, architecture checks and scripts/duckdb-udf.py --jit passed.
The offline trace and four live integration checks passed. The independent
Python client received both English and UTF-8 echoes and closed correctly.

A one-off differential run compared the live SQL SELECTs with 27117bf using
45 state/counter configurations and 3780 packet combinations. Both EXCEPT ALL
directions were empty across event, phase, counters, reply sequence, flags
and payload. These checks cover the simplified protocol only.
