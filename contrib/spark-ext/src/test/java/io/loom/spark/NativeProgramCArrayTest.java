package io.loom.spark;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import java.nio.ByteBuffer;
import java.nio.ByteOrder;
import java.util.Base64;
import java.util.List;
import java.util.Optional;
import io.substrait.proto.ExecutionBehavior;
import io.substrait.proto.Expression;
import io.substrait.proto.NamedStruct;
import io.substrait.proto.Plan;
import io.substrait.proto.PlanRel;
import io.substrait.proto.ReadRel;
import io.substrait.proto.Rel;
import io.substrait.proto.RelRoot;
import io.substrait.proto.Type;
import io.substrait.proto.Version;
import org.apache.arrow.memory.RootAllocator;
import org.apache.arrow.vector.VectorSchemaRoot;
import org.junit.jupiter.api.Test;

class NativeProgramCArrayTest {
    private static final String TABLE = "numbers";
    private static final RunLimits LIMITS = RunLimits.DEFAULT;
    private static final List<String> COLUMNS = List.of("b", "i32", "i64", "f32", "f64", "s");

    @Test
    void virtualTableTypesExecuteThroughJitWithoutLeakingAllocation() throws Exception {
        try (RootAllocator allocator = new RootAllocator(Long.MAX_VALUE);
                NativeProgram program = NativeProgram.load(allTypesPlan())) {
            try (NativeArrowBatch batch =
                    program.runCArray(Optional.empty(), new byte[0], LIMITS, allocator)) {
                VectorSchemaRoot root = batch.root();
                assertEquals(2, root.getRowCount());
                assertEquals(COLUMNS, root.getSchema().getFields().stream()
                        .map(field -> field.getName())
                        .toList());
                assertEquals(true, root.getVector(0).getObject(0));
                assertEquals(-42, root.getVector(1).getObject(0));
                assertEquals(9_000_000_000L, root.getVector(2).getObject(0));
                assertEquals(0.25f, root.getVector(3).getObject(0));
                assertEquals(-8.5d, root.getVector(4).getObject(0));
                assertEquals("loom", root.getVector(5).getObject(0).toString());
                for (int column = 0; column < COLUMNS.size(); column++) {
                    assertNull(root.getVector(column).getObject(1));
                }
            }
            assertEquals(0, allocator.getAllocatedMemory());
        }
    }

    @Test
    void directBufferCArrayRunPreservesRowsAndBufferState() throws Exception {
        ByteBuffer input = ByteBuffer.allocateDirect(20).order(ByteOrder.LITTLE_ENDIAN);
        input.putInt(99).putInt(4).putInt(8).putInt(15).putInt(77).flip();
        input.position(4).limit(16);

        try (RootAllocator allocator = new RootAllocator(Long.MAX_VALUE);
                NativeProgram program = NativeProgram.load(namedRecordPlan());
                NativeArrowBatch batch =
                        program.runCArray(Optional.of(TABLE), input, LIMITS, allocator)) {
            VectorSchemaRoot root = batch.root();
            assertEquals(3, root.getRowCount());
            assertEquals(4, root.getVector(0).getObject(0));
            assertEquals(8, root.getVector(0).getObject(1));
            assertEquals(15, root.getVector(0).getObject(2));
            assertEquals(4, input.position());
            assertEquals(16, input.limit());
        }
    }

    @Test
    void autoRunsAndCArrayUsesExplicitJit() throws Exception {
        try (NativeProgram program = NativeProgram.load(namedRecordPlan());
                RootAllocator allocator = new RootAllocator(Long.MAX_VALUE)) {
            assertEquals(
                    NativeProgram.Backend.JIT,
                    program.preflight(Optional.of(TABLE), NativeProgram.Backend.AUTO));
            byte[] ipc = program.run(
                    Optional.of(TABLE), ints(3, 5), LIMITS, NativeProgram.Backend.AUTO);
            assertTrue(ipc.length > 0);
            try (NativeArrowBatch batch = program.runCArray(
                    Optional.of(TABLE),
                    ints(3, 5),
                    LIMITS,
                    allocator,
                    NativeProgram.Backend.JIT)) {
                assertEquals(2, batch.root().getRowCount());
                assertEquals(3, batch.root().getVector(0).getObject(0));
                assertEquals(5, batch.root().getVector(0).getObject(1));
            }
            assertEquals(0, allocator.getAllocatedMemory());
        }
    }

