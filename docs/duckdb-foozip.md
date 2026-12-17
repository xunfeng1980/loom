# FooZip in a running DuckDB process

The earlier SafeTensors extension understood fixed-width ranges. It rejected
the new plan. After one upgrade to support verified byte reads, previous-row
state and integer operations, the same loaded extension ran three different
decoders. LLVM compiles each bound program in memory. Changing the program
requires no native extension build or reload.

## Read the example

FooZip here is a toy delta format. The first four bytes of
[`sample.bin`](../assets/foozip/sample.bin) hold the first signed 32-bit
integer in little-endian order. Each subsequent signed byte holds a change
in the range −128 through 127. The row count comes from the plan.

```text
bytes       64 00 00 00       03        02        04
operation       start          +3        +2        +4
output            100         103       105       109
```

The [readable plan](../assets/foozip/foozip.json) shows the full Substrait
0.110.0 root read. The [binary plan](../assets/foozip/foozip.substrait) is
189 bytes. Its `ReadRel.extension_table.detail` holds a
[`loom.scan.v1.DecodeScan`](../crates/loom-substrait-scan/scan.proto).
The operator lists are the algorithm.

```json
{
  "first": ["READ_I32_LE"],
  "next": ["PREVIOUS", "READ_I8", "ADD"]
}
```

The runtime owns the loop and emits one required `INTEGER` named `value`
per row. It runs `first` once, then `next` for each remaining row. The result
of one row becomes `PREVIOUS` on the next. There is no FooZip opcode.

## Build the generic consumer once

Use DuckDB CLI v1.5.3, LLVM development libraries and the repository's Rust
toolchain. Set `DUCKDB_CLI` if the executable is outside PATH and `.tools`.
Use `-DLOOM_LLVM_CONFIG=/path/to/llvm-config` when needed.

```sh
cmake -S contrib/duckdb-ext -B target/udf-jit -DCMAKE_BUILD_TYPE=Release -DLOOM_UDF_JIT=ON
cmake --build target/udf-jit --parallel 2
```

From the repository root, run the following in `duckdb -unsigned` with the
trusted local build. The checked-in files work without a Python producer.

```sql
LOAD './target/udf-jit/loom.duckdb_extension';
SELECT * FROM loom_scan('assets/foozip/sample.bin', substrait := 'assets/foozip/foozip.substrait');
SELECT * FROM loom_scan('assets/foozip/sample.bin', substrait := 'assets/foozip/subtract.substrait');
SELECT * FROM loom_scan('assets/foozip/sample.bin', substrait := 'assets/foozip/xor.substrait');
EXPLAIN ANALYZE SELECT sum(value)
FROM loom_scan('assets/foozip/sample.bin', substrait := 'assets/foozip/foozip.substrait');
```

| Body on the same input | Result |
| --- | --- |
| `PREVIOUS READ_I8 ADD` | 100, 103, 105, 109 |
| `PREVIOUS READ_I8 SUB` | 100, 97, 95, 91 |
| `PREVIOUS READ_U8 XOR` | 100, 103, 101, 97 |

The last two outputs demonstrate different interpretations of the same bytes.
Use a trusted plan for the intended format. The BLAKE3 digest binds the input
bytes to the plan, but cannot determine which algorithm the producer intended.

## Write the decoder as a recursive DuckDB query

The [decoder SQL](../assets/foozip/decode.sql) uses DuckDB recursion to
express the first value, the byte cursor and the next value. Load the
extension as above. The same SELECT runs directly in DuckDB and through
the opt-in `loom_decode_sql` table function.

```sql
WITH RECURSIVE
  src AS (SELECT content FROM read_blob('assets/foozip/sample.bin')),
  decoded(pos, val) AS (
      SELECT 4, loom_i32le(content, 0) FROM src
      UNION ALL
      SELECT pos + 1, val + loom_i8(content, pos)
      FROM decoded CROSS JOIN src
      WHERE pos < octet_length(content)
  )
SELECT val AS value FROM decoded ORDER BY pos;
```

The extension provides three bounds-checked DuckDB scalar functions.
`loom_i32le` reads a signed little-endian 32-bit integer. `loom_i8` and
`loom_u8` read signed and unsigned bytes. All take a BLOB and a zero-based
INTEGER byte position and return INTEGER. Both builds support native recursion.

Run from the repository root in the same DuckDB connection. No input plan
file is required for these calls.

```sql
SET VARIABLE decoder = (SELECT content FROM read_text('assets/foozip/decode.sql'));
SELECT route, reason, octet_length(plan) AS bytes
FROM loom_decode_info(getvariable('decoder'));

EXPLAIN SELECT * FROM loom_decode_sql(getvariable('decoder'));
SELECT * FROM loom_decode_sql(getvariable('decoder'));

SET VARIABLE stride_two = replace(getvariable('decoder'), 'pos + 1', 'pos + 2');
SELECT route, reason FROM loom_decode_info(getvariable('stride_two'));
SELECT * FROM loom_decode_sql(getvariable('stride_two'));
```

| Cursor | LLVM build | Values |
| --- | --- | --- |
| `pos + 1` | `loom_jit` with a 187-byte DecodeScan | 100, 103, 105, 109 |
| `pos + 2` | `duckdb` with the original recursive CTE | 100, 103, 107 |

