use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use arrow_array::{Int32Array, Int64Array, RecordBatch, RecordBatchIterator};
use arrow_schema::{DataType, Field, Schema};
use lance::Dataset;
use loom_lance_ingress::{extract_sidecar_bytes_from_lance_path, lance_source_facts_from_path};
use loom_source_ingress::{
    SourceArtifactVerificationSummary, SourceDiagnosticCode, SourceEmissionDisposition,
    SourceEmissionKind, SourceIngressStatus, SourceLoweringDisposition,
};
use tempfile::TempDir;

async fn write_lance_dataset(path: &Path, batch: &RecordBatch) {
    let reader = RecordBatchIterator::new(vec![Ok(batch.clone())], batch.schema());
    Dataset::write(reader, path.to_str().expect("UTF-8 temp path"), None)
        .await
        .expect("write Lance dataset");
}

async fn supported_int32_dataset(temp: &TempDir) -> std::path::PathBuf {
    let path = temp.path().join("supported-int32.lance");
    let batch = RecordBatch::try_new(
        Arc::new(Schema::new(vec![Field::new("id", DataType::Int32, false)])),
        vec![Arc::new(Int32Array::from(vec![7, -1, 42]))],
    )
    .expect("record batch");
    write_lance_dataset(&path, &batch).await;
    path
}

