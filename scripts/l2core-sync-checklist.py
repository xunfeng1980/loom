#!/usr/bin/env python3
"""Shared Kernel syntax inventory.

Performs a lightweight, best-effort comparison of the AST inventories
across four artifacts:
  1. K spec        — contrib/kloom/src/kloom.k
  2. Rust core     — crates/loom-ir-core/src/l2_core.rs
  3. Lean formal   — contrib/kloom/formal/LoomCore.lean
  4. Substrait Kernel — crates/loom-ir-core/physical.proto

This checks only the presence of common constructors and operators. Run
semantic_parity in Lean and K modes to compare accepted and rejected cases.
  ✓  found in all four
  ⚠  missing in one or more artifacts

Exit 0 if no critical divergences, 1 otherwise.
"""

import re
import sys
from pathlib import Path
from dataclasses import dataclass
from typing import List

ROOT = Path(__file__).resolve().parent.parent


def read_text(rel_path: str) -> str:
    return (ROOT / rel_path).read_text()


# ---------------------------------------------------------------------------
# Simple presence detectors
# ---------------------------------------------------------------------------

def k_has(token: str, text: str) -> bool:
    # K productions are quoted or bare words inside syntax blocks
    return token in text


def rust_has(token: str, text: str) -> bool:
    # Rust enum variants are PascalCase
    return token in text


def lean_has(token: str, text: str) -> bool:
    # Lean constructors are camelCase after a pipe
    return token in text


# ---------------------------------------------------------------------------
# Check items
# ---------------------------------------------------------------------------

@dataclass
class CheckItem:
    name: str
    k_tokens: List[str]
    rust_tokens: List[str]
    lean_tokens: List[str]
    protobuf_name: str


CHECKS: List[CheckItem] = [
    # ScalarExpr operators
    CheckItem(
        "ScalarExpr::Add",
        k_tokens=['"add"'],
        rust_tokens=["Add"],
        lean_tokens=["add"],
        protobuf_name="ADD",
    ),
    CheckItem(
        "ScalarExpr::Sub",
        k_tokens=['"sub"'],
        rust_tokens=["Sub"],
        lean_tokens=["sub"],
        protobuf_name="SUB",
    ),
    CheckItem(
        "ScalarExpr::Mul",
        k_tokens=['"mul"'],
        rust_tokens=["Mul"],
        lean_tokens=["mul"],
        protobuf_name="MUL",
    ),
    CheckItem(
        "ScalarExpr::Min (Phase 48 P1)",
        k_tokens=['"min"'],
        rust_tokens=["Min"],
        lean_tokens=["min"],
        protobuf_name="MIN",
    ),
    CheckItem(
        "ScalarExpr::Max (Phase 48 P1)",
        k_tokens=['"max"'],
        rust_tokens=["Max"],
        lean_tokens=["max"],
        protobuf_name="MAX",
    ),
    CheckItem(
        "ScalarExpr::Eq",
        k_tokens=['"eq"'],
        rust_tokens=["Eq"],
        lean_tokens=["eq"],
        protobuf_name="EQ",
    ),
    CheckItem(
        "ScalarExpr::Lt",
        k_tokens=['"lt"'],
        rust_tokens=["Lt"],
        lean_tokens=["lt"],
        protobuf_name="LT",
    ),
    CheckItem(
        "ScalarExpr::Le",
        k_tokens=['"le"'],
        rust_tokens=["Le"],
        lean_tokens=["le"],
        protobuf_name="LE",
    ),
    # Stmt / L2CoreStmt / Stmt constructors
    CheckItem(
        "Stmt::AppendValue",
        k_tokens=["appendValue"],
        rust_tokens=["AppendValue"],
        lean_tokens=["appendValue"],
        protobuf_name="append_value",
    ),
    CheckItem(
        "Stmt::AppendNull",
        k_tokens=["appendNull"],
        rust_tokens=["AppendNull"],
        lean_tokens=["appendNull"],
        protobuf_name="append_null",
    ),
    CheckItem(
        "Stmt::ForRange",
        k_tokens=["forRange"],
        rust_tokens=["ForRange"],
        lean_tokens=["forRange"],
        protobuf_name="for_range",
    ),
    CheckItem(
        "Stmt::CursorLoop",
        k_tokens=["cursorLoop"],
        rust_tokens=["CursorLoop"],
        lean_tokens=["cursorLoop"],
        protobuf_name="cursor_loop",
    ),
    CheckItem(
        "Stmt::ReadInput",
        k_tokens=["readInput"],
        rust_tokens=["ReadInput"],
        lean_tokens=["readInput"],
        protobuf_name="read_input",
    ),
    CheckItem(
        "Stmt::LetScalar",
        k_tokens=["letScalar"],
        rust_tokens=["LetScalar"],
        lean_tokens=["letScalar"],
        protobuf_name="let_scalar",
    ),
    CheckItem(
        "Stmt::FailClosed",
        k_tokens=["failClosed"],
        rust_tokens=["FailClosed"],
        lean_tokens=["failClosed"],
        protobuf_name="fail_closed",
    ),
    # ScalarType / L2Ty variants
    CheckItem(
        "Type::Int32",
        k_tokens=["int32"],
        rust_tokens=["Int32"],
        lean_tokens=["int32"],
        protobuf_name="I32",
    ),
    CheckItem(
        "Type::Int64",
        k_tokens=["int64"],
        rust_tokens=["Int64"],
        lean_tokens=["int64"],
        protobuf_name="I64",
    ),
    CheckItem(
        "Type::UInt32",
        k_tokens=["uint32"],
        rust_tokens=["UInt32"],
        lean_tokens=["uint32"],
        protobuf_name="U32",
    ),
    CheckItem(
        "Type::UInt64",
        k_tokens=["uint64"],
        rust_tokens=["UInt64"],
        lean_tokens=["uint64"],
        protobuf_name="U64",
    ),
    CheckItem(
        "Type::Float32",
        k_tokens=["float32"],
        rust_tokens=["Float32"],
        lean_tokens=["float32"],
        protobuf_name="F32",
    ),
    CheckItem(
        "Type::Float64",
        k_tokens=["float64"],
        rust_tokens=["Float64"],
        lean_tokens=["float64"],
        protobuf_name="F64",
    ),
    CheckItem(
        "Type::Bool",
        k_tokens=["boolTy"],
        rust_tokens=["Bool"],
        lean_tokens=["| bool"],
        protobuf_name="BOOLEAN",
    ),
    # Capability kinds
    CheckItem(
        "Capability::Input",
        k_tokens=['"input"'],
        rust_tokens=["InputSlice"],
        lean_tokens=["input"],
        protobuf_name="input",
    ),
    CheckItem(
        "Capability::Output",
        k_tokens=['"builder"'],
        rust_tokens=["OutputBuilder"],
        lean_tokens=["output"],
        protobuf_name="builder",
    ),
]


