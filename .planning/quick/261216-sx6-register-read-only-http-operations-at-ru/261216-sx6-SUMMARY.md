---
status: complete
---

# Live HTTP operation registration

Commit 81d0f71 added a [registry backend](../../../crates/loom-mcp/src/registry/mod.rs).
The host grants one fixed resource per local service. Providers use distinct
tokens on a separate loopback port to add or remove read-only operations within
those grants. MCP still exposes only capabilities, verification and execution.
The registry checks the exact registration before dispatch and after the GET.

Commit 068ba55 added [manifests](../../../assets/mcp-registry),
[the trial](../../../scripts/mcp-registry.py), usage instructions and a CI step.
Both builds passed 46 checks in one session and loaded an initial manifest
in a fresh process. The mock APIs saw seven order and four inventory reads.
Replaying the order IR after removal made no call. Removing and registering
the same name while a GET was in flight suppressed its old result.

The existing ten HTTP cases passed on both builds. The default build also
passed 26 DuckDB cases and seven Rust tests. The build without DuckDB passed
its two Rust tests. Both passed Clippy. Formatting, Ruff and the documented
curl examples passed locally. Startup rejected a world-readable grants file,
reused tokens and an invalid path component. Remote CI has not run.

The registry is in memory, and restart reloads only configured manifests.
Trust in the local business services, credential isolation and per-user
authorization remain host responsibilities.
