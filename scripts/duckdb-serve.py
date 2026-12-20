"""Exercise Loom's connection-local SQL service with real HTTP requests."""

import argparse
from contextlib import contextmanager
import http.client
import json
import os
from pathlib import Path
import select
import socket
import statistics
import subprocess
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]
DUCK = os.getenv("DUCKDB_CLI") or (
    ROOT / ".tools/duckdb" if (ROOT / ".tools/duckdb").exists() else "duckdb"
)
ARGS = [DUCK, "-no-init", "-batch", "-unsigned", "-bail", "-jsonlines"]
START = "CALL loom_serve('127.0.0.1', 0);"
REGISTER = "CALL loom_register('score','assets/udf/clip.substrait');"
ROUTE = "/v1/invoke/score"


def quote(path):
    return "'" + str(path).replace("'", "''") + "'"


@contextmanager
def session(load):
    p = subprocess.Popen(
        ARGS, cwd=ROOT, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True
    )

    def sql(command):
        print(command, file=p.stdin, flush=True)
        if not select.select([p.stdout], [], [], 10)[0]:
            raise TimeoutError(command)
        line = p.stdout.readline()
        assert line, command
        return json.loads(line)

    try:
        print(load, file=p.stdin, flush=True)
        yield sql
    finally:
        p.stdin.close()
        try:
            assert p.wait(timeout=5) == 0
        except subprocess.TimeoutExpired:
            p.kill()
            p.wait()
            raise
        finally:
            p.stdout.close()


def reject(load, sql, reason):
    proc = subprocess.run(
        [*ARGS, "-c", load + sql], cwd=ROOT, capture_output=True, text=True, timeout=10
    )
    assert proc.returncode and reason in proc.stderr, (sql, proc.stderr)


def request(endpoint, payload, status=200, *, path=ROUTE, token=None, method="POST"):
    port = int(endpoint["url"].split(":")[-1])
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=4)
    if token is None:
        token = endpoint["token"]
    headers = {"Content-Type": "application/json"}
    if token:
        headers["Authorization"] = "Bearer " + token
    body = payload if isinstance(payload, bytes) else json.dumps(payload)
    try:
        conn.request(method, path, body, headers)
        response = conn.getresponse()
        data = json.loads(response.read())
        assert response.status == status, (response.status, data)
        return data
    finally:
        conn.close()


def closed(port):
    with socket.socket() as s:
        s.settimeout(2)
        assert s.connect_ex(("127.0.0.1", port)) != 0, "listener still active"


