# SIMD and matrix precision proof

- Use explicit LLVM vectors in bounded matrix-vector projections, preserving FP64 reduction order.
- Add separately authorized FP32 and BF16-input/FP32-accumulation variants. Keep existing input checks and other operators unchanged.
- Check tails, rounding, generated code, and real DuckDB demo output without adding an inference engine or changing caching.
