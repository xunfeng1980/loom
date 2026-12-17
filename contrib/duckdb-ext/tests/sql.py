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

ROOT = Path(__file__).resolve().parents[3]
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
    assert sum(rel.HasField("root") for rel in plan.relations) == 1
    assert set(reads(plan)) == set(tables)
    for allowed in (tables, tables[:-1]):
        flags = [arg for table in allowed for arg in ("--table", table)]
        p = subprocess.run(
            [CLI, "verify-plan", path, *flags],
            capture_output=True,
            text=True,
            timeout=30,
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
            [
                DUCK,
                "-no-init",
                "-unsigned",
                "-batch",
                "-bail",
                "-csv",
                "-nullvalue",
                r"\N",
            ],
            input=self.load + SETUP + "\n" + sql,
            capture_output=True,
            text=True,
            timeout=30,
            cwd=ROOT,
        )
        if error:
            assert p.returncode == 1 and re.search(error, p.stderr, re.I), (
                sql[:200],
                p.stderr,
            )
            assert p.stdout == self.snapshot, (sql[:200], p.stdout, p.stderr)
            self.rejected += 1
        elif p.returncode:
            raise AssertionError((sql[:200], p.stderr))
        return p.stdout

    def compare(self, sql, tables=("orders",)):
        path = self.work / f"order's {self.passed}.substrait"
        result = self.run(export(sql, path))
        size = verify(path, tables)
        assert list(csv.reader(result.splitlines())) == [
            ["path", "bytes"],
            [str(path), str(size)],
        ]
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
            "SELECT * FROM orders WHERE amount",
            "SELECT DISTINCT amount FROM orders",
            "SELECT * FROM (SELECT * FROM orders) t",
            "SELECT SUM(amount) FROM orders",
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
        self.compare("SELECT * FROM temp.main.orders", ("temp.main.orders",))
        self.compare(
            "WITH totals AS (SELECT customer, SUM(amount) AS total FROM orders GROUP BY customer) "
            "SELECT customer, total FROM totals ORDER BY customer"
        )
        self.compare(
            "SELECT customer, amount FROM orders WHERE EXISTS "
            "(SELECT 1 FROM customers WHERE id = orders.customer)",
            ("orders", "customers"),
        )
        self.compare(
            "SELECT id FROM customers WHERE region = 'east' ORDER BY id", ("customers",)
        )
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
        prepared = self.run(
            "PREPARE test AS " + query(FILTER) + outer + "; EXECUTE test;"
        )
        assert prepared == expected
        print(
            "  Outer filter, CTE shadowing, prepared queries and uncommitted data passed"
        )

        path = self.work / "absent.substrait"
        pending = f"SELECT * FROM loom_compile({quote(FILTER)}, {quote(path)});"
        self.run("EXPLAIN " + pending + " PREPARE test AS " + pending)
        self.run(export("DELETE FROM orders", path), "rejected")
        self.run(
            "SET enable_external_access=false; " + export(FILTER, path),
            "access|disabled",
        )
        assert not path.exists()
        path.write_bytes(b"keep")
        self.run(export(FILTER, path), "exist|open|create")
        assert path.read_bytes() == b"keep"
        self.run(export(FILTER, "https://invalid.example/test"), "local output")
        self.run(f"SELECT * FROM loom_query({quote(FILTER)});", "denied")
        self.run(query(GROUP) + ";", "denied")
        self.run(query("SELECT * FROM missing") + ";", "denied")
        self.run(query("SELECT * FROM main.orders") + ";", "denied")
        self.run(
            query("SELECT * FROM orders WHERE EXISTS (FROM customers)") + ";", "denied"
        )
        self.run(query("WITH x AS (FROM customers) SELECT * FROM x") + ";", "denied")
        self.run(
            "CREATE TEMP MACRO sum(i) AS 42; "
            + query("SELECT SUM(amount) FROM orders")
            + ";",
            "built-in function",
        )
        self.run(
            "CREATE TABLE __loom_private(i INT); "
            + query("SELECT * FROM __loom_private", ["__loom_private"])
            + ";",
            "base table identifier",
        )
        self.run("SELECT * FROM loom_query(NULL);", "requires")
        self.run(
            f"SELECT * FROM loom_query({quote(FILTER)}, tables := [NULL]);", "requires"
        )
        self.run(
            "CREATE TEMP VIEW v AS FROM orders; "
            + query("SELECT * FROM v", ["v"])
            + ";",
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
            "SELECT amount FROM read_csv('missing')",
            "SELECT * FROM orders WHERE EXISTS (SELECT * FROM read_parquet('missing'))",
            "WITH x AS (FROM query('FROM orders')) SELECT * FROM orders",
            "SELECT * FROM orders ORDER BY (SELECT count(*) FROM read_csv('missing'))",
            "SELECT count(*) OVER () AS n FROM orders",
            "SELECT count(*) AS n, amount FROM orders",
            "SELECT * FROM orders LIMIT -1",
            "SELECT * FROM orders LIMIT 5 PERCENT",
            "SELECT * FROM orders WHERE amount > ?",
            'SELECT * FROM "main.orders"',
            "SELECT * FROM 'missing.csv'",
            "SELECT * FROM orders UNION ALL SELECT * FROM orders",
            "SELECT getvariable('x') FROM orders",
            "SELECT * FROM query('SELECT * FROM orders')",
            "SELECT * FROM orders TABLESAMPLE 1",
            "DELETE FROM orders",
            "SELECT * FROM orders; DROP TABLE orders",
            "SELECT read_blob('invalid') AS b FROM orders",
            "SELECT * FROM read_csv('invalid')",
            "SELECT missing FROM orders",
            "SELECT * FROM orders WHERE paid OR " + "NOT " * 100 + "paid",
            "SELECT * FROM orders o JOIN orders p ON o.customer=p.customer WHERE paid",
        ]:
            self.run(query(sql) + ";", "Loom rejected")
        print(
            f"PASS {self.passed} native/inline/export comparisons, {self.rejected} expected rejections"
        )


