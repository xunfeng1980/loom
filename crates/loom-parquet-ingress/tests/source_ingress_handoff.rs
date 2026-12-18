use std::ffi::{c_void, CString};
use std::fs::File;
use std::path::Path;
use std::sync::Arc;

use arrow_array::{
    make_array, ArrayRef, BooleanArray, Float32Array, Float64Array, Int32Array, Int64Array,
    RecordBatch, StringArray, StructArray,
};
use arrow_schema::{DataType, Field, Schema};
use loom_ffi::arrow::ffi::{from_ffi, FFI_ArrowArray, FFI_ArrowSchema};
use loom_ffi::indexed_scan::{loom_index_close, loom_index_open, loom_index_read};
use loom_ir_core::{
    indexed::{Kind, Plan},
    sidecar::SidecarOverlay,
};
use loom_parquet_ingress::generate_indexed_sidecar;
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use parquet::arrow::ArrowWriter;
use parquet::basic::{Compression, Encoding};
use parquet::file::properties::{WriterProperties, WriterPropertiesBuilder, WriterVersion};
use tempfile::TempDir;

fn plain() -> WriterPropertiesBuilder {
    WriterProperties::builder()
        .set_dictionary_enabled(false)
        .set_encoding(Encoding::PLAIN)
        .set_writer_version(WriterVersion::PARQUET_1_0)
}

fn write_record_batch(path: &Path, batch: &RecordBatch, props: WriterPropertiesBuilder) {
    let file = File::create(path).expect("create parquet file");
    let mut writer = ArrowWriter::try_new(file, batch.schema(), Some(props.build()))
        .expect("create parquet writer");
    writer.write(batch).expect("write parquet batch");
    writer.close().expect("close parquet writer");
}

fn parquet_path_for_batch(
    temp: &TempDir,
    name: &str,
    batch: &RecordBatch,
    props: WriterPropertiesBuilder,
) -> std::path::PathBuf {
    let path = temp.path().join(format!("{name}.parquet"));
    write_record_batch(&path, batch, props);
    path
}

fn parquet_oracle(path: &Path) -> Vec<RecordBatch> {
    let file = File::open(path).expect("open Parquet oracle");
    ParquetRecordBatchReaderBuilder::try_new(file)
        .expect("Parquet oracle builder")
        .build()
        .expect("Parquet oracle reader")
        .collect::<Result<Vec<_>, _>>()
        .expect("Parquet oracle batches")
}

fn decode_indexed(path: &Path, overlay: &SidecarOverlay) -> RecordBatch {
    let path = CString::new(path.to_str().expect("UTF-8 path")).expect("path without NUL");
    let bytes = overlay.encode().expect("encode sidecar");
    let mut index = std::ptr::null_mut();
    let mut rows = 0;
    let mut ffi_schema = FFI_ArrowSchema::empty();
    let rc = unsafe {
        loom_index_open(
            path.as_ptr(),
            0,
            bytes.as_ptr(),
            bytes.len(),
            &mut index,
            &mut rows,
            std::ptr::from_mut(&mut ffi_schema).cast::<c_void>(),
        )
    };
    assert_eq!(rc, 0, "Indexed open failed with status {rc}");
    let schema = Schema::try_from(&ffi_schema).expect("Indexed Arrow schema");
    let mut columns = Vec::<ArrayRef>::new();
    for (column, field) in schema.fields().iter().enumerate() {
        let mut array = FFI_ArrowArray::empty();
        let rc = unsafe {
            loom_index_read(
                index,
                column,
                0,
                rows,
                std::ptr::from_mut(&mut array).cast::<c_void>(),
            )
        };
        if rc != 0 {
            unsafe { loom_index_close(index) };
            panic!("Indexed read failed with status {rc}");
        }
        let column_schema = FFI_ArrowSchema::try_from(field.as_ref()).expect("column schema");
        let data = unsafe { from_ffi(array, &column_schema) }.expect("Arrow array");
        columns.push(make_array(data));
    }
    unsafe { loom_index_close(index) };
    RecordBatch::try_new(Arc::new(schema), columns).expect("Indexed RecordBatch")
}

