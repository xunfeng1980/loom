"""Generate one small deterministic, synthetic binary per upstream schema."""

import io
import sys
import zipfile
import zlib
from pathlib import Path
from struct import pack, unpack


def packet_samples():
    dns = pack(">6H", 0x1234, 0x0100, 1, 0, 0, 0) + b"\x04loom\x04test\0\0\1\0\1"
    udp = pack(">4H", 49321, 53, len(dns) + 8, 0) + dns
    ips = bytes([192, 0, 2, 1, 192, 0, 2, 2])

    def checksum(data):
        total = sum(unpack(f">{len(data) // 2}H", data))
        while total >> 16:
            total = (total >> 16) + (total & 0xFFFF)
        return pack(">H", ~total & 0xFFFF)

    tcp = pack(">HHIIHH", 49322, 443, 123456, 0, 0x5002, 8192)
    tcp += checksum(ips + pack(">HH", 6, 20) + tcp + bytes(4)) + bytes(2)
    pcap = pack("<IHHIIII", 0xA1B2C3D4, 2, 4, 0, 0, 65535, 101)  # LINKTYPE_RAW
    for i, (protocol, body) in enumerate([(17, udp), (6, tcp)]):
        ip = pack(">BBHHHBB", 0x45, 0, 20 + len(body), 1 + i, 0, 64, protocol)
        data = ip + checksum(ip + bytes(2) + ips) + ips + body
        pcap += pack("<IIII", 1700000000 + i, 1234, len(data), len(data)) + data
    return {"dns_packet": dns, "udp_datagram": udp, "tcp_segment": tcp, "pcap": pcap}


def archives():
    body = b"hello, Loom!\n"
    # Raw uncompressed DEFLATE block, independent of the host zlib version.
    block = b"\x01" + pack("<HH", len(body), 65535 - len(body)) + body
    gz = (
        bytes.fromhex("1f8b08000000000000ff")
        + block
        + pack("<II", zlib.crc32(body), len(body))
    )
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w") as z:
        info = zipfile.ZipInfo("hello.txt", (2020, 1, 1, 0, 0, 0))
        info.create_system = 3
        z.writestr(info, body)
    return {"gzip": gz, "zip": buf.getvalue()}


def png():
    def chunk(kind, body):
        return pack(">I", len(body)) + kind + body + pack(">I", zlib.crc32(kind + body))

    header = pack(">IIBBBBB", 1, 1, 8, 2, 0, 0, 0)
    # Filter 0 and a red RGB pixel, one stored DEFLATE block.
    pixels = bytes([0, 255, 0, 0])
    data = bytes.fromhex("7801010400fbff") + pixels + pack(">I", zlib.adler32(pixels))
    return (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", header)
        + chunk(b"IDAT", data)
        + chunk(b"IEND", b"")
    )


def sqlite():
    # One 512-byte page with an empty sqlite_schema leaf.
    header = b"SQLite format 3\0" + pack(">H6B", 512, 1, 1, 0, 64, 32, 32)
    header += pack(">12I", 1, 1, 0, 0, 1, 4, 0, 0, 1, 7, 0, 0)
    header += bytes(20) + pack(">II", 1, 3045000)
    return (header + pack(">BHHHB", 13, 0, 0, 512, 0)).ljust(512, b"\0")


def gguf():
    # GGUF v3, one two-element F32 tensor, aligned to 32 bytes.
    header = b"GGUF" + pack("<IQQ", 3, 1, 0)
    tensor = pack("<Q6sIQIQ", 6, b"weight", 1, 2, 0, 0)
    return (header + tensor).ljust(64, b"\0") + pack("<ff", 1.5, -2.0) + bytes(24)


def mcap():
    magic = b"\x89MCAP0\r\n"

    def record(op, data):
        return pack("<BQ", op, len(data)) + data

    def text(value):
        return pack("<I", len(value)) + value

    header = record(1, text(b"") + text(b"loom"))
    channel = record(4, pack("<HH", 1, 0) + text(b"test") + text(b"json") + bytes(4))
    message = record(5, pack("<HIQQ", 1, 1, 100, 99) + b'{"x":42}')
    return (
        magic
        + header
        + channel
        + message
        + record(15, bytes(4))
        + record(2, bytes(20))
        + magic
    )


def samples():
    # ELF64 x86-64 relocatable object with the reserved null section only.
    elf = pack(
        "<16sHHIQQQIHHHHHH", b"\x7fELF\2\1\1", 1, 62, 1, 0, 0, 64, 0, 64, 0, 0, 64, 1, 0
    )
    bmp = pack("<2sI4xI", b"BM", 58, 54) + pack(
        "<IiiHHIIiiII", 40, 1, 1, 1, 24, 0, 4, 0, 0, 0, 0
    )
    gif = bytes.fromhex(
        "474946383961 01000100 800000 000000 ffffff 2c000000000100010000 0202440100 3b"
    )
    wav = (
        b"RIFF"
        + pack("<I", 40)
        + b"WAVEfmt "
        + pack("<IHHIIHH", 16, 1, 1, 8000, 16000, 2, 16)
    )
    pcm = (-1024, 1024)
    # Two null shapes, with offsets expressed in 16-bit words.
    shx = (
        pack(">I20xI", 9994, 58)
        + pack("<II", 1000, 0)
        + bytes(64)
        + pack(">4I", 50, 2, 56, 2)
    )
    stl = pack("<80sI12fH", b"Loom", 1, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0)
    utmp = pack(
        "<ii32s4s32s256sIiii16s20x",
        7,
        321,
        b"pts/0",
        b"ts/0",
        b"demo",
        b"localhost",
        0,
        12,
        1700000000,
        250,
        bytes([127, 0, 0, 1]),
    )
    return {
        **packet_samples(),
        **archives(),
        "sqlite3": sqlite(),
        "elf": elf + bytes(64),
        "png": png(),
        "bmp": bmp + b"\0\0\xff\0",
        "gif": gif,
        "au": b".snd" + pack(">5I4x2h", 28, 4, 3, 8000, 1, *pcm),
        "stl": stl,
        "wav": wav + b"data" + pack("<I2h", 4, *pcm),
        "bson": pack("<IB2siB", 12, 16, b"x", 42, 0),
        "msgpack": b"\x81\xa1x\x2a",
        "gguf": gguf(),
        "shapefile_index": shx,
        "mcap": mcap(),
        "glibc_utmp": utmp,
    }


if __name__ == "__main__":
    for name, data in samples().items():
        (Path(sys.argv[1]) / (name + ".bin")).write_bytes(data)
