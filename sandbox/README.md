# Sensor interpreter in Docker

The host runs `loom execute --sandbox` for the existing [three-step
plan](../assets/sensor-report/README.md). The agent supplies `task.json` and a sibling
`detect.substrait` Kernel plan. Only the trusted launcher chooses the
policy, Docker environment, local image and CLI arguments. The default
`execute` mode remains local.

## Reproduce

Use a local Linux Docker engine, the repository Rust toolchain and Python
3.10 or newer. Run these commands from the repository root. For an AMD64
engine substitute `x86_64-unknown-linux-musl` in the first command.

```sh
rustup target add aarch64-unknown-linux-musl
cargo build --release --locked -p loom-cli
sandbox/build.sh --probe
cargo test --release --locked -p loom-cli docker_isolation -- --ignored
python3 scripts/sensor-report.py --json target/sensor-local.json
python3 scripts/sensor-report.py --sandbox --json target/sensor-sandbox.json
```

The build script cross-compiles static executables with Rust's bundled
linker and packages each in a separate scratch image. It updates local
tags `loom-sensor:local` and, with `--probe`, `loom-sensor-probe:local`.
The report runner uses a temporary sensor file and recording loopback HTTP
server. It checks the exact received path, content type, body and request
count. To use your own host policy and local receiver, run

```sh
target/release/loom execute --sandbox \
  --plan assets/sensor-report/task.json --policy /path/to/host/policy.json
```

## Scope and failure handling

1. The [host](../crates/loom-cli/src/report.rs) verifies the complete plan,
   capabilities and compute budget before opening the sensor. It reads a
   single eight-byte snapshot. Static denials and short inputs skip Docker.
2. The [broker](../crates/loom-cli/src/report/sandbox.rs) starts a single-use
   worker with no mounts from the project, no external network, a read-only
   root filesystem, UID 65532, no Linux capabilities and no new privileges.
   It sets limits of 128 MiB, half a CPU, 16 PIDs and five seconds for Docker.
   On a transport failure it attempts cleanup by container ID. The sandbox
   path fails closed if Docker or the local image is unavailable.
3. The [worker](../crates/loom-sensor/src/main.rs) installs an additional
   syscall allowlist before reading stdin. Failure to install it aborts the
   worker. Input is the eight-byte snapshot followed by a canonical
   Substrait Kernel plan (up to 256 KiB) and EOF. The worker decodes the
   plan and verifies the sensor capabilities and L2Core program again,
   then interprets the program. No host path, policy, target or credential
   is part of this protocol.
4. The broker accepts one byte followed by EOF and a successful exit.
   `O` and `A` are candidate statuses. `V`, `S` and `E` report invalid status,
   invalid output shape and interpreter failure. Extra bytes or any other
   response fail the task. The host recomputes the sensor rule from the same
   snapshot, checks the release policy and constructs its own POST body.
   The request budget applies to one invocation. HTTP failure can still mean
   delivery. The optional `sandbox_ms` audit field measures the whole worker
   call including Docker startup, IPC and exit.

The [probe](../crates/loom-sensor/examples/probe.rs) checks the container
settings and tries to open a real host file and reach a loopback listener.
It checks routing and attempts a connection to a documentation address.
After loading the worker's filter it checks for EPERM on file and socket
operations, including opening the worker itself. The separate
[broker tests](../crates/loom-cli/tests/sandbox.rs) exercise missing Docker,
false status, duplicate, trailing and empty responses without network delivery.

This isolates the interpreter in a trusted-host experiment. The host still
parses untrusted plans and IR. Keep the staged directories stable, and do
not give an agent host shell or Docker access. The kernel, Docker daemon,
image and host broker are trusted. The worker has no general shell, HTTP
proxy or file API. There is no hardware attestation, protection from a
malicious host, cross-invocation replay prevention, or guarantee against
timing and omission channels.

## Generate a request with Codex

The [offline Codex trial](codex/README.md) runs the CLI and a local model
in a separate network-isolated container. Only the resulting typed request
crosses into this workflow. The agent has no access to the sensor snapshot.