    @Test
    void closedProgramRejectsCArrayWithoutAllocatingRoots() throws Exception {
        NativeProgram program = NativeProgram.load(namedRecordPlan());
        program.close();
        try (RootAllocator allocator = new RootAllocator(Long.MAX_VALUE)) {
            LoomException closed = assertThrows(
                    LoomException.class,
                    () -> program.runCArray(
                            Optional.of(TABLE), ints(1), LIMITS, allocator));
            assertEquals("closed", closed.code());
            assertEquals(0, allocator.getAllocatedMemory());
        }
    }

    private static byte[] allTypesPlan() {
        List<Type> types = List.of(
                Type.newBuilder()
                        .setBool(Type.Boolean.newBuilder()
                                .setNullability(Type.Nullability.NULLABILITY_NULLABLE))
                        .build(),
                Type.newBuilder()
                        .setI32(Type.I32.newBuilder()
                                .setNullability(Type.Nullability.NULLABILITY_NULLABLE))
                        .build(),
                Type.newBuilder()
                        .setI64(Type.I64.newBuilder()
                                .setNullability(Type.Nullability.NULLABILITY_NULLABLE))
                        .build(),
                Type.newBuilder()
                        .setFp32(Type.FP32.newBuilder()
                                .setNullability(Type.Nullability.NULLABILITY_NULLABLE))
                        .build(),
                Type.newBuilder()
                        .setFp64(Type.FP64.newBuilder()
                                .setNullability(Type.Nullability.NULLABILITY_NULLABLE))
                        .build(),
                Type.newBuilder()
                        .setString(Type.String.newBuilder()
                                .setNullability(Type.Nullability.NULLABILITY_NULLABLE))
                        .build());
        NamedStruct schema = NamedStruct.newBuilder()
                .addAllNames(COLUMNS)
                .setStruct(Type.Struct.newBuilder()
                        .addAllTypes(types)
                        .setNullability(Type.Nullability.NULLABILITY_REQUIRED))
                .build();
        List<Expression> first = List.of(
                literal(Expression.Literal.newBuilder().setBoolean(true)),
                literal(Expression.Literal.newBuilder().setI32(-42)),
                literal(Expression.Literal.newBuilder().setI64(9_000_000_000L)),
                literal(Expression.Literal.newBuilder().setFp32(0.25f)),
                literal(Expression.Literal.newBuilder().setFp64(-8.5d)),
                literal(Expression.Literal.newBuilder().setString("loom")));
        List<Expression> second = types.stream()
                .map(type -> literal(Expression.Literal.newBuilder().setNull(type)))
                .toList();
        ReadRel read = ReadRel.newBuilder()
                .setBaseSchema(schema)
                .setVirtualTable(ReadRel.VirtualTable.newBuilder()
                        .addExpressions(Expression.Nested.Struct.newBuilder().addAllFields(first))
                        .addExpressions(Expression.Nested.Struct.newBuilder().addAllFields(second)))
                .build();
        RelRoot root = RelRoot.newBuilder()
                .setInput(Rel.newBuilder().setRead(read))
                .addAllNames(COLUMNS)
                .build();
        return Plan.newBuilder()
                .setVersion(Version.newBuilder()
                        .setMinorNumber(110)
                        .setProducer("substrait-l2core/1"))
                .setExecutionBehavior(ExecutionBehavior.newBuilder()
                        .setVariableEvalMode(
                                ExecutionBehavior.VariableEvaluationMode.VARIABLE_EVALUATION_MODE_PER_PLAN))
                .addRelations(PlanRel.newBuilder().setRoot(root))
                .build()
                .toByteArray();
    }

    private static Expression literal(Expression.Literal.Builder literal) {
        return Expression.newBuilder().setLiteral(literal).build();
    }

    private static byte[] namedRecordPlan() {
        return Base64.getDecoder().decode(
                "GiMSIQocChoSDQoBbhIICgQqAhACGAI6CQoHbnVtYmVycxIBbjIWEG4qEnN1YnN0cmFpdC1sMmNvcmUvMVICCAE=");
    }

    private static byte[] ints(int... values) {
        ByteBuffer input = ByteBuffer.allocate(values.length * Integer.BYTES)
                .order(ByteOrder.LITTLE_ENDIAN);
        for (int value : values) {
            input.putInt(value);
        }
        return input.array();
    }
}
