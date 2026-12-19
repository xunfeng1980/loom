package io.loom.spark;

import java.util.Objects;

/** A failure reported by the Loom native boundary. */
public final class LoomException extends RuntimeException {
    private final String stage;
    private final String code;
    private final String detail;

    /** Called by JNI when the native bridge supplies a formatted diagnostic. */
    public LoomException(String message) {
        this("native", "error", Objects.requireNonNull(message, "message"), null, false);
    }

    public LoomException(String stage, String code, String detail) {
        this(stage, code, detail, null, true);
    }

    public LoomException(String stage, String code, String detail, Throwable cause) {
        this(stage, code, detail, cause, true);
    }

    private LoomException(
            String stage, String code, String detail, Throwable cause, boolean qualified) {
        super(qualified ? stage + "/" + code + ": " + detail : detail, cause);
        this.stage = Objects.requireNonNull(stage, "stage");
        this.code = Objects.requireNonNull(code, "code");
        this.detail = Objects.requireNonNull(detail, "detail");
    }

    public String stage() {
        return stage;
    }

    public String code() {
        return code;
    }

    public String detail() {
        return detail;
    }

    static LoomException closed() {
        return new LoomException("lifecycle", "closed", "program handle is closed");
    }
}
