---
status: complete
---

# DuckDB snapshots, vectors and Lance FSST

- 6f6a2bf builds the pre-Lance extension at 576cf81 independently in CI and feeds it current L2Core sidecars for nine fixed-width files.
- dd2d09e generates indexed plans for nullable columns, binary, UTF-8, fixed-size embeddings and local Lance manifests with deletion filtering.
- 51bfc4b verifies the files, pins snapshots and returns projected Arrow windows to DuckDB. A stale head fails at bind.
- 7b4c2f8 reads per-page FSST tables and compressed row ranges from the original Lance files. The Rust decoder checks symbol lengths, codes, escapes and output bounds.
- bbdb9ad documents generation, snapshots, compatibility and limitations in the [DuckDB guide](../../../docs/duckdb-ai.md).

## Verification on macOS ARM64

- DuckDB v1.5.3 SQL smoke and interpreter suite passed with 189 Rust tests passing, zero failures and one K-only test ignored. Workspace Clippy, ABI and dependency checks, Ruff and actionlint passed.
- All nine files matched current readers at one and four threads. The frozen extension matched all nine at one thread. Legacy PyLance rejected three inputs as expected.
- The AI suite compared nullable and binary columns, 768-dimensional embeddings, multi-fragment snapshots and negative cases. For both Lance 2.1 and 2.2 it compared 33,777 FSST rows and 1,200 FullZip rows. The mixed snapshot matched 33,774 rows after three deletions and passed the text filter and vector inner product query.

Indexed plans require the current consumer and a trusted producer. Rich Lance generation uses PyLance and PyArrow offline. Unsupported layouts such as bit-packed dictionary indices still fail closed. The complete Linux release build runs in CI.
