use std::sync::Arc;

use arrow_array::{ArrayRef, Float64Array, Int64Array, RecordBatch};
use arrow_schema::{DataType, Field, Schema};
use loom_ffi::arrow_buffer_lowering::{
    lower_arrow_buffers_to_standard_mlir, plan_arrow_buffers_from_decode_dialect,
    ArrowBufferLoweringDiagnosticCode,
};
use loom_ffi::artifact_types::{
    verify_record_batch, ArtifactOutputSchemaFact, ArtifactVerificationFacts,
    ArtifactVerificationReport,
};
use loom_ffi::pipeline::{
    validate_production_standard_mlir, MlirValidationOptions, ProductionMlirArtifact,
};
use loom_ffi::production_native_lowering::{
    check_production_lowering_support, ProductionColumnShape, ProductionLoweringBackend,
    ProductionLoweringFacts, ProductionLoweringShape,
};
use loom_ffi::report::MeliorBackendDiagnosticCode;

fn input_batch() -> RecordBatch {
    RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("score", DataType::Float64, false),
        ])),
        vec![
            Arc::new(Int64Array::from(vec![1, 2, 3, 4])) as ArrayRef,
            Arc::new(Float64Array::from(vec![0.5, 1.5, 2.5, 3.5])) as ArrayRef,
        ],
    )
    .expect("input batch")
}

fn lowering_facts(batch: &RecordBatch) -> ProductionLoweringFacts {
    ProductionLoweringFacts {
        backend: ProductionLoweringBackend::LoomDecodeDialect,
        artifact_kind: "RecordBatch".to_string(),
        payload_kind: "Arrow RecordBatch".to_string(),
        constraints_discharged: false,
        shape: ProductionLoweringShape::PrimitiveTable {
            row_count: batch.num_rows() as u64,
            columns: batch
                .schema()
                .fields()
                .iter()
                .map(|field| ProductionColumnShape {
                    builder_id: field.name().clone(),
                    arrow_type: field.data_type().clone(),
                    nullable: field.is_nullable(),
                })
                .collect(),
        },
    }
}

fn production_artifact() -> ProductionMlirArtifact {
    let facts = lowering_facts(&input_batch());
    let buffers = plan_arrow_buffers_from_decode_dialect(&facts);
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
fn production_lowering_consumes_record_batch_schema() {
    let batch = input_batch();
    let facts = lowering_facts(&batch);
    assert_eq!(facts.shape.row_count(), 4);
    assert_eq!(facts.shape.columns()[0].arrow_type, DataType::Int64);
    assert_eq!(facts.shape.columns()[1].arrow_type, DataType::Float64);

    let buffers = plan_arrow_buffers_from_decode_dialect(&facts);
    assert!(buffers.is_supported(), "{:?}", buffers.diagnostics());
    let table = buffers.table().expect("table");
    assert_eq!(table.row_count, batch.num_rows() as u64);
    assert_eq!(table.columns.len(), batch.num_columns());
}

#[test]
fn production_support_uses_typed_payloads_and_schema_driven_shapes() {
    for payload_kind in [
        "RecordInput",
        "FixedWidthScan",
        "Indexed",
        "Substrait",
        "Arrow RecordBatch",
    ] {
        let mut facts = ArtifactVerificationFacts::new("Substrait");
        facts.payload_kind = Some(payload_kind.to_string());
        facts.row_count_bound = Some(4);
        facts.output_schema = vec![
            ArtifactOutputSchemaFact {
                builder_id: "id".to_string(),
                arrow_type: DataType::Int64,
                nullable: false,
            },
            ArtifactOutputSchemaFact {
                builder_id: "score".to_string(),
                arrow_type: DataType::Float64,
                nullable: false,
            },
        ];
        let support =
            check_production_lowering_support(&ArtifactVerificationReport::accepted(facts));
        assert!(
            support.is_supported(),
            "{payload_kind}: {:?}",
            support.diagnostics()
        );
        assert_eq!(support.facts().expect("facts").payload_kind, payload_kind);
        assert!(matches!(
            support.facts().expect("facts").shape,
            ProductionLoweringShape::PrimitiveTable { .. }
        ));
    }

    let batch = input_batch().project(&[0]).expect("single-column batch");
    let support = check_production_lowering_support(&verify_record_batch(&batch));
    assert!(support.is_supported(), "{:?}", support.diagnostics());
    assert!(matches!(
        support.facts().expect("facts").shape,
        ProductionLoweringShape::SingleColumnPrimitive { .. }
    ));
}

#[test]
fn production_lowering_rejects_missing_arrow_output_schema() {
    let batch = RecordBatch::new_empty(Arc::new(Schema::empty()));
    let buffers = plan_arrow_buffers_from_decode_dialect(&lowering_facts(&batch));
    assert!(!buffers.is_supported());
    assert!(buffers.table().is_none());
    assert_eq!(
        buffers.first_error().expect("diagnostic").code,
        ArrowBufferLoweringDiagnosticCode::UnsupportedShape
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
