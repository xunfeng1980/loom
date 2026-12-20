"""Compare eager pandas, DuckDB SQL and a pandas-generated Substrait plan."""

import argparse
import importlib
import os
from pathlib import Path
from statistics import median
import sys
import tempfile
from time import perf_counter_ns

import pandas as pd

import loom.pandas as lp


ROOT = Path(__file__).resolve().parents[2]
GRANTS = ["orders", "customers"]
CLI = os.environ.get("LOOM_CLI", ROOT / "target/release/loom")
EXT = os.environ.get(
    "LOOM_EXTENSION", ROOT / "contrib/duckdb-ext/build/loom.duckdb_extension"
)
SQL = """
SELECT c.region, COUNT(*) AS paid_orders
FROM orders o JOIN customers c ON o.customer = c.id
WHERE o.paid
GROUP BY c.region ORDER BY paid_orders DESC, c.region LIMIT 3
"""


def top_regions(orders, customers):
    # Exactly the same code runs on eager pandas and the deferred frontend.
    return (
        orders[orders["paid"]]
        .merge(customers, left_on="customer", right_on="id")
        .groupby("region", as_index=False)
        .agg(paid_orders=("customer", "size"))
        .sort_values(["paid_orders", "region"], ascending=[False, True])
        .head(3)
    )


def benchmark(cases, expected):
    # Rotate the first case each round. Fetch a pandas result in every path.
    samples = {name: [] for name in cases}
    names = list(cases)
    for i in range(18):
        for name in names:
            start = perf_counter_ns()
            result = cases[name]()
            elapsed = (perf_counter_ns() - start) / 1e6
            pd.testing.assert_frame_equal(
                result, expected, check_dtype=False, check_exact=True
            )
            if i >= 3:
                samples[name].append(elapsed)
        names = names[1:] + names[:1]
    for name, times in samples.items():
        print(f"{name:25} {median(times):7.3f} ms")


def run(duckdb, directory, rows):
    def connect():
        db = duckdb.connect(config={"allow_unsigned_extensions": "true"})
        db.execute("LOAD '" + str(EXT).replace("'", "''") + "'")
        db.execute("SET threads=1")
        return db

    python_path = directory / "orders-pandas.substrait"
    sql_path = directory / "orders-sql.substrait"
    with connect() as source, connect() as db:
        source.execute((ROOT / "assets/plans/orders.sql").read_text())
        orders = source.table("orders").df().convert_dtypes()
        customers = source.table("customers").df().convert_dtypes()
        if rows is not None:
            orders = orders.take([i % len(orders) for i in range(rows)]).reset_index(
                drop=True
            )
        o = lp.register(db, "orders", orders)
        c = lp.register(db, "customers", customers)
        query = top_regions(o, c)
        print(query.explain())
        print(query.verify(backend="duckdb", cli=CLI, tables=GRANTS))

        try:
            query.execute(db, tables=["orders"])
        except duckdb.BinderException as error:
            if "denied" not in str(error):
                raise
            print("PASS missing customers grant denied before execution")
        else:
            raise AssertionError("Missing table grant was accepted")

        # The SQL producer requires base tables. Both plans are portable to
        # the second connection, which holds the registered pandas views.
        source.execute("CALL loom_compile(?, ?)", [SQL, str(sql_path)])
        with python_path.open("xb") as f:
            f.write(query.to_substrait(backend="duckdb"))

        def eager():
            return top_regions(orders, customers).reset_index(drop=True)

        expected = eager()
        for path in (python_path, sql_path):
            result = db.execute(
                "SELECT * FROM loom_plan(?, tables := ?)", [str(path), GRANTS]
            ).df()
            pd.testing.assert_frame_equal(
                result, expected, check_dtype=False, check_exact=True
            )
            print(f"PASS {path.name} ({path.stat().st_size} bytes)")
        print(expected.to_string(index=False))
        print(f"{len(orders):,} orders, median of 15 warm runs")
        benchmark(
            {
                "Native pandas": eager,
                "Native DuckDB SQL": lambda: db.execute(SQL).df(),
                "pandas-ext + Loom": lambda: top_regions(o, c).execute(
                    db, tables=GRANTS
                ),
            },
            expected,
        )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--rows", type=int, help="Repeat the fixture to this many orders"
    )
    parser.add_argument(
        "--output", type=Path, help="Create a new directory for both plans"
    )
    args = parser.parse_args()
    if args.rows is not None and args.rows < 1:
        parser.error("--rows must be positive")
    if sys.platform == "darwin":
        sys.setdlopenflags(sys.getdlopenflags() | os.RTLD_GLOBAL)
    duckdb = importlib.import_module("duckdb")
    if args.output:
        args.output.mkdir(parents=True, exist_ok=False)
        run(duckdb, args.output.resolve(), args.rows)
    else:
        with tempfile.TemporaryDirectory(prefix="loom-pandas-demo-") as tmp:
            run(duckdb, Path(tmp), args.rows)


if __name__ == "__main__":
    main()
