#!/usr/bin/env python3
"""Audit Lean theorem dependencies emitted by #print axioms.

General assurance theorems may use Lean's standard logical axioms, but not
sorryAx, Lean.ofReduceBool (native_decide), or project-specific axioms.
"""

from pathlib import Path
import re
import sys

ALLOWED = {"propext", "Classical.choice", "Quot.sound"}
DEPENDS = re.compile(r"depends on axioms:\s*\[([^]]*)\]")
NO_AXIOMS = re.compile(r"does not depend on any axioms")


def check(path: Path) -> list[str]:
    errors = []
    text = path.read_text(encoding="utf-8")
    if not text.strip():
        return [f"{path}: empty axiom audit"]
    declarations = 0
    for line in text.splitlines():
        match = DEPENDS.search(line)
        if match:
            declarations += 1
            axioms = {item.strip() for item in match.group(1).split(",") if item.strip()}
            unexpected = sorted(axioms - ALLOWED)
            if unexpected:
                errors.append(f"{path}: unexpected axioms: {', '.join(unexpected)}")
        elif NO_AXIOMS.search(line):
            declarations += 1
        elif "sorryAx" in line or "Lean.ofReduceBool" in line:
            errors.append(f"{path}: forbidden computational proof dependency: {line.strip()}")
    if declarations == 0:
        errors.append(f"{path}: no #print axioms results found")
    return errors


def main() -> int:
    if len(sys.argv) < 2:
        print("usage: check_lean_axioms.py AUDIT_OUTPUT...", file=sys.stderr)
        return 2
    errors = []
    for name in sys.argv[1:]:
        path = Path(name)
        if not path.is_file():
            errors.append(f"{path}: missing axiom audit")
            continue
        errors.extend(check(path))
    if errors:
        for error in errors:
            print(f"ERROR: {error}", file=sys.stderr)
        return 1
    print(f"Lean axiom audit: {len(sys.argv) - 1} file(s), standard axioms only")
    print("OK")
    return 0


if __name__ == "__main__":
    sys.exit(main())
