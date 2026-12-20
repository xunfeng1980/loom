# Sensor worker in Docker

The host runs `loom execute --sandbox` for the existing [three-step
plan](../assets/sensor-report/README.md). The agent supplies `task.json` and a sibling
`detect.plan` canonical Substrait L2S1 plan. Only the trusted launcher chooses the
policy, Docker environment, local image and CLI arguments. The default
`execute` mode remains local.

## Build and run the worker

Use a local Linux Docker engine and the repository Rust toolchain.
Run these commands from the repository root. For an AMD64
engine substitute `x86_64-unknown-linux-musl` in the first command.

```sh
rustup target add aarch64-unknown-linux-musl
cargo build --release --locked -p loom-cli
sandbox/build.sh
```

The build script compiles the host-side Substrait fixture generator without
default features, then uses Rust's bundled linker to cross-compile a static
portable worker and package it in the local scratch image `loom-sensor:local`.
Supply a host policy, the sensor file it grants and a listening loopback
receiver. An authorized execution sends a real POST.

```sh
target/release/loom execute --sandbox \
  --plan assets/sensor-report/task.json --policy /path/to/host/policy.json
```

## Scope and failure handling

1. The [host](../crates/loom-cli/src/report.rs) verifies the complete plan,
   fixed record layout, output shape and compute budget before opening the
   sensor. It reads a single eight-byte snapshot. Static denials and short
   inputs skip Docker.
2. The [broker](../crates/loom-cli/src/report/sandbox.rs) starts a single-use
   worker with no mounts from the project, no external network, a read-only
   root filesystem, UID 65532, no Linux capabilities and no new privileges.
   It sets limits of 128 MiB, half a CPU, 16 PIDs and five seconds for Docker.
   On a transport failure it attempts cleanup by container ID. The sandbox
   path fails closed if Docker or the local image is unavailable.
3. The [worker](../crates/loom-sensor/src/main.rs) installs an additional
   syscall allowlist before reading stdin. Failure to install it aborts the
   worker. Input is the eight-byte snapshot followed by a canonical
   Substrait L2S1 plan (up to 64 KiB) and EOF. The worker loads the plan through
   `substrait-l2core`, verifies the sensor record layout and output shape again,
   then requests portable execution without SQL/YAML parsers. The current
   portable-only worker has no JIT or host-native execution backend, so a valid
   computation returns `E` with `backend_unavailable`; the worker currently
   demonstrates validation and fail-closed isolation, not successful sensor
   computation. No host path, policy, target or credential is part of this
   protocol.
4. The broker accepts one byte followed by EOF and a successful exit.
   `O` and `A` are candidate statuses. `V`, `S` and `E` report invalid status,
   invalid output shape and execution failure (including no available backend).
   Extra bytes or any other
   response fail the task. The host recomputes the sensor rule from the same
   snapshot, checks the release policy and constructs its own POST body.
   The request budget applies to one invocation. HTTP failure can still mean
   delivery. The optional `sandbox_ms` audit field measures the whole worker
   call including Docker startup, IPC and exit.

This isolates plan validation in a trusted-host experiment. The host still
parses untrusted tasks and Substrait plans. Keep the staged directories stable, and do
not give an agent host shell or Docker access. The kernel, Docker daemon,
image and host broker are trusted. The worker has no general shell, HTTP
proxy or file API. There is no hardware attestation, protection from a
malicious host, cross-invocation replay prevention, or guarantee against
timing and omission channels.

## Generate a request with Codex

The [offline Codex trial](codex/README.md) runs the CLI and a local model
in a separate network-isolated container. Only the resulting typed request
crosses into this workflow. The agent has no access to the sensor snapshot.
