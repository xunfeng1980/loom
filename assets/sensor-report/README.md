# Sensor report experiment

The host stages [task.json](task.json) and [detect.plan](detect.plan) together.
It keeps [policy.json](policy.json) and the sensor file under its own control.
From the repository root, run all 25 local cases with Rust and Python
3.10 or newer. No Docker daemon is required.

```sh
python3 scripts/sensor-report.py --json target/sensor-audit.json
```

The runner builds the standalone `loom-sensor` example without JIT. Its
25 cases exercise static rejection, read bounds and failed execution. Even a
valid plan reports `ir_execution` with this build, so no POST is sent.
The main `loom` CLI has no sensor task or reporting commands.

The runner also builds [the fixture generator](../../examples/sensor/examples/detect.rs)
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
command only needs the plan, policy and program. The second attempts a POST only when the host can execute and approve the result.

```sh
target/release/loom-sensor verify  --plan assets/sensor-report/task.json --policy /path/to/host/policy.json
target/release/loom-sensor execute --plan assets/sensor-report/task.json --policy /path/to/host/policy.json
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

The wrong-rule case replaces `lt` with `gt`. On inputs 42 and −7 it requests an allowed string, `OK`. When execution succeeds, the reference check would block the POST.
This checks one application rule on one input. It does not establish
equivalence on all inputs or protect against timing and omission channels.
An unsuccessful request can still have reached the receiver.

Keep the staged directories stable and isolated from other data. Only the
trusted host may choose the policy or launch the CLI. A process with its
own shell, network or filesystem access can bypass this experiment.
