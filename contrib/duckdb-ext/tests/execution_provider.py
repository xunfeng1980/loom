# /// script
# requires-python = ">=3.10"
# dependencies = ["duckdb==1.5.3"]
# ///
"""Compare native DuckDB and the explicit L2S1 JIT execution provider.

Each input chunk is an independent row window. Earlier rows may be published
before a later window fails; execution errors never retry through native SQL.
"""

import argparse
import importlib
import os
from pathlib import Path
import sys
import tempfile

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

    def rows(self, statement):
        result = self.con.execute(f"SELECT * FROM ({statement}) AS compared ORDER BY ALL")
        names = tuple(column[0] for column in result.description)
        types = tuple(str(column[1]) for column in result.description)
        return names, types, result.fetchall()

    def explain(self, statement):
        return "\n".join(str(row) for row in self.con.execute("EXPLAIN " + statement).fetchall())

    def compare(self, sql, tables=("orders",), jit=True):
        path = self.export(sql)
        expected = self.rows(sql)
        for statement in (self.query(sql, tables), self.replay(path, tables)):
            plan = self.explain(statement)
            assert ("L2S1_JIT" in plan) == jit, (statement, plan)
            assert self.rows(statement) == expected, statement
        self.comparisons += 1

    def rejected(self, statement, *fragments):
        try:
            self.con.execute(statement).fetchall()
        except Exception as error:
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
        self.compare(
            "SELECT customer FROM orders WHERE customer > 1 ORDER BY customer", jit=False
        )
        self.compare(
            "SELECT o.customer FROM orders o JOIN customers c ON o.customer = c.id "
            "WHERE o.customer > 1",
            ("orders", "customers"),
            jit=False,
        )
        self.compare("SELECT amount FROM orders WHERE customer > 1", jit=False)
        self.compare("SELECT customer FROM orders WHERE amount > 1", jit=False)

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
        self.con.execute("CREATE TEMP TABLE jit_pairs(a INTEGER NOT NULL, b INTEGER NOT NULL)")
        self.con.execute("INSERT INTO jit_pairs VALUES (1, 10), (2, 20), (3, -5)")
        self.compare(
            "SELECT a + b AS total FROM jit_pairs WHERE a > 0", ("jit_pairs",)
        )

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
        assert self.rows(SUPPORTED) == native


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--extension",
        type=Path,
        default=Path(__file__).resolve().parents[1]
        / "build/provider-jit/loom.duckdb_extension",
    )
    args = parser.parse_args()
    if sys.platform == "darwin":
        sys.setdlopenflags(sys.getdlopenflags() | os.RTLD_GLOBAL)
    duckdb = importlib.import_module("duckdb")
    assert duckdb.__version__ == "1.5.3"
    with tempfile.TemporaryDirectory(prefix="loom-execution-provider-") as directory:
        with duckdb.connect(config={"allow_unsigned_extensions": "true"}) as connection:
            connection.execute("LOAD " + quote(args.extension.resolve()))
            connection.execute((ROOT / "assets/plans/orders.sql").read_text())
            suite = Suite(connection, Path(directory))
            suite.run()
    print(f"PASS {suite.comparisons} native/loom_query/loom_plan execution-provider comparisons")
