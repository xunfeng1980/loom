# /// script
# requires-python = ">=3.10"
# dependencies = ["substrait-protobuf==0.110.0"]
# ///
"""Compare SQL, inline compilation, and exported 0.110.0 plans on DuckDB 1.5.3."""

import argparse
import csv
import os
from pathlib import Path
import re
import subprocess
import tempfile

from substrait.algebra_pb2 import Rel
from substrait.plan_pb2 import Plan

ROOT = Path(__file__).resolve().parents[1]
EXTENSION = ROOT / "contrib/duckdb-ext/build/loom.duckdb_extension"
LOCAL = ROOT / ".tools/duckdb"
DUCK = os.getenv("DUCKDB_CLI") or (LOCAL if LOCAL.exists() else "duckdb")
CLI = ROOT / "target/release/loom"
SETUP = (
    (ROOT / "assets/plans/orders.sql").read_text()
    + """
CREATE SCHEMA sales;
CREATE TABLE sales.prices(id BIGINT, price DOUBLE);
INSERT INTO sales.prices VALUES (1, NULL), (2, 2.5), (3, -1.25);
"""
)
FILTER = "SELECT * FROM orders WHERE amount > 10"
GROUP = """SELECT c.region, COUNT(*) AS paid_orders
           FROM orders o JOIN customers c ON o.customer = c.id
           WHERE o.paid GROUP BY c.region ORDER BY paid_orders DESC, c.region LIMIT 3"""


def quote(s):
    return "'" + str(s).replace("'", "''") + "'"


def export(sql, path):
    return f"CALL loom_compile({quote(sql)}, {quote(path)});"


def query(sql, grants=("orders",)):
    return f"SELECT * FROM loom_query({quote(sql)}, tables := {list(grants)})"


def reads(message):
    if isinstance(message, Rel) and message.HasField("read"):
        yield ".".join(message.read.named_table.names)
    for field, child in message.ListFields():
        if field.message_type:
            for item in child if field.is_repeated else [child]:
                yield from reads(item)


def verify(path, tables):
    data = path.read_bytes()
    plan = Plan.FromString(data)
    v = plan.version
    assert (v.major_number, v.minor_number, v.patch_number) == (0, 110, 0)
    assert len(plan.relations) == 1 and plan.relations[0].HasField("root")
    assert list(reads(plan)) == list(tables)
    for allowed in (tables, tables[:-1]):
        flags = [arg for table in allowed for arg in ("--table", table)]
        p = subprocess.run(
            [CLI, "verify-plan", path, *flags], capture_output=True, text=True, timeout=30
        )
        if allowed == tables:
            assert p.returncode == 0, p.stderr
        else:
            assert p.returncode == 1 and "denied" in p.stderr, p.stderr
    return len(data)


