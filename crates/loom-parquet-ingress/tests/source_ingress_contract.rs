use std::fs::File;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use arrow_array::{ArrayRef, Int32Array, Int64Array, RecordBatch, StringArray};
use arrow_schema::{DataType, Field, Schema};
use loom_parquet_ingress::{generate_indexed_sidecar, parquet_source_facts_from_path};
use loom_source_ingress::{
    SourceArtifactVerificationSummary, SourceDiagnosticCode, SourceEmissionDisposition,
    SourceEmissionKind, SourceIngressStatus,
};
use parquet::arrow::ArrowWriter;
use parquet::basic::Encoding;
use parquet::file::properties::{WriterProperties, WriterVersion};
use tempfile::TempDir;

fn write_record_batch(path: &Path, batch: &RecordBatch) {
    let file = File::create(path).expect("create parquet file");
    let props = WriterProperties::builder()
        .set_dictionary_enabled(false)
        .set_encoding(Encoding::PLAIN)
        .set_writer_version(WriterVersion::PARQUET_1_0)
        .build();
    let mut writer =
        ArrowWriter::try_new(file, batch.schema(), Some(props)).expect("create parquet writer");
    writer.write(batch).expect("write parquet batch");
    writer.close().expect("close parquet writer");
}

fn supported_int32_path(temp: &TempDir) -> std::path::PathBuf {
    let path = temp.path().join("supported-int32.parquet");
    let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int32, false)]));
    let batch = RecordBatch::try_new(schema, vec![Arc::new(Int32Array::from(vec![7, -1, 42]))])
        .expect("record batch");
    write_record_batch(&path, &batch);
    path
}

fn parquet_path_for_field(
    temp: &TempDir,
    name: &str,
    field: Field,
    array: ArrayRef,
) -> std::path::PathBuf {
    let path = temp.path().join(format!("{name}.parquet"));
    let schema = Arc::new(Schema::new(vec![field]));
    let batch = RecordBatch::try_new(schema, vec![array]).expect("record batch");
    write_record_batch(&path, &batch);
    path
}

#[test]
fn parquet_facts_include_schema_and_row_group_metadata() {
    let temp = TempDir::new().expect("tempdir");
    let path = supported_int32_path(&temp);

    let facts = parquet_source_facts_from_path(&path).expect("parquet facts");
    let root = facts.root_schema.as_ref().expect("root schema fact");
    let coverage = facts.coverage.as_ref().expect("coverage");

    assert_eq!(facts.identity.source_kind, "parquet");
    assert_eq!(facts.identity.format, "external-source");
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
        .any(|fact| fact.path == "$.metadata" && fact.row_count == Some(3)));
    assert!(facts
        .layout_facts
        .iter()
        .any(|fact| fact.path == "$.row_groups[0]" && fact.child_count == 1));
    assert!(facts.layout_facts.iter().any(|fact| fact
        .physical_refs
        .iter()
        .any(|item| item.contains("statistics="))));
    assert_eq!(facts.split_facts.len(), 1);
    assert_eq!(facts.split_facts[0].index, 0);
    assert_eq!(facts.split_facts[0].start_row, 0);
    assert_eq!(facts.split_facts[0].end_row, 3);
    assert_eq!(facts.split_facts[0].row_count, 3);
    assert!(coverage.has_splits);
    assert!(coverage.has_statistics);
    assert_eq!(coverage.support, SourceIngressStatus::Accepted);
}

#[test]
fn parquet_contract_does_not_leak_sdk_types_to_generic_crates() {
    let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("workspace root");
    let output = Command::new("rg")
        .args([
            "-n",
            "pub struct Parquet|ParquetMetaData|ParquetRecordBatchReader",
            "crates/loom-source-ingress",
        ])
        .current_dir(&workspace_root)
        .output()
        .expect("run rg source-neutral guard");

    assert_eq!(
        output.status.code(),
        Some(1),
        "Parquet SDK types must not leak into generic/core/ffi surfaces:\n{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn parquet_typed_plan_preserves_field_names_types_and_nullability() {
    let temp = TempDir::new().expect("tempdir");
    let path = parquet_path_for_field(
        &temp,
        "table",
        Field::new("id", DataType::Int32, true),
        Arc::new(Int32Array::from(vec![Some(1), None, Some(3)])),
    );
    let facts = parquet_source_facts_from_path(&path).expect("nullable facts");
    assert!(facts
        .schema_facts
        .iter()
        .any(|fact| fact.path == "$.schema.id" && fact.nullable == Some(true)));

    let overlay = generate_indexed_sidecar(std::fs::read(&path).expect("Parquet bytes"))
        .expect("Indexed sidecar");
    let (plan, rows) = loom_ir_core::indexed::Plan::verified(&overlay).expect("typed plan");
    assert_eq!(rows, 3);
    assert_eq!(plan.fields.len(), 1);
    assert_eq!(plan.fields[0].name, "id");
    assert!(plan.fields[0].nullable);

    let table = RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int32, false),
            Field::new("score", DataType::Int64, false),
            Field::new("name", DataType::Utf8, false),
        ])),
        vec![
            Arc::new(Int32Array::from(vec![1, 2, 3])) as ArrayRef,
            Arc::new(Int64Array::from(vec![10, 20, 30])) as ArrayRef,
            Arc::new(StringArray::from(vec!["a", "b", "c"])) as ArrayRef,
        ],
    )
    .expect("table batch");
    let table_path = temp.path().join("typed-table.parquet");
    write_record_batch(&table_path, &table);
    let overlay = generate_indexed_sidecar(std::fs::read(&table_path).expect("table bytes"))
        .expect("table sidecar");
    let (plan, _) = loom_ir_core::indexed::Plan::verified(&overlay).expect("table plan");
    assert_eq!(
        plan.fields
            .iter()
            .map(|field| field.name.as_str())
            .collect::<Vec<_>>(),
        ["id", "score", "name"]
    );
}

#[test]
fn parquet_malformed_files_are_rejected_without_facts() {
    let temp = TempDir::new().expect("tempdir");
    let malformed = temp.path().join("malformed.parquet");
    std::fs::write(&malformed, b"not a parquet file").expect("write malformed bytes");

    let malformed_report =
        parquet_source_facts_from_path(&malformed).expect_err("malformed Parquet must be rejected");
    assert_eq!(malformed_report.status, SourceIngressStatus::Rejected);
    assert!(malformed_report.facts.is_none());
    assert_eq!(malformed_report.emission_kind, SourceEmissionKind::None);
    assert_eq!(
        malformed_report.emission_disposition,
        SourceEmissionDisposition::None
    );
    assert_eq!(
        malformed_report.artifact_verification,
        SourceArtifactVerificationSummary::not_applicable()
    );
    assert!(malformed_report.oracle_evidence.is_none());
    assert_eq!(malformed_report.diagnostics.len(), 1);
    assert_eq!(
        malformed_report.diagnostics[0].code,
        SourceDiagnosticCode::ReadFailed
    );
    assert_eq!(malformed_report.diagnostics[0].path, "$.metadata");

    let missing = temp.path().join("missing.parquet");
    let missing_report =
        parquet_source_facts_from_path(&missing).expect_err("missing Parquet must be rejected");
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
