# MCP order policy

- 6f684e3 compiles the session policy into a 1,273-byte L2S1 transition.
- caf2b03 adds optional tenant and policy bindings to the MCP registry. A long-lived sibling runtime accounts for approved dispatches. The host also checks the registration before dispatch and release and restricts the projected fields.
- 9d8bbed exercises three SQL programs over real MCP stdio against a mock order API and adds the case to CI.
- af7661b documents [setup and limits](../../../contrib/mcp-server/README.md#sql-policy-for-registered-order-reads).

Local macOS arm64 checks passed with and without the DuckDB feature. Ten GET permits were shared across registered names, including failed and revoked reads. Cross-tenant and forged requests made no GET. Replies for revoked and replaced registrations were withheld. A stricter plan permitted only two GETs and status, and a failed worker could not restart with a fresh allowance. A rebuilt plan matched the shipped bytes. No changes were made to the runtime or compiler.

Rust release tests passed for MCP without defaults (4), default MCP (9) and loom-host (4). The existing HTTP, registry, schedule, pinned L2S1 and Parquet/Lance trials passed. Both MCP builds passed Clippy with warnings denied, and formatting and Ruff checks passed. Remote CI has not run for these local commits.

Each trusted stdio launch binds one tenant and one agent. A restart resets the quota and is required for changing the policy. The endpoint, rollout, plan and session creation must remain under host control.
