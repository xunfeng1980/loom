package io.loom.spark;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import java.nio.charset.StandardCharsets;
import java.util.List;
import org.apache.arrow.c.ArrowArray;
import org.apache.arrow.c.ArrowSchema;
import org.apache.arrow.c.Data;
import org.apache.arrow.memory.RootAllocator;
import org.apache.arrow.vector.BigIntVector;
import org.apache.arrow.vector.Float8Vector;
import org.apache.arrow.vector.IntVector;
import org.apache.arrow.vector.VarCharVector;
import org.apache.arrow.vector.VectorSchemaRoot;
import org.apache.arrow.vector.types.pojo.ArrowType;
import org.apache.arrow.vector.types.pojo.Field;
import org.apache.arrow.vector.types.pojo.Schema;
import org.junit.jupiter.api.Test;

class NativeArrowBatchTest {
    @Test
    void importsRootChildrenValuesSchemaAndNullsThenReleasesOnce() {
        try (RootAllocator allocator = new RootAllocator(Long.MAX_VALUE)) {
            Schema schema = new Schema(List.of(
                    Field.nullable("id", new ArrowType.Int(32, true)),
                    Field.nullable("count", new ArrowType.Int(64, true)),
                    Field.nullable("ratio", new ArrowType.FloatingPoint(
                            org.apache.arrow.vector.types.FloatingPointPrecision.DOUBLE)),
                    Field.nullable("name", new ArrowType.Utf8())));
            VectorSchemaRoot source = VectorSchemaRoot.create(schema, allocator);
            source.allocateNew();
            IntVector id = (IntVector) source.getVector("id");
            BigIntVector count = (BigIntVector) source.getVector("count");
            Float8Vector ratio = (Float8Vector) source.getVector("ratio");
            VarCharVector name = (VarCharVector) source.getVector("name");
            id.setSafe(0, 7);
            id.setNull(1);
            id.setSafe(2, 42);
            count.setSafe(0, 100L);
            count.setSafe(1, 200L);
            count.setNull(2);
            ratio.setSafe(0, 1.25d);
            ratio.setNull(1);
            ratio.setSafe(2, 9.5d);
            name.setSafe(0, "alpha".getBytes(StandardCharsets.UTF_8));
            name.setSafe(1, "β".getBytes(StandardCharsets.UTF_8));
            name.setNull(2);
            id.setValueCount(3);
            count.setValueCount(3);
            ratio.setValueCount(3);
            name.setValueCount(3);
            source.setRowCount(3);

            ArrowArray array = ArrowArray.allocateNew(allocator);
            ArrowSchema exportedSchema = ArrowSchema.allocateNew(allocator);
            long arrayAddress = array.memoryAddress();
            long schemaAddress = exportedSchema.memoryAddress();
            ArrowArray arrayObserver = ArrowArray.wrap(arrayAddress);
            ArrowSchema schemaObserver = ArrowSchema.wrap(schemaAddress);
            Data.exportVectorSchemaRoot(allocator, source, null, array, exportedSchema);
            source.close();

            NativeArrowBatch batch = NativeArrowBatch.importCData(
                    allocator, array, exportedSchema);
            assertEquals(0, arrayObserver.snapshot().release);
            assertEquals(0, schemaObserver.snapshot().release);

            VectorSchemaRoot imported = batch.root();
            assertEquals(schema, imported.getSchema());
            assertEquals(3, imported.getRowCount());
            assertEquals(7, imported.getVector("id").getObject(0));
            assertNull(imported.getVector("id").getObject(1));
            assertEquals(42, imported.getVector("id").getObject(2));
            assertEquals(100L, imported.getVector("count").getObject(0));
            assertEquals(200L, imported.getVector("count").getObject(1));
            assertNull(imported.getVector("count").getObject(2));
            assertEquals(1.25d, imported.getVector("ratio").getObject(0));
            assertNull(imported.getVector("ratio").getObject(1));
            assertEquals(9.5d, imported.getVector("ratio").getObject(2));
            assertEquals("alpha", imported.getVector("name").getObject(0).toString());
            assertEquals("β", imported.getVector("name").getObject(1).toString());
            assertNull(imported.getVector("name").getObject(2));

            batch.close();
            batch.close();
            assertTrue(batch.isClosed());
            LoomException closed = assertThrows(LoomException.class, batch::root);
            assertEquals("closed", closed.code());
            assertEquals(0, allocator.getAllocatedMemory());
            arrayObserver.close();
            schemaObserver.close();
        }
    }

    @Test
    void failedImportReleasesSchemaAndTemporaryRootWithoutDoubleFree() {
        try (RootAllocator allocator = new RootAllocator(Long.MAX_VALUE)) {
            Schema schema = new Schema(List.of(Field.nullable(
                    "id", new ArrowType.Int(32, true))));
            VectorSchemaRoot source = VectorSchemaRoot.create(schema, allocator);
            source.allocateNew();
            source.getVector(0).setValueCount(0);
            source.setRowCount(0);
            ArrowArray array = ArrowArray.allocateNew(allocator);
            ArrowSchema exportedSchema = ArrowSchema.allocateNew(allocator);
            Data.exportVectorSchemaRoot(allocator, source, null, array, exportedSchema);
            source.close();
            array.release();

            assertThrows(
                    IllegalStateException.class,
                    () -> NativeArrowBatch.importCData(allocator, array, exportedSchema));
            assertEquals(0, allocator.getAllocatedMemory());
        }
    }

    @Test
    void rejectsNullWrappers() {
        try (RootAllocator allocator = new RootAllocator(Long.MAX_VALUE);
                ArrowArray array = ArrowArray.allocateNew(allocator);
                ArrowSchema schema = ArrowSchema.allocateNew(allocator)) {
            assertThrows(
                    NullPointerException.class,
                    () -> NativeArrowBatch.importCData(allocator, null, schema));
            assertThrows(
                    NullPointerException.class,
                    () -> NativeArrowBatch.importCData(allocator, array, null));
        }
    }
}