def tpch(suite, scale):
    # Share the audit fixture and its independent expected table inventory.
    from audit import results, run, tpch_fixture

    setup, queries, _, expected = tpch_fixture()
    init = [
        suite.load,
        setup,
        "SET threads=1;",
        ".mode trash",
        f"CALL dbgen(sf={scale});",
        ".mode json",
    ]
    script = init.copy()
    replay = init.copy()
    plans = []

    def compare(statement):
        return [
            f"SELECT column_name, column_type FROM (DESCRIBE {statement});",
            f"{statement};",
        ]

    for item in queries:
        nr = item["query_nr"]
        sql = item["query"].strip().rstrip(";")
        path = suite.work / f"q{nr}.substrait"
        tables = expected[nr].split()
        plans.append((nr, path, tables))
        script.append(export(sql, path))
        script.extend(compare(sql))
        script.extend(compare(query(sql, tables)))
        replay.extend(
            compare(f"SELECT * FROM loom_plan({quote(path)}, tables := {tables})")
        )

    inline = results(run("\n".join(script)))
    # A fresh database also checks that exported names are portable.
    saved = results(run("\n".join(replay)))
    for nr, path, tables in plans:
        [info] = next(inline)
        assert int(info["bytes"]) == verify(path, tables) > 0, nr
        schema, rows = next(inline), next(inline)
        for name, stream in (("loom_query", inline), ("loom_plan", saved)):
            assert next(stream) == schema, (nr, name, "output schema")
            actual = next(stream)
            assert actual == rows, (nr, name, "results", len(rows), len(actual))
    assert not list(inline) and not list(saved)
    print(
        f"PASS TPC-H SF {scale}, 22/22 native, loom_query and loom_compile → loom_plan schemas and rows"
    )


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--extension", type=Path, default=EXTENSION)
    parser.add_argument(
        "--tpch", action="store_true", help="verify all 22 TPC-H queries"
    )
    parser.add_argument("--scale", choices=("0.01", "0.1"), default="0.01")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="loom-sql-") as directory:
        suite = Suite(Path(directory), args.extension.resolve())
        suite.exercise()
        if args.tpch:
            tpch(suite, args.scale)
