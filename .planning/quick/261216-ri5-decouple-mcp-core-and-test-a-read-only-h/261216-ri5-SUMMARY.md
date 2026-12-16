---
status: complete
---

# One order over HTTP

Commit 971d214 moves DuckDB aggregation behind a build feature and a
[read-only backend interface](../../../crates/loom-mcp/src/gateway.rs).
The host can compile the HTTP-only binary with no default features. The
default build also accepts the previous DuckDB CLI arguments.

The [local trial](../../../scripts/mcp-http.py) passed all ten checks
with each build. The same MCP session and order.status IR returned paid,
access_denied on HTTP 403, then shipped. The mock API changed its decision.
The host grant remained fixed to order 1001. This does not implement an
identity system or test a live remote service.

Verification and all three invalid client requests made zero API calls.
The client saw no private field. A wrong order ID, unexpected status and
redirect failed closed. The HTTP-only CLI rejected DuckDB flags.
All 26 aggregate cases and five Rust tests passed. Clippy passed for both
builds. Rust formatting and Ruff passed. CI now runs the HTTP case before
installing DuckDB.
