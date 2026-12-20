# DuckDB scalar functions from Substrait ExtendedExpression

`loom_apply(ir_path, x)` applies a verified expression to one `BIGINT` column.
Change the IR to change the computation without rebuilding the extension.
The column can come from a table, a SQL expression, or a scan.

## Try it

From the repository root, with DuckDB CLI v1.5.3 on PATH, Rust, CMake,
a C++17 compiler, Python 3.10+ and either `uv` or
`substrait-protobuf==0.110.0`, run the following commands.

```sh
bash scripts/duckdb-physical.sh
python3 scripts/duckdb-udf.py
duckdb -no-init -unsigned -bail
```

```sql
LOAD 'contrib/duckdb-ext/build/loom.duckdb_extension';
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

The macro gives the expression a name in this session.
`loom_apply`, `loom_apply_jit` and [`loom_register`](duckdb-serve.md) all
require the same Substrait 0.110.0 `ExtendedExpression`. A file scan's
`Plan` uses the same `.substrait` suffix but is rejected at these entry points.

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
Both entry points load the file directly. With the [LLVM build](#optional-llvm-jit)
in a new DuckDB session, run the following query.

```sql
LOAD 'target/udf-jit/loom.duckdb_extension';
SELECT x, loom_apply_jit('assets/udf/clip.substrait', x) AS score
FROM (VALUES (-5::BIGINT), (3), (100), (NULL)) AS t(x);
```

The scores are `0, 16, 100, NULL`. The extension uses the Rust bindings
and has no Python runtime dependency.

The [Substrait validator](../crates/loom-ffi/src/udf/substrait.rs) accepts
a narrow subset of release 0.110.0. It resolves function signatures and
URN anchors locally and emits a bounded list of vector instructions.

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
2. On a cache miss, [Rust](../crates/loom-ffi/src/udf.rs) validates the
   `ExtendedExpression` and passes only the checked steps across the C ABI.
   A prepared query keeps its bound program. A new bind sees changed bytes.
3. [DuckDB](../contrib/duckdb-ext/loom_udf.cpp) runs one vector kernel per
   operation with temporary vectors for intermediate results. The hot loop
   for `loom_apply` runs in C++ without file access or Rust calls.

An identity expression emits zero operations. NULL propagates. Overflow in
any arithmetic step raises a SQL error, even before a later clamp. The
expression has no loops, file operations or network operations. The host
opens the file. The scalar lowering and kernels have regression tests.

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

## Optional LLVM JIT

Build the CLI and Rust library as above. Install LLVM development headers
and shared libLLVM, then select `llvm-config` from that installation.
The following build includes the two C++ benchmark controls. Omit
`-DLOOM_UDF_BENCHMARK=ON` and the runner's `--bench` flag to test just the
two Loom backends. Use a fresh DuckDB process when switching builds.

```sh
cmake -S contrib/duckdb-ext -B target/udf-jit -DCMAKE_BUILD_TYPE=Release \
  -DLOOM_UDF_JIT=ON -DLOOM_UDF_BENCHMARK=ON \
  -DLOOM_LLVM_CONFIG="$(command -v llvm-config)"
cmake --build target/udf-jit --parallel 2
python3 scripts/duckdb-udf.py --jit
```

On Apple Silicon with Homebrew, the local test used
`-DLOOM_LLVM_CONFIG=/opt/homebrew/opt/llvm@22/bin/llvm-config`.
The JIT extension needs its matching LLVM shared library at runtime.

```sql
LOAD 'target/udf-jit/loom.duckdb_extension';
CREATE TEMP MACRO score_jit(x) AS loom_apply_jit('assets/udf/clip.substrait', x);
SELECT i, score_jit(i) FROM range(-3, 4) t(i);
```

Both entry points share the Rust validation and lowering code. The JIT entry
point normalizes the validated `ExtendedExpression` to a one-column Substrait
Project and executes it through the shared L2S1 scalar kernel. Host batch values
are bound at execution time, so they do not become part of the plan or native
cache key. The L2S1 emitter checks overflow at each step and keeps intermediate
results in SSA values; the shared ORC infrastructure verifies and compiles the
module. Only DuckDB supplies input and output pointers and the row count. No
user-provided LLVM text is accepted. JIT errors fail the query. There is no
silent fallback.

Each DuckDB backend has a 32-entry connection cache for bound plans, while the
L2S1 JIT reuses its bounded native-code cache. A bound function retains its
executable code even if the connection cache is cleared. Flat non-null data uses
one call per vector. Nullable chunks use contiguous runs of valid rows.
The adapter materializes selected rows before evaluating a dictionary vector.
Those cases have different costs from the dense benchmark. Differential tests
check that the JIT follows the same arithmetic contract.

### Historical clip benchmark on Apple M1

These measurements predate the switch to Substrait-only inputs. The table
retains the three paths still available in the current benchmark.

On Apple M1, macOS 26.5.2, DuckDB v1.5.3 (14eca11bd9) and LLVM 22.1.7,
the checked `min(max(3*x + 7, 0), 100)` produced `sum = 428727193` for
each implementation in every run. The SQL correctness check also
matched 400,002 filtered rows including 36,364 NULLs. Separate cases
triggered multiplication and addition overflow before the clamp.

| Threads | Substrait JIT | Native C++ | Substrait vector |
| ---: | ---: | ---: | ---: |
| 1 | 22.32 ms | 24.50 ms | 28.13 ms |
| 4 | 8.43 ms | 8.48 ms | 10.65 ms |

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

Build a separate extension with two handwritten vectorized C++ controls.
The default build includes the [local HTTP service](duckdb-serve.md) and omits the benchmark controls.

```sh
cmake -S contrib/duckdb-ext -B target/udf-bench \
  -DCMAKE_BUILD_TYPE=Release -DLOOM_UDF_BENCHMARK=ON
cmake --build target/udf-bench --parallel 2
python3 scripts/duckdb-udf.py --bench --threads 1 --json target/udf-1.json
python3 scripts/duckdb-udf.py --bench --threads 4 --json target/udf-4.json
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
