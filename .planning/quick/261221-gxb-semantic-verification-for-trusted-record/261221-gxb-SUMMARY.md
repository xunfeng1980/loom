# Host-defined aggregate authorization

- 795e337 checks an anonymous fixed integer RecordInput against a trusted read and restricts the source fields and global measures in a validated query.
- 7548ef9 applies the host policy during verify, run and adjacent read, before opening data.
- cad46c9 forwards the CLI JIT feature to the shared runner. Building the packages together had masked the missing feature in the standalone CLI build.
- 13b8eb2 adds the [policy fixture](../../../assets/aggregate-policy/reading.json), CI probes and [reproduction steps](../../../docs/compute-comparison.md#repeat-with-a-trusted-layout-and-semantic-grants).

## Verification

- Release tests passed with JIT for runtime, runner and CLI (147 passed, 3 skipped by default). The standalone CLI run with the model assets and compute node passed all 25 tests including those three. Runtime and runner also passed 33 tests without JIT.
- Formatting, Clippy and Ruff passed. The documented streaming example returned [[1,21]].
- The policy driver accepted four new or existing queries and rejected eight valid but unauthorized plans. It exercised buffered and streaming verify/run plus adjacent read. Changing the threshold to 21 yielded [0,null]. The private sum previously returned [1,4242] and now fails before opening the missing file.
- Native, Wasm and Loom passed smoke and full comparison runs. All returned [547297,46525941] for 1,048,576 records. The timing control in target/compute-semantic.json excludes the new opt-in policy.

## Limits

The host must control the policy, reference layout and data binding. The decoder still consumes full records. One-row aggregates do not prevent inference from small populations or repeated queries. The existing MCP and C interfaces are unchanged.