The [matcher](../contrib/duckdb-ext/loom_decode_sql.cpp) walks DuckDB's
parsed SQL tree. It checks two CTEs, a literal local file path, the four-byte
seed, UNION ALL, a one-byte advance and an upper bound of
`octet_length(content)`. The step expression may combine the previous value
with exactly one byte read at the cursor using integer `+`, `-` or `xor`.
The [producer](../crates/loom-substrait-scan/src/program.rs) derives the row
count from byte consumption, binds the input digest and verifies the plan.
Only the recursive CTE is replaced. DuckDB evaluates the outer SELECT.

`loom_decode_info` inspects eligibility at bind time. Its `plan` column holds
the decoder alone. It omits the path, position column and outer SQL. A
nonmatching query has a NULL plan. The default build can generate decoder
bytes, but executes the original SELECT because LLVM is unavailable.
To save the decoder and replay it on the LLVM build, use

```sql
COPY (SELECT plan FROM loom_decode_info(getvariable('decoder')))
TO 'target/sql-derived.substrait' (FORMAT BLOB);
SELECT * FROM loom_scan('assets/foozip/sample.bin',
                        substrait := 'target/sql-derived.substrait');
```

### Execution boundary

Use this API only with **trusted SQL**. A single SELECT of at most 16 KiB
can fall back to DuckDB with the permissions of the active connection.
DuckDB is responsible for the resources and termination of that SELECT.
This also applies to streams above the 4,194,304-row DecodeScan budget.
File permission errors, malformed reads, verification errors and JIT
arithmetic overflow propagate to the caller without a native retry.
The JIT reads and hashes the file at bind time, then the existing scan
rechecks and pins the bytes. Rebind after changing the file.
The strict [SQL interfaces](duckdb-sql.md) and [plan host](../contrib/duckdb-ext/host/README.md)
never use this fallback.

### Local comparison

```sh
uv run contrib/duckdb-ext/tests/decode_sql.py
uv run contrib/duckdb-ext/tests/decode_sql.py --jit --bench \
    --extension target/udf-jit/loom.duckdb_extension
```

DuckDB 1.5.3 on macOS arm64, one thread, one warmup and five timed runs
per query. Times are medians in milliseconds, including binding, execution
and fetching ordered rows in Python. The manual plan was generated before
timing. Both JIT paths include compilation. The native CTE uses the same
byte readers.

| Output rows | Native recursion | SQL to JIT | Handwritten plan to JIT |
| ---: | ---: | ---: | ---: |
| 4 | 0.685 | 2.199 | 2.034 |
| 10,001 | 301.621 | 3.856 | 3.285 |

The four-row sample favors native recursion. At 10,001 rows the automatic
path was about 78 times faster than the native recursive CTE. The current
matcher uses eligibility alone and has no cost model.

## Repeat the frozen-binary experiment

With `uv` and `protoc` installed, run the following with a fresh output directory.
Omit `--out` for a temporary run.

```sh
uv run scripts/duckdb-foozip.py --out target/foozip-trial
```

The [test](../scripts/duckdb-foozip.py) copies the binary, makes it read-only,
records SHA-256, and waits for a DuckDB process to acknowledge `LOAD`.
Only then does Python generate the data and binary plans. All three selects,
the long scan and two prepared executions run in that process. Additional
CLI invocations check the LLVM JIT label in the execution profile and rejection
cases. The test compares both copies of the binary against the initial hash.
It saves the SQL, plans, profile and results in the output directory.

On Apple M1 with DuckDB v1.5.3 and LLVM 22.1.7, all 100,003 values in the
long signed-delta sequence matched the independent Python input. Each prepared
sum was −2,240,918,024. The data occupied 100,006 bytes versus 400,012 raw
bytes, plus a 194-byte plan. The four-value toy file alone is too small to
amortize its plan. The previous fixed-width binary rejected this new type.
The current build with LLVM disabled explicitly requires the JIT.
Use `--before PATH` and `--no-jit PATH` to run those optional controls.

## Scope and limits

- The [verifier](../crates/loom-substrait-scan/src/program.rs) checks the
  whole plan, the stack, the allowed opcodes and exact input consumption.
  Each row expression has at most 16 operations and must consume at least
  one byte. The plan limit is 64 KiB, the input limit is 64 MiB, and the
  row count must be between 1 and 4,194,304.
- The host pins a copy of the compressed input at bind and checks its size
  and BLAKE3 digest. The [LLVM backend](../contrib/duckdb-ext/loom_decode_jit.cpp)
  computes read offsets from the operators, checks the total span again and
  rejects signed arithmetic overflow during execution. The plan cannot
  supply LLVM text, a file path, an address or arbitrary control flow.
- One ordered worker carries the previous value across vectors and partitions.
  Prepared executions reuse the kernel and start with fresh state. The
  runtime currently supports fixed numbers of bytes per first and subsequent
  row, little-endian scalar reads, addition, subtraction and XOR. Variable
  length codes and dictionary back-references require more primitives.
  This new lowering has regression tests and no dedicated formal proof.
