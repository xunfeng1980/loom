//! Typed sidecar extraction and fail-closed unsupported physical rejection.

use std::ffi::{c_void, CString};

use arrow_array::ffi::{from_ffi, FFI_ArrowArray, FFI_ArrowSchema};
use arrow_array::Int32Array;
use arrow_schema::{DataType, Schema};
use loom_duckdb::decode_program::loom_decode_verify;
use loom_duckdb::ffi::{loom_extract, loom_free_bytes};
use loom_duckdb::indexed_scan::{
    loom_index_close, loom_index_open, loom_index_read, loom_substrait_is_bound,
    loom_substrait_open, LoomIndex,
};
use loom_ir_core::indexed::{Field, Group, Kind, Plan, Span};
use loom_ir_core::sidecar::compute_chunk_hash;
use loom_ir_core::substrait;
use prost::Message;
use substrait_prost::extensions::AdvancedExtension;

fn indexed_fixture() -> (tempfile::NamedTempFile, Vec<i32>, Vec<u8>) {
    let values: Vec<i32> = vec![5, 6, 7, 8];
    let host: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), &host).unwrap();
    let plan = Plan {
        version: None,
        sources: vec![String::new()],
        fields: vec![Field {
            name: "id".into(),
            kind: Kind::I32,
            nullable: false,
            dimension: 0,
        }],
        groups: vec![Group {
            file: 0,
            rows: values.len() as u64,
            columns: vec![vec![Span(Some(0), 4, values.len() as u64, None)]],
        }],
    };
    let overlay = plan
        .overlay(vec![(host.len() as u64, compute_chunk_hash(&host))])
        .unwrap();
    let encoded = overlay.encode().unwrap();
    std::fs::write(format!("{}.substrait", file.path().display()), &encoded).unwrap();
    (file, values, encoded)
}

#[test]
fn indexed_sidecar_extracts_and_reads_host_native_oracle_windows() {
    let (file, values, encoded) = indexed_fixture();
    let path = CString::new(file.path().to_str().unwrap()).unwrap();
    let mut extracted = std::ptr::null_mut();
    let mut extracted_len = 0;
    unsafe {
        assert_eq!(
            loom_extract(path.as_ptr(), &mut extracted, &mut extracted_len),
            0
        );
        assert_eq!(
            std::slice::from_raw_parts(extracted, extracted_len),
            encoded
        );
        assert_eq!(loom_free_bytes(extracted, extracted_len), 0);

        let mut index = std::ptr::null_mut();
        let mut rows = 0;
        let mut schema = FFI_ArrowSchema::empty();
        assert_eq!(
            loom_index_open(
                path.as_ptr(),
                0,
                encoded.as_ptr(),
                encoded.len(),
                &mut index,
                &mut rows,
                std::ptr::from_mut(&mut schema).cast::<c_void>(),
            ),
            0
        );
        assert!(!index.is_null());
        assert_eq!(rows, values.len() as u64);
        assert_eq!(Schema::try_from(&schema).unwrap().field(0).name(), "id");

        let mut array = FFI_ArrowArray::empty();
        assert_eq!(
            loom_index_read(index, 0, 1, 2, std::ptr::from_mut(&mut array).cast()),
            0
        );
        let column_schema = FFI_ArrowSchema::try_from(&DataType::Int32).unwrap();
        let data = from_ffi(array, &column_schema).unwrap();
        assert_eq!(Int32Array::from(data).values(), &values[1..3]);
        loom_index_close(index);
    }
}

fn legacy_plan() -> substrait_prost::Plan {
    substrait::envelope(
        &[],
        b"\x08\x01".to_vec(),
        "external".into(),
        "type.googleapis.com/loom.physical.v1.Kernel",
    )
}

fn bound_legacy_plan() -> Vec<u8> {
    let mut plan = legacy_plan();
    plan.advanced_extensions = Some(AdvancedExtension {
        enhancement: Some(Default::default()),
        ..Default::default()
    });
    let enhancement = plan
        .advanced_extensions
        .as_mut()
        .unwrap()
        .enhancement
        .as_mut()
        .unwrap();
    enhancement.type_url = "type.googleapis.com/loom.physical.v1.Bindings".into();
    plan.expected_type_urls
        .push("type.googleapis.com/loom.physical.v1.Bindings".into());
    plan.encode_to_vec()
}

#[test]
fn bare_and_bound_legacy_kernel_fail_closed() {
    let (file, _, _) = indexed_fixture();
    let path = CString::new(file.path().to_str().unwrap()).unwrap();
    let bare = legacy_plan().encode_to_vec();
    let bound = bound_legacy_plan();
    assert!(unsafe { loom_substrait_is_bound(bound.as_ptr(), bound.len()) });

    unsafe {
        let mut index: *mut LoomIndex = std::ptr::null_mut();
        let mut rows = 99;
        let mut schema = FFI_ArrowSchema::empty();
        assert_ne!(
            loom_substrait_open(
                path.as_ptr(),
                bare.as_ptr(),
                bare.len(),
                &mut index,
                &mut rows,
                std::ptr::from_mut(&mut schema).cast::<c_void>(),
            ),
            0
        );
        assert!(index.is_null());
        assert!(schema.release.is_none());
        let mut decode = std::mem::zeroed();
        assert_ne!(
            loom_decode_verify(bare.as_ptr(), bare.len(), &mut decode),
            0
        );

        assert_ne!(
            loom_index_open(
                path.as_ptr(),
                0,
                bound.as_ptr(),
                bound.len(),
                &mut index,
                &mut rows,
                std::ptr::from_mut(&mut schema).cast::<c_void>(),
            ),
            0
        );
        assert!(index.is_null());
        assert!(schema.release.is_none());
        assert_ne!(
            loom_substrait_open(
                path.as_ptr(),
                bound.as_ptr(),
                bound.len(),
                &mut index,
                &mut rows,
                std::ptr::from_mut(&mut schema).cast::<c_void>(),
            ),
            0
        );
        assert!(index.is_null());

        let legacy_path = format!("{}.substrait", file.path().display());
        std::fs::write(&legacy_path, &bound).unwrap();
        let mut extracted = std::ptr::null_mut();
        let mut extracted_len = 0;
        assert_ne!(
            loom_extract(path.as_ptr(), &mut extracted, &mut extracted_len),
            0
        );
        assert!(extracted.is_null());
        assert_eq!(extracted_len, 0);
    }
}

#[test]
fn non_indexed_input_never_returns_a_successful_null_index() {
    let (file, _, _) = indexed_fixture();
    let path = CString::new(file.path().to_str().unwrap()).unwrap();
    let bare = legacy_plan().encode_to_vec();
    let mut index = std::ptr::null_mut();
    let mut rows = 0;
    let mut schema = FFI_ArrowSchema::empty();
    let rc = unsafe {
        loom_index_open(
            path.as_ptr(),
            0,
            bare.as_ptr(),
            bare.len(),
            &mut index,
            &mut rows,
            std::ptr::from_mut(&mut schema).cast::<c_void>(),
        )
    };
    assert_ne!(rc, 0);
    assert!(index.is_null());
    assert!(schema.release.is_none());
}
