# Run new compressed streams with a frozen DuckDB extension

1. Preserve the existing extension as a negative control. Add a bounded Substrait extension for single-column integer streams, verification, and LLVM lowering. No codec names or dispatch in the consumer.
2. Freeze one release binary before producing the new plans. Use independent Python protobufs to test signed deltas and different operations on identical bytes, across vector boundaries and on invalid inputs.
3. Check the old binary, rerun regression tests, document the compatibility boundary and results. Keep unrelated scalar UDF edits out of these commits.
