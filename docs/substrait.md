# Producing Substrait artifacts for Loom

Use binary Substrait 0.110.0 Protobuf. A file contains exactly one message.
The entry point selects the message type. There is no Loom header, length
prefix, JSON body or fallback to a retired decoder.

| Entry point | Top-level message | Required content |
| --- | --- | --- |
| `loom run`, `loom verify-l2core` | `Plan` | Unbound `Kernel` |
| `loom_scan` | `Plan` | A supported, file-bound read |
| `loom_apply`, `loom_apply_jit`, `loom_register` | `ExtendedExpression` | [One supported scalar expression](duckdb-udf.md) |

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

Loom validates the supported shape and types. It rejects additional roots,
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
