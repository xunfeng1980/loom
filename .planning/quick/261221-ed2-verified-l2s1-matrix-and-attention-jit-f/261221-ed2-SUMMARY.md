# Verified tensor projections for Qwen3.5-0.8B

- a24e026 defines seven canonical L2S1 tensor projection plans, checks shape,
  policy and budgets per invocation, and lowers each to a closed LLVM template.
- cadfc07 exposes them to DuckDB as required DOUBLE list functions.
- 8c62714 moves every matrix-vector contraction, vocabulary scoring, RMSNorm,
  SwiGLU, RoPE, convolution, full attention and delta attention to those kernels.
  The residual uses the existing Loom scalar JIT. DuckDB still owns SQL, file
  access, tokenization, state management and greedy selection. There is no
  whole-model authorization or cumulative inference budget.

Tested with LLVM 22 and DuckDB 1.5.3 on macOS ARM64. Single wall times include
prefill and generation, exclude preparation, and are not throughput estimates.

| Input | Previous | Tiled LLVM | Result |
| --- | ---: | ---: | --- |
| Five English prompt IDs, two new tokens | 23.7 s | 23.80 s | Paris. |
| Chinese chat, 17 prompt IDs, eight new tokens | 97.30 s | 92.65 s | 中国的首都是**北京**。 followed by a blank line and 北京 |

The first row-wise LLVM attempt took 26.40 s on the English input. The final
version prepares up to 32 contiguous matrix rows per call. Run prepare.py
again after upgrading. The checkpoint itself is reusable.

The independent dense NumPy reference matched all ten generated IDs. The
English trace compared 144 vectors with maximum absolute error 2.04e-14.
Chinese winning logits differed by at most 6.76e-14. The Rust suites passed
182 tests, including invalid plans, grants, budgets, malformed state and
maximum attention history. Clippy, rustfmt, workspace architecture and both
DuckDB extension builds passed. The [demo](../../../scripts/qwen35/README.md)
documents input limits and the dedicated tensor loader.
