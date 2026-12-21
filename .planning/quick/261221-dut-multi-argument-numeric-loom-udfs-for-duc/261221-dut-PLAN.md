# Multi-argument Loom SQL scalars

- Expand SQL-defined scalar functions to multiple positional numeric inputs through L2S1, retaining the file and service ABI.
- Check input shape, numeric domains, authorization and batch limits. Keep strict NULL handling and checked integer overflow.
- Test DuckDB against SQL, including a small floating-point projection for model math. Distinguish kernel checks from model inference.
