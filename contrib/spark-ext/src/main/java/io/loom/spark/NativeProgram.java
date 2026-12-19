package io.loom.spark;

import java.nio.ByteBuffer;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.Objects;
import java.util.Optional;
import org.apache.arrow.c.ArrowArray;
import org.apache.arrow.c.ArrowSchema;
import org.apache.arrow.memory.BufferAllocator;

/**
 * An independently owned native L2S1 program.
 *
 * <p>Each instance has its own handle; no handle is shared globally. Calls on one instance are
 * serialized, including {@link #close()}, so close waits for an active run and a closed instance
 * cannot be run again. Distinct instances may execute concurrently.
 */
public final class NativeProgram implements AutoCloseable {
    public enum Backend {
        INTERPRETER(0),
        JIT(1),
        AUTO(2);

        private final int nativeCode;

        Backend(int nativeCode) {
            this.nativeCode = nativeCode;
        }

        int nativeCode() {
            return nativeCode;
        }

        static Backend fromNativeCode(int nativeCode) {
            for (Backend backend : values()) {
                if (backend.nativeCode == nativeCode && backend != AUTO) {
                    return backend;
                }
            }
            throw new LoomException("native", "backend", "unknown backend code " + nativeCode);
        }
    }

    private static final String NATIVE_LIBRARY_PROPERTY = "loom.spark.nativeLibrary";

    static {
        String library = System.getProperty(NATIVE_LIBRARY_PROPERTY);
        if (library != null) {
            System.load(library);
        } else {
            loadLibrary();
        }
    }

    private static void loadLibrary() {
        String fileName = System.mapLibraryName("loom_spark_jni");
        String libraryPath = System.getProperty("java.library.path", "");
        for (String entry : libraryPath.split(java.io.File.pathSeparator)) {
            if (entry.isEmpty()) {
                continue;
            }
            Path candidate = Path.of(entry).resolve(fileName);
            if (Files.isRegularFile(candidate)) {
                System.load(candidate.toAbsolutePath().normalize().toString());
                return;
            }
        }
        System.loadLibrary("loom_spark_jni");
    }

    /** Zero is the closed state; all access is guarded by this instance's monitor. */
    private long handle;

    private NativeProgram(long handle) {
        if (handle == 0) {
            throw new LoomException("load", "invalid_handle", "native load returned a null handle");
        }
        this.handle = handle;
    }

    public static NativeProgram load(byte[] plan) {
        Objects.requireNonNull(plan, "plan");
        return new NativeProgram(nativeLoad(plan));
    }

    public static int abiVersion() {
        return nativeAbiVersion();
    }

    /** Resolves whole-plan backend support without executing or collecting input. */
    public synchronized Backend preflight(Optional<String> table, Backend backend) {
        long currentHandle = openHandle();
        Objects.requireNonNull(table, "table");
        requireExecutableBackend(backend);
        return Backend.fromNativeCode(nativePreflight(
                currentHandle, table.orElse(null), backend.nativeCode()));
    }

    public synchronized byte[] run(Optional<String> table, byte[] input, RunLimits limits) {
        return run(table, input, limits, Backend.AUTO);
    }

    /**
     * Runs with the remaining bytes of {@code input}, without changing its position or limit.
     * Direct buffers are passed to native code without a Java heap copy; other buffers are copied.
     */
    public synchronized byte[] run(Optional<String> table, ByteBuffer input, RunLimits limits) {
        return run(table, input, limits, Backend.AUTO);
    }

    public synchronized byte[] run(
            Optional<String> table, byte[] input, RunLimits limits, Backend backend) {
        long currentHandle = openHandle();
        Objects.requireNonNull(table, "table");
        Objects.requireNonNull(input, "input");
        Objects.requireNonNull(limits, "limits");
        requireExecutableBackend(backend);
        return requireResult(nativeRunBackend(
                currentHandle,
                table.orElse(null),
                input,
                0,
                input.length,
                backend.nativeCode(),
                limits.maxSteps(),
                limits.maxInputBytes(),
                limits.maxOutputCells(),
                limits.maxOutputBytes(),
                limits.maxScratchBytes()));
    }

