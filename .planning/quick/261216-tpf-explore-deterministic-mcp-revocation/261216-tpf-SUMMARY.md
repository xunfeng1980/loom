---
status: complete
---

# MCP registration lifetime experiment

Commit cbb5697 adds a [schedule runner](../../../scripts/mcp-schedules.py),
a [case](../../../assets/mcp-registry/revocation.json) and an HTTP-only CI check.
The runner gates local HTTP replies and awaits the real server's management
and stdio responses. No production execution code was changed.

All 20 observable schedules matched the reference model. Two stopped before
dispatch. Of 18 GETs, four released data, four rejected a mismatched order,
six returned access_denied and four withheld obsolete replies. Only the
single valid read completed before removal returned status. A dispatch-only
model incorrectly released data twice and a name-only model once.

Two HTTP-only runs and one default run produced identical JSON with SHA-256
`9531a3ea72621306480334eb3501d51f10e9e32c62b4f84bb85580dd95bab790`.
The separate replay of `verify.execute.remove.register.ok` matched its trace.
The existing registry trial and Ruff also passed locally. Remote CI was not run.

This explores a fixed scenario at protocol boundaries. It provides no
instruction-level recording, deterministic kernel scheduling or proof for
other plans and services.
