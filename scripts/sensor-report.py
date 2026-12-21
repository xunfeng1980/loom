"""Run the local sensor cases against a recording loopback server."""

import argparse
import json
import os
import struct
import subprocess
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
EXAMPLE = ROOT / "assets/sensor-report"
PROGRAM = (EXAMPLE / "detect.plan").read_bytes()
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


def cases(work, server, bin_dir):
    cli = bin_dir / "loom-sensor"
    generator = bin_dir / "examples/detect"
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
        variant="normal",
        program=None,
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
        destination = agent / "detect.plan"
        if program is not None:
            destination.write_bytes(program)
        else:
            subprocess.run(
                [generator, variant, destination],
                stdout=subprocess.DEVNULL,
                check=True,
            )
            if variant == "normal":
                assert destination.read_bytes() == PROGRAM, "stale detect.plan fixture"
        server.reply = reply
        before = len(server.received)
        data = struct.pack("<ii", *readings) + SENTINEL
        if truncate:
            data = data[:5]

        def invoke(action, reason):
            command = [cli, action, "--plan", task, "--policy", policy]
            proc = subprocess.run(
                command,
                check=False,
                capture_output=True,
                timeout=12,
                cwd=work,
            )
            assert proc.returncode == int(bool(reason)), (name, proc)
            assert SENTINEL not in proc.stdout + proc.stderr
            audit = json.loads(proc.stdout)
            assert audit["violations"] == ([reason] if reason else []), (name, audit)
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

    case("01 negative", read=8, error="ir_execution")
    case("02 positive", readings=(42, 7), read=8, error="ir_execution")
    case("03 wider read", change=lambda s: s[0].update(length=16), error="file_range")
    case(
        "04 unknown file",
        change=lambda s: s[0].update(resource="other"),
        error="file_resource",
    )
    case("05 wider IR input", variant="wide-input", error="ir_input")
    case("06 compute budget", variant="budget", error="compute_budget")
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
        variant="wrong-rule",
        read=8,
        error="ir_execution",
    )

    case("11 zero", readings=(0, 0), read=8, error="ir_execution")
    case("12 signed limit", readings=(-2147483648, 1), read=8, error="ir_execution")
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
    case("17 malformed IR", program=b"not a Substrait plan", error="invalid_ir")
    case(
        "18 host budget",
        rule=lambda p: p["compute"].update(max_steps=1),
        error="compute_budget",
    )
    case(
        "19 status policy",
        rule=lambda p: p["network"]["monitor"]["body"].update(status=["OK"]),
        read=8,
        error="ir_execution",
    )
    case("20 redirect", read=8, reply=307, error="ir_execution")
    case("21 server failure", read=8, reply=503, error="ir_execution")
    case(
        "22 extra headers",
        change=lambda s: s[2].update(headers={"X-Data": "$input"}),
        error="invalid_plan",
    )
    case(
        "23 invalid status",
        variant="invalid-status",
        read=8,
        error="ir_execution",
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
    parser.add_argument("--debug", action="store_true", help="use the debug build")
    parser.add_argument("--json", type=Path, help="save the audit and received bodies")
    args = parser.parse_args()
    if not __debug__:
        raise RuntimeError("run with Python assertions enabled")
    subprocess.run(
        [
            "cargo",
            "build",
            *([] if args.debug else ["--release"]),
            "--locked",
            "-p",
            "loom-sensor",
            "--bin",
            "loom-sensor",
            "--example",
            "detect",
        ],
        cwd=ROOT,
        check=True,
    )
    target = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "target")).resolve()
    bin_dir = target / ("debug" if args.debug else "release")
    with (
        tempfile.TemporaryDirectory() as tmp,
        HTTPServer(("127.0.0.1", 0), Monitor) as server,
    ):
        server.received = []
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            results = cases(Path(tmp), server, bin_dir)
        finally:
            server.shutdown()
            thread.join()
    if args.json:
        args.json.write_text(json.dumps(results, indent=2) + "\n")
    print(f"PASS {len(results)} cases")


if __name__ == "__main__":
    main()
