use arrow_schema::DataType;
use loom_ffi::arrow_buffer_lowering::{
    lower_arrow_buffers_to_standard_mlir, plan_arrow_buffers_from_decode_dialect,
};
use loom_ffi::artifact_types::{
    ArtifactOutputSchemaFact, ArtifactVerificationFacts, ArtifactVerificationReport,
};
use loom_ffi::pipeline::{
    validate_production_standard_mlir, MlirValidationOptions, ProductionMlirArtifact,
};
use loom_ffi::production_native_lowering::check_production_lowering_support;
use loom_ffi::report::MeliorBackendDiagnosticCode;

fn output(builder_id: &str, data_type: DataType) -> ArtifactOutputSchemaFact {
    ArtifactOutputSchemaFact {
        builder_id: builder_id.to_string(),
        arrow_type: data_type,
        nullable: false,
    }
}

fn accepted_table() -> ArtifactVerificationReport {
    let mut facts = ArtifactVerificationFacts::new("LMC1");
    facts.payload_kind = Some("LMT1 table".to_string());
    facts.row_count_bound = Some(4);
    facts.constraints_discharged = false;
    facts.output_schema = vec![
        output("id", DataType::Int64),
        output("score", DataType::Float64),
    ];
    facts.constraint_ids = vec!["c0".to_string()];
    facts.proof_obligation_ids = vec!["p0".to_string()];
    ArtifactVerificationReport::accepted(facts)
}

fn production_artifact() -> ProductionMlirArtifact {
    let report = accepted_table();
    let support = check_production_lowering_support(&report);
    let buffers = plan_arrow_buffers_from_decode_dialect(support.facts().expect("facts"));
    let table = buffers.table().expect("table");
    let mlir_text = lower_arrow_buffers_to_standard_mlir(table).expect("standard MLIR should emit");
    ProductionMlirArtifact {
        entry_symbol: "loom_decode_build_buffers".to_string(),
        mlir_text,
        row_count: table.row_count,
        column_count: table.columns.len(),
        artifact_summary: "phase=20;backend=standard-mlir;columns=2".to_string(),
    }
}

#[test]
fn production_lowering_consumes_arrow_output_schema_facts() {
    let report = accepted_table();
    let support = check_production_lowering_support(&report);
    assert!(support.is_supported(), "{support:?}");
    let facts = support.facts().expect("production facts");
    assert_eq!(facts.shape.row_count(), 4);
    assert_eq!(facts.shape.columns()[0].arrow_type, DataType::Int64);
    assert_eq!(facts.shape.columns()[1].arrow_type, DataType::Float64);
}

#[test]
fn production_lowering_rejects_missing_arrow_output_schema() {
    let mut facts = ArtifactVerificationFacts::new("LMC1");
    facts.payload_kind = Some("LMT1 table".to_string());
    facts.row_count_bound = Some(4);
    let support = check_production_lowering_support(&ArtifactVerificationReport::accepted(facts));
    assert!(!support.is_supported());
    assert_eq!(
        support.first_error().expect("diagnostic").code,
        loom_ffi::production_native_lowering::ProductionLoweringDiagnosticCode::MissingOutputSchema
    );
}

#[test]
fn production_standard_mlir_validation_is_skip_aware() {
    let artifact = production_artifact();
    let report = validate_production_standard_mlir(
        &artifact,
        MlirValidationOptions {
            require_compatible_toolchain: false,
        },
    );

    assert!(
        report.is_ok(),
        "unexpected diagnostics: {:?}",
        report.diagnostics
    );
    if report
        .toolchain
        .as_ref()
        .map(|facts| facts.compatible)
        .unwrap_or(false)
    {
        assert!(report.supported);
    }
    assert_eq!(
        report.entry_symbol.as_deref(),
        Some("loom_decode_build_buffers")
    );
    assert_eq!(report.row_count, Some(4));
}

#[test]
fn production_standard_mlir_rejects_malformed_shape_before_toolchain() {
    let mut artifact = production_artifact();
    artifact.entry_symbol = "wrong_symbol".to_string();
    let report = validate_production_standard_mlir(
        &artifact,
        MlirValidationOptions {
            require_compatible_toolchain: false,
        },
    );

    assert!(!report.is_ok());
    assert_eq!(
        report.diagnostics[0].code,
        MeliorBackendDiagnosticCode::MlirVerificationFailed
    );
}
