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
OFF = ".mode trash\nCALL loom_audit('off');\n.mode json"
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
    grants = ", tables := [" + ", ".join(map(quote, tables)) + "]" if tables else ""
    return f".mode trash\nCALL loom_audit('audit'{grants});\n.mode json"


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
    script.extend([LOG, "CALL loom_audit_log();", OFF, group + ";", LOG])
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


def check_bound_cases(setup, tables, cases):
    # Compare with audit off, fully granted and missing the last table. Even a
    # denied audit must preserve DuckDB's result, including duplicates and NULLs.
    batch = "\n".join(sql + ";" for sql, _, _ in cases)
    script = [setup, batch, audit(*tables), batch, audit(*tables[:-1]), batch, LOG]
    rows = results(run("\n".join(script)))
    native = [next(rows) for _ in cases]
    for (sql, _, expected), baseline in zip(cases, native):
        assert [tuple(r.values()) for r in baseline] == expected, (sql, baseline)
    for _ in range(2):
        for (sql, _, _), baseline in zip(cases, native):
            actual = next(rows)
            assert actual == baseline, (sql, actual, baseline)
    (log,) = rows
    check_log(log, 2 * len(cases))
    reads = {f"temp.main.{name}" for name in tables}
    for i, (sql, status, _) in enumerate(cases):
        granted, denied = log[i], log[i + len(cases)]
        assert granted["status"] == status, (sql, granted)
        for row in (granted, denied):
            assert set(row["tables"].split(",")) == reads, (sql, row)
        assert denied["status"] == "denied", (sql, denied)
        assert (int(denied["plan_bytes"]) > 0) == (status == "verified"), (sql, denied)


