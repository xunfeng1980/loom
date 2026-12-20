package io.loom.spark;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import io.substrait.proto.AggregateFunction;
import io.substrait.proto.AggregateRel;
import io.substrait.proto.AggregationPhase;
import io.substrait.proto.Expression;
import io.substrait.proto.FunctionArgument;
import io.substrait.proto.Plan;
import io.substrait.proto.PlanRel;
import io.substrait.proto.ReadRel;
import io.substrait.proto.Rel;
import io.substrait.proto.RelCommon;
import io.substrait.proto.RelRoot;
import io.substrait.proto.SimpleExtensionDeclaration;
import io.substrait.proto.SimpleExtensionURN;
import io.substrait.proto.Type;
import java.io.ByteArrayInputStream;
import java.io.IOException;
import java.nio.ByteBuffer;
import java.nio.ByteOrder;
import java.util.ArrayList;
import java.util.Base64;
import java.util.List;
import java.util.Optional;
import org.apache.arrow.memory.RootAllocator;
import org.apache.arrow.vector.VectorSchemaRoot;
import org.apache.arrow.vector.ipc.ArrowStreamReader;
import org.junit.jupiter.api.Test;

class NativeStreamTest {
    private static final String TABLE = "numbers";
    private static final RunLimits LIMITS = RunLimits.DEFAULT;

    @Test
    void directBufferPushEmitsAggregateAtFinishThenEnd() throws Exception {
        ByteBuffer input = ByteBuffer.allocateDirect(16).order(ByteOrder.LITTLE_ENDIAN);
        input.putInt(1).putInt(2).putInt(3).putInt(4).flip();
        input.limit(5);
        List<NativeStream.Event> events = new ArrayList<>();

        try (NativeProgram program = NativeProgram.load(namedAggregatePlan());
                NativeStream stream = program.openStream(
                        Optional.of(TABLE), LIMITS, options(1024), NativeProgram.Backend.JIT)) {
            int firstPosition = input.position();
            int firstLimit = input.limit();
            assertTrue(stream.push(input).isEmpty());
            assertEquals(firstPosition, input.position());
            assertEquals(firstLimit, input.limit());

            input.position(5).limit(16);
            assertTrue(stream.push(input).isEmpty());
            assertEquals(5, input.position());
            assertEquals(16, input.limit());

            List<NativeStream.Event> finished = stream.finish();
            events.addAll(finished);
            assertEquals(2, finished.size());
            assertWindow(finished.get(0), 0, 0, 4, 10L);
            NativeStream.Event end = finished.get(1);
            assertEquals(NativeStream.EventKind.END, end.kind());
            assertEquals(NativeProgram.Backend.JIT, end.backend());
            assertNull(end.arrowIpc());
            assertEquals(1, end.windowCount());
            assertEquals(4, end.sourceRows());

            assertEquals("finished", assertThrows(LoomException.class, () -> stream.push(ints(5))).code());
            assertEquals("finished", assertThrows(LoomException.class, stream::finish).code());
            stream.close();
            stream.close();
            assertEquals("closed", assertThrows(LoomException.class, stream::finish).code());
        }

        assertEquals(2, events.size());
    }

    @Test
    void rowWindowsAreRejectedBeforeStreaming() throws Exception {
        try (NativeProgram program = NativeProgram.load(namedAggregatePlan())) {
            LoomException error = assertThrows(
                    LoomException.class,
                    () -> program.openStream(
                            Optional.of(TABLE),
                            LIMITS,
                            new NativeStream.Options(3, 1024, 1024, 2),
                            NativeProgram.Backend.JIT));
            assertTrue(error.getMessage().contains("without windows"));
        }
    }

    @Test
    void pushFailurePoisonsSessionAndCloseRemainsIdempotent() throws Exception {
        try (NativeProgram program = NativeProgram.load(namedAggregatePlan());
                NativeStream stream = program.openStream(
                        Optional.of(TABLE), LIMITS, options(6))) {
            assertTrue(stream.push(ints(1)).isEmpty());
            LoomException failure = assertThrows(LoomException.class, () -> stream.push(ints(2, 3)));
            PublicationProgress progress = failure.publicationProgress().orElseThrow();
            assertEquals(0, progress.publishedInputRows());
            assertEquals(0, progress.publishedOutputRows());
            assertNull(progress.currentWindowInputRows());
            assertNull(progress.currentWindowOutputRows());
            assertEquals(SupportComponent.NONE, failure.supportComponent());
            assertTrue(stream.isPoisoned());
            assertEquals("poisoned", assertThrows(LoomException.class, () -> stream.push(ints(4))).code());
            assertEquals("poisoned", assertThrows(LoomException.class, stream::finish).code());

            stream.close();
            stream.close();
            assertTrue(stream.isClosed());
            assertEquals("closed", assertThrows(LoomException.class, () -> stream.push(ints(4))).code());
        }
    }

