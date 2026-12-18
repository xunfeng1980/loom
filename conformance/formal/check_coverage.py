#!/usr/bin/env python3
"""Validate Loom's formal evidence baseline and its public claim links."""

import json
import re
import sys
from pathlib import Path, PurePosixPath
from urllib.parse import unquote

ROOT = Path(__file__).resolve().parents[2]
MATRIX = Path(__file__).resolve().with_name("coverage.json")
CATEGORIES = {
    "model-proved",
    "rust-checked",
    "differential",
    "externally-verified",
    "unverified",
}
REQUIRED_UNVERIFIED = {"substrait-l2core", "RecordInput", "Streaming", "SQL", "LLVM"}
REQUIRED_PATHS = {
    "substrait-l2core-production": "production",
    "substrait-l2core-lean-model": "production",
    "l2s1-k-rust-differential": "production",
    "indexed-model": "production",
    "record-layout-rust-checks": "production",
    "l2core-model": "reference",
    "k-lean-pure-append-refinement": "reference",
    "l2core-rust-verifier": "reference",
    "k-l2core-differential": "reference",
}
MARKDOWN_FILES = [
    "README.md",
    "README-zh.md",
    "contrib/kloom/README.md",
    "contrib/kloom/docs/SEMANTICS.md",
    "conformance/formal/README.md",
    "conformance/kaitai/README.md",
    "docs/cli.md",
    "docs/duckdb-ai.md",
    "docs/duckdb-file-versions.md",
    "docs/duckdb.md",
    "docs/mcap.md",
    "docs/runtime.md",
    "docs/substrait.md",
]
CLAIM_FILES = MARKDOWN_FILES
FORBIDDEN_CLAIMS = {
    "unqualified end-to-end verification": re.compile(
        r"\bend[- ]to[- ]end\s+(?:formally\s+)?verified\b|端到端已验证|端到端形式化证明完成",
        re.IGNORECASE,
    ),
    "completed formal verification": re.compile(
        r"\b(?:formal\s+verification|proofs?)\s+(?:are\s+|is\s+)?complete\b|证明完成",
        re.IGNORECASE,
    ),
    "Rust verifier soundness": re.compile(
        r"\brust\s+verifier\s+(?:is|has\s+been)\s+(?:proved\s+|proven\s+)?sound\b"
        r"|Rust\s*验证器已证明",
        re.IGNORECASE,
    ),
    "native code correctness": re.compile(
        r"\b(?:llvm|native)\s+(?:machine\s+)?code\s+(?:is|are)\s+"
        r"(?:formally\s+)?(?:proved|proven|verified|correct)\b|LLVM\s*机器码已证明正确",
        re.IGNORECASE,
    ),
    "universal K/Rust equivalence": re.compile(
        r"\bk\s+and\s+rust\s+(?:are|have)\s+semantically\s+equivalent\b"
        r"|K\s*与\s*Rust\s*语义等价",
        re.IGNORECASE,
    ),
    "universal Arrow output proof": re.compile(
        r"\ball\s+(?:arrow\s+)?outputs?\s+(?:are|is)\s+"
        r"(?:formally\s+)?(?:proved|proven|verified)\b|所有.{0,24}Arrow.{0,24}已.{0,8}证明",
        re.IGNORECASE,
    ),
}
MARKDOWN_LINK = re.compile(r"!?\[[^\]]*\]\(([^)]+)\)")
HTML_LINK = re.compile(
    r"<(?:a|img)\b[^>]*?(?:href|src)=[\"']([^\"']+)[\"'][^>]*>", re.IGNORECASE
)
HEADING = re.compile(r"^ {0,3}#{1,6}\s+(.+?)\s*#*\s*$", re.MULTILINE)


def nonempty_string(value):
    return isinstance(value, str) and bool(value.strip())


