# /// script
# requires-python = ">=3.10"
# dependencies = ["duckdb==1.5.3"]
# ///
"""Compare native DuckDB and the explicit L2S1 JIT execution provider.

Scalar input chunks are independent row windows. Aggregate, Sort and Fetch
plans consume all input and finish once through DuckDB's in-out final callback.
Execution errors never retry through native SQL. Use --tpch for backend coverage.
"""

import argparse
import importlib
import os
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
SUPPORTED = "SELECT customer FROM orders WHERE customer > 1"


def quote(value):
    return "'" + str(value).replace("'", "''") + "'"


class Suite:
    def __init__(self, connection, work):
        self.con = connection
        self.work = work
        self.plans = 0
        self.comparisons = 0
        self.backends = {"L2S1_JIT": 0, "NATIVE": 0}

    @staticmethod
    def query(sql, tables=("orders",), **limits):
        named = f"tables := {list(tables)}"
        for name, value in limits.items():
            named += f", {name} := {value}"
        return f"SELECT * FROM loom_query({quote(sql)}, {named})"

    def export(self, sql):
        self.plans += 1
        path = self.work / f"provider-{self.plans}.substrait"
        self.con.execute(f"CALL loom_compile({quote(sql)}, {quote(path)})")
        return path

    @staticmethod
    def replay(path, tables=("orders",), **limits):
        named = f"tables := {list(tables)}"
        for name, value in limits.items():
            named += f", {name} := {value}"
        return f"SELECT * FROM loom_plan({quote(path)}, {named})"

    def rows(self, statement, ordered=False):
        order = "" if ordered else " ORDER BY ALL"
        result = self.con.execute(f"SELECT * FROM ({statement}) AS compared{order}")
        names = tuple(column[0] for column in result.description)
        types = tuple(str(column[1]) for column in result.description)
        return names, types, result.fetchall()

    def explain(self, statement):
        return "\n".join(str(row) for row in self.con.execute("EXPLAIN " + statement).fetchall())

    def compare(self, sql, tables=("orders",), jit=True, ordered=None, **limits):
        if ordered is None:
            ordered = "ORDER BY" in sql.upper()
        path = self.export(sql)
        expected = self.rows(sql, ordered=ordered)
        for statement in (
            self.query(sql, tables, **limits),
            self.replay(path, tables, **limits),
        ):
            plan = self.explain(statement)
            assert ("L2S1_JIT" in plan) == jit, (statement, plan)
            assert self.rows(statement, ordered=ordered) == expected, statement
        self.comparisons += 1
        self.backends["L2S1_JIT" if jit else "NATIVE"] += 1

    def rejected(self, statement, *fragments):
        from duckdb import Error as DuckDBError

        try:
            self.con.execute(statement).fetchall()
        except DuckDBError as error:
            message = str(error).lower()
            for fragment in fragments:
                assert fragment.lower() in message, (statement, message)
        else:
            raise AssertionError("statement unexpectedly succeeded: " + statement)

    def check_chunk_window(self, statement):
        self.rejected(statement, "after 2048 input rows and 2047 output rows", "overflow")

    def run(self):
        self.compare(SUPPORTED)
        self.compare("SELECT customer + 1 AS customer FROM orders WHERE customer > 1")
        self.compare("SELECT customer FROM orders WHERE customer > 100")
        self.con.execute("CREATE TEMP TABLE jit_empty(i INTEGER NOT NULL)")
        self.compare("SELECT i FROM jit_empty WHERE i >= 0", ("jit_empty",))
        self.compare("SELECT COUNT(*) AS n FROM orders")
        count_budget = self.query("SELECT COUNT(*) AS n FROM orders", jit_max_steps=1)
        assert "L2S1_JIT" in self.explain(count_budget)
        self.rejected(count_budget, "loom_jit[execution]", "resource_limit/step_budget")
        self.compare("SELECT MIN(customer) AS lo, MAX(customer) AS hi FROM orders")
        self.compare(
            "SELECT MIN(customer) AS lo FROM orders WHERE customer > 100 "
            "ORDER BY lo NULLS FIRST"
        )
        self.compare(
            "SELECT MIN(customer) AS lo FROM orders WHERE customer > 100 "
            "ORDER BY lo NULLS LAST"
        )
        self.compare("SELECT customer, COUNT(*) AS n FROM orders GROUP BY customer")
        self.compare(
            "SELECT customer + 1 AS k, COUNT(customer) AS n, MIN(customer) AS lo, "
            "MAX(customer) AS hi FROM orders WHERE customer > 1 GROUP BY customer + 1"
        )
        unsupported = "SELECT SUM(customer) AS total FROM orders"
        self.compare(unsupported, jit=False)
        native_plan = self.export(unsupported)
        for name in ("jit_max_steps", "jit_max_input_bytes", "jit_max_output_cells",
                     "jit_max_output_bytes", "jit_max_scratch_bytes"):
            self.rejected(self.query(unsupported, **{name: 0}), "cannot enforce", name)
            self.rejected(self.replay(native_plan, **{name: 0}), "cannot enforce", name)
        sorted_sql = "SELECT customer FROM orders ORDER BY customer"
        self.rejected(self.query(sorted_sql, jit_max_scratch_bytes=0), "scratch byte budget")
        self.rejected(self.replay(self.export(sorted_sql), jit_max_scratch_bytes=0), "scratch byte budget")
        self.compare(
            "SELECT customer, COUNT(*) AS n FROM orders GROUP BY customer ORDER BY customer"
        )
        self.compare(
            "SELECT customer, COUNT(*) AS n FROM orders GROUP BY customer "
            "ORDER BY n DESC NULLS LAST, customer ASC NULLS FIRST LIMIT 2 OFFSET 1"
        )
        self.compare("SELECT customer FROM orders WHERE customer > 1 ORDER BY customer")
        self.compare(
            "SELECT customer FROM orders WHERE customer > 0 "
            "ORDER BY customer DESC NULLS LAST LIMIT 2 OFFSET 1"
        )
        self.compare(
            "SELECT customer FROM orders ORDER BY customer ASC NULLS FIRST LIMIT 0"
        )
        self.compare(
            "SELECT customer FROM orders ORDER BY customer DESC NULLS FIRST LIMIT 3 OFFSET 100"
        )
        self.compare("SELECT customer FROM orders LIMIT 3 OFFSET 2")
        self.compare(
            "SELECT o.customer FROM orders o JOIN customers c ON o.customer = c.id "
            "WHERE o.customer > 1",
            ("orders", "customers"),
            jit=False,
        )
        self.compare("SELECT amount FROM orders WHERE customer > 1", jit=False)
        self.compare("SELECT customer FROM orders WHERE amount > 1", jit=False)
        self.compare("SELECT customer FROM orders ORDER BY amount", jit=False)

        self.con.execute(
            "CREATE TEMP TABLE jit_decimals("
            "price DECIMAL(15,2) NOT NULL, discount DECIMAL(15,2) NOT NULL, day DATE NOT NULL)"
        )
        self.con.execute(
            "INSERT INTO jit_decimals VALUES "
            "(100.00, 0.05, DATE '1994-01-01'), "
            "(200.00, 0.06, DATE '1994-02-01'), "
            "(300.00, 0.10, DATE '1995-01-01')"
        )
        decimal_sum = (
            "SELECT SUM(price * discount) AS revenue FROM jit_decimals "
            "WHERE day >= DATE '1994-01-01' AND day < DATE '1995-01-01' "
            "AND discount BETWEEN 0.05 AND 0.07"
        )
        self.compare(decimal_sum, ("jit_decimals",))
        self.compare(
            "SELECT day FROM jit_decimals WHERE day >= DATE '1994-01-01'",
            ("jit_decimals",),
        )

        precision_overflow = "SELECT SUM(price * discount) AS revenue FROM jit_decimals"
        self.con.execute("INSERT INTO jit_decimals VALUES (1000000000.00, 100000.00, DATE '1994-03-01')")
        for statement in (
            self.query(precision_overflow, ("jit_decimals",)),
            self.replay(self.export(precision_overflow), ("jit_decimals",)),
        ):
            assert "L2S1_JIT" in self.explain(statement)
            self.rejected(statement, "loom_jit[execution]", "overflow")

        self.con.execute("CREATE TEMP TABLE jit_null_decimal(value DECIMAL(15,2))")
        self.con.execute("INSERT INTO jit_null_decimal VALUES (1.23), (NULL)")
        self.compare("SELECT value FROM jit_null_decimal", ("jit_null_decimal",), jit=False)
        self.con.execute("CREATE TEMP TABLE jit_wide_decimal(value DECIMAL(19,2) NOT NULL)")
        self.con.execute("INSERT INTO jit_wide_decimal VALUES (1.23)")
        self.compare("SELECT SUM(value) AS total FROM jit_wide_decimal", ("jit_wide_decimal",), jit=False)

        path = self.export(SUPPORTED)
        self.rejected(self.query(SUPPORTED, ()), "denied")
        self.rejected(self.replay(path, ()), "denied")

        native = self.rows(SUPPORTED)
        cte = "WITH orders AS (SELECT 99 AS customer) "
        shadowed = cte + self.query(SUPPORTED)
        assert "L2S1_JIT" in self.explain(shadowed)
        assert self.rows(shadowed) == native
        shadowed_replay = cte + self.replay(path)
        assert "L2S1_JIT" in self.explain(shadowed_replay)
        assert self.rows(shadowed_replay) == self.rows(cte + SUPPORTED)

        self.con.execute(
            "CREATE TEMP MACRO __loom_jit(a, b) AS TABLE SELECT 99 AS customer"
        )
        for statement in (self.query(SUPPORTED), self.replay(path)):
            assert "L2S1_JIT" in self.explain(statement)
            assert self.rows(statement) == native
        self.con.execute("DROP MACRO __loom_jit")

        self.con.execute("BEGIN")
        self.con.execute("INSERT INTO orders VALUES (9, 100, true)")
        transactional = self.rows(SUPPORTED)
        assert self.rows(self.query(SUPPORTED)) == transactional
        assert self.rows(self.replay(path)) == transactional
        self.con.execute("ROLLBACK")
        assert self.rows(SUPPORTED) == native

        self.con.execute("CREATE TEMP TABLE jit_numbers(i INTEGER NOT NULL)")
        self.con.execute("INSERT INTO jit_numbers SELECT i FROM range(5000) AS t(i)")
        self.compare("SELECT i FROM jit_numbers WHERE i >= 0", ("jit_numbers",))
        self.compare(
            "SELECT COUNT(*) AS n, MIN(i) AS lo, MAX(i) AS hi FROM jit_numbers",
            ("jit_numbers",),
        )
        self.compare(
            "SELECT i, COUNT(*) AS n FROM jit_numbers GROUP BY i",
            ("jit_numbers",),
            jit_max_steps=100_000_000,
        )
        self.compare(
            "SELECT i FROM jit_numbers ORDER BY i DESC LIMIT 3000 OFFSET 100",
            ("jit_numbers",),
            jit_max_steps=100_000_000,
        )
        aggregate_overflow = "SELECT MIN(i + 2147483647) AS n FROM jit_numbers"
        for statement in (
            self.query(aggregate_overflow, ("jit_numbers",)),
            self.replay(self.export(aggregate_overflow), ("jit_numbers",)),
        ):
            assert "L2S1_JIT" in self.explain(statement)
            self.rejected(statement, "loom_jit[execution]", "overflow")
        self.con.execute("CREATE TEMP TABLE jit_pairs(a INTEGER NOT NULL, b INTEGER NOT NULL)")
        self.con.execute("INSERT INTO jit_pairs VALUES (1, 10), (2, 20), (3, -5)")
        self.compare(
            "SELECT a + b AS total FROM jit_pairs WHERE a > 0", ("jit_pairs",)
        )
        self.compare(
            "SELECT a, b FROM jit_pairs "
            "ORDER BY a DESC NULLS LAST, b ASC NULLS FIRST LIMIT 2 OFFSET 1",
            ("jit_pairs",),
        )
        sort_overflow = "SELECT i FROM jit_numbers ORDER BY i + 2147483647"
        for statement in (
            self.query(sort_overflow, ("jit_numbers",)),
            self.replay(self.export(sort_overflow), ("jit_numbers",)),
        ):
            assert "L2S1_JIT" in self.explain(statement)
            self.rejected(statement, "loom_jit[execution]", "overflow")
        sort_budget = self.query(
            "SELECT i FROM jit_numbers ORDER BY i", ("jit_numbers",), jit_max_steps=1
        )
        assert "L2S1_JIT" in self.explain(sort_budget)
        self.rejected(sort_budget, "loom_jit[execution]", "resource_limit/step_budget")

        overflow = "SELECT customer + 2147483647 AS customer FROM orders WHERE customer > 1"
        overflow_path = self.export(overflow)
        for statement in (self.query(overflow), self.replay(overflow_path)):
            assert "L2S1_JIT" in self.explain(statement)
            self.rejected(statement, "loom_jit[execution]", "overflow")

        self.con.execute("CREATE TEMP TABLE jit_windows(i INTEGER NOT NULL)")
        self.con.execute("INSERT INTO jit_windows SELECT i FROM range(2051) AS t(i)")
        window_sql = (
            "SELECT i + 2147481598 AS result FROM jit_windows WHERE i != 1000"
        )
        window_path = self.export(window_sql)
        for statement in (
            self.query(window_sql, ("jit_windows",)),
            self.replay(window_path, ("jit_windows",)),
        ):
            assert "L2S1_JIT" in self.explain(statement)
            self.check_chunk_window(statement)

        settled_sql = "SELECT i FROM jit_windows WHERE i != 1000"
        for name, value in [
            ("jit_max_output_cells", 2050),
            ("jit_max_output_bytes", 213216),
        ]:
            statement = self.query(settled_sql, ("jit_windows",), **{name: value})
            assert len(self.con.execute(statement).fetchall()) == 2050

        budget_sql = "SELECT i FROM jit_windows WHERE i >= 0"
        for name, value in [
            ("jit_max_steps", 2048),
            ("jit_max_input_bytes", 8192),
            ("jit_max_output_cells", 2048),
            ("jit_max_output_bytes", 212992),
        ]:
            statement = self.query(budget_sql, ("jit_windows",), **{name: value})
            self.rejected(
                statement,
                "loom_jit[resource_limit/" + name.removeprefix("jit_max_") + "]",
                "after 2048 input rows and 2048 output rows",
            )
        budget_path = self.export(budget_sql)
        self.rejected(
            self.replay(budget_path, ("jit_windows",), jit_max_output_cells=2048),
            "resource_limit/output_cells",
            "after 2048 input rows and 2048 output rows",
        )

        self.con.execute("CREATE TEMP TABLE jit_cells(i INTEGER NOT NULL)")
        self.con.execute("INSERT INTO jit_cells SELECT 0 FROM range(1048577)")
        cells_sql = "SELECT i FROM jit_cells WHERE i >= 0"
        self.rejected(
            self.query(cells_sql, ("jit_cells",)),
            "loom_jit[resource_limit/output_cells]",
            "after 1048576 input rows and 1048576 output rows",
        )
        self.compare(
            "SELECT COUNT(*) AS n, MIN(i) AS lo, MAX(i) AS hi FROM jit_empty",
            ("jit_empty",),
        )
        self.compare("SELECT i, COUNT(*) AS n FROM jit_empty GROUP BY i", ("jit_empty",))
        assert self.rows(SUPPORTED) == native


