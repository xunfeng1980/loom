# Standalone CLI for the two demos

1. Bind the exact checked TCP transition plan to a bounded binary segment reader. Reuse transition sessions and host grants and provide reproducible inputs.
2. Implement a closed Qwen3.5-0.8B text profile composed of 24 alternating decoder blocks and tied logits. Use the existing L2S1 tensor kernels and persistent, bounded in-memory histories. Pin external model/tokenizer files at the CLI host. No DuckDB or Python at run time.
3. Exercise both loom run and loom-runtime run with the same plans, compare Qwen against the previous reference and check rejection, budgets and dependencies. Document the specialized scope.
