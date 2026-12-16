# DuckDB scalar functions from Substrait or Loom IR

`loom_apply(ir_path, x)` applies a verified expression to one `BIGINT` column.
Change the IR to change the computation without rebuilding the extension.
The column can come from a table, a SQL expression, or a scan.

## Try it

From the repository root, with DuckDB CLI v1.5.3 on PATH, Rust, CMake,
a C++17 compiler and Python 3, run the following commands.

```sh
bash scripts/duckdb-physical.sh
python3 scripts/duckdb-udf.py
duckdb -no-init -unsigned -bail
```

```sql
LOAD 'contrib/duckdb-ext/build/loom.duckdb_extension';
CREATE TEMP MACRO score(x) AS loom_apply('assets/udf/clip.l2ir', x);

SELECT x, loom_apply('assets/udf/double.l2ir', x) AS twice, score(x) AS clipped
FROM (VALUES (-5::BIGINT), (3), (100), (NULL)) AS t(x);
```

| x | twice | clipped |
| ---: | ---: | ---: |
| -5 | -10 | 0 |
| 3 | 6 | 16 |
| 100 | 200 | 100 |
| NULL | NULL | NULL |

The macro gives the program a name for this session. To write another
function, copy [double.ron](../assets/udf/double.ron), edit the expression
in `AppendValue`, then convert the file. For example, replacing
`Mul(Var("x"), Const(Int64(2)))` with `Mul(Var("x"), Var("x"))` computes a square.
The [clip example](../assets/udf/clip.ron) combines four operations.

```sh
target/release/loom convert assets/udf/double.ron target/double.l2ir
cmp target/double.l2ir assets/udf/double.l2ir
```

## Direct Substrait input

