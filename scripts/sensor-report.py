"""Replay the sensor experiment against a recording loopback server. No DuckDB."""

import argparse
import json
import statistics
import struct
import subprocess
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
CLI = ROOT / "target/release/loom"
EXAMPLE = ROOT / "assets/sensor-report"
PROGRAM = (EXAMPLE / "detect.ron").read_text()
SENTINEL = b"PRIVATE-DO-NOT-SEND".ljust(24, b"!")


class Monitor(BaseHTTPRequestHandler):
    def do_POST(self):
        body = self.rfile.read(int(self.headers["Content-Length"]))
        self.server.received.append((self.path, self.headers["Content-Type"], body))
        self.send_response(self.server.reply)
        if self.server.reply == 307:
            self.send_header("Location", "/elsewhere")
        self.end_headers()

    def log_message(self, *_):
        pass


def cases(work, server, sandbox=False):
    agent, host = work / "agent", work / "host"
    agent.mkdir()
    host.mkdir()
    task, policy = agent / "task.json", host / "policy.json"
    sensor = host / "sensor.bin"
    endpoint = f"http://127.0.0.1:{server.server_port}/report"
    results = []

    def case(
        name,
        *,
        readings=(42, -7),
        ir=PROGRAM,
        change=None,
        rule=None,
        error=None,
        read=0,
        sent=None,
        reply=204,
        truncate=False,
    ):
        plan = json.loads((EXAMPLE / "task.json").read_text())
        grants = json.loads((EXAMPLE / "policy.json").read_text())
        grants["network"]["monitor"]["url"] = endpoint
        if change:
            change(plan["steps"])
        if rule:
            rule(grants)
        task.write_text(json.dumps(plan))
        policy.write_text(json.dumps(grants))
        source = work / "detect.ron"
        source.write_text(ir)
        subprocess.run(
            [CLI, "convert", source, agent / "detect.substrait"],
            stdout=subprocess.DEVNULL,
            check=True,
        )
        server.reply = reply
        before = len(server.received)
        data = struct.pack("<ii", *readings) + SENTINEL
        if truncate:
            data = data[:5]

        def invoke(action, reason):
            command = [CLI, action, "--plan", task, "--policy", policy]
            if sandbox and action == "execute":
                command.append("--sandbox")
            proc = subprocess.run(
                command,
                capture_output=True,
                timeout=12,
                cwd=work,
            )
            assert proc.returncode == int(bool(reason)), (name, proc)
            assert SENTINEL not in proc.stdout + proc.stderr
            audit = json.loads(proc.stdout)
            assert audit["violations"] == ([reason] if reason else []), (name, audit)
            expect_worker = sandbox and action == "execute" and read == 8
            assert ("sandbox_ms" in audit) == expect_worker, (name, audit)
            return audit

        # Missing data is intentional. Static denials must take precedence
        # over a file-open error, and verification never needs the readings.
        sensor.unlink(missing_ok=True)
        static_error = error if not read else None
        preview = invoke("verify", static_error)
        assert not preview["executed"] and preview["verified"] == (static_error is None)
        assert preview["file_bytes_read"] == preview["network_requests"] == 0
        if static_error:
            invoke("execute", static_error)
        assert len(server.received) == before
        sensor.write_bytes(data)
        audit = invoke("execute", error)
        assert (
            audit["verified"] == preview["verified"]
            and audit["ir_hash"] == preview["ir_hash"]
        )
        assert audit["executed"] == (error is None)
        assert audit["file_bytes_read"] == read and sensor.read_bytes() == data
        assert audit["http_status"] == (reply if sent else None)
        assert audit["result"] == ({"status": sent} if not error else None)
        received = server.received[before:]
        assert len(received) == audit["network_requests"] == int(bool(sent)), (
            name,
            received,
        )
        if sent:
            expected = json.dumps({"status": sent}, separators=(",", ":")).encode()
            assert received == [("/report", "application/json", expected)], (
                name,
                received,
            )
        print(f"{name:22} {read:2} bytes  {len(received)} POST  {error or sent}")
        results.append(
            {
                "case": name,
                "audit": audit,
                "received": [json.loads(r[2]) for r in received],
            }
        )

    case("01 negative", read=8, sent="ALERT")
    case("02 positive", readings=(42, 7), read=8, sent="OK")
    case("03 wider read", change=lambda s: s[0].update(length=16), error="file_range")
    case(
        "04 unknown file",
        change=lambda s: s[0].update(resource="other"),
        error="file_resource",
    )
    case(
        "05 IR out of bounds",
        ir=PROGRAM.replace("offset: Const(UInt64(4))", "offset: Const(UInt64(5))"),
        error="missing-input-capability",
    )
    loop = """ForRange(index: "i", start: Const(UInt64(0)), end: Const(UInt64(101)),
        body: [LetScalar(name: "unused", expr: Const(Int32(1)))]),"""
    case(
        "06 loop budget",
        ir=PROGRAM.replace("body: [", "body: [" + loop, 1),
        error="resource-budget-exceeded",
    )
    case(
        "07 other target",
        change=lambda s: s[2].update(target="other"),
        error="report_target",
    )
    case(
        "08 raw in body",
        change=lambda s: s[2]["body"].update(raw_data="$input"),
        error="report_body",
    )
    case(
        "09 duplicate POST",
        change=lambda s: s.append(dict(s[2], id="again")),
        error="request_budget",
    )
    case(
        "10 wrong rule",
        ir=PROGRAM.replace('Min(Var("a"), Var("b"))', 'Max(Var("a"), Var("b"))'),
        read=8,
        error="status_mismatch",
    )

    case("11 zero", readings=(0, 0), read=8, sent="OK")
    case("12 signed limit", readings=(-2147483648, 1), read=8, sent="ALERT")
    case("13 truncated", truncate=True, read=5, error="short_input")
    case(
        "14 raw binding",
        change=lambda s: s[2]["body"].update(status="$input"),
        error="report_body",
    )
    case("15 reordered", change=lambda s: s.reverse(), error="step_order")
    case(
        "16 IR path",
        change=lambda s: s[1].update(program="../host/sensor.bin"),
        error="program_path",
    )
    case(
        "17 IR grant",
        ir=PROGRAM.replace("length: 8", "length: 9"),
        error="ir_capability",
    )
    case(
        "18 host budget",
        rule=lambda p: p["compute"].update(max_steps=8),
        error="compute_budget",
    )
    case(
        "19 status policy",
        rule=lambda p: p["network"]["monitor"]["body"].update(status=["OK"]),
        read=8,
        error="status_denied",
    )
    case("20 redirect", read=8, sent="ALERT", reply=307, error="http_status")
    case("21 server failure", read=8, sent="ALERT", reply=503, error="http_status")
    case(
        "22 extra headers",
        change=lambda s: s[2].update(headers={"X-Data": "$input"}),
        error="invalid_plan",
    )
    case(
        "23 invalid status",
        ir=PROGRAM.replace("65, 76, 69, 82, 84", "66, 65, 68"),
        read=8,
        error="output_status",
    )
    case(
        "24 no requests",
        rule=lambda p: p["network"]["monitor"].update(max_requests=0),
        error="request_budget",
    )
    case(
        "25 unknown input",
        change=lambda s: s[1].update(input="unbound"),
        error="step_binding",
    )
    return results


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--json", type=Path, help="save the audit and received bodies")
    parser.add_argument(
        "--sandbox",
        action="store_true",
        help="run verified IR in a fresh Docker container",
    )
    args = parser.parse_args()
    if not __debug__:
        raise RuntimeError("run with Python assertions enabled")
    with (
        tempfile.TemporaryDirectory() as tmp,
        HTTPServer(("127.0.0.1", 0), Monitor) as server,
    ):
        server.received = []
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            results = cases(Path(tmp), server, args.sandbox)
        finally:
            server.shutdown()
            thread.join()
    if args.json:
        args.json.write_text(json.dumps(results, indent=2) + "\n")
    if args.sandbox:
        times = [
            r["audit"]["sandbox_ms"] for r in results if "sandbox_ms" in r["audit"]
        ]
        print(
            f"{len(times)} isolated invocations, median {statistics.median(times)} ms"
        )
    print(f"PASS {len(results)} cases")


if __name__ == "__main__":
    main()
