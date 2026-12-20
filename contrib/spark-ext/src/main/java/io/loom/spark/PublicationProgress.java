package io.loom.spark;

/** Published rows retained after a stream operation, with optional current-window counts. */
public record PublicationProgress(
        long publishedInputRows,
        long publishedOutputRows,
        Long currentWindowInputRows,
        Long currentWindowOutputRows) {
    static PublicationProgress fromNative(
            long publishedInputRows,
            long publishedOutputRows,
            long currentWindowInputRows,
            long currentWindowOutputRows,
            boolean currentWindowInputKnown,
            boolean currentWindowOutputKnown) {
        return new PublicationProgress(
                publishedInputRows,
                publishedOutputRows,
                currentWindowInputKnown ? currentWindowInputRows : null,
                currentWindowOutputKnown ? currentWindowOutputRows : null);
    }
}
