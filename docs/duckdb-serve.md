# Serve a Loom scalar function from DuckDB

A DuckDB connection can publish a verified `BIGINT → BIGINT` function to
local HTTP clients. Registration normalizes the same [Substrait ExtendedExpression subset](duckdb-udf.md)
as `loom_apply` to L2S1 and compiles it through the `LOOM_L2S1_JIT` backend.
HTTP requests reuse the published JIT plan directly on DuckDB vectors. They
never open a database connection, prepare SQL or reread the program.

## Try the four SQL calls

From the repository root, build with Rust, CMake, a C++17 compiler and LLVM 22.
Start an interactive DuckDB v1.5.3 session and leave it open. Use a trusted
extension binary when enabling unsigned extension loading.

```sh
cmake -S contrib/duckdb-ext -B target/udf-jit -DCMAKE_BUILD_TYPE=Release \
  -DLOOM_UDF_JIT=ON -DLOOM_LLVM_CONFIG="$(command -v llvm-config)"
cmake --build target/udf-jit --parallel 2
duckdb -no-init -unsigned -line
```

```sql
LOAD 'target/udf-jit/loom.duckdb_extension';
CALL loom_register('score', 'assets/udf/clip.substrait');
CALL loom_serve('127.0.0.1', 8080);
CALL loom_services();
```

Use port 0 to let the OS choose an available port. The start call returns
the URL and a fresh 64-character bearer token. Keep the token private.
In a second terminal set `LOOM_TOKEN` to that token and use the returned port.

```sh
curl -sS http://127.0.0.1:8080/v1/invoke/score \
  -H "Authorization: Bearer $LOOM_TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{"values":[-5,3,100,null]}'
```

The program computes `min(max(3*x+7,0),100)` with signed overflow checks.

```json
{"results":[0,16,100,null]}
```

Return to the same DuckDB session to check the successful request count
and shut down the listener.

```sql
CALL loom_services();
CALL loom_stop();
```

| name | backend | running | port | calls |
| --- | --- | --- | ---: | ---: |
| score | LOOM_L2S1_JIT | true | 8080 | 1 |

A build without `LOOM_UDF_JIT` rejects `loom_register` and `loom_serve` with
`backend_unavailable: LOOM_L2S1_JIT is required`. It cannot publish an HTTP
invoke route or execute a scalar vector loop.

## Ownership and limits

- Each connection owns at most 32 names and one IPv4 loopback listener.
  Names are case sensitive and contain 1–64 ASCII letters, digits or
  underscores. Duplicate registration fails. Registration verifies a local
  file once and pins that version. Replacing it on disk has no effect.
- The trusted SQL session can add functions while the server runs. All
  holders of the current token can invoke all registered functions,
  including future registrations. The protocol accepts only a function
  name and a JSON object with one `values` array. It has no SQL, IR upload,
  file path, administration or table access interface.
- The HTTP worker processes one request per connection, serially. The
  deadline is two seconds for network handling. A synchronous batch
  already executing finishes before shutdown. The body limit is 32 KiB
  and a batch contains 1–1,024 nullable signed 64-bit integers. Use a
  client that preserves 64-bit JSON integers.
- Missing or incorrect credentials return 401, unknown functions 404,
  invalid batches 400, oversized bodies 413 and arithmetic overflow 422.
  Overflow aborts the whole batch. `calls` counts successful batch
  executions, including all-NULL batches.
- `loom_stop()` closes the listener and joins the worker. It returns
  `false` when already stopped. Restarting retains registrations and counts
  and replaces the token. Closing the SQL connection drops everything.
  Disabling external access prevents new registrations and starts. Use
  `loom_stop()` to revoke an existing listener. These connection-local
  actions take effect on execution and are independent of SQL rollback.
- This MVP serves numeric functions on a trusted machine. It has no TLS,
  per-client grants, persistent registry or model inference endpoint.

## Reproduce the local checks

```sh
python3 scripts/duckdb-serve.py
# After building target/udf-jit as described above
python3 scripts/duckdb-serve.py --jit --samples 100
```

The default run checks no-JIT `backend_unavailable` errors. The JIT run starts
a real DuckDB CLI process, authenticates over HTTP, checks results and error
paths, registers a second function while serving, stops with an incomplete
request, restarts on the same port, then drops the owning connection without
exiting the process. Both modes accept `--extension PATH` for an independent
build. The runner defaults to an OS-assigned port. Optional timings include
Python, JSON, loopback TCP connection setup and the HTTP response for four values.
