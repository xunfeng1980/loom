# Loopback compute node

`loom submit` sends one canonical L2S1 Protobuf plan to a local Unix host.
The host grants each bearer specific datasets, reviewed plans, modes and limits. The response has the same
JSON `columns` and `rows` as `loom run`. This example uses a streaming global
aggregate over the included sensor sample.

The [shared host](../crates/loom-host) owns immutable policy snapshots, plan
verification and per-request worker limits. The HTTP node authenticates each
bearer, selects a dataset grant and passes the submitted bytes to that grant.
The [MCP adapter](../contrib/mcp-server/README.md) instead selects a principal at
launch and pins reviewed plan bytes. The two transports share the host library
and do not depend on one another.

## Run from the workspace root

Use the LLVM 22 build environment described in [runtime.md](runtime.md).
In a shell with an unused loopback port, run

```sh
cargo build --release --locked -p loom-cli -p loom-compute-node --features loom-cli/jit
cargo build --release --locked -p loom-runner --features jit
bin="${CARGO_TARGET_DIR:-target}/release"
tmp=$(mktemp -d)
export LOOM_NODE_TOKEN=$(openssl rand -hex 32)
printf '%s\n' 'SELECT count(*), sum(temperature) FROM sensor WHERE temperature >= 20' > "$tmp/query.sql"
"$bin/loom" compile "$tmp/query.sql" --schema assets/program-distribution/kaitai/variable.ksy -o "$tmp/plan.substrait"
python3 - "$bin" "$tmp/node.json" <<'PY'
import json, pathlib, subprocess, sys
runtime = pathlib.Path(sys.argv[1], "loom-runtime").resolve()
plan = pathlib.Path(sys.argv[2]).resolve().with_name("plan.substrait")
review = json.loads(subprocess.check_output([runtime, "inspect", plan]))
policy = {
    "listen": "127.0.0.1:8971",
    "runtime": str(runtime),
    "principals": [{"token_env": "LOOM_NODE_TOKEN", "datasets": ["sensor"]}],
    "timeout_ms": 10000, "max_steps": 1000000, "max_cells": 1000,
    "max_bytes": 1048576, "max_response_bytes": 1048576,
    "datasets": [{
        "id": "sensor",
        "plans": [{"hash": review["hash"], "path": str(plan)}],
        "path": str(pathlib.Path("assets/program-distribution/kaitai/variable.bin").resolve()),
        "max_input_bytes": 1048576,
        "stream": {"chunk_bytes": 4096, "max_record_bytes": 35}
    }]
}
pathlib.Path(sys.argv[2]).write_text(json.dumps(policy))
PY
"$bin/loom-compute-node" --config "$tmp/node.json" &
node_pid=$!
```

After the node prints its endpoint, use the same shell to submit the plan.
The expected row is `[3,201]`.

```sh
"$bin/loom" submit "$tmp/plan.substrait" --endpoint http://127.0.0.1:8971 --dataset sensor
kill "$node_pid"
unset LOOM_NODE_TOKEN
```

## Host policy

- Bind only to `127.0.0.1`. Port zero selects an ephemeral port. The client
  accepts a literal IPv4 loopback endpoint and disables proxies and redirects.
  `LOOM_NODE_TOKEN` must contain 32 to 128 visible ASCII characters. Use a
  fresh random secret, keep it out of arguments and restart to rotate it.
  Each principal names a distinct environment variable and a nonempty list
  of dataset IDs. The node rejects missing or duplicate secrets, duplicate
  names and unknown dataset references at startup. The CLI sends the value of
  its own `LOOM_NODE_TOKEN`. Give each caller only their assigned secret.
- Each dataset must grant one or more exact BLAKE3 hashes (64 lowercase hex
  digits). Review the plan and its outputs before pinning the `hash` from
  `loom-runtime inspect`. The example generates the plan in a trusted shell.
  A digest identifies bytes and cannot authenticate the author or guarantee
  a safe release. All principals granted a dataset can receive every result
  row from any of its pinned plans. For different release scopes, use distinct
  IDs with separate plan lists. A request for another ID or different bytes
  is rejected before starting a runtime worker.