def types_and_joins(load):
    setup = f"""{load}
SET threads=1;
CREATE TEMP TABLE ledger(id INTEGER NOT NULL, acct INTEGER, posted DATE,
                         amount DECIMAL(12,2), fee DECIMAL(5,4));
INSERT INTO ledger VALUES
    (1, 1, '1969-12-31', -12.30,  0.5000),
    (2, 1, '2000-02-29',  42.15, -0.0100),
    (3, 2, NULL,            0.01,  0.0001),
    (4, NULL, '1970-01-01', NULL, NULL);
CREATE TEMP TABLE rates(id INTEGER NOT NULL, acct INTEGER);
INSERT INTO rates VALUES (11, 1), (12, 1), (13, 3), (14, NULL);
"""
    # DuckDB's JSON mode preserves DECIMAL scale as text, even beyond 64 bits.
    typed = [
        (
            "SELECT posted, amount FROM ledger ORDER BY id",
            "verified",
            [
                ("1969-12-31", "-12.30"),
                ("2000-02-29", "42.15"),
                (None, "0.01"),
                ("1970-01-01", None),
            ],
        ),
        (
            """SELECT id FROM ledger WHERE posted >= DATE '1969-12-31'
               AND posted < DATE '2000-02-29' ORDER BY id""",
            "verified",
            [(1,), (4,)],
        ),
        (
            "SELECT id FROM ledger WHERE posted < DATE 'infinity' ORDER BY id",
            "unsupported",
            [(1,), (2,), (4,)],
        ),
        (
            "SELECT DATE '1000-01-01' AS lo, DATE '9999-12-31' AS hi FROM ledger WHERE id=1",
            "verified",
            [("1000-01-01", "9999-12-31")],
        ),
        (
            "SELECT DATE '0999-12-31' AS outside FROM ledger WHERE id=1",
            "unsupported",
            [("0999-12-31",)],
        ),
        (
            "SELECT id FROM ledger WHERE amount >= -12.30 AND amount < 42.15 ORDER BY id",
            "verified",
            [(1,), (3,)],
        ),
        (
            """SELECT -123456789012345678901234567890.12345678 AS wide,
                      CAST(amount AS DECIMAL(38,6)) AS resized FROM ledger WHERE id = 1""",
            "verified",
            [("-123456789012345678901234567890.12345678", "-12.300000")],
        ),
        (
            """SELECT CAST(NULL AS DATE) AS posted, CAST(NULL AS DECIMAL(8,3)) AS amount
               FROM ledger WHERE id = 1""",
            "verified",
            [(None, None)],
        ),
        (
            """SELECT YEAR(posted) AS yr,
                      CASE WHEN acct IN (1, 3) THEN amount ELSE 0.00 END AS adjusted
               FROM ledger ORDER BY id""",
            "verified",
            [(1969, "-12.30"), (2000, "42.15"), (None, "0.00"), (1970, "0.00")],
        ),
        (
            """SELECT SUM(amount) AS total, MIN(posted) AS oldest, MAX(posted) AS latest
               FROM ledger""",
            "verified",
            [("29.86", "1969-12-31", "2000-02-29")],
        ),
        ("SELECT SUM(amount) AS total FROM ledger WHERE id = 4", "verified", [(None,)]),
        (
            """SELECT AVG(amount) AS mean, COUNT(*) AS n, AVG(DISTINCT amount) AS dedup
               FROM ledger""",
            "verified",
            [(2986 / 300, 4, 2986 / 300)],
        ),
        (
            "SELECT AVG(amount) AS mean FROM ledger WHERE id = 4",
            "verified",
            [(None,)],
        ),
        (
            "SELECT AVG(CAST(amount AS DECIMAL(38,2))) AS mean FROM ledger WHERE id = 1",
            "unsupported",
            [(-12.3,)],
        ),
        (
            "SELECT amount * fee AS net FROM ledger ORDER BY id",
            "verified",
            [("-6.150000",), ("-0.421500",), ("0.000001",), (None,)],
        ),
        (
            "SELECT amount + fee AS gross, amount - fee AS net FROM ledger ORDER BY id",
            "verified",
            [
                ("-11.8000", "-12.8000"),
                ("42.1400", "42.1600"),
                ("0.0101", "0.0099"),
                (None, None),
            ],
        ),
        (
            """SELECT CAST(amount AS DECIMAL(38,8)) * CAST(fee AS DECIMAL(38,8)) AS wide
               FROM ledger WHERE id = 1""",
            "verified",
            [("-6.1500000000000000",)],
        ),
        (
            """SELECT SUM(amount) * 0.0001000000 AS threshold,
                      100.00 * SUM(amount) AS pct, 0.5 * SUM(amount) AS half
               FROM ledger""",
            "verified",
            [("0.002986000000", "2986.0000", "14.930")],
        ),
        (
            """SELECT SUM(CASE WHEN acct = 1 THEN 1 ELSE 0 END) AS tally,
                      SUM(DISTINCT acct) AS unique_total,
                      SUM(9223372036854775807::BIGINT) AS wide FROM ledger""",
            "verified",
            [("2", "3", "36893488147419103228")],
        ),
        (
            "SELECT SUM(acct) AS n, SUM(amount) * 0.5 AS v FROM ledger WHERE id = 4",
            "verified",
            [(None, None)],
        ),
        (
            "SELECT SUM(id) AS n FROM ledger WHERE id = 0",
            "verified",
            [(None,)],
        ),
        (
            "SELECT SUM(id)::BIGINT AS n FROM ledger",
            "verified",
            [(10,)],
        ),
        (
            "SELECT amount::HUGEINT AS n FROM ledger WHERE id = 1",
            "unsupported",
            [("-12",)],
        ),
        (
            "SELECT DISTINCT acct FROM ledger ORDER BY acct",
            "verified",
            [(1,), (2,), (None,)],
        ),
        (
            "SELECT DISTINCT ON (acct) acct, amount FROM ledger ORDER BY acct, amount DESC",
            "unsupported",
            [(1, "42.15"), (2, "0.01"), (None, None)],
        ),
    ]
    check_bound_cases(setup, ("ledger",), typed)

    matches = [(1, 11), (1, 12), (2, 11), (2, 12)]
    joins = [
        (
            """SELECT l.id AS i, r.id AS j FROM ledger l
               RIGHT JOIN rates r ON l.acct = r.acct ORDER BY i, j""",
            "verified",
            matches + [(None, 13), (None, 14)],
        ),
        (
            """SELECT l.id AS i, r.id AS j FROM ledger l
               FULL JOIN rates r ON l.acct = r.acct ORDER BY i, j""",
            "verified",
            matches + [(3, None), (4, None), (None, 13), (None, 14)],
        ),
        (
            """SELECT l.id AS i, r.id AS j FROM ledger l
               FULL JOIN rates r ON l.acct IS NOT DISTINCT FROM r.acct ORDER BY i, j""",
            "verified",
            matches + [(3, None), (4, 14), (None, 13)],
        ),
        (
            "SELECT l.id FROM ledger l SEMI JOIN rates r ON l.acct = r.acct ORDER BY l.id",
            "verified",
            [(1,), (2,)],
        ),
        (
            "SELECT l.id FROM ledger l ANTI JOIN rates r ON l.acct = r.acct ORDER BY l.id",
            "verified",
            [(3,), (4,)],
        ),
        (
            "SELECT id, acct IN (SELECT acct FROM rates) AS hit FROM ledger ORDER BY id",
            "verified",
            [(1, True), (2, True), (3, None), (4, None)],
        ),
        (
            "SELECT id FROM ledger WHERE acct NOT IN (SELECT acct FROM rates) ORDER BY id",
            "verified",
            [],
        ),
        (
            """SELECT id FROM ledger WHERE acct NOT IN
               (SELECT acct FROM rates WHERE acct = 4) ORDER BY id""",
            "verified",
            [(1,), (2,), (3,), (4,)],
        ),
        (
            # A correlated IN needs the probe comparison as well as EXISTS.
            """SELECT l.id, l.acct IN
               (SELECT r.acct FROM rates r WHERE r.id = l.id + 10) AS hit
               FROM ledger l ORDER BY l.id""",
            "unsupported",
            [(1, True), (2, True), (3, False), (4, None)],
        ),
        (
            """SELECT l.id FROM ledger l WHERE EXISTS
               (SELECT 1 FROM rates r WHERE l.acct = r.acct) ORDER BY l.id""",
            "verified",
            [(1,), (2,)],
        ),
        (
            """SELECT l.id FROM ledger l WHERE NOT EXISTS
               (SELECT 1 FROM rates r WHERE l.acct = r.acct) ORDER BY l.id""",
            "verified",
            [(3,), (4,)],
        ),
        (
            """SELECT l.id, (SELECT MAX(r.id) FROM rates r WHERE l.acct = r.acct) AS latest
               FROM ledger l ORDER BY l.id""",
            "verified",
            [(1, 12), (2, 12), (3, None), (4, None)],
        ),
        (
            "SELECT id, (SELECT MAX(acct) FROM rates) AS hi FROM ledger ORDER BY id",
            "verified",
            [(1, 3), (2, 3), (3, 3), (4, 3)],
        ),
        (
            """SELECT id, (SELECT acct FROM rates WHERE id = 99) AS missing
               FROM ledger ORDER BY id""",
            "verified",
            [(1, None), (2, None), (3, None), (4, None)],
        ),
        (
            # This guard permits two rows, unlike DuckDB's internal scalar wrapper.
            """SELECT l.id, r.x FROM ledger l CROSS JOIN (
                   SELECT CASE WHEN COUNT(*) > 2 THEN error('wrong threshold')
                               ELSE first(acct) END AS x
                   FROM (SELECT acct FROM rates WHERE acct = 1)
               ) r ORDER BY l.id""",
            "unsupported",
            [(1, 1), (2, 1), (3, 1), (4, 1)],
        ),
        (
            """WITH r AS MATERIALIZED (SELECT id, acct FROM rates)
               SELECT l.id, a.id AS lo, b.id AS hi FROM ledger l
               JOIN r a ON a.acct = l.acct JOIN r b ON b.acct = l.acct AND b.id > a.id
               ORDER BY l.id""",
            "verified",
            [(1, 11, 12), (2, 11, 12)],
        ),
        (
            """SELECT l.id FROM ledger l SEMI JOIN
               (SELECT acct, row_number() OVER (ORDER BY id) AS rn FROM rates) r
               ON l.acct = r.acct AND r.rn = 1 ORDER BY l.id""",
            "unsupported",
            [(1,), (2,)],
        ),
    ]
    check_bound_cases(setup, ("ledger", "rates"), joins)
    # LeftSingle raises for multiple matches. DuckDB may pick either row
    # under this setting. Both matches have the same acct for a stable result.
    multi_match = (
        """SELECT l.id, (SELECT r.acct FROM rates r WHERE l.acct = r.acct) AS matched
           FROM ledger l ORDER BY l.id""",
        "unsupported",
        [(1, 1), (2, 1), (3, None), (4, None)],
    )
    check_bound_cases(
        setup + "SET scalar_subquery_error_on_multiple_rows = false;",
        ("ledger", "rates"),
        [multi_match],
    )
    print(
        f"PASS {len(typed)} DATE, DECIMAL and DISTINCT cases, {len(joins) + 1} join cases"
    )


