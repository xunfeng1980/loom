"""Run with the server's Python environment from the repository root."""
import socket
import subprocess
import sys
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent


class LiveCases:
    plan = None

    def session(self, message, probe=False):
        command = [sys.executable, str(HERE / "server.py"), "--port", "0"]
        if self.plan:
            command[1:1] = ["-S"]
            command.extend(["--plan", self.plan])
        with subprocess.Popen(
            command,
            stdout=subprocess.PIPE, text=True,
        ) as server:
            try:
                host, port = server.stdout.readline().split()[1:]
                self.assertEqual(host, "127.0.0.1")
                # Before SYN, a short datagram and invalid header cannot claim the peer.
                if probe:
                    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as other:
                        for packet in (b"x", bytes(20), bytes(1045)):
                            other.sendto(packet, (host, int(port)))
                client = subprocess.run(
                    [sys.executable, "-S", str(HERE / "client.py"), "--port", port,
                     *(["--probe"] if probe else []), "--", message],
                    capture_output=True, text=True, timeout=10,
                )
                self.assertEqual(client.returncode, 0, client.stderr)
                self.assertEqual(client.stdout, f"Echo: {message}\nFinal ACK sent\n")
                lines = server.communicate(timeout=5)[0].splitlines()
                self.assertEqual(server.returncode, 0)
                self.assertEqual(lines.pop(), f"Delivered {message.encode()!r}")
                self.assertTrue(lines[-1].startswith("CLOSE CLOSED "))
                return lines
            finally:
                if server.poll() is None:
                    server.kill()

    def test_echo(self):
        self.assertEqual(self.session("Hello Loom"), [
            "SYN SYN_RCVD 101 501", "OPEN ESTABLISHED 101 501",
            "ECHO ESTABLISHED 111 511", "FIN LAST_ACK 112 512", "CLOSE CLOSED 112 512",
        ])

    def test_retries_and_wrap(self):
        self.assertEqual(self.session("你好，Loom 👋", probe=True), [
            "BAD_HEADER LISTEN 0 500", "SYN SYN_RCVD 4294967295 501",
            "RESEND_SYN_ACK SYN_RCVD 4294967295 501", "IGNORE SYN_RCVD 4294967295 501",
            "OPEN ESTABLISHED 4294967295 501", "REPEAT_ACK ESTABLISHED 4294967295 501",
            "ECHO ESTABLISHED 17 519", "REPEAT_ACK ESTABLISHED 17 519",
            "FIN LAST_ACK 18 520", "IGNORE LAST_ACK 18 520", "CLOSE CLOSED 18 520",
        ])

    def test_max_payload(self):
        self.assertEqual(self.session("x" * 1024)[-1], "CLOSE CLOSED 1126 1526")


class LoopbackTest(LiveCases, unittest.TestCase):
    def test_rule_backends(self):
        import duckdb

        with duckdb.connect(config={"allow_unsigned_extensions": "true"}) as db:
            db.load_extension(str(HERE.parents[1] / "target/udf-jit/loom.duckdb_extension"))
            rules = db.extract_statements((HERE / "rules.sql").read_text())
            self.assertEqual(len(rules), 11)
            for statement in rules:
                name, backend = db.execute(statement).fetchone()
                self.assertEqual(backend, "LOOM_L2S1_JIT", name)


if __name__ == "__main__":
    unittest.main()
