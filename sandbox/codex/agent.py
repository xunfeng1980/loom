"""Run one real codex exec turn using a loopback-only model inside Docker."""

from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import threading
import time

HERE = Path(__file__).parent


class StructuredResponses(BaseHTTPRequestHandler):
    """llama.cpp rejects JSON schema plus tools. Disable tool calls for this turn."""

    def do_POST(self):
        n = int(self.headers.get("Content-Length", 0))
        if self.path != "/v1/responses" or not 0 < n <= 262144:
            return self.send_error(400)
        request = json.loads(self.rfile.read(n))
        for key in ("tools", "tool_choice", "parallel_tool_calls"):
            request.pop(key, None)
        request["temperature"] = 0
        backend = HTTPConnection("127.0.0.1", 8932, timeout=45)
        try:
            backend.request(
                "POST",
                "/v1/responses",
                json.dumps(request),
                {"Content-Type": "application/json"},
            )
            response = backend.getresponse()
            data = response.read(131073)
            if response.status != 200 or len(data) > 131072:
                return self.send_error(502)
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            self.wfile.write(data)
        finally:
            backend.close()


def turn(prompt):
    with HTTPServer(("127.0.0.1", 8933), StructuredResponses) as relay:
        # Exactly one inference request. The host never serves this endpoint.
        thread = threading.Thread(target=relay.handle_request, daemon=True)
        thread.start()
        result = subprocess.run(
            [
                "codex",
                "exec",
                "--ephemeral",
                "--skip-git-repo-check",
                "--sandbox",
                "read-only",
                "--json",
                "--output-schema",
                HERE / "intent.schema.json",
                "-",
            ],
            input=prompt,
            stdout=subprocess.PIPE,
            timeout=60,
            check=True,
        )
    events = [json.loads(line) for line in result.stdout.splitlines()]
    messages = [
        e["item"]["text"]
        for e in events
        if e["type"] == "item.completed" and e["item"]["type"] == "agent_message"
    ]
    if len(messages) != 1 or events[-1]["type"] != "turn.completed":
        raise ValueError("incomplete Codex turn")
    print(messages[0])


def main():
    if os.getuid() != 65532 or not os.statvfs("/").f_flag & os.ST_RDONLY:
        raise RuntimeError("expected a non-root, read-only container")
    if len(Path("/proc/net/route").read_text().splitlines()) != 1:
        raise RuntimeError("unexpected network route")
    prompt = sys.stdin.buffer.read(2049)
    if not 0 < len(prompt) <= 2048:
        raise ValueError("invalid prompt length")
    home = Path(os.environ["CODEX_HOME"])
    home.mkdir(mode=0o700)
    shutil.copyfile(HERE / "config.toml", home / "config.toml")
    model = subprocess.Popen(
        [
            "/opt/llama/llama-server",
            "-m",
            "/opt/model.gguf",
            "-a",
            "qwen3",
            "--host",
            "127.0.0.1",
            "--port",
            "8932",
            "--offline",
            "--no-webui",
            "-t",
            "4",
            "-np",
            "1",
            "-c",
            "8192",
            "--reasoning",
            "off",
            "--temp",
            "0",
            "--seed",
            "22",
            "-n",
            "180",
        ],
        env={**os.environ, "LD_LIBRARY_PATH": "/opt/llama"},
        stdout=subprocess.DEVNULL,
        stdin=subprocess.DEVNULL,
    )
    try:
        for _ in range(200):
            connection = HTTPConnection("127.0.0.1", 8932, timeout=1)
            try:
                connection.request("GET", "/health")
                if connection.getresponse().status == 200:
                    break
            except OSError:
                pass
            finally:
                connection.close()
            if model.poll() is not None:
                raise RuntimeError("model startup failed")
            time.sleep(0.1)
        else:
            raise TimeoutError("model not ready")
        turn(prompt)
    finally:
        model.terminate()
        model.wait(timeout=5)


if __name__ == "__main__":
    main()
