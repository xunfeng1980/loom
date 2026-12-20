"""Generate whole files using public writer APIs, independently of Loom.

Run inside a venv with dpkt==1.9.8, pyshp==2.3.1, numpy==2.0.2 and
numpy-stl==3.2.0. All coordinates, payloads and model geometry are fictional.
"""
from pathlib import Path
import tempfile

import dpkt
import numpy as np
import shapefile
from stl import Mode, mesh, stl

ROOT = Path(__file__).resolve().parents[1] / "files"


def datagram(name, port, payload):
    udp = dpkt.udp.UDP(sport=port, dport=65535, data=payload, ulen=8 + len(payload))
    raw = bytes(udp)
    assert dpkt.udp.UDP(raw).data == payload
    (ROOT / (name + ".udp")).write_bytes(raw)


def triangles(name, vectors):
    # Keep the exported header stable between runs.
    stl.HEADER_FORMAT = "{package_name} ({version}) {name}"
    path = ROOT / (name + ".stl")
    data = np.zeros(len(vectors), dtype=mesh.Mesh.dtype)
    data["vectors"] = vectors
    mesh.Mesh(data, name=name).save(str(path), mode=Mode.BINARY)
    assert np.array_equal(mesh.Mesh.from_file(str(path)).vectors, vectors)


def index(name, polygons):
    with tempfile.TemporaryDirectory() as tmp:
        base = Path(tmp) / name
        with shapefile.Writer(str(base), shapeType=shapefile.POLYGON) as writer:
            writer.field("id", "N")
            for i, (x, y) in enumerate(polygons):
                writer.poly([[(x, y), (x, y+1), (x+1, y+1), (x+1, y), (x, y)]])
                writer.record(i)
        with shapefile.Reader(str(base)) as reader:
            assert len(reader.shapes()) == len(polygons)
        (ROOT / (name + ".shx")).write_bytes(base.with_suffix(".shx").read_bytes())


datagram("dpkt-single-byte", 0, b"\xff")
datagram("dpkt-all-octets", 65535, bytes(range(256)))
triangles("fractional", [[[-1.5, 0, 0], [0, .25, 0], [0, 0, 8]]])
triangles("flat-pair", [[[0, 0, 0], [0, 2, 0], [2, 0, 0]], [[0, 0, 0]] * 3])
index("single-square", [(-2, -2)])
index("three-squares", [(-4, -8), (0, 0), (1, 2)])
