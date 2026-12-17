# Run a decoder with the Loom CLI

From the repository root, use the [pinned Rust toolchain](../rust-toolchain.toml).
The standalone CLI runs without DuckDB or LLVM.

```sh
cargo build --release --locked -p loom-cli
target/release/loom run --ir assets/sensor-report/detect.substrait \
  --op hex 2a000000f9ffffff --allow-bytes 8
```

The [decoder](../assets/sensor-report/detect.ron) reads two little-endian
32-bit integers, `42` and `-7`. A negative reading produces `{"status":"ALERT"}`.
Try the same command with `--allow-bytes 7`. Loom rejects the eight-byte
read before running the decoder. This command only prints JSON. The
[reporting experiment](../assets/sensor-report/README.md) adds a host policy
and a loopback HTTP receiver.

Use [`loom compile` and `loom run`](program-distribution.md) to ship a reusable query to an ARM64 Linux device without a SQL parser. On a development host, [compare the same plan](program-distribution.md#choose-an-executor-on-the-development-machine) with `--backend interp|jit|duckdb`. The [native vector example](program-distribution.md#run-fixed-records-on-native-backends) uses `--backend duckdb-native`.

Use [`loom compile analyze.sql --schema sensor.ksy -o analyze.substrait`](kaitai.md) to package a Kaitai reader and SQL together.
Use [`loom run --input -`](program-distribution.md#stream-files-and-pipes)
for stdin or `--stream` for incremental file reads. The interpreter can
publish JSON results before EOF with `--window-rows N`. The default
`--output-format legacy` preserves the original JSON lines. Streaming callers
can opt into `--output-format windows-v1` for versioned `window`, `end` and
`error` NDJSON events with source-row ranges and an explicit terminal state.
See the [window output contract](program-distribution.md#window-event-output).

Use [`loom inspect`](program-distribution.md#check-host-permissions-and-data-errors)
on the host or device to list supported backends and input limits along
with functions, grants, possible errors and nullable fields. The host can
restrict `loom run` with `--allow`,
`--allow-functions`, `--on-error reject` and `--reject-nullable`.

## Choose an input

`--ir` selects an unbound Substrait Kernel. The host chooses an operation
and grants access to the first N input bytes with `--allow-bytes N`.

| `--op` | Bytes available to the program |
| --- | --- |
| `stdin` (default) or `file PATH` | Raw bytes from stdin or a file |
| `text STRING` or `hex HEX` | UTF-8 text or decoded hexadecimal bytes |
| `http-status URL` | HEAD response version and status normalized to 12 bytes, e.g. `HTTP/1.1 404` |
| `http-get URL` | GET response body for 2xx responses. Other statuses fail. |

## Write and verify a program

Use RON for local editing and `convert` to produce a [Substrait plan](substrait.md).
This example reads three bytes starting at offset 9 and prints `{"status_code":"404"}`.

```sh
target/release/loom convert assets/http-status.ron target/http-status.substrait
target/release/loom verify-l2core target/http-status.substrait
target/release/loom run --ir target/http-status.substrait \
  --op text 'HTTP/1.1 404 Not Found' --allow-bytes 12
```

The CLI also accepts RON directly. The [integer example](../assets/int32-pair.ron)
emits two JSON lines, `{"value":42}` and `{"value":-7}`.

```sh
target/release/loom run --ir assets/int32-pair.ron --op hex 2a000000f9ffffff --allow-bytes 8
```

Pass `--ir -` to read the plan from stdin while another operation supplies
data. Add `--dry-run` to check the program, grant and any known input length.
It reports the hash and required prefix without opening the data file or
sending a request.

```sh
target/release/loom run --ir - --op http-status https://example.com/ \
  --allow-bytes 12 --dry-run < target/http-status.substrait
```

## Check a relational plan

```sh
target/release/loom verify-plan assets/plans/orders.substrait --table orders --table customers
```

Add `--input FILE` for a file-backed plan or `--root N` for another result.
The default checks the graph, backend support and requested grants offline.
To isolate a decision, use [`--stage validate`, `--stage capabilities` or
`--stage authorize`](substrait.md#check-each-stage-separately). An opaque
extension can pass an envelope check. Its semantics remain unchecked and
execution is blocked. [Execute a supported plan in DuckDB](substrait.md#run-a-complete-query-plan)
to check live sources.

## Host responsibilities

Choose the input source and grant independently of the plan. An in-bounds
read at offset 0 would return `HTT` instead of a status code. Validate the
meaning of the result separately.

HTTP(S) requests have a ten-second timeout and never follow redirects. The
grant limits bytes visible to the decoder. Network traffic may exceed that
limit. The host controls process isolation and resource quotas.