def tpch_fixture():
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
    # Include every distinct read, even inside subqueries and CTEs or when
    # translation stops at an unsupported node before visiting its children.
    expected_reads = {
        1: "lineitem",
        2: "nation part partsupp region supplier",
        3: "customer lineitem orders",
        4: "lineitem orders",
        5: "customer lineitem nation orders region supplier",
        6: "lineitem",
        7: "customer lineitem nation orders supplier",
        8: "customer lineitem nation orders part region supplier",
        9: "lineitem nation orders part partsupp supplier",
        10: "customer lineitem nation orders",
        11: "nation partsupp supplier",
        12: "lineitem orders",
        13: "customer orders",
        14: "lineitem part",
        15: "lineitem supplier",
        16: "part partsupp supplier",
        17: "lineitem part",
        18: "customer lineitem orders",
        19: "lineitem part",
        20: "lineitem nation part partsupp supplier",
        21: "lineitem nation orders supplier",
        22: "customer orders",
    }
    return tpch_load, queries, tables, expected_reads


def tpch(load):
    tpch_load, queries, tables, expected_reads = tpch_fixture()
    on = audit(*tables)
    batch = "\n".join(q["query"].strip() for q in queries)
    # Compare every row in a single in-memory database before measuring warmed pairs.
    script = [
        load,
        tpch_load,
        "SET threads=1;",
        ".mode trash",
        "CALL dbgen(sf=0.01);",
        OFF,
        batch,
        on,
        batch,
        LOG,
        ".print TIMINGS",
    ]
    modes = [OFF, on, on, OFF] * 4
    for mode in modes:
        script.extend([mode, ".mode trash", ".timer on", batch, ".timer off"])
    output, timings = run("\n".join(script)).split("TIMINGS\n")
    rows = results(output)
    baseline = [next(rows) for _ in queries]
    for q, expected in zip(queries, baseline):
        assert next(rows) == expected, f"Q{q['query_nr']} changed with audit enabled"
    (log,) = rows
    check_log(log, len(queries))
    verified = set()
    for q, row in zip(queries, log):
        nr = q["query_nr"]
        reads = {t.strip() for t in row["tables"].split(",")}
        required = {f"memory.main.{t}" for t in expected_reads[nr].split()}
        assert reads == required, (nr, row)
        assert row["status"] in ("verified", "unsupported"), (nr, row)
        if row["status"] == "verified":
            verified.add(nr)
        print(
            f"Q{nr:02} {row['status']:11} {int(row['audit_us']):5} us  "
            f"{row['tables']}  {row['reason']}"
        )
    counts = Counter(row["status"] for row in log)
    print(
        "TPC-H SF 0.01, 22/22 results unchanged,",
        " ".join(f"{s}={counts[s]}" for s in STATUSES),
    )
    print("Verified queries,", ", ".join(f"Q{nr}" for nr in sorted(verified)))
    reasons = Counter(row["reason"] for row in log if row["status"] == "unsupported")
    if reasons:
        print(
            "Unsupported by first reason,",
            ", ".join(f"{k}={v}" for k, v in reasons.items()),
        )
    missing = set(range(1, 23)) - verified
    assert not missing, f"Unverified TPC-H queries: {sorted(missing)}"
    audit_us = [int(row["audit_us"]) for row in log]
    print(
        f"First audit pass across 22 queries took {sum(audit_us)} us, median {median(audit_us)} us"
    )

    # DuckDB's CLI rounds wall times to milliseconds. Report suite estimates only.
    elapsed = re.findall(r"^Run Time \(s\): real ([0-9.]+)", timings, re.MULTILINE)
    n = len(queries)
    assert len(elapsed) == len(modes) * n, len(elapsed)
    samples = {OFF: [], on: []}
    for i, mode in enumerate(modes):
        batch_s = sum(map(float, elapsed[i * n : (i + 1) * n]))
        samples[mode].append(round(batch_s * 1000))
    native, audited = samples[OFF], samples[on]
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
    types_and_joins(load)
    if args.tpch:
        tpch(load)


if __name__ == "__main__":
    main()
