//! SDK imports are checked centrally with Cargo metadata in check-architecture.py.
#[test]
fn generic_source_ingress_contract_has_no_source_sdk_vocabulary() {
    for source in [
        include_str!("../Cargo.toml"),
        include_str!("../src/lib.rs"),
        include_str!("source_ingress_contract.rs"),
    ] {
        let normalized = source.to_ascii_lowercase();
        for sdk in ["lance", "parquet"] {
            assert!(!normalized.contains(sdk), "source contract mentions {sdk}");
        }
    }
}
