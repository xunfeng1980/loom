"""Check the production graph, including optional features and build dependencies."""

import json
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
# Only workspace dependencies belong here. Dev-only comparison backends are allowed.
ALLOWED = {
    "loom-ir": set(),
    "loom-decode": {"loom-ir"},
    "loom-jit": {"loom-ir", "loom-decode"},
    "loom-runtime": {"loom-ir", "loom-decode", "loom-jit"},
    "loom-ffi": {"loom-runtime"},
    "loom-runner": {"loom-runtime"},
    "loom-sql": {"loom-decode"},
    "loom-host": set(),
    "loom-mcp": {"loom-host"},
    "loom-compute-node": {"loom-host"},
    "loom-sensor": {"loom-runtime"},
    "loom-duckdb-plan": {"loom-ir", "loom-decode"},
    "loom-duckdb": {
        "loom-duckdb-plan",
        "loom-ffi",
        "loom-ir",
        "loom-parquet-ingress",
        "loom-decode",
        "loom-runtime",
    },
    "loom-cli": {
        "loom-duckdb-plan",
        "loom-lance-layout",
        "loom-parquet-ingress",
        "loom-runner",
        "loom-safetensors-layout",
        "loom-sql",
        "loom-decode",
        "loom-runtime",
    },
    "loom-source-ingress": set(),
    "loom-lance-layout": {"loom-ir"},
    "loom-safetensors-layout": {"loom-ir", "loom-decode"},
    "loom-lance-ingress": {"loom-source-ingress"},
    "loom-parquet-ingress": {"loom-ir", "loom-source-ingress"},
}


def cargo(*args):
    return subprocess.check_output(["cargo", *args], cwd=ROOT, text=True)


def main():
    packages = json.loads(
        cargo(
            "metadata", "--format-version=1", "--locked", "--no-deps", "--all-features"
        )
    )["packages"]
    errors = []
    names = {pkg["name"] for pkg in packages}
    for name in sorted(names ^ ALLOWED.keys()):
        errors.append(f"{name}: workspace and architecture rules disagree")
    for sdk in ("lance", "parquet"):
        users = {
            pkg["name"]
            for pkg in packages
            for dep in pkg["dependencies"]
            if dep["name"] == sdk and dep["kind"] != "dev"
        }
        if users != {f"loom-{sdk}-ingress"}:
            errors.append(
                f"{sdk} SDK must stay in its ingress adapter, found {sorted(users)}"
            )
    # The C ABI may marshal Arrow batches and JSON policy, but has no host SDK.
    abi = {
        "loom-runtime",
        "arrow-array",
        "arrow-schema",
        "arrow-ipc",
        "serde",
        "serde_json",
    }
    for pkg in packages:
        for dep in pkg["dependencies"]:
            if (
                pkg["name"] == "loom-ffi"
                and dep["kind"] is None
                and dep["name"] not in abi
            ):
                errors.append(f"unexpected C ABI dependency: {dep['name']}")
            if dep["kind"] == "dev" or not (dep.get("path") or dep["name"] in names):
                continue
            if dep["name"] not in ALLOWED.get(pkg["name"], set()):
                errors.append(f"{pkg['name']} must not depend on {dep['name']}")
    host = ("parquet", "duckdb", "lance", "reqwest", "hyper", "tokio")
    frontend = ("sqlparser", "yaml-rust2")
    for package, flag, forbidden in [
        ("loom-runtime", "--all-features", host + frontend + ("arrow",)),
        ("loom-ffi", "--all-features", host + frontend),
        ("loom-sql", "--all-features", host + ("arrow", "loom-jit", "llvm-sys")),
        (
            "loom-cli",
            "--no-default-features",
            ("arrow", "parquet", "lance", "loom-ffi"),
        ),
    ]:
        tree = cargo(
            "tree",
            "--locked",
            "-p",
            package,
            flag,
            "--edges",
            "normal,build",
            "--prefix",
            "none",
            "--format",
            "{p}",
        )
        for dep in sorted({row.split()[0] for row in tree.splitlines() if row}):
            if any(dep == key or dep.startswith(key + "-") for key in forbidden):
                errors.append(f"{package} {flag} pulls in {dep}")
    if errors:
        sys.exit("\n".join(errors))
    print(f"PASS {len(names)} workspace packages and production dependency trees")


if __name__ == "__main__":
    main()
