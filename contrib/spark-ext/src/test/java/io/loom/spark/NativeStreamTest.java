package io.loom.spark;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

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
    void directBufferPushEmitsWindowsAndFinishEmitsEnd() throws Exception {
        ByteBuffer input = ByteBuffer.allocateDirect(16).order(ByteOrder.LITTLE_ENDIAN);
        input.putInt(1).putInt(2).putInt(3).putInt(4).flip();
        input.limit(5);
        List<NativeStream.Event> events = new ArrayList<>();

        try (NativeProgram program = NativeProgram.load(namedRecordPlan());
                NativeStream stream = program.openStream(
                        Optional.of(TABLE), LIMITS, options(1024, 2), NativeProgram.Backend.INTERPRETER)) {
            int firstPosition = input.position();
            int firstLimit = input.limit();
            assertTrue(stream.push(input).isEmpty());
            assertEquals(firstPosition, input.position());
            assertEquals(firstLimit, input.limit());

            input.position(5).limit(16);
            List<NativeStream.Event> pushed = stream.push(input);
            events.addAll(pushed);
            assertEquals(5, input.position());
            assertEquals(16, input.limit());
            assertEquals(2, pushed.size());
            assertWindow(pushed.get(0), 0, 0, 2, List.of(1, 2));
            assertWindow(pushed.get(1), 1, 2, 4, List.of(3, 4));

            List<NativeStream.Event> finished = stream.finish();
            events.addAll(finished);
            assertEquals(1, finished.size());
            NativeStream.Event end = finished.get(0);
            assertEquals(NativeStream.EventKind.END, end.kind());
            assertEquals(NativeProgram.Backend.INTERPRETER, end.backend());
            assertNull(end.arrowIpc());
            assertEquals(2, end.windowCount());
            assertEquals(4, end.sourceRows());

            assertEquals("finished", assertThrows(LoomException.class, () -> stream.push(ints(5))).code());
            assertEquals("finished", assertThrows(LoomException.class, stream::finish).code());
            stream.close();
            stream.close();
            assertEquals("closed", assertThrows(LoomException.class, stream::finish).code());
        }

        assertEquals(3, events.size());
    }

    @Test
    void pushFailurePoisonsSessionAndCloseRemainsIdempotent() {
        try (NativeProgram program = NativeProgram.load(namedRecordPlan());
                NativeStream stream = program.openStream(
                        Optional.of(TABLE), LIMITS, options(6, 2))) {
            assertTrue(stream.push(ints(1)).isEmpty());
            assertThrows(LoomException.class, () -> stream.push(ints(2, 3)));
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
        NativeProgram program = NativeProgram.load(namedRecordPlan());
        NativeStream stream = program.openStream(Optional.of(TABLE), LIMITS, options(1024, 2));
        stream.push(new byte[] {1, 0});
        assertThrows(LoomException.class, stream::finish);
        assertTrue(stream.isPoisoned());
        assertEquals("poisoned", assertThrows(LoomException.class, () -> stream.push(ints(1))).code());

        stream.close();
        stream.close();
        program.close();
    }

    @Test
    void closeWithoutFinishPreventsEveryLaterOperation() throws Exception {
        try (NativeProgram program = NativeProgram.load(namedRecordPlan())) {
            NativeStream stream = program.openStream(Optional.of(TABLE), LIMITS, options(1024, 2));
            stream.close();
            stream.close();
            assertEquals("closed", assertThrows(LoomException.class, () -> stream.push(ints(1))).code());
            assertEquals("closed", assertThrows(LoomException.class, stream::finish).code());
        }
    }

    private static void assertWindow(
            NativeStream.Event event,
            long windowId,
            long first,
            long last,
            List<Integer> values)
            throws IOException {
        assertEquals(NativeStream.EventKind.WINDOW, event.kind());
        assertEquals(NativeProgram.Backend.INTERPRETER, event.backend());
        assertEquals(windowId, event.windowId());
        assertEquals(first, event.first());
        assertEquals(last, event.last());
        assertEquals(values, readValues(event.arrowIpc()));
    }

    private static NativeStream.Options options(long maxInputBytes, long windowRows) {
        return new NativeStream.Options(3, 1024, maxInputBytes, windowRows);
    }

    private static List<Integer> readValues(byte[] bytes) throws IOException {
        try (RootAllocator allocator = new RootAllocator(Long.MAX_VALUE);
                ArrowStreamReader reader =
                        new ArrowStreamReader(new ByteArrayInputStream(bytes), allocator)) {
            VectorSchemaRoot root = reader.getVectorSchemaRoot();
            List<Integer> values = new ArrayList<>();
            while (reader.loadNextBatch()) {
                for (int row = 0; row < root.getRowCount(); row++) {
                    values.add(((Number) root.getVector(0).getObject(row)).intValue());
                }
            }
            return values;
        }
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
