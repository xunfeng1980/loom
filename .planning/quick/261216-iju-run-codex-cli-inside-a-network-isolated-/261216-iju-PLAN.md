# Run Codex inside an isolated Loom workflow

1. Package the official Linux Codex CLI in a separate non-root, offline container. Keep the host login and Docker socket out.
2. Exercise a minimal agent task through the existing policy-controlled sensor path. Bound the agent-to-host interface and test denial independently from normal reporting.
3. Check actual CLI execution, container restrictions, receiver evidence and existing regressions. Document the model boundary and how to reproduce the run.
