# /// script
# requires-python = ">=3.10"
# dependencies = ["substrait-protobuf==0.110.0"]
# ///
"""Generate the DuckDB clip fixture with the upstream Python protobuf bindings."""

from pathlib import Path

from substrait.algebra_pb2 import Expression
from substrait.extended_expression_pb2 import ExtendedExpression
from substrait.type_pb2 import Type


def clip():
    program = ExtendedExpression()
    program.version.minor_number = 110
    program.version.producer = "loom-example"
    schema = program.base_schema
    schema.names.append("x")
    schema.struct.nullability = Type.NULLABILITY_REQUIRED
    schema.struct.types.add().i64.nullability = Type.NULLABILITY_NULLABLE
    for anchor, library in [(1, "functions_arithmetic"), (2, "functions_comparison")]:
        program.extension_urns.add(
            extension_urn_anchor=anchor, urn=f"extension:io.substrait:{library}"
        )

    # Extension and function anchors are local to this message.
    def binary(anchor, library, signature, value, constant):
        decl = program.extensions.add().extension_function
        decl.extension_urn_reference = library
        decl.function_anchor = anchor
        decl.name = signature
        result = Expression()
        call = result.scalar_function
        call.function_reference = anchor
        call.arguments.add().value.CopyFrom(value)
        call.arguments.add().value.literal.i64 = constant
        call.output_type.i64.nullability = Type.NULLABILITY_NULLABLE
        if library == 1:
            call.options.add(name="overflow", preference=["ERROR"])
        return result

    x = Expression()
    x.selection.root_reference.SetInParent()
    x.selection.direct_reference.struct_field.field = 0
    scaled = binary(11, 1, "multiply:i64_i64", x, 3)
    shifted = binary(12, 1, "add:i64_i64", scaled, 7)
    lower = binary(13, 2, "greatest:any", shifted, 0)
    result = binary(14, 2, "least:any", lower, 100)
    program.referred_expr.add(expression=result, output_names=["clip"])
    return program.SerializeToString(deterministic=True)


if __name__ == "__main__":
    path = Path(__file__).resolve().parents[1] / "assets/udf/clip.substrait"
    path.write_bytes(clip())
    print(path, path.stat().st_size, "bytes")
