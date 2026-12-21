"""One loopback session. Loom SQL decides state and replies, Python owns UDP I/O."""
import argparse
import json
import select
import socket
import subprocess
import struct
import time
from contextlib import contextmanager
from pathlib import Path

HERE = Path(__file__).resolve().parent
EXT = HERE.parents[1] / "target/udf-jit/loom.duckdb_extension"
HEADER = struct.Struct("!HHIIBBHHH")

EVENTS = ("IGNORE", "BAD_HEADER", "SYN", "RESEND_SYN_ACK", "REPEAT_ACK",
          "OPEN", "ECHO", "FIN", "CLOSE")
PHASES = ("LISTEN", "SYN_RCVD", "ESTABLISHED", "LAST_ACK", "CLOSED")


def initialize(db):
    db.load_extension(str(EXT))
    db.execute((HERE / "fields.sql").read_text())
    db.execute((HERE / "rules.sql").read_text())
    db.execute("""
        CREATE TEMP TABLE history(step INTEGER, event BIGINT, phase BIGINT,
            cn BIGINT, sn BIGINT, reply_seq BIGINT, reply_flags INTEGER[], chunk BLOB);
        INSERT INTO history VALUES (0,0,0,0,500,500,[],''::BLOB);
    """)
    return (HERE / "step.sql").read_text()


# Action authority belongs to this host. Only ECHO may release the current
# payload and replies may only go back to the bound loopback peer.
REPLIES = {0: [], 1: [], 2: [18], 3: [18], 4: [16], 5: [], 6: [24], 7: [16, 17], 8: []}
RUNTIME = HERE.parents[1] / "target/release/loom-runtime"


def unpack_proposal(row, packet):
    phase, cn, sn = row["state"]
    action = row["action"]
    seq, count, first, second, size = row["args"]
    payload = packet[HEADER.size:]
    if not (0 <= phase < len(PHASES) and all(0 <= x < 2**32 for x in (cn, sn, seq))):
        raise ValueError("invalid state or sequence number")
    if not 0 <= count <= 2 or [first, second][:count] != REPLIES.get(action):
        raise ValueError("unauthorized reply flags")
    if size != (len(payload) if action == 6 else 0):
        raise ValueError("unauthorized payload length")
    return action, phase, cn, sn, seq, [first, second][:count], payload[:size]


@contextmanager
def session(plan):
    if plan is None:
        import duckdb

        with duckdb.connect(config={"allow_unsigned_extensions": "true"}) as db:
            sql = initialize(db)
            yield lambda packet: db.execute(sql, [packet]).fetchone()
        return

    command = [RUNTIME, "transition", plan, "--state", "[0,0,500]",
               "--allow-actions", json.dumps(list(REPLIES)), "--max-events", "64",
               "--max-steps", "65536"]
    with subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True) as child:
        def step(packet):
            src, dst, seq, ack, hdr, flags, *_ = HEADER.unpack_from(packet)
            event = [src, dst, hdr, flags, seq, ack, len(packet) - HEADER.size]
            child.stdin.write(json.dumps(event) + "\n")
            child.stdin.flush()
            if not select.select([child.stdout], [], [], 5)[0]:
                raise TimeoutError("transition timed out")
            line = child.stdout.readline()
            if not line:
                raise RuntimeError("transition rejected, no reply published")
            return unpack_proposal(json.loads(line), packet)

        try:
            yield step
            child.stdin.close()
            if child.wait(timeout=5):
                raise RuntimeError("transition session failed")
        finally:
            if child.poll() is None:
                child.kill()


def serve(step, sock):
    delivered = bytearray()
    print("Listening", *sock.getsockname(), flush=True)
    peer = None
    deadline = time.monotonic() + 60
    for _ in range(64):
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            break
        sock.settimeout(remaining)
        packet, addr = sock.recvfrom(HEADER.size + 1024 + 1)
        if peer is not None and addr != peer:
            continue
        if not HEADER.size <= len(packet) <= HEADER.size + 1024:
            continue
        event, phase, cn, sn, seq, replies, chunk = step(packet)
        event, phase = EVENTS[event], PHASES[phase]
        if peer is None and event not in ("SYN", "BAD_HEADER", "IGNORE"):
            raise ValueError("no authorized peer")
        delivered.extend(chunk)
        print(event, phase, cn, sn, flush=True)
        if event == "SYN":
            peer = addr
        for flags in replies:
            header = HEADER.pack(8080, 50000, seq, cn, 0x50, flags, 65535, 0, 0)
            sock.sendto(header + chunk, addr)
        if phase == "CLOSED":
            print("Delivered", bytes(delivered))
            return
    raise SystemExit("session budget exhausted")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--port", type=int, default=18080)
    parser.add_argument("--plan", type=Path, help="run one compiled transition with loom-runtime")
    args = parser.parse_args()
    with session(args.plan) as step:
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
            sock.bind(("127.0.0.1", args.port))
            serve(step, sock)
