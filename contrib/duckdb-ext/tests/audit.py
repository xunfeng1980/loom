"""Check ordinary DuckDB 1.5.3 SELECTs with audit off/on. Add --tpch for SF 0.01."""

import argparse
from collections import Counter
import json
import os
from pathlib import Path
import re
from statistics import median
import subprocess


ROOT = Path(__file__).resolve().parents[3]
EXTENSION = ROOT / "contrib/duckdb-ext/build/loom.duckdb_extension"
LOCAL = ROOT / ".tools/duckdb"
DUCK = os.getenv("DUCKDB_CLI") or (LOCAL if LOCAL.exists() else "duckdb")
LOG = "SELECT * FROM loom_audit_log() ORDER BY id;"
STATUSES = ("verified", "denied", "unsupported", "rejected", "error")


def quote(value):
    return "'" + str(value).replace("'", "''") + "'"


def run(sql, expect_denied=False):
    process = subprocess.run(
        [DUCK, "-unsigned", "-no-init", "-batch", "-bail", "-json"],
        input=sql,
        text=True,
        capture_output=True,
        timeout=90,
    )
    if expect_denied:
        assert process.returncode == 1 and "denied" in process.stderr, process.stderr
    elif process.returncode:
        raise AssertionError(
            process.stderr or f"DuckDB exited with {process.returncode}"
        )
    return process.stdout


def results(output):
    # The CLI emits a separate JSON array for each statement, including empty results.
    reader = json.JSONDecoder()
    while output:
        rows, end = reader.raw_decode(output)
        yield rows
        output = output[end:].lstrip()


def audit(*tables):
    options = (
        "'audit', tables := [" + ", ".join(map(quote, tables)) + "]"
        if tables
        else "'off'"
    )
    return f".mode trash\nCALL loom_audit({options});\n.mode json"


def check_log(log, count):
    assert len(log) == count, (len(log), count, log)
    # DuckDB's JSON writer quotes UBIGINTs to preserve their full precision.
    ids = [int(row["id"]) for row in log]
    assert ids == sorted(set(ids)), ids
    for row in log:
        assert row["status"] in STATUSES and int(row["audit_us"]) >= 0, row
        if row["status"] == "verified":
            assert int(row["plan_bytes"]) > 0, row
        else:
            assert row["reason"], row


def check_retention(setup):
    # Only the newest 128 records survive. The two distinct final reads also
    # check that unsupported and denied diagnostics omit query text and literals.
    script = [
        setup,
        audit("orders"),
        ".mode trash",
        "SELECT customer FROM orders;\n" * 128,
        "SELECT concat(customer, 'private-literal') AS private_alias FROM orders;",
        "SELECT region FROM customers WHERE region = 'private-literal';",
        ".mode json",
        LOG,
    ]
    output = run("\n".join(script))
    assert "private-literal" not in output and "private_alias" not in output
    log = json.loads(output)
    check_log(log, 128)
    assert [int(row["id"]) for row in log] == list(range(3, 131))
    assert [row["status"] for row in log[-2:]] == ["unsupported", "denied"]


