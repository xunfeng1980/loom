# Portable plan conformance

Copy [v1](v1/) to test another implementation of Loom's portable
`loom-program/1` profile. It contains binary Substrait 0.110.0 plans and
[a JSON manifest](v1/cases.json) with input bytes, host policy and expected
outcomes. No compiler, source queries, sample files or reference executor
are needed. The expected values are maintained by hand.

The [Rust adapter](../contrib/sql-ext/tests/conformance.rs) runs the same
cases against each requested backend. It also checks that preflight support
agrees with the manifest's expected backend refusals before execution.
From the repository root, run the no-JIT loader and malformed-plan checks
without the SQL or Kaitai frontends. Execution cases require an explicit native
backend; unsupported plans return `backend_unavailable`.

```sh
cargo test --locked --release -p loom-sql --no-default-features --features portable --test conformance
```

For all three native executors, install shared LLVM, a trusted DuckDB CLI and the
DuckDB 1.5.3 C library. Set `DUCKDB_LIBRARY` to its absolute path.
Set `LLVM_CONFIG` if the build cannot find `llvm-config`. The DuckDB test
uses the same opt-in pair of features as the
[backend parity tests](../contrib/sql-ext/tests/backend_parity.rs). A
missing CLI fails that test. You can add `--no-default-features` to run
all three executors without either frontend.

```sh
DUCKDB_CLI="$PWD/.tools/duckdb" cargo test --locked --release -p loom-sql --features jit,duckdb,duckdb-native --test conformance
```

## Implement a runner

1. Read manifest version 1. Resolve each `plan` to
   `plans/<plan>.substrait` under the same directory. Reject each
   `invalid_plans` entry at load with its specified failure.
   `malformed_protobuf` is a truncated message. `unknown_field` is a valid
   message with an undeclared field on the root Plan.
2. For each backend, load each entry in `programs` once, verify the
   ordered column names and run its cases in order. The sensor and
   temperature plans use the same signed little-endian 32-bit samples.
   The fixed plan reads 16-byte mixed-endian records with a temperature
   range check. Each row costs 12 steps, including the hidden group.
   The variable plan reads a temperature, a length-prefixed payload
   and a humidity value for 16 steps per row. LLVM also runs it with
   [incremental input](../docs/program-distribution.md#stream-files-and-pipes).
   The [Kaitai corpus](kaitai/README.md) tests upstream KSY compatibility separately.
   The packets plan composes a nested Kaitai layout and SQL. It validates
   mixed-endian, bit-packed, conditional and variable-width fields but has no
   current native execution backend. Its computed field requires an arithmetic grant even though the SQL only
   aggregates temperatures.
   Temperature returns raw readings in input order. Sensor filters and
   aggregates. Delta reads one signed little-endian 32-bit word followed
   by signed one-byte changes.
3. Create fresh grants, limits and input for each case. `grants` is the
   complete capability set. An optional `functions` array narrows it to
   exact signatures. Empty arrays grant nothing. The optional
   `reject_fallible` and `reject_nullable` flags default to false.
   Each `input` array is a sequence of octets. Omission means no buffer, while `[]` supplies an
   empty buffer. The default limits are 8,388,608 steps, 1,048,576
   output cells and 134,217,728 bytes of materialized data. A case can
   override any of these in `limits` with `max_steps`, `max_cells` or
   `max_bytes`.
4. Check grants before binding input or dispatching. Execute only the
   requested backend. For a backend listed in `unsupported`, require its
   explicit unsupported-profile diagnostic. A crash, missing binary,
   generic error or silent retry fails the case. Every other executor
   must produce the shared `expect` outcome.

| Outcome | Required observation |
| --- | --- |
| `rows` | Compare the ordered matrix of scalar values and NULLs exactly. Integer JSON literals represent integers and decimals represent doubles. All doubles here are exactly representable. |
| `capability_denied` | Report one of the listed missing grants. A backend can check multiple absent capabilities in any order. |
| `function_denied` | Deny the named signature even when its capability is granted. |
| `fallible_program` | Reject the listed data risks statically, including risks in guarded branches. |
| `nullable_output` | Reject the first nullable result field in column order. |
| `error` | Report the specified reason and return no rows, including when a later row fails. |

The error names distinguish missing and unused input, incomplete rows,
step, cell and byte limits, field validation and checked decoder and scalar overflow.
Map native diagnostics to these categories in the adapter. The manifest
contains no backend-specific error strings.

## Reproduce the plan files

The [rebuild script](rebuild.sh) compiles the original SQL and Kaitai
sources in a fresh directory, then creates the two malformed plans.
It leaves the manifest and checked-in fixtures untouched. To compare
every byte, run the following from the repository root.

```sh
cargo build --locked --release -p loom-cli
work=$(mktemp -d)
sh conformance/rebuild.sh "$work/plans"
for file in conformance/v1/plans/*.substrait; do
    cmp "$file" "$work/plans/${file##*/}" || exit 1
done
```