#[tokio::test(flavor = "current_thread")]
async fn only_valid_local_datasets_report_no_embedded_plan() {
    let temp = TempDir::new().unwrap();
    let path = supported_int32_dataset(&temp).await;
    assert_eq!(
        extract_sidecar_bytes_from_lance_path(&path).await.unwrap(),
        None
    );
    for invalid in [
        temp.path().join("missing.lance"),
        "s3://bucket/remote.lance".into(),
    ] {
        let report = extract_sidecar_bytes_from_lance_path(&invalid)
            .await
            .unwrap_err();
        assert_eq!(report.diagnostics[0].code, SourceDiagnosticCode::OpenFailed);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn lance_facts_include_schema_version_and_fragment_metadata() {
    let temp = TempDir::new().expect("tempdir");
    let path = supported_int32_dataset(&temp).await;

    let facts = lance_source_facts_from_path(&path)
        .await
        .expect("Lance source facts");
    let root = facts.root_schema.as_ref().expect("root schema fact");
    let coverage = facts.coverage.as_ref().expect("coverage");

    assert_eq!(facts.identity.source_kind, "lance");
    assert_eq!(facts.identity.format, "external-source");
    assert_eq!(facts.identity.format_version.as_deref(), Some("1"));
    assert_eq!(facts.row_count, 3);
    assert_eq!(root.path, "$.schema");
    assert_eq!(root.logical_kind, "struct");
    assert_eq!(root.nullable, Some(false));
    assert_eq!(root.field_count, Some(1));
    assert_eq!(root.field_names, vec!["id"]);
    assert!(root
        .arrow_summary
        .as_deref()
        .expect("arrow summary")
        .contains("Int32"));
    assert!(facts
        .schema_facts
        .iter()
        .any(|fact| fact.path == "$.schema.id"
            && fact.logical_kind == "primitive"
            && fact.nullable == Some(false)));
    assert!(facts
        .layout_facts
        .iter()
        .any(|fact| fact.path == "$.manifest" && fact.row_count == Some(3)));
    assert!(facts
        .layout_facts
        .iter()
        .any(|fact| fact.path == "$.fragments[0]"
            && fact.row_count == Some(3)
            && fact.physical_refs.iter().any(|item| item == "data_files=1")
            && fact
                .physical_refs
                .iter()
                .any(|item| item == "validation=ok")));
    assert_eq!(facts.split_facts.len(), 1);
    assert_eq!(facts.split_facts[0].index, 0);
    assert_eq!(facts.split_facts[0].start_row, 0);
    assert_eq!(facts.split_facts[0].end_row, 3);
    assert_eq!(facts.split_facts[0].row_count, 3);
    assert!(coverage.has_splits);
    assert_eq!(coverage.support, SourceIngressStatus::Accepted);
    assert_eq!(coverage.array_encoding, "indexed-typed-spans");
    assert_eq!(
        coverage.lowering_disposition,
        SourceLoweringDisposition::ProductionLoweringSupported
    );
}

#[test]
fn lance_contract_does_not_leak_sdk_types_to_generic_crates() {
    let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("workspace root");
    let output = Command::new("rg")
        .args([
            "-n",
            "pub struct Lance|Dataset|FileFragment|object_store",
            "crates/loom-source-ingress",
            "crates/loom-ir-core",
            "crates/loom-ffi",
        ])
        .current_dir(&workspace_root)
        .output()
        .expect("run rg source-neutral guard");

    assert_eq!(
        output.status.code(),
        Some(1),
        "Lance SDK types must not leak into generic/core/ffi surfaces:\n{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test(flavor = "current_thread")]
async fn lance_typed_coverage_preserves_multi_field_schema() {
    let temp = TempDir::new().expect("tempdir");
    let path = temp.path().join("supported-table.lance");
    let batch = RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int32, false),
            Field::new("score", DataType::Int64, false),
        ])),
        vec![
            Arc::new(Int32Array::from(vec![1, 2, 3])),
            Arc::new(Int64Array::from(vec![10, 20, 30])),
        ],
    )
    .expect("record batch");
    write_lance_dataset(&path, &batch).await;

    let facts = lance_source_facts_from_path(&path)
        .await
        .expect("table facts");
    let root = facts.root_schema.expect("root schema");
    assert_eq!(root.field_names, ["id", "score"]);
    assert_eq!(facts.row_count, 3);
    assert_eq!(
        facts.coverage.expect("coverage").array_encoding,
        "indexed-typed-spans"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn lance_non_dataset_paths_are_rejected_without_facts() {
    let temp = TempDir::new().expect("tempdir");
    let regular_file = temp.path().join("not-a-dataset.lance");
    std::fs::write(&regular_file, b"not a Lance dataset").expect("write non-dataset file");

    let regular_report = lance_source_facts_from_path(&regular_file)
        .await
        .expect_err("regular file must be rejected");
    assert_eq!(regular_report.status, SourceIngressStatus::Rejected);
    assert!(regular_report.facts.is_none());
    assert_eq!(regular_report.emission_kind, SourceEmissionKind::None);
    assert_eq!(
        regular_report.emission_disposition,
        SourceEmissionDisposition::None
    );
    assert_eq!(
        regular_report.artifact_verification,
        SourceArtifactVerificationSummary::not_applicable()
    );
    assert!(regular_report.oracle_evidence.is_none());
    assert_eq!(regular_report.diagnostics.len(), 1);
    assert_eq!(
        regular_report.diagnostics[0].code,
        SourceDiagnosticCode::OpenFailed
    );
    assert_eq!(regular_report.diagnostics[0].path, "$.open");

    let missing = temp.path().join("missing.lance");
    let missing_report = lance_source_facts_from_path(&missing)
        .await
        .expect_err("missing dataset must be rejected");
    assert_eq!(missing_report.status, SourceIngressStatus::Rejected);
    assert!(missing_report.facts.is_none());
    assert_eq!(missing_report.emission_kind, SourceEmissionKind::None);
    assert_eq!(
        missing_report.artifact_verification,
        SourceArtifactVerificationSummary::not_applicable()
    );
    assert!(missing_report.oracle_evidence.is_none());
    assert_eq!(missing_report.diagnostics.len(), 1);
    assert_eq!(
        missing_report.diagnostics[0].code,
        SourceDiagnosticCode::OpenFailed
    );
    assert_eq!(missing_report.diagnostics[0].path, "$.open");
}
