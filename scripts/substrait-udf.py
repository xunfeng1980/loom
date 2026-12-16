# /// script
# requires-python = ">=3.10"
# dependencies = ["substrait-protobuf==0.110.0"]
# ///
"""Generate DuckDB scalar UDFs using the upstream Substrait protobuf bindings."""

import argparse
from pathlib import Path

from substrait.algebra_pb2 import Expression
from substrait.extended_expression_pb2 import ExtendedExpression
from substrait.type_pb2 import Type

ASSETS = Path(__file__).resolve().parents[1] / "assets/udf"


def build(name, expression):
    program = ExtendedExpression()
    program.version.minor_number = 110
    program.version.producer = "loom-example"
    schema = program.base_schema
    schema.names.append("x")
    schema.struct.nullability = Type.NULLABILITY_REQUIRED
    schema.struct.types.add().i64.nullability = Type.NULLABILITY_NULLABLE
    libraries = {}
    functions = {}

    def binary(function, left, right):
        arithmetic = function in ("multiply", "add", "subtract")
        library = "functions_arithmetic" if arithmetic else "functions_comparison"
        if library not in libraries:
            libraries[library] = len(libraries) + 1
            program.extension_urns.add(
                extension_urn_anchor=libraries[library],
                urn=f"extension:io.substrait:{library}",
            )
        if function not in functions:
            functions[function] = len(functions) + 11
            decl = program.extensions.add().extension_function
            decl.extension_urn_reference = libraries[library]
            decl.function_anchor = functions[function]
            decl.name = function + (":i64_i64" if arithmetic else ":any")

        result = Expression()
        call = result.scalar_function
        call.function_reference = functions[function]
        for arg in (left, right):
            value = call.arguments.add().value
            if isinstance(arg, int):
                value.literal.i64 = arg
            else:
                value.CopyFrom(arg)
        call.output_type.i64.nullability = Type.NULLABILITY_NULLABLE
        if arithmetic:
            call.options.add(name="overflow", preference=["ERROR"])
        return result

    x = Expression()
    x.selection.root_reference.SetInParent()
    x.selection.direct_reference.struct_field.field = 0
    program.referred_expr.add(expression=expression(binary, x), output_names=[name])
    return program.SerializeToString(deterministic=True)


def clip(call, x):
    scaled = call("multiply", x, 3)
    shifted = call("add", scaled, 7)
    return call("least", call("greatest", shifted, 0), 100)


def double(call, x):
    return call("multiply", x, 2)


def test_cases(directory):
    def write(name, expression):
        (directory / f"{name}.substrait").write_bytes(build(name, expression))

    write("identity", lambda f, x: x)
    write(
        "branch", lambda f, x: f("subtract", f("multiply", x, x), f("subtract", 20, x))
    )
    write("plus", lambda f, x: f("least", f("add", x, 1), 0))
    write("negate", lambda f, x: f("subtract", 0, x))
    for k in range(32):
        write(f"add{k}", lambda f, x, n=k: f("add", x, n))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--test-dir",
        type=Path,
        help="check committed fixtures and create test inputs here",
    )
    args = parser.parse_args()
    for function in (double, clip):
        path = ASSETS / f"{function.__name__}.substrait"
        data = build(function.__name__, function)
        if args.test_dir:
            if path.read_bytes() != data:
                raise SystemExit(f"Stale fixture: {path}")
        else:
            path.write_bytes(data)
            print(path, len(data), "bytes")
    if args.test_dir:
        test_cases(args.test_dir)