    public synchronized byte[] run(
            Optional<String> table, ByteBuffer input, RunLimits limits, Backend backend) {
        long currentHandle = openHandle();
        Objects.requireNonNull(table, "table");
        Objects.requireNonNull(input, "input");
        Objects.requireNonNull(limits, "limits");
        requireExecutableBackend(backend);

        if (input.isDirect()) {
            return requireResult(nativeRunBackendDirect(
                    currentHandle,
                    table.orElse(null),
                    input,
                    input.position(),
                    input.remaining(),
                    backend.nativeCode(),
                    limits.maxSteps(),
                    limits.maxInputBytes(),
                    limits.maxOutputCells(),
                    limits.maxOutputBytes(),
                    limits.maxScratchBytes()));
        }

        byte[] copy = new byte[input.remaining()];
        input.duplicate().get(copy);
        return run(table, copy, limits, backend);
    }

    public synchronized NativeStream openStream(Optional<String> table, RunLimits limits) {
        return openStream(table, limits, NativeStream.Options.DEFAULT);
    }

    public synchronized NativeStream openStream(
            Optional<String> table, RunLimits limits, NativeStream.Options options) {
        return openStream(table, limits, options, Backend.AUTO);
    }

    public synchronized NativeStream openStream(
            Optional<String> table,
            RunLimits limits,
            NativeStream.Options options,
            Backend backend) {
        requireExecutableBackend(backend);
        return NativeStream.open(openHandle(), table, limits, options, backend);
    }

    public synchronized NativeArrowBatch runCArray(
            Optional<String> table, byte[] input, RunLimits limits, BufferAllocator allocator) {
        return runCArray(table, input, limits, allocator, Backend.AUTO);
    }

    public synchronized NativeArrowBatch runCArray(
            Optional<String> table,
            byte[] input,
            RunLimits limits,
            BufferAllocator allocator,
            Backend backend) {
        long currentHandle = openHandle();
        Objects.requireNonNull(table, "table");
        Objects.requireNonNull(input, "input");
        Objects.requireNonNull(limits, "limits");
        Objects.requireNonNull(allocator, "allocator");
        requireExecutableBackend(backend);

        ArrowArray array = ArrowArray.allocateNew(allocator);
        ArrowSchema schema = null;
        boolean importStarted = false;
        try {
            schema = ArrowSchema.allocateNew(allocator);
            nativeRunCArray(
                    currentHandle,
                    table.orElse(null),
                    input,
                    0,
                    input.length,
                    backend.nativeCode(),
                    limits.maxSteps(),
                    limits.maxInputBytes(),
                    limits.maxOutputCells(),
                    limits.maxOutputBytes(),
                    limits.maxScratchBytes(),
                    array.memoryAddress(),
                    schema.memoryAddress());
            importStarted = true;
            return NativeArrowBatch.importCData(allocator, array, schema);
        } finally {
            if (!importStarted) {
                if (schema != null) {
                    schema.close();
                }
                array.close();
            }
        }
    }

    public synchronized NativeArrowBatch runCArray(
            Optional<String> table, ByteBuffer input, RunLimits limits, BufferAllocator allocator) {
        return runCArray(table, input, limits, allocator, Backend.AUTO);
    }

