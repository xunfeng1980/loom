# Direct Substrait UDF in DuckDB

1. Accept a bounded, typed Substrait ExtendedExpression and lower verified operations directly into the DuckDB vector/JIT plan. Preserve L2IR compatibility. Exercise positive, malformed and semantically incompatible inputs.
2. Reproduce the original clip on a real protobuf, compare vector, LLVM, L2IR and handwritten C++ over identical inputs and document correctness, cold costs and repeated warm timings.
