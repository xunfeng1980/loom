# Loom for Python

Run a compiled L2S1 plan directly on the Rust LLVM JIT. Python receives an
Arrow C Data batch in process. DuckDB and the Loom CLI are optional.

## Run a binary plan

From the repository root with the [LLVM prerequisites](../../docs/program-distribution.md)
installed, build the native library and install the Python package. The
`loom-python` package imports as `loom`. Its wheel excludes the library and LLVM.

```sh
cargo build --release --locked -p loom-ffi --features jit
python -m pip install ./contrib/pandas-ext
export LOOM_FFI_LIBRARY="$PWD/target/release/libloom_ffi.so"  # macOS uses .dylib
```

```python
import loom

plan = "conformance/v1/plans/packets.substrait"
data = "assets/program-distribution/kaitai/packets.bin"
df = loom.run(plan, data)  # Arrow-backed pandas DataFrame
table = loom.run_arrow(plan, data, limits=loom.Limits(max_input_bytes=1024))
assert list(df.itertuples(index=False, name=None)) == [(3, 25.0, 31)]
```

Pass a [packaged dataset](../../docs/program-distribution.md#one-file-for-the-recipient)
as a single local path. The package includes both the plan and its original
input. To change the input, use a standalone plan.

```python
sample = loom.run("assets/neware/first.loom.tar")
assert list(sample.voltage_volt) == [3.5, 3.75, 4.0]
```

For a standalone plan, use paths or immutable bytes. Omit the input for virtual tables. An empty
buffer counts as a supplied input. The host checks the plan and input binding
before opening the input file. Plans are capped at 64 KiB. Buffered file
input is capped at 64 MiB. Each call has fresh
limits for steps, input bytes, output cells, output bytes and scratch bytes.
A JIT rejection stops execution without a retry on another backend.

For sequential global record aggregates, stream the input and return one Arrow
batch after successful EOF. Increase total input and step limits explicitly for
larger files. DuckDB accepts the same plan with `stream := true`. A stream
does not support arbitrary row output or random access.

```python
table = loom.run_arrow(
    plan, data, stream=loom.Stream(chunk_bytes=65533),
    limits=loom.Limits(max_input_bytes=128 << 20, max_steps=200_000_000),
)
```

Run the same files in DuckDB with the [JIT extension](../duckdb-ext/README.md#run-a-precompiled-l2s1-file)
loaded, or with the JIT CLI.

```sql
SELECT * FROM loom_run('conformance/v1/plans/packets.substrait',
                       'assets/program-distribution/kaitai/packets.bin');
```

```sh
target/release/loom run conformance/v1/plans/packets.substrait --input assets/program-distribution/kaitai/packets.bin
```

## Bind a pandas DataFrame

```python
import pandas as pd
import loom.pandas as lp

data = pd.DataFrame({"k": [2, 1, 2], "v": [11, 8, 20]}, dtype="int32")
t = lp.read_table("n", {"k": "i32", "v": "i32"})
query = t[t["v"] > 10][["v", "k"]]
result = query.execute(tables={"n": data})  # defaults to JIT without a connection
assert result.values.tolist() == [[11, 2], [20, 2]]
```

The JIT adapter binds one named table with a positional index and non-null
signed i32/i64 columns in the declared order. It copies the input into packed
little-endian rows. Supported plans include integer projections, i32 filters,
grouped sum and size, sort and head. JIT coverage depends on types and the
combination of operators. Unsupported plans fail explicitly.

Export, verification and execution without a connection share the same immutable
JIT bytes. Named bindings check the full declared column list, including columns
later projected away. Omitted allowlists use the portable profile. An empty
list grants no entries in that category.

```python
import loom

policy = loom.Policy(columns=("k", "v"))
plan_bytes = query.to_substrait()
query.verify(tables=["n"], policy=policy)
result = query.execute(tables={"n": data}, policy=policy)
```

For the relational DuckDB envelope, request `backend="duckdb"` explicitly when
exporting or verifying. JIT policies cannot be delegated to a SQL connection.

## Optional DuckDB backend

Install `python -m pip install './contrib/pandas-ext[duckdb]'` for joins,
nullable columns and other supported relational queries. Supply a connection
and explicit table grants. Passing a connection without a backend keeps the
original DuckDB behavior. JIT-specific limits are rejected in this mode.

### Run the orders example

[Build Loom and its DuckDB extension](../../docs/duckdb.md#build-and-test).
Run the following from the repository root with uv. The demo uses
pandas 2.3.3 and DuckDB 1.5.3.

```sh
uv run --python 3.13 --with-editable './contrib/pandas-ext[duckdb]' python contrib/pandas-ext/demo.py
uv run --python 3.13 --with-editable './contrib/pandas-ext[duckdb]' python -m unittest discover -s contrib/pandas-ext/tests -v
```

[The example](demo.py) evaluates one Python function on both ordinary
pandas frames and lazy Loom frames. It exports a second plan with DuckDB's
`loom_compile` using the [orders tables](../../assets/plans/orders.sql).
Both plans run on a separate connection over registered pandas data.
Both return east 3, north 3 and west 2. Omitting the customers grant fails
at bind time.

Pass `--output path/to/new-directory` to retain both plans, or
`--rows 1000000` to repeat the order rows for a larger run. Set
`LOOM_CLI` and `LOOM_EXTENSION` to override the demo and test binaries.

### Delegate a query

The host supplies `db`, a DuckDB connection with Loom loaded, two
trusted pandas DataFrames and a list of table grants. The demo shows
connection setup, including loading DuckDB on macOS.

```python
import loom.pandas as lp

o = lp.register(db, "orders", orders.convert_dtypes())
c = lp.register(db, "customers", customers.convert_dtypes())

query = (
    o[o["paid"]]
    .merge(c, left_on="customer", right_on="id")
    .groupby("region", as_index=False)
    .agg(paid_orders=("customer", "size"))
    .sort_values(["paid_orders", "region"], ascending=[False, True])
    .head(3)
)

print(query.explain())
plan_bytes = query.to_substrait(backend="duckdb")
grants = ["orders", "customers"]
print(query.verify(backend="duckdb", cli="target/release/loom", tables=grants))
result = query.execute(db, tables=grants, backend="duckdb")
```

For a fully offline producer, declare source names and types explicitly.
The resulting plan can run elsewhere against a compatible catalog.

```python
orders = lp.read_table("orders", {"customer": "i32", "amount": "i32", "paid": "bool"})
plan = orders[orders["amount"] > 10][["customer", "amount"]].to_substrait()
```

- `register` exposes a pandas DataFrame as a DuckDB view. Treat registration,
  the connection and the grant list as host operations. Registration grants
  no permissions to the plan. Keep the view and its backing data stable during use.
- `verify` runs the offline CLI, which checks structure, capabilities and grants.
  `execute` writes a fresh plan in a private temporary directory. DuckDB
  rechecks those bytes with the current grants and returns a pandas DataFrame.
  Both methods default to an empty grant list. Execution works without a
  separate CLI check.
- The plan contains source names, types and query literals. It contains no
  pandas rows or grants. Only submit the plan across a trust boundary.
  Python code with direct access to a connection can issue its own queries.
  The frontend provides no sandbox for Python or arbitrary callbacks.

### DuckDB frontend subset

| Operation | Behavior |
| --- | --- |
| Source | Simple identifiers, signed 32/64-bit integers, boolean and pandas string columns. Convert object columns to explicit dtypes first. |
| Filter and project | Boolean columns, single column-to-literal comparisons and ordered lists of column names. Masks must belong to the same frame. |
| Merge | One matching key type. Inner and left joins support `on` or `left_on` and `right_on`. Missing keys match as in [pandas merge](https://pandas.pydata.org/pandas-docs/version/2.3/reference/api/pandas.DataFrame.merge.html). Rename overlapping non-key columns first. |
| Group and aggregate | One key, explicit `as_index=False`, default `dropna=True`. Named `size` counts rows and `count` excludes nulls. Integer `sum` uses Substrait `sum0` for [all-null groups](https://pandas.pydata.org/pandas-docs/version/2.3/reference/api/pandas.core.groupby.DataFrameGroupBy.sum.html). Results use signed 64-bit integers and overflow raises. |
| Sort and fetch | Ascending or descending keys, nulls last. Use an explicit sort or grouped order before nonnegative `head`. Include tie breakers for reproducible results. |

Rows have no implicit index in a plan. Use `reset_index()` to retain
meaningful labels as columns. Output has a fresh positional index and
DuckDB may return different pandas dtypes. Existing eager pandas calls,
Python UDFs, arbitrary index alignment and general pandas APIs are outside
the subset.

## Cross-host tests

With the JIT library configured, run the standalone tests in an environment
without DuckDB. For the second command, install the DuckDB extra, build the
JIT CLI and set `LOOM_JIT_EXTENSION` to the JIT extension path.

```sh
python -m unittest discover -s contrib/pandas-ext/tests -p test_runtime.py -v
python scripts/arrow-hosts.py
```

The replay checks the frozen [corpus](../../conformance/v1/cases.json)
against Python, DuckDB and CLI results, including expected failures. It also
compares Arrow column types between the two in-process hosts.

## Local comparison with DuckDB delegation

One macOS arm64 run with one DuckDB thread, using the same in-memory
pandas inputs for all three paths. Each number is a median in milliseconds
over 15 rotating trials after three warmups. The demo checks every result.

| Orders | Native pandas | Native DuckDB SQL | pandas-ext + Loom + DuckDB |
| ---: | ---: | ---: | ---: |
| 11 | 1.657 | 0.719 | 1.857 |
| 100,000 | 8.726 | 2.021 | 3.378 |
| 1,000,000 | 78.783 | 13.203 | 14.966 |

The Loom path includes building the query, encoding the plan, temporary
file I/O, bind-time verification, execution and fetching the result.
Setup, registration, the optional offline CLI process and comparison
assertions are outside the timers. Repeating 11 rows keeps group cardinality
small. The result describes this workload only.