def tpch(suite, scale, query_ids=None, require_jit=False):
    from audit import tpch_fixture

    setup, queries, _, expected_reads = tpch_fixture()
    suite.con.execute(setup)
    suite.con.execute("SET threads=1")
    suite.con.execute(f"CALL dbgen(sf={scale})")
    counts = {"L2S1_JIT": 0, "NATIVE": 0}
    selected_queries = [
        item for item in queries if query_ids is None or item["query_nr"] in query_ids
    ]
    assert query_ids is None or len(selected_queries) == len(query_ids)
    # The focused suite may already have exported provider-N.substrait.
    tpch_work = suite.work / "tpch"
    tpch_work.mkdir()
    for item in selected_queries:
        nr = item["query_nr"]
        sql = item["query"].strip().rstrip(";")
        tables = expected_reads[nr].split()
        with suite.con.cursor() as isolated:
            query_suite = Suite(isolated, tpch_work)
            query_suite.plans = nr
            query_suite.con.execute("SET threads=1")
            path = query_suite.export(sql)
            expected = query_suite.rows(sql)
            statements = (query_suite.query(sql, tables), query_suite.replay(path, tables))
            plans = [query_suite.explain(statement) for statement in statements]
            selected = ["L2S1_JIT" if "L2S1_JIT" in plan else "NATIVE" for plan in plans]
            assert selected[0] == selected[1], (nr, selected)
            backend = selected[0]
            for statement in statements:
                assert query_suite.rows(statement) == expected, (nr, statement)
        counts[backend] += 1
        suite.comparisons += 1
        suite.backends[backend] += 1
        print(f"Q{nr:02} backend={backend} parity=native/loom_query/loom_plan")
    print(
        f"TPC-H SF {scale}: L2S1_JIT={counts['L2S1_JIT']} "
        f"NATIVE={counts['NATIVE']} total={sum(counts.values())}"
    )
    if require_jit:
        assert counts["L2S1_JIT"] > 0, counts
    return counts


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--extension",
        type=Path,
        default=Path(__file__).resolve().parents[1]
        / "build/provider-jit/loom.duckdb_extension",
    )
    parser.add_argument("--tpch", action="store_true", help="run and count all 22 TPC-H queries")
    parser.add_argument("--tpch-only", action="store_true", help="skip the focused provider suite")
    parser.add_argument("--scale", choices=("0.01", "0.1"), default="0.01")
    parser.add_argument(
        "--query",
        type=int,
        action="append",
        choices=range(1, 23),
        metavar="N",
        help="run only TPC-H query N; repeat to select multiple queries",
    )
    parser.add_argument(
        "--require-jit",
        action="store_true",
        help="fail unless at least one selected TPC-H query uses L2S1_JIT",
    )
    args = parser.parse_args()
    if (args.query or args.require_jit) and not (args.tpch or args.tpch_only):
        parser.error("--query and --require-jit require --tpch or --tpch-only")
    if sys.platform == "darwin":
        sys.setdlopenflags(sys.getdlopenflags() | os.RTLD_GLOBAL)
    duckdb = importlib.import_module("duckdb")
    assert duckdb.__version__ == "1.5.3"
    with (
        tempfile.TemporaryDirectory(prefix="loom-execution-provider-") as directory,
        duckdb.connect(config={"allow_unsigned_extensions": "true"}) as connection,
    ):
        connection.execute("LOAD " + quote(args.extension.resolve()))
        connection.execute((ROOT / "assets/plans/orders.sql").read_text())
        suite = Suite(connection, Path(directory))
        if not args.tpch_only:
            suite.run()
        if args.tpch or args.tpch_only:
            tpch(suite, args.scale, args.query, args.require_jit)
    print(
        f"PASS {suite.comparisons} native/loom_query/loom_plan execution-provider comparisons; "
        f"L2S1_JIT={suite.backends['L2S1_JIT']} NATIVE={suite.backends['NATIVE']}"
    )
