use std::path::Path;
use std::sync::Arc;

use arrow_array::{
    ArrayRef, Date32Array, Float32Array, Float64Array, Int32Array, Int64Array, RecordBatch,
    RecordBatchIterator, StringArray, StructArray,
};
use arrow_schema::{DataType, Field, Schema};
use futures::TryStreamExt;
use lance::Dataset;
use loom_lance_ingress::lance_source_facts_from_path;
use loom_source_ingress::{SourceDiagnosticCode, SourceIngressStatus};
use tempfile::TempDir;

async fn write_lance_dataset(path: &Path, batch: &RecordBatch) {
    let reader = RecordBatchIterator::new(vec![Ok(batch.clone())], batch.schema());
    Dataset::write(reader, path.to_str().expect("UTF-8 temp path"), None)
        .await
        .expect("write Lance dataset");
}

async fn lance_path_for_batch(
    temp: &TempDir,
    name: &str,
    batch: &RecordBatch,
) -> std::path::PathBuf {
    let path = temp.path().join(format!("{name}.lance"));
    write_lance_dataset(&path, batch).await;
    path
}

async fn lance_oracle(path: &Path) -> Vec<RecordBatch> {
    let dataset = Dataset::open(path.to_str().expect("UTF-8 temp path"))
        .await
        .expect("open Lance oracle");
    dataset
        .scan()
        .try_into_stream()
        .await
        .expect("Lance oracle stream")
        .try_collect::<Vec<_>>()
        .await
        .expect("Lance oracle batches")
}

async fn assert_lance_matches_original(path: &Path, original: &RecordBatch) {
    assert_eq!(lance_oracle(path).await, vec![original.clone()]);
}

fn primitive_table() -> RecordBatch {
    RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int32, false),
            Field::new("score", DataType::Int64, false),
            Field::new("ratio32", DataType::Float32, false),
            Field::new("ratio64", DataType::Float64, false),
        ])),
        vec![
            Arc::new(Int32Array::from(vec![1, 2, 3])),
            Arc::new(Int64Array::from(vec![10, 20, 30])),
            Arc::new(Float32Array::from(vec![1.25, -2.5, 3.75])),
            Arc::new(Float64Array::from(vec![1.5, 2.5, 3.5])),
        ],
    )
    .expect("primitive batch")
}

#[tokio::test(flavor = "current_thread")]
async fn single_column_and_primitive_table_match_lance_oracle() {
    let temp = TempDir::new().expect("tempdir");
    let single = primitive_table().project(&[0]).expect("single column");
    let single_path = lance_path_for_batch(&temp, "single", &single).await;
    assert_lance_matches_original(&single_path, &single).await;

    let table_path = lance_path_for_batch(&temp, "table", &primitive_table()).await;
    assert_lance_matches_original(&table_path, &primitive_table()).await;

    let facts = lance_source_facts_from_path(&table_path)
        .await
        .expect("table facts");
    assert_eq!(facts.row_count, 3);
    assert_eq!(
        facts.root_schema.expect("root schema").field_names,
        ["id", "score", "ratio32", "ratio64"]
    );
}

#[tokio::test(flavor = "current_thread")]
async fn nullable_string_date_and_nested_batches_match_lance_oracle() {
    let temp = TempDir::new().expect("tempdir");
    let nullable = RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int32, true),
            Field::new("name", DataType::Utf8, true),
            Field::new("day", DataType::Date32, false),
        ])),
        vec![
            Arc::new(Int32Array::from(vec![Some(1), None, Some(3)])) as ArrayRef,
            Arc::new(StringArray::from(vec![Some("alpha"), None, Some("")])) as ArrayRef,
            Arc::new(Date32Array::from(vec![0, 1, 2])) as ArrayRef,
        ],
    )
    .expect("nullable batch");
    let nullable_path = lance_path_for_batch(&temp, "nullable", &nullable).await;
    assert_lance_matches_original(&nullable_path, &nullable).await;

    let child = Arc::new(Field::new("child", DataType::Int32, true));
    let nested = RecordBatch::try_new(
        Arc::new(Schema::new(vec![Field::new(
            "record",
            DataType::Struct(vec![child.clone()].into()),
            true,
        )])),
        vec![Arc::new(StructArray::from(vec![(
            child,
            Arc::new(Int32Array::from(vec![Some(1), None, Some(3)])) as ArrayRef,
        )]))],
    )
    .expect("nested batch");
    let nested_path = lance_path_for_batch(&temp, "nested", &nested).await;
    assert_lance_matches_original(&nested_path, &nested).await;
}

#[tokio::test(flavor = "current_thread")]
async fn extension_metadata_survives_native_record_batch_roundtrip() {
    let temp = TempDir::new().expect("tempdir");
    let field = Field::new("ext_i32", DataType::Int32, false).with_metadata(
        [(
            "ARROW:extension:name".to_string(),
            "loom.test.extension".to_string(),
        )]
        .into_iter()
        .collect(),
    );
    let batch = RecordBatch::try_new(
        Arc::new(Schema::new(vec![field])),
        vec![Arc::new(Int32Array::from(vec![1, 2, 3]))],
    )
    .expect("extension batch");
    let path = lance_path_for_batch(&temp, "extension", &batch).await;
    assert_lance_matches_original(&path, &batch).await;
}

#[tokio::test(flavor = "current_thread")]
async fn non_dataset_path_is_rejected_without_facts() {
    let temp = TempDir::new().expect("tempdir");
    let non_dataset = temp.path().join("not-a-dataset.lance");
    std::fs::write(&non_dataset, b"not a Lance dataset").expect("write non-dataset bytes");
    let report = lance_source_facts_from_path(&non_dataset)
        .await
        .expect_err("non-dataset Lance is rejected");
    assert_eq!(report.status, SourceIngressStatus::Rejected);
    assert!(report.facts.is_none());
    assert!(report.oracle_evidence.is_none());
    assert_eq!(report.diagnostics[0].code, SourceDiagnosticCode::OpenFailed);
}
