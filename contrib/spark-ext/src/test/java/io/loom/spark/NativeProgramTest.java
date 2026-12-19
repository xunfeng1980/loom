package io.loom.spark;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import java.io.ByteArrayInputStream;
import java.io.IOException;
import java.nio.ByteBuffer;
import java.nio.ByteOrder;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Base64;
import java.util.List;
import java.util.Optional;
import org.apache.arrow.memory.RootAllocator;
import org.apache.arrow.vector.VectorSchemaRoot;
import org.apache.arrow.vector.ipc.ArrowStreamReader;
import org.junit.jupiter.api.Test;

class NativeProgramTest {
    private static final String TABLE = "numbers";
    private static final RunLimits LIMITS = RunLimits.DEFAULT;

    @Test
    void reportsNativeAbiVersion() {
        assertTrue(NativeProgram.abiVersion() > 0);
    }

    @Test
    void executesQuickstartVirtualTableAndParsesArrowIpc() throws Exception {
        try (NativeProgram program = NativeProgram.load(quickstart())) {
            IpcResult result = readIpc(program.run(Optional.empty(), new byte[0], LIMITS));

            assertEquals(List.of("flag", "id", "count", "ratio", "score", "name"), result.columns());
            assertEquals(5, result.rows().size());
            for (List<Object> row : result.rows()) {
                assertEquals(true, row.get(0));
                assertEquals(42, ((Number) row.get(1)).intValue());
                assertEquals(9999, ((Number) row.get(2)).intValue());
                assertEquals(3.14f, ((Number) row.get(3)).floatValue());
                assertEquals(2.718d, ((Number) row.get(4)).doubleValue());
                assertEquals("hello", row.get(5).toString());
            }
        }
    }

    @Test
    void executesNamedRecordInputWithDirectBufferWithoutChangingPosition() throws Exception {
        ByteBuffer input = ByteBuffer.allocateDirect(20).order(ByteOrder.LITTLE_ENDIAN);
        input.putInt(99).putInt(4).putInt(8).putInt(15).putInt(77).flip();
        input.position(4).limit(16);
        int position = input.position();
        int limit = input.limit();

        try (NativeProgram program = NativeProgram.load(namedRecordPlan())) {
            IpcResult result = readIpc(program.run(Optional.of(TABLE), input, LIMITS));

            assertEquals(List.of("n"), result.columns());
            assertEquals(List.of(List.of(4), List.of(8), List.of(15)), result.rows());
            assertEquals(position, input.position());
            assertEquals(limit, input.limit());
        }
    }

    @Test
    void reusesOneProgramForIndependentRuns() throws Exception {
        try (NativeProgram program = NativeProgram.load(namedRecordPlan())) {
            IpcResult first = readIpc(program.run(Optional.of(TABLE), ints(1, 2), LIMITS));
            IpcResult second = readIpc(program.run(Optional.of(TABLE), ints(-7, 42), LIMITS));

            assertEquals(List.of(List.of(1), List.of(2)), first.rows());
            assertEquals(List.of(List.of(-7), List.of(42)), second.rows());
        }
    }

    @Test
    void mapsLoadBindingExecutionAndLimitFailures() throws Exception {
        LoomException load = assertThrows(LoomException.class, () -> NativeProgram.load(new byte[0]));
        assertFalse(load.getMessage().isBlank());

        try (NativeProgram named = NativeProgram.load(namedRecordPlan())) {
            assertThrows(
                    LoomException.class,
                    () -> named.run(Optional.empty(), ints(1), LIMITS));
            assertThrows(
                    LoomException.class,
                    () -> named.run(Optional.of(TABLE), new byte[] {1, 2, 3}, LIMITS));
        }

        RunLimits noCells = new RunLimits(
                LIMITS.maxSteps(),
                LIMITS.maxInputBytes(),
                0,
                LIMITS.maxOutputBytes(),
                LIMITS.maxScratchBytes());
        try (NativeProgram quickstart = NativeProgram.load(quickstart())) {
            assertThrows(
                    LoomException.class,
                    () -> quickstart.run(Optional.empty(), new byte[0], noCells));
        }
    }

    @Test
    void closeIsIdempotentAndPreventsEveryLaterRun() throws Exception {
        NativeProgram program = NativeProgram.load(quickstart());
        program.close();
        program.close();

        LoomException arrayRun = assertThrows(
                LoomException.class,
                () -> program.run(Optional.empty(), new byte[0], LIMITS));
        LoomException directRun = assertThrows(
                LoomException.class,
                () -> program.run(Optional.empty(), ByteBuffer.allocateDirect(0), LIMITS));
        assertEquals("closed", arrayRun.code());
        assertEquals("closed", directRun.code());
    }

    @Test
    void rejectsNegativeLimits() {
        assertThrows(
                IllegalArgumentException.class,
                () -> new RunLimits(-1, 1, 1, 1, 0));
    }

    private static byte[] quickstart() throws IOException {
        Path start = Path.of("").toAbsolutePath().normalize();
        for (Path directory = start; directory != null; directory = directory.getParent()) {
            Path candidate = directory.resolve("assets").resolve("quickstart.substrait");
            if (Files.isRegularFile(candidate)) {
                return Files.readAllBytes(candidate);
            }
        }
        throw new IOException("assets/quickstart.substrait was not found from " + start);
    }

    private static byte[] namedRecordPlan() {
        // NamedTable "numbers" with required i32 column "n", bound as RecordInput by native code.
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

    private static IpcResult readIpc(byte[] bytes) throws IOException {
        try (RootAllocator allocator = new RootAllocator(Long.MAX_VALUE);
                ArrowStreamReader reader =
                        new ArrowStreamReader(new ByteArrayInputStream(bytes), allocator)) {
            VectorSchemaRoot root = reader.getVectorSchemaRoot();
            List<String> columns = root.getFieldVectors().stream()
                    .map(vector -> vector.getField().getName())
                    .toList();
            List<List<Object>> rows = new ArrayList<>();
            while (reader.loadNextBatch()) {
                for (int rowIndex = 0; rowIndex < root.getRowCount(); rowIndex++) {
                    List<Object> row = new ArrayList<>(root.getFieldVectors().size());
                    for (var vector : root.getFieldVectors()) {
                        row.add(vector.getObject(rowIndex));
                    }
                    rows.add(List.copyOf(row));
                }
            }
            return new IpcResult(columns, rows);
        }
    }

    private record IpcResult(List<String> columns, List<List<Object>> rows) {}
}
