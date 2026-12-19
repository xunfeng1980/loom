# Rattle versus Loom visual explainer

Create a self-contained Chinese HTML document explaining Rattle in plain
language and comparing it with Loom. Cover the compiler/proof pipeline, the
roles of MIR/AnTT/x86-model, backends and trust boundaries, then compare with
Loom's Substrait, physical extensions, LLVM JIT and DuckDB native fallback.
Use Rattle 3237c149 and Loom dbc84e2. Emphasize research-preview and proof
boundaries, what Loom can learn, and why Rattle is not an execution-provider
backend to transplant directly.
