# /// script
# requires-python = ">=3.10"
# dependencies = ["duckdb==1.5.3"]
# ///
"""Check separate sessions on one DuckDB instance with the extension loaded once."""

import argparse
import importlib
import os
from pathlib import Path
import sys


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--extension",
        type=Path,
        default=Path(__file__).resolve().parents[1] / "build/loom.duckdb_extension",
    )
    extension = parser.parse_args().extension.resolve()
    # Match the macOS CLI's dynamic lookup of DuckDB C++ symbols.
    if sys.platform == "darwin":
        sys.setdlopenflags(sys.getdlopenflags() | os.RTLD_GLOBAL)
    duckdb = importlib.import_module("duckdb")
    assert duckdb.__version__ == "1.5.3"
    with duckdb.connect(config={"allow_unsigned_extensions": "true"}) as a:
        a.execute("LOAD '" + str(extension).replace("'", "''") + "'")
        a.execute("CREATE TABLE orders(i INTEGER); INSERT INTO orders VALUES (123)")
        with a.cursor() as b:
            query = "SELECT i FROM orders"
            log = "SELECT id, status FROM loom_audit_log() ORDER BY id"
            a.execute("CALL loom_audit('audit', tables := ['orders'])")
            assert a.execute(query).fetchall() == b.execute(query).fetchall() == [(123,)]
            assert a.execute(log).fetchall() == [(1, "verified")]
            assert b.execute(log).fetchall() == []
            b.execute("CALL loom_audit('audit')")
            assert b.execute(query).fetchall() == [(123,)]
            assert b.execute(log).fetchall() == [(1, "denied")]
            assert a.execute(log).fetchall() == [(1, "verified")]
            b.execute("CALL loom_audit('off')")
            assert a.execute(query).fetchall() == b.execute(query).fetchall()
            assert a.execute(log).fetchall() == [(1, "verified"), (2, "verified")]
            assert b.execute(log).fetchall() == [(1, "denied")]
    print("PASS independent audit settings, grants and logs on two connections to one database")


if __name__ == "__main__":
    main()
