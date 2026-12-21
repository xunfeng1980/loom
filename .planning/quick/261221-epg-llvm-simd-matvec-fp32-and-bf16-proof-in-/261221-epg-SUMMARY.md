# Matrix SIMD and precision proof

13d845d adds two-row SIMD for ordered FP64, four-lane FP32 and BF16-rounded
operands with FP32 accumulation. 36b4932 exposes two explicit FLOAT list
functions and LOOM_MATVEC in the [DuckDB demo](../../../scripts/qwen35/README.md).
The precision choice applies to projections and logits. Storage, other
operators, the SQL schedule and the weight cache policy are unchanged.

On Apple M1, LLVM 22 llc emitted two-lane FP64 and four-lane FP32 vector
multiply and add instructions. BF16 uses ties-to-even rounding in registers.
The QKV test timed the 6144 by 1024 layer-zero matrix in a DuckDB FLOAT
temporary table with the token-zero embedding and four threads. Medians are
from 13 interleaved samples per mode after warm-up, with millisecond resolution.

| Matrix mode | QKV median | Full SQL run |
| --- | ---: | ---: |
| FP64 | 9 ms | 24.577 s |
| FP32 | 6 ms | 23.223 s |
| BF16 inputs, FP32 sum | 7 ms | 23.317 s |

Each full run used the same five English token IDs, read the Parquet files and
generated 11751 and 13. Single end-to-end timings are illustrative. Matching
two tokens does not establish model-wide numerical parity. The separate FP64
oracle matched 144 vectors within 2.04e-14 maximum absolute error.

184 Rust tests passed across runtime, JIT and DuckDB, including scalar reference
checks on SIMD tails, ties, wrong grants and limits. DuckDB JIT tests, Clippy,
rustfmt and the architecture checks passed.
