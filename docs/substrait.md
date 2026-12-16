# Producing Substrait artifacts for Loom

Use binary Substrait 0.110.0 Protobuf. A file contains exactly one message.
The entry point selects the message type. There is no Loom header, length
prefix, JSON body or fallback to a retired decoder.

| Entry point | Top-level message | Required content |
| --- | --- | --- |
| `loom verify-plan`, `loom_plan` | `Plan` | A read-only relational query and explicit grants |
| `loom run`, `loom verify-l2core` | `Plan` | Unbound `Kernel` |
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
  with the `substrait` path argument. A Kernel or IndexedScan keeps the
  original leaf's producer, digest and binding. Use one bound leaf per
  plan and reference it for reuse.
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

### Supported Substrait features

The [integration suite](../scripts/duckdb-plan.py) generates plans with
`substrait-protobuf==0.110.0` and compares column names, types and rows
against native SQL. It inspects the official
[algebra definitions](https://github.com/substrait-io/substrait/blob/v0.110.0/proto/substrait/algebra.proto)
for branch coverage. Passing cases exercise **19 of 26** `Rel.rel_type`
branches and **17 of 17** `Expression.rex_type` branches. Each count includes
one encoding-only detached ordinal. One successful use of a branch does
not imply every signature, option or combination is implemented.

| Area | Implemented | Limits |
| --- | --- | --- |
| Reads | Named tables, virtual rows, one local Parquet or delimited text file, four Loom extension tables, filters and top-level masks | No Iceberg metadata, globs, remote paths, file slices or nested read masks |
| Relations | Project, filter, aggregate, grouping sets, sort, fetch, TopN with ties, sets, expand, window, references | No distributed exchange. Write, update and DDL are denied. No custom single, multi or leaf relation handlers |
| Joins | Cross, logical, lateral, hash, merge and nested-loop forms with supported keys and conditions | Physical forms preserve result semantics. DuckDB chooses the algorithm. No custom key comparison functions |
| Values | Typed literals, fields, parameters, aliases, casts, CASE, IN, subqueries, execution variables, inline and named lambdas | Supported precisions and casts only. Map keys must be unique. No function-valued outputs, custom types or subqueries inside lambdas |
| Functions | [Scalar overloads](../crates/loom-ir-core/src/substrait/plan/expr/scalar.rs), [aggregates and windows](../crates/loom-ir-core/src/substrait/plan/expr/analytic.rs), list callbacks and integer `generate_series` | Only registered URN and signature pairs. Partial aggregation, frame bounds, options and return types are checked per function |

For a reproducible check, run `uv run scripts/duckdb-plan.py` after the
default build. Use `--extension PATH` to test a separate LLVM build.
`loom_scan` and the scalar UDF keep their narrower input contracts.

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
| [loom.physical.v1.Kernel](../crates/loom-ir-core/physical.proto) | Input windows, scratch and output capabilities, a budget and bounded statements | `Bindings` for file scans |
| [loom.physical.v1.IndexedScan](../crates/loom-ir-core/physical.proto) | Ordered input files, fields and groups of column spans, including nulls, split vectors and FSST | `Bindings` for each input |
| [loom.scan.v1.FixedWidthScan](../crates/loom-substrait-scan/scan.proto) | Contiguous offsets and dimensions | Internal file length and digest |
| [loom.scan.v1.DecodeScan](../crates/loom-substrait-scan/scan.proto) | Two verified integer programs for the first and subsequent values | Internal file length and digest |

Kernel reads are relative to their declared input window. Builder order
determines column order. A leading `output_` on a builder ID is removed
from the public column name. The declared nullability applies to every
batch, even when no observed value is null. List dimensions for indexed
and contiguous reads live in the extension, with a required list element
in the Substrait schema.

The standalone scan validates its shape and types. It rejects additional roots,
filters, schema disagreement, unsupported enhancements and unknown operations.
Each consumer needs an implementation of the chosen extension. A generic
Substrait parser alone can inspect the envelope.

## Bind a Kernel or IndexedScan to files

1. Serialize the unbound Plan in deterministic field order using the pinned
   schema. Include the producer and the one read type URL. Omit the
   enhancement entirely. The Rust reference emits the canonical bytes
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
target/release/loom convert assets/quickstart.ron target/example.substrait
target/release/loom verify-l2core target/example.substrait
target/release/loom sidecar generate orders.parquet
```

For a standalone Kernel, the host provides authorized inputs at execution.
For a file scan, regenerate bindings from the original data. Old L2IR,
LIX1 and length-prefixed sidecars require regeneration. The CLI retains
RON as local source syntax. The [formal checks](../contrib/kloom/docs/SEMANTICS.md)
cover modeled execution and compare the lowered programs against Lean and K.
The Protobuf parser, lowering implementation and LLVM compiler remain
outside those proofs.