class Suite:
    def __init__(self, work, extension):
        self.work = work
        self.load = f"LOAD {quote(extension)};\n"
        self.passed = self.rejected = 0
        self.snapshot = self.run("SELECT * FROM orders ORDER BY ALL;")

    def run(self, sql, error=None):
        # Continue in the same session after a rejection to check for mutations.
        if error:
            sql = ".bail off\n" + sql + "\nSELECT * FROM orders ORDER BY ALL;\n"
        p = subprocess.run(
            [DUCK, "-no-init", "-unsigned", "-batch", "-bail", "-csv", "-nullvalue", r"\N"],
            input=self.load + SETUP + "\n" + sql,
            capture_output=True,
            text=True,
            timeout=30,
            cwd=ROOT,
        )
        if error:
            assert p.returncode == 1 and re.search(error, p.stderr, re.I), (sql[:200], p.stderr)
            assert p.stdout == self.snapshot, (sql[:200], p.stdout, p.stderr)
            self.rejected += 1
        elif p.returncode:
            raise AssertionError((sql[:200], p.stderr))
        return p.stdout

    def compare(self, sql, tables=("orders",)):
        path = self.work / f"order's {self.passed}.substrait"
        result = self.run(export(sql, path))
        size = verify(path, tables)
        assert list(csv.reader(result.splitlines())) == [["path", "bytes"], [str(path), str(size)]]
        replay = f"SELECT * FROM loom_plan({quote(path)}, tables := {list(tables)})"

        def results(statement):
            # Compare output schema and duplicate rows, preserving explicit order.
            order = "" if "ORDER BY" in sql.upper() else " ORDER BY ALL"
            return self.run(
                f"SELECT column_name, column_type FROM (DESCRIBE {statement});\n{statement}{order};"
            )

        native = results(sql)
        for statement in [query(sql, tables), replay]:
            actual = results(statement)
            assert actual == native, (statement, actual, native)
        self.passed += 1
        print(f"  {size:4} bytes  {' '.join(sql.split())}")

    def exercise(self):
        for sql in [
            FILTER,
            "SELECT * FROM orders",
            "SELECT customer, amount * 2 AS price FROM orders WHERE paid ORDER BY price, customer",
            "SELECT customer FROM orders WHERE paid AND amount IS NULL",
            "SELECT COUNT(*) AS n, COUNT(amount) AS amounts FROM orders",
            "SELECT customer, SUM(amount)::BIGINT AS total FROM orders GROUP BY customer ORDER BY customer",
            "SELECT COUNT(*), COUNT(amount), MIN(amount), MAX(customer), "
            "CAST(sum(amount) AS BIGINT) AS total FROM orders",
            'SELECT o.*, o.amount - 1 AS "net amount" FROM orders o WHERE NOT o.paid OR o.amount IS NOT NULL',
        ]:
            self.compare(sql)
        self.compare(GROUP, ("orders", "customers"))
        self.compare("SELECT id FROM customers WHERE region = 'east' ORDER BY id", ("customers",))
        self.compare("SELECT * FROM main.orders WHERE amount > 100", ("main.orders",))

        self.compare(
            "SELECT count(DISTINCT o.customer) AS buyers, c.region, sum(o.amount * 2)::BIGINT AS revenue "
            "FROM orders o INNER JOIN customers c ON o.customer = c.id WHERE NOT o.paid OR c.region <> 'O''Hara' "
            "GROUP BY c.region ORDER BY revenue DESC NULLS FIRST, region LIMIT 3 OFFSET 1",
            ("orders", "customers"),
        )
        self.compare(
            "SELECT avg(price), sum(price) FROM sales.prices WHERE id > 1 AND price >= -2",
            ("sales.prices",),
        )

        # This ordinary outer JOIN is controlled by DuckDB. Moving it inside
        # loom_query requires both grants, as verified below.
        source = query("SELECT customer FROM orders WHERE paid")
        joined = f"""SELECT c.region, COUNT(*) AS paid_orders FROM ({source}) o
                     JOIN customers c ON o.customer = c.id
                     GROUP BY c.region ORDER BY paid_orders DESC, c.region LIMIT 3"""
        assert self.run(joined + ";") == self.run(GROUP + ";")
        outer = " AS q WHERE q.amount < 30 ORDER BY q.amount"
        expected = self.run(f"SELECT * FROM ({FILTER})" + outer + ";")
        assert self.run(query(FILTER) + outer + ";") == expected
        # Resolving the base table by its final name alone would allow a CTE
        # to replace the object whose schema was inspected.
        shadow = "WITH orders AS (SELECT 9 AS customer, 17 AS amount, true AS paid) "
        assert self.run(shadow + query(FILTER) + outer + ";") == expected
        assert (
            self.run(
                "BEGIN; INSERT INTO orders VALUES (9, 250, true); SET enable_external_access=false;"
                + query("SELECT amount FROM orders WHERE amount > 100")
                + "; ROLLBACK;"
            )
            == "amount\n250\n"
        )
        prepared = self.run("PREPARE test AS " + query(FILTER) + outer + "; EXECUTE test;")
        assert prepared == expected
        print("  Outer filter, CTE shadowing, prepared queries and uncommitted data passed")

        path = self.work / "absent.substrait"
        pending = f"SELECT * FROM loom_compile({quote(FILTER)}, {quote(path)});"
        self.run("EXPLAIN " + pending + " PREPARE test AS " + pending)
        self.run(export("DELETE FROM orders", path), "rejected")
        self.run("SET enable_external_access=false; " + export(FILTER, path), "access|disabled")
        assert not path.exists()
        path.write_bytes(b"keep")
        self.run(export(FILTER, path), "exist|open|create")
        assert path.read_bytes() == b"keep"
        self.run(export(FILTER, "https://invalid.example/test"), "local output")
        self.run(f"SELECT * FROM loom_query({quote(FILTER)});", "denied")
        self.run(query(GROUP) + ";", "denied")
        self.run("SELECT * FROM loom_query(NULL);", "requires")
        self.run(f"SELECT * FROM loom_query({quote(FILTER)}, tables := [NULL]);", "requires")
        self.run(
            "CREATE TEMP VIEW v AS FROM orders; " + query("SELECT * FROM v", ["v"]) + ";",
            "base table",
        )
        self.run(
            "CREATE TABLE generated(i INTEGER, j AS (i + 1)); "
            + query("SELECT * FROM generated", ["generated"])
            + ";",
            "generated columns",
        )
        self.run(
            "CREATE TABLE unsupported(i BLOB); "
            + query("SELECT * FROM unsupported", ["unsupported"])
            + ";",
            "unsupported DuckDB column type",
        )
        self.run(query("SELECT * FROM missing", ["missing"]) + ";", "base table")
        self.run(query("SELECT * FROM orders" + " " * 16384) + ";", "16 KiB")
        for sql in [
            "SELECT FROM",
            "DELETE FROM orders",
            "SELECT * FROM orders; DROP TABLE orders",
            "SELECT read_blob('invalid') AS b FROM orders",
            "SELECT * FROM read_csv('invalid')",
            "SELECT missing FROM orders",
            "SELECT SUM(amount) FROM orders",
            "SELECT * FROM (SELECT * FROM orders) t",
            "SELECT * FROM orders WHERE amount",
            "SELECT * FROM orders WHERE paid OR " + "NOT " * 100 + "paid",
            "SELECT * FROM orders o JOIN orders p ON o.customer=p.customer WHERE paid",
            "SELECT DISTINCT amount FROM orders",
        ]:
            self.run(query(sql) + ";", "Loom rejected")
        print(
            f"PASS {self.passed} native/inline/export comparisons, {self.rejected} expected rejections"
        )


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--extension", type=Path, default=EXTENSION)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="loom-sql-") as directory:
        Suite(Path(directory), args.extension.resolve()).exercise()
