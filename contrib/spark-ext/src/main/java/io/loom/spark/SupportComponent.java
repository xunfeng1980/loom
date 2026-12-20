package io.loom.spark;

/** The execution layer responsible for a structural support limitation. */
public enum SupportComponent {
    NONE(0, "none"),
    CORE(1, "core"),
    NORMALIZER(2, "normalizer"),
    PHYSICAL_INPUT(3, "physical_input"),
    OUTPUT(4, "output");

    private final int nativeCode;
    private final String wireName;

    SupportComponent(int nativeCode, String wireName) {
        this.nativeCode = nativeCode;
        this.wireName = wireName;
    }

    public String wireName() {
        return wireName;
    }

    static SupportComponent fromNativeCode(int nativeCode) {
        for (SupportComponent component : values()) {
            if (component.nativeCode == nativeCode) {
                return component;
            }
        }
        throw new LoomException("preflight", "support", "unknown support component " + nativeCode);
    }
}
