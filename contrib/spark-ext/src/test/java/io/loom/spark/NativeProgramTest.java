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
    void quickstartVirtualTableExecutesThroughJit() throws Exception {
        try (NativeProgram program = NativeProgram.load(quickstart())) {
            IpcResult result = readIpc(program.run(Optional.empty(), new byte[0], LIMITS));

            assertEquals(List.of("flag", "id", "count", "ratio", "score", "name"), result.columns());
            assertEquals(5, result.rows().size());
            List<Object> expected = List.of(true, 42, 9_999L, 3.140000104904175f, 2.718d, "hello");
            for (List<Object> row : result.rows()) {
                assertEquals(expected.subList(0, 5), row.subList(0, 5));
                assertEquals(expected.get(5), row.get(5).toString());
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
    void rejectsInterpreterForPreflightRunStreamAndCArray() {
        try (NativeProgram program = NativeProgram.load(namedRecordPlan());
                RootAllocator allocator = new RootAllocator(Long.MAX_VALUE)) {
            List<org.junit.jupiter.api.function.Executable> calls = List.of(
                    () -> program.preflight(Optional.of(TABLE), NativeProgram.Backend.INTERPRETER),
                    () -> program.run(
                            Optional.of(TABLE), ints(1), LIMITS, NativeProgram.Backend.INTERPRETER),
                    () -> program.run(
                            Optional.of(TABLE),
                            ByteBuffer.allocateDirect(0),
                            LIMITS,
                            NativeProgram.Backend.INTERPRETER),
                    () -> program.openStream(
                            Optional.of(TABLE),
                            LIMITS,
                            NativeStream.Options.DEFAULT,
                            NativeProgram.Backend.INTERPRETER),
                    () -> program.runCArray(
                            Optional.of(TABLE),
                            ints(1),
                            LIMITS,
                            allocator,
                            NativeProgram.Backend.INTERPRETER));
            for (var call : calls) {
                LoomException error = assertThrows(LoomException.class, call);
                assertEquals("backend_unavailable", error.code());
            }
            assertEquals(0, allocator.getAllocatedMemory());
        }
    }

    @Test
    void preflightSupportsVirtualTableAndMapsMissingPhysicalInput() throws Exception {
        try (NativeProgram quickstart = NativeProgram.load(quickstart())) {
            assertEquals(
                    NativeProgram.Backend.JIT,
                    quickstart.preflight(Optional.empty(), NativeProgram.Backend.AUTO));
        }
        try (NativeProgram named = NativeProgram.load(namedRecordPlan())) {
            LoomException error = assertThrows(
                    LoomException.class,
                    () -> named.preflight(Optional.empty(), NativeProgram.Backend.JIT));
            assertEquals(SupportComponent.PHYSICAL_INPUT, error.supportComponent());
            assertEquals(
                    NativeProgram.Backend.JIT,
                    named.preflight(Optional.of(TABLE), NativeProgram.Backend.JIT));
        }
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
