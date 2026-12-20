# Single `substrait-l2core/1` representation and JIT runtime

## Target

Loom has exactly one program representation: `substrait-l2core/1`. Loom is the
JIT execution engine for that representation. If the complete plan is not
implemented by JIT, the host adapter may delegate during planning; explicit JIT
and execution failures never fall back.

There is no NativeIndexed backend, second scalar executor, physical MLIR
program, or second serialized portable program. `ExecutionSpec` is only
host-call configuration, never another plan. Typed physical payloads exist only
as `ReadRel::ExtensionTable` within L2S1.

## Workstreams and ownership

1. **Direct L2S1 core** — `crates/substrait-l2core/**`,
   `contrib/sql-ext/src/jit/**`, `contrib/sql-ext/src/lib.rs` and its Cargo
   manifest. Remove L2S1→`loom-program/1` conversion and portable execution.
   Validate and execute the original L2S1 Plan directly. Preserve host catalog,
   requirements/fallibility, limits, streams, support and publication.
2. **Portable retirement** — `contrib/sql-ext/src/distribution/**`, CLI,
   conformance/assets/tests that exercise `loom-program/1`. Migrate useful
   fixtures to L2S1 or remove duplicate portable-only coverage. Do not edit the
   shared sql-ext lib/Cargo files or CI; root integrates module/feature cleanup.
3. **Scalar unification** — `crates/loom-ffi/src/udf*`, DuckDB UDF C++ and its
   tests/docs. ExtendedExpression is normalized to L2S1 at the boundary. Remove
   the ordinary C++ `LoomUdfStep` production executor; one JIT scalar path.
4. **Indexed JIT Reader** — `crates/loom-ffi/src/indexed_scan.rs`, DuckDB
   extension scan adapter and Indexed tests/docs. Form one L2S1 Plan containing
   the Indexed `ReadRel` and relational operations. Reader is only ReadRel
   lowering. Unsupported whole plans use host delegation or fail; no
   NativeIndexed runtime backend.
5. **Experimental cleanup** — delete Physical MLIR/reference and its dedicated
   benchmark, Vortex and MCAP components, ARM inspect-only device runtime and
   sandbox worker. Own root Cargo/CI/benchmark/sandbox deletions. Keep host-side
   `loom-program` migration to workstream 2. Update root AGENTS.md only after
   the new architecture is real; leave historical planning reports untouched.

## Integration rules

- No new plan or AST is introduced to solve migration problems.
- `loom-program/1` may be accepted temporarily only as a serialization alias
  that is normalized into L2S1 before validation; it has no executor.
- Host-native execution is outside Loom and is labeled HOST_NATIVE. It is a
  plan-time delegation, not a runtime retry.
- JIT Reader and Compute share one preflight, cache identity, limits,
  publication/poison semantics and actual-backend report.
- Scalar ExtendedExpression is accepted only as a producer input and normalized
  to L2S1 before execution.
- Do not delete ordinary Parquet/Lance/SafeTensors layout code merely because
  its name contains `physical`. Remove only the experimental MLIR pipeline.

## Verification

Focused tests per workstream, then no-JIT and JIT workspace checks, L2S1,
loom-sql, FFI, DuckDB provider/UDF/SQL/Decode/Indexed/Lance, Spark/pandas,
runtime validation and fuzz. Update the full HTML audit to describe the final
single-representation architecture and list remaining host-delegated shapes.
No agent commits or pushes; the root integrates and reviews all changes.