- HTTP ignores the optional plan `path` and runs the submitted bytes.
  The [MCP host](../contrib/mcp-server/README.md#pinned-l2s1-plans) requires
  absolute plan paths for the selected principal. It snapshots and inspects
  those bytes at startup. Restart to change grants on either transport.
- **Migration for trusted local demos only.** Older configs with neither
  `principals` nor plan pins require
  `loom-compute-node --config OLD.json --legacy-all-datasets`. This explicitly
  grants `LOOM_NODE_TOKEN` all datasets and arbitrary runtime-supported plans,
  including raw reads. Scoped configurations reject the flag. MCP has no
  compatibility mode for these grants.
- Supply a trusted absolute runtime path and a unique 1–64 character ASCII
  dataset ID made of letters, digits, underscores and hyphens. Protect the
  runtime, configuration, dataset files, parent directories and symlink targets
  from untrusted writers. Grants refer to paths. Content may change between
  requests. Only the runtime opens a dataset, after fresh plan validation,
  anonymous input binding and JIT preflight. There are no named table,
  LocalFiles or indexed grants.
- Omit `stream` for buffered execution with at most 64 MiB of input. With
  `stream`, select only supported global record aggregates and configure
  `chunk_bytes` (up to 1 MiB), `max_record_bytes` (up to 64 MiB) and
  `max_input_bytes` (up to 1 TiB). Unsupported streaming fails without
  retrying. Runtime checks can impose tighter limits.
- All limits are positive. The host caps `max_steps` at 2^50, `max_cells` at
  2^24, `max_bytes` at 64 MiB of logical output, `max_response_bytes` at
  16 MiB of serialized runtime output and `timeout_ms` at 300,000. Optional
  `max_scratch_bytes` sets the runtime scratch budget. Datasets may further
  restrict execution via `allow_capabilities` and `allow_functions`, using the
  same comma-separated strings as `loom-runtime run`. Omission uses runtime
  defaults. An empty string denies all entries in that category. For example,
  `"allow_capabilities":"decode","allow_functions":""` permits decoding
  without additional function grants.
- Each request gets a new subprocess with a cleared environment and private
  temporary files. The worker sets hard limits on CPU time (rounded up to
  seconds), file size (response budget), file descriptors (64) and core dumps
  (disabled). Linux also limits address space to 2 GiB. There is no equivalent
  enforced memory cap here on macOS. The supervisor kills and reaps a worker
  past its wall deadline and releases output only after successful exit.
- The node serves one request at a time, with five seconds each for request
  and response I/O. This is a local prototype using plaintext HTTP. Only use
  a trusted local endpoint. Native execution shares the host account's OS
  privileges. Use an isolated, low-privilege account and an external sandbox
  for stronger isolation. There is no TLS, remote deployment mode, per-user
  quota, or protection against a local client repeatedly occupying the node.

## HTTP interface and tests

Send HTTP/1.1 `POST /v1/datasets/ID/execute` with
`Authorization: Bearer TOKEN`, `Content-Type: application/x-protobuf` and
`Content-Length` for 1–65,536 raw bytes. Headers fit in 8 KiB and 32 fields.
Each connection closes after one response. Malformed framing, transfer
encoding and content encoding are rejected. There are no client options to
set file paths, backend or limits.

Success returns 200. Errors have empty bodies. Expect 401 for a bad token,
403 for a denied dataset or plan, 413 for an oversized plan, 422 for runtime rejection
or worker failure and 504 for the execution deadline. Worker diagnostics
stay off the wire.

Run `python3 scripts/compute-pushdown.py` for a self-contained 8 MB test.
Add `--ten-gb` on a sparse filesystem to scan 2.5 billion four-byte records
over a logical 10 GB extent. This checks plan and response sizes and the
aggregate result. Sparse reads cannot measure physical disk throughput.

Run the end-to-end tests after building the executables above. These include
buffered and streaming results, fresh binding, denial, ambiguous framing,
budget exhaustion, deadline enforcement and recovery.

```sh
LOOM_RUNTIME="$(cd "$bin" && pwd)/loom-runtime" \
  cargo test --release --locked -p loom-cli --features jit --test submit -- --include-ignored
```
