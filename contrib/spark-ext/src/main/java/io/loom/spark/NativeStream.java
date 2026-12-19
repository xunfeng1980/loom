package io.loom.spark;

import java.nio.ByteBuffer;
import java.util.List;
import java.util.Objects;
import java.util.Optional;

/** A serialized, bounded native input stream. Calls on one session are synchronized. */
public final class NativeStream implements AutoCloseable {
    public enum EventKind {
        WINDOW,
        END
    }

    public record Event(
            EventKind kind,
            NativeProgram.Backend backend,
            byte[] arrowIpc,
            long windowId,
            long first,
            long last,
            long windowCount,
            long sourceRows) {
        public Event {
            Objects.requireNonNull(kind, "kind");
            Objects.requireNonNull(backend, "backend");
        }
    }

    public record Options(
            long chunkBytes, long maxRecordBytes, long maxInputBytes, long windowRows) {
        public static final Options DEFAULT = new Options(64L << 10, 1L << 20, 64L << 20, 0);

        public Options {
            requirePositive(chunkBytes, "chunkBytes");
            requirePositive(maxRecordBytes, "maxRecordBytes");
            requirePositive(maxInputBytes, "maxInputBytes");
            if (windowRows < 0) {
                throw new IllegalArgumentException("windowRows must be non-negative");
            }
        }

        public static Options defaults() {
            return DEFAULT;
        }

        private static void requirePositive(long value, String name) {
            if (value <= 0) {
                throw new IllegalArgumentException(name + " must be positive");
            }
        }
    }

    private enum State {
        OPEN,
        FINISHED,
        POISONED,
        CLOSED
    }

    private long handle;
    private State state = State.OPEN;

    private NativeStream(long handle) {
        if (handle == 0) {
            throw new LoomException("stream", "open", "native open returned a null stream handle");
        }
        this.handle = handle;
    }

    public static NativeStream open(
            NativeProgram program, Optional<String> table, RunLimits limits, Options options) {
        return open(program, table, limits, options, NativeProgram.Backend.INTERPRETER);
    }

    public static NativeStream open(
            NativeProgram program,
            Optional<String> table,
            RunLimits limits,
            Options options,
            NativeProgram.Backend backend) {
        Objects.requireNonNull(program, "program");
        return program.openStream(table, limits, options, backend);
    }

    static NativeStream open(
            long programHandle,
            Optional<String> table,
            RunLimits limits,
            Options options,
            NativeProgram.Backend backend) {
        Objects.requireNonNull(table, "table");
        Objects.requireNonNull(limits, "limits");
        Objects.requireNonNull(options, "options");
        Objects.requireNonNull(backend, "backend");
        return new NativeStream(nativeStreamOpen(
                programHandle,
                table.orElse(null),
                limits.maxSteps(),
                limits.maxInputBytes(),
                limits.maxOutputCells(),
                limits.maxOutputBytes(),
                limits.maxScratchBytes(),
                options.chunkBytes(),
                options.maxRecordBytes(),
                options.maxInputBytes(),
                options.windowRows(),
                backend.nativeCode()));
    }

    public synchronized List<Event> push(byte[] input) {
        Objects.requireNonNull(input, "input");
        long currentHandle = pushHandle();
        try {
            return events(nativeStreamPush(currentHandle, input, 0, input.length));
        } catch (RuntimeException | Error failure) {
            state = State.POISONED;
            throw failure;
        }
    }

    /** Pushes the remaining bytes without changing the buffer's position or limit. */
    public synchronized List<Event> push(ByteBuffer input) {
        Objects.requireNonNull(input, "input");
        long currentHandle = pushHandle();
        if (!input.isDirect()) {
            byte[] copy = new byte[input.remaining()];
            input.duplicate().get(copy);
            return push(copy);
        }
        try {
            return events(nativeStreamPushDirect(
                    currentHandle, input, input.position(), input.remaining()));
        } catch (RuntimeException | Error failure) {
            state = State.POISONED;
            throw failure;
        }
    }

    /** Emits any final partial window followed by one END event and consumes the native session. */
    public synchronized List<Event> finish() {
        long currentHandle = finishHandle();
        handle = 0;
        try {
            List<Event> result = events(nativeStreamFinish(currentHandle));
            state = State.FINISHED;
            return result;
        } catch (RuntimeException | Error failure) {
            state = State.POISONED;
            throw failure;
        }
    }

    public synchronized boolean isClosed() {
        return state == State.CLOSED;
    }

    public synchronized boolean isPoisoned() {
        return state == State.POISONED;
    }

    @Override
    public synchronized void close() {
        long currentHandle = handle;
        handle = 0;
        state = State.CLOSED;
        if (currentHandle != 0) {
            nativeStreamClose(currentHandle);
        }
    }

    private long pushHandle() {
        if (state == State.CLOSED) {
            throw closed();
        }
        if (state == State.POISONED) {
            throw poisoned();
        }
        if (state == State.FINISHED) {
            throw new LoomException("lifecycle", "finished", "stream has already finished");
        }
        return handle;
    }

    private long finishHandle() {
        return pushHandle();
    }

    private static LoomException closed() {
        return new LoomException("lifecycle", "closed", "stream handle is closed");
    }

    private static LoomException poisoned() {
        return new LoomException(
                "lifecycle", "poisoned", "stream failed and cannot accept more input");
    }

    private static List<Event> events(List<Event> events) {
        if (events == null) {
            throw new LoomException("stream", "missing_result", "native stream returned no events");
        }
        return List.copyOf(events);
    }

    private static Event createEvent(
            int kind,
            int backend,
            byte[] arrowIpc,
            long windowId,
            long first,
            long last,
            long windowCount,
            long sourceRows) {
        EventKind eventKind = switch (kind) {
            case 0 -> EventKind.WINDOW;
            case 1 -> EventKind.END;
            default -> throw new LoomException(
                    "stream", "event", "unknown stream event kind " + kind);
        };
        if (eventKind == EventKind.WINDOW && arrowIpc == null) {
            throw new LoomException("stream", "event", "window event has no Arrow IPC bytes");
        }
        if (eventKind == EventKind.END && arrowIpc != null) {
            throw new LoomException("stream", "event", "end event unexpectedly has Arrow IPC bytes");
        }
        return new Event(
                eventKind,
                NativeProgram.Backend.fromNativeCode(backend),
                arrowIpc,
                windowId,
                first,
                last,
                windowCount,
                sourceRows);
    }

    private static native long nativeStreamOpen(
            long programHandle,
            String table,
            long maxSteps,
            long maxInputBytes,
            long maxOutputCells,
            long maxOutputBytes,
            long maxScratchBytes,
            long chunkBytes,
            long maxRecordBytes,
            long streamMaxInputBytes,
            long windowRows,
            int backend)
            throws LoomException;

    private static native List<Event> nativeStreamPush(
            long handle, byte[] input, int offset, int length) throws LoomException;

    private static native List<Event> nativeStreamPushDirect(
            long handle, ByteBuffer input, int position, int length) throws LoomException;

    private static native List<Event> nativeStreamFinish(long handle) throws LoomException;

    private static native void nativeStreamClose(long handle);
}