def validate_matrix(data):
    errors = []
    if not isinstance(data, dict):
        return ["coverage root must be an object"]
    if data.get("schema_version") != 1:
        errors.append("schema_version must be 1")
    if not nonempty_string(data.get("description")):
        errors.append("description must be a non-empty string")

    categories = data.get("categories")
    if not isinstance(categories, dict):
        errors.append("categories must be an object")
        categories = {}
    if set(categories) != CATEGORIES:
        errors.append(
            "categories must exactly contain " + ", ".join(sorted(CATEGORIES))
        )
    for name, description in categories.items():
        if not nonempty_string(description):
            errors.append(f"category {name!r} needs a non-empty definition")

    entries = data.get("entries")
    if not isinstance(entries, list) or not entries:
        errors.append("entries must be a non-empty array")
        entries = []
    identifiers = set()
    used_categories = set()
    unverified_components = set()
    required_fields = {
        "id",
        "component",
        "category",
        "scope",
        "evidence",
        "limits",
        "end_to_end_proof",
    }
    for index, entry in enumerate(entries):
        label = f"entries[{index}]"
        if not isinstance(entry, dict):
            errors.append(f"{label} must be an object")
            continue
        missing = required_fields - set(entry)
        if missing:
            errors.append(f"{label} missing fields: {', '.join(sorted(missing))}")
        identifier = entry.get("id")
        if nonempty_string(identifier):
            if identifier in identifiers:
                errors.append(f"duplicate entry id: {identifier}")
            identifiers.add(identifier)
            label = identifier
        else:
            errors.append(f"{label} needs a non-empty id")
        component = entry.get("component")
        if not nonempty_string(component):
            errors.append(f"{label} needs a non-empty component")
        if not nonempty_string(entry.get("scope")):
            errors.append(f"{label} needs a non-empty scope")
        category = entry.get("category")
        if category not in CATEGORIES:
            errors.append(f"{label} has unknown category {category!r}")
        else:
            used_categories.add(category)
        if entry.get("end_to_end_proof") is not False:
            errors.append(f"{label} must set end_to_end_proof to false")

        evidence = entry.get("evidence")
        if not isinstance(evidence, list) or not evidence:
            errors.append(f"{label} needs at least one evidence path")
            evidence = []
        for relative in evidence:
            if not nonempty_string(relative):
                errors.append(f"{label} contains an empty evidence path")
                continue
            path = PurePosixPath(relative)
            if path.is_absolute() or ".." in path.parts or "\\" in relative:
                errors.append(f"{label} has unsafe evidence path: {relative}")
            elif not (ROOT / path).exists():
                errors.append(f"{label} has missing evidence path: {relative}")
        limits = entry.get("limits")
        if (
            not isinstance(limits, list)
            or not limits
            or any(not nonempty_string(limit) for limit in limits)
        ):
            errors.append(f"{label} needs at least one non-empty limit")
        if category == "unverified" and nonempty_string(component):
            if component in unverified_components:
                errors.append(f"duplicate unverified component: {component}")
            unverified_components.add(component)

    if used_categories != CATEGORIES:
        errors.append(
            "categories without entries: "
            + ", ".join(sorted(CATEGORIES - used_categories))
        )

    execution_paths = data.get("execution_paths")
    if not isinstance(execution_paths, dict) or set(execution_paths) != {
        "production",
        "reference",
    }:
        errors.append("execution_paths must exactly contain production and reference")
        execution_paths = {}
    assigned = {}
    for execution_path in ("production", "reference"):
        entry_ids = execution_paths.get(execution_path, [])
        if (
            not isinstance(entry_ids, list)
            or any(not nonempty_string(identifier) for identifier in entry_ids)
            or len(set(entry_ids)) != len(entry_ids)
        ):
            errors.append(f"execution_paths.{execution_path} must contain unique ids")
            continue
        for identifier in entry_ids:
            if identifier in assigned:
                errors.append(f"entry assigned to both execution paths: {identifier}")
            assigned[identifier] = execution_path
    if set(assigned) != identifiers:
        errors.append("execution_paths must assign every entry exactly once")
    for identifier, expected in REQUIRED_PATHS.items():
        if assigned.get(identifier) != expected:
            errors.append(f"{identifier} must belong to {expected}")

    end_to_end = data.get("end_to_end_proof")
    if not isinstance(end_to_end, dict):
        errors.append("end_to_end_proof must be an object")
        end_to_end = {}
    if end_to_end.get("status") != "unverified":
        errors.append("end_to_end_proof.status must be 'unverified'")
    if not nonempty_string(end_to_end.get("statement")):
        errors.append("end_to_end_proof.statement must be non-empty")
    excluded = end_to_end.get("excluded_components")
    if (
        not isinstance(excluded, list)
        or any(not nonempty_string(component) for component in excluded)
        or len(set(excluded)) != len(excluded)
    ):
        errors.append("excluded_components must be a list of unique non-empty strings")
        excluded = []
    missing_required = REQUIRED_UNVERIFIED - set(excluded)
    if missing_required:
        errors.append(
            "missing required end-to-end exclusions: "
            + ", ".join(sorted(missing_required))
        )
    if set(excluded) != unverified_components:
        errors.append(
            "excluded_components must exactly match the components of unverified entries"
        )
    for component in sorted(REQUIRED_UNVERIFIED & unverified_components):
        matching = [
            entry
            for entry in entries
            if isinstance(entry, dict) and entry.get("component") == component
        ]
        if any(entry.get("category") != "unverified" for entry in matching):
            errors.append(f"{component} must remain explicitly unverified")
    return errors


