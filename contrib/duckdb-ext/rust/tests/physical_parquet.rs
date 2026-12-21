//! Raw Parquet bytes are read through the HOST_NATIVE Indexed oracle C ABI.
use std::ffi::{c_void, CString};
use std::io::Write;
use std::sync::Arc;

use arrow_array::ffi::{from_ffi, FFI_ArrowArray, FFI_ArrowSchema};
use arrow_array::{make_array, ArrayRef, Int32Array, Int64Array, RecordBatch};
use arrow_schema::{DataType, Field, Schema};
use loom_duckdb::indexed_scan::{loom_index_close, loom_index_open, loom_index_read};
use loom_ir_core::sidecar::{compute_chunk_hash, SidecarOverlay};
use loom_parquet_ingress::generate_physical_sidecar;
use parquet::arrow::ArrowWriter;
use parquet::basic::{Compression, Encoding};
use parquet::file::properties::{WriterProperties, WriterPropertiesBuilder, WriterVersion};

fn batch() -> RecordBatch {
    RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int32, false),
            Field::new("amount", DataType::Int64, false),
        ])),
        vec![
            Arc::new(Int32Array::from(vec![i32::MIN, -1, 0, 7, i32::MAX])),
            Arc::new(Int64Array::from(vec![i64::MAX, 0, -1, 1 << 40, i64::MIN])),
        ],
    )
    .unwrap()
}

fn plain() -> WriterPropertiesBuilder {
    WriterProperties::builder()
        .set_dictionary_enabled(false)
        .set_encoding(Encoding::PLAIN)
        .set_writer_version(WriterVersion::PARQUET_1_0)
}

fn parquet(batch: &RecordBatch, props: WriterPropertiesBuilder) -> Vec<u8> {
    let mut buf = vec![];
    let mut writer = ArrowWriter::try_new(&mut buf, batch.schema(), Some(props.build())).unwrap();
    writer.write(batch).unwrap();
    writer.close().unwrap();
    buf
}

fn decode(file: &[u8], sidecar: &SidecarOverlay) -> Result<RecordBatch, i32> {
    let mut host = tempfile::NamedTempFile::new().unwrap();
    host.write_all(file).unwrap();
    let path = CString::new(host.path().to_str().unwrap()).unwrap();
    let bytes = sidecar.encode().unwrap();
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
    if rc != 0 {
        return Err(rc);
    }
    assert!(!index.is_null());
    let schema = Schema::try_from(&ffi_schema).unwrap();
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
            return Err(rc);
        }
        let column_schema = FFI_ArrowSchema::try_from(field.as_ref()).unwrap();
        let data = unsafe { from_ffi(array, &column_schema) }.unwrap();
        columns.push(make_array(data));
    }
    unsafe { loom_index_close(index) };
    Ok(RecordBatch::try_new(Arc::new(schema), columns).unwrap())
}

#[test]
fn original_file_round_trips_with_indexed_windows() {
    for original in [
        batch().project(&[0]).unwrap(),
        batch(),
        batch().project(&[1, 0]).unwrap(),
    ] {
        let file = parquet(&original, plain());
        let sidecar = generate_physical_sidecar(&file).unwrap();
        assert_eq!(decode(&file, &sidecar).unwrap(), original);
        assert_eq!(sidecar.bindings.len(), 1);
        let binding = &sidecar.bindings[0];
        assert_eq!(binding.host_data_range, (0, file.len() as u64));
        assert_eq!(binding.ir_identity, compute_chunk_hash(&sidecar.ir_bytes));
        assert_eq!(binding.content_hash, compute_chunk_hash(&file));
    }
}

#[test]
fn same_ir_reads_different_values_and_rejects_swapped_sidecars() {
    let first = batch();
    let second = RecordBatch::try_new(
        first.schema(),
        vec![
            Arc::new(Int32Array::from(vec![i32::MIN, -1, 86, 7, i32::MAX])),
            first.column(1).clone(),
        ],
    )
    .unwrap();
    let a = parquet(&first, plain());
    let b = parquet(&second, plain());
    let overlay_a = generate_physical_sidecar(&a).unwrap();
    let overlay_b = generate_physical_sidecar(&b).unwrap();
    assert_eq!(overlay_a.ir_bytes, overlay_b.ir_bytes);
    assert_ne!(overlay_a.bindings, overlay_b.bindings);
    assert_eq!(decode(&a, &overlay_a).unwrap(), first);
    assert_eq!(decode(&b, &overlay_b).unwrap(), second);
    assert_eq!(decode(&b, &overlay_a), Err(6));
}

#[test]
fn indexed_bindings_are_required() {
    let file = parquet(&batch(), plain());
    let sidecar = generate_physical_sidecar(&file).unwrap();
    let reject = |file: &[u8], overlay: &SidecarOverlay| {
        assert_eq!(decode(file, overlay), Err(6));
    };
    let mut changed = file.clone();
    changed[0] ^= 1;
    reject(&changed, &sidecar);
    reject(&file[..file.len() - 1], &sidecar);
    let mut missing = sidecar.clone();
    missing.bindings.clear();
    reject(&file, &missing);
    let mut shifted = sidecar.clone();
    shifted.bindings[0].host_data_range.0 += 1;
    reject(&file, &shifted);
    let mut different = sidecar.clone();
    different.bindings[0].ir_identity = format!("blake3:{}", "0".repeat(64));
    reject(&file, &different);
}

