# Specialized execution and packed NamedTable binding

Local macOS arm64 verification on 2026-12-21, starting at 28f8a56f.

- 89bef1a connects scalar and pinned decoder entry points to HostPolicy and
  RunLimits. The runtime checks grants before lowering and again on each
  invocation. It checks all five budget dimensions before native execution.
  Scalar batches and decode windows publish only after successful execution.
- 0146564 moves packed binding, field mapping and anonymous source discovery
  into loom-runtime. Native bindings keep C argument handling and Arrow output.
  The old U1 mapping inferred an integer for Boolean input. Hidden checked U1
  plus a Boolean expression now handles adjacent canonical 0/1 bytes and
  rejects invalid input. This conversion requires compare and decode grants.

## Checks

- Rust JIT release tests across 17 packages with DuckDB CLI and library
  references passed 433 tests. Both deferred worker submission tests passed
  separately. The four directly changed packages passed 97 tests with no
  default features. FFI smoke tests passed 20 cases after lint cleanup.
- Host checks passed 41 Spark JNI tests, 9 Python tests without DuckDB,
  19 Python tests with DuckDB, and 9 DuckDB direct execution tests.
  Three-host parity covered 12 results, 19 denials and 67,200,000 stream bytes.
- FooZip passed 100,003 values, prepared reuse, invalid input and overflow
  cases and full-plan aggregation (214). DuckDB UDF and HTTP checks passed.
- JIT all-target Clippy for the four changed packages, workspace formatting,
  dependency checks for all 19 packages and git diff checks passed.

## Boundaries

The scalar budget is per invocation. Each decode window must fit the entire
pinned scan allowance. DuckDB chooses fixed grants for its existing C calls.
Rust callers can supply fresh restrictions. The checks do not account for
host-side file I/O or all calls in a SQL statement. Earlier published windows
remain visible on later failure. See [runtime details](../../../docs/runtime.md#specialized-jit-calls).
No remote CI or cross-platform run. Local linking warned about macOS 26.5
objects with a 26.0 deployment target. No push requested.