    public synchronized NativeArrowBatch runCArray(
            Optional<String> table,
            ByteBuffer input,
            RunLimits limits,
            BufferAllocator allocator,
            Backend backend) {
        long currentHandle = openHandle();
        Objects.requireNonNull(table, "table");
        Objects.requireNonNull(input, "input");
        Objects.requireNonNull(limits, "limits");
        Objects.requireNonNull(allocator, "allocator");
        requireExecutableBackend(backend);

        if (!input.isDirect()) {
            byte[] copy = new byte[input.remaining()];
            input.duplicate().get(copy);
            return runCArray(table, copy, limits, allocator, backend);
        }

        ArrowArray array = ArrowArray.allocateNew(allocator);
        ArrowSchema schema = null;
        boolean importStarted = false;
        try {
            schema = ArrowSchema.allocateNew(allocator);
            nativeRunCArrayDirect(
                    currentHandle,
                    table.orElse(null),
                    input,
                    input.position(),
                    input.remaining(),
                    backend.nativeCode(),
                    limits.maxSteps(),
                    limits.maxInputBytes(),
                    limits.maxOutputCells(),
                    limits.maxOutputBytes(),
                    limits.maxScratchBytes(),
                    array.memoryAddress(),
                    schema.memoryAddress());
            importStarted = true;
            return NativeArrowBatch.importCData(allocator, array, schema);
        } finally {
            if (!importStarted) {
                if (schema != null) {
                    schema.close();
                }
                array.close();
            }
        }
    }

    @Override
    public synchronized void close() {
        long currentHandle = handle;
        if (currentHandle == 0) {
            return;
        }
        handle = 0;
        nativeClose(currentHandle);
    }

    private long openHandle() {
        if (handle == 0) {
            throw LoomException.closed();
        }
        return handle;
    }

    static void requireExecutableBackend(Backend backend) {
        Objects.requireNonNull(backend, "backend");
        if (backend == Backend.INTERPRETER) {
            throw new LoomException(
                    "execute", "backend_unavailable", "Loom Interpreter was removed; use JIT or AUTO");
        }
    }

    private static byte[] requireResult(byte[] result) {
        if (result == null) {
            throw new LoomException("execute", "missing_result", "native run returned no IPC bytes");
        }
        return result;
    }

    private static native int nativeAbiVersion();

    private static native long nativeLoad(byte[] plan) throws LoomException;

    private static native int nativePreflight(long handle, String table, int backend)
            throws LoomException;

    private static native byte[] nativeRun(
            long handle,
            String table,
            byte[] input,
            int offset,
            int length,
            long maxSteps,
            long maxInputBytes,
            long maxOutputCells,
            long maxOutputBytes,
            long maxScratchBytes)
            throws LoomException;

    private static native byte[] nativeRunDirect(
            long handle,
            String table,
            ByteBuffer input,
            int position,
            int length,
            long maxSteps,
            long maxInputBytes,
            long maxOutputCells,
            long maxOutputBytes,
            long maxScratchBytes)
            throws LoomException;

    private static native byte[] nativeRunBackend(
            long handle,
            String table,
            byte[] input,
            int offset,
            int length,
            int backend,
            long maxSteps,
            long maxInputBytes,
            long maxOutputCells,
            long maxOutputBytes,
            long maxScratchBytes)
            throws LoomException;

    private static native byte[] nativeRunBackendDirect(
            long handle,
            String table,
            ByteBuffer input,
            int position,
            int length,
            int backend,
            long maxSteps,
            long maxInputBytes,
            long maxOutputCells,
            long maxOutputBytes,
            long maxScratchBytes)
            throws LoomException;

    private static native void nativeRunCArray(
            long handle,
            String table,
            byte[] input,
            int offset,
            int length,
            int backend,
            long maxSteps,
            long maxInputBytes,
            long maxOutputCells,
            long maxOutputBytes,
            long maxScratchBytes,
            long arrayAddress,
            long schemaAddress)
            throws LoomException;

    private static native void nativeRunCArrayDirect(
            long handle,
            String table,
            ByteBuffer input,
            int position,
            int length,
            int backend,
            long maxSteps,
            long maxInputBytes,
            long maxOutputCells,
            long maxOutputBytes,
            long maxScratchBytes,
            long arrayAddress,
            long schemaAddress)
            throws LoomException;

    private static native void nativeClose(long handle);
}
