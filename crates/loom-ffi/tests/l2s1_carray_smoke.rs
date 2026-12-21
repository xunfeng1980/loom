#![cfg(feature = "jit")]

use std::ffi::{c_char, c_void, CStr, CString};

use arrow_array::ffi::{from_ffi, FFI_ArrowArray, FFI_ArrowSchema};

use arrow_array::{
    Array, BooleanArray, Float32Array, Float64Array, Int32Array, Int64Array, RecordBatch,
    StringArray, StructArray,
};
use loom_ffi::l2s1::l2s1_carray::{
    loom_l2s1_export_schema, loom_l2s1_free_carray, loom_l2s1_run_carray,
    loom_l2s1_run_carray_backend,
};
use loom_ffi::l2s1::{
    loom_l2s1_close, loom_l2s1_last_error, loom_l2s1_load, loom_l2s1_preflight, LoomBackend,
    LoomL2S1Handle, LoomRunLimits, LOOM_L2S1_INVALID_ARGUMENT, LOOM_L2S1_INVALID_HANDLE,
    LOOM_L2S1_OK, LOOM_L2S1_RUN_ERROR,
};
use loom_runtime::builder::{self, field, literal, named, project, PlanBuilder};
use loom_runtime::proto::expression::literal::LiteralType;
use loom_runtime::proto::r#type::{self as ty, Nullability};
use loom_runtime::proto::rel::RelType;
use loom_runtime::proto::{FetchRel, Rel, Type};
use loom_runtime::record::{record_field, record_input, RecordField, RecordInput, URL};
use loom_runtime::RunLimits;
use prost::Message;

const ARROW_FLAG_NULLABLE: i64 = 2;
const COLUMNS: [&str; 6] = ["b", "i32", "i64", "f32", "f64", "s"];
const FORMATS: [&str; 6] = ["b", "i", "l", "f", "g", "u"];

fn names(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).into()).collect()
}

fn nullability(nullable: bool) -> i32 {
    (if nullable {
        Nullability::Nullable
    } else {
        Nullability::Required
    }) as i32
}

fn all_types_plan(nullable: bool) -> Vec<u8> {
    let n = nullability(nullable);
    let types = vec![
        Type {
            kind: Some(ty::Kind::Bool(ty::Boolean {
                nullability: n,
                ..Default::default()
            })),
        },
        Type {
            kind: Some(ty::Kind::I32(ty::I32 {
                nullability: n,
                ..Default::default()
            })),
        },
        Type {
            kind: Some(ty::Kind::I64(ty::I64 {
                nullability: n,
                ..Default::default()
            })),
        },
        Type {
            kind: Some(ty::Kind::Fp32(ty::Fp32 {
                nullability: n,
                ..Default::default()
            })),
        },
        Type {
            kind: Some(ty::Kind::Fp64(ty::Fp64 {
                nullability: n,
                ..Default::default()
            })),
        },
        Type {
            kind: Some(ty::Kind::String(ty::String {
                nullability: n,
                ..Default::default()
            })),
        },
    ];
    let first = vec![
        literal(LiteralType::Boolean(true)),
        literal(LiteralType::I32(-42)),
        literal(LiteralType::I64(i64::MIN)),
        literal(LiteralType::Fp32(0.25)),
        literal(LiteralType::Fp64(-8.5)),
        literal(LiteralType::String("loom".into())),
    ];
    let second = if nullable {
        types.iter().cloned().map(builder::null).collect()
    } else {
        vec![
            literal(LiteralType::Boolean(false)),
            literal(LiteralType::I32(17)),
            literal(LiteralType::I64(-3)),
            literal(LiteralType::Fp32(1.5)),
            literal(LiteralType::Fp64(2.25)),
            literal(LiteralType::String("arrow".into())),
        ]
    };
    PlanBuilder::new()
        .root(
            builder::values(builder::schema(names(&COLUMNS), types), vec![first, second]),
            names(&COLUMNS),
        )
        .encode_to_vec()
}

fn limits() -> LoomRunLimits {
    LoomRunLimits::from(RunLimits::default())
}