fn assert_indexed_matches_oracle(path: &Path) -> Plan {
    let file = std::fs::read(path).expect("read Parquet bytes");
    let overlay = generate_indexed_sidecar(file).expect("generate Indexed sidecar");
    let (plan, rows) = Plan::verified(&overlay).expect("verify Indexed sidecar");
    let decoded = decode_indexed(path, &overlay);
    assert_eq!(decoded.num_rows() as u64, rows);
    assert_eq!(vec![decoded], parquet_oracle(path));
    plan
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

#[test]
fn indexed_single_column_and_table_match_arrow_oracle() {
    let temp = TempDir::new().expect("tempdir");
    let single = primitive_table().project(&[0]).expect("single column");
    let single_path = parquet_path_for_batch(&temp, "single", &single, plain());
    let single_plan = assert_indexed_matches_oracle(&single_path);
    assert_eq!(single_plan.fields.len(), 1);
    assert_eq!(single_plan.fields[0].name, "id");
    assert_eq!(single_plan.fields[0].kind, Kind::I32);
    assert!(!single_plan.fields[0].nullable);

    let table_path = parquet_path_for_batch(&temp, "table", &primitive_table(), plain());
    let table_plan = assert_indexed_matches_oracle(&table_path);
    assert_eq!(
        table_plan
            .fields
            .iter()
            .map(|field| field.kind)
            .collect::<Vec<_>>(),
        [Kind::I32, Kind::I64, Kind::F32, Kind::F64]
    );
}

#[test]
fn indexed_nullable_scalars_and_utf8_preserve_nullability_and_values() {
    let temp = TempDir::new().expect("tempdir");
    let batch = RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int32, true),
            Field::new("name", DataType::Utf8, true),
        ])),
        vec![
            Arc::new(Int32Array::from(vec![Some(1), None, Some(3)])) as ArrayRef,
            Arc::new(StringArray::from(vec![Some("alpha"), None, Some("")])) as ArrayRef,
        ],
    )
    .expect("nullable batch");
    let path = parquet_path_for_batch(&temp, "nullable", &batch, plain());
    let plan = assert_indexed_matches_oracle(&path);

    assert_eq!(plan.fields[0].kind, Kind::I32);
    assert_eq!(plan.fields[1].kind, Kind::Utf8);
    assert!(plan.fields.iter().all(|field| field.nullable));
    assert!(plan.groups[0]
        .columns
        .iter()
        .flatten()
        .any(|span| span.0.is_none()));
}

#[test]
fn indexed_multiple_row_groups_and_pages_keep_record_batch_order() {
    let temp = TempDir::new().expect("tempdir");
    let batch = RecordBatch::try_new(
        Arc::new(Schema::new(vec![Field::new("id", DataType::Int32, false)])),
        vec![Arc::new(Int32Array::from((0..11).collect::<Vec<_>>()))],
    )
    .expect("paged batch");
    let path = parquet_path_for_batch(
        &temp,
        "paged",
        &batch,
        plain()
            .set_max_row_group_row_count(Some(3))
            .set_write_batch_size(1)
            .set_data_page_row_count_limit(2),
    );
    let plan = assert_indexed_matches_oracle(&path);

    assert!(plan.groups.len() > 1);
    assert_eq!(plan.groups.iter().map(|group| group.rows).sum::<u64>(), 11);
    assert!(plan.groups.iter().all(|group| !group.columns[0].is_empty()));
    assert!(plan.groups.iter().any(|group| group.columns[0].len() > 1));
}

#[test]
fn unsupported_and_corrupt_inputs_fail_closed() {
    let temp = TempDir::new().expect("tempdir");
    let boolean = RecordBatch::try_new(
        Arc::new(Schema::new(vec![Field::new(
            "flag",
            DataType::Boolean,
            true,
        )])),
        vec![Arc::new(BooleanArray::from(vec![Some(true), None]))],
    )
    .expect("Boolean batch");
    let boolean_path = parquet_path_for_batch(&temp, "boolean", &boolean, plain());
    assert!(generate_indexed_sidecar(std::fs::read(&boolean_path).unwrap()).is_err());

    let child = Arc::new(Field::new("child", DataType::Int32, false));
    let nested = RecordBatch::try_new(
        Arc::new(Schema::new(vec![Field::new(
            "record",
            DataType::Struct(vec![child.clone()].into()),
            false,
        )])),
        vec![Arc::new(StructArray::from(vec![(
            child,
            Arc::new(Int32Array::from(vec![1, 2])) as ArrayRef,
        )]))],
    )
    .expect("nested batch");
    let nested_path = parquet_path_for_batch(&temp, "nested", &nested, plain());
    assert!(generate_indexed_sidecar(std::fs::read(&nested_path).unwrap()).is_err());

    let compressed_path = parquet_path_for_batch(
        &temp,
        "compressed",
        &primitive_table(),
        plain().set_compression(Compression::SNAPPY),
    );
    assert!(generate_indexed_sidecar(std::fs::read(&compressed_path).unwrap()).is_err());

    let valid = std::fs::read(parquet_path_for_batch(
        &temp,
        "valid",
        &primitive_table(),
        plain(),
    ))
    .expect("valid Parquet bytes");
    let mut corrupt = valid.clone();
    corrupt[4] = 0;
    assert!(generate_indexed_sidecar(corrupt).is_err());
    assert!(generate_indexed_sidecar(b"PAR1".to_vec()).is_err());
    assert!(generate_indexed_sidecar(valid[..valid.len() - 1].to_vec()).is_err());
}
