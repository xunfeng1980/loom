"""Independent FP64 oracle. Read SafeTensors directly and use a dense recurrent state."""
import json
import os
from pathlib import Path
import subprocess

import numpy as np

HERE = Path(__file__).resolve().parent
MODEL = HERE.parents[1] / "target/qwen35/model.safetensors"


def load():
    with MODEL.open("rb") as f:
        n = int.from_bytes(f.read(8), "little")
        header = json.loads(f.read(n))
    result = {}
    for name, spec in header.items():
        if name.startswith("model.language_model."):
            dtype = {"BF16": "<u2", "F32": "<f4"}[spec["dtype"]]
            result[name.removeprefix("model.language_model.")] = np.memmap(
                MODEL, dtype=dtype, mode="r", offset=8+n+spec["data_offsets"][0],
                shape=tuple(spec["shape"]))
    return result


def fp(data):
    if data.dtype == np.uint16:
        data = (data.astype("<u4") << 16).view("<f4")
    return data.astype(np.float64)


def sigmoid(x):
    return 1 / (1 + np.exp(-x))


def rms(x):
    return x / np.sqrt(np.mean(x*x, axis=-1, keepdims=True) + 1e-6)


def l2(x):
    return x / np.sqrt(np.sum(x*x, axis=-1, keepdims=True) + 1e-6)


def delta(x, w, cache):
    def proj(name):
        return w("linear_attn." + name + ".weight") @ x

    seq = cache.setdefault("conv", np.zeros((6144, 4)))
    seq[:, :-1] = seq[:, 1:].copy()
    seq[:, -1] = proj("in_proj_qkv")
    y = (seq * w("linear_attn.conv1d.weight").reshape(6144, 4)).sum(1)
    q, k, v = (y * sigmoid(y)).reshape(3, 16, 128)
    q, k = l2(q) / np.sqrt(128), l2(k)
    a = proj("in_proj_a") + w("linear_attn.dt_bias")
    decay = np.exp(-np.exp(w("linear_attn.A_log")) * np.logaddexp(0, a))
    beta = sigmoid(proj("in_proj_b"))
    state = cache.setdefault("state", np.zeros((16, 128, 128)))
    state *= decay[:, None, None]
    innovation = (v - np.einsum("hij,hi->hj", state, k)) * beta[:, None]
    state += k[:, :, None] * innovation[:, None, :]
    out = np.einsum("hij,hi->hj", state, q)
    z = proj("in_proj_z")
    gated = (rms(out) * w("linear_attn.norm.weight")).ravel() * z * sigmoid(z)
    return w("linear_attn.out_proj.weight") @ gated


def attention(x, w, cache, pos):
    def proj(name):
        return w("self_attn." + name + "_proj.weight") @ x

    def rotary(y):
        theta = pos / 1e7**(np.arange(32)/32)
        a, b = y[:, :32], y[:, 32:64]
        return np.hstack([a*np.cos(theta) - b*np.sin(theta),
                          b*np.cos(theta) + a*np.sin(theta), y[:, 64:]])

    q, gate = np.split(proj("q").reshape(8, 512), 2, axis=1)
    k, v = proj("k").reshape(2, 256), proj("v").reshape(2, 256)
    q = rotary(rms(q) * (1 + w("self_attn.q_norm.weight")))
    k = rotary(rms(k) * (1 + w("self_attn.k_norm.weight")))
    cache.setdefault("k", []).append(k)
    cache.setdefault("v", []).append(v)
    keys, values = [np.repeat(np.stack(cache[n], axis=1), 4, axis=0) for n in ("k", "v")]
    scores = np.einsum("hd,htd->ht", q, keys) / 16
    probs = np.exp(scores - scores.max(1, keepdims=True))
    probs /= probs.sum(1, keepdims=True)
    y = np.einsum("ht,htd->hd", probs, values) * sigmoid(gate)
    return w("self_attn.o_proj.weight") @ y.ravel()


def block(data, x, layer, pos, cache):
    def w(name):
        return fp(data[f"layers.{layer}.{name}"])

    y = rms(x) * (1 + w("input_layernorm.weight"))
    if layer % 4 == 3:
        x = x + attention(y, w, cache, pos)
    else:
        x = x + delta(y, w, cache)
    y = rms(x) * (1 + w("post_attention_layernorm.weight"))
    gate = w("mlp.gate_proj.weight") @ y
    up = w("mlp.up_proj.weight") @ y
    return x + w("mlp.down_proj.weight") @ (gate * sigmoid(gate) * up)


def logits(data, x):
    x = rms(x) * (1 + fp(data["norm.weight"]))
    emb = data["embed_tokens.weight"]
    return np.concatenate([fp(emb[i:i+2048]) @ x for i in range(0, len(emb), 2048)])


def check():
    data = load()
    expected = [760, 6511, 314, 9338, 369]
    cache = [{} for _ in range(24)]
    result = subprocess.run(
        ["sh", HERE / "run.sh", "--text", "The capital of France is"], check=True, text=True,
        env={**os.environ, "NEW_TOKENS": "2", "LOOM_TRACE": "1", "LOOM_MATVEC": "fp64"},
        stdout=subprocess.PIPE,
    )
    if "prompt_ids\n" + " ".join(map(str, expected)) + "\n" not in result.stdout:
        raise ValueError("SQL tokenizer did not reproduce the expected IDs")
    if "residual|LOOM_L2S1_JIT" not in result.stdout:
        raise ValueError("missing Loom scalar registration")
    if not result.stdout.endswith("completion\n Paris.\n"):
        raise ValueError("unexpected decoded completion")
    rows = [line.split("|") for line in result.stdout.splitlines()]
    trace = {(int(row[1]), int(row[2])): np.array(json.loads(row[3]))
             for row in rows if row[0] == "hidden"}
    generated = {int(row[0]): (int(row[1]), float(row[3]))
                 for row in rows if len(row) == 4 and row[0].isdigit()}
    if len(trace) != 6 * 24 or len(generated) != 2:
        raise ValueError("incomplete layer or token trace")
    max_error = 0
    for pos in range(6):
        x = fp(data["embed_tokens.weight"][expected[pos]])
        for layer in range(24):
            x = block(data, x, layer, pos, cache[layer])
            sql = trace[pos, layer]
            np.testing.assert_allclose(sql, x, atol=1e-8, rtol=1e-9,
                                       err_msg=f"position {pos}, layer {layer}")
            max_error = max(max_error, np.max(np.abs(sql-x)))
        if pos >= 4:
            scores = logits(data, x)
            token = int(scores.argmax())
            actual, logit = generated[pos+1]
            if token != actual:
                raise ValueError(f"expected token {token}, got {actual}")
            np.testing.assert_allclose(logit, scores[token], atol=1e-8, rtol=1e-9)
            expected.append(token)
            print(f"position {pos+1}, token {token}, logit error {abs(logit-scores[token]):.3g}")
    print(f"PASS {len(trace)} hidden vectors, max absolute error {max_error:.3g}")


if __name__ == "__main__":
    check()
