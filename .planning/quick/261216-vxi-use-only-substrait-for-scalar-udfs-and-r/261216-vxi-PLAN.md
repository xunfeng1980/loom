# Substrait-only scalar UDFs

1. Retire the custom scalar L2IR reader and assets. Keep the decoder and internal executable steps unchanged. Verify the wire format, rejection behavior and limits.
2. Migrate all DuckDB, JIT and HTTP cases to Substrait. Check cache eviction, replacement, overflow and nulls. Run the workspace smoke test and compare warmed and first-query timings against native C++.
3. Update current examples, reproducible tests and benchmark notes.
