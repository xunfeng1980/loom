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
