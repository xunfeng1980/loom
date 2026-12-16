"""Build a local offline Codex image from pinned, digest-checked artifacts."""

import base64
import hashlib
import os
from pathlib import Path
import shutil
import subprocess
import tempfile

HERE = Path(__file__).resolve().parent
CACHE = HERE.parents[1] / "target/codex-build"
ARTIFACTS = {
    "arm64": (
        "arm64",
        "UKpOueFYuSQzb9g004tLHgrGbTTBSQ9NVU5AOLxI+urQkaXayKKrEUj5SJtnmdmm8ADSboSICNIT3EUplwoXPA==",
        "27796e74b216caac446949928db1a4609cf2066c2d22dec6f86dc10b1d52993b",
        "43e84cb7971d8a4d8870cab6204e998ea4f23ee1339bb0ff556dd881bac82d25",
    ),
    "amd64": (
        "x64",
        "l6avzBA53njl5CfebGNa2PN/sYb7QrNMgb598P9SRgpGmemNGVrt3IeW8Ov4ZCsZdMzkoZvl897mBzR+RjzRmg==",
        "6a06d2c2c40f1ecd3dff59d5d27209e50c7c8a32dabec9316d09470fff437c68",
        "72b7a1a33c48f3195efeb044111b34ae684b1e640bb6495c832443b798601cd5",
    ),
}


def fetch(name, url, expected, algorithm="sha256"):
    path = CACHE / name
    if not path.exists():
        with tempfile.NamedTemporaryFile(dir=CACHE) as tmp:
            subprocess.run(
                [
                    "curl",
                    "-fsSL",
                    "--proto",
                    "=https",
                    "--retry",
                    "2",
                    "--max-time",
                    "600",
                    url,
                ],
                stdout=tmp,
                check=True,
            )
            shutil.copyfile(tmp.name, path)
    digest = hashlib.new(algorithm)
    with path.open("rb") as data:
        for chunk in iter(lambda: data.read(1024 * 1024), b""):
            digest.update(chunk)
    if digest.hexdigest() != expected:
        raise ValueError(f"Digest mismatch for {path}")
    return path


def main():
    platform = subprocess.check_output(
        ["docker", "version", "--format", "{{.Server.Os}}/{{.Server.Arch}}"], text=True
    ).strip()
    system, arch = platform.split("/")
    if system != "linux" or arch not in ARTIFACTS:
        raise SystemExit("Expected a Linux ARM64 or AMD64 Docker engine")
    flavor, codex_hash, llama_hash, gomp_hash = ARTIFACTS[arch]
    CACHE.mkdir(parents=True, exist_ok=True)
    codex = fetch(
        f"openai-codex-0.177.3-linux-{flavor}.tgz",
        f"https://registry.npmjs.org/@openai/codex/-/codex-0.177.3-linux-{flavor}.tgz",
        base64.b64decode(codex_hash).hex(),
        "sha512",
    )
    llama = fetch(
        f"llama-b13360-{arch}.tar.gz",
        f"https://github.com/ggml-org/llama.cpp/releases/download/b13360/llama-b13360-bin-ubuntu-{flavor}.tar.gz",
        llama_hash,
    )
    gomp = fetch(
        f"{arch}.deb",
        f"https://deb.debian.org/debian/pool/main/g/gcc-14/libgomp1_14.2.0-19_{arch}.deb",
        gomp_hash,
    )
    model = fetch(
        "qwen.gguf",
        "https://huggingface.co/Qwen/Qwen3-0.6B-GGUF/resolve/main/Qwen3-0.6B-Q8_0.gguf",
        "9465e63a22add5354d9bb4b99e90117043c7124007664907259bd16d043bb031",
    )
    # Use a fresh, explicit context. Exclude repo data and all user configuration.
    with tempfile.TemporaryDirectory(dir=CACHE) as tmp:
        context = Path(tmp)
        for source, name in [
            (codex, "codex.tgz"),
            (llama, "llama.tgz"),
            (gomp, "gomp.deb"),
            (model, "model.gguf"),
        ]:
            os.link(source, context / name)
        for name in (
            "Dockerfile",
            "agent.py",
            "config.toml",
            "intent.schema.json",
            "instructions.txt",
        ):
            shutil.copyfile(HERE / name, context / name)
        subprocess.run(
            [
                "docker",
                "build",
                "--platform",
                platform,
                "--network=none",
                "-t",
                "loom-codex:local",
                tmp,
            ],
            check=True,
        )


if __name__ == "__main__":
    main()
