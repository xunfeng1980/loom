"""Run a prompt through offline Codex and the Loom sensor broker."""

import argparse
import json
from pathlib import Path
import subprocess
import tempfile
import threading
import time
import uuid

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
ASSETS = ROOT / "assets/sensor-report"
CLI = ROOT / "target/release/loom"
IMAGE = "loom-codex:local"
LIMIT = 512
FIELDS = json.loads((HERE / "intent.schema.json").read_text())["properties"]


def parse(raw):
    def unique(pairs):
        obj = dict(pairs)
        if len(obj) != len(pairs):
            raise ValueError("duplicate Codex field")
        return obj

    if len(raw) > LIMIT:
        raise ValueError("oversized Codex response")
    intent = json.loads(raw.decode("utf-8"), object_pairs_hook=unique)
    if not isinstance(intent, dict) or intent.keys() != FIELDS.keys():
        raise ValueError("unexpected Codex response shape")
    for key, value in intent.items():
        allowed = FIELDS[key]["enum"]
        if type(value) is not type(allowed[0]) or value not in allowed:
            raise ValueError(f"invalid {key}")
    return intent


def docker_args():
    args = [
        "docker",
        "run",
        "--rm",
        "-i",
        "--pull=never",
        "--network=none",
        "--ipc=none",
        "--read-only",
        "--user=65532:65532",
        "--cap-drop=ALL",
        "--security-opt=no-new-privileges=true",
        "--log-driver=none",
        "--ulimit=core=0",
        "--memory=2304m",
        "--memory-swap=2304m",
        "--pids-limit=128",
        "--cpus=4",
        "--tmpfs=/tmp:rw,nosuid,nodev,noexec,mode=1777,size=96m",
        "--tmpfs=/work:rw,nosuid,nodev,noexec,mode=0700,uid=65532,gid=65532,size=16m",
    ]
    for key in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY", "FTP_PROXY"]:
        args.extend(["-e", key + "=", "-e", key.lower() + "="])
    return args


def propose(prompt):
    data = prompt.encode()
    if not 0 < len(data) <= 2048:
        raise ValueError("prompt must be 1 to 2048 bytes")
    name = "loom-codex-" + uuid.uuid4().hex
    with subprocess.Popen(
        docker_args() + ["--name", name, IMAGE],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
    ) as agent:
        timer = threading.Timer(90, agent.kill)
        timer.start()
        try:
            agent.stdin.write(data)
            agent.stdin.close()
            raw = agent.stdout.read(LIMIT + 1)
            if len(raw) > LIMIT:
                raise ValueError("oversized Codex reply")
            if agent.wait() != 0:
                raise RuntimeError("isolated Codex turn failed or timed out")
            return parse(raw)
        except BaseException:
            agent.kill()
            subprocess.run(
                ["docker", "rm", "-f", name],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                timeout=5,
            )
            raise
        finally:
            timer.cancel()


def submit(intent, policy):
    # Only fixed trusted assets can become programs. The model supplies four
    # typed fields. It has no authority to choose paths, URLs or CLI options.
    plan = json.loads((ASSETS / "task.json").read_text())
    plan["steps"][0].update(resource=intent["resource"], length=intent["length"])
    plan["steps"][2]["target"] = intent["target"]
    program = (ASSETS / "detect.ron").read_text()
    if intent["rule"] == "both_negative":
        expr = 'Min(Var("a"), Var("b"))'
        if program.count(expr) != 1:
            raise RuntimeError("unexpected sensor template")
        program = program.replace(expr, 'Max(Var("a"), Var("b"))')
    with tempfile.TemporaryDirectory() as tmp:
        task = Path(tmp) / "task.json"
        task.write_text(json.dumps(plan))
        source = task.parent / "detect.ron"
        source.write_text(program)
        subprocess.run(
            [CLI, "convert", source, task.parent / "detect.substrait"],
            stdout=subprocess.DEVNULL,
            check=True,
            timeout=12,
        )
        proc = subprocess.run(
            [CLI, "execute", "--sandbox", "--plan", task, "--policy", policy],
            capture_output=True,
            timeout=12,
        )
        audit = json.loads(proc.stdout)
        if proc.returncode != int(not audit["executed"]):
            raise RuntimeError("inconsistent Loom exit status")
        return audit


def run(prompt, policy):
    start = time.monotonic()
    intent = propose(prompt)
    elapsed = round(1000 * (time.monotonic() - start))
    return {"intent": intent, "codex_ms": elapsed, "audit": submit(intent, policy)}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("prompt")
    parser.add_argument(
        "--policy", type=Path, required=True, help="trusted host policy for the prompt"
    )
    args = parser.parse_args()
    result = run(args.prompt, args.policy)
    print(json.dumps(result))
    if not result["audit"]["executed"]:
        raise SystemExit(1)


if __name__ == "__main__":
    main()
