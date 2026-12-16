# P0 verification work

1. Use slice-relative reads in Lean, K and Rust. Check dynamic reads over bounded loop environments and reject unsupported address expressions.
2. Model actual loop iteration, builder events and cumulative budgets in Lean. Check theorems and regression witnesses.
3. Exercise the same input across Lean, K and the production Rust verifier and interpreter. Compare status and observable trace in CI.
4. Prove source range, row offset, symbol/escape and output bounds for the indexed FSST subset. Cross-check Rust and Lean at boundaries. Run local gates and document the remaining trusted code.