def check(load, backend, port, samples):
    for sql, reason in [
        ("CALL loom_serve('0.0.0.0',0);", "127.0.0.1"),
        ("CALL loom_serve('127.0.0.1',65536);", "invalid Loom service port"),
        ("CALL loom_register('bad/path','missing');", "expected a service name"),
        ("CALL loom_register('bad','assets/quickstart.substrait');", "rejected IR"),
        (REGISTER * 2, "already registered"),
        (
            "".join(REGISTER.replace("'score'", f"'score{i}'") for i in range(33)),
            "registry full",
        ),
        (START * 2, "already running"),
        ("SET enable_external_access=false;" + START, "Permission Error"),
        ("SET enable_external_access=false;" + REGISTER, "Permission Error"),
    ]:
        reject(load, sql, reason)
    print(
        "PASS invalid SQL, rejected IR, duplicate registration, access and binding rules"
    )

    with tempfile.TemporaryDirectory() as work, session(load) as sql:
        artifact = Path(work) / "clip.substrait"
        artifact.write_bytes((ROOT / "assets/udf/clip.substrait").read_bytes())
        assert sql(
            "PREPARE later AS SELECT * FROM loom_register('later','assets/udf/double.substrait');"
            "SELECT count(*)::INT AS n FROM loom_services();"
        ) == {"n": 0}
        row = sql(f"CALL loom_register('score',{quote(artifact)});")
        assert row["backend"] == backend and not row["running"]
        endpoint = sql(f"CALL loom_serve('127.0.0.1',{port});")
        info = sql("CALL loom_services();")
        port = info["port"]
        assert endpoint["url"] == f"http://127.0.0.1:{port}"
        assert info["running"] and info["name"] == "score" and "token" not in info
        assert len(endpoint["token"]) == 64
        reject(load, f"CALL loom_serve('127.0.0.1',{port});", "Cannot start")
        # Replacing the file cannot change an already published plan.
        artifact.write_bytes((ROOT / "assets/udf/double.substrait").read_bytes())
        assert sql(f"SELECT loom_apply({quote(artifact)},3)::INT AS fresh;") == {
            "fresh": 6
        }
        batch = {"values": [-5, 3, 100, None]}
        expected = {"results": [0, 16, 100, None]}
        assert request(endpoint, batch) == expected
        print(f"PASS {backend} {endpoint['url']}{ROUTE} {batch} -> {expected}")
        assert request(endpoint, {"values": [None]}) == {"results": [None]}
        xs = list(range(-512, 512))
        assert request(endpoint, {"values": xs})["results"] == [
            min(100, max(0, 3 * x + 7)) for x in xs
        ]
        request(endpoint, batch, 401, token="")
        request(endpoint, batch, 401, token="wrong")
        request(endpoint, batch, 404, path="/v1/invoke/missing")
        request(endpoint, {"values": [None]}, 404, path="/v1/invoke/missing")
        request(endpoint, batch, 405, method="GET")
        request(endpoint, batch, 400, path=ROUTE + "?path=other")
        request(endpoint, {"values": [2**63 - 1]}, 422)
        request(endpoint, b" " * 32769, 413)
        for bad in [
            b"{",
            [[1]],
            {"values": []},
            {"values": [2**63]},
            {"values": [3.5]},
            {"values": [0] * 1025},
            {**batch, "sql": "SELECT 42"},
            {**batch, "ir": "other.substrait"},
        ]:
            request(endpoint, bad, 400)
        assert int(sql("CALL loom_services();")["calls"]) == 3
        print(
            "PASS NULLs, snapshot, auth, routing, overflow, input limits and successful call counts"
        )
        assert sql("EXECUTE later;")["running"]
        assert request(endpoint, batch, path="/v1/invoke/later") == {
            "results": [-10, 6, 200, None]
        }
        assert request(endpoint, batch) == expected
        if samples:
            elapsed = []
            for _ in range(samples):
                start = time.perf_counter_ns()
                assert request(endpoint, batch) == expected
                elapsed.append((time.perf_counter_ns() - start) / 1e6)
            print(
                f"{samples} loopback requests including new connections, median {statistics.median(elapsed):.3f} ms"
            )
        assert (
            int(sql("SELECT calls FROM loom_services() WHERE name='score';")["calls"])
            == 4 + samples
        )
        with socket.create_connection(("127.0.0.1", port), timeout=3) as idle:
            idle.sendall(b"POST /v1/invoke/score HTTP/1.1\r\n")
            assert sql("CALL loom_stop();") == {"stopped": True}
        closed(port)
        assert sql("CALL loom_stop();") == {"stopped": False}
        assert sql(
            "SELECT count(*)::INT AS n FROM loom_services() WHERE NOT running;"
        ) == {"n": 2}
        again = sql(f"CALL loom_serve('127.0.0.1',{port});")
        assert again["token"] != endpoint["token"]
        request(again, batch, 401, token=endpoint["token"])
        assert request(again, batch) == expected
        # Drop the owner without terminating the DuckDB process.
        assert sql(".open :memory:\nSELECT 42 AS probe;") == {"probe": 42}
        closed(port)
    closed(port)
    print(
        "PASS live registration, stop with pending HTTP, restart, token rotation and connection close"
    )


def check_backend_unavailable(load):
    for command in (REGISTER, START):
        reject(load, command, "backend_unavailable: LOOM_L2S1_JIT")
    print("PASS no-JIT registration and listener startup return backend_unavailable")


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Run without -O to enable assertions")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--jit", action="store_true")
    parser.add_argument("--port", type=int, default=0)
    parser.add_argument("--samples", type=int, default=0)
    parser.add_argument("--extension", type=Path, help="override the DuckDB extension path")
    args = parser.parse_args()
    if not 0 <= args.port <= 65535 or args.samples < 0:
        parser.error("invalid port or sample count")
    if args.samples and not args.jit:
        parser.error("--samples requires --jit")
    build = "target/udf-jit" if args.jit else "contrib/duckdb-ext/build"
    extension = args.extension or ROOT / build / "loom.duckdb_extension"
    load = f"LOAD {quote(extension)};"
    if args.jit:
        check(load, "LOOM_L2S1_JIT", args.port, args.samples)
    else:
        check_backend_unavailable(load)