fn last_error() -> String {
    unsafe { CStr::from_ptr(loom_l2s1_last_error()) }
        .to_string_lossy()
        .into_owned()
}

unsafe fn load(plan: &[u8]) -> *mut LoomL2S1Handle {
    let handle = unsafe { loom_l2s1_load(plan.as_ptr(), plan.len()) };
    assert!(!handle.is_null(), "{}", last_error());
    handle
}

unsafe fn run(handle: *const LoomL2S1Handle) -> (FFI_ArrowArray, FFI_ArrowSchema) {
    let mut array = FFI_ArrowArray::empty();
    let mut schema = FFI_ArrowSchema::empty();
    let status = unsafe {
        loom_l2s1_run_carray(
            handle,
            std::ptr::null(),
            std::ptr::null(),
            0,
            &limits(),
            &mut array,
            &mut schema,
        )
    };
    assert_eq!(status, LOOM_L2S1_OK, "{}", last_error());
    assert_eq!(last_error(), "");
    assert!(array.release.is_some());
    assert!(schema.release.is_some());
    (array, schema)
}

unsafe fn child_array(array: &FFI_ArrowArray, column: usize) -> &FFI_ArrowArray {
    assert!(column < array.n_children as usize);
    unsafe { &**array.children.add(column) }
}

unsafe fn child_schema(schema: &FFI_ArrowSchema, column: usize) -> &FFI_ArrowSchema {
    assert!(column < schema.n_children as usize);
    unsafe { &**schema.children.add(column) }
}

fn format(schema: &FFI_ArrowSchema) -> &str {
    unsafe { CStr::from_ptr(schema.format) }.to_str().unwrap()
}

unsafe fn buffer(array: &FFI_ArrowArray, index: usize) -> *const c_void {
    assert!(index < array.n_buffers as usize);
    unsafe { *array.buffers.add(index) }
}

unsafe fn assert_root(array: &FFI_ArrowArray, schema: &FFI_ArrowSchema) {
    assert_eq!(array.length, 2);
    assert_eq!(array.null_count, 0);
    assert_eq!(array.offset, 0);
    assert_eq!(array.n_buffers, 1);
    assert_eq!(array.n_children, 6);
    assert!(unsafe { buffer(array, 0) }.is_null());
    assert!(array.dictionary.is_null());
    assert_eq!(format(schema), "+s");
    assert_eq!(schema.flags & ARROW_FLAG_NULLABLE, 0);
    assert_eq!(schema.n_children, 6);
    assert!(schema.dictionary.is_null());
    for column in 0..6 {
        let child_schema = unsafe { child_schema(schema, column) };
        assert_eq!(format(child_schema), FORMATS[column]);
        assert_eq!(
            unsafe { CStr::from_ptr(child_schema.name) }
                .to_str()
                .unwrap(),
            COLUMNS[column]
        );
        assert_eq!(unsafe { child_array(array, column) }.length, 2);
        assert_eq!(unsafe { child_array(array, column) }.offset, 0);
        assert_eq!(unsafe { child_array(array, column) }.n_children, 0);
        assert_eq!(
            unsafe { child_array(array, column) }.n_buffers,
            if column == 5 { 3 } else { 2 }
        );
    }
}

unsafe fn value_pointers(array: &FFI_ArrowArray) -> Vec<*const c_void> {
    (0..6)
        .map(|column| {
            let child = unsafe { child_array(array, column) };
            unsafe { buffer(child, if column == 5 { 2 } else { 1 }) }
        })
        .collect()
}

