"""Small Substrait 0.110 producer and bindings to the existing Loom entry points."""

import re
import subprocess
import tempfile
from contextlib import contextmanager
from dataclasses import dataclass, replace
from pathlib import Path

from substrait import algebra_pb2 as alg
from substrait.plan_pb2 import ExecutionBehavior, Plan
from substrait.type_pb2 import Type


def identifier(name):
    if not isinstance(name, str) or not re.fullmatch(r"[A-Za-z_][A-Za-z_0-9]*", name):
        raise ValueError(f"Expected a simple identifier, got {name!r}")
    return name


@dataclass(frozen=True)
class Field:
    name: str
    kind: str
    nullable: bool = True

    def wire(self):
        nullability = (
            Type.NULLABILITY_NULLABLE if self.nullable else Type.NULLABILITY_REQUIRED
        )
        return Type(**{self.kind: {"nullability": nullability}})


def column(index):
    expr = alg.Expression()
    ref = expr.selection
    ref.direct_reference.struct_field.field = index
    ref.root_reference.SetInParent()
    return expr


def source(name, fields):
    row = {
        "types": [f.wire() for f in fields],
        "nullability": Type.NULLABILITY_REQUIRED,
    }
    schema = {"names": [f.name for f in fields], "struct": row}
    return alg.Rel(read={"named_table": {"names": [name]}, "base_schema": schema})


class Builder:
    """Allocate function anchors once per plan, including both sides of a merge."""

    def __init__(self, *, backend="duckdb"):
        if backend not in ("jit", "duckdb"):
            raise ValueError("backend must be jit or duckdb")
        self.jit = backend == "jit"
        self.binding = None
        self.plan = Plan()
        self.plan.version.minor_number = 110
        self.plan.version.producer = (
            "substrait-l2core/1" if self.jit else "loom-pandas-ext"
        )
        self.plan.execution_behavior.variable_eval_mode = (
            ExecutionBehavior.VARIABLE_EVALUATION_MODE_PER_PLAN
        )
        self._urns = {}
        self._functions = {}
        self._nodes = 0

    def read(self, name, fields):
        if self.jit:
            if self.binding is not None:
                raise ValueError(
                    "JIT dataframe input requires exactly one named source"
                )
            if any(f.kind not in ("i32", "i64") for f in fields):
                raise ValueError(
                    "JIT dataframe input supports signed i32 and i64 fields"
                )
            # A JIT source has a packed, required schema. The binding must
            # reject missing values before packing, including unused fields.
            fields = tuple(replace(f, nullable=False) for f in fields)
            self.binding = name, fields
        return source(name, fields)

    def lower(self, frame):
        self._nodes += 1
        if self._nodes > 256:
            raise ValueError("Too many operations in the dataframe plan")
        rel = frame._emit(self)
        if not frame._order:
            return rel
        sorts = [
            alg.SortField(
                expr=column(index),
                direction=(
                    alg.SortField.SORT_DIRECTION_ASC_NULLS_LAST
                    if asc
                    else alg.SortField.SORT_DIRECTION_DESC_NULLS_LAST
                ),
            )
            for index, asc in frame._order
        ]
        return alg.Rel(sort={"input": rel, "sorts": sorts})

    def call(self, signature, output, *args):
        library, name = signature.split(".", 1)
        if library not in self._urns:
            self._urns[library] = len(self._urns)
            self.plan.extension_urns.add(
                extension_urn_anchor=self._urns[library],
                urn=f"extension:io.substrait:functions_{library}",
            )
        if signature not in self._functions:
            self._functions[signature] = len(self._functions)
            fn = self.plan.extensions.add().extension_function
            fn.extension_urn_reference = self._urns[library]
            fn.function_anchor = self._functions[signature]
            fn.name = name
        return {
            "function_reference": self._functions[signature],
            "arguments": [{"value": a} for a in args],
            "output_type": output.wire(),
        }

    def predicate(self, name, *args, nullable=False):
        signature = name + ":" + "_".join(["any"] * len(args))
        return alg.Expression(
            scalar_function=self.call(
                "comparison." + signature,
                Field("", "bool", nullable and not self.jit),
                *args,
            )
        )

    def finish(self, frame):
        root = self.lower(frame)
        self.plan.relations.add(root={"input": root, "names": frame.columns})
        if self.jit and self.plan.ByteSize() > 64 << 10:
            raise ValueError("L2S1 plans are limited to 64 KiB")
        if self.plan.ByteSize() > 1 << 20:
            raise ValueError("Loom plans are limited to 1 MiB")
        return self.plan


def describe(rel, indent=""):
    op = rel.WhichOneof("rel_type")
    node = getattr(rel, op)
    if op == "read":
        return indent + "Read " + ".".join(node.named_table.names)
    children = (node.left, node.right) if op == "join" else (node.input,)
    return "\n".join(
        [indent + op.title(), *(describe(c, indent + "  ") for c in children)]
    )


@contextmanager
def local_plan(data):
    # Both the CLI and loom_plan expect a path. Never persist query literals
    # in a shared cache, and clean up after a rejected bind as well.
    with tempfile.TemporaryDirectory(prefix="loom-pandas-") as directory:
        path = Path(directory) / "query.substrait"
        path.write_bytes(data)
        yield path


def grants(tables):
    if isinstance(tables, str):
        raise TypeError("Pass table grants as a sequence of names")
    return [identifier(t) for t in tables]


def verify(data, cli, tables):
    with local_plan(data) as path:
        args = [cli, "verify-plan", path]
        for name in grants(tables):
            args.extend(["--table", name])
        result = subprocess.run(
            args, check=False, capture_output=True, text=True, timeout=30
        )
        if result.returncode:
            raise ValueError(result.stderr.strip() or "Loom verification failed")
        return result.stdout.strip()


def execute(data, connection, tables):
    # DuckDB verifies and authorizes these bytes again at bind time.
    with local_plan(data) as path:
        return connection.execute(
            "SELECT * FROM loom_plan(?, tables := ?)", [str(path), grants(tables)]
        ).df()
