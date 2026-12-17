import sys

import numpy as np
from stl import Mode, mesh

if len(sys.argv) != 2:
    raise SystemExit(f"usage: {sys.argv[0]} OUTPUT")

vertices = np.array([
    [[0, 0, 0], [1, 0, 0], [0, 1, 0]],
    [[0, 0, 0], [0, 1, 0], [0, 0, 1]],
    [[0, 0, 0], [0, 0, 1], [1, 0, 0]],
    [[1, 0, 0], [0, 0, 1], [0, 1, 0]],
], dtype=np.float32)
data = np.zeros(4, dtype=mesh.Mesh.dtype)
data["vectors"] = vertices
model = mesh.Mesh(data, remove_empty_areas=False, name="Loom tetrahedron")
model.save(sys.argv[1], mode=Mode.BINARY)
loaded = mesh.Mesh.from_file(sys.argv[1])
assert loaded.vectors.shape == (4, 3, 3)
assert np.array_equal(loaded.vectors, vertices)
assert np.any(loaded.normals != 0)
print("numpy-stl exported and re-read four tetrahedron triangles")
