---
status: complete
---

# Standalone HTTP status example

The CLI reads text or binary L2Core, verifies the program and checks the host prefix grant before opening the data source. It runs the existing interpreter and writes JSON lines. See the [example](../../../assets/http-status.ron) and [instructions](../../../README.md#run-l2core-with-the-standalone-cli).

- Copied the release executable and example IR to an empty directory. With an empty PATH for Loom, a live Baidu HTTP/1.1 status line supplied by curl produced 200. A local test line produced 404.
- The previous binary cases matched DuckDB. A read crossing byte 12 failed verification. A widened 13-byte slice failed host authorization. Offset zero passed both checks and returned HTT, illustrating why HTTP semantics need independent validation.
- All four CLI process tests passed. The verifier script, including Lean parity, passed. The K cursor trace test passed separately with ignored tests enabled. CLI Clippy and core dependency and ABI checks passed.