# ---------------------------------------------------------------------------
# Main
# ---------------------------------------------------------------------------

def main() -> int:
    kloom = read_text("contrib/kloom/src/kloom.k")
    rust = read_text("crates/loom-ir-core/src/l2_core.rs")
    lean = read_text("contrib/kloom/formal/LoomCore.lean")

    protobuf = read_text("crates/loom-ir-core/physical.proto")

    ok = True
    print("=" * 70)
    print("Substrait Kernel and L2Core shared syntax")
    print("=" * 70)
    print(f"Artifacts:")
    print(f"  K     — contrib/kloom/src/kloom.k")
    print(f"  Rust  — crates/loom-ir-core/src/l2_core.rs")
    print("  Lean  — contrib/kloom/formal/LoomCore.lean")
    print("  Proto — crates/loom-ir-core/physical.proto")
    print()

    for item in CHECKS:
        k_found = any(k_has(t, kloom) for t in item.k_tokens)
        r_found = any(rust_has(t, rust) for t in item.rust_tokens)
        l_found = any(lean_has(t, lean) for t in item.lean_tokens)

        p_found = re.search(rf"\b{item.protobuf_name}\s*=", protobuf)
        missing = []
        if not p_found:
            missing.append("Protobuf")
        if not k_found:
            missing.append("K")
        if not r_found:
            missing.append("Rust")
        if not l_found:
            missing.append("Lean")

        if missing:
            ok = False
            print(f"⚠ {item.name:45s}  missing: {', '.join(missing)}")
        else:
            print(f"✓ {item.name:45s}")

    # Extra: report Min/Max K rule coverage (Phase 48 P1)
    print()
    print("-" * 70)
    print("Phase 48 P1  —  Min/Max K rule coverage")
    print("-" * 70)
    for rule in ["EvalConst(min", "EvalConst(max", "TypeOfMinCheck", "TypeOfMaxCheck"]:
        found = rule in kloom
        status = "✓" if found else "⚠"
        if not found:
            ok = False
        print(f"{status} {rule}")

    # Extra: report persistent disable store (Phase 48 P3)
    print()
    print("-" * 70)
    print("Phase 48 P3  —  Persistent disable store")
    print("-" * 70)
    jit_rs = read_text("crates/loom-ffi/src/jit/jit.rs")
    has_store = "DisableStore" in jit_rs and "save" in jit_rs and "load_or_default" in jit_rs
    has_env = "LOOM_DISABLE_STORE_PATH" in jit_rs
    status = "✓" if has_store else "⚠"
    print(f"{status} DisableStore struct with save/load")
    status = "✓" if has_env else "⚠"
    print(f"{status} LOOM_DISABLE_STORE_PATH env override")

    # Extra: report corpus generator (Phase 48 P4)
    print()
    print("-" * 70)
    print("Phase 48 P4  —  Corpus generator")
    print("-" * 70)
    corpus_rs = read_text("crates/loom-vortex-ingress/src/corpus.rs")
    has_builder = "CorpusBuilder" in corpus_rs
    has_min_max = "include_min_max" in corpus_rs
    status = "✓" if has_builder else "⚠"
    print(f"{status} CorpusBuilder")
    status = "✓" if has_min_max else "⚠"
    print(f"{status} include_min_max flag")

    print()
    print("=" * 70)
    if ok:
        print("RESULT: PASS — no critical divergences detected.")
        return 0
    else:
        print("RESULT: FAIL — some constructs are missing in one or more artifacts.")
        return 1


if __name__ == "__main__":
    sys.exit(main())
