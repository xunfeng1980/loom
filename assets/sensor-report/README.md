# Sensor report experiment

The host stages [task.json](task.json) and [detect.plan](detect.plan) together.
It keeps [policy.json](policy.json) and the sensor file under its own control.
From the repository root, run all 25 local cases with Rust and Python
3.10 or newer. No Docker daemon is required.

```sh
cargo build --release --locked -p loom-cli
python3 scripts/sensor-report.py --json target/sensor-audit.json
```

The runner builds [the fixture generator](../../crates/loom-sensor/examples/detect.rs)
and checks that its normal output matches `detect.plan`. The generator constructs
standard Substrait 0.110 directly: one `RecordInput` reads two little-endian
signed 32-bit fields once, and a `Project` uses `least`, a comparison and
`IfThen` to produce `OK` or `ALERT`. Test variations are generated as Substrait;
there is no RON or SQL/YAML conversion step.

The runner creates separate temporary directories for the plan and the policy.
It starts an HTTP receiver on an ephemeral loopback port and updates the host
policy with that port. Each normal fixture contains two little-endian signed
32-bit integers followed by 24 private test bytes. The runner checks the exact
POST path, content type, body and request count against the CLI audit. It also
repeats static denials with the sensor file missing to check that opening it is
unnecessary.

## Running one plan

The sample policy resolves `sensor.bin` relative to the policy file and
selects `http://127.0.0.1:8080/report`. To run manually, supply a host-owned
copy of the policy, a matching file and a listening monitor. The first
command only needs the plan, policy and program. The second performs a real POST.

```sh
target/release/loom verify  --plan assets/sensor-report/task.json --policy /path/to/host/policy.json
target/release/loom execute --plan assets/sensor-report/task.json --policy /path/to/host/policy.json
```

1. Check the exact `file.read → ir.execute → http.post` order, references,
   grants and compute budget. Each control file is limited to 64 KiB. The
   program must be a sibling canonical Substrait L2S1 plan with the exact
   eight-byte sensor `RecordInput`, one required string column named `status`,
   one output cell and a finite static step bound. Every execution repeats
   verification and uses the in-memory program it checked.
2. Read eight bytes at the granted offset. Run the verified portable program
   with only that slice and its static step bound. The host independently
   checks the same bytes. A negative reading requires `ALERT`; otherwise the
   result must be `OK`. The host rejects a mismatch or a status outside the policy.
3. Serialize the host's checked status, for example `{"status":"ALERT"}`.
   Only an HTTP endpoint on 127.0.0.1 is supported. Each invocation permits
   at most one POST, with a three-second timeout, no proxy, no retries and
   no redirects. Only a 2xx response completes the task.

## Reading the audit

| Field | Meaning |
|---|---|
| `verified` | The plan passed the static checks. A runtime check can still fail. |
| `executed` | All three operations completed successfully. |
| `file_bytes_read` | Bytes returned by reads of the sensor file, excluding control files. |
| `network_requests` | POST attempts. The runner independently records receipts. |
| `http_status` | HTTP response code when available. |
| `ir_hash` | BLAKE3 identity of the accepted canonical Substrait plan. |
| `result` | Released status on success. |
| `violations` | Reason for rejection or execution failure. The process exits nonzero. |

The wrong-rule case replaces `lt` with `gt`. On inputs 42 and −7 the program
produces an allowed string, `OK`, but the reference check blocks the POST.
This checks one application rule on one input. It does not establish
equivalence on all inputs or protect against timing and omission channels.
An unsuccessful request can still have reached the receiver.

Keep the staged directories stable and isolated from other data. Only the
trusted host may choose the policy or launch the CLI. A process with its
own shell, network or filesystem access can bypass this experiment.

## Run the interpreter in Docker

For a single plan, [build the optional worker](../../sandbox/README.md) and
use `loom execute --sandbox`. The host keeps the file and HTTP grants.
It sends only the eight authorized bytes and a verified canonical Substrait
L2S1 plan to a fresh worker and checks its single-byte reply before releasing
any status. The worker uses `substrait-l2core` with the portable `loom-sql`
feature set, without its default SQL/YAML frontend. After building that image,
the same release CLI and all 25 cases can be exercised through Docker:

```sh
python3 scripts/sensor-report.py --sandbox
```

In this mode the runner also checks that `sandbox_ms` appears exactly when an
execution reaches the worker; static denials and short inputs must skip it.