fn assert_values(batch: &RecordBatch) {
    assert_eq!(batch.num_rows(), 2);
    assert_eq!(batch.num_columns(), 6);
    assert!(batch
        .schema()
        .fields()
        .iter()
        .all(|field| field.is_nullable()));
    let booleans = batch
        .column(0)
        .as_any()
        .downcast_ref::<BooleanArray>()
        .unwrap();
    assert!(booleans.value(0));
    assert!(booleans.is_null(1));
    let int32s = batch
        .column(1)
        .as_any()
        .downcast_ref::<Int32Array>()
        .unwrap();
    assert_eq!(int32s.value(0), -42);
    assert!(int32s.is_null(1));
    let int64s = batch
        .column(2)
        .as_any()
        .downcast_ref::<Int64Array>()
        .unwrap();
    assert_eq!(int64s.value(0), i64::MIN);
    assert!(int64s.is_null(1));
    let float32s = batch
        .column(3)
        .as_any()
        .downcast_ref::<Float32Array>()
        .unwrap();
    assert_eq!(float32s.value(0), 0.25);
    assert!(float32s.is_null(1));
    let float64s = batch
        .column(4)
        .as_any()
        .downcast_ref::<Float64Array>()
        .unwrap();
    assert_eq!(float64s.value(0), -8.5);
    assert!(float64s.is_null(1));
    let strings = batch
        .column(5)
        .as_any()
        .downcast_ref::<StringArray>()
        .unwrap();
    assert_eq!(strings.value(0), "loom");
    assert!(strings.is_null(1));
}

#[test]
fn live_arrow_batches_survive_rebinding_and_handle_close() {
    let handle = unsafe { load(&all_types_plan(true)) };
    let (first, first_schema) = unsafe { run(handle) };
    let pointers = unsafe { value_pointers(&first) };
    let (second, second_schema) = unsafe { run(handle) };
    loom_l2s1_close(handle);
    unsafe {
        assert_root(&first, &first_schema);
        assert_root(&second, &second_schema);
        assert_eq!(value_pointers(&first), pointers);
    }
    for (array, schema) in [(second, second_schema), (first, first_schema)] {
        let data = unsafe { from_ffi(array, &schema) }.unwrap();
        assert_values(&RecordBatch::from(StructArray::from(data)));
    }
}

#[test]
fn failures_publish_released_empty_outputs() {
    let handle = unsafe { load(&all_types_plan(true)) };
    let mut array = FFI_ArrowArray::empty();
    let mut schema = FFI_ArrowSchema::empty();

    assert_eq!(
        unsafe {
            loom_l2s1_run_carray(
                handle,
                std::ptr::null(),
                std::ptr::null(),
                0,
                &limits(),
                std::ptr::null_mut(),
                &mut schema,
            )
        },
        LOOM_L2S1_INVALID_ARGUMENT
    );
    assert!(schema.release.is_none());
    assert_eq!(
        unsafe {
            loom_l2s1_run_carray(
                handle,
                std::ptr::null(),
                std::ptr::null(),
                0,
                &limits(),
                &mut array,
                std::ptr::null_mut(),
            )
        },
        LOOM_L2S1_INVALID_ARGUMENT
    );
    assert!(array.release.is_none());

    assert_eq!(
        unsafe {
            loom_l2s1_run_carray(
                handle,
                std::ptr::null(),
                [1_u8].as_ptr(),
                1,
                &limits(),
                &mut array,
                &mut schema,
            )
        },
        LOOM_L2S1_RUN_ERROR
    );
    assert!(array.release.is_none());
    assert!(schema.release.is_none());
    assert!(last_error().contains("unexpected_input"));

    loom_l2s1_close(handle);
    assert_eq!(
        unsafe {
            loom_l2s1_run_carray(
                handle,
                std::ptr::null(),
                std::ptr::null(),
                0,
                &limits(),
                &mut array,
                &mut schema,
            )
        },
        LOOM_L2S1_INVALID_HANDLE
    );
    assert!(array.release.is_none());
    assert!(schema.release.is_none());
    assert!(last_error().contains("closed or invalid"));
    assert_eq!(
        unsafe { loom_l2s1_free_carray(&mut array, &mut schema) },
        LOOM_L2S1_OK
    );
}

fn integer_plan() -> Vec<u8> {
    let schema = builder::schema(
        names(&["n"]),
        vec![Type {
            kind: Some(ty::Kind::I32(ty::I32 {
                nullability: Nullability::Required as i32,
                ..Default::default()
            })),
        }],
    );
    PlanBuilder::new()
        .root(
            builder::values(
                schema,
                vec![
                    vec![literal(LiteralType::I32(7))],
                    vec![literal(LiteralType::I32(9))],
                ],
            ),
            names(&["n"]),
        )
        .encode_to_vec()
}

