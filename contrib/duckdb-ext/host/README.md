# A trusted host for DuckDB plans

An agent submits one binary Substrait Plan. The host owns the database,
Loom extension, grants and SQL statement. It checks every request through
`loom_plan_bytes` using the current grants. A denied request returns **no
rows**. [Ordinary SQL audit](../README.md) still allows the original query.

## Try it

[Build the extension](../../../docs/duckdb.md#build-and-test) and run from
the repository root with `uv`. The script pins DuckDB 1.5.3, prepares a
temporary database and exercises both the Python host and stdin interface.

```sh
uv run contrib/duckdb-ext/host/test_host.py
```

The test replays the same [orders plan](../../../assets/plans/orders.substrait)
under four host policies. The successful responses contain north 54, west
12 and an unmatched group with 2.

| Revision | Grants | Status |
| ---: | --- | --- |
| 0 | none | rejected |
| 1 | orders, customers | ok |
| 2 | orders | rejected |
| 3 | orders, customers | ok |

For a database that already contains the two tables, the trusted application
can launch a one-shot worker. It fixes the command line and passes only the
agent's bytes via stdin. The worker prints one JSON reply to stdout and a
decision to stderr. A rejection exits with status 1.

```sh
uv run contrib/duckdb-ext/host/plan_host.py --database sales.duckdb \
  --grant orders --grant customers < assets/plans/orders.substrait
```

For dynamic grants, run the following **inside the trusted application**
with this directory on the Python import path. On macOS import `plan_host`
before DuckDB so the extension can resolve DuckDB's C++ symbols.

```python
from pathlib import Path
from plan_host import PlanHost

plan = Path("assets/plans/orders.substrait").read_bytes()
with PlanHost(Path("sales.duckdb")) as host:
    host.set_tables(["orders", "customers"])
    print(host.execute(plan))       # JSON bytes with columns and rows
    host.set_tables(["orders"])
    print(host.execute(plan))       # b'{"status":"rejected"}'
    host.set_tables([])             # revoke all table grants
```

## Enforcement boundary

- Only `execute(plan_bytes)` is a request. Keep Python, the worker command,
  configuration, database, extension and connection inaccessible to the
  agent. A process allowed to run its own SQL or Python can bypass the host.
  The host provides neither OS isolation nor caller authentication.
- Use one private instance per policy domain with a trusted, read-only
  DuckDB catalog. Grant exact short names of ordinary `main` base tables.
  Only ASCII identifiers with letters, digits and underscores are accepted.
  The host derives the corresponding schema and catalog names. Views and
  arbitrary aliases cannot be granted. Grants cover all columns and rows.
- Requests run serially. Each snapshots the grants at execution start.
  `set_tables` replaces grants and increments a revision even on re-grant.
  Result release and policy changes share a lock. If the revision changed,
  the host discards the entire pending reply as `revoked`. Computation may
  finish. Already released replies cannot be recalled.
- The host loads the trusted extension, disables external access, unsigned
  loading, automatic extension loading and Python replacement scans, then
  locks settings. The fixed SQL has no file input, outer CTE or client SQL.
- Defaults are a 1 MiB Plan, one DuckDB thread, a 128 MiB DuckDB memory
  limit, no disk spill, a five-second execution deadline and at most 1,000
  rows and 1 MiB of JSON per successful reply. Oversized results are
  discarded. The deadline requests a DuckDB interrupt and suppresses late
  results. It excludes queue time and cannot forcibly stop native code.
  The memory limit does not bound total process memory.
- The host keeps 128 decisions in memory. These contain a policy revision,
  a SHA-256 digest for valid-sized inputs and a status. Raw plans, data
  and SQL diagnostics stay out of the log. JSON uses strings for dates,
  decimals and other values without native JSON types.
