# Spark and pandas execution-provider integration

Bring Spark and pandas to the same execution-provider model already proven in
DuckDB: standard Substrait, Loom JIT for supported fused plans, and host-native
planning-time fallback for everything else. Do not reintroduce the retired
Loom Interpreter. Explicit Loom JIT requests fail without retry; automatic
acceleration may use the host native engine only before execution starts.
Keep cumulative budgets and Arrow ownership intact. Run real Java/Spark and
pandas integration tests, not just unit compilation.
