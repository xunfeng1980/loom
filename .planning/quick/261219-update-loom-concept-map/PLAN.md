# Update Loom concept and feature map

Refresh `docs/reports/2026-12-19-loom-concept-function-map.html` to current
main 1ab6976. Remove the stale legacy architecture and describe the implemented
execution-provider model: standard Substrait normalization, Loom JIT for
supported fused plans, DuckDB/Spark host-native planning-time fallback, Arrow C
Data, cumulative budgets and independent chunk windows. Record Lean/K and the
general Rust Interpreter as retired, keep runtime validation and physical
extensions, and include pandas and Spark integration plus current CI status.
Do not claim full Substrait execution, formal safety or production readiness.
