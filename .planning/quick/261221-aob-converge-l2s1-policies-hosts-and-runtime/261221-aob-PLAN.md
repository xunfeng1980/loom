# Unified execution contract

The user requested parallel implementation of P0/P1/P2 from the review and an updated evolution tree. Base 504e74f.

- P0: Propagate caller-owned L2S1 policies through buffered, indexed and stream sessions. Expose plan requirements for authorization. Align Python verification, export and execution. Restrict Spark and DuckDB delegation and resource handling. Add L2S1 MCP operations and per-dataset compute node authorization while retaining host-controlled HTTP and release rules.
- P1: Extract JIT from SQL producer, separate DuckDB rendering from validation, align CLI and Arrow hosts for bounded execution and streaming.
- P2: Remove obsolete interpreter implementation, stale messages, duplicate contracts and documentation. Keep ABI compatibility tags that reject retired execution modes.
- Verify with focused positive/negative policy, host, stream and CLI tests, the frozen corpus, format checks and builds. Report actual coverage and remaining limitations. Publish a mobile evolution tree outside the repository. Local commits only.