#[test]
fn multiple_groups_pages_and_v2_keep_logical_order() {
    for props in [
        plain().set_max_row_group_row_count(Some(2)),
        plain()
            .set_write_batch_size(1)
            .set_data_page_row_count_limit(2),
        plain().set_writer_version(WriterVersion::PARQUET_2_0),
    ] {
        let file = parquet(&batch(), props);
        let sidecar = generate_physical_sidecar(&file).unwrap();
        assert_eq!(decode(&file, &sidecar).unwrap(), batch());
    }
}

#[test]
fn generation_rejects_unsupported_or_inconsistent_layouts() {
    for props in [
        plain().set_dictionary_enabled(true),
        plain().set_compression(Compression::SNAPPY),
    ] {
        let file = parquet(&batch(), props);
        assert!(generate_physical_sidecar(&file)
            .unwrap_err()
            .0
            .contains("unsupported"));
    }
    let nullable = RecordBatch::try_from_iter(vec![(
        "a",
        Arc::new(Int32Array::from(vec![Some(1), None])) as ArrayRef,
    )])
    .unwrap();
    assert!(generate_physical_sidecar(&parquet(&nullable, plain())).is_err());
    let mut file = parquet(&batch(), plain());
    file[4] = 0;
    assert!(generate_physical_sidecar(&file).is_err());
    assert!(generate_physical_sidecar(b"PAR1").is_err());
}

#[test]
fn streaming_ffi_reads_windows_and_rejects_invalid_ranges_or_a_changed_host() {
    let file = parquet(&batch(), plain().set_max_row_group_row_count(Some(2)));
    let bytes = generate_physical_sidecar(&file).unwrap().encode().unwrap();
    let mut host = tempfile::NamedTempFile::new().unwrap();
    host.write_all(&file).unwrap();
    let path = CString::new(host.path().to_str().unwrap()).unwrap();
    let mut schema = FFI_ArrowSchema::empty();
    let mut index = std::ptr::null_mut();
    let mut rows = 0;
    unsafe {
        assert_eq!(
            loom_index_open(
                path.as_ptr(),
                0,
                bytes.as_ptr(),
                bytes.len(),
                &mut index,
                &mut rows,
                std::ptr::from_mut(&mut schema).cast::<c_void>(),
            ),
            0
        );
        assert!(!index.is_null());
        assert_eq!(rows, 5);
        assert_eq!(Schema::try_from(&schema).unwrap(), *batch().schema());

        let mut array = FFI_ArrowArray::empty();
        assert_eq!(
            loom_index_read(index, 1, 1, 3, std::ptr::from_mut(&mut array).cast()),
            0
        );
        let column_schema = FFI_ArrowSchema::try_from(&DataType::Int64).unwrap();
        let data = from_ffi(array, &column_schema).unwrap();
        assert_eq!(Int64Array::from(data).values(), &[0, -1, 1 << 40]);
        let mut invalid = FFI_ArrowArray::empty();
        assert_eq!(
            loom_index_read(index, 2, 0, 3, std::ptr::from_mut(&mut invalid).cast()),
            6
        );
        assert_eq!(
            loom_index_read(
                index,
                1,
                u64::MAX,
                3,
                std::ptr::from_mut(&mut invalid).cast()
            ),
            6
        );
        assert_eq!(
            loom_index_read(index, 1, 3, 3, std::ptr::from_mut(&mut invalid).cast()),
            6
        );
        host.write_all(&[0]).unwrap();
        assert_eq!(
            loom_index_read(index, 1, 1, 3, std::ptr::from_mut(&mut invalid).cast()),
            6
        );
        loom_index_close(index);
    }
}

#[test]
fn historical_dictionary_pages_are_not_plain_values() {
    let file = include_bytes!("../../../../assets/versions/dictionary-parquet-57.parquet");
    let error = generate_physical_sidecar(file).unwrap_err();
    assert!(error.0.contains("without dictionary"), "{error}");
}

#[test]
fn historical_plain_floats_agree_with_indexed_execution() {
    let file = include_bytes!("../../../../assets/versions/plain-pyarrow-15.parquet");
    let overlay = generate_physical_sidecar(file).unwrap();
    let decoded = decode(file, &overlay).unwrap();
    assert_eq!(decoded.num_rows(), 3);
    assert_eq!(
        decoded.column(2).as_ref(),
        &arrow_array::Float32Array::from(vec![1.25, -2.5, 3.75])
    );
    assert_eq!(
        decoded.column(3).as_ref(),
        &arrow_array::Float64Array::from(vec![1.5, 2.5, 3.5])
    );
}