fn named_project_plan() -> Vec<u8> {
    let schema = builder::schema(
        names(&["n"]),
        vec![Type {
            kind: Some(ty::Kind::I32(ty::I32 {
                nullability: Nullability::Required as i32,
                ..Default::default()
            })),
        }],
    );
    PlanBuilder::new()
        .root(
            project(named(names(&["sensor"]), schema), vec![field(0)]).unwrap(),
            names(&["n"]),
        )
        .encode_to_vec()
}

fn record_fetch_plan() -> Vec<u8> {
    let layout = RecordInput {
        row: vec![RecordField {
            name: "n".into(),
            kind: record_field::Kind::S4le as i32,
            ..Default::default()
        }],
        repeat: record_input::Repeat::Eos as i32,
        ..Default::default()
    };
    let input = project(builder::record(&layout).unwrap(), vec![field(0)]).unwrap();
    let mut plan = PlanBuilder::new().root(
        Rel {
            rel_type: Some(RelType::Fetch(Box::new(FetchRel {
                input: Some(Box::new(input)),
                count_expr: Some(Box::new(literal(LiteralType::I64(1)))),
                offset_expr: Some(Box::new(literal(LiteralType::I64(0)))),
                ..Default::default()
            }))),
        },
        names(&["n"]),
    );
    plan.expected_type_urls = vec![URL.into()];
    plan.encode_to_vec()
}

unsafe fn run_backend(
    handle: *const LoomL2S1Handle,
    table_name: *const c_char,
    input: &[u8],
    backend: LoomBackend,
) -> (FFI_ArrowArray, FFI_ArrowSchema, LoomBackend) {
    let mut array = FFI_ArrowArray::empty();
    let mut schema = FFI_ArrowSchema::empty();
    let mut actual = LoomBackend::LOOM_BACKEND_AUTO;
    let status = unsafe {
        loom_l2s1_run_carray_backend(
            handle,
            table_name,
            if input.is_empty() && table_name.is_null() {
                std::ptr::null()
            } else {
                input.as_ptr()
            },
            input.len(),
            backend,
            &limits(),
            &mut array,
            &mut schema,
            &mut actual,
        )
    };
    assert_eq!(status, LOOM_L2S1_OK, "{}", last_error());
    (array, schema, actual)
}

#[test]
fn result_schema_exports_without_execution() {
    let handle = unsafe { load(&all_types_plan(true)) };
    let mut schema = FFI_ArrowSchema::empty();
    assert_eq!(
        unsafe { loom_l2s1_export_schema(handle, &mut schema) },
        LOOM_L2S1_OK
    );
    assert!(schema.release.is_some());
    assert_eq!(format(&schema), "+s");
    assert_eq!(schema.n_children, 6);
    for (column, expected) in FORMATS.into_iter().enumerate() {
        let child = unsafe { child_schema(&schema, column) };
        assert_eq!(format(child), expected);
        assert_eq!(child.flags & ARROW_FLAG_NULLABLE, ARROW_FLAG_NULLABLE);
    }
    assert_eq!(
        unsafe { loom_l2s1_free_carray(std::ptr::null_mut(), &mut schema) },
        LOOM_L2S1_OK
    );
    assert!(schema.release.is_none());
    assert_eq!(
        unsafe { loom_l2s1_export_schema(handle, std::ptr::null_mut()) },
        LOOM_L2S1_INVALID_ARGUMENT
    );
    loom_l2s1_close(handle);
}

