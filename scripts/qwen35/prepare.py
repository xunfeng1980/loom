"""Prepare pinned text-only weights and token bytes. No forward pass here."""
import hashlib
import json
from pathlib import Path
import subprocess

import numpy as np
import pyarrow as pa
import pyarrow.parquet as pq

ROOT = Path(__file__).resolve().parents[2] / "target/qwen35"
BASE = "https://huggingface.co/Qwen/Qwen3.5-0.8B/resolve/2fc06364715b967f1860aea9cf38778875588b17/"


def fetch(local, remote, digest):
    path = ROOT / local
    if not path.exists():
        partial = path.with_suffix(".part")
        subprocess.run(["curl", "-fsSL", "--retry", "4", "--retry-all-errors",
                        "-C", "-", BASE + remote, "-o", partial], check=True)
    else:
        partial = path
    sha = hashlib.sha256()
    with partial.open("rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            sha.update(chunk)
    if sha.hexdigest() != digest:
        raise ValueError(f"unexpected SHA256 for {partial}")
    if path != partial:
        partial.replace(path)
    return path


def save_rows(name, values):
    # Convert only one chunk at a time, including the tied vocabulary matrix.
    width = values.shape[-1]
    schema = pa.schema([("i", pa.int32()), ("w", pa.list_(pa.float32()))])
    with pq.ParquetWriter(ROOT / (name + ".parquet"), schema, compression="zstd",
                          use_dictionary=False, use_byte_stream_split=["w.list.element"]) as out:
        chunk = min(2048, max(1, (2**21)//width))
        for start in range(0, len(values), chunk):
            data = values[start:start + chunk]
            if data.dtype == np.uint16:
                data = (data.astype("<u4") << 16).view("<f4")
            rows = pa.FixedSizeListArray.from_arrays(pa.array(data.ravel()), width)
            ids = pa.array(np.arange(start, start + len(data), dtype=np.int32))
            out.write_table(pa.Table.from_arrays([ids, rows.cast(schema[1].type)], schema=schema))


def vocabulary(path):
    tok = json.loads(path.read_bytes())
    # Invert the tokenizer's ByteLevel alphabet, retaining split UTF-8 sequences.
    direct = [*range(33, 127), *range(161, 173), *range(174, 256)]
    alphabet = {chr(i): i for i in direct}
    for i in range(256):
        if i not in direct:
            alphabet[chr(256 + len(alphabet) - len(direct))] = i
    pieces = {i: bytes(alphabet[c] for c in word)
              for word, i in tok["model"]["vocab"].items()}
    vocab = tok["model"]["vocab"]
    merges = [pair.split(" ") for pair in tok["model"]["merges"]]
    pq.write_table(pa.table({"a": [vocab[a] for a,b in merges],
                             "b": [vocab[b] for a,b in merges],
                             "merged": [vocab[a+b] for a,b in merges],
                             "priority": range(len(merges))}), ROOT / "merges.parquet")
    pieces.update({t["id"]: t["content"].encode() for t in tok["added_tokens"]})
    pq.write_table(pa.table({"id": list(pieces), "piece": list(pieces.values())}),
                   ROOT / "vocab.parquet")


def main():
    ROOT.mkdir(parents=True, exist_ok=True)
    model = fetch("model.safetensors", "model.safetensors-00001-of-00001.safetensors",
                  "04b1c301231dd422b8860db31311ab2721511346a32cb1e079c4c4e5f1fe4696")
    vocabulary(fetch("tokenizer.json", "tokenizer.json",
                     "5f9e4d4901a92b997e463c1f46055088b6cca5ca61a6522d1b9f64c4bb81cb42"))
    with model.open("rb") as f:
        n = int.from_bytes(f.read(8), "little")
        header = json.loads(f.read(n))
    for key, info in header.items():
        if not key.startswith("model.language_model."):
            continue
        name = key.removeprefix("model.language_model.").removesuffix(".weight")
        dtype = {"BF16": "<u2", "F32": "<f4"}[info["dtype"]]
        data = np.memmap(model, mode="r", offset=8+n+info["data_offsets"][0],
                         dtype=dtype, shape=tuple(info["shape"]))
        # A row of a matrix file is now one contiguous tile. No arithmetic
        # on model values. Norm vectors and depthwise filters stay unblocked.
        if data.ndim == 2:
            rows = min(32, data.shape[0])
            if data.shape[0] % rows:
                raise ValueError(f"partial tile in {name}")
            save_rows(name + ".tiles", data.reshape(-1, rows * data.shape[1]))
        else:
            save_rows(name, data.reshape(-1, data.shape[-1]))
    print("Qwen3.5-0.8B text matrices prepared in", ROOT)


if __name__ == "__main__":
    main()
