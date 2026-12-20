# L2S1 plan conformance

Copy [v1](v1/) to test another implementation of Loom's
`substrait-l2core/1` profile. It contains canonical binary Substrait 0.110.0
plans and [a JSON manifest](v1/cases.json) with anonymous input bytes, host
limits and expected outcomes. No compiler, source queries or sample generator
is needed. Expected rows are maintained independently of the producer.

The [Rust adapter](../crates/loom-cli/tests/conformance.rs) loads every plan
with `substrait_l2core::Program` and runs the execution corpus on JIT. From the
repository root:

```sh
cargo test --locked --release -p loom-cli --features jit --test conformance
```

The adapter also checks that malformed and noncanonical inputs fail during
load. Unsupported relational shapes must return `backend_unavailable`; they
must not select another executor.

## Implement a runner

1. Check manifest version 1 and profile `substrait-l2core/1`. Resolve each
   `plan` to `plans/<plan>.substrait` under the same directory. Reject each
   `invalid_plans` entry with its specified load error code.
2. Load each entry in `programs`, verify the producer and ordered column names,
   then run its cases in order with fresh input and limits. Omitted `input`
   means no anonymous buffer, while `[]` supplies an empty buffer.
3. Apply optional `max_steps`, `max_cells` and `max_bytes` overrides to the
   corresponding L2S1 step, output-cell and output-byte limits. All other
   limits retain their defaults.
4. Compare successful rows exactly, including integer, double, boolean and NULL
   values. For failures, require the named category and publish no rows:
   missing or unexpected input, incomplete rows, step/cell/byte budgets,
   checked decoder or scalar overflow, record validation and unavailable JIT
   support. Native diagnostic wording may differ between implementations.

Host grants and backend-selection tests belong to the embedding API, not this
wire/execution corpus. The [Kaitai corpus](kaitai/README.md) tests upstream KSY
compatibility separately.

## Reproduce the plan files

The [rebuild script](rebuild.sh) compiles the SQL and Kaitai sources in a fresh
directory, then creates the two malformed plans. It leaves the manifest and
checked-in fixtures untouched. Build the current CLI and compare every byte:

```sh
cargo build --locked --release -p loom-cli
work=$(mktemp -d)
sh conformance/rebuild.sh "$work/plans"
for file in conformance/v1/plans/*.substrait; do
    cmp "$file" "$work/plans/${file##*/}" || exit 1
done
```
