---
status: complete
---

# SafeTensors with an existing LIX1 consumer

- 21394f7 adds an offline CLI adapter for rank-one and rank-two fixed-width numeric tensors. Mixed checkpoints support a single named selection.
- c31dfca adds an SDK comparison to CI and a local MiniLM nearest-neighbor test.
- 1ce556e records the [model revision, procedure and SQL results](../../../docs/duckdb-safetensors.md).

The stock DuckDB v1.5.3 CLI rejected the checkpoint. The unmodified extension and a 380-byte sidecar read 30,522 vectors, matching all 11,720,448 float32 values and the NumPy top five for paris. The seven-process median was 107.49 ms with warm file cache. Binding checks the entire file.

Local checks passed for the new adapter, malformed inputs, the nine-file version matrix, Lance snapshots, FSST, Clippy, Ruff and actionlint. Model files stayed in the ignored local tools directory.
