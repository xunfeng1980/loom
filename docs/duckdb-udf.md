# DuckDB scalar functions with Loom JIT

`loom_apply(ir_path, x)` applies a verified expression to one `BIGINT` column.
Change the IR to change the computation without rebuilding the extension.
The column can come from a table, a SQL expression, or a scan.

## Define a function in SQL

Build the extension with LLVM using the [instructions below](#run-a-file-expression).
Load it first in the DuckDB CLI, then submit the definition in the same session.

```sql
LOAD 'target/udf-jit/loom.duckdb_extension';

CREATE FUNCTION score(x BIGINT)
AS least(100, greatest(0, x * 3 + 7))
USING LOOM;

SELECT x, score(x) AS result
FROM (VALUES (-5::BIGINT), (3), (100), (NULL)) AS t(x);
```

The definition returns `score` and `LOOM_L2S1_JIT`. The four results are
`0, 16, 100, NULL`. Run the [complete demo](../scripts/duckdb-create-function.sql)
from the repository root to compare ten million rows with a strict SQL baseline.

```sh
.tools/duckdb -no-init -unsigned -bail < scripts/duckdb-create-function.sql
```

The [parser extension](../contrib/duckdb-ext/loom_udf_sql.cpp) recognizes
`USING LOOM`. DuckDB parses the declaration and expression. The adapter accepts
1 to 16 named arguments of one type (`BIGINT`, `FLOAT` or `DOUBLE`). Numeric
literals use that type. The adapter builds one in-memory L2S1 projection for the
shared authorized scalar JIT. There is no plan file, Python process or SQL fallback.

- Numeric operations include `+`, `-`, `*`, `least` and `greatest`.
- BIGINT also accepts `CASE WHEN ... THEN ... ELSE ... END`. Conditions can
  compare BIGINT expressions with `=`, `<>`, `<`, `<=`, `>` and `>=` and combine
  comparisons with `AND` and `OR`. The adapter emits Substrait IfThen. Each
  arithmetic operation and comparison must depend on an argument. Each
  CASE, comparison, arithmetic operation and binary connective counts toward
  the 16-operation limit. The private bridge also limits input to 4096 bytes.
  An unselected arm cannot raise an arithmetic overflow at execution time.
- The return type matches the arguments. A NULL in any position yields NULL without running
  the body, matching `loom_apply`. DuckDB's bare `greatest(0, NULL)` returns
  zero, so the differential test uses an explicit NULL guard. Overflow aborts
  the query even if a later operation would clip the result. Floating inputs and
  intermediate results must be finite. File and service expressions retain
  the single BIGINT interface.
- This demo registers a scalar function in the current temporary catalog.
  Duplicate names, unsupported bodies and missing JIT support are errors.
  Rollback undoes registration. Close the connection to discard the definition.
  DuckDB 1.5.3 treats `DROP FUNCTION` as a macro drop. Replacing, dropping or
  persisting these scalar definitions is outside the demo.

## Offline TCP replay

Run the [single-connection trace](../scripts/duckdb-tcp.sql) with the JIT build.

```sh
.tools/duckdb -no-init -unsigned -bail < scripts/duckdb-tcp.sql
```

Loom compiles the two numeric functions for big-endian sequence and ACK fields
and sequence advancement. DuckDB handles the fixed header layout, wraparound,
recursive state transitions and assertions. The trace checks a handshake,
loss, a gap, scripted retries, a duplicate, stale ACKs and both endpoints
closing after a simulated TIME_WAIT expiry. Expect one `Hello Loom` and `PASS`.

This is a synthetic replay with fixed 20-byte headers and one-way payloads.
It opens no sockets and omits checksums, timers, reordering buffers and
general wraparound ordering. The state machine itself runs in DuckDB SQL.

## Live loopback with a Python client

The [standalone variant](transitions.md#run-the-tcp-example) compiles these rules into one L2S1 plan and runs without DuckDB. The commands below use DuckDB for orchestration.

Build the JIT extension as above. Start the [server](../scripts/tcp/server.py)
from the repository root with DuckDB 1.5.3 and the [client](../scripts/tcp/client.py)
in another terminal. The client uses only the Python standard library.

```sh
# Terminal 1
uv run --with duckdb==1.5.3 python scripts/tcp/server.py

# Terminal 2
python3 scripts/tcp/client.py 'Hello Loom'
```

The two processes exchange simplified TCP segments inside UDP datagrams on
127.0.0.1:18080. Both accept `--port`. The 20-byte inner header uses fixed
ports 50000 and 8080. This lets the client control SYN, sequence numbers and FIN
without raw sockets. A regular TCP client cannot speak this protocol.

The server binds each packet as a BLOB to [step.sql](../scripts/tcp/step.sql).
DuckDB unpacks the fixed header, passes numeric values to the [Loom SQL
rules](../scripts/tcp/rules.sql), slices the payload and records each step.
The rules classify the segment, check ports and sequence numbers, choose the
event and next state, and compute both counters, reply flags and echo length.
They use the [shared numeric functions](../scripts/tcp/fields.sql).

```sql
-- State codes 0..4 represent LISTEN, SYN_RCVD, ESTABLISHED, LAST_ACK and CLOSED.
CREATE FUNCTION tcp_phase(st BIGINT, ev BIGINT) AS CASE
    WHEN ev=2 THEN 1 WHEN ev=5 THEN 2 WHEN ev=7 THEN 3 WHEN ev=8 THEN 4
    ELSE st END USING LOOM;
```

Each rule is independently validated, authorized and executed by the L2S1
scalar JIT. Their composition, session history and I/O remain host-controlled.
Python handles socket I/O, reply packing, peer binding and limits.

Expect `Echo: Hello Loom` on the client and `CLOSE CLOSED 112 512` on the server.
The client combines its echo ACK with FIN. The server replies with ACK and FIN
immediately and exits on the final ACK.

Restart the server for each session. Try `python3 scripts/tcp/client.py --probe`
for a repeated SYN, invalid ACKs, a gap, sequence wrap and a duplicate payload.
This is a single-peer demonstration limited to 64 datagrams, 60 seconds and
1024 payload bytes per segment. It omits checksums, automatic loss recovery,
congestion control and TIME_WAIT. Run both processes and check the server
trace, echo and payload limit automatically with

```sh
uv run --with duckdb==1.5.3 python scripts/tcp/test_loopback.py -v
```

## Multiple inputs and a Qwen3.5 projection

```sql
CREATE FUNCTION affine(x FLOAT, w FLOAT, b FLOAT)
AS x * w + b USING LOOM;

SELECT affine(2, 1.5, 3);  -- 6.0
```

[Small attention example](../scripts/duckdb-attention.sql) uses an eight-input
dot product, SQL softmax and weighted values. Run it after loading Loom.

For end-to-end inference, the [Qwen3.5-0.8B text demo](../scripts/qwen35/README.md)
runs SQL tokenization, all 24 text blocks and greedy decoding. After one-time
weight preparation, run `sh scripts/qwen35/run.sh --text 'The capital of France is'`.
The two generated tokens decode to ` Paris.`.

The smaller [Qwen3.5 projection example](../scripts/duckdb-qwen35.sql) reads three BF16 slices
from a pinned [Qwen3.5-0.8B checkpoint](https://huggingface.co/Qwen/Qwen3.5-0.8B/tree/2fc06364715b967f1860aea9cf38778875588b17).
From the repository root with the JIT extension built, run

```sh
sh scripts/fetch-qwen35-slices.sh
.tools/duckdb -no-init -unsigned -bail < scripts/duckdb-qwen35.sql
```

The download is 36 KiB. DuckDB checks SHA-256, decodes BF16, computes the
inverse RMS and reduces products. Loom JIT scales token 0's 1024 embedding
values and multiplies them by the first layer's `linear_attn.in_proj_a`
weights. The result is 16 projection values. We use DOUBLE for the calculation
and skip BF16 rounding between operations. The remaining attention and model
layers and token generation are outside this example.

For an independent check after fetching the slices, run
`python3 scripts/duckdb-udf.py --jit --qwen35` with the test dependencies
below. Python is only used for testing.

## Run a file expression

From the repository root, with DuckDB CLI v1.5.3 on PATH, Rust, CMake,
a C++17 compiler, LLVM 22 development headers and shared libLLVM, Python 3.10+
and either `uv` or `substrait-protobuf==0.110.0`, run the following commands.
Select `llvm-config` from the LLVM 22 installation.

```sh
cmake -S contrib/duckdb-ext -B target/udf-jit -DCMAKE_BUILD_TYPE=Release \
  -DLOOM_UDF_JIT=ON -DLOOM_LLVM_CONFIG="$(command -v llvm-config)"
cmake --build target/udf-jit --parallel 2
python3 scripts/duckdb-udf.py --jit
duckdb -no-init -unsigned -bail
```

On Apple Silicon with Homebrew, use
`-DLOOM_LLVM_CONFIG=/opt/homebrew/opt/llvm@22/bin/llvm-config`.

```sql
LOAD 'target/udf-jit/loom.duckdb_extension';
CREATE TEMP MACRO score(x) AS loom_apply('assets/udf/clip.substrait', x);

SELECT x, loom_apply('assets/udf/double.substrait', x) AS twice, score(x) AS clipped
FROM (VALUES (-5::BIGINT), (3), (100), (NULL)) AS t(x);
```

| x | twice | clipped |
| ---: | ---: | ---: |
| -5 | -10 | 0 |
| 3 | 6 | 16 |
| 100 | 200 | 100 |
| NULL | NULL | NULL |

The macro gives the expression a name in this session. `loom_apply` and
`loom_apply_jit` are compatibility names for the same explicitly labeled
`LOOM_L2S1_JIT` backend. They and [`loom_register`](duckdb-serve.md) require the
same Substrait 0.110.0 `ExtendedExpression` producer input. A file scan's `Plan`
uses the same `.substrait` suffix but is rejected at these entry points.

## Generate a scalar expression

The [Python generator](../scripts/substrait-udf.py) uses the upstream Protobuf
bindings. Run `uv run scripts/substrait-udf.py` to regenerate
[double](../assets/udf/double.substrait) and [clip](../assets/udf/clip.substrait).
To try a square, run this from the repository root and call
`loom_apply('target/square.substrait', x)` in DuckDB.

```sh
uv run --with substrait-protobuf==0.110.0 python - <<'PY'
from pathlib import Path
from runpy import run_path
build = run_path("scripts/substrait-udf.py")["build"]
Path("target/square.substrait").write_bytes(
    build("square", lambda call, x: call("multiply", x, x))
)
PY
```

## Supported subset

The [366-byte fixture](../assets/udf/clip.substrait) is a binary Substrait
[ExtendedExpression](https://substrait.io/expressions/extended_expression/).
Both entry points load the file directly. With the [LLVM build](#unified-llvm-jit-backend)
in a new DuckDB session, run the following query.

```sql
LOAD 'target/udf-jit/loom.duckdb_extension';
SELECT x, loom_apply_jit('assets/udf/clip.substrait', x) AS score
FROM (VALUES (-5::BIGINT), (3), (100), (NULL)) AS t(x);
```

The scores are `0, 16, 100, NULL`. The extension uses the Rust bindings
and has no Python runtime dependency.

The [Substrait boundary](../contrib/duckdb-ext/rust/src/udf/substrait.rs) accepts
a narrow subset of release 0.110.0. It resolves function signatures and
URN anchors locally and normalizes the expression directly to a bounded
`substrait-l2core/1` `Plan`.

- One required input struct with a single named nullable `i64` field,
  selected at root ordinal 0, and one named nullable `i64` scalar output.
- Signed `i64` literals and binary calls. Each call must depend on the input.
  [Arithmetic](https://github.com/substrait-io/substrait/blob/v0.110.0/extensions/functions_arithmetic.yaml)
  allows `add`, `subtract` and `multiply` with `i64_i64` signatures and
  the sole option `overflow=ERROR`.
  [Comparison](https://github.com/substrait-io/substrait/blob/v0.110.0/extensions/functions_comparison.yaml)
  allows `least:any` and `greatest:any` with two arguments, propagating NULL.
- At most 4,096 bytes and 16 binary operations. The binder rejects other
  versions, ambiguous anchors, unsupported options, casts, aggregates,
  detached trees and relational plans. It accepts only minimal protobuf
  encodings for this subset. Legacy URI-based Arrow exports are outside it.

## What DuckDB runs

1. At bind time, DuckDB evaluates a constant local path and reads a regular
   file through its file system. Each new bind checks file permissions and
   reads the bytes, including cache hits. The connection caches up to 32
   programs by exact contents and clears the cache when full.
2. On a cache miss, [Rust](../contrib/duckdb-ext/rust/src/udf.rs) validates and
   normalizes the `ExtendedExpression` to a one-column L2S1 Project over a
   placeholder VirtualTable. The shared `ScalarProgram` loader checks and
   compiles that Plan. Host values are bound at execution time and do not
   become part of the Plan or native-code cache identity.
3. [The DuckDB adapter](../contrib/duckdb-ext/loom_udf.cpp) passes contiguous
   non-null input runs to the common JIT. Both SQL names capture the same
   immutable executable plan. A prepared query keeps it alive, while a fresh
   bind sees changed bytes.

An identity expression normalizes to a field projection. NULL propagates.
Overflow in any arithmetic step raises a SQL error, even before a later clamp.
The expression has no loops, file operations or network operations. The host
opens the file. A build without JIT rejects both names with
`backend_unavailable: LOOM_L2S1_JIT is required`; it has no C++ scalar executor.

## Compose with a SafeTensors scan

Generate the word embedding sidecar in the
[MiniLM example](duckdb-safetensors.md). In the SQL session above, substitute
the local checkpoint path below. SQL scales and rounds the first coordinate
of each embedding to an integer before calling the UDF.

```sql
WITH coordinates AS (
  SELECT round("embeddings.word_embeddings.weight"[1] * 1000)::BIGINT AS x
  FROM loom_scan('/path/to/model.safetensors')
)
SELECT count(*) AS n,
       count(*) FILTER (WHERE score(x) IS DISTINCT FROM
                        least(100, greatest(0, x * 3 + 7))) AS mismatches,
       sum(score(x)) AS total
FROM coordinates;
```

The MiniLM checkpoint produced 30,522 rows, zero mismatches and a sum of
1,070,552. This checks composition with a real scan. The timings below use
a separate in-memory table to isolate the UDF comparison.

## Unified LLVM JIT backend

The L2S1 emitter checks overflow at each step and keeps intermediate results in
SSA values; the shared ORC infrastructure verifies and compiles the module.
Only DuckDB supplies input and output pointers and the row count. No
user-provided LLVM text is accepted. JIT load and execution errors fail the
query without invoking another backend.

The DuckDB connection has one 32-entry cache for bound L2S1 plans shared by both
SQL names, while the L2S1 JIT reuses its bounded native-code cache. A bound
function retains its executable code even if the connection cache is cleared.
Constant non-null input uses one JIT call, and constant NULL remains NULL. Flat
non-null data uses one call per vector. Nullable chunks use contiguous runs of
valid rows, so undefined data beneath NULL is never evaluated. The adapter
materializes selected rows before evaluating a dictionary vector.

Run `python3 scripts/duckdb-udf.py --jit` to compare both names with SQL and each
other on filtered nullable input, and to check constants, dictionary/selection
execution, prepared statements, exact-byte cache identity, file authorization,
malformed input and checked overflow. Without `--jit`, the runner instead checks
that a non-LLVM extension returns `backend_unavailable` for both names. Use
`--extension PATH` to test an independently built extension.

### Historical JIT/native clip benchmark on Apple M1

These measurements predate the unified L2S1 scalar backend. The current
benchmark retains the JIT and explicit host-native control paths.

On Apple M1, macOS 26.5.2, DuckDB v1.5.3 (14eca11bd9) and LLVM 22.1.7,
the checked `min(max(3*x + 7, 0), 100)` produced `sum = 428727193` for
each implementation in every run. The SQL correctness check also
matched 400,002 filtered rows including 36,364 NULLs. Separate cases
triggered multiplication and addition overflow before the clamp.

| Threads | Substrait JIT | Native C++ |
| ---: | ---: | ---: |
| 1 | 22.32 ms | 24.50 ms |
| 4 | 8.43 ms | 8.48 ms |

These are warm query times for `SUM(f(x))` over 10 million non-null values
from `(hash(i) % 201)::BIGINT - 100`, including scan and aggregation. Each
cell is the median of five independent process medians, with two warmups
and 24 prepared executions per implementation in rotating order. Substrait
JIT took 8.9% less time than C++ at one thread in the aggregate and won
all five trials. At four threads its per-trial difference ranged from
3.1% less to 7.2% more time. Treat that result as a tie. Prepared queries reused the result of binding.

| Threads | First Substrait JIT query | First C++ query | JIT first bind | JIT rebind |
| ---: | ---: | ---: | ---: | ---: |
| 1 | 27.32 ms | 24.44 ms | 3.28 ms | 0.15 ms |
| 4 | 14.73 ms | 11.06 ms | 3.47 ms | 0.15 ms |

The first query includes binding. Substrait runs first, so its bind includes
LLVM initialization, file I/O, validation and compilation. Rebinding rereads
the file and hits the code cache. DuckDB startup, extension loading and
table creation are excluded. To time the current clip implementation, use the benchmark-enabled LLVM build.

```sh
for trial in 1 2 3 4 5; do
  for threads in 1 4; do
    python3 scripts/duckdb-udf.py --jit --bench --case clip --threads "$threads" \
      --rounds 24 --json "target/substrait-$threads-$trial.json"
  done
done
```

## Compare with native C++ and SQL

Build the JIT extension with two handwritten vectorized C++ controls.
The default build includes the [local HTTP service](duckdb-serve.md) and omits the benchmark controls.

```sh
cmake -S contrib/duckdb-ext -B target/udf-jit -DCMAKE_BUILD_TYPE=Release \
  -DLOOM_UDF_JIT=ON -DLOOM_UDF_BENCHMARK=ON \
  -DLOOM_LLVM_CONFIG="$(command -v llvm-config)"
cmake --build target/udf-jit --parallel 2
python3 scripts/duckdb-udf.py --jit --bench --threads 1 --json target/udf-1.json
python3 scripts/duckdb-udf.py --jit --bench --threads 4 --json target/udf-4.json
```

The [runner](../scripts/duckdb-udf.py) compares the Substrait expressions with SQL
on 400,002 filtered, nullable rows and includes the C++ controls in the
benchmark build. It also tests malformed IR, access restrictions, file
replacement after preparation and arithmetic overflow.

Each timed query computes `sum(f(x))` over the same 10 million non-null
values generated by `(hash(i) % 201)::BIGINT - 100`. The C++ controls use
DuckDB's unary vector executor, checked arithmetic and one pass per function.
The SQL controls use `x * 2` and `least(100, greatest(0, x * 3 + 7))`.
The separate nullable tests guard the SQL clamp with a NULL check.
The runner checks all sums, including warmups.

DuckDB JSON profiling measures elapsed query time for the scan, projection
and aggregation. The first direct query also includes SQL planning and
binding, including the first IR read and verification for Loom. Process
startup, extension loading and table creation are excluded. The runner
also executes a second direct query to measure binding with a warm cache.
By default the hot result is the median of 18 prepared runs after two
warmups per query, rotating the execution order. First runs are single
observations in fixed order and do not isolate verification time.
