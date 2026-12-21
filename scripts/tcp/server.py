"""One loopback session. SQL decides state and replies, Python owns UDP I/O."""
import argparse
import socket
import struct
import time
from pathlib import Path

import duckdb

HERE = Path(__file__).resolve().parent
EXT = HERE.parents[1] / "target/udf-jit/loom.duckdb_extension"
HEADER = struct.Struct("!HHIIBBHHH")


def serve(db, sock):
    db.load_extension(str(EXT))
    db.execute((HERE / "fields.sql").read_text())
    db.execute("""
        CREATE TEMP TABLE history(step INTEGER, event VARCHAR, phase VARCHAR,
            cn BIGINT, sn BIGINT, reply_seq BIGINT, reply_flags INTEGER[], chunk BLOB);
        INSERT INTO history VALUES (0,'START','LISTEN',0,500,500,[],''::BLOB);
    """)
    step = (HERE / "step.sql").read_text()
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
        event, phase, cn, sn, seq, replies, chunk = db.execute(step, [packet]).fetchone()
        print(event, phase, cn, sn, flush=True)
        if event == "SYN":
            peer = addr
        for flags in replies:
            header = HEADER.pack(8080, 50000, seq, cn, 0x50, flags, 65535, 0, 0)
            sock.sendto(header + chunk, addr)
        if phase == "CLOSED":
            chunks = db.execute("SELECT chunk FROM history WHERE event='ECHO' ORDER BY step")
            print("Delivered", b"".join(row[0] for row in chunks.fetchall()))
            return
    raise SystemExit("session budget exhausted")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--port", type=int, default=18080)
    args = parser.parse_args()
    with duckdb.connect(config={"allow_unsigned_extensions": "true"}) as db:
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
            sock.bind(("127.0.0.1", args.port))
            serve(db, sock)
