package io.loom.spark;

import java.util.Objects;
import java.util.Optional;

/** A failure reported by the Loom native boundary. */
public final class LoomException extends RuntimeException {
    private final String stage;
    private final String code;
    private final String detail;
    private final SupportComponent supportComponent;
    private final PublicationProgress publicationProgress;

    /** Called by JNI when the native bridge supplies a formatted diagnostic. */
    public LoomException(String message) {
        this("native", "error", Objects.requireNonNull(message, "message"), null, false,
                SupportComponent.NONE, null);
    }

    public LoomException(String stage, String code, String detail) {
        this(stage, code, detail, null, true, SupportComponent.NONE, null);
    }

    public LoomException(String stage, String code, String detail, Throwable cause) {
        this(stage, code, detail, cause, true, SupportComponent.NONE, null);
    }

    public LoomException(
            String stage,
            String code,
            String detail,
            SupportComponent supportComponent,
            PublicationProgress publicationProgress) {
        this(stage, code, detail, null, true, supportComponent, publicationProgress);
    }

    private LoomException(
            String stage,
            String code,
            String detail,
            Throwable cause,
            boolean qualified,
            SupportComponent supportComponent,
            PublicationProgress publicationProgress) {
        super(qualified ? stage + "/" + code + ": " + detail : detail, cause);
        this.stage = Objects.requireNonNull(stage, "stage");
        this.code = Objects.requireNonNull(code, "code");
        this.detail = Objects.requireNonNull(detail, "detail");
        this.supportComponent = Objects.requireNonNull(supportComponent, "supportComponent");
        this.publicationProgress = publicationProgress;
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

    public SupportComponent supportComponent() {
        return supportComponent;
    }

    public Optional<PublicationProgress> publicationProgress() {
        return Optional.ofNullable(publicationProgress);
    }

    static LoomException nativeError(
            String operation,
            String diagnostic,
            int status,
            int component,
            boolean unsupported,
            boolean hasProgress,
            long publishedInputRows,
            long publishedOutputRows,
            long currentWindowInputRows,
            long currentWindowOutputRows,
            boolean currentWindowInputKnown,
            boolean currentWindowOutputKnown) {
        String detail = diagnostic == null || diagnostic.isBlank()
                ? operation + " failed with status " + status
                : operation + " failed: " + diagnostic;
        PublicationProgress progress = hasProgress
                ? PublicationProgress.fromNative(
                        publishedInputRows,
                        publishedOutputRows,
                        currentWindowInputRows,
                        currentWindowOutputRows,
                        currentWindowInputKnown,
                        currentWindowOutputKnown)
                : null;
        return new LoomException(
                hasProgress ? "stream" : "preflight",
                unsupported && !hasProgress ? "unsupported" : "error",
                detail,
                SupportComponent.fromNativeCode(component),
                progress);
    }

    static LoomException closed() {
        return new LoomException("lifecycle", "closed", "program handle is closed");
    }
}
