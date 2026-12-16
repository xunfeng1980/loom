---
status: complete
---

# One-shot Docker sensor trial

Implemented the [sandbox](../../../sandbox/README.md) in a111a25 and added
broker tests and replay instructions in 325b942. The host owns the input
snapshot, authorization and release decision. One isolated process receives
eight bytes and a verified binary IR program. It can reply with one status
or failure code. The CLI still defaults to local execution.

Tested with Docker Desktop engine 29.9.3 on Linux ARM64. The scratch worker
image was 2,021,168 bytes. All 25 replays in each mode matched, including
hashes, audit counters and independent receiver records, excluding wall time.
Fifteen cases rejected before reading the sensor, one had a short input and
nine used the worker. Three of those nine were rejected before sending.
Four POSTs succeeded and two got the intended 307 and 503 responses.

The separate probe confirmed a read-only root, non-root UID, zero effective
capabilities, no host file or Docker socket, no external routes and denied
file and socket operations after installing seccomp. Docker Desktop had
dormant tunnel devices. The probe checks flags and reachability. The host
tests also exercised invalid IPC, failure to start, timeout and exit status.
The full verifier script, core invariants, strict host and ARM64 worker
Clippy checks, Rust formatting for the new modules and Ruff passed.
The L2IR codec test fixtures were cleaned up for Clippy in 554cb57.

For a local timing sample, alternate two CLI invocations on the same
42 and -7 fixture with a loopback HTTP 204 response, reversing order each
round. Discard one warmup pair. In 20 measured pairs, median end-to-end
times were 140.1 ms local and 270.5 ms isolated. Median worker call time
was 119.5 ms including startup, transport and teardown. All 42 requests
delivered exactly one ALERT each. Timings depend on the local Docker host.

This is software isolation with a trusted host and one fixed workflow.
There is no hardware attestation or general protection for agents holding
their own host credentials.