def smoke(load):
    setup = load + (ROOT / "assets/plans/orders.sql").read_text()
    # Create a second table behind the temporary one to exercise qualified grants.
    setup += """
CREATE TABLE memory.main.orders(customer INTEGER);
INSERT INTO memory.main.orders VALUES (99);
"""
    group = """SELECT c.region, COUNT(*) AS paid_orders
               FROM orders o JOIN customers c ON o.customer = c.id
               WHERE o.paid GROUP BY c.region ORDER BY paid_orders DESC, c.region LIMIT 3"""
    wrapped = """SELECT c.region, COUNT(*) AS paid_orders
                 FROM loom_query('SELECT customer FROM orders WHERE paid', tables := ['orders']) o
                 JOIN customers c ON o.customer = c.id
                 GROUP BY c.region ORDER BY paid_orders DESC, c.region LIMIT 3"""
    left = """SELECT o.customer, c.region FROM orders o
              LEFT JOIN customers c ON o.customer = c.id ORDER BY o.customer"""
    filtered_left = """SELECT o.customer, c.region FROM orders o
                       LEFT JOIN customers c ON o.customer = c.id
                           AND c.region NOT LIKE '%north%'
                       ORDER BY o.customer"""
    wrapped_left = """SELECT o.customer, c.region
                      FROM loom_query('SELECT customer FROM orders', tables := ['orders']) o
                      LEFT JOIN customers c ON o.customer = c.id ORDER BY o.customer"""
    shadow = """WITH orders AS (SELECT id AS customer FROM customers)
                SELECT customer FROM orders"""
    orders = {"temp.main.orders"}
    joined = orders | {"temp.main.customers"}
    both = audit("orders", "customers")
    only = audit("orders")
    exact = audit("temp.main.orders")
    cases = [
        (both, "SELECT * FROM orders", "verified", orders),
        (both, "SELECT * FROM orders WHERE amount > 10", "verified", orders),
        (both, "SELECT customer, amount * 2 AS price FROM orders", "verified", orders),
        (both, group, "verified", joined),
        (both, left, "verified", joined),
        (both, filtered_left, "verified", joined),
        (both, "SELECT sqrt(abs(amount)) AS root FROM orders", "unsupported", orders),
        (only, group, "denied", joined),
        (only, left, "denied", joined),
        (only, wrapped, "denied", joined),
        (only, wrapped_left, "denied", joined),
        (only, shadow, "denied", {"temp.main.customers"}),
        (exact, "SELECT customer FROM orders", "verified", orders),
        (
            exact,
            "SELECT customer FROM memory.main.orders",
            "denied",
            {"memory.main.orders"},
        ),
    ]
    native = list(dict.fromkeys(sql for _, sql, _, _ in cases))
    script = [setup, *(sql + ";" for sql in native), LOG]
    previous = None
    for mode, sql, _, _ in cases:
        if mode != previous:
            script.append(mode)
            previous = mode
        script.append(sql + ";")
    script.extend([LOG, "CALL loom_audit_log();", audit(), group + ";", LOG])
    rows = results(run("\n".join(script)))
    baseline = {sql: next(rows) for sql in native}
    assert next(rows) == [], "Audit must start disabled"
    for _, sql, _, _ in cases:
        actual = next(rows)
        assert actual == baseline[sql], (sql, actual, baseline[sql])
        if sql == left:
            assert {"customer": 8, "region": None} in actual, actual
    log, via_call, after_off, retained = rows
    check_log(log, len(cases))
    for (_, sql, status, tables), row in zip(cases, log):
        assert row["status"] == status, (sql, row)
        assert {t.strip() for t in row["tables"].split(",")} == tables, (sql, row)
        if status == "denied" and sql in (group, left):
            # Native joins reach verification even when table grants are missing.
            assert int(row["plan_bytes"]) > 0, row
        if sql in (wrapped, wrapped_left):
            # The generated materialized CTE still exposes both reads.
            assert int(row["plan_bytes"]) == 0 and "unmapped" in row["reason"], row
    assert sorted(via_call, key=lambda row: int(row["id"])) == log == retained
    assert after_off == baseline[group] == baseline[wrapped]
    assert baseline[left] == baseline[wrapped_left]
    unmatched = [r["customer"] for r in baseline[filtered_left] if r["region"] is None]
    assert unmatched == [2, 2, 2, 6, 8], unmatched
    # A fresh CLI session starts without the earlier connection's state.
    fresh, empty_log = results(run(setup + group + ";\n" + LOG))
    assert fresh == baseline[group] and empty_log == []
    # The explicit wrapper still enforces its own grants before post-bind audit.
    run(
        f"{setup}{both}\nSELECT * FROM loom_query({quote(group)}, tables := ['orders']);",
        expect_denied=True,
    )
    check_retention(setup)
    print(
        f"PASS {len(cases)} unchanged SELECT results, log retention and redaction, session and inner grant checks"
    )


