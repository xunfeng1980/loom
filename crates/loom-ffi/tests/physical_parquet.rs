//! Raw Parquet bytes go directly into both public decoders.
use std::ffi::CStr;
use std::sync::Arc;

use arrow::ffi::{from_ffi, FFI_ArrowArray, FFI_ArrowSchema};
use arrow_array::{Int32Array, Int64Array, RecordBatch, StructArray};
use arrow_ipc::reader::StreamReader;
use arrow_schema::{DataType, Field, Schema};
use loom_ffi::ffi::{loom_decode, loom_decode_carray, loom_free_bytes, loom_free_cstr};
use loom_ir_core::substrait::{decode_l2core_program, encode_l2core_program};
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

fn carray(file: &[u8], sidecar: &SidecarOverlay) -> Result<RecordBatch, i32> {
    let bytes = sidecar.encode().unwrap();
    let mut schema = FFI_ArrowSchema::empty();
    let mut array = FFI_ArrowArray::empty();
    let rc = unsafe {
        loom_decode_carray(
            bytes.as_ptr(),
            bytes.len(),
            file.as_ptr(),
            file.len(),
            std::ptr::from_mut(&mut schema).cast(),
            std::ptr::from_mut(&mut array).cast(),
        )
    };
    if rc != 0 {
        return Err(rc);
    }
    let data = unsafe { from_ffi(array, &schema) }.unwrap();
    Ok(RecordBatch::from(StructArray::from(data)))
}

fn ipc(file: &[u8], sidecar: &SidecarOverlay) -> (String, Vec<u8>) {
    let bytes = sidecar.encode().unwrap();
    let mut json = std::ptr::null();
    let mut out = std::ptr::null_mut();
    let mut len = 0;
    unsafe {
        assert_eq!(
            loom_decode(
                bytes.as_ptr(),
                bytes.len(),
                file.as_ptr(),
                file.len(),
                &mut json,
                &mut out,
                &mut len
            ),
            0
        );
        let result = (
            CStr::from_ptr(json).to_str().unwrap().to_owned(),
            std::slice::from_raw_parts(out, len).to_vec(),
        );
        assert_eq!(loom_free_cstr(json.cast_mut()), 0);
        assert_eq!(loom_free_bytes(out, len), 0);
        result
    }
}

#[test]
fn original_file_round_trips_with_absolute_windows_and_relative_reads() {
    for original in [
        batch().project(&[0]).unwrap(),
        batch(),
        batch().project(&[1, 0]).unwrap(),
    ] {
        let file = parquet(&original, plain());
        let sidecar = generate_physical_sidecar(&file).unwrap();
        assert_eq!(carray(&file, &sidecar).unwrap(), original);
        let (json, bytes) = ipc(&file, &sidecar);
        assert!(json.contains("\"route\":\"loom-native\""));
        let mut reader = StreamReader::try_new(bytes.as_slice(), None).unwrap();
        assert_eq!(reader.next().unwrap().unwrap(), original);
        assert!(reader.next().is_none());
        let mut end = 0;
        for binding in &sidecar.bindings {
            let (start, len) = binding.host_data_range;
            assert_eq!(start, end);
            end = start + len;
            assert_eq!(binding.ir_identity, compute_chunk_hash(&sidecar.ir_bytes));
            assert_eq!(
                binding.content_hash,
                compute_chunk_hash(&file[start as usize..end as usize])
            );
        }
        assert_eq!(end as usize, file.len());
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
    assert_eq!(carray(&a, &overlay_a).unwrap(), first);
    assert_eq!(carray(&b, &overlay_b).unwrap(), second);
    assert_eq!(carray(&b, &overlay_a), Err(6));
}

#[test]
fn physical_bindings_are_required_on_both_ffi_paths() {
    let file = parquet(&batch(), plain());
    let sidecar = generate_physical_sidecar(&file).unwrap();
    let reject = |file: &[u8], overlay: &SidecarOverlay| {
        assert_eq!(carray(file, overlay), Err(6));
        let (json, bytes) = ipc(file, overlay);
        assert!(json.contains("HashMismatch"), "{json}");
        assert!(bytes.is_empty());
    };
    for binding in &sidecar.bindings {
        let mut changed = file.clone();
        changed[binding.host_data_range.0 as usize] ^= 1;
        reject(&changed, &sidecar);
    }
    reject(&file[..file.len() - 1], &sidecar);
    let mut missing = sidecar.clone();
    missing.bindings.clear();
    reject(&file, &missing);
    let mut shifted = sidecar.clone();
    shifted.bindings[1].host_data_range.0 += 1;
    reject(&file, &shifted);
    let mut different = sidecar.clone();
    let mut program = decode_l2core_program(&sidecar.ir_bytes).unwrap();
    program.resource_budget.max_steps += 1;
    different.ir_bytes = encode_l2core_program(&program);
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
        assert_eq!(carray(&file, &sidecar).unwrap(), batch());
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
        Arc::new(Int32Array::from(vec![Some(1), None])) as arrow_array::ArrayRef,
    )])
    .unwrap();
    assert!(generate_physical_sidecar(&parquet(&nullable, plain())).is_err());
    let mut file = parquet(&batch(), plain());
    file[4] = 0; // stop the first page header before its mandatory fields
    assert!(generate_physical_sidecar(&file).is_err());
    assert!(generate_physical_sidecar(b"PAR1").is_err());
}

