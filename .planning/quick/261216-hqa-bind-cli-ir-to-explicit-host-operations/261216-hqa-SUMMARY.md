---
status: complete
---

# Explicit operations and verification

The host selects stdin, file, text, hex, http-status or http-get. The IR specifies byte slices and decoding. The CLI verifies the IR, checks the host grant and known source length, then executes the selected operation. A dry run stops before input I/O. See [CLI examples](../../../README.md#run-l2core-with-the-standalone-cli).

- The status program read 200 from live HTTP and HTTPS HEAD requests to Baidu. It also read 404 from a local line. The host supplies a normalized version and status prefix for http-status.
- The integer program decoded 42 and -7 from both hexadecimal data and a local HTTP GET body. A redirect produced an error.
- A loopback listener saw no connection on dry run, invalid reads, denied grants or incompatible fixed lengths. The CLI also ran with piped RON and an empty PATH.
- Eight CLI integration tests passed along with Clippy, the full verifier script, the K cursor trace test and core invariants. Preflight cannot verify remote availability or application semantics.