def tpch(load):
    local = ROOT / "target/loom-audit-tools"
    directory = os.getenv("DUCKDB_EXTENSION_DIRECTORY") or (
        local if local.is_dir() else None
    )
    tpch_load = f"SET extension_directory = {quote(directory)};\n" if directory else ""
    tpch_load += "LOAD tpch;\n"
    queries = json.loads(
        run(tpch_load + "SELECT * FROM tpch_queries() ORDER BY query_nr;")
    )
    assert [q["query_nr"] for q in queries] == list(range(1, 23))
    batch = "\n".join(q["query"].strip() for q in queries)
    tables = (
        "customer",
        "lineitem",
        "nation",
        "orders",
        "part",
        "partsupp",
        "region",
        "supplier",
    )
    on = audit(*tables)
    base_tables = {f"memory.main.{table}" for table in tables}
    off = audit()
    # Compare every row in a single in-memory database before measuring warmed pairs.
    script = [
        load,
        tpch_load,
        "SET threads=1;",
        ".mode trash",
        "CALL dbgen(sf=0.01);",
        off,
        batch,
        on,
        batch,
        LOG,
        ".print TIMINGS",
    ]
    modes = [off, on, on, off] * 4
    for mode in modes:
        script.extend([mode, ".mode trash", ".timer on", batch, ".timer off"])
    output, timings = run("\n".join(script)).split("TIMINGS\n")
    rows = results(output)
    baseline = [next(rows) for _ in queries]
    for q, expected in zip(queries, baseline):
        assert next(rows) == expected, f"Q{q['query_nr']} changed with audit enabled"
    (log,) = rows
    check_log(log, len(queries))
    for q, row in zip(queries, log):
        reads = {t.strip() for t in row["tables"].split(",")}
        assert reads <= base_tables and reads, (q["query_nr"], row)
        if q["query_nr"] == 13:
            assert row["status"] == "verified", row
            assert reads == {"memory.main.customer", "memory.main.orders"}, row
        print(
            f"Q{q['query_nr']:02} {row['status']:11} {int(row['audit_us']):5} us  "
            f"{row['tables']}  {row['reason']}"
        )
    counts = Counter(row["status"] for row in log)
    print(
        "TPC-H SF 0.01, 22/22 results unchanged,",
        " ".join(f"{s}={counts[s]}" for s in STATUSES),
    )
    reasons = Counter(row["reason"] for row in log if row["status"] == "unsupported")
    if reasons:
        print(
            "Unsupported by first reason,",
            ", ".join(f"{k}={v}" for k, v in reasons.items()),
        )
    audit_us = [int(row["audit_us"]) for row in log]
    print(
        f"First audit pass across 22 queries took {sum(audit_us)} us, median {median(audit_us)} us"
    )

    # DuckDB's CLI rounds wall times to milliseconds. Report suite estimates only.
    elapsed = re.findall(r"^Run Time \(s\): real ([0-9.]+)", timings, re.MULTILINE)
    n = len(queries)
    assert len(elapsed) == len(modes) * n, len(elapsed)
    samples = {off: [], on: []}
    for i, mode in enumerate(modes):
        batch_s = sum(map(float, elapsed[i * n : (i + 1) * n]))
        samples[mode].append(round(batch_s * 1000))
    native, audited = samples[off], samples[on]
    delta = median(b - a for a, b in zip(native, audited))
    print(
        f"CLI estimate for 22 queries ({len(native)} warm pairs, 1 thread), "
        f"median off {median(native):.1f} ms, on {median(audited):.1f} ms, "
        f"median paired delta {delta:+.1f} ms"
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--extension", type=Path, default=EXTENSION)
    parser.add_argument(
        "--tpch", action="store_true", help="also run all 22 queries using LOAD tpch"
    )
    args = parser.parse_args()
    load = f"LOAD {quote(args.extension.resolve())};\n"
    smoke(load)
    if args.tpch:
        tpch(load)


if __name__ == "__main__":
    main()
