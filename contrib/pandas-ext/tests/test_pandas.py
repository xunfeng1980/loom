"""Run against the real CLI and extension built in this checkout."""

import importlib
import importlib.util
import os
import sys
import unittest
from pathlib import Path

import loom.pandas as lp
import pandas as pd
from loom import _plan
from substrait.plan_pb2 import Plan
from substrait.type_pb2 import Type

ROOT = Path(__file__).resolve().parents[3]
CLI = os.environ.get("LOOM_CLI", ROOT / "target/release/loom")
EXT = os.environ.get(
    "LOOM_EXTENSION", ROOT / "contrib/duckdb-ext/build/loom.duckdb_extension"
)
JIT_EXT = Path(
    os.environ.get(
        "LOOM_JIT_EXTENSION",
        ROOT / "contrib/duckdb-ext/build/provider-jit/loom.duckdb_extension",
    )
)


def totals(orders, customers):
    return (
        orders[orders["paid"]]
        .merge(customers, left_on="customer", right_on="id")
        .groupby("region", as_index=False)
        .agg(
            revenue=("amount", "sum"),
            paid_orders=("amount", "size"),
            valid=("amount", "count"),
        )
        .sort_values(["revenue", "region"], ascending=[False, True])
        .head(3)
    )


@unittest.skipUnless(importlib.util.find_spec("duckdb"), "DuckDB extra not installed")
class Frontend(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        if sys.platform == "darwin":
            sys.setdlopenflags(sys.getdlopenflags() | os.RTLD_GLOBAL)
        cls.duckdb = importlib.import_module("duckdb")

    def setUp(self):
        self.db = self.duckdb.connect(config={"allow_unsigned_extensions": "true"})
        self.addCleanup(self.db.close)
        self.db.execute("LOAD '" + str(EXT).replace("'", "''") + "'")
        self.db.execute("SET threads=1")

    def explain(self, data, tables, connection=None):
        db = self.db if connection is None else connection
        with _plan.local_plan(data) as path:
            rows = db.execute(
                "EXPLAIN SELECT * FROM loom_plan(?, tables := ?)",
                [str(path), tables],
            ).fetchall()
        return "\n".join(str(row) for row in rows)

    def compare(self, orders, customers):
        o = lp.register(self.db, "orders", orders)
        c = lp.register(self.db, "customers", customers)
        lazy = totals(o, c)
        grants = ["orders", "customers"]
        lazy.verify(backend="duckdb", cli=CLI, tables=grants)
        native = totals(orders, customers).reset_index(drop=True)
        actual = lazy.execute(self.db, backend="duckdb", tables=grants)
        # The portable integer aggregate is signed i64. DuckDB can return
        # ordinary NumPy dtypes for columns without any missing values.
        pd.testing.assert_frame_equal(
            actual, native, check_dtype=False, check_exact=True
        )
        self.assertEqual(actual["revenue"].dtype, "int64")
        return lazy, actual

    def test_orders_and_sql(self):
        with self.duckdb.connect() as source:
            source.execute((ROOT / "assets/plans/orders.sql").read_text())
            orders = source.table("orders").df().convert_dtypes()
            customers = source.table("customers").df().convert_dtypes()
            lazy, actual = self.compare(orders, customers)
            sql = source.execute(
                """
                SELECT region, COALESCE(SUM(amount), 0)::BIGINT AS revenue,
                       COUNT(*) AS paid_orders, COUNT(amount) AS valid
                FROM orders JOIN customers ON customer = id WHERE paid
                GROUP BY region ORDER BY revenue DESC, region LIMIT 3
            """
            ).df()
            pd.testing.assert_frame_equal(actual, sql)
            self.assertEqual(actual["revenue"].tolist(), [45, 27, 0])
            self.assertIn("Join", lazy.explain())
            self.assertEqual(lazy.explain().count("Sort"), 1)
            self.assertEqual(
                lazy.to_substrait(backend="duckdb"), lazy.to_substrait(backend="duckdb")
            )

    def test_null_keys_duplicates_and_all_missing_sum(self):
        orders = pd.DataFrame(
            {
                "customer": pd.array([1, None, 2, 3, 4, None], dtype="Int64"),
                "amount": pd.array([5, 12, 3, None, 99, 100], dtype="Int64"),
                "paid": pd.array(
                    [True, True, True, True, None, False], dtype="boolean"
                ),
            }
        )
        customers = pd.DataFrame(
            {
                "id": pd.array([1, 1, None, 2, 3, 4], dtype="Int64"),
                "region": pd.array(["x", "x", "y", None, "z", "a"], dtype="string"),
            }
        )
        _, actual = self.compare(orders, customers)
        self.assertEqual(
            actual.values.tolist(), [["y", 12, 1, 1], ["x", 10, 2, 2], ["z", 0, 1, 0]]
        )

    def test_offline_and_execution_authorize_both_branches(self):
        # Neither table exists. Denial must precede catalog resolution.
        a = lp.read_table("a", {"k": "i64", "paid": "bool"})
        b = lp.read_table("b", {"k": "i64", "label": "string"})
        joined = a[a["paid"]].merge(b, on="k")
        data = joined.to_substrait(backend="duckdb")
        plan = Plan.FromString(data)
        self.assertEqual(plan.version.minor_number, 110)
        self.assertEqual(list(plan.relations[0].root.names), ["k", "paid", "label"])
        self.assertEqual(
            plan.relations[0].root.input.join.left.filter.input.read.named_table.names[
                0
            ],
            "a",
        )
        joined.verify(backend="duckdb", cli=CLI, tables=["a", "b"])
        for grants in [[], ["a"], ["b"]]:
            with self.assertRaisesRegex(ValueError, "denied"):
                joined.verify(backend="duckdb", cli=CLI, tables=grants)
            with self.assertRaisesRegex(self.duckdb.BinderException, "denied"):
                joined.execute(self.db, tables=grants)
        self.assertEqual(data, joined.to_substrait(backend="duckdb"))

    def test_project_and_filter(self):
        df = pd.DataFrame({"k": [1, 2, 3], "n": [5, 15, 25]})
        f = lp.register(self.db, "numbers", df)
        filtered = f[f["n"] > 10][["n", "k"]].sort_values("n")
        self.assertEqual(
            filtered.execute(self.db, tables=["numbers"]).values.tolist(),
            [[15, 2], [25, 3]],
        )
        self.assertTrue(filtered.head(0).execute(self.db, tables=["numbers"]).empty)
        with self.assertRaisesRegex(self.duckdb.BinderException, "denied"):
            filtered.execute(self.db)

    @unittest.skipUnless(JIT_EXT.exists(), "requires the LLVM execution-provider build")
    def test_required_i32_filter_project_jit(self):
        with self.duckdb.connect(config={"allow_unsigned_extensions": "true"}) as db:
            db.execute("LOAD '" + str(JIT_EXT).replace("'", "''") + "'")
            db.execute("SET threads=1")
            numbers = pd.DataFrame(
                {
                    "k": pd.array([1, 2, 3], dtype="int32"),
                    "n": pd.array([5, 15, 25], dtype="int32"),
                }
            )
            frame = lp.register(db, "numbers", numbers)
            query = frame[frame["n"] > 10][["n", "k"]]
            self.assertNotIn(
                "L2S1_JIT",
                self.explain(query.to_substrait(backend="duckdb"), ["numbers"], db),
            )

            plan = Plan.FromString(query.to_substrait(backend="duckdb"))
            # Probe the provider's supported envelope without claiming that the
            # public pandas producer currently selects JIT on its own.
            plan.version.producer = "loom-duckdb"
            root = plan.relations[0].root.input
            read = root.project.input.filter.input.read
            output_type = (
                root.project.input.filter.condition.scalar_function.output_type
            )
            for wire_type in [*read.base_schema.struct.types, output_type]:
                kind = wire_type.WhichOneof("kind")
                getattr(wire_type, kind).nullability = Type.NULLABILITY_REQUIRED
            data = plan.SerializeToString(deterministic=True)

            self.assertIn("L2S1_JIT", self.explain(data, ["numbers"], db))
            native = numbers[numbers["n"] > 10][["n", "k"]].reset_index(drop=True)
            actual = _plan.execute(data, db, ["numbers"])
            pd.testing.assert_frame_equal(
                actual, native, check_dtype=False, check_exact=True
            )
            with self.assertRaisesRegex(self.duckdb.BinderException, "denied"):
                _plan.execute(data, db, [])

    def test_join_group_sort_native_fallback(self):
        prices = pd.DataFrame(
            {
                "key": pd.array([1, 2, 3], dtype="int64"),
                "price": pd.array([5, 10, 15], dtype="int64"),
            }
        )
        areas = pd.DataFrame(
            {
                "key": pd.array([1, 3], dtype="int64"),
                "area": pd.array(["b", "a"], dtype="string"),
            }
        )

        def query(left, right):
            return (
                left.merge(right, on="key")
                .groupby("area", as_index=False)
                .agg(total=("price", "sum"))
                .sort_values(["total", "area"], ascending=[False, True])
            )

        left = lp.register(self.db, "prices", prices)
        right = lp.register(self.db, "areas", areas)
        lazy = query(left, right)
        grants = ["prices", "areas"]
        physical = self.explain(lazy.to_substrait(backend="duckdb"), grants)
        self.assertNotIn("L2S1_JIT", physical)
        for operator in ["HASH_JOIN", "HASH_GROUP_BY", "ORDER_BY"]:
            self.assertIn(operator, physical)

        native = query(prices, areas).reset_index(drop=True)
        actual = lazy.execute(self.db, backend="duckdb", tables=grants)
        pd.testing.assert_frame_equal(
            actual, native, check_dtype=False, check_exact=True
        )
        for missing in [[], ["prices"], ["areas"]]:
            with (
                self.subTest(grants=missing),
                self.assertRaisesRegex(self.duckdb.BinderException, "denied"),
            ):
                lazy.execute(self.db, tables=missing)

    def test_left_merge_and_keep_null_group(self):
        left = pd.DataFrame({"key": [1, 2, 3, 4], "price": [5, 10, 15, 20]})
        right = pd.DataFrame(
            {"key": [1, 3], "area": pd.array(["b", "a"], dtype="string")}
        )

        def query(a, b):
            return (
                a.merge(b, on="key", how="left")
                .groupby("area", as_index=False, dropna=False)
                .agg(total=("price", "sum"))
            )

        a = lp.register(self.db, "prices", left)
        b = lp.register(self.db, "areas", right)
        result = query(a, b).execute(self.db, tables=["prices", "areas"])
        pd.testing.assert_frame_equal(
            result.convert_dtypes(), query(left, right).convert_dtypes()
        )

    def test_plan_reuse_with_new_data_and_new_grants(self):
        # A declared table contains only metadata until the host supplies data.
        q = lp.read_table("amounts", {"id": "i64", "n": "i64"})
        query = q[q["n"] >= 5].sort_values("id").head(2)
        data = query.to_substrait(backend="duckdb")
        for n in (4, 5, 10):
            self.db.register("amounts", pd.DataFrame({"id": [1], "n": [n]}))
            self.assertEqual(
                query.execute(self.db, tables=["amounts"])["n"].tolist(),
                [n] if n >= 5 else [],
            )
            self.assertEqual(query.to_substrait(backend="duckdb"), data)
            with self.assertRaisesRegex(self.duckdb.BinderException, "denied"):
                query.execute(self.db)

    def test_no_silent_integer_wrap(self):
        df = pd.DataFrame({"k": [1, 1], "amount": [2**63 - 1, 1]})
        frame = lp.register(self.db, "large_numbers", df)
        query = frame.groupby("k", as_index=False).agg(total=("amount", "sum"))
        with self.assertRaisesRegex(self.duckdb.Error, "out of range|overflow"):
            query.execute(self.db, tables=["large_numbers"])

    def test_invalid_operations_are_not_evaluated(self):
        a = lp.read_table("a", {"k": "i64", "flag": "bool"})
        b = lp.read_table("b", {"k": "i32", "flag": "bool"})
        for invalid in [
            lambda: a[b["flag"]],
            lambda: a[a["k"]],
            lambda: a.merge(b, on="k"),
            lambda: a["missing"],
            lambda: a[["k", "k"]],
            lambda: a.head(-1),
            lambda: a.head(1),
            lambda: a.sort_values("k").head(-1),
            lambda: a.groupby("k", as_index=True),
            lambda: a.execute(self.db, tables="a"),
            lambda: lp.register(
                self.db, "bad_index", pd.DataFrame({"x": [1]}, index=[7])
            ),
            lambda: bool(a),
            lambda: a.groupby("k", as_index=False).agg(
                bad=("flag", lambda _: self.fail())
            ),
            lambda: lp.read_table("a; DROP TABLE b", {"k": "i64"}),
            lambda: lp.register(self.db, "mixed", pd.DataFrame({"x": [1, "s"]})),
            lambda: a[a["k"] > 2**80],
            lambda: bool(a["flag"]),
        ]:
            with (
                self.subTest(invalid=invalid),
                self.assertRaises((ValueError, TypeError, KeyError)),
            ):
                invalid()
