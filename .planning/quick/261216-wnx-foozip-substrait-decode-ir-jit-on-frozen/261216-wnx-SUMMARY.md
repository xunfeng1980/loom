---
status: complete
---

# FooZip and a frozen DuckDB consumer

- `a66c083` adds a Substrait DecodeScan verifier and a bounded LLVM ORC
  kernel. The pre-upgrade SafeTensors consumer rejected the plan.
- `d3485dc` adds the [example](../../../docs/duckdb-foozip.md), independent
  Python producer, SQL checks and Linux CI step.

On DuckDB v1.5.3 and LLVM 22.1.7, the test waited until LOAD completed
before generating the compressed input and plans. One process read the
same seven bytes under three programs. The FooZip output was 100, 103,
105, 109. Subtraction and XOR gave the independently expected sequences.
All 100,003 signed values matched across vectors and partitions. Repeated
prepared sums agreed. Unknown instructions, invalid bounds, bad hashes
and overflow failed closed. The non-JIT build explicitly refused the plan.

Extension SHA-256 stayed constant within each trial. A separate source
archive of `d3485dc` excluded the in-progress scalar UDF edits. That build
matched its generated C header, passed the UDF, HTTP and SafeTensors
checks, and reproduced the stream results with frozen SHA-256
`e8e66b59417f22aa7e73fb939410aaee33ade699e352a4542bd5dfa19700419a`.
The working tree passed the DuckDB smoke suite with 219 Rust tests and
two existing skips, ABI checks, targeted Clippy, rustfmt and Ruff.

The implemented profile covers fixed byte consumption and one i32 of
carried state. Its LLVM lowering has no dedicated Lean or K proof.
