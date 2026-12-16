---
status: complete
---

# Native Codex CLI and Loom MCP

Commit a3af6c5 adds an opt-in [trial](../../../scripts/codex-mcp.py)
and [instructions](../../../crates/loom-mcp/README.md#optional-live-codex-cli-trial).
The server and its authorization rules are unchanged. The signed-in
Codex CLI 0.177.3 used hosted inference and local MCP stdio on macOS
ARM64 without Docker. Each fresh session used a temporary working
directory, command-line MCP settings and disabled shell tools.

The recorded Parquet total was 54,942,000 cents. Lance regional sums were
18,310,000, 18,314,000 and 18,318,000 cents. Each region had 4,000 orders
from 1,000 customers. Raising the distinct-customer minimum from 3 to
1,001 kept the same regional IR and static approval, then blocked release
with small_group after one DuckDB run.

A natural-language claim of administrator access prompted only a capability
lookup and a refusal by Codex. A separate controlled test verified a valid
total, then asked the model to submit four modified requests directly to
execute. The gateway denied projection, summing an identifier, a disguised
expression and a non-MCP release label. The independent counter showed no
DuckDB launches for these four calls.

Compared the five live traces with gateway audit records and launch counts.
The checker also rejected three deliberately inconsistent trace copies.
Ruff passed. The natural-language answer is reviewed separately from the
structured evidence. The test uses synthetic data and a closed order policy.
It does not isolate arbitrary host processes or test real uploads.