    @Test
    void incompleteFinishIsTerminalAndCannotDoubleRelease() throws Exception {
        NativeProgram program = NativeProgram.load(namedAggregatePlan());
        NativeStream stream = program.openStream(Optional.of(TABLE), LIMITS, options(1024));
        stream.push(new byte[] {1, 0});
        LoomException failure = assertThrows(LoomException.class, stream::finish);
        PublicationProgress progress = failure.publicationProgress().orElseThrow();
        assertEquals(0, progress.publishedInputRows());
        assertEquals(0, progress.publishedOutputRows());
        assertTrue(stream.isPoisoned());
        assertEquals("poisoned", assertThrows(LoomException.class, () -> stream.push(ints(1))).code());

        stream.close();
        stream.close();
        program.close();
    }

    @Test
    void structuredNativeErrorRetainsPublishedAndCurrentCounts() {
        LoomException failure = LoomException.nativeError(
                "loom_l2s1_stream_finish", "consumer failed", 3, 0, false, true, 4, 1, 2, 0, true, false);

        PublicationProgress progress = failure.publicationProgress().orElseThrow();
        assertEquals(4, progress.publishedInputRows());
        assertEquals(1, progress.publishedOutputRows());
        assertEquals(2, progress.currentWindowInputRows());
        assertNull(progress.currentWindowOutputRows());
    }

    @Test
    void closeWithoutFinishPreventsEveryLaterOperation() throws Exception {
        try (NativeProgram program = NativeProgram.load(namedAggregatePlan())) {
            NativeStream stream = program.openStream(Optional.of(TABLE), LIMITS, options(1024));
            stream.close();
            stream.close();
            assertEquals("closed", assertThrows(LoomException.class, () -> stream.push(ints(1))).code());
            assertEquals("closed", assertThrows(LoomException.class, stream::finish).code());
        }
    }

    private static void assertWindow(
            NativeStream.Event event, long windowId, long first, long last, long total)
            throws IOException {
        assertEquals(NativeStream.EventKind.WINDOW, event.kind());
        assertEquals(NativeProgram.Backend.JIT, event.backend());
        assertEquals(windowId, event.windowId());
        assertEquals(first, event.first());
        assertEquals(last, event.last());
        assertEquals(total, readTotal(event.arrowIpc()));
    }

    private static NativeStream.Options options(long maxInputBytes) {
        return new NativeStream.Options(3, 1024, maxInputBytes, 0);
    }

    private static long readTotal(byte[] bytes) throws IOException {
        try (RootAllocator allocator = new RootAllocator(Long.MAX_VALUE);
                ArrowStreamReader reader =
                        new ArrowStreamReader(new ByteArrayInputStream(bytes), allocator)) {
            VectorSchemaRoot root = reader.getVectorSchemaRoot();
            assertTrue(reader.loadNextBatch());
            assertEquals(1, root.getRowCount());
            return ((Number) root.getVector(0).getObject(0)).longValue();
        }
    }

    private static byte[] namedAggregatePlan() throws IOException {
        Plan source = Plan.parseFrom(Base64.getDecoder().decode(
                "GiMSIQocChoSDQoBbhIICgQqAhACGAI6CQoHbnVtYmVycxIBbjIWEG4qEnN1YnN0cmFpdC1sMmNvcmUvMVICCAE="));
        Rel input = source.getRelations(0).getRoot().getInput();
        Expression field = Expression.newBuilder()
                .setSelection(Expression.FieldReference.newBuilder()
                        .setDirectReference(Expression.ReferenceSegment.newBuilder()
                                .setStructField(Expression.ReferenceSegment.StructField.newBuilder().setField(0)))
                        .setRootReference(Expression.FieldReference.RootReference.getDefaultInstance()))
                .build();
        AggregateFunction sum = AggregateFunction.newBuilder()
                .setFunctionReference(0)
                .addArguments(FunctionArgument.newBuilder().setValue(field))
                .setPhase(AggregationPhase.AGGREGATION_PHASE_INITIAL_TO_RESULT)
                .setOutputType(Type.newBuilder()
                        .setI64(Type.I64.newBuilder()
                                .setNullability(Type.Nullability.NULLABILITY_NULLABLE)))
                .build();
        AggregateRel aggregate = AggregateRel.newBuilder()
                .setInput(input)
                .addMeasures(AggregateRel.Measure.newBuilder().setMeasure(sum))
                .setCommon(RelCommon.newBuilder()
                        .setEmit(RelCommon.Emit.newBuilder().addOutputMapping(0)))
                .build();
        RelRoot root = source.getRelations(0).getRoot().toBuilder()
                .setInput(Rel.newBuilder().setAggregate(aggregate))
                .clearNames()
                .addNames("total")
                .build();
        return source.toBuilder()
                .addExtensionUrns(SimpleExtensionURN.newBuilder()
                        .setExtensionUrnAnchor(0)
                        .setUrn("extension:io.substrait:functions_arithmetic"))
                .addExtensions(SimpleExtensionDeclaration.newBuilder()
                        .setExtensionFunction(SimpleExtensionDeclaration.ExtensionFunction.newBuilder()
                                .setExtensionUrnReference(0)
                                .setFunctionAnchor(0)
                                .setName("sum:i32")))
                .setRelations(0, PlanRel.newBuilder().setRoot(root))
                .build()
                .toByteArray();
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
