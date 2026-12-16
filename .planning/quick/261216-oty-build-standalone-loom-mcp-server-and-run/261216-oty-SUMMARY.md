---
status: complete
---

# Standalone Loom MCP gateway

16d9bb7 adds the [Rust stdio server](../../../crates/loom-mcp/README.md).
33d8bcc adds the [Python client test](../../../scripts/mcp-orders.py),
setup and CI coverage. The host selects the orders file, the DuckDB CLI,
the extension and a minimum distinct customer count. Every execute call
checks a closed order IR and acquires a single scan slot before running
a fixed query through loom_scan. The server releases totals only after
checking every group. The test and the service ran without Docker.

The official Python client negotiated MCP 2025-11-25 on macOS ARM64.
All 26 cases passed across Parquet 2.6 and Lance 2.2 files with 12,000
synthetic orders each. Both native references and DuckDB returned
54,942,000 cents overall and 18,310,000 / 18,314,000 / 18,318,000 by
region. Four requests returned aggregates, 18 failed before any DuckDB
invocation, two failed the distinct customer minimum and two rejected
stale sidecars. Five Rust tests, Clippy, formatting, Ruff, core invariants
and the DuckDB physical scan regression passed.

A separate local probe ran the CLI directly without the test wrapper,
using a minimum of 1,001 customers. Regional output failed that minimum.
The client also checked unknown tools and changed the requested column
after a successful verify. One warmup followed by 20 calls per operation
yielded median verify times of 0.620 / 0.570 ms and total query times of
24.529 / 25.239 ms for Parquet / Lance, including fresh DuckDB processes.

The fixtures disable compression and dictionary encoding because the
Lance reader does not support the automatically selected compressed layout
for these columns. This tests the MCP protocol and a narrow order policy.
It does not run an LLM or isolate a client with independent file access.
The order rules are outside the decoder proofs.
