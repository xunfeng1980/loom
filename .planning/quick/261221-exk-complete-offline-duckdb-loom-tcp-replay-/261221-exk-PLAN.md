# Complete the offline DuckDB TCP demo

1. Use the existing DuckDB extension for a deterministic bidirectional TCP replay in scripts/duckdb-tcp.sql. Keep the host responsible for event order, delivery and state transitions. Use Loom JIT for numeric packet and sequence arithmetic.
2. Exercise establishment, rejected ACK, missing data, reorder, retry, duplicate suppression, half-close, final ACK and simulated TIME_WAIT expiry. Compare intermediate states and delivered data with explicit expected values. Include a sequence wrap check.
3. Run the DuckDB CLI with the JIT extension. Check that a corrupted fixture fails the assertions and document the offline scope.
