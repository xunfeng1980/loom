"""Standard-library client for the simplified TCP-over-UDP loopback demo."""
import argparse
import socket
import struct

HEADER = struct.Struct("!HHIIBBHHH")
SYN, ACK, PSH, FIN = 2, 16, 8, 1
MASK = 0xFFFFFFFF


def run(sock, data, probe):
    def send(flags, seq, ack, payload=b""):
        header = HEADER.pack(50000, 8080, seq & MASK, ack & MASK, 0x50, flags, 65535, 0, 0)
        sock.send(header + payload)

    def expect(flags, seq, ack, payload=b""):
        packet = sock.recv(65535)
        header = HEADER.pack(8080, 50000, seq & MASK, ack & MASK, 0x50, flags, 65535, 0, 0)
        if packet != header + payload:
            raise ValueError(f"unexpected reply {packet.hex()}")
        return packet[HEADER.size:]

    # Probe starts near wraparound. Server initial sequence is fixed by the demo.
    c, s = (MASK - 1 if probe else 100), 500
    send(SYN, c, 0)
    expect(SYN | ACK, s, c + 1)
    if probe:
        send(SYN, c, 0)
        expect(SYN | ACK, s, c + 1)
        send(ACK, c + 1, s)  # stale handshake ACK
    c, s = c + 1, s + 1
    send(ACK, c, s)
    if probe:
        send(PSH | ACK, c + 1, s, b"gap")
        expect(ACK, s, c)
    send(PSH | ACK, c, s, data)
    echo = expect(PSH | ACK, s, c + len(data), data)
    print("Echo:", echo.decode())
    if probe:
        send(PSH | ACK, c, s, data)
        expect(ACK, s + len(data), c + len(data))
    c, s = c + len(data), s + len(echo)
    send(FIN | ACK, c, s)  # acknowledges the echo and half-closes
    expect(ACK, s, c + 1)
    expect(FIN | ACK, s, c + 1)
    if probe:
        send(ACK, c + 1, s)  # stale closing ACK
    send(ACK, c + 1, s + 1)
    print("Final ACK sent")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("message", nargs="?", default="Hello Loom")
    parser.add_argument("--port", type=int, default=18080)
    parser.add_argument("--probe", action="store_true", help="exercise retries, gaps and stale ACKs")
    args = parser.parse_args()
    data = args.message.encode()
    if not 1 <= len(data) <= 1024:
        parser.error("expected 1 to 1024 UTF-8 bytes")
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
        sock.settimeout(5)
        sock.connect(("127.0.0.1", args.port))
        run(sock, data, args.probe)
