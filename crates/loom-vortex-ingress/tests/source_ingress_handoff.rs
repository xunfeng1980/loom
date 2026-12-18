use std::ffi::{c_void, CString};
use std::sync::Arc;
use std::sync::LazyLock;

use arrow_array::{
    make_array, ArrayRef as ArrowArrayRef, BinaryArray, Float32Array, Float64Array, Int32Array,
    Int64Array, RecordBatch, StringArray,
};
use arrow_schema::{DataType, Field as ArrowField, Schema};
use loom_ffi::arrow::ffi::{from_ffi, FFI_ArrowArray, FFI_ArrowSchema};
use loom_ffi::indexed_scan::{loom_index_close, loom_index_open, loom_index_read};
use loom_ir_core::{
    indexed::{Extra, Field, Group, Kind, Plan, Span, FSST_TABLE_SIZE},
    sidecar::compute_chunk_hash,
};
use loom_vortex_ingress::fixture::generate_indexed_typed_fixture;
use vortex_array::arrays::{StructArray, VarBinArray};
use vortex_array::arrow::ArrowSessionExt;
use vortex_array::dtype::{DType, FieldNames, Nullability};
use vortex_array::memory::MemorySession;
use vortex_array::scalar_fn::session::ScalarFnSession;
use vortex_array::session::ArraySession;
use vortex_array::stream::ArrayStreamExt;
use vortex_array::validity::Validity;
use vortex_array::VortexSessionExecute;
use vortex_array::{ArrayRef, IntoArray};
use vortex_buffer::buffer;
use vortex_buffer::{ByteBuffer, ByteBufferMut};
use vortex_file::{OpenOptionsSessionExt, WriteOptionsSessionExt};
use vortex_io::runtime::current::CurrentThreadRuntime;
use vortex_io::runtime::BlockingRuntime;
use vortex_io::session::{RuntimeSession, RuntimeSessionExt};
use vortex_layout::session::LayoutSession;
use vortex_session::VortexSession;

static RUNTIME: LazyLock<CurrentThreadRuntime> = LazyLock::new(CurrentThreadRuntime::new);

struct TempInput(std::path::PathBuf);

impl TempInput {
    fn new(name: &str, bytes: &[u8]) -> Self {
        let path =
            std::env::temp_dir().join(format!("loom-vortex-{name}-{}.bin", std::process::id()));
        std::fs::write(&path, bytes).expect("write typed input");
        Self(path)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempInput {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn session() -> VortexSession {
    let session = VortexSession::empty()
        .with::<MemorySession>()
        .with::<ArraySession>()
        .with::<LayoutSession>()
        .with::<ScalarFnSession>()
        .with::<RuntimeSession>()
        .with_handle(RUNTIME.handle());
    vortex_file::register_default_encodings(&session);
    session
}

fn decode_indexed(path: &std::path::Path, sidecar: &[u8]) -> RecordBatch {
    let path = CString::new(path.to_str().expect("UTF-8 path")).expect("path without NUL");
    let mut index = std::ptr::null_mut();
    let mut rows = 0;
    let mut ffi_schema = FFI_ArrowSchema::empty();
    let rc = unsafe {
        loom_index_open(
            path.as_ptr(),
            0,
            sidecar.as_ptr(),
            sidecar.len(),
            &mut index,
            &mut rows,
            std::ptr::from_mut(&mut ffi_schema).cast::<c_void>(),
        )
    };
    assert_eq!(rc, 0, "Indexed open failed with status {rc}");
    let schema = Schema::try_from(&ffi_schema).expect("Indexed Arrow schema");
    let mut columns = Vec::<ArrowArrayRef>::new();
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

#[test]
fn typed_indexed_fixture_matches_direct_record_batch() {
    let fixture = generate_indexed_typed_fixture().expect("typed fixture");
    let input = TempInput::new("typed-fixture", &fixture.input);
    let decoded = decode_indexed(input.path(), &fixture.sidecar);

    let expected = RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            ArrowField::new("id", DataType::Int32, false),
            ArrowField::new("label", DataType::Utf8, true),
            ArrowField::new("amount", DataType::Int64, false),
            ArrowField::new("ratio", DataType::Float64, false),
            ArrowField::new("score", DataType::Float32, false),
            ArrowField::new("payload", DataType::Binary, true),
        ])),
        vec![
            Arc::new(Int32Array::from(vec![1, 2, 3, 4, 5])),
            Arc::new(StringArray::from(vec![
                Some("alpha"),
                None,
                Some("gamma"),
                Some("delta"),
                None,
            ])),
            Arc::new(Int64Array::from(vec![10, 20, 30, 40, 50])),
            Arc::new(Float64Array::from(vec![1.5, 2.5, 3.5, 4.5, 5.5])),
            Arc::new(Float32Array::from(vec![0.5, 1.5, 2.5, 3.5, 4.5])),
            Arc::new(BinaryArray::from(vec![
                Some(&[0, 1][..]),
                None,
                Some(&[2, 3, 4][..]),
                Some(&[5][..]),
                None,
            ])),
        ],
    )
    .expect("expected RecordBatch");
    assert_eq!(decoded, expected);
    assert_eq!(fixture.rows, 5);
}

