package io.loom.spark;

import java.nio.ByteBuffer;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.Objects;
import java.util.Optional;

/**
 * An independently owned native L2S1 program.
 *
 * <p>Each instance has its own handle; no handle is shared globally. Calls on one instance are
 * serialized, including {@link #close()}, so close waits for an active run and a closed instance
 * cannot be run again. Distinct instances may execute concurrently.
 */
public final class NativeProgram implements AutoCloseable {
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

    public synchronized byte[] run(Optional<String> table, byte[] input, RunLimits limits) {
        long currentHandle = openHandle();
        Objects.requireNonNull(table, "table");
        Objects.requireNonNull(input, "input");
        Objects.requireNonNull(limits, "limits");
        return requireResult(nativeRun(
                currentHandle,
                table.orElse(null),
                input,
                0,
                input.length,
                limits.maxSteps(),
                limits.maxInputBytes(),
                limits.maxOutputCells(),
                limits.maxOutputBytes(),
                limits.maxScratchBytes()));
    }

    /**
     * Runs with the remaining bytes of {@code input}, without changing its position or limit.
     * Direct buffers are passed to native code without a Java heap copy; other buffers are copied.
     */
    public synchronized byte[] run(Optional<String> table, ByteBuffer input, RunLimits limits) {
        long currentHandle = openHandle();
        Objects.requireNonNull(table, "table");
        Objects.requireNonNull(input, "input");
        Objects.requireNonNull(limits, "limits");

        if (input.isDirect()) {
            return requireResult(nativeRunDirect(
                    currentHandle,
                    table.orElse(null),
                    input,
                    input.position(),
                    input.remaining(),
                    limits.maxSteps(),
                    limits.maxInputBytes(),
                    limits.maxOutputCells(),
                    limits.maxOutputBytes(),
                    limits.maxScratchBytes()));
        }

        byte[] copy = new byte[input.remaining()];
        input.duplicate().get(copy);
        return requireResult(nativeRun(
                currentHandle,
                table.orElse(null),
                copy,
                0,
                copy.length,
                limits.maxSteps(),
                limits.maxInputBytes(),
                limits.maxOutputCells(),
                limits.maxOutputBytes(),
                limits.maxScratchBytes()));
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

    private static byte[] requireResult(byte[] result) {
        if (result == null) {
            throw new LoomException("execute", "missing_result", "native run returned no IPC bytes");
        }
        return result;
    }

    private static native int nativeAbiVersion();

    private static native long nativeLoad(byte[] plan) throws LoomException;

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

    private static native void nativeClose(long handle);
}