The [366-byte fixture](../assets/udf/clip.substrait) is a binary Substrait
[ExtendedExpression](https://substrait.io/expressions/extended_expression/).
Both entry points load the file directly. With the [LLVM build](#optional-llvm-jit)
in a new DuckDB session, run the following query.

```sql
LOAD 'target/udf-jit/loom.duckdb_extension';
SELECT x, loom_apply_jit('assets/udf/clip.substrait', x) AS score
FROM (VALUES (-5::BIGINT), (3), (100), (NULL)) AS t(x);
```

The scores are `0, 16, 100, NULL`. The [generator](../scripts/substrait-clip.py)
uses the official Python bindings. Run `uv run scripts/substrait-clip.py`
to reproduce the fixture. The extension uses the Rust bindings and has
no Python runtime dependency.

The [Substrait validator](../crates/loom-ffi/src/udf/substrait.rs) accepts
a narrow subset of release 0.110.0. It resolves function signatures and
URN anchors locally and emits vector instructions directly without creating
an L2IR file or invoking SQL.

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
2. On a cache miss, [Rust](../crates/loom-ffi/src/udf.rs) dispatches by content.
   The L2IR magic selects canonical decoding, profile checks and the L2Core
   verifier. Other bytes must pass the Substrait validator. Both paths emit
   the same immutable instruction format, with identical steps for `clip`.
   A prepared query keeps its bound program. A new bind sees changed bytes.
3. [DuckDB](../contrib/duckdb-ext/loom_udf.cpp) runs one vector kernel per
   operation with temporary vectors for intermediate results. The hot loop
   for `loom_apply` runs in C++ without file access or Rust calls.

The `loom.udf.i64.v1` profile requires one eight-byte input, an explicit
signed bitcast and one `Int64` output. It accepts identity, `Add`, `Sub`,
`Mul`, `Min` and `Max` with signed literals. Every operation must depend on the
input. Limits are 4,096 bytes, 16 binary operations and 18 levels of combined
statement and expression nesting. NULL propagates. Overflow in any step
raises a SQL error, even before a later clamp. The expression has no loops,
file operations or network operations. The host opens the IR file.

The profile defines signed, checked arithmetic specifically for this DuckDB
backend. The standalone decoder and the existing formal models are unchanged.
The tests cover the new lowering and kernels. No formal equivalence proof
covers them.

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
CREATE TEMP MACRO score_jit(x) AS loom_apply_jit('assets/udf/clip.l2ir', x);
SELECT i, score_jit(i) FROM range(-3, 4) t(i);
```

Both entry points share the Rust validation and lowering code. On a cache miss the
[JIT backend](../contrib/duckdb-ext/loom_udf_jit.cpp) translates the
validated instruction sequence into LLVM IR using IRBuilder, verifies the
module and compiles it with ORC. The generated loop checks overflow at each
step and keeps intermediate results in SSA values. Only DuckDB supplies
input and output pointers and the row count. No user-provided LLVM text
is accepted. JIT errors fail the query. There is no silent fallback.

The two backends have separate 32-entry connection caches. A bound function
retains its executable code even if the cache is cleared. Flat non-null data
uses one call per vector. Nullable chunks use contiguous runs of valid rows.
The adapter materializes selected rows before evaluating a dictionary vector.
Those cases have different costs from the dense benchmark. The JIT follows
the same arithmetic contract and has no independent formal equivalence proof.

### Substrait clip vs handwritten C++

On Apple M1, macOS 26.5.2, DuckDB v1.5.3 (14eca11bd9) and LLVM 22.1.7,
the checked `min(max(3*x + 7, 0), 100)` produced `sum = 428727193` for
all four implementations in every run. The SQL correctness check also
matched 400,002 filtered rows including 36,364 NULLs. Separate cases
triggered multiplication and addition overflow before the clamp.

| Threads | Substrait JIT | Native C++ | L2IR JIT | Substrait vector |
| ---: | ---: | ---: | ---: | ---: |
| 1 | 22.32 ms | 24.50 ms | 21.92 ms | 28.13 ms |
| 4 | 8.43 ms | 8.48 ms | 7.97 ms | 10.65 ms |

These are warm query times for `SUM(f(x))` over 10 million non-null values
from `(hash(i) % 201)::BIGINT - 100`, including scan and aggregation. Each
cell is the median of five independent process medians, with two warmups
and 24 prepared executions per implementation in rotating order. Substrait
JIT took 8.9% less time than C++ at one thread in the aggregate and won
all five trials. At four threads its per-trial difference ranged from
3.1% less to 7.2% more time. Treat that result as a tie. The two IRs
produce the same four steps and neither parser runs during prepared execution.

| Threads | First Substrait JIT query | First C++ query | JIT first bind | JIT rebind |
| ---: | ---: | ---: | ---: | ---: |
| 1 | 27.32 ms | 24.44 ms | 3.28 ms | 0.15 ms |
| 4 | 14.73 ms | 11.06 ms | 3.47 ms | 0.15 ms |

The first query includes binding. Substrait runs first, so its bind includes
LLVM initialization, file I/O, validation and compilation. Rebinding rereads
the file and hits the code cache. DuckDB startup, extension loading and
table creation are excluded. Reproduce with the benchmark-enabled LLVM build.

```sh
for trial in 1 2 3 4 5; do
  for threads in 1 4; do
    python3 scripts/duckdb-udf.py --jit --bench --substrait --threads "$threads" \
      --rounds 24 --json "target/substrait-$threads-$trial.json"
  done
done
```

### L2IR JIT results against the two baselines

The same process loaded all four implementations for each trial. Run from
the repository root with the benchmark build above.

```sh
for trial in 1 2 3; do
  for threads in 1 4; do
    python3 scripts/duckdb-udf.py --jit --bench --threads "$threads" --rounds 24 \
      --json "target/udf-jit-${threads}-${trial}.json"
  done
done
```

DuckDB v1.5.3 (14eca11bd9), LLVM 22.1.7, macOS 26.5.2 ARM64, release build.
Each cell is the median of three independent process medians in milliseconds,
each from 24 rotating prepared runs after two warmups. Queries aggregate
10 million rows as described below. Deltas use the unrounded medians.

| Threads | Expression | Vector | JIT | C++ UDF | SQL | JIT vs vector | JIT vs C++ |
| ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | x × 2 | 19.06 | 15.56 | 14.87 | 9.38 | −18.4% | +4.6% |
| 1 | clamp(3x + 7, 0, 100) | 27.94 | 21.94 | 24.33 | 115.42 | −21.5% | −9.8% |
| 4 | x × 2 | 6.91 | 6.04 | 5.07 | 3.81 | −12.6% | +19.1% |
| 4 | clamp(3x + 7, 0, 100) | 10.70 | 7.58 | 7.77 | 33.30 | −29.2% | −2.5% |

The JIT reduced single-thread clamp projection time from 17.59 to
11.93 ms. The C++ projection took 14.35 ms. The JIT beat the C++ clamp
in all three single-thread trials by 7.3% to 10.6%. At four threads the
relative difference ranged from −3.1% to +4.6%. The parallel clamp results
overlap. The native double UDF won in all six trials. Both native controls
already fuse their operations, so the comparison with them also reflects
differences in generated machine code.

| Threads | Expression | First JIT query | First C++ query | First JIT bind | Cached JIT bind |
| ---: | --- | ---: | ---: | ---: | ---: |
| 1 | Double | 19.93 | 14.71 | 3.78 | 0.16 |
| 1 | Clamp | 24.52 | 24.65 | 2.44 | 0.13 |
| 4 | Double | 9.66 | 4.69 | 3.12 | 0.15 |
| 4 | Clamp | 10.67 | 6.89 | 2.50 | 0.12 |

Binding times come from DuckDB's `planner_binding` field and are included
in the first query. They include file I/O, verification, code generation and
other binder work. Double was the first expression to initialize LLVM in
each process. A second direct query rereads the file and reuses the code.
The benchmark excludes process startup and loading libLLVM. Short, one-off
queries can spend more time binding than evaluating rows.

All sums matched the controls. The MiniLM query above with `score_jit`
also matched the C++ clamp on all 30,522 rows, with the same sum.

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

The [runner](../scripts/duckdb-udf.py) compares both IR formats with SQL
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

### Earlier vector-only results

DuckDB v1.5.3 (14eca11bd9), release build, macOS 26.5.2 on ARM64.
Each pair is **first / hot median** in milliseconds. The last column uses
only the two hot medians. Both thread settings returned sums of 142,266
for double and 428,727,193 for clip in every run.

| Threads | Expression | Loom | C++ UDF | SQL | Extra elapsed time vs C++ |
| ---: | --- | ---: | ---: | ---: | ---: |
| 1 | x × 2 | 21.76 / 20.25 | 15.34 / 14.84 | 10.32 / 9.28 | +36.5% |
| 1 | clamp(3x + 7, 0, 100) | 28.92 / 28.07 | 27.24 / 24.53 | 119.53 / 116.94 | +14.4% |
| 4 | x × 2 | 6.41 / 7.52 | 5.79 / 5.73 | 3.39 / 4.12 | +31.2% |
| 4 | clamp(3x + 7, 0, 100) | 11.10 / 10.05 | 6.36 / 7.33 | 35.64 / 33.60 | +37.2% |

The single-thread projection medians were 9.91 vs 5.00 ms for double and
17.80 vs 14.42 ms for clip (Loom vs C++). The projection accounts for most
of the elapsed difference. The C++ multiplier is known at build time, and
the C++ clamp is fused. Loom gets literals from its plan and runs four
vector passes for the clamp. The profiler does not separate these costs.
Parallel projection timings accumulate across workers and can exceed wall time.

An earlier build measured four-thread overheads of 52% and 50%. The parallel
ratios varied across runs. Treat the numbers as local observations. The SQL
results depend on the exact expression and the optimizer's aggregate plan.
In particular, the `least` and `greatest` result only covers that spelling of
the clamp. The handwritten C++ UDF is the primary comparison.
