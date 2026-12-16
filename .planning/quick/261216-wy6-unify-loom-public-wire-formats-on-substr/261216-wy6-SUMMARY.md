---
status: complete
---

# Unified Substrait interchange

- `bf25be7` retired custom scalar artifacts and kept the checked internal steps.
- `17a726d` replaced both legacy serializers and the binary overlay with typed
  extension tables and an input binding enhancement. Automatically discovered
  files use `.substrait`. The CLI accepts RON as local source. Distributed
  programs use Protobuf. The internal verifier and execution backends remain.
- `e8f30fe` limits the MCP order reader to the two host-selected DuckDB paths.
  Querying with only one path authorized was rejected.

## Local checks

DuckDB v1.5.3 on macOS ARM64 passed the CLI, interpreter, LLVM UDF, HTTP
and FooZip regressions. The workspace interpreter suite passed 224 tests
and skipped two. The K job separately ran the ignored cursor test. The
Docker isolation test was not run. Workspace Clippy with warnings denied
and the dependency, allocator and ABI checks passed.

- The [file matrix](../../../docs/duckdb-file-versions.md) passed all
  nine files at one and four threads. The separately built consumer used
  `17a726d`, the initial baseline for this breaking change. Old L2IR,
  LIX1 and scalar fixtures were rejected even with the new suffix.
- An independent Python producer emitted a Kernel with an input slice at
  byte 2. DuckDB returned 42 and rejected a replaced plan identity.
  Snapshot selection, deletion masks, split vectors and FSST passed.
- Both MiniLM plans matched all 11,720,448 values and the top five neighbors.
  FooZip matched 100,003 values without changing the loaded extension.
- Lean and K shared 17 cases lowered from Substrait. The Lean schema theorem
  depends on agreement between decoded declarations and the modeled builders.
  No proof of the Protobuf parser, lowering code or machine code is claimed.
- The sensor suite passed 25 cases. MCP passed seven unit tests and 26 order
  cases using both Parquet and Lance. No remote CI or deployment was performed.
