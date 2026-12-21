# Bounded L2S1 transitions

- 0323104 implements one multi-output LLVM kernel for a chain of BIGINT projections.
- f4f6076 adds cumulative numeric budgets, per-event policy checks, granted actions, atomic folds and bounded repeats plus a parser-free JSON Lines host.
- 33a9bfc compiles restricted SQL declarations and stages into a single standard L2S1 plan.
- c50b2ef runs the TCP case over that plan using a loopback host. DuckDB remains available for comparison.

The 4,823-byte example combines eleven functions in six projections. A 62-packet differential run matched the DuckDB session for all returned fields. All six standalone and four DuckDB demo tests passed, including denied echo, action argument rejection, integer wrap and bounded-loop exhaustion. Rust tests across loom-cli, loom-sql, loom-runtime, loom-runner and loom-jit passed 208/208 including opt-in submit tests. Formatting, Clippy, production dependency checks and a no-default-features check passed.

Host authority covers state width, action IDs, argument checks and actual effects. Staged transitions are in-memory only. No durable or exactly-once I/O, arbitrary recursion, general tensor-state support or native TCP stack. See docs/transitions.md.
