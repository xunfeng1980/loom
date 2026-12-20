package io.loom.spark;

/** Host-owned resource budgets supplied independently to every execution. */
public record RunLimits(
        long maxSteps,
        long maxInputBytes,
        long maxOutputCells,
        long maxOutputBytes,
        long maxScratchBytes) {
    public static final RunLimits DEFAULT =
            new RunLimits(8_388_608L, 64L << 20, 1L << 20, 128L << 20, 128L << 20);

    public RunLimits {
        requireNonNegative(maxSteps, "maxSteps");
        requireNonNegative(maxInputBytes, "maxInputBytes");
        requireNonNegative(maxOutputCells, "maxOutputCells");
        requireNonNegative(maxOutputBytes, "maxOutputBytes");
        requireNonNegative(maxScratchBytes, "maxScratchBytes");
    }

    public static RunLimits defaults() {
        return DEFAULT;
    }

    private static void requireNonNegative(long value, String name) {
        if (value < 0) {
            throw new IllegalArgumentException(name + " must be non-negative");
        }
    }
}
