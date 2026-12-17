# /// script
# requires-python = ">=3.10"
# dependencies = ["duckdb==1.5.3"]
# ///
"""Run against the built Loom extension, using a fresh private DuckDB catalog."""

import argparse
from concurrent.futures import ThreadPoolExecutor
import hashlib
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
from unittest.mock import patch

from plan_host import EXTENSION, MAX_PLAN_BYTES, PlanHost, duckdb

ASSETS = Path(__file__).resolve().parents[3] / "assets"
PLAN = (ASSETS / "plans/orders.substrait").read_bytes()
TABLES = ["orders", "customers"]
OK = {
    "status": "ok",
    "columns": ["area", "revenue", "buyers"],
    "rows": [["north", 54, 2], ["west", 12, 1], [None, 2, 1]],
}


def test_replay(host):
    assert json.loads(host.execute(PLAN)) == {"status": "rejected"}
    host.set_tables(TABLES)
    assert json.loads(host.execute(PLAN)) == OK
    host.set_tables(["orders"])
    assert json.loads(host.execute(PLAN)) == {"status": "rejected"}
    host.set_tables(TABLES)
    assert json.loads(host.execute(PLAN)) == OK

    decisions = host.audit()
    assert {d.plan_sha256 for d in decisions} == {hashlib.sha256(PLAN).hexdigest()}
    assert [(d.revision, d.status) for d in decisions] == [
        (0, "rejected"), (1, "ok"), (2, "rejected"), (3, "ok"),
    ]
    print("PASS same orders Plan under four grant revisions: rejected, ok, rejected, ok")


def test_in_flight(host):
    # Pause after real DuckDB execution, before releasing anything to the caller.
    fetched, resume = threading.Event(), threading.Event()
    query = host._query

    def held_query(*args):
        result = query(*args)
        assert result[0] == "ok"
        fetched.set()
        assert resume.wait(5)
        return result

    with patch.object(host, "_query", held_query), ThreadPoolExecutor(1) as pool:
        response = pool.submit(host.execute, PLAN)
        assert fetched.wait(5)
        host.set_tables([])
        host.set_tables(TABLES)
        resume.set()
        assert json.loads(response.result(timeout=5)) == {"status": "revoked"}
    assert host.audit()[-1].revision == 3
    assert json.loads(host.execute(PLAN)) == OK
    print("PASS in-flight reply discarded across revoke and re-grant")


def test_boundary(host):
    for name in ("missing", "view_x", "any.csv", "temp.main.orders", "main.orders"):
        try:
            host.set_tables([name])
        except ValueError:
            continue
        raise AssertionError(f"invalid grant accepted: {name}")

    # Both substitutions keep Protobuf lengths intact. The hidden base table and
    # the view have the same physical columns as orders.
    assert b"orders" in PLAN
    for payload in (
        PLAN.replace(b"orders", b"secret"),
        PLAN.replace(b"orders", b"view_x"),
        (ASSETS / "foozip/filtered-total.substrait").read_bytes(),
        (ASSETS / "plans/insert-orders.substrait").read_bytes(),
        b"SET enable_external_access=true; SELECT * FROM secret",
        b'{"tables":["secret"],"input":"/tmp/data","sql":"SELECT 1"}',
        b"assets/plans/orders.substrait",
        b"\xff\x00",
    ):
        assert json.loads(host.execute(payload)) == {"status": "rejected"}
    for payload in ("SELECT * FROM secret", b"", b"x" * (MAX_PLAN_BYTES + 1)):
        assert json.loads(host.execute(payload)) == {"status": "invalid_input"}
    assert "secret" not in repr(host.audit())
    assert json.loads(host.execute(PLAN)) == OK
    print("PASS hidden table, views, file input, writes, raw SQL and invalid bytes rejected")


def test_settings(host):
    # Inspect defense in depth on the trusted side. This connection is private.
    settings = dict(host._db.execute("SELECT name, value FROM duckdb_settings()").fetchall())
    for key in ("enable_external_access", "autoload_known_extensions",
                "autoinstall_known_extensions", "python_enable_replacements",
                "allow_unsigned_extensions"):
        assert settings[key] == "false", key
    assert settings["access_mode"] == "read_only"
    assert settings["lock_configuration"] == "true"
    assert settings["max_temp_directory_size"] == "0 bytes"
    assert settings["memory_limit"] == "128.0 MiB"
    for sql in ("SET enable_external_access = true", "SET lock_configuration = false",
                "SELECT * FROM read_blob('assets/plans/orders.substrait')"):
        try:
            host._db.execute(sql)
        except (duckdb.PermissionException, duckdb.InvalidInputException):
            continue
        raise AssertionError(f"host allowed {sql}")
    print("PASS read-only database, locked settings, no external access and bounded DuckDB memory")


def test_limits(database, extension):
    for options, status in (
        ({"max_rows": 2}, "result_limit"),
        ({"max_result_bytes": 80}, "result_limit"),
        ({"timeout_seconds": 1e-6}, "timeout"),
    ):
        with PlanHost(database, extension, **options) as host:
            host.set_tables(TABLES)
            assert json.loads(host.execute(PLAN)) == {"status": status}
            assert host.audit()[-1].status == status
    print("PASS row, JSON byte and deadline limits suppress the entire response")


def test_cli(database, extension):
    command = [sys.executable, str(Path(__file__).with_name("plan_host.py")),
               "--database", str(database), "--extension", str(extension),
               "--grant", "orders", "--grant", "customers"]
    for payload, expected in ((PLAN, OK), (b"--grant secret", {"status": "rejected"})):
        proc = subprocess.run(command, input=payload, capture_output=True, timeout=20)
        assert proc.returncode == (0 if expected == OK else 1), proc.stderr
        assert json.loads(proc.stdout) == expected
        assert json.loads(proc.stderr)["status"] == expected["status"]
    print("PASS subprocess accepts only Plan bytes via stdin")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--extension", type=Path, default=EXTENSION)
    extension = parser.parse_args().extension
    with tempfile.TemporaryDirectory() as work:
        database = Path(work) / "demo.duckdb"
        exported = Path(work) / "count.substrait"
        with duckdb.connect(str(database), config={"allow_unsigned_extensions": "true"}) as db:
            db.execute("LOAD '" + str(extension.resolve()).replace("'", "''") + "'")
            ddl = (ASSETS / "plans/orders.sql").read_text()
            db.execute(ddl.replace("CREATE TEMP TABLE", "CREATE TABLE"))
            db.execute("CREATE TABLE secret AS SELECT * FROM orders")
            db.execute("CREATE VIEW view_x AS SELECT * FROM secret")
            db.execute("CALL loom_compile(?, ?)", ["SELECT count(*) AS n FROM orders", str(exported)])
        with PlanHost(database, extension) as host:
            test_replay(host)
            test_in_flight(host)
            test_boundary(host)
            test_settings(host)
            host.set_tables(["orders"])
            assert json.loads(host.execute(exported.read_bytes())) == {
                "status": "ok", "columns": ["n"], "rows": [[11]],
            }
            host.set_tables([])
            assert json.loads(host.execute(exported.read_bytes())) == {"status": "rejected"}
            print("PASS loom_compile export honored, then revoked")
        test_limits(database, extension)
        test_cli(database, extension)


if __name__ == "__main__":
    main()