#[test]
fn explicit_carray_backend_reports_the_actual_executor() {
    let handle = unsafe { load(&integer_plan()) };
    let mut selected = LoomBackend::LOOM_BACKEND_AUTO;
    assert_eq!(
        unsafe {
            loom_l2s1_preflight(
                handle,
                std::ptr::null(),
                LoomBackend::LOOM_BACKEND_INTERP,
                &mut selected,
            )
        },
        LOOM_L2S1_RUN_ERROR
    );
    assert!(last_error().contains("backend_unavailable"));

    assert_eq!(
        unsafe {
            loom_l2s1_preflight(
                handle,
                std::ptr::null(),
                LoomBackend::LOOM_BACKEND_AUTO,
                &mut selected,
            )
        },
        LOOM_L2S1_OK,
        "{}",
        last_error()
    );
    assert_eq!(selected, LoomBackend::LOOM_BACKEND_JIT);
    let (mut array, mut schema, actual) = unsafe {
        run_backend(
            handle,
            std::ptr::null(),
            &[],
            LoomBackend::LOOM_BACKEND_AUTO,
        )
    };
    assert_eq!(actual, LoomBackend::LOOM_BACKEND_JIT);
    assert_eq!(array.length, 2);
    assert_eq!(
        unsafe { loom_l2s1_free_carray(&mut array, &mut schema) },
        LOOM_L2S1_OK
    );
    loom_l2s1_close(handle);
}

#[test]
fn explicit_carray_jit_exports_all_supported_scalar_types() {
    let handle = unsafe { load(&all_types_plan(true)) };
    let (array, mut schema, actual) =
        unsafe { run_backend(handle, std::ptr::null(), &[], LoomBackend::LOOM_BACKEND_JIT) };
    assert_eq!(actual, LoomBackend::LOOM_BACKEND_JIT);
    let data = unsafe { from_ffi(array, &schema) }.unwrap();
    let batch = RecordBatch::from(StructArray::from(data));
    assert_values(&batch);
    assert_eq!(
        unsafe { loom_l2s1_free_carray(std::ptr::null_mut(), &mut schema) },
        LOOM_L2S1_OK
    );
    loom_l2s1_close(handle);
}

#[test]
fn fetch_preflight_finds_the_record_read_through_its_input() {
    let handle = unsafe { load(&record_fetch_plan()) };
    let mut selected = LoomBackend::LOOM_BACKEND_AUTO;
    assert_eq!(
        unsafe {
            loom_l2s1_preflight(
                handle,
                std::ptr::null(),
                LoomBackend::LOOM_BACKEND_JIT,
                &mut selected,
            )
        },
        LOOM_L2S1_OK,
        "{}",
        last_error()
    );
    assert_eq!(selected, LoomBackend::LOOM_BACKEND_JIT);
    loom_l2s1_close(handle);
}

#[test]
fn named_fixed_record_empty_project_returns_zero_rows() {
    let handle = unsafe { load(&named_project_plan()) };
    let table = CString::new("sensor").unwrap();
    let empty = [0_u8];
    let (mut array, mut schema) = (FFI_ArrowArray::empty(), FFI_ArrowSchema::empty());
    assert_eq!(
        unsafe {
            loom_l2s1_run_carray(
                handle,
                table.as_ptr(),
                empty.as_ptr(),
                0,
                &limits(),
                &mut array,
                &mut schema,
            )
        },
        LOOM_L2S1_OK,
        "{}",
        last_error()
    );
    assert_eq!(array.length, 0);
    assert_eq!(schema.n_children, 1);
    assert_eq!(
        unsafe { loom_l2s1_free_carray(&mut array, &mut schema) },
        LOOM_L2S1_OK
    );

    #[cfg(feature = "jit")]
    {
        let mut selected = LoomBackend::LOOM_BACKEND_AUTO;
        assert_eq!(
            unsafe {
                loom_l2s1_preflight(
                    handle,
                    table.as_ptr(),
                    LoomBackend::LOOM_BACKEND_JIT,
                    &mut selected,
                )
            },
            LOOM_L2S1_OK,
            "{}",
            last_error()
        );
        assert_eq!(selected, LoomBackend::LOOM_BACKEND_JIT);
        let (mut array, mut schema, actual) = unsafe {
            run_backend(
                handle,
                table.as_ptr(),
                &empty[..0],
                LoomBackend::LOOM_BACKEND_JIT,
            )
        };
        assert_eq!(actual, LoomBackend::LOOM_BACKEND_JIT);
        assert_eq!(array.length, 0);
        assert_eq!(schema.n_children, 1);
        assert_eq!(
            unsafe { loom_l2s1_free_carray(&mut array, &mut schema) },
            LOOM_L2S1_OK
        );
    }
    loom_l2s1_close(handle);
}