def validate_claims(data):
    errors = []
    documents = [(name, (ROOT / name).read_text(encoding="utf-8")) for name in CLAIM_FILES]
    documents.append((str(MATRIX.relative_to(ROOT)), json.dumps(data, ensure_ascii=False)))
    for name, text in documents:
        for description, pattern in FORBIDDEN_CLAIMS.items():
            match = pattern.search(text)
            if match:
                line = text.count("\n", 0, match.start()) + 1
                errors.append(f"{name}:{line}: forbidden {description} claim")

    scope_href = "docs/runtime.md#what-the-host-must-check"
    english = (ROOT / "README.md").read_text(encoding="utf-8")
    english_link = f'<a href="{scope_href}">Verified execution</a>'
    if english_link not in english or "Verified execution" in english.replace(
        english_link, ""
    ):
        errors.append("README.md: 'Verified execution' must link to the detailed scope")
    chinese = (ROOT / "README-zh.md").read_text(encoding="utf-8")
    chinese_link = f'<a href="{scope_href}">验证</a>并执行'
    if chinese_link not in chinese:
        errors.append("README-zh.md: '验证并执行' must link to the detailed scope")
    return errors


def slugify(heading):
    heading = re.sub(r"<[^>]+>", "", heading)
    heading = re.sub(r"\[([^]]+)]\([^)]+\)", r"\1", heading)
    heading = re.sub(r"[`*_~]", "", heading).strip().lower()
    return "".join(
        character for character in heading
        if character.isalnum() or character in " -_"
    ).replace(" ", "-")


def anchors(path):
    text = path.read_text(encoding="utf-8")
    result = set()
    counts = {}
    for match in HEADING.finditer(text):
        base = slugify(match.group(1))
        count = counts.get(base, 0)
        counts[base] = count + 1
        result.add(base if count == 0 else f"{base}-{count}")
    return result


def split_target(raw):
    target = raw.strip()
    if target.startswith("<") and ">" in target:
        target = target[1:target.index(">")]
    else:
        target = target.split(maxsplit=1)[0]
    if not target or target.startswith("#"):
        return None
    if re.match(r"^[A-Za-z][A-Za-z0-9+.-]*:", target):
        return None
    return target


def validate_markdown_links():
    errors = []
    checked = 0
    anchor_cache = {}
    for name in MARKDOWN_FILES:
        source = ROOT / name
        text = source.read_text(encoding="utf-8")
        targets = MARKDOWN_LINK.findall(text) + HTML_LINK.findall(text)
        for raw in targets:
            target = split_target(raw)
            if target is None:
                continue
            checked += 1
            file_part, separator, fragment = target.partition("#")
            destination = (source.parent / unquote(file_part)).resolve()
            try:
                destination.relative_to(ROOT)
            except ValueError:
                errors.append(f"{name}: link escapes repository: {target}")
                continue
            if not destination.exists():
                errors.append(f"{name}: missing local link target: {target}")
                continue
            if separator and destination.suffix.lower() == ".md":
                if destination not in anchor_cache:
                    anchor_cache[destination] = anchors(destination)
                if unquote(fragment) not in anchor_cache[destination]:
                    errors.append(f"{name}: missing heading anchor: {target}")
    return errors, checked


def main():
    try:
        data = json.loads(MATRIX.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as error:
        print(f"coverage: {error}", file=sys.stderr)
        return 1
    errors = validate_matrix(data)
    errors.extend(validate_claims(data))
    link_errors, link_count = validate_markdown_links()
    errors.extend(link_errors)
    if errors:
        for error in errors:
            print(f"ERROR: {error}", file=sys.stderr)
        print(f"FAILED: {len(errors)} error(s)", file=sys.stderr)
        return 1
    entries = data["entries"]
    exclusions = data["end_to_end_proof"]["excluded_components"]
    paths = data["execution_paths"]
    print(
        f"coverage: {len(entries)} entries ({len(paths['production'])} production, "
        f"{len(paths['reference'])} reference), {len(CATEGORIES)} categories, "
        f"{len(exclusions)} explicit end-to-end exclusions"
    )
    print(f"claims: scoped wording validated in {len(CLAIM_FILES) + 1} inputs")
    print(f"markdown: {link_count} local links validated in {len(MARKDOWN_FILES)} files")
    print("OK")
    return 0


if __name__ == "__main__":
    sys.exit(main())