#[test]
fn streaming_ffi_reads_across_pages_and_rejects_an_invalid_range_or_changed_host() {
    use loom_ffi::scan::{loom_scan_close, loom_scan_open, loom_scan_read};
    use std::ffi::CString;
    use std::io::Write;

    let file = parquet(&batch(), plain().set_max_row_group_row_count(Some(2)));
    let bytes = generate_physical_sidecar(&file).unwrap().encode().unwrap();
    let mut host = tempfile::NamedTempFile::new().unwrap();
    host.write_all(&file).unwrap();
    let path = CString::new(host.path().to_str().unwrap()).unwrap();
    let mut schema = FFI_ArrowSchema::empty();
    let mut plan = std::ptr::null_mut();
    let mut rows = 0;
    unsafe {
        assert_eq!(
            loom_scan_open(
                path.as_ptr(),
                bytes.as_ptr(),
                bytes.len(),
                &mut plan,
                &mut rows,
                std::ptr::from_mut(&mut schema).cast()
            ),
            0
        );
        assert!(!plan.is_null());
        assert_eq!(rows, 5);
        assert_eq!(Schema::try_from(&schema).unwrap(), *batch().schema());
        let mut out = [0i64; 3];
        let mut read = |column, row, count| {
            let rc = loom_scan_read(
                plan,
                column,
                row,
                count,
                out.as_mut_ptr().cast(),
                std::mem::size_of_val(&out),
            );
            (rc, out)
        };
        assert_eq!(read(1, 1, 3), (0, [0, -1, 1 << 40]));
        assert_eq!(read(2, 0, 3).0, 6); // unknown column
        assert_eq!(read(0, 0, 3).0, 6); // wrong destination width
        assert_eq!(read(1, u64::MAX, 3).0, 6);
        assert_eq!(read(1, 3, 3).0, 6);
        host.write_all(&[0]).unwrap();
        assert_eq!(read(1, 1, 3).0, 6);
        loom_scan_close(plan);
    }
}

#[test]
fn historical_dictionary_pages_are_not_plain_values() {
    let file = include_bytes!("../../../assets/versions/dictionary-parquet-57.parquet");
    let error = generate_physical_sidecar(file).unwrap_err();
    assert!(error.0.contains("without dictionary"), "{error}");
}

#[test]
fn historical_plain_floats_agree_with_the_interpreter() {
    let file = include_bytes!("../../../assets/versions/plain-pyarrow-15.parquet");
    let overlay = generate_physical_sidecar(file).unwrap();
    let decoded = carray(file, &overlay).unwrap();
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
