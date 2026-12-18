# Producing Substrait artifacts for Loom

Use binary Substrait 0.110.0 Protobuf. A file contains exactly one message.
The entry point selects the message type. There is no Loom header, length
prefix, JSON body or fallback to a retired decoder.

| Entry point | Top-level message | Required content |
| --- | --- | --- |
| [`loom_compile`, `loom_query`](duckdb-sql.md) | `Plan` | Produce a Plan from a restricted SELECT for export or inline execution |
| `loom verify-plan`, `loom_plan`, [`loom_plan_bytes`](../contrib/duckdb-ext/host/README.md) | `Plan` | A read-only relational query and explicit grants |
| `loom run`, `loom inspect` | `Plan` | Canonical `substrait-l2core/1` L2S1 relations, expressions and typed reads |
| `loom_scan` | `Plan` | A supported, file-bound read |
| `loom_apply`, `loom_apply_jit`, `loom_register` | `ExtendedExpression` | [One supported scalar expression](duckdb-udf.md) |

## Run a complete query plan

After [building the extension](duckdb.md#build-and-test), run this from the
repository root with the DuckDB 1.5.3 CLI. The [sample data](../assets/plans/orders.sql)
creates two temporary tables. The [binary plan](../assets/plans/orders.substrait)
filters paid orders, joins customers, computes the projected amounts, groups
by region, sorts the groups and returns three rows after skipping the first.

```sh
target/release/loom verify-plan assets/plans/orders.substrait --table orders --table customers
duckdb -unsigned -bail -c "
LOAD '$(pwd)/contrib/duckdb-ext/build/loom.duckdb_extension';
$(cat assets/plans/orders.sql)
SELECT * FROM loom_plan('assets/plans/orders.substrait', tables := ['orders','customers']);"
```

| area | revenue | buyers |
| --- | ---: | ---: |
| north | 54 | 2 |
| west | 12 | 1 |
| NULL | 2 | 1 |

With the [LLVM build](duckdb-foozip.md), one plan can also include a Loom
decoder. The [FooZip example](../assets/foozip/filtered-total.substrait)
decodes 100, 103, 105 and 109, filters on `value > 103` and returns **214**.
Only the decoder uses LLVM here. DuckDB executes the relational operators.

```sql
SELECT * FROM loom_plan('assets/foozip/filtered-total.substrait',
                        input := 'assets/foozip/sample.bin');
```

### Binding and authorization

Use the [0.110.0 Plan schema](https://github.com/substrait-io/substrait/blob/v0.110.0/proto/substrait/plan.proto)
and set `execution_behavior.variable_eval_mode` to `VARIABLE_EVALUATION_MODE_PER_PLAN`.
Existing single-read physical sidecars can omit this field. Assign all root
names in depth-first order. Use sibling names that remain distinct after case folding.
Each file can have multiple roots and shared subtrees. The optional
`root := 0` selects the first **root**. A `ReferenceRel.subtree_ordinal`
indexes **all** entries in `Plan.relations`.

- The caller grants exact catalog names with `tables := ['orders']` or repeated
  CLI `--table` flags. Grant only trusted tables or views. The plan cannot
  request arbitrary SQL or choose a function by SQL name.
- `input := 'data.parquet'` or CLI `--input` grants a local input. A standard
  file URI must match it. Physical extensions go through `loom_scan` with
  the binary leaf supplied as `substrait_bytes`. This is mutually exclusive
  with the `substrait` path argument. An IndexedScan keeps the original
  leaf's producer, digest and binding. Use one bound leaf per plan and
  reference it for reuse. A legacy Kernel leaf is rejected even when its
  binding is otherwise valid.
- [Rust validation](../crates/loom-ir-core/src/substrait/plan) checks every
  PlanRel, resolves reachable detached trees and rejects cycles, unknown
  wire fields, unsupported semantic enhancements and invalid expressions.
  Optional optimizations may be ignored. The compiler produces a single
  read-only query for the [DuckDB binder](../contrib/duckdb-ext/loom_extension.cpp).
  It runs in the caller's connection and transaction. Use
  `row_number() OVER ()` for an ordinal column. DuckDB 1.5.3 does not add
  `WITH ORDINALITY` to the result of this replacement binder.
- `verify-plan` checks the plan and grants offline. It does not open the
  input, consult the live catalog or run the query. DuckDB checks live access,
  physical file integrity and execution-time conditions. Only the existing
  physical models have scoped [formal checks](runtime.md). Plan compilation
  and DuckDB execution remain outside those proofs.
- Limits include a 1 MiB binary plan, 128 PlanRel entries, 48 relation levels,
  1,024 output columns per relation, and 4 MiB of generated SQL. Apply host
  memory, time and result-size limits separately. A small join can produce
  many rows.

### Check each stage separately

Run these commands after [building the CLI](cli.md). Only the last two
commands provide the requested table grants.

```sh
plan=assets/plans/orders.substrait
target/release/loom verify-plan "$plan" --stage validate
target/release/loom verify-plan "$plan" --stage capabilities
target/release/loom verify-plan "$plan" --stage authorize --table orders --table customers
target/release/loom verify-plan "$plan" --table orders --table customers
```

The [validator](../crates/loom-ir-core/src/substrait/plan/mod.rs) checks
the message and its reachable expressions, references and schemas without
a catalog or file grant. Each later stage requires that check to succeed.

| Stage | Decision | Example |
| --- | --- | --- |
| `validate` | Can Loom check this plan against its pinned Substrait profile? | A write with a mismatched input schema fails even if the host forbids writes. |
| `capabilities` | Does the DuckDB backend support the required operators and sources? | A well-formed ORC read passes validation and fails this stage. |
| `authorize` | Does the read-only policy permit all requested resources? | Granting just `orders` fails because the right side of the join also reads `customers`. |
| `all` (default) | Do both checks pass on the same validated plan? | A valid insert reports both the missing capability and the denied mutation. |

In Rust, `loom_substrait_scan::validate_plan` returns a reusable
[ValidatedPlan](../crates/loom-ir-core/src/substrait/plan/policy.rs).
It holds the normalized Substrait tree, selected result, resolved output
types and requirements from every entry. SQL and host grants are per-call.
The [DuckDB adapter](../crates/loom-ir-core/src/substrait/plan/duckdb.rs)
checks backend capabilities and authorization independently, then generates
SQL from that same tree. It verifies that the second traversal preserves
the selected result, types and requirements. Existing `check_capabilities()`
and `bind(tables, input)` calls forward to this adapter. DuckDB's `loom_plan`
uses this path, including the checks on unselected roots. No CLI
stage executes a statement, opens a data source or contacts an exchange
target. The capability check covers the backend's operator profile. Loading a
suitable extension build, checking the live catalog and enforcing physical
file integrity still happen in DuckDB.

Try the [insert fixture](../assets/plans/insert-orders.substrait) with
the offline CLI. The plan would copy the rows of `orders` into the same
table. The first command succeeds. The second reports unsupported `WriteRel`
and the third denies the mutation even though the read is granted.

```sh
plan=assets/plans/insert-orders.substrait
target/release/loom verify-plan "$plan" --stage validate
target/release/loom verify-plan "$plan" --stage capabilities
target/release/loom verify-plan "$plan" --stage authorize --table orders
```

### Validation and execution coverage

The [integration suite](../scripts/duckdb-plan.py) builds independent plans
with `substrait-protobuf==0.110.0`. It records successful validation and SQL
execution against the pinned [algebra definitions](https://github.com/substrait-io/substrait/blob/v0.110.0/proto/substrait/algebra.proto).
Each count includes a detached ordinal used only for encoding. The counts
measure exercised oneof branches. They do not cover every signature, option
or composition.

| Protobuf oneof | Validated examples | Executed examples |
| --- | ---: | ---: |
| `Rel.rel_type` | 26/26 including 3 opaque envelopes | 19/26 |
| `Expression.rex_type` | 17/17 | 17/17 |

Seven forms are **validation only**. The default backend and policy both
reject them, including inside a shared subtree or an unselected root.

| Form | Checks performed |
| --- | --- |
| [WriteRel](https://substrait.io/relations/logical_relations/#write-operator) | Target, input, operation and explicit output mode. CTAS requires a schema and creation mode. Any supplied schema must match the input including nullability. |
| UpdateRel | Named target, schema, boolean condition and unique, in-range assignments evaluated against the original row. Loom models the affected-row count as required i64. |
| DdlRel | Object and operation, after-image schema and defaults, view body and its schema. The DROP variants accept no after-image or body. |
| [ExchangeRel](https://substrait.io/relations/physical_relations/#exchange-operator) | All five routing kinds, field and bucket types, partition IDs, target forms and constant constrained buckets. A distributing backend would need to check dynamic bucket values. |
| ExtensionLeafRel, ExtensionSingleRel, ExtensionMultiRel | Input count, children, common fields and Protobuf Any type URL. Payload semantics and output schema require a matching extension validator. |

For opaque extensions `--stage validate` reports **structure only**. A typed
parent that needs an unknown output schema produces `incomplete validation`.
Loom does not assume pass-through types. An invalid independent root still
produces its own error. The host cannot enable a missing operator by adding
a table or file grant.

### Executable subset

| Area | Implemented | Limits |
| --- | --- | --- |
| Reads | Named tables, virtual rows, one local Parquet or delimited text file, four Loom extension tables, filters and top-level masks | No Iceberg metadata, globs, remote paths, file slices or nested read masks |
| Relations | Project, filter, aggregate, grouping sets, sort, fetch, TopN with ties, sets, expand, window, references | No distributed exchange. Write, update and DDL are denied. No custom single, multi or leaf relation handlers |
| Joins | Cross, logical, lateral, hash, merge and nested-loop forms with supported keys and conditions | Physical forms preserve result semantics. DuckDB chooses the algorithm. No custom key comparison functions |
| Values | Typed literals, fields, parameters, aliases, casts, CASE, IN, subqueries, execution variables, inline and named lambdas | Supported precisions and casts only. Map keys must be unique. The only supported extension type is Loom's `i128`. No function-valued outputs or subqueries inside lambdas |
| Functions | [Scalar overloads](../crates/loom-ir-core/src/substrait/plan/expr/scalar.rs), [aggregates and windows](../crates/loom-ir-core/src/substrait/plan/expr/analytic.rs), list callbacks and integer `generate_series` | Only registered URN and signature pairs. Partial aggregation, frame bounds, options and return types are checked per function |

For a reproducible check, run `uv run scripts/duckdb-plan.py` after the
default build. Use `--extension PATH` to test a separate LLVM build.
`loom_scan` and the scalar UDF keep their narrower input contracts.

### Numeric extension

The [DuckDB bound plan adapter](../contrib/duckdb-ext/README.md) uses the
[numeric extension](../contrib/duckdb-ext/numeric.yaml) for operations
whose result types differ from the standard Substrait overloads. Declare
`extension:io.loom:numeric` in the Plan and reference it by its local URN
anchor. Consumers must implement the following signatures to replay them.

| Signature | Contract |
| --- | --- |
| `multiply:dec_dec` | When P1 + P2 + 1 exceeds 38 and the combined scale is 7–38, keep that scale in a checked DECIMAL(38, S1 + S2). Reject overflow. Products that need no scale adjustment use standard `arithmetic_decimal`. |
| `sum:i32`, `sum:i64` | Return nullable signed 128-bit `HUGEINT`. Declare the extension type `i128` once under this URN and use its type anchor in `Type.UserDefined`, without parameters or variations. Standard integer sums still return i64. |
| `avg:dec` | Return nullable fp64 using the target DuckDB decimal finalizer. Supported input precision is 5–18 with scale up to 17. Last-bit rounding can depend on the target platform. |

The two aggregate operations require the initial-to-result phase. The
profile excludes window invocations and user-defined literals.

## L2S1 production profile

`substrait-l2core` consumes the standard Substrait relation and expression tree
directly. Set the producer to `substrait-l2core/1`, use Substrait 0.110.0 and
serialize one canonical `PlanRel.root`. The initial profile accepts explicit
`Project`/`emit` and boolean `Filter` relations with the registered literal,
field, conditional, function and controlled-cast expressions. Unsupported
relations, dynamic addresses, loops, appends, custom logical extensions and
unknown URNs fail closed.

L2S1 supports three read forms without rewriting them into a private AST:

| `ReadRel` form | Contract |
| --- | --- |
| `NamedTable` | Logical names resolved and authorized by the host catalog on every call. This permits direct plans from SQL producers without a plan-to-plan compatibility conversion. |
| `VirtualTable` | Constant or expression rows embedded in the Plan, useful for no-input programs and deterministic fixtures. |
| `ExtensionTable` | A registered anonymous `RecordInput` or `DecodeInput`. Unknown Any URLs receive no pass-through semantics. FixedWidthScan and IndexedScan retain their separate typed host/FFI read profiles. |

The host supplies physical inputs, catalog bindings, function grants and
cumulative `RunLimits`; producer-declared scratch, builder-event or constraint
budgets do not replace them. Buffered output is atomic on failure. Static
validation, host authorization and execution are separate stages.

The retired `loom.physical.v1.Kernel` message is not an L2S1 input, including
when the Plan carries `loom.physical.v1.Bindings` for an Indexed-style file.
Bare and bound legacy Kernel plans return `legacy_kernel` at the production boundary. No old interpreter, JIT, FFI, DuckDB or host-native route
may accept them. Their copied implementation and RON tooling live only in
`contrib/l2core-reference`, outside the default workspace, for explicit
differential tests. The legacy Lean/K theorems do not prove this new production
relation/evaluator path.

## Build a physical read

Use one `PlanRel.root` with one `ReadRel` input. Set the version to 0.110.0
and supply a producer name. Populate `base_schema` and the root names in
output order. The outer struct is required. Each column has an explicit
type and nullability. Pack the extension message in
`read.extension_table.detail` as a Protobuf `Any`. Add its type URL to
`expected_type_urls`. The URL is `type.googleapis.com/` followed by the
fully qualified message name.

| Extension | What the producer supplies | File binding |
| --- | --- | --- |
| [loom.scan.v1.RecordInput](../crates/loom-substrait-scan/scan.proto) | Checked record fields, offsets, sizes and expressions | Host-supplied anonymous input |
| [loom.scan.v1.DecodeInput](../crates/loom-substrait-scan/scan.proto) | Bounded integer decode expressions and input ranges | Host-supplied anonymous input |
| [loom.physical.v1.IndexedScan](../crates/loom-ir-core/physical.proto) | Ordered input files, fields and groups of column spans, including nulls, split vectors and FSST | `Bindings` for each input |
| [loom.scan.v1.FixedWidthScan](../crates/loom-substrait-scan/scan.proto) | Contiguous offsets and dimensions | Internal file length and digest |
| [loom.scan.v1.DecodeScan](../crates/loom-substrait-scan/scan.proto) | Two verified integer programs for the first and subsequent values | Internal file length and digest |

Record and decode reads are relative to their declared input ranges. Root names
and the extension schema determine public columns. The declared nullability
applies to every batch, even when no observed value is null. List dimensions
for indexed and contiguous reads live in the extension, with a required list
element in the Substrait schema.

The standalone scan validates its shape and types. It rejects additional roots,
filters, schema disagreement, unsupported enhancements and unknown operations.
Each consumer needs an implementation of the chosen extension. A generic
Substrait parser alone can inspect the envelope.

## Bind an IndexedScan to files

1. Serialize the unbound Plan in deterministic field order using the pinned
   schema. Include the producer and the one read type URL. Omit the
   enhancement entirely. The Rust producer emits the canonical bytes
   with `prost`. Use the [Python test](../scripts/duckdb-ai.py) as a second
   implementation. Protobuf serialization can vary across implementations.
2. Hash the unbound bytes with BLAKE3. Use `blake3:` and 64 lowercase hex
   digits as the `ir_identity` in every binding. Hash each exact input byte
   range the same way for its `content_hash`.
3. Pack `loom.physical.v1.Bindings` in
   `Plan.advanced_extensions.enhancement`. Append its type URL to
   `expected_type_urls`. Serialize the resulting Plan once. The enhancement
   makes the file binding mandatory for a consumer.
4. Save it as `<file>.substrait` or `<dataset>.v<N>.substrait` for a pinned
   Lance snapshot. An explicit path uses the same checks.

```sql
SELECT count(*) FROM loom_scan('orders.parquet');
SELECT count(*) FROM loom_scan('orders.parquet', substrait := 'plans/orders.substrait');
```

The CLI generates data and layout ranges for fixed-width files. Indexed
reads bind whole sources in order as `input.0`, `input.1` and so on.
Digests detect changes relative to the supplied plan. A party able to
replace both artifacts can recompute the digests. Keep authorization and
provenance checks in the host.

## Rebuild and check

```sh
target/release/loom run assets/quickstart.substrait
target/release/loom verify-plan assets/quickstart.substrait --stage validate
target/release/loom sidecar generate orders.parquet
```

For an anonymous RecordInput or DecodeInput, the host provides authorized
input bytes and fresh limits at execution. For a file scan, regenerate Indexed
bindings from the original data. Old Kernel, L2IR, LIX1, RON and
length-prefixed sidecars require regeneration from the source layout as
standard Substrait; there is no production compatibility fallback.

The [formal checks](../contrib/kloom/docs/SEMANTICS.md) include a scoped L2S1
Lean model for normalized VirtualTable/Filter/Project programs over nullable
integer and Boolean expressions, an independent K semantics and finite Rust
differential vectors. General theorems cover the successful bounded-to-reference
implication, schema/nullability and modeled resource properties. NamedTable, RecordInput,
DecodeInput, floats, text, the Protobuf parser, Rust implementation refinement,
host binding, LLVM, Arrow and FFI remain outside those model proofs. Scoped
legacy reference models, the pure-append refinement, Indexed theorems and Record
implementation checks retain their separate boundaries.
