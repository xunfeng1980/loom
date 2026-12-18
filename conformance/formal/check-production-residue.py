#!/usr/bin/env python3
"""Reject legacy L2Core execution symbols in production source and dependencies."""

import json
from pathlib import Path
import re
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[2]
REFERENCE = ROOT / "contrib/l2core-reference"
PRODUCTION_ROOTS = (
    ROOT / "crates",
    ROOT / "contrib/sql-ext",
    ROOT / "contrib/duckdb-ext",
)
SOURCE_SUFFIXES = {
    ".c",
    ".cc",
    ".cmake",
    ".cpp",
    ".cxx",
    ".h",
    ".hh",
    ".hpp",
    ".proto",
    ".rs",
}
SOURCE_NAMES = {"CMakeLists.txt"}
SKIPPED_DIRECTORIES = {
    ".git",
    "benches",
    "target",
    "tests",
}
FORBIDDEN_SYMBOLS = (
    "loom.physical.v1.Kernel",
    "interpret_l2core",
    "decode_l2core_program",
    "verify_l2_core",
)
LEGACY_REJECTION_PATH = ROOT / "crates/substrait-l2core/src/program.rs"
LEGACY_REJECTION_DECLARATION = (
    'const LEGACY_KERNEL: &str = "type.googleapis.com/loom.physical.v1.Kernel";'
)
LEGACY_REJECTION_USE = re.compile(
    r"Some\(LEGACY_KERNEL\)\s*=>\s*Err\(Error::validate\(\s*"
    r'"legacy_kernel",'
)


def is_relative_to(path, parent):
    try:
        path.relative_to(parent)
        return True
    except ValueError:
        return False


def production_sources():
    for root in PRODUCTION_ROOTS:
        if not root.exists():
            continue
        for path in root.rglob("*"):
            if not path.is_file():
                continue
            if any(part in SKIPPED_DIRECTORIES for part in path.parts):
                continue
            if is_relative_to(path, REFERENCE):
                continue
            if path.suffix in SOURCE_SUFFIXES or path.name in SOURCE_NAMES:
                yield path


def production_lines(path, text):
    lines = text.splitlines()
    if path.suffix != ".rs":
        return list(enumerate(lines, 1))
    result = []
    index = 0
    while index < len(lines):
        if lines[index].strip() == "#[cfg(test)]":
            item = index + 1
            while item < len(lines) and not lines[item].strip():
                item += 1
            if item < len(lines) and lines[item].lstrip().startswith("mod "):
                depth = 0
                started = False
                while item < len(lines):
                    depth += lines[item].count("{")
                    started = started or "{" in lines[item]
                    depth -= lines[item].count("}")
                    item += 1
                    if started and depth == 0:
                        break
                index = item
                continue
        result.append((index + 1, lines[index]))
        index += 1
    return result


def legacy_rejection_declaration(path, lines):
    if path != LEGACY_REJECTION_PATH:
        return set(), []
    relative = path.relative_to(ROOT)
    declarations = [
        line_number
        for line_number, line in lines
        if line.strip() == LEGACY_REJECTION_DECLARATION
    ]
    production_text = "\n".join(line for _, line in lines)
    occurrences = re.findall(r"\bLEGACY_KERNEL\b", production_text)
    rejection_uses = LEGACY_REJECTION_USE.findall(production_text)
    if (
        len(declarations) == 1
        and len(occurrences) == 2
        and len(rejection_uses) == 1
    ):
        return set(declarations), []
    if declarations or occurrences:
        return set(), [
            f"{relative}: LEGACY_KERNEL must have one exact declaration and one "
            'use returning Err(Error::validate("legacy_kernel", ...))'
        ]
    return set(), []


def check_sources():
    failures = []
    checked = 0
    for path in production_sources():
        checked += 1
        text = path.read_text(encoding="utf-8")
        lines = production_lines(path, text)
        allowed_declarations, exemption_failures = legacy_rejection_declaration(
            path, lines
        )
        failures.extend(exemption_failures)
        for symbol in FORBIDDEN_SYMBOLS:
            for line_number, line in lines:
                if symbol not in line:
                    continue
                if (
                    symbol == FORBIDDEN_SYMBOLS[0]
                    and line_number in allowed_declarations
                ):
                    continue
                relative = path.relative_to(ROOT)
                failures.append(
                    f"{relative}:{line_number}: production residue: {symbol}"
                )
    return failures, checked


def check_dependencies():
    command = [
        "cargo",
        "metadata",
        "--format-version",
        "1",
        "--locked",
    ]
    result = subprocess.run(
        command,
        cwd=ROOT,
        text=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    if result.returncode != 0:
        return [f"cargo metadata failed:\n{result.stderr.strip()}"], 0

    metadata = json.loads(result.stdout)
    packages = {package["id"]: package for package in metadata["packages"]}
    nodes = {node["id"]: node for node in metadata["resolve"]["nodes"]}
    reachable = set()
    pending = list(metadata["workspace_members"])
    while pending:
        package_id = pending.pop()
        if package_id in reachable:
            continue
        reachable.add(package_id)
        for dependency in nodes[package_id]["deps"]:
            kinds = dependency.get("dep_kinds") or []
            if any(item.get("kind") != "dev" for item in kinds):
                pending.append(dependency["pkg"])

    failures = []
    for package_id in sorted(reachable):
        package = packages[package_id]
        manifest = Path(package["manifest_path"])
        if "l2core-reference" in package["name"] or is_relative_to(manifest, REFERENCE):
            failures.append(
                "production dependency reaches reference package: "
                f"{package['name']} ({manifest.relative_to(ROOT)})"
            )
    return failures, len(reachable)


def main():
    source_failures, source_count = check_sources()
    dependency_failures, dependency_count = check_dependencies()
    failures = source_failures + dependency_failures
    if failures:
        for failure in failures:
            print(f"ERROR: {failure}", file=sys.stderr)
        print(f"FAILED: {len(failures)} production residue error(s)", file=sys.stderr)
        return 1
    print(
        f"production residue: {source_count} source files and "
        f"{dependency_count} reachable normal/build packages checked"
    )
    print("OK")
    return 0


if __name__ == "__main__":
    sys.exit(main())