#[test]
fn typed_fsst_and_multiple_groups_match_direct_record_batch() {
    let id_offset = FSST_TABLE_SIZE;
    let codes_offset = id_offset + 12;
    let mut input = vec![0; (codes_offset + 2) as usize];
    input[0] = 1;
    input[3] = 1;
    input[4..8].copy_from_slice(b"TSSF");
    input[8..10].copy_from_slice(b"ab");
    input[16] = 2;
    input[id_offset as usize..id_offset as usize + 4].copy_from_slice(&7i32.to_le_bytes());
    input[id_offset as usize + 8..id_offset as usize + 12].copy_from_slice(&42i32.to_le_bytes());
    input[codes_offset as usize] = 0;
    input[codes_offset as usize + 1] = 0;

    let plan = Plan {
        version: None,
        sources: vec![String::new()],
        fields: vec![
            Field {
                name: "id".into(),
                kind: Kind::I32,
                dimension: 0,
                nullable: true,
            },
            Field {
                name: "name".into(),
                kind: Kind::Utf8,
                dimension: 0,
                nullable: false,
            },
        ],
        groups: vec![
            Group {
                file: 0,
                rows: 2,
                columns: vec![
                    vec![Span(Some(id_offset), 4, 1, None), Span(None, 0, 1, None)],
                    vec![Span(
                        Some(codes_offset),
                        1,
                        2,
                        Some(Extra::Fsst {
                            table: 0,
                            ends: vec![1, 1],
                        }),
                    )],
                ],
            },
            Group {
                file: 0,
                rows: 1,
                columns: vec![
                    vec![Span(Some(id_offset + 8), 4, 1, None)],
                    vec![Span(
                        Some(codes_offset + 1),
                        1,
                        1,
                        Some(Extra::Fsst {
                            table: 0,
                            ends: vec![1],
                        }),
                    )],
                ],
            },
        ],
    };
    let overlay = plan
        .overlay(vec![(input.len() as u64, compute_chunk_hash(&input))])
        .expect("typed FSST overlay");
    let sidecar = overlay.encode().expect("typed FSST sidecar");
    let host = TempInput::new("typed-fsst", &input);
    let decoded = decode_indexed(host.path(), &sidecar);

    let expected = RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            ArrowField::new("id", DataType::Int32, true),
            ArrowField::new("name", DataType::Utf8, false),
        ])),
        vec![
            Arc::new(Int32Array::from(vec![Some(7), None, Some(42)])),
            Arc::new(StringArray::from(vec!["ab", "", "ab"])),
        ],
    )
    .expect("expected FSST RecordBatch");
    assert_eq!(decoded, expected);
}

fn arrow_batch(session: &VortexSession, array: ArrayRef) -> RecordBatch {
    let mut ctx = session.create_execution_ctx();
    let field = session
        .arrow()
        .to_arrow_field("value", array.dtype())
        .expect("Arrow field");
    let array = session
        .arrow()
        .execute_arrow(array, Some(&field), &mut ctx)
        .expect("Arrow array");
    RecordBatch::try_new(Arc::new(Schema::new(vec![field])), vec![array])
        .expect("Arrow RecordBatch")
}

fn vortex_file_bytes(array: ArrayRef) -> Vec<u8> {
    let session = session();
    let mut buf = ByteBufferMut::empty();
    RUNTIME
        .block_on(
            session
                .write_options()
                .write(&mut buf, array.to_array_stream()),
        )
        .expect("write Vortex file");
    buf.as_slice().to_vec()
}

fn vortex_oracle_batch(bytes: &[u8]) -> RecordBatch {
    let session = session();
    let file = session
        .open_options()
        .open_buffer(ByteBuffer::copy_from(bytes))
        .expect("open Vortex oracle");
    let array = RUNTIME.block_on(async {
        file.scan()
            .expect("Vortex scan")
            .into_array_stream()
            .expect("Vortex array stream")
            .read_all()
            .await
            .expect("Vortex read_all")
    });
    arrow_batch(&session, array)
}

#[test]
fn native_vortex_scans_match_direct_arrow_batches() {
    let primitive = buffer![7i32, -1, 42].into_array();
    let primitive_bytes = vortex_file_bytes(primitive.clone());
    assert_eq!(
        vortex_oracle_batch(&primitive_bytes),
        arrow_batch(&session(), primitive)
    );

    let nullable_text = VarBinArray::from_iter(
        [Some("alpha"), None, Some("")],
        DType::Utf8(Nullability::Nullable),
    )
    .into_array();
    let text_bytes = vortex_file_bytes(nullable_text.clone());
    assert_eq!(
        vortex_oracle_batch(&text_bytes),
        arrow_batch(&session(), nullable_text.clone())
    );

    let table = StructArray::try_new(
        FieldNames::from(["id", "name"]),
        vec![buffer![1i32, 2, 3].into_array(), nullable_text],
        3,
        Validity::NonNullable,
    )
    .expect("struct array")
    .into_array();
    let table_bytes = vortex_file_bytes(table.clone());
    assert_eq!(
        vortex_oracle_batch(&table_bytes),
        arrow_batch(&session(), table)
    );
}
