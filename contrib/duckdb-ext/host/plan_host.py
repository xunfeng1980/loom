# /// script
# requires-python = ">=3.10"
# dependencies = ["duckdb==1.5.3"]
# ///
"""Trusted DuckDB host. Only the raw bytes passed to execute() are untrusted."""

import argparse
from collections import deque
from contextlib import AbstractContextManager
from dataclasses import asdict, dataclass
import hashlib
import json
import os
from pathlib import Path
import re
import sys
import threading
import time

# Match the macOS CLI's dynamic lookup of DuckDB C++ symbols.
if sys.platform == "darwin":
    flags = sys.getdlopenflags()
    sys.setdlopenflags(flags | os.RTLD_GLOBAL)
import duckdb
if sys.platform == "darwin":
    sys.setdlopenflags(flags)


EXTENSION = Path(__file__).resolve().parents[1] / "build/loom.duckdb_extension"
MAX_PLAN_BYTES = 1 << 20
QUERY = "SELECT * FROM loom_plan_bytes(?::BLOB, tables := ?::VARCHAR[]) LIMIT ?"


@dataclass(frozen=True)
class Decision:
    revision: int
    plan_sha256: str | None
    status: str


def _json(value):
    return json.dumps(value, default=str, allow_nan=False, separators=(",", ":")).encode()


class PlanHost(AbstractContextManager):
    """One trusted policy domain and one private, serialized DuckDB connection."""

    def __init__(self, database: Path, extension: Path = EXTENSION, *,
                 max_rows=1000, max_result_bytes=1 << 20, timeout_seconds=5):
        if duckdb.__version__ != "1.5.3":
            raise RuntimeError("Loom requires DuckDB 1.5.3")
        if min(max_rows, max_result_bytes, timeout_seconds) <= 0:
            raise ValueError("limits must be positive")
        self._max_rows = max_rows
        self._max_bytes = max_result_bytes
        self._timeout = timeout_seconds
        self._execution = threading.Lock()
        self._policy = threading.Lock()
        self._revision = 0
        self._tables = ()
        self._audit = deque(maxlen=128)
        self._db = duckdb.connect(str(database.resolve(strict=True)), read_only=True, config={
            "allow_unsigned_extensions": "true",
            "autoload_known_extensions": "false",
            "autoinstall_known_extensions": "false",
            "threads": "1",
            "memory_limit": "128MiB",
            "max_temp_directory_size": "0B",
        })
        try:
            path = str(extension.resolve(strict=True)).replace("'", "''")
            self._db.execute(f"LOAD '{path}'")
            self._db.execute("""
                SET allow_unsigned_extensions = false;
                SET python_enable_replacements = false;
                SET enable_external_access = false;
                SET lock_configuration = true;
            """)
            # No ATTACH, temp objects, outer CTEs or client-controlled search path.
            self._catalog = self._db.execute("SELECT current_database()").fetchone()[0]
            names = self._db.execute("""
                SELECT table_name FROM duckdb_tables()
                WHERE database_name = current_database() AND schema_name = 'main'
                  AND NOT internal AND NOT temporary
            """).fetchall()
            self._base = {
                name for (name,) in names if re.fullmatch(r"[a-zA-Z_][a-zA-Z_0-9]*", name)
                and not name.lower().startswith("__loom_")
            }
        except BaseException:
            self._db.close()
            raise

    def __exit__(self, *_):
        with self._execution:
            self._db.close()

    def set_tables(self, tables):
        """Trusted side only. Replace all grants, invalidating in-flight replies."""
        if isinstance(tables, str):
            raise ValueError("expected a collection of base table names")
        names = set(tables)
        if not names <= self._base:
            raise ValueError("expected base tables from the trusted main schema")
        grants = set()
        for name in names:
            grants.update((name, f"main.{name}", f"{self._catalog}.main.{name}"))
        with self._policy:
            self._tables = tuple(sorted(grants))
            self._revision += 1

    def audit(self):
        with self._policy:
            return tuple(self._audit)

    def _query(self, plan, grants):
        cursor = self._db.execute(QUERY, [plan, list(grants), self._max_rows + 1])
        columns = [col[0] for col in cursor.description]
        result = bytearray(b'{"status":"ok","columns":' + _json(columns) + b',"rows":[')
        for index in range(self._max_rows + 1):
            row = cursor.fetchone()
            if row is None:
                break
            if index == self._max_rows:
                return "result_limit", None
            if index:
                result.extend(b",")
            result.extend(_json(row))
            if len(result) > self._max_bytes:
                return "result_limit", None
        result.extend(b"]}")
        if len(result) > self._max_bytes:
            return "result_limit", None
        return "ok", bytes(result)

    def execute(self, plan: bytes) -> bytes:
        """Return one complete JSON reply. The caller supplies no SQL or options."""
        with self._execution:
            with self._policy:
                revision, grants = self._revision, self._tables
            digest, result, status = None, None, "invalid_input"
            if type(plan) is bytes and 0 < len(plan) <= MAX_PLAN_BYTES:
                digest = hashlib.sha256(plan).hexdigest()
                deadline = time.monotonic() + self._timeout
                timer = threading.Timer(self._timeout, self._db.interrupt)
                timer.start()
                try:
                    status, result = self._query(plan, grants)
                except (duckdb.Error, TypeError, ValueError, OverflowError, RecursionError):
                    # Binder diagnostics can contain table names, paths and literals.
                    status = "rejected"
                finally:
                    timer.cancel()
                    timer.join()
                if time.monotonic() >= deadline:
                    status = "timeout"
            # Serialize release with policy changes, even for revoke + re-grant.
            with self._policy:
                if revision != self._revision:
                    status = "revoked"
                self._audit.append(Decision(revision, digest, status))
                return result if status == "ok" else _json({"status": status})


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--database", type=Path, required=True)
    parser.add_argument("--extension", type=Path, default=EXTENSION)
    parser.add_argument("--grant", action="append", default=[])
    args = parser.parse_args()
    with PlanHost(args.database, args.extension) as host:
        host.set_tables(args.grant)
        reply = host.execute(sys.stdin.buffer.read(MAX_PLAN_BYTES + 1))
        decision = host.audit()[-1]
        print(json.dumps(asdict(decision)), file=sys.stderr)
        sys.stdout.buffer.write(reply + b"\n")
        return 0 if decision.status == "ok" else 1


if __name__ == "__main__":
    sys.exit(main())
