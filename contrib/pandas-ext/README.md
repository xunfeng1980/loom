# pandas-ext

Write a deferred dataframe query in Python, export a binary Substrait
0.110.0 Plan, and execute it with Loom in DuckDB. The Python producer
builds Protobuf nodes directly. Its only execution statement is a
parameterized call to `loom_plan`.

## Run the orders example

[Build Loom and its DuckDB extension](../../docs/duckdb.md#build-and-test).
Run the following from the repository root with uv. The demo uses
pandas 2.3.3 and DuckDB 1.5.3.

```sh
uv run --python 3.13 --with-editable ./contrib/pandas-ext python contrib/pandas-ext/demo.py
uv run --python 3.13 --with-editable ./contrib/pandas-ext python -m unittest discover -s contrib/pandas-ext/tests -v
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

## Use the frontend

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
plan_bytes = query.to_substrait()
grants = ["orders", "customers"]
print(query.verify(cli="target/release/loom", tables=grants))
result = query.execute(db, tables=grants)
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

## Supported subset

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

## Execution routing

The default extension executes these plans with DuckDB. The LLVM provider
can execute required signed 32-bit integer Filter/Project plans with
`L2S1_JIT`, but its [normalization entry point](../duckdb-ext/rust/src/jit.rs)
currently accepts only the `loom-duckdb` plan envelope. This frontend emits
`loom-pandas-ext` and nullable source fields, so public `execute()` calls
currently use DuckDB native execution. Join, Group and Sort also use the
native path.

The tests inspect DuckDB's physical plan, compare native pandas and Loom
results, and check missing-grant rejection. When
`contrib/duckdb-ext/build/provider-jit/loom.duckdb_extension` exists, they
also probe a required-i32 Filter/Project plan using the provider-compatible
envelope. Set `LOOM_JIT_EXTENSION` to use a different LLVM build; without
that binary, only this capability probe is skipped.

## Local comparison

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
