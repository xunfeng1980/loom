package io.loom.spark;

import java.util.Objects;
import org.apache.arrow.c.ArrowArray;
import org.apache.arrow.c.ArrowSchema;
import org.apache.arrow.c.CDataDictionaryProvider;
import org.apache.arrow.c.Data;
import org.apache.arrow.memory.BufferAllocator;
import org.apache.arrow.vector.VectorSchemaRoot;
import org.apache.arrow.vector.types.pojo.Schema;

/** An Arrow C Data batch whose vectors and dictionaries have one Java owner. */
public final class NativeArrowBatch implements AutoCloseable {
    private VectorSchemaRoot root;
    private CDataDictionaryProvider dictionaries;

    private NativeArrowBatch(VectorSchemaRoot root, CDataDictionaryProvider dictionaries) {
        this.root = root;
        this.dictionaries = dictionaries;
    }

    /**
     * Imports a native struct array and its children. Array ownership moves to the returned batch;
     * the schema is released during this call. Both wrappers are closed exactly once here.
     */
    public static NativeArrowBatch importCData(
            BufferAllocator allocator, ArrowArray array, ArrowSchema schema) {
        Objects.requireNonNull(allocator, "allocator");
        Objects.requireNonNull(array, "array");
        Objects.requireNonNull(schema, "schema");

        CDataDictionaryProvider dictionaries = new CDataDictionaryProvider();
        VectorSchemaRoot root = null;
        Throwable failure = null;
        try {
            Schema importedSchema = Data.importSchema(allocator, schema, dictionaries);
            root = VectorSchemaRoot.create(importedSchema, allocator);
            Data.importIntoVectorSchemaRoot(allocator, array, root, dictionaries);
            NativeArrowBatch batch = new NativeArrowBatch(root, dictionaries);
            root = null;
            dictionaries = null;
            return batch;
        } catch (Throwable throwable) {
            failure = throwable;
            throw throwable;
        } finally {
            if (root != null) {
                failure = closeAfter(root, failure);
            }
            if (dictionaries != null) {
                failure = closeAfter(dictionaries, failure);
            }
            failure = releaseSchemaAfter(schema, failure);
            failure = releaseArrayAfter(array, failure);
            schema.close();
            array.close();
        }
    }

    /** Returns the live root. Imported child vectors remain owned by this batch. */
    public synchronized VectorSchemaRoot root() {
        if (root == null) {
            throw new LoomException("lifecycle", "closed", "Arrow batch is closed");
        }
        return root;
    }

    public synchronized boolean isClosed() {
        return root == null;
    }

    /** Releases vectors before dictionaries; either close operation runs at most once. */
    @Override
    public synchronized void close() {
        VectorSchemaRoot currentRoot = root;
        CDataDictionaryProvider currentDictionaries = dictionaries;
        root = null;
        dictionaries = null;
        if (currentRoot == null) {
            return;
        }

        Throwable failure = null;
        try {
            currentRoot.close();
        } catch (Throwable throwable) {
            failure = throwable;
        }
        if (currentDictionaries != null) {
            try {
                currentDictionaries.close();
            } catch (Throwable throwable) {
                if (failure == null) {
                    failure = throwable;
                } else {
                    failure.addSuppressed(throwable);
                }
            }
        }
        if (failure != null) {
            throw unchecked(failure);
        }
    }

    private static Throwable closeAfter(AutoCloseable resource, Throwable failure) {
        try {
            resource.close();
        } catch (Throwable throwable) {
            if (failure == null) {
                return throwable;
            }
            failure.addSuppressed(throwable);
        }
        return failure;
    }

    private static Throwable releaseSchemaAfter(ArrowSchema schema, Throwable failure) {
        try {
            if (schema.snapshot().release != 0) {
                schema.release();
            }
        } catch (Throwable throwable) {
            if (failure == null) {
                return throwable;
            }
            failure.addSuppressed(throwable);
        }
        return failure;
    }

    private static Throwable releaseArrayAfter(ArrowArray array, Throwable failure) {
        try {
            if (array.snapshot().release != 0) {
                array.release();
            }
        } catch (NullPointerException alreadyClosed) {
            return failure;
        } catch (Throwable throwable) {
            if (failure == null) {
                return throwable;
            }
            failure.addSuppressed(throwable);
        }
        return failure;
    }

    private static RuntimeException unchecked(Throwable failure) {
        if (failure instanceof RuntimeException runtimeException) {
            return runtimeException;
        }
        if (failure instanceof Error error) {
            throw error;
        }
        return new LoomException("arrow", "close_failed", failure.getMessage(), failure);
    }
}
