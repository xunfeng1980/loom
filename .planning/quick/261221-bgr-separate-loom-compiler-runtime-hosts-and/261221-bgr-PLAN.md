# Separate compiler, runtime and host adapters

Baseline 5e712d3. The user requested parallel P0/P1/P2 implementation.

1. P0 split SQL production from JIT, isolate DuckDB references, separate relational validation from DuckDB dialect rendering and narrow the FFI.
2. P1 move host file handling and CLI responsibilities out of runtime, share an explicit host layer between compute and MCP, remove CLI dependence on FFI and isolate the sensor experiment.
3. P2 organize adapters, tools, format crates and examples, update consumers and docs and gate dependency boundaries in CI.
4. Use separate worktrees for independent agents, merge after local checks, then run release JIT, ABI, policy, streaming, SQL and integration regressions. Keep CLI compatibility where practical. Document remaining limits. Local commits only.
